#include <dlfcn.h>

namespace app {

using FnPtr = int (*)();

int use_dlopen() {
    void* handle = dlopen("libexample.so", RTLD_NOW);
    if (handle == nullptr) {
        return -1;
    }
    auto fn = reinterpret_cast<FnPtr>(dlsym(handle, "example_function"));
    if (fn == nullptr) {
        return -1;
    }
    return fn();
}

}  // namespace app
