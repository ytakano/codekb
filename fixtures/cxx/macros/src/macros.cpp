namespace app {

int add(int a, int b) {
    return a + b;
}

}  // namespace app

#define CALL_ADD(x, y) app::add(x, y)

namespace app {

int use_macro() {
    return CALL_ADD(1, 2);
}

}  // namespace app
