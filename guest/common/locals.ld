/* SPDX-License-Identifier: GPL-3.0-or-later */
/* One zero-initialized, equally aligned copy of every execution-local
   declaration per boot CPU. The first bank contains the actual symbols. */
.trames_locals (NOLOAD) : ALIGN(128) {
    __trames_local_begin = .;
    *(trames_locals)
    . = ALIGN(ALIGNOF(.trames_locals));
    __trames_local_next = .;
    . += (__trames_local_next - __trames_local_begin) * (trames_boot_cpus - 1);
    __trames_local_end = .;
}
