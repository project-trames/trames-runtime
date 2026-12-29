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
    /* TRMSMQ01 lets a new monitor enlarge the private network grant.
       Leave the older AVX and CPU fields at their original offsets. */
    /* TRMSUD01 permits symmetric UDP steering and checked USO records.
       A driver requires the matching device offer on every TX queue. */
    .boot_info 0x10fe0 : {
        QUAD(0x54524d5355443031) QUAD(0x54524d534d513031)
        KEEP(*(.rodata.boot)) . = 0x10ff8; QUAD(trames_boot_cpus)
    } :boot
    ASSERT(. <= 0x11000, "identity boot page overflow")
    .text trames_text : { KEEP(*(.text.entry)) *(.text .text.*) } :code
    .rodata ALIGN(4096) : { *(.rodata .rodata.*) } :ro
    .data ALIGN(4096) : { *(.data .data.*) *(.got .got.*) *(.arena) } :rw
    .bss (NOLOAD) : { *(.bss .bss.*) } :rw
    INCLUDE guest/common/locals.ld
    /DISCARD/ : { *(.eh_frame*) *(.comment*) }
}
