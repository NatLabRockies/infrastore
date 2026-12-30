# Builds the vendored HDF5 without its threads support, which HDF5 2.3 turns on
# by default and which slows id-addressed reads by 3-6%. Nothing here uses it:
# hdf5-metno already serializes every call into the library behind one lock.
#
# `hdf5-metno-src` exposes no feature for this, so `.cargo/config.toml` passes
# this file as CMAKE_TOOLCHAIN_FILE. A CMAKE_TOOLCHAIN_FILE already set in the
# environment wins over it.
set(HDF5_ENABLE_THREADS OFF CACHE BOOL "" FORCE)

# Given a toolchain file, the `cmake` crate stops telling CMake which compiler
# and target system to use, so a Linux cross build would silently use the host's
# compiler. Name the one cross compiler the release needs and refuse the rest.
if("$ENV{TARGET}" MATCHES "linux" AND NOT "$ENV{TARGET}" STREQUAL "$ENV{HOST}")
    if("$ENV{TARGET}" STREQUAL "x86_64-unknown-linux-musl" AND "$ENV{HOST}" MATCHES "^x86_64-.*linux")
        find_program(INFRASTORE_MUSL_CC NAMES x86_64-linux-musl-gcc musl-gcc REQUIRED)
        set(CMAKE_C_COMPILER "${INFRASTORE_MUSL_CC}")
    else()
        message(FATAL_ERROR
            "Cross-compiling HDF5 for $ENV{TARGET} needs your own CMAKE_TOOLCHAIN_FILE; "
            "have it set HDF5_ENABLE_THREADS to OFF as .cargo/hdf5-no-threads.cmake does.")
    endif()
endif()
