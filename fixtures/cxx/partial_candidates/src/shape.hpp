#pragma once

namespace app {

struct Shape {
    virtual ~Shape() = default;
    virtual double area() const = 0;
};

struct Circle : Shape {
    double area() const override;
};

}  // namespace app
