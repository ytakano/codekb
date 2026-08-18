// fixtures/cxx/c_function_pointers: C's only dynamic-dispatch idiom, an
// ops-struct of function pointers (there is no virtual dispatch, no
// pointer-to-member -- see docs/semantic-model.md's C language-coverage
// discussion). `configure` assigns one of two concrete functions into
// `ops::read` depending on a runtime condition; `default_ops` binds the
// same field through a designated initializer; `invoke` calls through it.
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
//
// plan/codekb.md item 43 Stage FP-1 adds bindings plus the declared target:
// no new resolution machinery, but the driver now emits a
// `binds_function_pointer` relation at every place a concrete function is
// bound into `ops::read` (both the assignments in `configure` and the
// designated initializer below), and `invoke`'s call site now carries
// `declared_target = ops::read` even though its resolution stays
// Unresolved. Candidate derivation across those bindings happens at merge
// time (a later stage).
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

static const struct ops default_ops = { .read = read_slow };

int invoke(struct ops *o, int x) {
    return o->read(x);
}
