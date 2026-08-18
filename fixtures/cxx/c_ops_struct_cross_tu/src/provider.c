#include "ops.h"

// Concrete implementations bound into the ops table below.
int read_impl(int x) {
    return x + 1;
}

int write_impl(int x) {
    return x - 1;
}

// A designated-initializer ops table, exactly the kernel's
// `static const struct file_operations x = { .read_iter = f, ... }` shape:
// emits TWO `binds_function_pointer` relations, subject = the field symbol
// declared in the shared header (ops::read / ops::write), object = this
// translation unit's read_impl/write_impl. caller.c never sees this table.
const struct ops table = {
    .read = read_impl,
    .write = write_impl,
};
