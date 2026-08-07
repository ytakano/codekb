namespace app {

template <typename T>
struct Describe {
    static int value() {
        return 0;
    }
};

template <>
struct Describe<int> {
    static int value() {
        return 1;
    }
};

int use_describe() {
    return Describe<int>::value();
}

}  // namespace app
