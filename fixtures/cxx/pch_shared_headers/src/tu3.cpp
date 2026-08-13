// pch_shared_headers fixture, TU 3: a local class deriving from the
// external geom::Point, overriding its virtual method and calling the
// external inline function from within the override.
#include <shared/geometry.hpp>
#include <shared/util.hpp>

namespace app {

class ScaledPoint : public geom::Point {
public:
    ScaledPoint(int x, int y, int factor) : geom::Point(x, y), factor_(factor) {}

    int magnitude_squared() const override {
        return geom::scale(geom::Point::magnitude_squared(), factor_);
    }

private:
    int factor_;
};

int use_scaled_point() {
    ScaledPoint sp(3, 4, 2);
    return sp.magnitude_squared();
}

}  // namespace app
