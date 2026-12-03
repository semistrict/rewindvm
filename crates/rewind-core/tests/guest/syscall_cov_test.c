/*
 * Uninstrumented guest workload exercising Level 1 (ok vs -errno) and Level 2
 * (enum, pair, and bitmask argument) syscall coverage without rewind.h,
 * explicit probes, or sanitizer coverage.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/falloc.h>
#include <linux/futex.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/file.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

#ifndef RENAME_NOREPLACE
#define RENAME_NOREPLACE (1U << 0)
#endif

static void sleep_ms(long ms)
{
	struct timespec ts;

	ts.tv_sec = ms / 1000;
	ts.tv_nsec = (ms % 1000) * 1000000L;
	nanosleep(&ts, NULL);
}

static int run_syscalls(void)
{
	int fd, fd2, ep, sock;
	int pfd[2] = { -1, -1 };
	char buf[64];
	uint32_t futex_word = 0;
	struct timespec ts;
	struct epoll_event ev;
	int optval = 1;
	void *map;

	/* L1 ok vs -errno + L2 openat O_ACCMODE enum & flag bits */
	fd = (int)syscall(SYS_openat, AT_FDCWD, "/tmp/sc_test_a",
			  O_RDWR | O_CREAT | O_TRUNC, 0644);
	if (fd < 0)
		return 1;
	if (write(fd, "hello", 5) != 5)
		return 2;

	/* -ENOENT on missing path (also verify ignored upper 32-bit flag bits are masked off) */
	(void)syscall(SYS_openat, AT_FDCWD, "/tmp/sc_missing_file",
		      (unsigned long)O_RDONLY | (1UL << 40), 0);
	/* -EEXIST on O_CREAT | O_EXCL */
	(void)syscall(SYS_openat, AT_FDCWD, "/tmp/sc_test_a",
		      O_WRONLY | O_CREAT | O_EXCL, 0644);
	/* -EBADF on invalid fd */
	(void)syscall(SYS_close, -1);

	/* pipe2(O_NONBLOCK) -> read -EAGAIN then write + read ok */
	if (syscall(SYS_pipe2, pfd, O_NONBLOCK | O_CLOEXEC) != 0)
		return 3;
	(void)syscall(SYS_read, pfd[0], buf, sizeof(buf));
	(void)syscall(SYS_write, pfd[1], "x", 1);
	(void)syscall(SYS_read, pfd[0], buf, 1);

	/* L2 fcntl: distinct commands and -EBADF outcome */
	(void)syscall(SYS_fcntl, fd, F_GETFL, 0);
	(void)syscall(SYS_fcntl, fd, F_GETFD, 0);
	(void)syscall(SYS_fcntl, -1, F_GETFL, 0);

	/* L2 ioctl: two distinct request codes */
	(void)syscall(SYS_ioctl, fd, 0x5401UL /* TCGETS */, buf);
	(void)syscall(SYS_ioctl, fd, 0x541bUL /* FIONREAD */, &optval);

	/* L2 futex: FUTEX_WAIT -> -EAGAIN, FUTEX_WAKE -> ok */
	(void)syscall(SYS_futex, &futex_word, FUTEX_WAIT | FUTEX_PRIVATE_FLAG,
		      999, NULL, NULL, 0);
	(void)syscall(SYS_futex, &futex_word, FUTEX_WAKE | FUTEX_PRIVATE_FLAG,
		      1, NULL, NULL, 0);

	/* L2 mmap (prot enum + flags bitmask) and madvise (distinct advice) */
	map = (void *)syscall(SYS_mmap, NULL, 4096, PROT_READ | PROT_WRITE,
			      MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	if (map == MAP_FAILED)
		return 4;
	(void)syscall(SYS_madvise, map, 4096, MADV_WILLNEED);
	(void)syscall(SYS_madvise, map, 4096, MADV_DONTNEED);
	(void)munmap(map, 4096);

	/* L2 prctl */
	memset(buf, 0, sizeof(buf));
	(void)syscall(SYS_prctl, PR_GET_NAME, buf, 0, 0, 0);

	/* L2 epoll_create1 + epoll_ctl ADD and DEL */
	ep = (int)syscall(SYS_epoll_create1, EPOLL_CLOEXEC);
	if (ep >= 0) {
		memset(&ev, 0, sizeof(ev));
		ev.events = EPOLLIN;
		(void)syscall(SYS_epoll_ctl, ep, EPOLL_CTL_ADD, pfd[0], &ev);
		(void)syscall(SYS_epoll_ctl, ep, EPOLL_CTL_DEL, pfd[0], NULL);
		close(ep);
	}

	/* L2 socket pair (domain, type) + setsockopt (level, optname) */
	sock = (int)syscall(SYS_socket, AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
	if (sock >= 0) {
		(void)syscall(SYS_setsockopt, sock, SOL_SOCKET, SO_REUSEADDR,
			      &optval, sizeof(optval));
		close(sock);
	}
	sock = (int)syscall(SYS_socket, AF_UNIX, SOCK_DGRAM, 0);
	if (sock >= 0)
		close(sock);

	/* L2 lseek whence */
	(void)syscall(SYS_lseek, fd, 0, SEEK_SET);
	(void)syscall(SYS_lseek, fd, 0, SEEK_END);

	/* L2 flock operation */
	(void)syscall(SYS_flock, fd, LOCK_EX | LOCK_NB);
	(void)syscall(SYS_flock, fd, LOCK_UN);

	/* L2 clock_gettime distinct clockids */
	(void)syscall(SYS_clock_gettime, CLOCK_MONOTONIC, &ts);
	(void)syscall(SYS_clock_gettime, CLOCK_REALTIME, &ts);

	/* L2 fallocate mode bitmask */
	(void)syscall(SYS_fallocate, fd, FALLOC_FL_KEEP_SIZE, 0, 4096);

	/* L2 renameat2 RENAME_NOREPLACE -> -EEXIST */
	fd2 = (int)syscall(SYS_openat, AT_FDCWD, "/tmp/sc_test_b",
			   O_RDWR | O_CREAT | O_TRUNC, 0644);
	if (fd2 >= 0) {
		close(fd2);
		(void)syscall(SYS_renameat2, AT_FDCWD, "/tmp/sc_test_a",
			      AT_FDCWD, "/tmp/sc_test_b", RENAME_NOREPLACE);
	}

	close(pfd[0]);
	close(pfd[1]);
	close(fd);
	return 0;
}

static int run_explore(void)
{
	uint8_t r0 = 0, r1 = 0, r2 = 0;
	int fd, sock;
	char name[16];

	/* Pause briefly so warm_ms can snapshot before seed-dependent branches. */
	sleep_ms(30);

	if (syscall(SYS_getrandom, &r0, 1, 0) != 1)
		return 1;

	/* First stage: seed chooses among distinct syscalls/outcomes/enums. */
	switch (r0 & 3) {
	case 0:
		(void)syscall(SYS_openat, AT_FDCWD, "/tmp/no_such_branch_0",
			      O_RDONLY, 0);
		break;
	case 1:
		sock = (int)syscall(SYS_socket, AF_UNIX, SOCK_DGRAM, 0);
		if (sock >= 0)
			close(sock);
		break;
	case 2:
		fd = (int)syscall(SYS_openat, AT_FDCWD, "/tmp/sc_exp",
				  O_RDWR | O_CREAT | O_TRUNC, 0644);
		if (fd >= 0) {
			(void)syscall(SYS_flock, fd, LOCK_EX | LOCK_NB);
			(void)syscall(SYS_flock, fd, LOCK_UN);
			close(fd);
		}
		break;
	default:
		(void)syscall(SYS_fcntl, -1, F_GETFL, 0);
		break;
	}

	sleep_ms(30);

	/* Second stage: draw fresh randomness after the mid-run fork window. */
	if (syscall(SYS_getrandom, &r1, 1, 0) != 1)
		return 2;

	if ((r1 & 1) == 0) {
		memset(name, 0, sizeof(name));
		(void)syscall(SYS_prctl, PR_GET_NAME, name, 0, 0, 0);
	} else {
		struct timespec ts;
		(void)syscall(SYS_clock_gettime, CLOCK_BOOTTIME, &ts);
	}

	sleep_ms(30);

	/* Third stage: deeper syscall target reached on subsequent forks. */
	if (syscall(SYS_getrandom, &r2, 1, 0) != 1)
		return 3;

	if ((r2 & 1) == 0) {
		(void)syscall(SYS_ioctl, -1, 0x5401UL, name);
	} else {
		(void)syscall(SYS_madvise, (void *)0x1000, 4096, MADV_DONTNEED);
	}
	return 0;
}

int main(int argc, char **argv)
{
	if (argc >= 2 && strcmp(argv[1], "explore") == 0)
		return run_explore();
	return run_syscalls();
}
