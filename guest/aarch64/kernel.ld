/* SPDX-License-Identifier: GPL-3.0-or-later */
ENTRY(_start)
PHDRS {
    text PT_LOAD FLAGS(5);
    data PT_LOAD FLAGS(6);
    arena PT_LOAD FLAGS(6);
    rodata PT_LOAD FLAGS(4);
    zero PT_LOAD FLAGS(6);
}
SECTIONS {
    . = 0x10000;
    .text : { KEEP(*(.text.boot)) *(.text .text.*) } :text
    .data ALIGN(4096) : { *(.data .data.*) *(.got .got.*) } :data
    ASSERT(. <= arm_stack_guard, "guest overlaps kernel stack guard")

    /* Keep each discontiguous window in its own segment. No PT_LOAD may
       cover the vCPU stacks, boot input, EL0 image or resident arena. */
    .arena arm_arena : { KEEP(*(.arena)) } :arena
    ASSERT(. <= arm_input, "guest allocator overlaps boot input")
    .rodata arm_rodata : { *(.rodata .rodata.*) } :rodata
    ASSERT(. <= arm_rodata_end, "guest constants overlap user image")
    .bss arm_bss (NOLOAD) : { *(.bss .bss.*) } :zero
    ASSERT(. <= arm_bss_end, "guest zero segment exceeds boot window")
    /DISCARD/ : { *(.eh_frame*) *(.comment*) }
}
