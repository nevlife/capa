#include "capa/spec.hpp"
#include "edf_test_util.hpp"
#include "result_test_util.hpp"

#include <gtest/gtest.h>
#include <pthread.h>
#include <sched.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/wait.h>
#include <unistd.h>

#include <algorithm>
#include <array>
#include <atomic>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <ctime>
#include <filesystem>
#include <fstream>
#include <functional>
#include <future>
#include <mutex>
#include <optional>
#include <stdexcept>
#include <string>
#include <thread>
#include <tuple>
#include <utility>
#include <vector>

// The chain declaration file. Every rule here exists because a node declaring
// its own priority in isolation cannot check it: the ordering spans processes, and so does the
// conflict between two chains that name the same stage.

namespace
{

// A file per test, named by pid so concurrent runs do not share one.
class SpecFile
{
public:
  explicit SpecFile(const std::string & body)
  : path_(
      "/tmp/capa_spec_" + std::to_string(::getpid()) + "_" + std::to_string(++counter_) + ".yaml")
  {
    std::ofstream out(path_);
    out << body;
  }
  SpecFile(const SpecFile &) = delete;
  auto operator=(const SpecFile &) -> SpecFile & = delete;
  ~SpecFile() { std::remove(path_.c_str()); }
  [[nodiscard]] auto path() const -> const std::string & { return path_; }

private:
  static int counter_;
  std::string path_;
};
int SpecFile::counter_ = 0;

constexpr const char * kGood = R"(
capa:
  chains:
    perception_to_control:
      target: hard
      stages:
        - node: /camera_node
          group: dds_listener
          external: true
          expect_priority: 60
        - node: /camera_node
          policy: fifo
          priority: 70
          cpus: [2]
        - node: /perception_node
          group: infer
          policy: fifo
          priority: 75
        - node: /control_node
          group: loop
          policy: fifo
          priority: 90
)";

}  // namespace

TEST(Spec, ParsesAChainAndDerivesTheControlPriority)
{
  SpecFile f(kGood);
  const auto spec = must(capa::Spec::load(f.path()));
  EXPECT_FALSE(spec.empty());
  EXPECT_EQ(spec.stages().size(), 4u);

  const auto * cam = spec.find("/camera_node");
  ASSERT_NE(cam, nullptr);
  EXPECT_EQ(cam->opts.priority, 70);
  EXPECT_EQ(cam->opts.policy, capa::Policy::Fifo);
  EXPECT_EQ(cam->opts.cpus, std::vector<std::uint32_t>{2});
  EXPECT_EQ(cam->strict, capa::Strictness::Hard) << "target: hard must reach every stage";
  EXPECT_EQ(cam->opts.children, capa::Children::Reset) << "RT does not leak unless declared";
  EXPECT_EQ(cam->kind, capa::Kind::Worker);

  const auto ext = spec.external();
  ASSERT_EQ(ext.size(), 1u);
  EXPECT_EQ(ext[0]->expect_priority, 60);
  EXPECT_EQ(ext[0]->opts.policy, capa::Policy::Inherit) << "capa never sets an external stage";
}

TEST(Spec, RejectsAChainThatDoesNotClimb)
{
  // Perception above control starves the loop it feeds. This is preflight's priority-order rule
  // past two stages, and only the file can see it.
  SpecFile f(R"(
capa:
  chains:
    inverted:
      target: soft
      stages:
        - node: /camera_node
          policy: fifo
          priority: 70
        - node: /perception_node
          policy: fifo
          priority: 95
        - node: /control_node
          policy: fifo
          priority: 90
)");
  EXPECT_EQ(kind_of(capa::Spec::load(f.path())), capa::ErrorKind::Failed);
}

TEST(Spec, NonRtStagesSitOutsideTheOrdering)
{
  // A SCHED_OTHER consumer at the end of a chain is not a priority inversion: it never takes part
  // in RT priority at all. Requiring it to keep climbing would reject a normal logging path.
  SpecFile f(R"(
capa:
  chains:
    logging:
      target: soft
      stages:
        - node: /camera_node
          policy: fifo
          priority: 70
        - node: /logger_node
          policy: other
)");
  EXPECT_TRUE((capa::Spec::load(f.path())).ok());
}

TEST(Spec, AStageMaySitOnTwoChainsButNotTwoWays)
{
  const char * body = R"(
capa:
  chains:
    control:
      target: hard
      stages:
        - node: /camera_node
          policy: fifo
          priority: 70
        - node: /control_node
          policy: fifo
          priority: 90
    logging:
      target: soft
      stages:
        - node: /camera_node
          policy: fifo
          priority: %d
        - node: /logger_node
          policy: other
)";
  char same[1024];
  std::snprintf(same, sizeof same, body, 70);
  SpecFile agree(same);
  EXPECT_TRUE((capa::Spec::load(agree.path())).ok()) << "one stage feeding two chains is normal";

  char differ[1024];
  std::snprintf(differ, sizeof differ, body, 40);
  SpecFile conflict(differ);
  EXPECT_EQ(kind_of(capa::Spec::load(conflict.path())), capa::ErrorKind::Failed)
    << "two chains asking one thread to run differently is the conflict only a shared file sees";
}

// The stage's own declaration is the same on both chains, so it is not a conflict. Which chain the
// file lists first is layout, not meaning: a camera that feeds a hard control chain is a hard
// stage, and a soft logging chain listed above it must not read its Warn findings for it.
TEST(Spec, TheStrictestChainAStageSitsOnDecidesItsStrictness)
{
  SpecFile f(R"(
capa:
  chains:
    logging:
      target: soft
      stages:
        - node: /camera_node
          policy: fifo
          priority: 70
        - node: /logger_node
          policy: other
    control:
      target: hard
      stages:
        - node: /camera_node
          policy: fifo
          priority: 70
        - node: /control_node
          policy: fifo
          priority: 90
)");
  const auto spec = must(capa::Spec::load(f.path()));
  const auto * cam = spec.find("/camera_node");
  ASSERT_NE(cam, nullptr);
  EXPECT_EQ(cam->strict, capa::Strictness::Hard)
    << "the soft chain came first in the file and the camera was read as soft";
  const auto * logger = spec.find("/logger_node");
  ASSERT_NE(logger, nullptr);
  EXPECT_EQ(logger->strict, capa::Strictness::Soft) << "the logging chain itself stays soft";
}

TEST(Spec, ExternalExpectPriorityIsAnRtPriorityOrUndeclared)
{
  const char * body = R"(
capa:
  chains:
    c:
      target: soft
      stages:
        - node: /a
          external: true
          expect_priority: %d
)";
  for (int bad : {-1, 100}) {
    char text[512];
    std::snprintf(text, sizeof text, body, bad);
    SpecFile f(text);
    EXPECT_EQ(kind_of(capa::Spec::load(f.path())), capa::ErrorKind::Failed)
      << bad << " is not a priority any thread can run at, and verify would only ever fail it";
  }
  for (int fine : {0, 1, 99}) {
    char text[512];
    std::snprintf(text, sizeof text, body, fine);
    SpecFile f(text);
    EXPECT_TRUE((capa::Spec::load(f.path())).ok())
      << fine << " is the range edge or the undeclared value";
  }
}

TEST(Spec, RejectsWhatItDidNotRead)
{
  // No version field: a version number announces a schema change and says nothing about a typo.
  // Refusing every key we did not read catches both.
  SpecFile typo(R"(
capa:
  chains:
    c:
      target: soft
      stages:
        - node: /a
          policy: fifo
          priorty: 70
)");
  EXPECT_EQ(kind_of(capa::Spec::load(typo.path())), capa::ErrorKind::Failed);

  SpecFile stray_target(R"(
capa:
  chains:
    c:
      target: medium
      stages:
        - node: /a
          policy: other
)");
  EXPECT_EQ(kind_of(capa::Spec::load(stray_target.path())), capa::ErrorKind::Failed);

  SpecFile relative(R"(
capa:
  chains:
    c:
      target: soft
      stages:
        - node: a
          policy: other
)");
  EXPECT_EQ(kind_of(capa::Spec::load(relative.path())), capa::ErrorKind::Failed)
    << "a node name that is not fully qualified names a different node than the running one";
}

TEST(Spec, ExternalStagesCarryNoThreadOptions)
{
  // An external stage is a record of somebody else's thread. Options here would read as something
  // capa applies, and it never does.
  SpecFile f(R"(
capa:
  chains:
    c:
      target: soft
      stages:
        - node: /a
          external: true
          policy: fifo
          priority: 60
)");
  EXPECT_EQ(kind_of(capa::Spec::load(f.path())), capa::ErrorKind::Failed);
}

TEST(Spec, LookupByNodeRejectsAnUnknownLabel)
{
  SpecFile f(kGood);
  const auto spec = must(capa::Spec::load(f.path()));

  EXPECT_TRUE((spec.stage("/perception_node", "infer")).ok());
  EXPECT_EQ((*must(spec.stage("/perception_node", "infer"))).opts.priority, 75);

  // Silently applying nothing is how a typo survives to runtime.
  EXPECT_EQ(kind_of(spec.stage("/perception_node", "infr")), capa::ErrorKind::Failed);
  EXPECT_EQ(kind_of(spec.stage("/not_in_the_spec")), capa::ErrorKind::Failed);
}

TEST(Spec, NoEnvIsAnEmptySpec)
{
  ::unsetenv("CAPA_SPEC");
  const auto spec = must(capa::Spec::load());
  EXPECT_TRUE(spec.empty()) << "declaring nothing stays the no-op it is today";
}

TEST(Spec, HardChainsGiveEachRtThreadItsOwnCore)
{
  // Splitting callbacks into groups is how they stop blocking each other; pinning two of those
  // groups to one core undoes it. SCHED_FIFO has no timeslice, so the first one there holds the
  // core until it blocks. It also breaks nohz_full, which needs at most one runnable task.
  SpecFile hard(R"(
capa:
  chains:
    c:
      target: hard
      stages:
        - node: /a
          group: x
          policy: fifo
          priority: 70
          cpus: [2]
        - node: /b
          group: y
          policy: fifo
          priority: 80
          cpus: [2]
)");
  EXPECT_EQ(kind_of(capa::Spec::load(hard.path())), capa::ErrorKind::Failed);

  // Different cores is the arrangement the split was for.
  SpecFile apart(R"(
capa:
  chains:
    c:
      target: hard
      stages:
        - node: /a
          group: x
          policy: fifo
          priority: 70
          cpus: [2]
        - node: /b
          group: y
          policy: fifo
          priority: 80
          cpus: [3]
)");
  EXPECT_TRUE((capa::Spec::load(apart.path())).ok());
}

TEST(Spec, SoftChainsMayShareAnRtCore)
{
  // Two RT threads on one core at different priorities is ordinary Linux, and the file cannot
  // tell whether the core is isolated at all. Strictness draws the line, as it does over
  // preflight's Warn findings.
  SpecFile f(R"(
capa:
  chains:
    c:
      target: soft
      stages:
        - node: /a
          group: x
          policy: fifo
          priority: 70
          cpus: [2]
        - node: /b
          group: y
          policy: fifo
          priority: 80
          cpus: [2]
)");
  EXPECT_TRUE((capa::Spec::load(f.path())).ok());
}

TEST(Spec, TheCollisionIsFoundAcrossChainsToo)
{
  // Two chains can put two stages on one core without either chain being wrong on its own. Only
  // a file holding both sees it -- the same reason the conflicting-declaration check exists.
  SpecFile f(R"(
capa:
  chains:
    control:
      target: hard
      stages:
        - node: /a
          group: x
          policy: fifo
          priority: 70
          cpus: [2]
    vision:
      target: hard
      stages:
        - node: /b
          group: y
          policy: fifo
          priority: 80
          cpus: [2]
)");
  EXPECT_EQ(kind_of(capa::Spec::load(f.path())), capa::ErrorKind::Failed);
}

TEST(Spec, NonRtStagesDoNotCollide)
{
  // SCHED_OTHER threads sharing a core is what every Linux box does. The rule is about RT
  // threads blocking each other, not about co-tenancy.
  SpecFile f(R"(
capa:
  chains:
    c:
      target: hard
      stages:
        - node: /a
          group: x
          policy: other
          cpus: [2]
        - node: /b
          group: y
          policy: other
          cpus: [2]
)");
  EXPECT_TRUE((capa::Spec::load(f.path())).ok());
}

// One stage names one thread. A second live thread taking it would leave the file describing
// neither; once the holder exits, a new thread may take it (an executor spun again).
TEST(Spec, OneStageIsHeldByOneLiveThread)
{
  SpecFile f(R"(
capa:
  chains:
    c:
      target: soft
      stages:
        - node: /claim
          group: worker
          cpus: [0]
)");
  const auto spec = must(capa::Spec::load(f.path()));
  const capa::Stage & stage = (*must(spec.stage("/claim", "worker")));

  std::promise<void> applied;
  std::promise<void> release;
  std::thread holder([&] {
    must(capa::apply_checked(stage));
    must(capa::apply_checked(stage));  // the holder re-applying is not a second thread
    applied.set_value();
    release.get_future().wait();
  });
  applied.get_future().wait();

  std::string why = "<no error>";
  std::thread second([&] {
    const auto second_apply = capa::apply_checked(stage);
    EXPECT_EQ(kind_of(second_apply), capa::ErrorKind::InvalidArgument);
    if (!second_apply) {
      why = second_apply.error().what;
    }
  });
  second.join();
  release.set_value();
  holder.join();
  EXPECT_NE(why.find("one stage declares one thread"), std::string::npos) << why;

  std::thread after([&] { EXPECT_TRUE((capa::apply_checked(stage)).ok()); });
  after.join();
}

// ---- v2 rules: where two stages can meet on a cpu, and what kind of thread each one is ----

namespace
{

auto load_error(const std::string & body) -> std::string
{
  SpecFile f(body);
  const auto spec = capa::Spec::load(f.path());
  return spec ? "<loaded>" : spec.error().what;
}

}  // namespace

TEST(Spec, TheFlowRuleBindsOnlyStagesThatShareACpu)
{
  // Disjoint cpus: neither can preempt the other, so upstream may run higher.
  EXPECT_EQ(
    load_error(R"(
capa:
  chains:
    c:
      target: soft
      stages:
        - {node: /a, policy: fifo, priority: 80, cpus: [2]}
        - {node: /b, policy: fifo, priority: 70, cpus: [3]}
)"),
    "<loaded>");

  // A shared cpu: upstream above downstream is the starvation the rule exists for.
  EXPECT_NE(
    load_error(R"(
capa:
  chains:
    c:
      target: soft
      stages:
        - {node: /a, policy: fifo, priority: 80, cpus: [2, 3]}
        - {node: /b, policy: fifo, priority: 70, cpus: [3]}
)")
      .find("downstream of it on a cpu they share"),
    std::string::npos);

  // Equal on a shared cpu: FIFO does not preempt at equal priority.
  EXPECT_EQ(
    load_error(R"(
capa:
  chains:
    c:
      target: soft
      stages:
        - {node: /a, policy: fifo, priority: 70, cpus: [2]}
        - {node: /b, policy: fifo, priority: 70, cpus: [2]}
)"),
    "<loaded>");
}

TEST(Spec, ASchedOtherStageMayNotFeedAnRtStageOnTheCpusBothDeclare)
{
  const auto chain = [](const char * a, const char * b) {
    return std::string("capa:\n  chains:\n    c:\n      target: soft\n      stages:\n        - ") +
           a + "\n        - " + b + "\n";
  };
  EXPECT_NE(
    load_error(chain(
                 "{node: /a, policy: other, cpus: [2, 3]}",
                 "{node: /b, policy: fifo, priority: 80, cpus: [3]}"))
      .find("is not RT and feeds"),
    std::string::npos);

  // RT upstream below downstream: the woken stage preempts it, but the kernel pushes an RT
  // thread to a free cpu, so the stages it has yet to wake are not held back.
  EXPECT_EQ(
    load_error(chain(
      "{node: /a, policy: fifo, priority: 79, cpus: [2]}",
      "{node: /b, policy: fifo, priority: 80, cpus: [2]}")),
    "<loaded>");
  EXPECT_EQ(
    load_error(chain(
      "{node: /a, policy: other, cpus: [2]}", "{node: /b, policy: fifo, priority: 80, cpus: [3]}")),
    "<loaded>")
    << "disjoint cpus";
  EXPECT_EQ(
    load_error(
      chain("{node: /a, policy: other}", "{node: /b, policy: fifo, priority: 80, cpus: [3]}")),
    "<loaded>")
    << "an unpinned stage was not measured";
  EXPECT_EQ(
    load_error(chain(
      "{node: /a, policy: inherit, cpus: [2]}",
      "{node: /b, policy: fifo, priority: 80, cpus: [2]}")),
    "<loaded>")
    << "inherit keeps whatever class the thread has";
}

TEST(Spec, ReleaseStagesRunAboveTheWorkersTheyFeed)
{
  // Above the worker on the shared cpu, even though it is upstream: a release thread is not on
  // the workers' ladder.
  EXPECT_EQ(
    load_error(R"(
capa:
  chains:
    c:
      target: soft
      stages:
        - {name: cam_irq, kind: release, policy: fifo, priority: 60, cpus: [2]}
        - {node: /cam, group: grab, policy: fifo, priority: 55, cpus: [2]}
)"),
    "<loaded>");

  EXPECT_NE(
    load_error(R"(
capa:
  chains:
    c:
      target: soft
      stages:
        - {name: cam_irq, kind: release, policy: fifo, priority: 50, cpus: [2]}
        - {node: /cam, group: grab, policy: fifo, priority: 55, cpus: [2]}
)")
      .find("does not run above worker"),
    std::string::npos);
}

TEST(Spec, TheMoreCriticalChainComesFirstOnASharedCpu)
{
  const char * body = R"(
capa:
  chains:
    control:
      target: soft
      criticality: 2
      stages:
        - {node: /ctl, policy: fifo, priority: %d, cpus: [4]}
    logging:
      target: soft
      stages:
        - {node: /log, policy: fifo, priority: 30, cpus: [4]}
)";
  char above[512];
  std::snprintf(above, sizeof above, body, 40);
  EXPECT_EQ(load_error(above), "<loaded>");

  char below[512];
  std::snprintf(below, sizeof below, body, 20);
  EXPECT_NE(load_error(below).find("more critical chain comes first"), std::string::npos);
}

TEST(Spec, AStageTakesTheHighestCriticalityOfItsChains)
{
  // /cam sits on both chains, so it is ranked with control. /log shares its cpu and must stay
  // below it even though both are listed in the logging chain.
  EXPECT_NE(
    load_error(R"(
capa:
  chains:
    control:
      target: soft
      criticality: 1
      stages:
        - {node: /cam, policy: fifo, priority: 50, cpus: [2]}
    logging:
      target: soft
      stages:
        - {node: /cam, policy: fifo, priority: 50, cpus: [2]}
        - {node: /log, policy: fifo, priority: 60, cpus: [2]}
)")
      .find("more critical chain comes first"),
    std::string::npos);
}

TEST(Spec, AHardCoreCountsWorkersNotReleaseThreads)
{
  EXPECT_EQ(
    load_error(R"(
capa:
  chains:
    c:
      target: hard
      stages:
        - {name: cam_irq, kind: release, policy: fifo, priority: 60, cpus: [2]}
        - {node: /cam, policy: fifo, priority: 55, cpus: [2]}
)"),
    "<loaded>");
}

// A node's default group and a group of its parent namespace are spelled the same. Every place a
// stage is named by its spelling would take the two for one, so the file is refused.
TEST(Spec, TwoStagesSpelledAlikeAreRefused)
{
  const std::string err = load_error(R"(
capa:
  chains:
    c:
      target: soft
      stages:
        - {node: /foo/bar, cpus: [0]}
        - {node: /foo, group: bar, cpus: [1]}
)");
  EXPECT_NE(err.find("both named /foo/bar"), std::string::npos) << err;
}

TEST(Spec, NameStagesAreNotNodes)
{
  SpecFile f(R"(
capa:
  chains:
    c:
      target: soft
      stages:
        - {name: driver_poll, policy: other}
)");
  const auto spec = must(capa::Spec::load(f.path()));
  ASSERT_NE(spec.find("driver_poll"), nullptr);
  EXPECT_EQ(spec.find("driver_poll", "x"), nullptr) << "a name stage has no group";
  EXPECT_EQ(spec.find("/driver_poll"), nullptr) << "a leading '/' looks up a node";

  EXPECT_NE(
    load_error("capa:\n  chains: {c: {target: soft, stages: [{name: /x}]}}").find("must not start"),
    std::string::npos);
  EXPECT_NE(
    load_error("capa:\n  chains: {c: {target: soft, stages: [{name: x, group: g}]}}")
      .find("is a name"),
    std::string::npos);
  EXPECT_NE(
    load_error("capa:\n  chains: {c: {target: soft, stages: [{name: x, node: /x}]}}").find("both"),
    std::string::npos);
  EXPECT_NE(
    load_error("capa:\n  chains: {c: {target: soft, stages: [{policy: other}]}}").find("neither"),
    std::string::npos);
}

TEST(Spec, ChildrenAreDeclaredPerStage)
{
  SpecFile f(R"(
capa:
  chains:
    c:
      target: soft
      stages:
        - {node: /omp, policy: fifo, priority: 20, children: inherit}
)");
  EXPECT_EQ(
    must(must(capa::Spec::load(f.path())).stage("/omp"))->opts.children, capa::Children::Inherit);

  EXPECT_NE(
    load_error("capa:\n  chains: {c: {target: soft, stages: [{node: /a, children: inherit}]}}")
      .find("would be ignored"),
    std::string::npos)
    << "inherit with no RT policy passes nothing on";
  EXPECT_NE(
    load_error(
      "capa:\n  chains: {c: {target: soft, stages: [{node: /a, external: true, children: reset}]}}")
      .find("must not carry"),
    std::string::npos);
}

TEST(Spec, TwoChainsMustAgreeOnKindAndChildren)
{
  EXPECT_NE(
    load_error(R"(
capa:
  chains:
    a:
      target: soft
      stages:
        - {node: /s, policy: fifo, priority: 20}
    b:
      target: soft
      stages:
        - {node: /s, policy: fifo, priority: 20, children: inherit}
)")
      .find("declared differently"),
    std::string::npos);
}

// ---- bind and spawn: the stage by name, from CAPA_SPEC ----

namespace
{

struct SpecEnv
{
  explicit SpecEnv(const std::string & path) { ::setenv("CAPA_SPEC", path.c_str(), 1); }
  SpecEnv(const SpecEnv &) = delete;
  auto operator=(const SpecEnv &) -> SpecEnv & = delete;
  ~SpecEnv() { ::unsetenv("CAPA_SPEC"); }
};

auto pin_spec(std::uint32_t cpu) -> std::string
{
  return "capa:\n  chains:\n    c:\n      target: soft\n      stages:\n        - node: /bind_node\n"
         "          group: work\n          cpus: [" +
         std::to_string(cpu) + "]\n";
}

}  // namespace

TEST(Bind, WithoutASpecItDoesNothing)
{
  ::unsetenv("CAPA_SPEC");
  const auto before = capa::current();
  std::thread t([] { EXPECT_TRUE(must(capa::bind("/bind_node", "work")).findings.empty()); });
  t.join();
  EXPECT_EQ(capa::current().cpus, before.cpus);
}

TEST(Bind, PutsTheCallingThreadOnItsStage)
{
  const auto allowed = capa::current().cpus;
  ASSERT_FALSE(allowed.empty());
  SpecFile f(pin_spec(allowed.back()));
  SpecEnv env(f.path());

  std::vector<std::uint32_t> got;
  std::thread t([&] {
    must(capa::bind("/bind_node", "work"));
    got = capa::current().cpus;
  });
  t.join();
  EXPECT_EQ(got, std::vector<std::uint32_t>{allowed.back()});
}

namespace
{
auto fifo_spec(const char * target) -> std::string
{
  return std::string("capa:\n  chains:\n    c:\n      target: ") + target +
         "\n      stages:\n        - node: /ask_node\n          policy: fifo\n          priority: "
         "10\n";
}

// Whether this process's record shows /ask_node asking capad.
auto asks_capad() -> bool
{
  for (const auto & h : capa::detail::held_stages()) {
    if (h.binding.node == "/ask_node" && h.binding.pid == ::getpid()) {
      return h.ask;
    }
  }
  return false;
}

auto may_set_fifo(const std::string & path) -> bool
{
  const auto spec = must(capa::Spec::load(path));
  const capa::Report rep = must(capa::preflight((*must(spec.stage("/ask_node"))).opts));
  const capa::Finding * perm = rep.find("policy-permission");
  return perm != nullptr && perm->verdict == capa::Verdict::Ok;
}
}  // namespace

// Without the permission to set its stage, the thread asks capad and waits for it. With no capad
// to answer, the stage is refused as before, soft or hard, and the request is withdrawn.
TEST(Bind, WithoutPermissionTheThreadAsksCapadAndIsRefusedWithoutAnAnswer)
{
  SpecFile f(fifo_spec("soft"));
  SpecEnv env(f.path());
  if (may_set_fifo(f.path())) {
    GTEST_SKIP() << "capa-cap:no-rtprio this thread may set SCHED_FIFO itself, so it never asks";
  }
  std::atomic<bool> refused{false};
  bool still_asks = true;
  std::thread t([&] {
    EXPECT_EQ(kind_of(capa::bind("/ask_node")), capa::ErrorKind::Failed);
    still_asks = asks_capad();
    refused = true;
  });
  bool asked = false;
  while (!refused && !asked) {
    asked = asks_capad();
    std::this_thread::sleep_for(std::chrono::milliseconds(20));
  }
  t.join();
  EXPECT_TRUE(asked) << "the thread was refused without asking capad";
  EXPECT_FALSE(still_asks);
}

TEST(Bind, ATypoIsRefusedNotIgnored)
{
  SpecFile f(pin_spec(0));
  SpecEnv env(f.path());
  std::thread t(
    [] { EXPECT_EQ(kind_of(capa::bind("/bind_node", "wrok")), capa::ErrorKind::Failed); });
  t.join();
}

TEST(Spawn, RunsTheFunctionOnlyAfterTheThreadIsSet)
{
  const auto allowed = capa::current().cpus;
  ASSERT_FALSE(allowed.empty());
  SpecFile f(pin_spec(allowed.back()));
  SpecEnv env(f.path());

  std::vector<std::uint32_t> first_look;
  std::thread t =
    must(capa::spawn("/bind_node", "work", [&] { first_look = capa::current().cpus; }));
  t.join();
  EXPECT_EQ(first_look, std::vector<std::uint32_t>{allowed.back()})
    << "the function ran before the stage was applied";
}

TEST(Spawn, ARefusalReachesTheCallerAndTheFunctionNeverRuns)
{
  SpecFile f(pin_spec(0));
  SpecEnv env(f.path());
  bool ran = false;
  EXPECT_EQ(
    kind_of(capa::spawn("/bind_node", "wrok", [&] { ran = true; })), capa::ErrorKind::Failed);
  EXPECT_FALSE(ran);
}

// The file checked the ordering when it was loaded; the per-thread report says so instead of
// asking for a control priority nobody passed.
TEST(Bind, TheReportCarriesTheFileOrderingAsChecked)
{
  SpecFile f(R"(
capa:
  chains:
    c:
      target: soft
      stages:
        - {node: /ord, group: a, policy: fifo, priority: 10}
        - {node: /ord, group: b, policy: fifo, priority: 20}
)");
  const auto spec = must(capa::Spec::load(f.path()));
  const capa::Report host = must(capa::preflight((*must(spec.stage("/ord", "a"))).opts));
  const capa::Finding * perm = host.find("policy-permission");
  ASSERT_NE(perm, nullptr);
  if (perm->verdict != capa::Verdict::Ok) {
    GTEST_SKIP() << "capa-cap:rtprio no SCHED_FIFO here";
  }

  capa::Report rep;
  std::thread t([&] { rep = must(capa::apply_checked((*must(spec.stage("/ord", "a"))))); });
  t.join();
  ASSERT_NE(rep.find("priority-order"), nullptr);
  EXPECT_EQ(rep.find("priority-order")->verdict, capa::Verdict::Ok) << rep.to_string();
}

// The user document shows chain files. A fence that no longer loads teaches a file the parser
// refuses, so every yaml fence in them is loaded here.
TEST(Docs, EveryChainFileInTheUserDocumentsLoads)
{
  int fences = 0;
  for (const char * doc : {"/api.md"}) {
    std::ifstream in(std::string(CAPA_DOCS_DIR) + doc);
    ASSERT_TRUE(in) << doc;
    std::string line;
    std::string fence;
    bool inside = false;
    while (std::getline(in, line)) {
      if (!inside && line == "```yaml") {
        inside = true;
        fence.clear();
      } else if (inside && line == "```") {
        inside = false;
        ++fences;
        SpecFile f(fence);
        EXPECT_TRUE((capa::Spec::load(f.path())).ok()) << doc << ":\n" << fence;
      } else if (inside) {
        fence += line + "\n";
      }
    }
  }
  EXPECT_GE(fences, 4) << "the document lost its examples";
}

TEST(Spec, EqualCriticalityOrDisjointCpusBindNoOrderBetweenChains)
{
  // Same criticality: neither chain comes first, so the lower-priority stage may be either.
  EXPECT_EQ(
    load_error(R"(
capa:
  chains:
    a:
      target: soft
      stages:
        - {node: /a, policy: fifo, priority: 20, cpus: [4]}
    b:
      target: soft
      stages:
        - {node: /b, policy: fifo, priority: 30, cpus: [4]}
)"),
    "<loaded>");

  // More critical but on another cpu: the two never compete.
  EXPECT_EQ(
    load_error(R"(
capa:
  chains:
    a:
      target: soft
      criticality: 5
      stages:
        - {node: /a, policy: fifo, priority: 20, cpus: [4]}
    b:
      target: soft
      stages:
        - {node: /b, policy: fifo, priority: 30, cpus: [5]}
)"),
    "<loaded>");
}

// An external stage's cpus are not in the file, so it may land next to any worker of its chain,
// and a release thread has to clear all of them.
TEST(Spec, AnExternalReleaseStageMustClearEveryWorkerOfItsChain)
{
  EXPECT_NE(
    load_error(R"(
capa:
  chains:
    c:
      target: soft
      stages:
        - {name: nic_irq, kind: release, external: true, expect_priority: 60}
        - {node: /rx, policy: fifo, priority: 55, cpus: [2]}
        - {node: /ctl, policy: fifo, priority: 70, cpus: [3]}
)")
      .find("does not run above worker /ctl"),
    std::string::npos);
}

TEST(Spec, AMatchNamesAnInterruptOrAProcessAndThread)
{
  EXPECT_EQ(
    load_error("capa:\n  chains: {c: {target: soft, stages: [{name: usb, kind: release, match: "
               "{irq: 3550000.usb}, policy: fifo, priority: 60, cpus: [2]}]}}"),
    "<loaded>");
  EXPECT_EQ(
    load_error("capa:\n  chains: {c: {target: soft, stages: [{name: rx, match: {process: cam, "
               "thread: dds.recv}, cpus: [2]}]}}"),
    "<loaded>");

  EXPECT_EQ(
    load_error("capa:\n  chains: {c: {target: soft, stages: [{name: rx, match: {arg: "
               "\"__node:=planning\", thread: recvUC}, cpus: [2]}]}}"),
    "<loaded>");
  EXPECT_EQ(
    load_error(
      "capa:\n  chains: {c: {target: soft, stages: [{name: rx, match: {process: agnocast_compon, "
      "arg: \"__node:=planning\", thread: recvUC}, cpus: [2]}]}}"),
    "<loaded>");

  for (const char * bad : {
         "{name: a, match: {irq: x, thread: y}, cpus: [2]}",          // both forms
         "{name: a, match: {process: cam}, cpus: [2]}",               // half of one
         "{name: a, match: {arg: x}, cpus: [2]}",                     // no thread
         "{name: a, match: {irq: x, arg: y}, cpus: [2]}",             // an irq has no argv
         "{name: a, match: {arg: \"a\\tb\", thread: y}, cpus: [2]}",  // not a state file field
         "{name: a, match: {irq: x, prio: 3}, cpus: [2]}",            // unknown key
         "{name: a, match: {irq: x}}",                                // nothing to set
         "{name: a, external: true, match: {irq: x}}",                // nobody sets an external one
       }) {
    EXPECT_NE(
      load_error(std::string("capa:\n  chains: {c: {target: soft, stages: [") + bad + "]}}"),
      "<loaded>")
      << bad;
  }
}

TEST(Spec, ChildrenCpusMovesResetChildrenOffTheStagesOwnCpus)
{
  EXPECT_EQ(
    load_error("capa:\n  chains: {c: {target: soft, stages: [{node: /a, cpus: [2], "
               "children_cpus: [0, 1]}]}}"),
    "<loaded>");
  for (const char * bad : {
         "{node: /a, children_cpus: [0]}",             // no cpus to move off
         "{node: /a, cpus: [2], children_cpus: [2]}",  // onto the same cpu
         "{node: /a, policy: fifo, priority: 20, cpus: [2], children: inherit, children_cpus: [0]}",
       }) {
    EXPECT_NE(
      load_error(std::string("capa:\n  chains: {c: {target: soft, stages: [") + bad + "]}}"),
      "<loaded>")
      << bad;
  }
}

// A matched stage is the daemon's to set; a thread binding it as well would give it two owners.
TEST(Bind, AMatchedStageIsRefused)
{
  SpecFile f(
    "capa:\n  chains: {c: {target: soft, stages: [{name: rx, match: {process: cam, thread: "
    "dds.recv}, cpus: [0]}]}}\n");
  const auto spec = must(capa::Spec::load(f.path()));
  std::thread t([&] {
    EXPECT_EQ(
      kind_of(capa::apply_checked((*must(spec.stage("rx"))))), capa::ErrorKind::InvalidArgument);
  });
  t.join();
}

TEST(Bind, AFailedRebindKeepsTheStageItHeld)
{
  const auto allowed = capa::current().cpus;
  ASSERT_FALSE(allowed.empty());
  SpecFile f(
    "capa:\n  chains: {c: {target: soft, stages: [{node: /rebind, group: a, cpus: [" +
    std::to_string(allowed.back()) + "]}, {node: /rebind, group: b, cpus: [1000]}]}}\n");
  const auto spec = must(capa::Spec::load(f.path()));
  std::thread t([&] {
    must(capa::apply_checked((*must(spec.stage("/rebind", "a")))));
    EXPECT_FALSE((capa::apply_checked((*must(spec.stage("/rebind", "b"))))).ok());
    std::thread other([&] {
      EXPECT_EQ(
        kind_of(capa::apply_checked((*must(spec.stage("/rebind", "a"))))),
        capa::ErrorKind::InvalidArgument);
    });
    other.join();
  });
  t.join();
}

TEST(Verify, AWindowReadsTheThreadsAndItsCpusCounters)
{
  const SpecFile file(R"(
capa:
  chains:
    a:
      target: soft
      stages:
        - {name: toucher, policy: other}
)");
  const capa::Stage stage = *must(must(capa::Spec::load(file.path())).stage("toucher"));
  std::promise<int> tid;
  std::atomic<bool> stop{false};
  std::thread t([&] {
    tid.set_value(capa::this_tid());
    // mmap, not a vector: glibc keeps a freed 1 MiB block and hands it back already faulted in.
    constexpr std::size_t kBytes = 1 << 20;
    while (!stop) {
      void * p = mmap(nullptr, kBytes, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
      if (p == MAP_FAILED) {
        return;
      }
      std::memset(p, 1, kBytes);
      munmap(p, kBytes);
      std::this_thread::yield();
    }
  });
  const int worker = tid.get_future().get();

  const auto now = capa::verify(stage, worker);
  EXPECT_EQ(now.find("thread-faults"), nullptr) << "counters need a window";
  ASSERT_NE(now.find("pi-boosted"), nullptr);
  EXPECT_EQ(now.find("pi-boosted")->verdict, capa::Verdict::Ok);
  ASSERT_NE(now.find("timerslack"), nullptr) << "another thread's needs CAP_SYS_NICE, so Unknown";

  // Past the worker's first allocations, so the window sees only what each loop does.
  std::this_thread::sleep_for(std::chrono::milliseconds(100));
  const auto window = capa::verify(stage, worker, std::chrono::milliseconds(200));
  stop = true;
  t.join();
  for (const char * id :
       {"thread-faults", "thread-migrations", "thread-preemptions", "cpu-interrupts",
        "cpu-softirqs", "cgroup-throttle"}) {
    EXPECT_NE(window.find(id), nullptr) << id << "\n" << window.to_string();
  }
  const auto * faults = window.find("thread-faults");
  ASSERT_NE(faults, nullptr);
  EXPECT_EQ(faults->detail.rfind("0 minor", 0), std::string::npos)
    << "the worker faulted in fresh pages throughout the window: " << faults->detail;
}

TEST(VerifyProcess, NamesIoUringHelperThreads)
{
  const SpecFile file(R"(
capa:
  chains:
    a:
      target: soft
      stages:
        - {name: plain, policy: other}
)");
  const capa::Spec spec = must(capa::Spec::load(file.path()));
  EXPECT_EQ(capa::verify_process(spec).find("io-uring")->verdict, capa::Verdict::Ok);

  std::promise<void> named;
  std::promise<void> done;
  std::thread t([&] {
    ::pthread_setname_np(::pthread_self(), "iou-wrk-1");
    named.set_value();
    done.get_future().wait();
  });
  named.get_future().wait();
  const auto rep = capa::verify_process(spec);
  done.set_value();
  t.join();
  ASSERT_NE(rep.find("io-uring"), nullptr);
  EXPECT_EQ(rep.find("io-uring")->verdict, capa::Verdict::Warn);
}

TEST(Spec, HoldsNamesAGroupByWhatItHolds)
{
  EXPECT_EQ(
    load_error("capa:\n  chains: {c: {target: soft, stages: [{node: /mvp, group: traj, holds: "
               "{subscription: /traj}, cpus: [2]}, {node: /mvp, group: srv, holds: "
               "{service: /mvp/set}, cpus: [2]}]}}"),
    "<loaded>");
  for (const char * bad : {
         "{node: /a, holds: {subscription: /t}}",                         // no label
         "{name: a, holds: {subscription: /t}}",                          // not a node
         "{node: /a, group: g, holds: {subscription: t}}",                // not resolved
         "{node: /a, group: g, holds: {subscription: /t, service: /s}}",  // one thing
         "{node: /a, group: g, holds: {}}",
         "{node: /a, group: g, holds: {timer: 100}}",
         "{node: /a, group: g, external: true, holds: {subscription: /t}}",
         // NOLINTNEXTLINE(bugprone-suspicious-missing-comma): one entry, split for length
         "{node: /a, group: g, holds: {subscription: /t}, match: {process: p, thread: t}, "
         "cpus: [2]}",
       }) {
    EXPECT_NE(
      load_error(std::string("capa:\n  chains: {c: {target: soft, stages: [") + bad + "]}}"),
      "<loaded>")
      << bad;
  }
  EXPECT_NE(
    load_error(
      "capa:\n  chains: {c: {target: soft, stages: [{node: /a, group: x, holds: {subscription: "
      "/t}}, {node: /a, group: y, holds: {subscription: /t}}]}}")
      .find("hold the same thing"),
    std::string::npos);
}

namespace
{
auto group(std::vector<std::string> subs, bool is_default = false) -> capa::GroupContent
{
  capa::GroupContent g;
  g.is_default = is_default;
  g.subscriptions = std::move(subs);
  return g;
}

constexpr const char * kPlanner = R"(
capa:
  chains:
    c:
      target: soft
      stages:
        - {node: /mvp, cpus: [0]}
        - {node: /mvp, group: traj, holds: {subscription: /path_optimizer/trajectory}, cpus: [0]}
        - {node: /mvp, group: by_label, cpus: [0]}
        - {node: /mvp, group: ext, external: true}
        - {node: /other, holds: {subscription: /x}, group: x, cpus: [0]}
)";
}  // namespace

// Autoware's motion_velocity_planner did its work in its eighth group; numbering groups by
// creation order named it "cg7", and one more group in the node code would move that silently.
TEST(Spec, DeclaredFindsAGroupByItsContentNotItsPosition)
{
  SpecFile f(kPlanner);
  const auto spec = must(capa::Spec::load(f.path()));
  std::vector<capa::GroupContent> groups = {
    group({"/odom"}, true), group({"/map"}), group({"/path_optimizer/trajectory"})};
  auto got = must(spec.declared("/mvp", groups));
  ASSERT_EQ(got.size(), 3u);
  ASSERT_NE(got[0], nullptr);
  EXPECT_EQ(got[0]->group, "");
  EXPECT_EQ(got[1], nullptr) << "a group no stage declares";
  ASSERT_NE(got[2], nullptr);
  EXPECT_EQ(got[2]->group, "traj");

  groups.insert(groups.begin() + 1, group({"/new"}));
  got = must(spec.declared("/mvp", groups));
  ASSERT_NE(got[3], nullptr);
  EXPECT_EQ(got[3]->group, "traj") << "one more group does not move the stage";

  EXPECT_EQ(must(spec.declared("/nobody", groups)), std::vector<const capa::Stage *>(4, nullptr));
}

TEST(Spec, DeclaredRefusesToGuess)
{
  SpecFile f(kPlanner);
  const auto spec = must(capa::Spec::load(f.path()));
  EXPECT_EQ(
    kind_of(spec.declared(
      "/mvp", {group({}, true), group({"/path_optimizer/trajectory"}),
               group({"/path_optimizer/trajectory"})})),
    capa::ErrorKind::Failed)
    << "two groups hold the subscription";
  EXPECT_EQ(
    kind_of(spec.declared("/mvp", {group({"/path_optimizer/trajectory"}, true)})),
    capa::ErrorKind::Failed)
    << "the default group is claimed by the default stage and by the holds stage";
}

TEST(Bind, BindDeclaredBindsOnlyWhatTheFileDeclares)
{
  const auto allowed = capa::current().cpus;
  ASSERT_FALSE(allowed.empty());
  ::unsetenv("CAPA_SPEC");
  std::thread([] { EXPECT_FALSE(must(capa::bind_declared("/bind_node", "work"))); }).join();

  SpecFile f(
    pin_spec(allowed.back()) +
    "        - {node: /bind_node, group: ext, external: true}\n"
    "        - {name: rx, match: {process: p, thread: t}, cpus: [0]}\n");
  SpecEnv env(f.path());
  std::vector<std::uint32_t> before;
  std::vector<std::uint32_t> after;
  std::thread([&] {
    before = capa::current().cpus;
    EXPECT_FALSE(must(capa::bind_declared("/bind_node", "wrok")));
    EXPECT_FALSE(must(capa::bind_declared("/bind_node", "ext")));
    EXPECT_FALSE(must(capa::bind_declared("rx")));
    after = capa::current().cpus;
  }).join();
  EXPECT_EQ(after, before) << "nothing undeclared was applied";

  std::thread([&] {
    const auto rep = must(capa::bind_declared("/bind_node", "work"));
    EXPECT_TRUE(rep.has_value());
    after = capa::current().cpus;
  }).join();
  EXPECT_EQ(after, std::vector<std::uint32_t>{allowed.back()});
}

TEST(Spec, ChainsSitUnderCapaBesideOrmasRules)
{
  const std::string chain = "  chains: {c: {target: soft, stages: [{node: /a}]}}\n";
  EXPECT_EQ(load_error("capa:\n" + chain + "orma:\n  topic_hz_min: []\n"), "<loaded>");
  EXPECT_NE(load_error(chain.substr(2)).find("chains moved under capa:"), std::string::npos);
  EXPECT_NE(
    load_error("capa:\n" + chain + "cpaa: {}\n").find("unknown key 'cpaa' in the file root"),
    std::string::npos);
  EXPECT_NE(
    load_error("capa:\n" + chain + "  interval: 1\n").find("unknown key 'interval' in capa"),
    std::string::npos);
}

// yaml-cpp reports through exceptions, and one thrown outside the parsing loop would leave load().
TEST(Spec, AKeyThatIsNoStringIsAnErrorRatherThanAnException)
{
  SpecFile f("[a, b]: 1\ncapa: {chains: {}}\n");
  EXPECT_EQ(kind_of(capa::Spec::load(f.path())), capa::ErrorKind::Failed);
}

namespace
{
// Chains `a` (40 ms) and `b` (100 ms) of one stage each on `cpus`, both at priority 20.
auto deadline_spec(const std::string & cpus) -> std::string
{
  std::string out = "capa:\n  chains:\n";
  for (const auto & [name, ms] : {std::pair<std::string, int>{"a", 40}, {"b", 100}}) {
    out += "    " + name + ":\n      target: soft\n      deadline_ms: " + std::to_string(ms) +
           "\n      stages:\n        - {node: /" + name + ", policy: fifo, priority: 20" + cpus +
           "}\n";
  }
  return out;
}

auto deadline_error(const std::string & chain, const std::string & stages) -> std::string
{
  return load_error("capa:\n  chains:\n    c:\n" + chain + "      stages:\n" + stages);
}
}  // namespace

TEST(Deadline, AStepIsATenthOfTheLongestDeadlineOnTheCpusShared)
{
  SpecFile f(deadline_spec(", cpus: [2]") + R"(    far:
      target: soft
      deadline_ms: 500
      stages:
        - {node: /far, policy: fifo, priority: 20, cpus: [3]}
        - {name: lidar_irq, kind: release, policy: fifo, priority: 60, cpus: [3]}
        - {node: /log, policy: other}
)");
  const auto spec = must(capa::Spec::load(f.path()));
  const auto of = [&](const char * node) {
    const capa::Stage * s = spec.find(node);
    return std::pair(s->deadline.count(), s->deadline_step);
  };
  using std::chrono::milliseconds;
  EXPECT_EQ(
    of("/a"), std::pair(milliseconds(40).count(), std::chrono::nanoseconds(milliseconds(10))));
  EXPECT_EQ(
    of("/b"), std::pair(milliseconds(100).count(), std::chrono::nanoseconds(milliseconds(10))));
  EXPECT_EQ(
    of("/far"), std::pair(milliseconds(500).count(), std::chrono::nanoseconds(milliseconds(50))));
  EXPECT_EQ(of("/log").first, 0) << "it has no priority to move";
  EXPECT_EQ(of("lidar_irq").first, 0) << "a release thread stays above all it feeds";
}

// /mid meets /a on one cpu and /b on the other, so all three compare levels.
TEST(Deadline, AStepReachesStagesThatMeetThroughAThird)
{
  SpecFile f(R"(
capa:
  chains:
    a:
      target: soft
      deadline_ms: 40
      stages: [{node: /a, policy: fifo, priority: 20, cpus: [1]}]
    mid:
      target: soft
      deadline_ms: 50
      stages: [{node: /mid, policy: fifo, priority: 20, cpus: [1, 2]}]
    b:
      target: soft
      deadline_ms: 100
      stages: [{node: /b, policy: fifo, priority: 20, cpus: [2]}]
)");
  const auto spec = must(capa::Spec::load(f.path()));
  for (const char * node : {"/a", "/mid", "/b"}) {
    EXPECT_EQ(spec.find(node)->deadline_step, std::chrono::milliseconds(10)) << node;
    EXPECT_EQ(spec.find(node)->deadline_group, 0) << node;
  }
}

TEST(Deadline, AStageOnTwoChainsTakesTheShorterOne)
{
  SpecFile f(R"(
capa:
  chains:
    long:
      target: soft
      deadline_ms: 100
      stages: [{node: /cam, policy: fifo, priority: 20}]
    short:
      target: soft
      deadline_ms: 40
      stages: [{node: /cam, policy: fifo, priority: 20}]
    longer:
      target: soft
      deadline_ms: 80
      stages: [{node: /cam, policy: fifo, priority: 20}]
    none:
      target: soft
      stages: [{node: /cam, policy: fifo, priority: 20}]
)");
  EXPECT_EQ(must(capa::Spec::load(f.path())).find("/cam")->deadline, std::chrono::milliseconds(40));
}

TEST(Deadline, TheFileRefusesWhatWouldNotOrderFrames)
{
  const std::string soft = "      target: soft\n      deadline_ms: 50\n";
  const std::string one = "        - {node: /a, policy: fifo, priority: 20, cpus: [2]}\n";
  const auto refused = [&](
                         const std::string & chain, const std::string & stages, const char * why) {
    const std::string err = deadline_error(chain, stages);
    EXPECT_NE(err.find(why), std::string::npos) << err;
  };
  EXPECT_EQ(deadline_error(soft, one), "<loaded>");
  refused("      target: soft\n      deadline_ms: 0\n", one, "more than 0");
  refused("      target: hard\n      deadline_ms: 50\n", one, "declare the chain soft");
  refused(soft, "        - {node: /a, policy: rr, priority: 20}\n", "Use fifo");
  refused(soft, "        - {node: /a, policy: fifo, priority: 6}\n", "give it 7 or more");
  EXPECT_EQ(deadline_error(soft, "        - {node: /a, policy: fifo, priority: 7}\n"), "<loaded>");
  refused(soft, "        - {node: /a, policy: other}\n", "no worker");
  refused(
    soft, "        - {node: /a, policy: fifo, priority: 20, children: inherit}\n",
    "children: inherit");
  // Two priorities would order them before their deadlines do; apart they never meet.
  refused(
    soft, one + "        - {node: /b, policy: fifo, priority: 21, cpus: [2]}\n", "same priority");
  EXPECT_EQ(
    deadline_error(soft, one + "        - {node: /b, policy: fifo, priority: 21, cpus: [3]}\n"),
    "<loaded>");
}

// The other rules hold for every priority a stage may take, not only its own.
TEST(Deadline, TheOrderRulesCountTheLowestPriority)
{
  const auto err = [](int critical) {
    return load_error(
      "capa:\n  chains:\n    high:\n      target: soft\n      criticality: 1\n"
      "      deadline_ms: 50\n      stages: [{node: /h, policy: fifo, priority: " +
      std::to_string(critical) +
      "}]\n    low:\n      target: soft\n      deadline_ms: 80\n"
      "      stages: [{node: /l, policy: fifo, priority: 20}]\n");
  };
  EXPECT_NE(err(26).find("/h (20 to 26)"), std::string::npos) << err(26);
  EXPECT_EQ(err(27), "<loaded>");

  // An external upstream stage above 14 would preempt the worker at 14 to 20, and one at 14 runs
  // inside its band.
  const auto flow = [](int upstream) {
    return deadline_error(
      "      target: soft\n      deadline_ms: 50\n",
      "        - {name: driver, external: true, expect_priority: " + std::to_string(upstream) +
        "}\n        - {node: /a, policy: fifo, priority: 20}\n");
  };
  EXPECT_NE(flow(15).find("runs above /a (14 to 20)"), std::string::npos) << flow(15);
  EXPECT_NE(flow(14).find("driver (14) runs inside the band of /a (14 to 20)"), std::string::npos)
    << flow(14);
  EXPECT_EQ(flow(13), "<loaded>");
}

// Every process that loads the file gives a stage the same capa_edf group: the stages that compare
// deadlines with each other, numbered in file order.
TEST(Deadline, StagesThatCompareDeadlinesShareAGroupNumber)
{
  SpecFile f(R"(
capa:
  chains:
    a:
      target: soft
      deadline_ms: 40
      stages:
        - {node: /a, policy: fifo, priority: 20, cpus: [1]}
        - {node: /cam, policy: fifo, priority: 20, cpus: [1]}
    b:
      target: soft
      deadline_ms: 100
      stages:
        - {node: /b, policy: fifo, priority: 20, cpus: [2]}
        - {node: /log, policy: other}
    c:
      target: soft
      deadline_ms: 60
      stages:
        - {node: /cam, policy: fifo, priority: 20, cpus: [1]}
        - {node: /c, policy: fifo, priority: 20, cpus: [1]}
    d:
      target: soft
      criticality: 1
      deadline_ms: 50
      stages:
        - {name: irq, kind: release, external: true, expect_priority: 40}
        - {node: /d, policy: fifo, priority: 30, cpus: [2]}
)");
  const auto groups = [&] {
    const auto spec = must(capa::Spec::load(f.path()));
    std::vector<std::pair<std::string, int>> out;
    for (const auto & s : spec.stages()) {
      out.emplace_back(capa::detail::stage_name(s), s.deadline_group);
    }
    return out;
  };
  const std::vector<std::pair<std::string, int>> want{
    {"/a", 0}, {"/cam", 0}, {"/b", 1}, {"/log", -1}, {"/c", 0}, {"irq", -1}, {"/d", 2}};
  EXPECT_EQ(groups(), want) << "/cam sits on two chains, /d has another priority";
  EXPECT_EQ(groups(), want);
}

// /a and /c share no cpu but meet through /b, so their group runs on two.
TEST(Deadline, AGroupCountsTheCpusItsStagesPin)
{
  SpecFile f(R"(
capa:
  chains:
    a:
      target: soft
      deadline_ms: 40
      stages:
        - {node: /a, policy: fifo, priority: 20, cpus: [1]}
        - {node: /b, policy: fifo, priority: 20, cpus: [1, 2]}
        - {node: /c, policy: fifo, priority: 20, cpus: [2]}
    d:
      target: soft
      deadline_ms: 50
      stages:
        - {node: /d, policy: fifo, priority: 20, cpus: [4]}
        - {node: /e, policy: fifo, priority: 20, cpus: [4]}
    f:
      target: soft
      criticality: 1
      deadline_ms: 60
      stages:
        - {node: /f, policy: fifo, priority: 40}
        - {node: /log, policy: other}
)");
  const auto spec = must(capa::Spec::load(f.path()));
  std::vector<std::pair<std::string, int>> got;
  for (const auto & s : spec.stages()) {
    got.emplace_back(s.node, s.deadline_group_cpus);
  }
  const std::vector<std::pair<std::string, int>> want{{"/a", 2}, {"/b", 2}, {"/c", 2},  {"/d", 1},
                                                      {"/e", 1}, {"/f", 0}, {"/log", 0}};
  EXPECT_EQ(got, want) << "/f pins no cpu, /log has no group";
}

TEST(Deadline, AScopeRunsTheThreadByTheTimeLeft)
{
  using namespace std::chrono_literals;
  SpecFile f(deadline_spec(""));
  SpecEnv env(f.path());
  const auto spec = must(capa::Spec::load(f.path()));
  if (
    must(capa::preflight(spec.find("/a")->opts)).find("policy-permission")->verdict !=
    capa::Verdict::Ok) {
    GTEST_SKIP() << "capa-cap:rtprio no SCHED_FIFO here";
  }
  std::vector<int> at;
  std::vector<std::optional<std::chrono::nanoseconds>> left;
  const auto run = [&](std::chrono::nanoseconds age) {
    const capa::DeadlineScope scope(age);
    at.push_back(capa::current().priority);
    left.push_back(scope.left());
  };
  std::thread([&] {
    must(capa::bind("/a"));
    run(0ms);     // 40 left: four steps of 10
    run(11ms);    // 29
    run(35ms);    // 5
    run(50ms);    // late
    run(-300ms);  // stamped ahead of this clock
    {
      const capa::DeadlineScope outer(15ms);  // 25 left
      run(50ms);
      at.push_back(capa::current().priority);
      const auto rep = capa::verify(*spec.find("/a"), capa::this_tid());
      EXPECT_EQ(rep.find("observed-priority")->verdict, capa::Verdict::Ok) << rep.to_string();
      EXPECT_EQ(rep.find("pi-boosted")->verdict, capa::Verdict::Ok) << rep.to_string();
    }
    const capa::ThreadState after = capa::current();
    EXPECT_EQ(after.priority, 20);
    EXPECT_TRUE(after.reset_on_fork) << "children would start at the stage's priority";
    must(capa::bind("/b"));
    run(0ms);   // 100 left
    run(75ms);  // 25, as many steps below as /a with 25 left
  }).join();
  EXPECT_EQ(at, (std::vector<int>{16, 18, 20, 20, 16, 20, 18, 16, 18}));
  EXPECT_EQ(left[1], 29ms);
  EXPECT_EQ(left[3], -10ms);
}

// Two threads on one cpu: `/a` computes a frame when one of `/b` comes. The one with less time left
// to its deadline ends first, whichever came first. The deadlines are 40 and 100 ms.
TEST(Deadline, OnOneCpuTheFrameWithLessTimeLeftEndsFirst)
{
  using namespace std::chrono_literals;
  const std::string cpu = std::to_string(capa::current().cpus.back());
  SpecFile f(deadline_spec(", cpus: [" + cpu + "]"));
  SpecEnv env(f.path());
  if (
    must(capa::preflight(must(capa::Spec::load(f.path())).find("/a")->opts))
      .find("policy-permission")
      ->verdict != capa::Verdict::Ok) {
    GTEST_SKIP() << "capa-cap:rtprio no SCHED_FIFO here";
  }
  const auto cpu_time = [] {
    timespec t{};
    ::clock_gettime(CLOCK_THREAD_CPUTIME_ID, &t);
    return std::chrono::seconds(t.tv_sec) + std::chrono::nanoseconds(t.tv_nsec);
  };
  // The order the two frames ended in, for frames of these ages.
  const auto order = [&](std::chrono::milliseconds age_a, std::chrono::milliseconds age_b) {
    std::mutex m;
    std::string ended;
    std::promise<void> a_runs;
    std::promise<void> b_bound;
    const auto frame = [&](std::chrono::milliseconds age, char name, std::promise<void> * began) {
      const capa::DeadlineScope scope(age);
      if (began != nullptr) {
        began->set_value();
      }
      for (const auto end = cpu_time() + 20ms; cpu_time() < end;) {
      }
      const std::lock_guard<std::mutex> lk(m);
      ended += name;
    };
    std::thread b([&] {
      must(capa::bind("/b"));
      b_bound.set_value();
      a_runs.get_future().wait();
      frame(age_b, 'b', nullptr);
    });
    b_bound.get_future().wait();
    std::thread a([&] {
      must(capa::bind("/a"));
      frame(age_a, 'a', &a_runs);
    });
    a.join();
    b.join();
    return ended;
  };
  for (int i = 0; i < 20; ++i) {
    EXPECT_EQ(order(0ms, 90ms), "ba") << "40 ms against 10: b takes the cpu from a";
    EXPECT_EQ(order(25ms, 0ms), "ab") << "15 ms against 100: b waits, though it woke higher";
    EXPECT_EQ(order(5ms, 63ms), "ab") << "35 ms against 37, one level: the first there goes on";
  }
}

// verify() reads the thread in steps while it moves between its levels. None of them is a boost.
TEST(Deadline, VerifyFromOutsideFindsAMovingThreadAsDeclared)
{
  using namespace std::chrono_literals;
  SpecFile f(deadline_spec(""));
  SpecEnv env(f.path());
  const auto spec = must(capa::Spec::load(f.path()));
  if (
    must(capa::preflight(spec.find("/a")->opts)).find("policy-permission")->verdict !=
    capa::Verdict::Ok) {
    GTEST_SKIP() << "capa-cap:rtprio no SCHED_FIFO here";
  }
  std::atomic<int> tid{0};
  std::atomic<bool> stop{false};
  std::thread mover([&] {
    must(capa::bind("/a"));
    tid = capa::this_tid();
    while (!stop) {
      {
        const capa::DeadlineScope scope(0ms);
        std::this_thread::sleep_for(30us);
      }
      std::this_thread::sleep_for(30us);
    }
  });
  while (tid == 0) {
    std::this_thread::sleep_for(1ms);
  }
  for (int i = 0; i < 2000; ++i) {
    const auto rep = capa::verify(*spec.find("/a"), tid);
    for (const char * id : {"observed-priority", "pi-boosted"}) {
      if (rep.find(id)->verdict != capa::Verdict::Ok) {
        ADD_FAILURE() << rep.to_string();
        i = 2000;
      }
    }
  }
  stop = true;
  mover.join();
}

namespace
{
// Sets a variable of edf_test_util.hpp and puts it back on exit: unsetting it would let a later
// test of this process open /dev/capa_edf, which the process then keeps.
class EnvValue
{
public:
  EnvValue(const char * name, const std::string & value) : name_(name)
  {
    if (const char * was = std::getenv(name)) {
      before_ = was;
    }
    ::setenv(name, value.c_str(), 1);
  }
  EnvValue(const EnvValue &) = delete;
  auto operator=(const EnvValue &) -> EnvValue & = delete;
  ~EnvValue()
  {
    if (before_) {
      ::setenv(name_, before_->c_str(), 1);
    } else {
      ::unsetenv(name_);
    }
  }

private:
  const char * name_;
  std::optional<std::string> before_;
};

struct EdfDeviceEnv : EnvValue
{
  explicit EdfDeviceEnv(const std::string & path) : EnvValue("CAPA_EDF_DEVICE", path) {}
};

// A directory of its own for the shared tables, so no other process's jobs are in them.
class TableDir
{
public:
  TableDir()
  : path_(::testing::TempDir() + "capa_edf_" + std::to_string(::getpid())),
    env_("CAPA_EDF_DIR", path_)
  {
    std::filesystem::create_directory(path_);
  }
  TableDir(const TableDir &) = delete;
  auto operator=(const TableDir &) -> TableDir & = delete;
  ~TableDir() { std::filesystem::remove_all(path_); }
  [[nodiscard]] auto path() const -> const std::string & { return path_; }

private:
  std::string path_;
  EnvValue env_;
};

auto may_set_fifo(const capa::Stage & stage) -> bool
{
  return must(capa::preflight(stage.opts)).find("policy-permission")->verdict == capa::Verdict::Ok;
}

auto priority_of(pid_t tid) -> int
{
  sched_param p{};
  ::sched_getparam(tid, &p);
  return p.sched_priority;
}

// The finding of binding `/a` and the priorities the thread runs at in a scope 0 ms old and after.
auto bound_levels() -> std::pair<capa::Finding, std::vector<int>>
{
  std::pair<capa::Finding, std::vector<int>> out;
  std::thread([&] {
    const auto rep = must(capa::bind("/a"));
    if (const capa::Finding * f = rep.find("deadline-order")) {
      out.first = *f;
    }
    {
      const capa::DeadlineScope scope(std::chrono::milliseconds(0));
      out.second.push_back(capa::current().priority);
    }
    out.second.push_back(capa::current().priority);
  }).join();
  return out;
}
}  // namespace

TEST(Deadline, WithoutTheModuleTheThreadSetsItsOwnLevels)
{
  SpecFile f(deadline_spec(""));
  SpecEnv env(f.path());
  const std::string missing = f.path() + ".no_capa_edf";
  EdfDeviceEnv device(missing);
  if (
    must(capa::preflight(must(capa::Spec::load(f.path())).find("/a")->opts))
      .find("policy-permission")
      ->verdict != capa::Verdict::Ok) {
    GTEST_SKIP() << "capa-cap:rtprio no SCHED_FIFO here";
  }
  const auto [finding, levels] = bound_levels();
  EXPECT_EQ(finding.verdict, capa::Verdict::Info) << finding.detail;
  EXPECT_EQ(
    finding.detail, "no " + missing +
                      ": five levels set by the thread itself; the group may run on any cpu: "
                      "threads at one level on different cpus are not ordered against each other");
  EXPECT_EQ(levels, (std::vector<int>{16, 20}));
}

// The finding says how many cpus the group runs on when it is more than one.
TEST(Deadline, ABindSaysWhenItsGroupRunsOnSeveralCpus)
{
  const auto allowed = capa::current().cpus;
  if (allowed.size() < 2) {
    GTEST_SKIP() << "needs two cpus";
  }
  const std::string one = std::to_string(allowed[0]);
  const std::string both = one + ", " + std::to_string(allowed[1]);
  const auto bound = [&](const std::string & b_cpus) {
    SpecFile f(
      "capa:\n  chains:\n    c:\n      target: soft\n      deadline_ms: 50\n      stages:\n"
      "        - {node: /a, policy: fifo, priority: 20, cpus: [" +
      one + "]}\n        - {node: /b, policy: fifo, priority: 20, cpus: [" + b_cpus + "]}\n");
    SpecEnv env(f.path());
    EdfDeviceEnv device(f.path() + ".no_capa_edf");
    const auto spec = must(capa::Spec::load(f.path()));
    const capa::Stage & a = *spec.find("/a");
    if (must(capa::preflight(a.opts)).find("policy-permission")->verdict != capa::Verdict::Ok) {
      return std::tuple(capa::Finding{}, 0, std::string());
    }
    return std::tuple(bound_levels().first, a.deadline_group_cpus, f.path() + ".no_capa_edf");
  };
  const TableDir tables;
  const auto [on_one, one_count, missing] = bound(one);
  if (missing.empty()) {
    GTEST_SKIP() << "capa-cap:rtprio no SCHED_FIFO here";
  }
  EXPECT_EQ(on_one.verdict, capa::Verdict::Ok);
  EXPECT_EQ(on_one.detail.find("no " + missing + ": shared table " + tables.path() + "/"), 0U)
    << on_one.detail;
  EXPECT_EQ(one_count, 1);

  const auto [on_two, two_count, missing_too] = bound(both);
  EXPECT_EQ(on_two.verdict, capa::Verdict::Info);
  EXPECT_EQ(
    on_two.detail, "no " + missing_too +
                     ": five levels set by the thread itself; the group runs on 2 cpus: threads "
                     "at one level on different cpus are not ordered against each other");
  EXPECT_EQ(two_count, 2);
}

// Eight threads on one cpu start in an order unlike that of their deadlines. Each works until all
// have started, so the order they end in is the order the priorities give, the shared ones
// included.
TEST(Deadline, TheSharedTableRunsManyJobsInTheExactOrder)
{
  using namespace std::chrono_literals;
  if (capa::current().cpus.size() < 2) {
    GTEST_SKIP() << "needs two cpus";
  }
  const std::string cpu = std::to_string(capa::current().cpus.back());
  // The deadlines, 1 s apart so that no stall changes them, in the order the jobs start in: new
  // ones first, last and between.
  const std::array<int, 8> due{5000, 4000, 6000, 1000, 2000, 8000, 7000, 3000};
  std::string text = "capa:\n  chains:\n";
  for (const int ms : due) {
    const std::string n = std::to_string(ms);
    text += "    c" + n + ":\n      target: soft\n      deadline_ms: " + n +
            "\n      stages:\n        - {node: /n" + n + ", policy: fifo, priority: 20, cpus: [" +
            cpu + "]}\n";
  }
  SpecFile f(text);
  SpecEnv env(f.path());
  const TableDir tables;
  if (!may_set_fifo(*must(capa::Spec::load(f.path())).find("/n1000"))) {
    GTEST_SKIP() << "capa-cap:rtprio no SCHED_FIFO here";
  }
  for (int round = 0; round < 10; ++round) {
    std::atomic<std::size_t> bound{0};
    std::atomic<std::size_t> turn{0};
    std::atomic<std::size_t> ended{0};
    std::array<std::atomic<pid_t>, 8> tids{};
    std::array<int, 8> order{};
    std::vector<std::thread> threads;
    threads.reserve(due.size());
    for (std::size_t i = 0; i < due.size(); ++i) {
      threads.emplace_back([&, i] {
        must(capa::bind("/n" + std::to_string(due[i])));
        tids[i] = capa::this_tid();
        ++bound;
        while (turn.load() != i + 1) {
          std::this_thread::sleep_for(100us);
        }
        const capa::DeadlineScope scope(0ms);
        while (turn.load() <= due.size()) {
        }
        order[ended++] = due[i];
      });
    }
    while (bound.load() != due.size()) {
      std::this_thread::yield();
    }
    for (std::size_t i = 0; i < due.size(); ++i) {
      turn = i + 1;
      while (priority_of(tids[i]) == 20) {
        std::this_thread::yield();
      }
    }
    std::vector<int> at;
    for (const std::size_t i : {3, 4, 7, 1, 0, 2, 6, 5}) {  // by deadline
      at.push_back(priority_of(tids[i]));
    }
    turn = due.size() + 1;
    for (std::thread & t : threads) {
      t.join();
    }
    EXPECT_EQ(std::vector<int>(at.begin(), at.begin() + 4), (std::vector<int>{19, 18, 17, 16}));
    EXPECT_TRUE(std::is_sorted(at.rbegin(), at.rend())) << ::testing::PrintToString(at);
    EXPECT_GE(at.back(), 14);
    EXPECT_TRUE(std::is_sorted(order.begin(), order.end())) << ::testing::PrintToString(order);
  }
  EXPECT_EQ(capa::deadline_order_fallbacks(), 0U);
}

// A process killed in the middle of its job no longer counts, and the others go on by the table.
TEST(Deadline, TheSharedTableDropsTheJobOfAKilledProcess)
{
  using namespace std::chrono_literals;
  SpecFile f(deadline_spec(", cpus: [" + std::to_string(capa::current().cpus.back()) + "]"));
  SpecEnv env(f.path());
  const TableDir tables;
  if (!may_set_fifo(*must(capa::Spec::load(f.path())).find("/a"))) {
    GTEST_SKIP() << "capa-cap:rtprio no SCHED_FIFO here";
  }
  std::array<int, 2> started{};
  ASSERT_EQ(::pipe(started.data()), 0);
  const pid_t pid = ::fork();
  ASSERT_GE(pid, 0);
  if (pid == 0) {
    must(capa::bind("/a"));
    const capa::DeadlineScope scope(0ms);  // 40 ms left, /b has 100
    if (::write(started[1], "x", 1) != 1) {
      std::_Exit(1);
    }
    while (true) {
      ::pause();
    }
  }
  char c = 0;
  ASSERT_EQ(::read(started[0], &c, 1), 1);
  ::close(started[0]);
  ::close(started[1]);
  std::vector<int> at;
  std::thread([&] {
    must(capa::bind("/b"));
    const auto run = [&] {
      const capa::DeadlineScope scope(0ms);
      at.push_back(capa::current().priority);
    };
    run();
    ::kill(pid, SIGKILL);
    ::waitpid(pid, nullptr, 0);
    run();
    at.push_back(capa::current().priority);
  }).join();
  EXPECT_EQ(at, (std::vector<int>{18, 19, 20})) << "behind /a's job, then alone, then waiting";
  EXPECT_EQ(capa::deadline_order_fallbacks(), 0U);
}

// systemd-logind removes a user's files in /dev/shm at logout while its nodes may run on: the
// threads already bound go to the table that the next one to bind makes.
TEST(Deadline, ThreadsOfARemovedSharedTableJoinTheNewOne)
{
  using namespace std::chrono_literals;
  SpecFile f(deadline_spec(", cpus: [" + std::to_string(capa::current().cpus.back()) + "]"));
  SpecEnv env(f.path());
  const TableDir tables;
  if (!may_set_fifo(*must(capa::Spec::load(f.path())).find("/a"))) {
    GTEST_SKIP() << "capa-cap:rtprio no SCHED_FIFO here";
  }
  std::array<int, 2> up{};
  std::array<int, 2> go{};
  ASSERT_EQ(::pipe(up.data()), 0);
  ASSERT_EQ(::pipe(go.data()), 0);
  // Before this process maps the table, which the child would inherit.
  const pid_t pid = ::fork();
  ASSERT_GE(pid, 0);
  if (pid == 0) {
    ::close(go[1]);
    char c = 0;
    if (::read(go[0], &c, 1) != 1 || !capa::bind("/a")) {
      std::_Exit(1);
    }
    c = 1;
    if (::write(up[1], &c, 1) != 1 || ::read(go[0], &c, 1) != 1) {
      std::_Exit(1);
    }
    const capa::DeadlineScope scope(0ms);
    c = static_cast<char>(capa::current().priority);
    const bool told = ::write(up[1], &c, 1) == 1;
    std::_Exit(told && ::read(go[0], &c, 1) == 0 ? 0 : 1);
  }
  ::close(go[0]);
  ::close(up[1]);
  const auto ask = [&] {
    char c = 0;
    EXPECT_EQ(::write(go[1], &c, 1), 1);
    EXPECT_EQ(::read(up[0], &c, 1), 1);
    return static_cast<int>(c);
  };
  std::thread([&] {
    must(capa::bind("/b"));
    for (const auto & e : std::filesystem::directory_iterator(tables.path())) {
      std::filesystem::remove(e.path());
    }
    EXPECT_EQ(ask(), 1) << "/a is bound";
    const capa::DeadlineScope scope(0ms);
    EXPECT_EQ(capa::current().priority, 19);
    EXPECT_EQ(ask(), 19) << "/a's job";
    EXPECT_EQ(capa::current().priority, 18) << "behind /a's job";
  }).join();
  ::close(go[1]);
  ::close(up[0]);
  ::waitpid(pid, nullptr, 0);
  EXPECT_EQ(capa::deadline_order_fallbacks(), 0U);
}

// A node that is stopped and started again, more times than the table has slots: each time it takes
// a place, its job counts, and once it is gone, killed in its job or ended by itself, the job does
// not.
TEST(Deadline, AProcessStartedAgainTakesItsPlaceInTheSharedTable)
{
  using namespace std::chrono_literals;
  SpecFile f(deadline_spec(", cpus: [" + std::to_string(capa::current().cpus.back()) + "]"));
  SpecEnv env(f.path());
  const TableDir tables;
  if (!may_set_fifo(*must(capa::Spec::load(f.path())).find("/a"))) {
    GTEST_SKIP() << "capa-cap:rtprio no SCHED_FIFO here";
  }
  std::thread([&] {
    must(capa::bind("/b"));
    const auto own = [] {
      const capa::DeadlineScope scope(0ms);
      return capa::current().priority;
    };
    for (int round = 0; round < 200; ++round) {
      std::array<int, 2> up{};
      std::array<int, 2> go{};
      ASSERT_EQ(::pipe(up.data()), 0);
      ASSERT_EQ(::pipe(go.data()), 0);
      const pid_t pid = ::fork();
      ASSERT_GE(pid, 0);
      if (pid == 0) {
        ::close(go[1]);
        const auto rep = must(capa::bind("/a"));
        {
          const capa::DeadlineScope scope(0ms);
          const bool exact = rep.find("deadline-order")->verdict == capa::Verdict::Ok;
          const char at = static_cast<char>(exact ? capa::current().priority : 0);
          char c = 0;
          if (::write(up[1], &at, 1) != 1 || ::read(go[0], &c, 1) != 0) {
            std::_Exit(1);
          }
        }
        std::_Exit(0);
      }
      ::close(up[1]);
      ::close(go[0]);
      char at = 0;
      ASSERT_EQ(::read(up[0], &at, 1), 1) << "round " << round;
      EXPECT_EQ(at, 19) << "round " << round;
      EXPECT_EQ(own(), 18) << "round " << round << ": behind /a's job";
      if (round % 2 == 0) {
        ::kill(pid, SIGKILL);
      }
      ::close(go[1]);
      ::waitpid(pid, nullptr, 0);
      ::close(up[0]);
      ASSERT_EQ(own(), 19) << "round " << round << ": /a is gone";
    }
  }).join();
  EXPECT_EQ(capa::deadline_order_fallbacks(), 0U);
}

// A child forked inside a scope has no part in the table: neither its scope's end nor its exit
// takes the parent's job out.
TEST(Deadline, AForkedChildLeavesTheParentsJobInTheSharedTable)
{
  using namespace std::chrono_literals;
  SpecFile f(deadline_spec(", cpus: [" + std::to_string(capa::current().cpus.back()) + "]"));
  SpecEnv env(f.path());
  const TableDir tables;
  if (!may_set_fifo(*must(capa::Spec::load(f.path())).find("/a"))) {
    GTEST_SKIP() << "capa-cap:rtprio no SCHED_FIFO here";
  }
  int behind = 0;
  std::vector<int> own;
  std::thread([&] {
    must(capa::bind("/a"));
    const capa::DeadlineScope scope(0ms);
    const pid_t pid = ::fork();
    if (pid == 0) {
      {
        const capa::DeadlineScope inner(0ms);
      }
      std::_Exit(0);
    }
    ::waitpid(pid, nullptr, 0);
    std::thread([&] {
      must(capa::bind("/b"));
      const capa::DeadlineScope b(0ms);
      behind = capa::current().priority;
    }).join();
    own.push_back(capa::current().priority);
    {
      const capa::DeadlineScope inner(30ms);
      own.push_back(capa::current().priority);
    }
    own.push_back(capa::current().priority);
  }).join();
  EXPECT_EQ(behind, 18);
  EXPECT_EQ(own, (std::vector<int>{19, 19, 19}));
}

TEST(Deadline, WithoutASharedTableTheThreadSetsItsOwnLevels)
{
  SpecFile f(deadline_spec(", cpus: [" + std::to_string(capa::current().cpus.back()) + "]"));
  SpecEnv env(f.path());
  const EnvValue dir("CAPA_EDF_DIR", f.path() + ".no_dir");
  if (!may_set_fifo(*must(capa::Spec::load(f.path())).find("/a"))) {
    GTEST_SKIP() << "capa-cap:rtprio no SCHED_FIFO here";
  }
  const auto [finding, levels] = bound_levels();
  EXPECT_EQ(finding.verdict, capa::Verdict::Warn);
  EXPECT_NE(
    finding.detail.find(
      "no shared table: No such file or directory: five levels set by the thread itself"),
    std::string::npos)
    << finding.detail;
  EXPECT_EQ(levels, (std::vector<int>{16, 20}));
  EXPECT_EQ(capa::deadline_order_fallbacks(), 0U);
}

// A device that opens but refuses REGISTER leaves the thread on its own levels, which is no
// fallback at run time. In a child, since the process keeps the device open once it opened.
TEST(Deadline, ARefusedRegistrationLeavesTheThreadOnItsOwnLevels)
{
  SpecFile f(deadline_spec(""));
  SpecEnv env(f.path());
  if (
    must(capa::preflight(must(capa::Spec::load(f.path())).find("/a")->opts))
      .find("policy-permission")
      ->verdict != capa::Verdict::Ok) {
    GTEST_SKIP() << "capa-cap:rtprio no SCHED_FIFO here";
  }
  const pid_t pid = ::fork();
  ASSERT_GE(pid, 0);
  if (pid == 0) {
    EdfDeviceEnv device("/dev/null");
    const auto [finding, levels] = bound_levels();
    const bool ok = finding.verdict == capa::Verdict::Warn &&
                    finding.detail.find("capa_edf group 0, top 19: ") == 0 &&
                    levels == std::vector<int>{16, 20} && capa::deadline_order_fallbacks() == 0;
    if (!ok) {
      std::fprintf(stderr, "%s, levels %zu\n", finding.detail.c_str(), levels.size());
    }
    std::_Exit(ok ? 0 : 1);
  }
  int status = 0;
  ASSERT_EQ(::waitpid(pid, &status, 0), pid);
  EXPECT_TRUE(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

// The module runs jobs below the stage's priority and reorders through one more.
TEST(Deadline, VerifyTakesTheWholeBandAsDeclared)
{
  SpecFile f(deadline_spec(""));
  const auto spec = must(capa::Spec::load(f.path()));
  const capa::Stage & a = *spec.find("/a");
  if (must(capa::preflight(a.opts)).find("policy-permission")->verdict != capa::Verdict::Ok) {
    GTEST_SKIP() << "capa-cap:rtprio no SCHED_FIFO here";
  }
  std::vector<capa::Verdict> got;
  std::thread([&] {
    for (int priority : {20, 14, 13, 21}) {
      capa::Options o = a.opts;
      o.priority = priority;
      must(capa::detail::apply(o));
      got.push_back(capa::verify(a, capa::this_tid()).find("observed-priority")->verdict);
    }
  }).join();
  using capa::Verdict;
  EXPECT_EQ(got, (std::vector<Verdict>{Verdict::Ok, Verdict::Ok, Verdict::Fail, Verdict::Fail}));
}

TEST(Deadline, AScopeDoesNothingWithoutAStageThatHasADeadline)
{
  using namespace std::chrono_literals;
  SpecFile f(pin_spec(capa::current().cpus.back()));
  SpecEnv env(f.path());
  std::thread([] {
    const auto before = capa::current();
    {
      const capa::DeadlineScope unbound(0ms);
      EXPECT_FALSE(unbound.left());
      EXPECT_EQ(capa::current().policy, before.policy);
    }
    must(capa::bind("/bind_node", "work"));
    const capa::DeadlineScope scope(0ms);
    EXPECT_FALSE(scope.left());
    EXPECT_EQ(capa::current().priority, before.priority);
  }).join();
}

// capad could set the thread once, but not after every frame.
TEST(Deadline, WithoutPermissionItIsRefusedAndCapadIsNotAsked)
{
  SpecFile f(deadline_spec(""));
  SpecEnv env(f.path());
  const auto spec = must(capa::Spec::load(f.path()));
  if (
    must(capa::preflight(spec.find("/a")->opts)).find("policy-permission")->verdict ==
    capa::Verdict::Ok) {
    GTEST_SKIP() << "capa-cap:no-rtprio this thread may set SCHED_FIFO itself";
  }
  std::thread([] {
    const auto start = std::chrono::steady_clock::now();
    EXPECT_EQ(kind_of(capa::bind("/a")), capa::ErrorKind::Failed);
    EXPECT_LT(std::chrono::steady_clock::now() - start, std::chrono::seconds(4));
  }).join();
}

namespace
{
auto can_fifo(const std::string & path) -> bool
{
  return must(capa::preflight(must(capa::Spec::load(path)).find("/a")->opts))
           .find("policy-permission")
           ->verdict == capa::Verdict::Ok;
}

// Runs `body` on a thread of a forked child, which exits with whether it returned true: what
// `body` changes for the whole process (a limit, the capa_edf device) stays in the child.
auto in_child(const std::function<bool()> & body) -> bool
{
  const pid_t pid = ::fork();
  if (pid == 0) {
    bool ok = false;
    std::thread([&] { ok = body(); }).join();
    std::_Exit(ok ? 0 : 1);
  }
  int status = 0;
  return pid > 0 && ::waitpid(pid, &status, 0) == pid && WIFEXITED(status) &&
         WEXITSTATUS(status) == 0;
}
}  // namespace

// x's fresh frames run at 46 and below, and capa_edf's jobs at 44 to 49: a stage at 47 on that cpu
// would run ahead of them although it has no deadline.
TEST(Deadline, NoOtherStageSitsInTheBandBelowADeadlineStage)
{
  const auto with = [](const std::string & y, const std::string & x_crit = "0") {
    return load_error(
      "capa:\n  chains:\n    x:\n      target: soft\n      criticality: " + x_crit +
      "\n      deadline_ms: 100\n      stages: [{node: /x, policy: fifo, priority: 50, cpus: "
      "[5]}]\n"
      "    y:\n      target: soft\n      stages: [" +
      y + "]\n");
  };
  const auto refused = [](const std::string & err, const char * why) {
    EXPECT_NE(err.find(why), std::string::npos) << err;
  };
  refused(
    with("{node: /y, policy: fifo, priority: 47, cpus: [5]}"),
    "/y (47) runs inside the band of /x (44 to 50)");
  refused(with("{node: /y, policy: fifo, priority: 44, cpus: [5]}"), "/y (44)");
  refused(with("{name: irq, external: true, expect_priority: 49}"), "irq (49)");
  refused(with("{name: rel, kind: release, policy: fifo, priority: 45}"), "rel (45)");
  EXPECT_EQ(with("{node: /y, policy: fifo, priority: 43, cpus: [5]}"), "<loaded>");
  EXPECT_EQ(with("{node: /y, policy: fifo, priority: 50, cpus: [5]}"), "<loaded>");
  EXPECT_EQ(with("{node: /y, policy: fifo, priority: 47, cpus: [6]}"), "<loaded>");
  EXPECT_EQ(with("{node: /y, policy: other, cpus: [5]}"), "<loaded>");
}

// Two deadline stages on a shared cpu have one priority, or bands that do not meet.
TEST(Deadline, TwoDeadlineBandsOnASharedCpuDoNotMeet)
{
  const auto two = [](int x_crit, int y, int y_crit) {
    return load_error(
      "capa:\n  chains:\n    x:\n      target: soft\n      criticality: " + std::to_string(x_crit) +
      "\n      deadline_ms: 100\n      stages: [{node: /x, policy: fifo, priority: 50, cpus: "
      "[5]}]\n    y:\n      target: soft\n      criticality: " +
      std::to_string(y_crit) +
      "\n      deadline_ms: 100\n      stages: [{node: /y, policy: fifo, priority: " +
      std::to_string(y) + ", cpus: [5]}]\n");
  };
  EXPECT_EQ(two(0, 50, 0), "<loaded>");
  EXPECT_NE(two(0, 47, 0), "<loaded>");
  EXPECT_NE(two(1, 47, 0), "<loaded>");
  EXPECT_NE(two(0, 53, 1), "<loaded>");
  EXPECT_EQ(two(0, 57, 1), "<loaded>");
  EXPECT_EQ(two(1, 43, 0), "<loaded>");
}

// The kernel refuses to raise the thread back at the end of a scope: the thread stays where it is
// until a later scope raises it, and the refusal is counted and reported.
TEST(Deadline, ARefusedRaiseIsRetriedByTheNextScope)
{
  using namespace std::chrono_literals;
  SpecFile f(deadline_spec(""));
  SpecEnv env(f.path());
  if (!can_fifo(f.path())) {
    GTEST_SKIP() << "capa-cap:rtprio no SCHED_FIFO here";
  }
  EXPECT_TRUE(in_child([] {
    const auto spec = must(capa::Spec::load(std::getenv("CAPA_SPEC")));
    const capa::Stage & a = *spec.find("/a");
    const auto raise = [&] {
      return capa::verify(a, capa::this_tid()).find("deadline-raise")->verdict;
    };
    must(capa::bind("/a"));
    rlimit old{};
    ::getrlimit(RLIMIT_RTPRIO, &old);
    {
      const capa::DeadlineScope scope(0ms);
      rlimit lower = old;
      lower.rlim_cur = 10;
      ::setrlimit(RLIMIT_RTPRIO, &lower);
    }
    const int stuck = capa::current().priority;
    const capa::Verdict stuck_verdict = raise();
    const std::uint64_t refused = capa::refused_raises(a);
    ::setrlimit(RLIMIT_RTPRIO, &old);
    std::optional<std::chrono::nanoseconds> left;
    int in_next = 0;
    {
      const capa::DeadlineScope next(38ms);
      left = next.left();
      in_next = capa::current().priority;
    }
    const int after = capa::current().priority;
    const bool ok = stuck == 16 && stuck_verdict == capa::Verdict::Warn && refused == 1 &&
                    left == 2ms && in_next == 20 && after == 20 && raise() == capa::Verdict::Ok;
    if (!ok) {
      std::fprintf(
        stderr, "stuck %d (verdict %d, %zu refused), next %d (left %s), after %d\n", stuck,
        static_cast<int>(stuck_verdict), static_cast<std::size_t>(refused), in_next,
        left ? "set" : "none", after);
    }
    return ok;
  }));
}

TEST(Deadline, AgesAndStampsAtTheEndsOfTheirRangesDoNotOverflow)
{
  SpecFile f(deadline_spec(""));
  SpecEnv env(f.path());
  if (!can_fifo(f.path())) {
    GTEST_SKIP() << "capa-cap:rtprio no SCHED_FIFO here";
  }
  using ns = std::chrono::nanoseconds;
  std::vector<int> at;
  std::optional<ns> left;
  std::thread([&] {
    must(capa::bind("/a"));
    {
      const capa::DeadlineScope scope(ns::min());
      at.push_back(capa::current().priority);
      left = scope.left();
    }
    {
      const capa::DeadlineScope scope(ns::max());
      at.push_back(capa::current().priority);
    }
    const auto stamped = [&](std::uint64_t stamp, std::int64_t now) {
      const capa::detail::StampScope scope(stamp, now);
      at.push_back(capa::current().priority);
    };
    stamped(std::uint64_t(1) << 63, 1);
    stamped(UINT64_MAX, INT64_MAX);
    stamped(1, INT64_MAX);
    stamped(1, INT64_MIN);
  }).join();
  EXPECT_EQ(at, (std::vector<int>{16, 20, 16, 16, 20, 16}));
  EXPECT_EQ(left, ns::max());
}

// The scope would end on the new stage's state: a capa_edf job it never began, or levels of
// another priority.
TEST(Deadline, BindingInsideAnOpenScopeIsRefused)
{
  using namespace std::chrono_literals;
  SpecFile f(deadline_spec(""));
  SpecEnv env(f.path());
  if (!can_fifo(f.path())) {
    GTEST_SKIP() << "capa-cap:rtprio no SCHED_FIFO here";
  }
  std::vector<int> at;
  std::thread([&] {
    {
      const capa::DeadlineScope unbound(0ms);
      EXPECT_EQ(kind_of(capa::bind("/a")), capa::ErrorKind::InvalidArgument);
    }
    must(capa::bind("/a"));
    {
      const capa::DeadlineScope scope(0ms);
      const auto r = capa::bind("/b");
      EXPECT_EQ(kind_of(r), capa::ErrorKind::InvalidArgument);
      if (!r) {
        EXPECT_NE(r.error().what.find("inside an open DeadlineScope"), std::string::npos)
          << r.error().what;
      }
      at.push_back(capa::current().priority);
    }
    at.push_back(capa::current().priority);
    must(capa::bind("/b"));
    const capa::DeadlineScope scope(75ms);
    at.push_back(capa::current().priority);
  }).join();
  EXPECT_EQ(at, (std::vector<int>{16, 20, 18}));
}

TEST(Deadline, DeadlineLeftIsTheInnermostOpenScopesLeft)
{
  using namespace std::chrono_literals;
  SpecFile f(deadline_spec(""));
  SpecEnv env(f.path());
  if (!can_fifo(f.path())) {
    GTEST_SKIP() << "capa-cap:rtprio no SCHED_FIFO here";
  }
  using left = std::optional<std::chrono::nanoseconds>;
  std::vector<left> got;
  std::thread([&] {
    {
      const capa::DeadlineScope unbound(0ms);
      got.push_back(capa::deadline_left());
    }
    must(capa::bind("/a"));
    got.push_back(capa::deadline_left());
    {
      const capa::DeadlineScope outer(10ms);
      got.push_back(capa::deadline_left());
      {
        const capa::DeadlineScope inner(45ms);
        got.push_back(capa::deadline_left());
      }
      got.push_back(capa::deadline_left());
    }
    got.push_back(capa::deadline_left());
  }).join();
  EXPECT_EQ(got, (std::vector<left>{std::nullopt, std::nullopt, 30ms, -5ms, 30ms, std::nullopt}));
}

// A header nobody filled reads 0, which is no stamp rather than the oldest one.
TEST(Deadline, AStampOfZeroIsNoStamp)
{
  using capa::detail::oldest_stamp;
  using stamp = std::optional<std::uint64_t>;
  EXPECT_EQ(oldest_stamp(std::nullopt, 0), std::nullopt);
  EXPECT_EQ(oldest_stamp(std::nullopt, std::nullopt), std::nullopt);
  EXPECT_EQ(oldest_stamp(std::nullopt, 5), stamp(5));
  EXPECT_EQ(oldest_stamp(5, 0), stamp(5));
  EXPECT_EQ(oldest_stamp(5, std::nullopt), stamp(5));
  EXPECT_EQ(oldest_stamp(5, 3), stamp(3));
  EXPECT_EQ(oldest_stamp(3, 5), stamp(3));
}

// The deadline is 40 ms. A stamp more than 10 deadlines old is likely of another clock: the first
// is reported once for the stage. It is late like any other past its deadline.
TEST(Deadline, AStampFarPastTheDeadlineIsReportedOnce)
{
  // A stage of its own: the report is once per stage in the process.
  SpecFile f(
    "capa:\n  chains:\n    c:\n      target: soft\n      deadline_ms: 40\n"
    "      stages: [{node: /far, policy: fifo, priority: 20}]\n");
  SpecEnv env(f.path());
  const capa::Stage a = *must(capa::Spec::load(f.path())).find("/far");
  if (must(capa::preflight(a.opts)).find("policy-permission")->verdict != capa::Verdict::Ok) {
    GTEST_SKIP() << "capa-cap:rtprio no SCHED_FIFO here";
  }
  const std::uint64_t late = capa::detail::late(a);
  std::vector<bool> far;
  std::thread([&] {
    must(capa::bind("/far"));
    constexpr std::int64_t now = 10'000'000'000;
    for (std::int64_t age_ms : {39, 50, 401, 900}) {
      const capa::detail::StampScope scope(std::uint64_t(now - age_ms * 1'000'000), now);
      far.push_back(scope.first_far());
    }
  }).join();
  EXPECT_EQ(far, (std::vector<bool>{false, false, true, false}));
  EXPECT_EQ(capa::detail::late(a) - late, 3U);
}
