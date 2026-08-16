// fixtures/cxx/c_function_pointers: C's only dynamic-dispatch idiom, an
// ops-struct of function pointers (there is no virtual dispatch, no
// pointer-to-member -- see docs/semantic-model.md's C language-coverage
// discussion). `configure` assigns one of two concrete functions into
// `ops::read` depending on a runtime condition; `invoke` calls through it.
//
// What the driver ACTUALLY produces for `invoke`'s call: Unresolved
// (`unknown_function_pointer_target`), NOT a candidate set. The driver's
// `handle_function_pointer_call`/`resolve_pointer_callee`
// (extractor.cpp) only tries to resolve a call whose callee expression is
// itself a `DeclRefExpr` to a local `VarDecl` with a single, directly
// visible initializer (`int (*fn)(int) = f; fn(x);`) -- it does not track
// value flow through a struct FIELD assigned in one function and read in
// another. `o->read` is a `MemberExpr`, not a `DeclRefExpr`, so it never
// enters that heuristic at all and falls straight to "unknown target".
// This is a documented, accepted limitation for this pass (see the task
// this fixture was added for): no new resolution machinery is added here,
// only pinning what the driver does today.
struct ops {
    int (*read)(int);
};

int read_fast(int x) {
    return x * 2;
}

int read_slow(int x) {
    return x + 1;
}

void configure(struct ops *o, int fast) {
    if (fast) {
        o->read = read_fast;
    } else {
        o->read = read_slow;
    }
}

int invoke(struct ops *o, int x) {
    return o->read(x);
}
