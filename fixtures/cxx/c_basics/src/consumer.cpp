#include "types.h"

// The one C++ translation unit in this otherwise pure-C fixture: includes
// the same types.h a C translation unit includes and calls the same
// extern "C" function. Its facts for `shared_add` carry `language = cxx`
// (unlike main.c/shared_impl.c's `language = c`) but the SAME
// StableSymbolKey, per docs/semantic-model.md section 4.3's "facts, not
// keys, carry the context" -- pinned directly in
// crates/codekb-extract-cxx/tests/c_language.rs.
int consume(int a, int b) {
    return shared_add(a, b);
}
