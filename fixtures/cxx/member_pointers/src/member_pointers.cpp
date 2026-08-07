namespace app {

struct Widget {
    int value() {
        return 1;
    }
    int other() {
        return 2;
    }
};

int call_member(Widget& w, int (Widget::*fn)()) {
    return (w.*fn)();
}

int use_member_pointer() {
    Widget w;
    return call_member(w, &Widget::value);
}

}  // namespace app
