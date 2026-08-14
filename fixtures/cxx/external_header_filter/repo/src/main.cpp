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

// Names the external `ext::Widget` as a parameter type: plan/codekb.md item
// 33's type-position `references` must NOT emit a reference (or a stub
// symbol) for it -- see `external_lib.hpp`'s doc comment on `Widget` for
// why this differs from `ext::compute`'s on-demand call-target stub.
int use_widget(const ext::Widget &widget) {
    (void)widget;
    return 0;
}

}  // namespace app
