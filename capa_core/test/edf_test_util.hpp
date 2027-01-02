#ifndef CAPA_EDF_TEST_UTIL_HPP
#define CAPA_EDF_TEST_UTIL_HPP

#include <cstdlib>

// Before main(): no module and no shared table order this test process's jobs (CONTRIBUTING.md).
inline const bool kNoCapaEdf = ::setenv("CAPA_EDF_DEVICE", "/nonexistent/capa_edf", 1) == 0 &&
                               ::setenv("CAPA_EDF_DIR", "/nonexistent", 1) == 0;

#endif  // CAPA_EDF_TEST_UTIL_HPP
