// SPDX-License-Identifier: GPL-3.0-or-later
// Static ELF with independently placed metadata, executable text and sparse EOF.
#define _GNU_SOURCE
#include <elf.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

#if defined(__aarch64__)
#define MACHINE EM_AARCH64
static const unsigned int exit42[] = {0xd2800540, 0xd2800ba8, 0xd4000001};
#elif defined(__x86_64__)
#define MACHINE EM_X86_64
static const unsigned char exit42[] = {0xbf,42,0,0,0,0xb8,60,0,0,0,0x0f,0x05};
#endif

static void check(int ok, const char *what) {
    if (!ok) {
        perror(what);
        exit(1);
    }
}

static void probe(off_t phoff, off_t text, off_t eof, int count, int expected_error) {
    const unsigned long start = 0x400000;
    Elf64_Ehdr header = {
        .e_ident = {ELFMAG0, ELFMAG1, ELFMAG2, ELFMAG3, ELFCLASS64, ELFDATA2LSB, EV_CURRENT},
        .e_type = ET_EXEC, .e_machine = MACHINE, .e_version = EV_CURRENT,
        .e_ehsize = sizeof(header), .e_phoff = phoff,
        .e_phentsize = sizeof(Elf64_Phdr), .e_phnum = count, .e_entry = start + 65536,
    };
    Elf64_Phdr ph[] = {
        {.p_type = PT_LOAD, .p_flags = PF_R, .p_offset = phoff & ~65535ULL,
         .p_vaddr = start, .p_filesz = 4096, .p_memsz = 4096, .p_align = 65536},
        {.p_type = PT_LOAD, .p_flags = PF_R|PF_X, .p_offset = text,
         .p_vaddr = start + 65536, .p_filesz = sizeof(exit42), .p_memsz = sizeof(exit42),
         .p_align = 65536}
    };
    int fd = memfd_create("sparse-image", MFD_CLOEXEC);
    check(fd >= 0, "memfd_create");
    check(ftruncate(fd, eof) == 0, "ftruncate");
    check(pwrite(fd, &header, sizeof(header), 0) == sizeof(header), "write header");
    check(pwrite(fd, ph, sizeof(ph), phoff) == sizeof(ph), "write phdr");
    check(pwrite(fd, exit42, sizeof(exit42), text) == sizeof(exit42), "write text");
    pid_t child = fork();
    check(child >= 0, "fork");
    if (!child) {
        char *argv[] = {"sparse-image", NULL}, *env[] = {NULL};
        execveat(fd, "", argv, env, AT_EMPTY_PATH);
        if (expected_error && errno == expected_error)
            _exit(0);
        perror("execveat");
        _exit(127);
    }
    close(fd);
    int status;
    check(waitpid(child, &status, 0) == child, "waitpid");
    if (!WIFEXITED(status) || WEXITSTATUS(status) != (expected_error ? 0 : 42)) {
        fprintf(stderr, "phoff=%ld text=%ld eof=%ld status=%d\n", phoff, text, eof, status);
        exit(1);
    }
}

int main(void) {
    const off_t far = 32LL << 30;
    probe(64, 65536, 131072, 2, 0);
    const int max_phdrs = 65536 / sizeof(Elf64_Phdr);
    probe(64, 65536, 131072, max_phdrs, 0);
    probe(64, 65536, 131072, max_phdrs + 1, ENOEXEC);
    probe(64, 65536, far, 2, 0);
    probe(64, far, far + 4096, 2, 0);
    probe(far + 64, 65536, far + 4096, 2, 0);
    puts("sparse exec ok");
    return 0;
}
