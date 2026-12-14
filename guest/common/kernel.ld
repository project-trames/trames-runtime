/* SPDX-License-Identifier: GPL-3.0-or-later */
ENTRY(_start)
SECTIONS {
    . = 0x10000;
    .text : { KEEP(*(.text.boot)) *(.text .text.*) }
    .rodata ALIGN(4096) : { *(.rodata .rodata.*) }
    .data ALIGN(4096) : { *(.data .data.*) *(.got .got.*) }
    .bss ALIGN(4096) (NOLOAD) : { *(.bss .bss.*) }
    /* Match each image builder's first unmapped stack guard. */
    ASSERT(. < (DEFINED(arm_stack_guard) ? arm_stack_guard : 0xbf000), "guest overlaps kernel stack guard")
    /DISCARD/ : { *(.eh_frame*) *(.comment*) }
}
