#include "capa/spec.hpp"

#include <cstdio>
#include <cstdlib>

// Ask before applying anything whether this host can hold the stage `chain` binds. The values come
// from the chain file, so this judges what the chain will ask for. Verdicts come from
// kernel-readable sources, so the answer is about this machine.
auto main() -> int
{
  const capa::Result<capa::Spec> spec = capa::Spec::load();
  if (!spec) {
    std::fprintf(stderr, "%s\n", spec.error().what.c_str());
    return EXIT_FAILURE;
  }
  if (spec->empty()) {
    std::fprintf(stderr, "preflight: set CAPA_SPEC to the chain file\n");
    return EXIT_FAILURE;
  }
  // [doc:preflight]
  capa::Result<const capa::Stage *> stage = spec->stage("/capa_stage", "work");
  if (!stage) {
    std::fprintf(stderr, "%s\n", stage.error().what.c_str());
    return EXIT_FAILURE;
  }
  const capa::Options & opts = (*stage)->opts;  // fifo 70 on cpu 2, from the file
  const capa::Result<capa::Report> report = capa::preflight(opts, 0, (*stage)->strict);
  // [doc:/preflight]
  if (!report) {
    std::fprintf(stderr, "%s\n", report.error().what.c_str());
    return EXIT_FAILURE;
  }
  std::printf("%s\n", report->to_string().c_str());
  return report->ok() ? EXIT_SUCCESS : EXIT_FAILURE;
}
