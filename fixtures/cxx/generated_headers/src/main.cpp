#include "generated/config.hpp"

namespace app {

int config_value() {
    return 42;
}

int use_config() {
    return config_value();
}

}  // namespace app
