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
    /* A separate NOLOAD segment must never map the gap across the stacks.
       On amd64 the zero segment stays adjacent to initialized data. */
    ASSERT(. < (DEFINED(arm_stack_guard) ? arm_stack_guard : 0xbf000), "guest overlaps kernel stack guard")
    . = DEFINED(arm_bss) ? arm_bss : ALIGN(4096);
    .bss (NOLOAD) : { *(.bss .bss.*) } :zero
    ASSERT(. <= (DEFINED(arm_bss_end) ? arm_bss_end : 0xbf000), "guest zero segment exceeds boot window")
    /DISCARD/ : { *(.eh_frame*) *(.comment*) }
}
