namespace app {

struct Widget {};

void process(Widget w) {
    (void)w;
}

}  // namespace app

namespace client {

void call_site() {
    app::Widget w;
    process(w);  // found via argument-dependent lookup into namespace app
}

}  // namespace client
