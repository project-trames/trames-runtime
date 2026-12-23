/* SPDX-License-Identifier: GPL-3.0-or-later */
ENTRY(_start)
PHDRS {
    boot PT_LOAD FLAGS(5);
    code PT_LOAD FLAGS(5);
    ro PT_LOAD FLAGS(4);
    rw PT_LOAD FLAGS(6);
}
SECTIONS {
    .boot 0x10000 : { KEEP(*(.text.boot)) } :boot
    /* Same boot page and ABI. Counts and feature tags are data, even when
       their low byte happens to decode as an instruction prefix. */
    .boot_info 0x10ff0 : { KEEP(*(.rodata.boot)) . = 0x10ff8; QUAD(trames_boot_cpus) } :boot
    ASSERT(. <= 0x11000, "identity boot page overflow")
    .text trames_text : { KEEP(*(.text.entry)) *(.text .text.*) } :code
    .rodata ALIGN(4096) : { *(.rodata .rodata.*) } :ro
    .data ALIGN(4096) : { *(.data .data.*) *(.got .got.*) *(.arena) } :rw
    .bss (NOLOAD) : { *(.bss .bss.*) } :rw
    INCLUDE guest/common/locals.ld
    /DISCARD/ : { *(.eh_frame*) *(.comment*) }
}
