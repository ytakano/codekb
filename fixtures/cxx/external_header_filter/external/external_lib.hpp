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

}  // namespace ext
