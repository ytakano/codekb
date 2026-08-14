// fixtures/cxx/type_position_references, plan/codekb.md item 33: the
// driver's `SemanticVisitor::handle_type_position_reference` (extractor.cpp)
// emits `references` for a class/enum/type-alias/class-template-
// specialization named in a function's own signature or body, or a field's
// own type, mirroring codekb-ra-worker's `body.rs`. The genuinely external
// case (an STL/system-header type mentioned in type position gets no stub
// at all, unlike a call target) is exercised in
// fixtures/cxx/external_header_filter instead, since this fixture is
// single-rooted with no `--repo-root` override.
#include <vector>

namespace app {

class Widget {};
class ParamType {};
class ReturnType {};
class LocalType {};

class Container {
public:
    // Field type (no enclosing function of its own): references from the
    // CONTAINING RECORD, not from some synthetic "field" subject.
    Widget widget;

    // Self-type drop: `Container`'s own method re-mentions `Container` in
    // its return type -- must NOT emit references(Container -> Container),
    // since `contains` already implies it and every method's `&self`-shaped
    // return/parameter would otherwise dominate `references` volume.
    // Asserted as a negative in
    // codekb-extract-cxx/tests/driver_integration.rs (the subset-matching
    // fixture checker cannot express absence).
    Container self() const { return *this; }
};

class Base {
public:
    virtual ~Base() = default;
};

// Base-class specifier: `inherits`, never `references` (the negative half
// is asserted in driver_integration.rs; docs/semantic-model.md 5.1: any
// resolved use not covered by a more specific relation).
class Derived : public Base {
public:
    // Parameter type, return type, a local variable's type, and a nested
    // template argument (std::vector<Widget> -> Widget; `vector` itself is
    // a system-header type and is filtered as external the same way any
    // STL type is).
    ReturnType process(const ParamType &input) {
        (void)input;
        std::vector<Widget> items;
        LocalType local;
        (void)local;
        (void)items;
        return ReturnType{};
    }
};

// A type alias's own right-hand side is INCLUDED (deliberately, unlike the
// analogous Rust typedef-RHS exclusion): `references(app::WidgetAlias ->
// app::Widget)` from the alias declaration itself, plus
// `references(app::use_alias -> app::WidgetAlias)` from the parameter --
// together a two-hop chain that lets change-impact analysis connect
// `Widget` to every `WidgetAlias` consumer.
using WidgetAlias = Widget;

int use_alias(const WidgetAlias &w) {
    (void)w;
    return 0;
}

// A namespace-scope variable's type is also INCLUDED (symmetrically with
// the alias case): `references(app::global_widget -> app::Widget)`.
Widget global_widget;

class Outer {
public:
    class Inner {};
};

// A nested-name qualifier component that is itself a type
// (`Outer::Inner`'s `Outer::`) is a separate `TypeLoc` traversed via
// `TraverseNestedNameSpecifierLoc`, so this one parameter emits references
// to BOTH `app::Outer::Inner` (the named type) and `app::Outer` (the
// qualifier) -- a regression check for the leaf-hook design
// (`VisitRecordTypeLoc` et al.) not double- or under-firing on a qualified
// name the way a single generic `VisitTypeLoc` override would have.
int use_qualified(const Outer::Inner &inner) {
    (void)inner;
    return 0;
}

}  // namespace app
