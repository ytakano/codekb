#!/usr/bin/env bash
# Builds codekb-clang-driver (crates/codekb-clang-driver), the C++/CMake
# Clang LibTooling executable that is deliberately outside the Cargo
# workspace (plan/codekb.md section 5). Safe to re-run: CMake reconfigures
# only when its inputs change, and the build directory is incremental.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
driver_dir="${repo_root}/crates/codekb-clang-driver"
build_dir="${driver_dir}/build"

cmake -S "${driver_dir}" -B "${build_dir}" -G Ninja -DCMAKE_BUILD_TYPE=Release
cmake --build "${build_dir}"
