#include "ops.h"

// Calls through the field declared in ops.h without ever seeing
// provider.c's table or its concrete functions -- the cross-TU seed a
// later widening stage will derive a `may` candidate set from provider.c's
// bindings for. Resolution stays Unresolved (unknown_function_pointer_target)
// in this stage; only the field's own declared_target is recorded.
int call_read(struct ops *o, int x) {
    return o->read(x);
}
