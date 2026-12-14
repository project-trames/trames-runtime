/* SPDX-License-Identifier: GPL-3.0-or-later */
ENTRY(_start)
SECTIONS {
    . = 0x180000;
    .text : { *(.text) }
}
