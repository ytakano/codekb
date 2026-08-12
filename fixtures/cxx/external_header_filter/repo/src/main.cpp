#include "external_lib.hpp"

// `ext_lib.hpp` is found via the compile command's `-Iexternal`, which
// resolves to a directory that is a *sibling* of this fixture's `repo/`
// subtree -- the golden harness scopes `--repo-root` to `repo/` specifically
// for this fixture, so `external/` is outside it even though both live
// under the overall fixture directory (see the harness's
// `repo_root_for`/its equivalent in codekb-bench).

namespace app {

int run() {
    return ext::compute();
}

}  // namespace app
