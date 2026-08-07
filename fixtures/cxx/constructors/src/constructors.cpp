namespace app {

struct Widget {
    Widget() : value(1) {}
    int value;
};

Widget make_widget() {
    return Widget();
}

}  // namespace app
