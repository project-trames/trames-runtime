/* SPDX-License-Identifier: GPL-3.0-or-later */
ENTRY(_start)
PHDRS {
    boot PT_LOAD FLAGS(5);
    data PT_LOAD FLAGS(6);
    rodata PT_LOAD FLAGS(4);
    arena PT_LOAD FLAGS(6);
    zero PT_LOAD FLAGS(6);
    text PT_LOAD FLAGS(5);
}
SECTIONS {
    . = 0x10000;
    .boot : { KEEP(*(.text.boot)) } :boot
    ASSERT(. <= 0x11000, "identity bootstrap exceeds one page")
    .data arm_data : { *(.data .data.*) *(.got .got.*) } :data
    ASSERT(. <= arm_rodata, "guest data overlaps constants")
    .rodata arm_rodata : { *(.rodata .rodata.*) } :rodata
    ASSERT(. <= arm_stack_guard, "guest constants overlap kernel stack guard")

    /* Keep each discontiguous window in its own segment. No PT_LOAD may
       cover the vCPU stacks, boot input, EL0 image or resident arena. */
    .arena arm_arena : { KEEP(*(.arena)) } :arena
    ASSERT(. <= arm_input, "guest allocator overlaps boot input")
    .bss arm_bss (NOLOAD) : { *(.bss .bss.*) } :zero
    trames_boot_cpus = 2;
    INCLUDE guest/common/locals.ld
    ASSERT(. <= arm_bss_end, "guest zero segment exceeds boot window")
    .text arm_text : { KEEP(*(.text.entry)) *(.text .text.*) } :text
    ASSERT(. <= arm_text_end, "guest text exceeds supervisor window")
    /DISCARD/ : { *(.eh_frame*) *(.comment*) }
}
