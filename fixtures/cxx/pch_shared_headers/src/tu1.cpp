// pch_shared_headers fixture, TU 1: the representative translation unit
// the PCH byte-equality test (crates/codekb-extract-cxx/tests/pch.rs) uses
// to emit the PCH (`run_emit_pch`'s `representative_file`). Calls into the
// external inline function (geom::scale) and instantiates the external
// function template (geom::add<int>).
#include <shared/geometry.hpp>
#include <shared/util.hpp>

namespace app {

int describe_point(const geom::Point &p) {
    return geom::scale(p.magnitude_squared(), 2);
}

int add_two(int a, int b) {
    return geom::add(a, b);
}

}  // namespace app
