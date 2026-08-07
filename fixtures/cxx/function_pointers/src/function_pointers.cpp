namespace app {

int add_one(int x) {
    return x + 1;
}

int call_through(int (*fn)(int), int value) {
    return fn(value);
}

int use_pointer() {
    return call_through(&add_one, 41);
}

}  // namespace app
