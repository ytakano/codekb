#include "types.h"

// TU-local: never visible outside this translation unit. Called locally by
// helper_sum below (a direct, exact call within the same TU).
static int square(int value) {
    return value * value;
}

int helper_sum(int value) {
    return square(value) + value;
}

// Direct call to shared_add, whose definition lives in shared_impl.c, a
// DIFFERENT translation unit: this call site still resolves exact/direct
// (the extern declaration in types.h is enough to call it), and the
// symbol's has_definition becomes true only once shared_impl.c's own
// batch is pooled alongside this one.
int compute(int a, int b) {
    return shared_add(a, b) + helper_sum(a);
}

// Parameter type is the typedef `point_t`, not `struct point` directly:
// the type-position reference goes to the alias (point_sum -> point_t),
// and separately the alias's own right-hand side references the struct
// (point_t -> point) -- a two-hop chain, mirroring
// fixtures/cxx/type_position_references's WidgetAlias case. The field
// accesses `p.x`/`p.y` in the body are ordinary value references to the
// two fields, not type-position references.
int point_sum(point_t p) {
    return p.x + p.y;
}

// Parameter type is `struct point` directly (not through the typedef):
// the direct proof that plan/codekb.md item 33's type-position-reference
// hooks (VisitRecordTypeLoc's `getDecl()`) fire on a plain C RecordDecl,
// not just a C++ CXXRecordDecl.
int point_x(struct point p) {
    return p.x;
}

// Parameter/return type is a plain C enum: the EnumDecl mirror of the
// struct case above.
enum color next_color(enum color c) {
    return color_red;
}
