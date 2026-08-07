namespace app {

struct Base {
    int greet() {
        return 1;
    }
};

struct Derived : Base {};

int use_derived() {
    Derived d;
    return d.greet();
}

}  // namespace app
