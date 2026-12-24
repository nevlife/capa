// capa Python binding (nanobind). Every name here is the capa_core name of the same thing, and
// nothing here decides anything capa_core does not: a second implementation would be a second
// place for the rules to drift. spawn() is the one exception and lives in capa/__init__.py,
// because a Python function has to run on a thread Python started.

#include "capa/rt.hpp"
#include "capa/spec.hpp"

#include <nanobind/nanobind.h>
#include <nanobind/stl/chrono.h>
#include <nanobind/stl/optional.h>
#include <nanobind/stl/string.h>
#include <nanobind/stl/vector.h>

#include <array>
#include <cstddef>
#include <cstdint>
#include <new>
#include <optional>
#include <stdexcept>
#include <string>
#include <system_error>
#include <thread>
#include <utility>
#include <vector>

namespace nb = nanobind;
using namespace nb::literals;

namespace
{

using capa::detail::unwrap;

auto cpu_text(const std::vector<std::uint32_t> & cpus) -> std::string
{
  std::string out;
  for (auto c : cpus) {
    out += (out.empty() ? "" : ",") + std::to_string(c);
  }
  return "[" + out + "]";
}

// `with` decides when the scope starts and ends; the garbage collector would not. The scope is the
// entering thread's state: ended on another thread, by __exit__ or by the collector, it touches
// neither thread, so it is dropped without its destructor (its members hold nothing).
struct DeadlineWith
{
  explicit DeadlineWith(std::chrono::nanoseconds a) noexcept : age(a) {}
  DeadlineWith(const DeadlineWith &) = delete;
  auto operator=(const DeadlineWith &) -> DeadlineWith & = delete;
  DeadlineWith(DeadlineWith &&) = delete;
  auto operator=(DeadlineWith &&) -> DeadlineWith & = delete;
  ~DeadlineWith() { end(); }

  void enter()
  {
    end();
    scope = new (storage.data()) capa::DeadlineScope(age);
    entered = std::this_thread::get_id();
  }
  void end() noexcept
  {
    if (scope != nullptr && entered == std::this_thread::get_id()) {
      scope->~DeadlineScope();
    }
    scope = nullptr;
  }

  std::chrono::nanoseconds age;
  alignas(capa::DeadlineScope) std::array<std::byte, sizeof(capa::DeadlineScope)> storage{};
  capa::DeadlineScope * scope = nullptr;
  std::thread::id entered;
};

// capa.flux's hook around each flux callback, as capa::flux's.
struct StampWith
{
  std::optional<std::uint64_t> stamp_ns;
  std::int64_t now_ns = 0;
  std::optional<capa::detail::StampScope> scope;
};

}  // namespace

NB_MODULE(_capa, m)  // NOLINT(modernize-use-trailing-return-type): the macro writes the signature
{
  m.doc() =
    "capa: OS scheduling for the calling thread and the chain declaration file. Not a real-time "
    "guarantee from Python: GIL and GC stay unbounded latency sources whatever policy a thread "
    "holds. What this settles is which thread the kernel prefers and which cores it may use.";

  // A kernel refusal carries an errno, and errno failures are OSError in Python. Without this
  // nanobind lands them on RuntimeError, where `except OSError` does not catch them.
  nb::register_exception_translator(
    [](const std::exception_ptr & p, void *) {
      try {
        std::rethrow_exception(p);
      } catch (const capa::detail::SystemFailure & e) {
        PyObject * args = Py_BuildValue("(is)", e.code(), e.what());
        PyErr_SetObject(PyExc_OSError, args);
        Py_XDECREF(args);
      }
    },
    nullptr);

  nb::enum_<capa::Policy>(m, "Policy")
    .value("Inherit", capa::Policy::Inherit)
    .value("Other", capa::Policy::Other)
    .value("Fifo", capa::Policy::Fifo)
    .value("RoundRobin", capa::Policy::RoundRobin);

  nb::enum_<capa::Children>(m, "Children")
    .value("Reset", capa::Children::Reset)
    .value("Inherit", capa::Children::Inherit);

  nb::enum_<capa::Strictness>(m, "Strictness")
    .value("Soft", capa::Strictness::Soft)
    .value("Hard", capa::Strictness::Hard);

  nb::enum_<capa::Verdict>(m, "Verdict")
    .value("Ok", capa::Verdict::Ok)
    .value("Warn", capa::Verdict::Warn)
    .value("Fail", capa::Verdict::Fail)
    .value("Unknown", capa::Verdict::Unknown)
    .value("Info", capa::Verdict::Info);

  nb::enum_<capa::Kind>(m, "Kind")
    .value("Worker", capa::Kind::Worker)
    .value("Release", capa::Kind::Release);

  nb::class_<capa::Options>(m, "Options")
    .def(
      "__init__",
      [](
        capa::Options * self, capa::Policy policy, int priority, std::vector<std::uint32_t> cpus,
        capa::Children children) {
        new (self) capa::Options{policy, priority, std::move(cpus), children};
      },
      "policy"_a = capa::Policy::Inherit, "priority"_a = 0, "cpus"_a = std::vector<std::uint32_t>{},
      "children"_a = capa::Children::Reset)
    .def_rw("policy", &capa::Options::policy)
    .def_rw("priority", &capa::Options::priority)
    .def_rw("cpus", &capa::Options::cpus)
    .def_rw("children", &capa::Options::children)
    .def("validate", [](const capa::Options & o) { unwrap(o.validate()); });

  nb::class_<capa::ThreadState>(m, "ThreadState")
    .def_ro("policy", &capa::ThreadState::policy, "The raw SCHED_* number; compare os.SCHED_FIFO.")
    .def_ro("priority", &capa::ThreadState::priority)
    .def_ro("cpus", &capa::ThreadState::cpus)
    .def_ro("reset_on_fork", &capa::ThreadState::reset_on_fork)
    .def("__repr__", [](const capa::ThreadState & st) {
      return "<capa.ThreadState policy=" + std::to_string(st.policy) +
             " priority=" + std::to_string(st.priority) + " cpus=" + cpu_text(st.cpus) +
             " reset_on_fork=" + (st.reset_on_fork ? "True" : "False") + ">";
    });

  nb::class_<capa::Finding>(m, "Finding")
    .def_ro("id", &capa::Finding::id)
    .def_ro("verdict", &capa::Finding::verdict)
    .def_ro("detail", &capa::Finding::detail);

  nb::class_<capa::Report>(m, "Report")
    .def_ro("findings", &capa::Report::findings)
    .def("ok", &capa::Report::ok)
    .def(
      "find", [](const capa::Report & r, const std::string & id) { return r.find(id.c_str()); },
      "id"_a, nb::rv_policy::reference_internal)
    .def("to_string", &capa::Report::to_string);

  nb::class_<capa::Match>(m, "Match")
    .def_ro("irq", &capa::Match::irq)
    .def_ro("process", &capa::Match::process)
    .def_ro("arg", &capa::Match::arg)
    .def_ro("thread", &capa::Match::thread)
    .def("empty", &capa::Match::empty);

  nb::class_<capa::Holds>(m, "Holds")
    .def_ro("subscription", &capa::Holds::subscription)
    .def_ro("service", &capa::Holds::service)
    .def("empty", &capa::Holds::empty);

  nb::class_<capa::GroupContent>(m, "GroupContent")
    .def(
      "__init__",
      [](
        capa::GroupContent * self, bool is_default, std::vector<std::string> subscriptions,
        std::vector<std::string> services) {
        new (self) capa::GroupContent{is_default, std::move(subscriptions), std::move(services)};
      },
      "is_default"_a = false, "subscriptions"_a = std::vector<std::string>{},
      "services"_a = std::vector<std::string>{})
    .def_rw("is_default", &capa::GroupContent::is_default)
    .def_rw("subscriptions", &capa::GroupContent::subscriptions)
    .def_rw("services", &capa::GroupContent::services);

  nb::class_<capa::Stage>(m, "Stage")
    .def_ro("node", &capa::Stage::node)
    .def_ro("group", &capa::Stage::group)
    .def_ro("holds", &capa::Stage::holds)
    .def_ro("name", &capa::Stage::name)
    .def_ro("kind", &capa::Stage::kind)
    .def_ro("external", &capa::Stage::external)
    .def_ro("expect_priority", &capa::Stage::expect_priority)
    .def_ro("match", &capa::Stage::match)
    .def_ro("children_cpus", &capa::Stage::children_cpus)
    .def_ro("opts", &capa::Stage::opts)
    .def_ro("strict", &capa::Stage::strict)
    .def_ro("deadline", &capa::Stage::deadline)
    .def_ro("deadline_step", &capa::Stage::deadline_step)
    .def_ro("deadline_group", &capa::Stage::deadline_group)
    .def_ro("deadline_group_cpus", &capa::Stage::deadline_group_cpus)
    .def_ro("chain", &capa::Stage::chain);

  nb::class_<capa::Spec>(m, "Spec")
    .def_static(
      "load",
      [](std::optional<std::string> path) {
        return unwrap(path ? capa::Spec::load(*path) : capa::Spec::load());
      },
      "path"_a = nb::none())
    .def("empty", &capa::Spec::empty)
    .def("stages", &capa::Spec::stages, nb::rv_policy::reference_internal)
    .def(
      "stage",
      [](const capa::Spec & s, const std::string & target, const std::string & group) {
        return unwrap(s.stage(target, group));
      },
      "target"_a, "group"_a = "", nb::rv_policy::reference_internal)
    .def("find", &capa::Spec::find, "target"_a, "group"_a = "", nb::rv_policy::reference_internal)
    .def("external", &capa::Spec::external, nb::rv_policy::reference_internal)
    .def(
      "declared",
      [](
        const capa::Spec & s, const std::string & node,
        const std::vector<capa::GroupContent> & groups) {
        return unwrap(s.declared(node, groups));
      },
      "node"_a, "groups"_a, nb::rv_policy::reference_internal,
      nb::sig("def declared(self, node: str, groups: collections.abc.Sequence[GroupContent]) -> "
              "list[Stage | None]"));

  m.def(
    "preflight",
    [](const capa::Options & opts, int control_priority, capa::Strictness strict) {
      return unwrap(capa::preflight(opts, control_priority, strict));
    },
    "opts"_a, "control_priority"_a = 0, "strict"_a = capa::Strictness::Soft);
  m.def("preflight", nb::overload_cast<const capa::Spec &>(&capa::preflight), "spec"_a);
  m.def(
    "apply_checked",
    [](const capa::Options & opts, capa::Strictness strict, int control_priority) {
      return unwrap(capa::apply_checked(opts, strict, control_priority));
    },
    "opts"_a, "strict"_a = capa::Strictness::Soft, "control_priority"_a = 0);
  m.def(
    "apply_checked", [](const capa::Stage & stage) { return unwrap(capa::apply_checked(stage)); },
    "stage"_a);
  m.def(
    "bind",
    [](const std::string & target, const std::string & group) {
      return unwrap(capa::bind(target, group));
    },
    "target"_a, "group"_a = "");
  m.def(
    "bind_declared",
    [](const std::string & target, const std::string & group) {
      return unwrap(capa::bind_declared(target, group));
    },
    "target"_a, "group"_a = "");
  nb::class_<DeadlineWith>(
    m, "DeadlineScope",
    "For a with block only: it is the state of the thread that enters it. Ended on another "
    "thread, by __exit__ (which raises RuntimeError) or by the garbage collector, it changes "
    "neither thread.")
    .def(
      "__init__",
      [](DeadlineWith * self, std::chrono::nanoseconds age) { new (self) DeadlineWith(age); },
      "age"_a)
    .def(
      "__enter__",
      [](DeadlineWith & self) -> DeadlineWith & {
        self.enter();
        return self;
      },
      nb::rv_policy::reference)
    .def(
      "__exit__",
      [](DeadlineWith & self, const nb::handle &, const nb::handle &, const nb::handle &) {
        if (self.scope != nullptr && self.entered != std::this_thread::get_id()) {
          throw std::runtime_error("capa: a DeadlineScope ends on the thread that entered it");
        }
        self.end();
      },
      "exc_type"_a.none(), "exc"_a.none(), "traceback"_a.none())
    .def("left", [](const DeadlineWith & self) {
      return self.scope != nullptr ? self.scope->left() : std::nullopt;
    });
  m.def("deadline_left", &capa::deadline_left);
  m.def("refused_raises", &capa::refused_raises, "stage"_a);
  m.def("deadline_order_fallbacks", &capa::deadline_order_fallbacks);
  nb::class_<StampWith>(m, "StampScope")
    .def(
      "__init__",
      [](StampWith * self, std::optional<std::uint64_t> stamp_ns, std::int64_t now_ns) {
        new (self) StampWith{stamp_ns, now_ns, std::nullopt};
      },
      "stamp_ns"_a.none(), "now_ns"_a)
    .def(
      "__enter__",
      [](StampWith & self) -> StampWith & {
        self.scope.emplace(self.stamp_ns, self.now_ns);
        return self;
      },
      nb::rv_policy::reference)
    .def(
      "__exit__",
      [](StampWith & self, const nb::handle &, const nb::handle &, const nb::handle &) {
        self.scope.reset();
      },
      "exc_type"_a.none(), "exc"_a.none(), "traceback"_a.none())
    .def_prop_ro(
      "first_unstamped",
      [](const StampWith & self) { return self.scope && self.scope->first_unstamped(); })
    .def_prop_ro(
      "first_far", [](const StampWith & self) { return self.scope && self.scope->first_far(); });
  m.def("oldest_stamp", &capa::detail::oldest_stamp, "oldest"_a.none(), "stamp"_a.none());
  m.attr("FAR_DEADLINES") = capa::detail::kFarDeadlines;
  m.def("unstamped", &capa::detail::unstamped, "stage"_a);
  m.def("late", &capa::detail::late, "stage"_a);
  m.def("current", &capa::current);
  m.def("this_tid", &capa::this_tid, "The kernel tid; threading.get_ident() is not this number.");
  m.def("observe", [](int tid) { return unwrap(capa::observe(tid)); }, "tid"_a);
  m.def(
    "verify", &capa::verify, "stage"_a, "tid"_a, "window"_a = std::chrono::milliseconds{0},
    nb::call_guard<nb::gil_scoped_release>());
  m.def("verify_process", nb::overload_cast<const capa::Spec &>(&capa::verify_process), "spec"_a);
  m.def(
    "verify_process",
    [](const capa::Spec & spec, int pid) { return unwrap(capa::verify_process(spec, pid)); },
    "spec"_a, "pid"_a);

  nb::class_<capa::Binding>(m, "Binding")
    .def_ro("node", &capa::Binding::node)
    .def_ro("group", &capa::Binding::group)
    .def_ro("name", &capa::Binding::name)
    .def_ro("pid", &capa::Binding::pid)
    .def_ro("tid", &capa::Binding::tid);
  m.def("bindings", &capa::bindings);
}
