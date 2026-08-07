namespace app {

template <typename T>
T identity(T value) {
    return value;
}

int use_identity() {
    return identity<int>(42);
}

}  // namespace app
