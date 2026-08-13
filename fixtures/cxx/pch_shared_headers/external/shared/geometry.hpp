// Part of the pch_shared_headers fixture (plan/codekb.md PCH acceleration
// Stage 1, see fixtures/cxx/pch_shared_headers/expected/facts.toml): a
// small "external"-looking header -- included via <shared/geometry.hpp>
// and -isystem, exactly like a real third-party dependency -- with a class
// that has methods (including a virtual one, so a locally derived class in
// this fixture can override it) and a function template, so every
// translation unit that includes it shares the same declarations.
#pragma once

namespace geom {

class Point {
public:
    Point(int x, int y) : x_(x), y_(y) {}

    int x() const { return x_; }
    int y() const { return y_; }

    virtual int magnitude_squared() const { return x_ * x_ + y_ * y_; }
    virtual ~Point() = default;

private:
    int x_;
    int y_;
};

template <typename T>
T add(T a, T b) {
    return a + b;
}

}  // namespace geom
