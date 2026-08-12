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

}  // namespace ext
