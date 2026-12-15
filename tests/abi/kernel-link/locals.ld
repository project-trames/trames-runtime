/* SPDX-License-Identifier: GPL-3.0-or-later */
SECTIONS {
    trames_boot_cpus = 3;
    INCLUDE guest/common/locals.ld
}
INSERT AFTER .bss;
