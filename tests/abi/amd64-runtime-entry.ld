/* SPDX-License-Identifier: GPL-3.0-or-later */
ENTRY(_start)
PHDRS { text PT_LOAD FLAGS(5); data PT_LOAD FLAGS(6); }
SECTIONS {
  . = 0x400000;
  .text : { *(.text) } :text
  . = 0x100000000;
  .data : { *(.data) } :data
  /DISCARD/ : { *(.comment) *(.note*) }
}
