/* SPDX-License-Identifier: GPL-3.0-or-later */
ENTRY(_start)
PHDRS {
    code PT_LOAD FILEHDR PHDRS FLAGS(5);
    data PT_LOAD FLAGS(6);
}
SECTIONS {
    . = 0x180000 + SIZEOF_HEADERS;
    .text : { *(.text) } :code
    .data ALIGN(4096) : { *(.data) } :data
    .bss (NOLOAD) : { *(.bss) } :data
}
