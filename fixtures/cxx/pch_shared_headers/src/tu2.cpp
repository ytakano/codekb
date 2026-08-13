// pch_shared_headers fixture, TU 2: shares the same "external" headers as
// TU 1 (cross-TU shared declarations -- geom::Point/geom::add/geom::scale
// are declared identically in every translation unit of this fixture) and
// also calls into the external inline function and function template.
#include <shared/geometry.hpp>
#include <shared/util.hpp>

namespace app {

int scaled_sum(int a, int b) {
    return geom::scale(geom::add(a, b), 3);
}

}  // namespace app
