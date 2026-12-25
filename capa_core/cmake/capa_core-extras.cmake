# The C++ wrapper links the Rust core, libcapa_ffi.so, installed beside it.
get_filename_component(_capa_prefix "${CMAKE_CURRENT_LIST_DIR}/../../.." ABSOLUTE)
if(NOT TARGET capa_core::ffi)
  add_library(capa_core::ffi SHARED IMPORTED)
  set_target_properties(capa_core::ffi PROPERTIES
    IMPORTED_LOCATION "${_capa_prefix}/lib/libcapa_ffi.so"
    IMPORTED_SONAME "libcapa_ffi.so"
    INTERFACE_INCLUDE_DIRECTORIES "${_capa_prefix}/include")
endif()
unset(_capa_prefix)
