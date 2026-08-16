cmake_minimum_required(VERSION 3.20)
project(codekb-clang-driver CXX)

# plan/codekb.md section 5: "The C++ semantic adapter is an isolated Clang
# LibTooling executable with a versioned IPC protocol." This project builds
# only that executable; it is deliberately outside the Cargo workspace and
# has its own build (see ../../tools/build-clang-driver.sh).

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

if(NOT CMAKE_BUILD_TYPE)
  set(CMAKE_BUILD_TYPE Release)
endif()

find_package(Clang REQUIRED CONFIG HINTS /usr/lib/llvm-18/lib/cmake/clang)

# Ubuntu's llvm-18/libclang-18 packages ship the per-component Clang static
# archives (libclangTooling.a, ...) but linking those directly pulls in a
# long, order-sensitive chain of transitive LLVM component libraries.
# `clang-cpp` is the single shared library Ubuntu also ships that already
# bundles every Clang component (ClangConfig.cmake sets
# CLANG_LINK_CLANG_DYLIB=ON to say as much); linking it plus the `LLVM`
# shared-library target is the simplest path that avoids that ordering
# problem entirely.
add_executable(codekb-clang-driver
  src/main.cpp
  src/protocol.cpp
  src/facts.cpp
  src/extractor.cpp
  src/grouping.cpp
)

target_include_directories(codekb-clang-driver SYSTEM PRIVATE
  ${CLANG_INCLUDE_DIRS}
  ${LLVM_INCLUDE_DIRS}
)
add_definitions(${LLVM_DEFINITIONS})

target_link_libraries(codekb-clang-driver PRIVATE clang-cpp LLVM)

target_compile_options(codekb-clang-driver PRIVATE -Wall -Wextra -Werror)
