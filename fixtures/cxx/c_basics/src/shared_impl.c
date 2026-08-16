#include "types.h"

// Definition of the function declared (extern) in types.h; this
// translation unit never sees main.c. Pooled with main.c's batch by the
// golden-fixture harness, proving cross-TU unification: one
// StableSymbolKey, has_definition true from this session, called (with no
// local definition) from main.c's compute.
int shared_add(int a, int b) {
    return a + b;
}
