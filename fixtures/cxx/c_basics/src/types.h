// fixtures/cxx/c_basics: first-class C support (plan/codekb.md's C
// language-coverage item; docs/semantic-model.md's C discussion). This
// header is included by TWO C translation units (main.c, shared_impl.c)
// AND one C++ translation unit (consumer.cpp) -- the mixed-header
// cross-language case: `shared_add`'s facts from all three sessions must
// share one `StableSymbolKey` (the c-family unification bucket) even
// though each fact's own `language` differs (`c` for the two `.c` TUs,
// `cxx` for consumer.cpp). Proven directly in
// crates/codekb-extract-cxx/tests/c_language.rs, since the golden-fixture
// checker below can only assert presence, not key equality.
//
// The `extern "C"` guard is the standard idiom for a header shared this
// way: without it, a C++ translation unit would give `shared_add` C++
// linkage (name-mangled), a different declaration than the C translation
// units see, and the two would never unify.
#ifndef TYPES_H
#define TYPES_H

#ifdef __cplusplus
extern "C" {
#endif

struct point {
    int x;
    int y;
};

typedef struct point point_t;

enum color {
    color_red,
    color_green,
    color_blue
};

// Declared here, defined in shared_impl.c: proves cross-translation-unit
// unification (docs/semantic-model.md section 4.3) within C alone -- one
// stable identity whose definition is found in a different translation
// unit (shared_impl.c) than the one that calls it (main.c).
extern int shared_add(int a, int b);

#ifdef __cplusplus
}
#endif

#endif
