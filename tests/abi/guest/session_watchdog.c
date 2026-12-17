// SPDX-License-Identifier: GPL-3.0-or-later
// The test monitor must expire before this legitimate timed wait returns.
#include "arm_probe.h"

int main(void) {
    struct duration delay = {10, 0};
    check(!call(101, &delay, 0, 0));
    return 0;
}
