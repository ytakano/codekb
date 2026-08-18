// fixtures/cxx/c_ops_struct_cross_tu: the cross-TU seed for plan/codekb.md
// item 43 Stage FP-1 (C ops-struct function-pointer resolution). Shared by
// TWO C translation units: provider.c binds both fields to concrete
// functions via a designated-initializer table (the Linux kernel's
// `struct file_operations` shape); caller.c calls through one field via a
// parameter, never seeing provider.c's table at all. `struct ops` and its
// fields are declared exactly once here, so their StableSymbolKey unifies
// across both sessions once pooled -- provider.c's `binds_function_pointer`
// bindings and caller.c's call-site `declared_target` end up naming the
// SAME field identity, exactly the fact shape a later widening stage will
// derive `may` candidates from.
#ifndef OPS_H
#define OPS_H

struct ops {
    int (*read)(int);
    int (*write)(int);
};

#endif
