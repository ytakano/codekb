namespace app {

namespace util {

int helper() {
    return 42;
}

}  // namespace util

int run() {
    return util::helper();
}

}  // namespace app
