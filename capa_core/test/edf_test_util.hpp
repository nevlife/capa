#ifndef CAPA_EDF_TEST_UTIL_HPP
#define CAPA_EDF_TEST_UTIL_HPP

#include <cstdlib>

// Before main(): this test process sets no capa_edf levels through a module (CONTRIBUTING.md).
inline const bool kNoCapaEdf = ::setenv("CAPA_EDF_DEVICE", "/nonexistent/capa_edf", 1) == 0;

#endif  // CAPA_EDF_TEST_UTIL_HPP
