namespace app {

struct Widget {
    ~Widget() {}
};

void use_widget() {
    Widget w;
    (void)w;
}  // w's destructor runs implicitly at end of scope

}  // namespace app
