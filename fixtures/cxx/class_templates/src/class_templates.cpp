namespace app {

template <typename T>
class Box {
public:
    T get() const {
        return value_;
    }

private:
    T value_{};
};

int use_box() {
    Box<int> b;
    return b.get();
}

}  // namespace app
