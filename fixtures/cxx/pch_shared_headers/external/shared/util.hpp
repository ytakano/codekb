// Second half of the pch_shared_headers fixture's "external" header pair
// (see shared/geometry.hpp's doc comment): an inline function every
// translation unit in this fixture calls, so the PCH byte-equality test
// (crates/codekb-extract-cxx/tests/pch.rs) has a call into a
// prefix-header-only definition to exercise.
#pragma once

namespace geom {

inline int scale(int value, int factor) {
    return value * factor;
}

}  // namespace geom
