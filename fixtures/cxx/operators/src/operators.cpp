namespace app {

struct Vector2 {
    int x;
    int y;

    Vector2 operator+(const Vector2& other) const {
        return Vector2{x + other.x, y + other.y};
    }
};

Vector2 add_vectors() {
    Vector2 a{1, 2};
    Vector2 b{3, 4};
    return a + b;
}

}  // namespace app
