// SPDX-License-Identifier: GPL-3.0-or-later
// Run alone with a SESSION_GPU_JOB_PROBE monitor and no display.
#include "arm_probe.h"
#include "session_vk.h"
int main(void) {
    for (unsigned i = 0; i < 8; i++) VK(2, 0x12345678);
    return 0;
}
