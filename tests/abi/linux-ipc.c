// SPDX-License-Identifier: GPL-3.0-or-later
// Run on Linux to compare the IPC lifetime rules used by the VFS tests.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <mqueue.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/msg.h>
#include <sys/sem.h>
#include <sys/shm.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(x) do { if (!(x)) { perror(#x); exit(1); } } while (0)

static int msg = -1, sem = -1, shm = -1;
static void cleanup(void) {
    if (msg >= 0) msgctl(msg, IPC_RMID, NULL);
    if (sem >= 0) semctl(sem, 0, IPC_RMID);
    if (shm >= 0) shmctl(shm, IPC_RMID, NULL);
}

static void messages(void) {
    struct { long type; char data[32]; } m = {4, {7}};
    struct msqid_ds stat;
    msg = msgget(IPC_PRIVATE, 0600);
    CHECK(msg >= 0);
    CHECK(msgsnd(msg, &m, sizeof(m.data), IPC_NOWAIT) == 0);
    CHECK(msgctl(msg, IPC_STAT, &stat) == 0);
    stat.msg_qbytes = 4;
    CHECK(msgctl(msg, IPC_SET, &stat) == 0);
    CHECK(msgsnd(msg, &m, 0, IPC_NOWAIT) == -1 && errno == EAGAIN);
    CHECK(msgrcv(msg, &m, sizeof(m.data), 0, IPC_NOWAIT) == 32 && m.data[0] == 7);
    for (int i = 0; i < 4; ++i) CHECK(msgsnd(msg, &m, 0, IPC_NOWAIT) == 0);
    CHECK(msgsnd(msg, &m, 0, IPC_NOWAIT) == -1 && errno == EAGAIN);
    puts("msg: shrink, preserved bytes, zero-length limit");
}

static void segments(void) {
    shm = shmget(IPC_PRIVATE, 4097, 0600);
    CHECK(shm >= 0);
    char *first = shmat(shm, NULL, 0);
    CHECK(first != (void *)-1);
    CHECK(shmctl(shm, IPC_RMID, NULL) == 0);
    int old = shm;
    shm = -1;
    char *second = shmat(old, NULL, SHM_RDONLY);
    CHECK(second != (void *)-1);
    first[4096] = 71;
    CHECK(shmdt(first) == 0 && second[4096] == 71);
    CHECK(shmdt(second) == 0);
    struct shmid_ds stat;
    CHECK(shmctl(old, IPC_STAT, &stat) == -1 && errno == EINVAL);
    puts("shm: late attachment, shared page, final detach");
}

static void semaphores(void) {
    sem = semget(IPC_PRIVATE, 2, 0600);
    CHECK(sem >= 0);
    pid_t child = fork();
    CHECK(child >= 0);
    if (!child) {
        struct sembuf ops[] = {{0, 4, SEM_UNDO}, {1, 3, SEM_UNDO}};
        if (semop(sem, ops, 2) != 0) _exit(1);
        if (semctl(sem, 0, SETVAL, 8) != 0) _exit(2);
        ops[0].sem_op = 1;
        _exit(semop(sem, ops, 1) != 0);
    }
    int status;
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && !WEXITSTATUS(status));
    CHECK(semctl(sem, 0, GETVAL) == 8 && semctl(sem, 1, GETVAL) == 0);
    puts("sem: SETVAL clears only its own undo history, new adjustment survives");
}

static void priority(void) {
    struct mq_attr attr = {.mq_maxmsg = 3, .mq_msgsize = 8};
    char name[64], data[8];
    snprintf(name, sizeof(name), "/trames-ipc-%ld", (long)getpid());
    mqd_t q = mq_open(name, O_CREAT|O_EXCL|O_RDWR|O_NONBLOCK, 0600, &attr);
    CHECK(q != (mqd_t)-1);
    CHECK(mq_unlink(name) == 0);
    CHECK(mq_send(q, "1", 1, 0) == 0 && mq_send(q, "2", 1, 32767) == 0);
    CHECK(mq_send(q, "3", 1, 32767) == 0);
    CHECK(mq_receive(q, data, 7, NULL) == -1 && errno == EMSGSIZE);
    for (int i = 0; i < 3; ++i)
        CHECK(mq_receive(q, data, 8, NULL) == 1 && data[0] == "231"[i]);
    CHECK(mq_close(q) == 0);
    puts("mq: unlinked descriptor, priority, FIFO");
}

int main(void) {
    CHECK(atexit(cleanup) == 0);
    messages();
    segments();
    semaphores();
    priority();
    return 0;
}
