// SPDX-License-Identifier: GPL-3.0-or-later
// Exercise the same fence generations with the stock and callback ICD paths.
#include "arm_probe.h"
#include "session_vk.h"
static unsigned families[256][6];
static word status(word dev, word fence) {
    return trames_vulkan_call(51, (word[16]){dev, fence}, 128).value;
}
int main(void) {
    word instance, physical, dev, queue, bridge, pair[2], submit[7] = {0};
    unsigned count = 1;
    VK(1, PTR(&instance));
    VK(3, instance, PTR(&count), PTR(&physical));
    count = 256;
    VK(6, physical, PTR(&count), PTR(families));
    unsigned family = 0;
    while (family < count && !(families[family][0] & 2)) ++family;
    check(family < count);
    VK(8, physical, family, PTR(&dev));
    VK(200, dev, PTR(&bridge));
    VK(10, dev, family, 0, PTR(&queue));
    VK(48, dev, 1, PTR(&pair[0]));
    VK(48, dev, 0, PTR(&pair[1]));
    for (unsigned i = 0; i < 16; ++i) {
        check(status(dev, pair[0]) == 0);
        check(status(dev, pair[1]) == 1);
        if (bridge & 2) {
            VK(201, dev, PTR(pair), 2, 0, 0);
            check(trames_vulkan_call(201, (word[16]){dev, PTR(pair), 2, 1, 0}, 128).value == 2);
        }
    }
    VK(50, dev, PTR(pair), 2);
    check(status(dev, pair[0]) == 1 && status(dev, pair[1]) == 1);
    VK(56, dev, queue, PTR(submit), 1, pair[0]);
    VK(56, dev, queue, PTR(submit), 1, pair[1]);
    if (bridge & 2) {
        VK(201, dev, PTR(pair), 2, 1, 2000000000ul);
    } else {
        for (unsigned j = 0; j < 2; ++j) {
            for (unsigned n = 0;; ++n) {
                word result = status(dev, pair[j]);
                if (!result) break;
                check(result == 1 && n < 200 && !later());
            }
        }
    }
    for (unsigned i = 0; i < 16; ++i) {
        VK(51, dev, pair[0]);
        VK(51, dev, pair[1]);
    }
    VK(50, dev, pair[0]);
    check(status(dev, pair[0]) == 1 && status(dev, pair[1]) == 0);
    VK(49, dev, pair[0]);
    VK(49, dev, pair[1]);
    // The monitor must reject the retired handle, even if it had signaled.
    check((long)status(dev, pair[1]) < 0);
    VK(9, dev);
    VK(2, instance);
    return 0;
}
