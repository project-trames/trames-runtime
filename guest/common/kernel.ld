/* SPDX-License-Identifier: GPL-3.0-or-later */
ENTRY(_start)
PHDRS {
    text PT_LOAD FLAGS(5);
    rodata PT_LOAD FLAGS(4);
    data PT_LOAD FLAGS(6);
    zero PT_LOAD FLAGS(6);
}
SECTIONS {
    . = 0x10000;
    .text : { KEEP(*(.text.boot)) *(.text .text.*) } :text
    .rodata ALIGN(4096) : { *(.rodata .rodata.*) } :rodata
    .data ALIGN(4096) : { *(.data .data.*) *(.got .got.*) } :data
    ASSERT(. < 0xbf000, "guest overlaps kernel stack guard")
    . = ALIGN(4096);
    .bss (NOLOAD) : { *(.bss .bss.*) } :zero
    trames_boot_cpus = 2;
    INCLUDE guest/common/locals.ld
    ASSERT(. <= 0xbf000, "guest zero segment exceeds boot window")
    /DISCARD/ : { *(.eh_frame*) *(.comment*) }
}
