namespace app {

struct Widget {
    int value() {
        return 42;
    }
};

int use_widget() {
    Widget w;
    return w.value();
}

}  // namespace app
