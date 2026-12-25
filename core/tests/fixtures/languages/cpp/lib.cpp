#include "lib.hpp"

int Base::run() { return 1; }

/** Answer one when asked. */
int helper(bool x) {
    if (x) {
        return 1;
    }
    return 0;
}
