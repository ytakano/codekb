namespace app {

void f(int x) {
    (void)x;
}

void f(double x) {
    (void)x;
}

void call_site() {
    f(1);
}

}  // namespace app
