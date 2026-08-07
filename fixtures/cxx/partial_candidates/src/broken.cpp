#include "shape.hpp"

namespace app {

// Deliberate parse error: the class body is never closed, so this TU fails
// to parse and any override it would contribute stays invisible.
struct Square : Shape {
    double area() const override { return 4.0; }

}  // namespace app
