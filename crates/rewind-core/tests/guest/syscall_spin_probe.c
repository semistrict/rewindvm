/*
 * Guest probe verifying the Rewind kernel-entry clock: a thread spinning on
 * non-exiting syscalls (epoll_wait with timeout=0 and O_NONBLOCK read) yields
 * deterministically so a sleeping peer thread's timer fires and unblocks it.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <time.h>
#include <unistd.h>

static int pipe_fds[2];

static void *waker_thread(void *arg) {
    (void)arg;
    struct timespec ts = { .tv_sec = 0, .tv_nsec = 2 * 1000 * 1000 };
    nanosleep(&ts, NULL);
    const char msg = 'X';
    if (write(pipe_fds[1], &msg, 1) != 1) {
        perror("write 1");
        _exit(2);
    }
    nanosleep(&ts, NULL);
    const char msg2 = 'Y';
    if (write(pipe_fds[1], &msg2, 1) != 1) {
        perror("write 2");
        _exit(3);
    }
    return NULL;
}

int main(void) {
    if (pipe2(pipe_fds, O_NONBLOCK) != 0) {
        perror("pipe2");
        return 1;
    }

    int ep = epoll_create1(0);
    if (ep < 0) {
        perror("epoll_create1");
        return 1;
    }
    struct epoll_event ev = { .events = EPOLLIN, .data.fd = pipe_fds[0] };
    if (epoll_ctl(ep, EPOLL_CTL_ADD, pipe_fds[0], &ev) != 0) {
        perror("epoll_ctl");
        return 1;
    }

    pthread_t th;
    if (pthread_create(&th, NULL, waker_thread, NULL) != 0) {
        perror("pthread_create");
        return 1;
    }

    /* Phase 1: tight epoll_wait(..., timeout=0) busy-poll loop. */
    uint64_t epoll_polls = 0;
    struct epoll_event out;
    for (;;) {
        int n = epoll_wait(ep, &out, 1, 0);
        if (n > 0)
            break;
        if (n < 0 && errno != EINTR) {
            perror("epoll_wait");
            return 1;
        }
        epoll_polls++;
    }
    char c1 = 0;
    if (read(pipe_fds[0], &c1, 1) != 1 || c1 != 'X') {
        fprintf(stderr, "unexpected phase 1 byte: %d\n", (int)c1);
        return 1;
    }

    /* Phase 2: tight O_NONBLOCK read() busy-poll loop. */
    uint64_t read_polls = 0;
    char c2 = 0;
    for (;;) {
        ssize_t n = read(pipe_fds[0], &c2, 1);
        if (n == 1)
            break;
        if (n < 0 && errno != EAGAIN && errno != EINTR) {
            perror("read");
            return 1;
        }
        read_polls++;
    }
    if (c2 != 'Y') {
        fprintf(stderr, "unexpected phase 2 byte: %d\n", (int)c2);
        return 1;
    }

    pthread_join(th, NULL);
    printf("SYSCALL_SPIN_OK epoll_polls=%llu read_polls=%llu\n",
           (unsigned long long)epoll_polls, (unsigned long long)read_polls);
    return 0;
}
