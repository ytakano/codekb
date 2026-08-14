#pragma once

// Stands in for an out-of-repository header (e.g. an `/opt/ros` or `/usr`
// header on the real-scale Autoware target, plan/codekb.md item 24): the
// golden harness passes `--repo-root` scoped to this fixture's `repo/`
// subtree, so this file (a sibling of `repo/`) is external to it even
// though the driver still parses it as part of the same translation unit.

namespace ext {

inline int compute() {
    return 42;
}

// Never referenced from repo/src/main.cpp: proves the driver stubs an
// external declaration only on demand (when repo code actually names it),
// not eagerly for every declaration its traversal merely visits while
// walking this header's AST (plan/codekb.md item 24 -- measured on
// Autoware, the eager-traversal version of this driver stubbed ~1.5M of
// 1.53M session symbols this way, re-emitting the same ~51.6k distinct
// external declarations roughly 29x per translation unit).
inline int unused() {
    return 7;
}

// A type (as opposed to a function) declared in the external header,
// mentioned as a parameter type by `app::use_widget` in
// `repo/src/main.cpp` (plan/codekb.md item 33's type-position `references`,
// crates/codekb-clang-driver/src/extractor.cpp's
// `handle_type_position_reference`): unlike a call target, an external
// type-position mention must not get a stub at all, not even a
// declaration-only one -- this is the C++ "external-header volume bound"
// for TYPE mentions specifically (STL/ROS/Boost/Eigen types named as
// parameter/return/field types are far more numerous than call targets),
// so external-ness is decided BEFORE `ensure_symbol` ever runs for this
// path, rather than after (contrast `ext::compute` above, whose on-demand
// stub-when-referenced-as-a-call-target behavior is unaffected by this
// fixture's new assertion).
struct Widget {};

}  // namespace ext
