#include "shape.hpp"

namespace app {

double Circle::area() const { return 3.14; }

double measure(const Shape& shape) { return shape.area(); }

}  // namespace app
