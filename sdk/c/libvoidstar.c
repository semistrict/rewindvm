/* SPDX-License-Identifier: MIT */
/*
 * Universal Antithesis libvoidstar runtime shim for Rewind VM.
 *
 * Implements the Antithesis C ABI (/usr/lib/libvoidstar.so) used by all
 * official Antithesis SDKs (Rust, C, C++, Go CGO, Python, Java, JS/TS, .NET):
 *
 *   - fuzz_json_data / fuzz_flush: writes single-line JSONL assertions and
 *     lifecycle events directly to /dev/rewind (no-op outside Rewind VM).
 *   - fuzz_get_random: draws 64-bit entropy from Linux getrandom() (falling
 *     back to /dev/urandom), which Rewind VM seeds deterministically per run.
 *   - init_coverage_module / notify_coverage: registers dynamic-language
 *     edge tables (Go, Python, Java, JS/TS, .NET) in /dev/rewind-cov and
 *     records hits with zero VM exits.
 *   - __sanitizer_cov_trace_pc_guard_init / _internal / _guard / _pcs_init:
 *     registers C/C++/Rust trace-pc-guard edge tables in /dev/rewind-cov and
 *     records hits with zero VM exits.
 *
 * On Linux x86_64 and aarch64 this file invokes Linux syscalls directly so it
 * can be built with `-shared -fPIC -nostdlib` (zero DT_NEEDED entries and zero
 * undefined symbols), making one shared library portable across glibc, musl,
 * distroless, and NixOS guest containers alike.
 */

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#if defined(__clang__)
#define VS_NO_COV __attribute__((no_sanitize("coverage")))
#else
#define VS_NO_COV __attribute__((no_sanitize_coverage))
#endif

#define VS_EXPORT __attribute__((visibility("default")))

/* Rewind device paths and /dev/rewind-cov v3 layout (matches sdk/c/rewind.h). */
#define VS_REWIND_DEV "/dev/rewind"
#define VS_COV_DEV "/dev/rewind-cov"
#define VS_URANDOM_DEV "/dev/urandom"

#define VS_LINE_MAX 4096u
#define VS_UNOPENED (-2)

#define VS_COV_SIZE (4u << 20)
#define VS_COV_CONTROL_LEN 0x28000u
#define VS_COV_MAGIC 0x564f4352u /* "RCOV" */
#define VS_COV_VERSION 3u
#define VS_COV_SANCOV_MODULES 44u
#define VS_COV_COUNTERS_USED 64u
#define VS_COV_MODULES_FULL 68u
#define VS_COV_MODULES_OFFSET 0x800u
#define VS_COV_MODULE_SIZE 32u
#define VS_COV_MODULES 64u
#define VS_MOD_KEY 0u
#define VS_MOD_OFFSET 8u
#define VS_MOD_LEN 12u
#define VS_MOD_STATE 16u
#define VS_MODULE_CLAIMING 0u
#define VS_MODULE_READY 1u
#define VS_MODULE_NO_ROOM 2u
#define VS_COV_COUNTERS_OFFSET VS_COV_CONTROL_LEN
#define VS_COV_COUNTERS_LEN (VS_COV_SIZE - VS_COV_COUNTERS_OFFSET)

/* Domain separation salt for libvoidstar module keys. */
#define VS_KEY_SALT 0x766f696473746172ull /* "voidstar" */

/* Linux ABI constants shared across x86_64 and aarch64. */
#define VS_AT_FDCWD (-100)
#define VS_O_RDONLY 0
#define VS_O_WRONLY 1
#define VS_O_RDWR 2
#define VS_O_CLOEXEC 02000000
#define VS_PROT_READ 1
#define VS_PROT_WRITE 2
#define VS_MAP_SHARED 1
#define VS_SEEK_SET 0
#define VS_F_SETLK 6
#define VS_F_SETLKW 7
#define VS_F_WRLCK 1
#define VS_F_UNLCK 2
#define VS_EINTR 4
#define VS_ENOSYS 38

struct vs_flock {
	short l_type;
	short l_whence;
	int64_t l_start;
	int64_t l_len;
	int32_t l_pid;
};

#if defined(__linux__) && (defined(__x86_64__) || defined(__aarch64__))

#if defined(__x86_64__)
#define VS_SYS_read 0L
#define VS_SYS_write 1L
#define VS_SYS_close 3L
#define VS_SYS_mmap 9L
#define VS_SYS_munmap 11L
#define VS_SYS_sched_yield 24L
#define VS_SYS_fcntl 72L
#define VS_SYS_openat 257L
#define VS_SYS_readlinkat 267L
#define VS_SYS_getrandom 318L

VS_NO_COV static inline long vs_syscall0(long nr)
{
	long ret;

	__asm__ volatile("syscall" : "=a"(ret) : "a"(nr) : "rcx", "r11", "memory");
	return ret;
}

VS_NO_COV static inline long vs_syscall1(long nr, long a1)
{
	long ret;

	__asm__ volatile("syscall" : "=a"(ret) : "a"(nr), "D"(a1) : "rcx", "r11", "memory");
	return ret;
}

VS_NO_COV static inline long vs_syscall2(long nr, long a1, long a2)
{
	long ret;

	__asm__ volatile("syscall"
			 : "=a"(ret)
			 : "a"(nr), "D"(a1), "S"(a2)
			 : "rcx", "r11", "memory");
	return ret;
}

VS_NO_COV static inline long vs_syscall3(long nr, long a1, long a2, long a3)
{
	long ret;

	__asm__ volatile("syscall"
			 : "=a"(ret)
			 : "a"(nr), "D"(a1), "S"(a2), "d"(a3)
			 : "rcx", "r11", "memory");
	return ret;
}

VS_NO_COV static inline long vs_syscall4(long nr, long a1, long a2, long a3, long a4)
{
	long ret;
	register long r10 __asm__("r10") = a4;

	__asm__ volatile("syscall"
			 : "=a"(ret)
			 : "a"(nr), "D"(a1), "S"(a2), "d"(a3), "r"(r10)
			 : "rcx", "r11", "memory");
	return ret;
}

VS_NO_COV static inline long vs_syscall6(long nr, long a1, long a2, long a3, long a4, long a5,
					 long a6)
{
	long ret;
	register long r10 __asm__("r10") = a4;
	register long r8 __asm__("r8") = a5;
	register long r9 __asm__("r9") = a6;

	__asm__ volatile("syscall"
			 : "=a"(ret)
			 : "a"(nr), "D"(a1), "S"(a2), "d"(a3), "r"(r10), "r"(r8), "r"(r9)
			 : "rcx", "r11", "memory");
	return ret;
}

#elif defined(__aarch64__)
#define VS_SYS_fcntl 25L
#define VS_SYS_openat 56L
#define VS_SYS_close 57L
#define VS_SYS_read 63L
#define VS_SYS_write 64L
#define VS_SYS_readlinkat 78L
#define VS_SYS_sched_yield 124L
#define VS_SYS_munmap 215L
#define VS_SYS_mmap 222L
#define VS_SYS_getrandom 278L

VS_NO_COV static inline long vs_syscall0(long nr)
{
	register long x8 __asm__("x8") = nr;
	register long x0 __asm__("x0");

	__asm__ volatile("svc #0" : "=r"(x0) : "r"(x8) : "memory");
	return x0;
}

VS_NO_COV static inline long vs_syscall1(long nr, long a1)
{
	register long x8 __asm__("x8") = nr;
	register long x0 __asm__("x0") = a1;

	__asm__ volatile("svc #0" : "+r"(x0) : "r"(x8) : "memory");
	return x0;
}

VS_NO_COV static inline long vs_syscall2(long nr, long a1, long a2)
{
	register long x8 __asm__("x8") = nr;
	register long x0 __asm__("x0") = a1;
	register long x1 __asm__("x1") = a2;

	__asm__ volatile("svc #0" : "+r"(x0) : "r"(x8), "r"(x1) : "memory");
	return x0;
}

VS_NO_COV static inline long vs_syscall3(long nr, long a1, long a2, long a3)
{
	register long x8 __asm__("x8") = nr;
	register long x0 __asm__("x0") = a1;
	register long x1 __asm__("x1") = a2;
	register long x2 __asm__("x2") = a3;

	__asm__ volatile("svc #0" : "+r"(x0) : "r"(x8), "r"(x1), "r"(x2) : "memory");
	return x0;
}

VS_NO_COV static inline long vs_syscall4(long nr, long a1, long a2, long a3, long a4)
{
	register long x8 __asm__("x8") = nr;
	register long x0 __asm__("x0") = a1;
	register long x1 __asm__("x1") = a2;
	register long x2 __asm__("x2") = a3;
	register long x3 __asm__("x3") = a4;

	__asm__ volatile("svc #0" : "+r"(x0) : "r"(x8), "r"(x1), "r"(x2), "r"(x3) : "memory");
	return x0;
}

VS_NO_COV static inline long vs_syscall6(long nr, long a1, long a2, long a3, long a4, long a5,
					 long a6)
{
	register long x8 __asm__("x8") = nr;
	register long x0 __asm__("x0") = a1;
	register long x1 __asm__("x1") = a2;
	register long x2 __asm__("x2") = a3;
	register long x3 __asm__("x3") = a4;
	register long x4 __asm__("x4") = a5;
	register long x5 __asm__("x5") = a6;

	__asm__ volatile("svc #0"
			 : "+r"(x0)
			 : "r"(x8), "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(x5)
			 : "memory");
	return x0;
}
#endif

VS_NO_COV static inline long vs_open(const char *path, int flags)
{
	return vs_syscall4(VS_SYS_openat, VS_AT_FDCWD, (long)path, (long)flags, 0);
}

VS_NO_COV static inline long vs_read(int fd, void *buf, size_t len)
{
	return vs_syscall3(VS_SYS_read, (long)fd, (long)buf, (long)len);
}

VS_NO_COV static inline long vs_write(int fd, const void *buf, size_t len)
{
	return vs_syscall3(VS_SYS_write, (long)fd, (long)buf, (long)len);
}

VS_NO_COV static inline void vs_close(int fd)
{
	(void)vs_syscall1(VS_SYS_close, (long)fd);
}

VS_NO_COV static inline void *vs_mmap(size_t len, int fd)
{
	long ret = vs_syscall6(VS_SYS_mmap, 0, (long)len, VS_PROT_READ | VS_PROT_WRITE,
			       VS_MAP_SHARED, (long)fd, 0);

	if (ret < 0 && ret >= -4095L)
		return NULL;
	return (void *)(uintptr_t)ret;
}

VS_NO_COV static inline void vs_munmap(void *addr, size_t len)
{
	(void)vs_syscall2(VS_SYS_munmap, (long)addr, (long)len);
}

VS_NO_COV static inline long vs_fcntl_lock(int fd, int cmd, struct vs_flock *fl)
{
	return vs_syscall3(VS_SYS_fcntl, (long)fd, (long)cmd, (long)fl);
}

VS_NO_COV static inline void vs_yield(void)
{
	(void)vs_syscall0(VS_SYS_sched_yield);
}

VS_NO_COV static inline long vs_readlink(const char *path, char *buf, size_t cap)
{
	return vs_syscall4(VS_SYS_readlinkat, VS_AT_FDCWD, (long)path, (long)buf, (long)cap);
}

VS_NO_COV static inline long vs_getrandom(void *buf, size_t len)
{
	return vs_syscall3(VS_SYS_getrandom, (long)buf, (long)len, 0);
}

#else

#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <sys/mman.h>
#include <unistd.h>

VS_NO_COV static inline long vs_open(const char *path, int flags)
{
	int posix_flags = 0;

	if ((flags & 3) == VS_O_WRONLY)
		posix_flags |= O_WRONLY;
	else if ((flags & 3) == VS_O_RDWR)
		posix_flags |= O_RDWR;
	else
		posix_flags |= O_RDONLY;
#ifdef O_CLOEXEC
	if (flags & VS_O_CLOEXEC)
		posix_flags |= O_CLOEXEC;
#endif
	int fd = open(path, posix_flags);

	return fd < 0 ? -errno : fd;
}

VS_NO_COV static inline long vs_read(int fd, void *buf, size_t len)
{
	ssize_t r = read(fd, buf, len);

	return r < 0 ? -errno : (long)r;
}

VS_NO_COV static inline long vs_write(int fd, const void *buf, size_t len)
{
	ssize_t r = write(fd, buf, len);

	return r < 0 ? -errno : (long)r;
}

VS_NO_COV static inline void vs_close(int fd)
{
	(void)close(fd);
}

VS_NO_COV static inline void *vs_mmap(size_t len, int fd)
{
	void *p = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);

	return p == MAP_FAILED ? NULL : p;
}

VS_NO_COV static inline void vs_munmap(void *addr, size_t len)
{
	(void)munmap(addr, len);
}

VS_NO_COV static inline long vs_fcntl_lock(int fd, int cmd, struct vs_flock *fl)
{
	struct flock posix_fl;

	posix_fl.l_type = fl->l_type == VS_F_WRLCK ? F_WRLCK : F_UNLCK;
	posix_fl.l_whence = SEEK_SET;
	posix_fl.l_start = (off_t)fl->l_start;
	posix_fl.l_len = (off_t)fl->l_len;
	posix_fl.l_pid = 0;
	int r = fcntl(fd, cmd == VS_F_SETLKW ? F_SETLKW : F_SETLK, &posix_fl);

	return r < 0 ? -errno : r;
}

VS_NO_COV static inline void vs_yield(void)
{
	(void)sched_yield();
}

VS_NO_COV static inline long vs_readlink(const char *path, char *buf, size_t cap)
{
	ssize_t r = readlink(path, buf, cap);

	return r < 0 ? -errno : (long)r;
}

VS_NO_COV static inline long vs_getrandom(void *buf, size_t len)
{
	(void)buf;
	(void)len;
	return -VS_ENOSYS;
}

#endif

/* Hashing and mixing helpers matching crates/rewind-vmm/src/coverage.rs. */

VS_NO_COV static uint64_t vs_fnv1a64(const char *s, size_t len)
{
	uint64_t h = 0xcbf29ce484222325ull;

	for (size_t i = 0; i < len; i++) {
		h ^= (unsigned char)s[i];
		h *= 0x100000001b3ull;
	}
	return h ? h : 1;
}

VS_NO_COV static uint64_t vs_fnv1a64_cstr(const char *s)
{
	uint64_t h = 0xcbf29ce484222325ull;

	for (; *s; s++) {
		h ^= (unsigned char)*s;
		h *= 0x100000001b3ull;
	}
	return h ? h : 1;
}

VS_NO_COV static uint64_t vs_draw(uint64_t a, uint64_t b, uint64_t c)
{
	uint64_t z = a ^ b ^ (c * 0x9e3779b97f4a7c15ull);

	z += 0x9e3779b97f4a7c15ull;
	z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9ull;
	z = (z ^ (z >> 27)) * 0x94d049bb133111ebull;
	return z ^ (z >> 31);
}

VS_NO_COV static inline uint32_t *vs_u32(unsigned char *base, size_t off)
{
	return (uint32_t *)(void *)(base + off);
}

VS_NO_COV static inline uint64_t *vs_u64(unsigned char *base, size_t off)
{
	return (uint64_t *)(void *)(base + off);
}

/* Lazy cached file descriptors and coverage region mapping. */

VS_NO_COV static int vs_cached_open(int *slot, const char *path, int flags)
{
	int seen = __atomic_load_n(slot, __ATOMIC_ACQUIRE);

	if (seen != VS_UNOPENED)
		return seen;
	long fd_or_err = vs_open(path, flags);
	int opened = fd_or_err >= 0 ? (int)fd_or_err : -1;
	int expected = VS_UNOPENED;

	if (!__atomic_compare_exchange_n(slot, &expected, opened, 0, __ATOMIC_ACQ_REL,
					 __ATOMIC_ACQUIRE)) {
		if (opened >= 0)
			vs_close(opened);
		return expected;
	}
	return opened;
}

VS_NO_COV static int vs_rewind_fd(void)
{
	static int fd = VS_UNOPENED;

	return vs_cached_open(&fd, VS_REWIND_DEV, VS_O_WRONLY | VS_O_CLOEXEC);
}

VS_NO_COV static int vs_urandom_fd(void)
{
	static int fd = VS_UNOPENED;

	return vs_cached_open(&fd, VS_URANDOM_DEV, VS_O_RDONLY | VS_O_CLOEXEC);
}

/* Maps the full 4 MiB /dev/rewind-cov region once per process; NULL outside Rewind. */
VS_NO_COV static unsigned char *vs_cov_region(void)
{
	static unsigned char *region;
	static int state; /* 0 = not tried, 1 = mapping, 2 = done */
	int seen = __atomic_load_n(&state, __ATOMIC_ACQUIRE);

	if (seen == 2)
		return region;
	int expected = 0;

	if (!__atomic_compare_exchange_n(&state, &expected, 1, 0, __ATOMIC_ACQ_REL,
					 __ATOMIC_ACQUIRE)) {
		while (__atomic_load_n(&state, __ATOMIC_ACQUIRE) != 2)
			vs_yield();
		return region;
	}
	unsigned char *mapped = NULL;
	long fd = vs_open(VS_COV_DEV, VS_O_RDWR | VS_O_CLOEXEC);

	if (fd >= 0) {
		unsigned char *p = (unsigned char *)vs_mmap(VS_COV_SIZE, (int)fd);

		vs_close((int)fd);
		if (p) {
			uint32_t magic = __atomic_load_n(vs_u32(p, 0), __ATOMIC_RELAXED);
			uint32_t version = __atomic_load_n(vs_u32(p, 4), __ATOMIC_RELAXED);

			if (magic == VS_COV_MAGIC && version == VS_COV_VERSION)
				mapped = p;
			else
				vs_munmap(p, VS_COV_SIZE);
		}
	}
	region = mapped;
	__atomic_store_n(&state, 2, __ATOMIC_RELEASE);
	return mapped;
}

/* Byte-1 POSIX flock on /dev/rewind-cov matching sdk/c/rewind-cov.c and sdk/go/cov_unix.go. */
VS_NO_COV static int vs_module_lock(int fd, short type)
{
	struct vs_flock fl;

	fl.l_type = type;
	fl.l_whence = VS_SEEK_SET;
	fl.l_start = 1;
	fl.l_len = 1;
	fl.l_pid = 0;
	int cmd = type == VS_F_UNLCK ? VS_F_SETLK : VS_F_SETLKW;

	for (;;) {
		long r = vs_fcntl_lock(fd, cmd, &fl);

		if (r >= 0)
			return 0;
		if (r != -VS_EINTR)
			return -1;
	}
}

VS_NO_COV static void vs_finish_claim(unsigned char *cov, unsigned char *entry, uint32_t len)
{
	/* Advance HDR_COUNTERS_USED in 4 KiB pages so rewind-cov.c MAP_FIXED stays aligned. */
	uint32_t aligned = (len + 4095u) & ~4095u;
	uint32_t off = __atomic_fetch_add(vs_u32(cov, VS_COV_COUNTERS_USED), aligned,
					  __ATOMIC_RELAXED);
	uint32_t state = VS_MODULE_READY;

	if (off > VS_COV_COUNTERS_LEN || len > VS_COV_COUNTERS_LEN - off) {
		state = VS_MODULE_NO_ROOM;
		__atomic_fetch_add(vs_u32(cov, VS_COV_MODULES_FULL), 1, __ATOMIC_RELAXED);
	}
	__atomic_store_n(vs_u32(entry, VS_MOD_OFFSET), off, __ATOMIC_RELAXED);
	__atomic_store_n(vs_u32(entry, VS_MOD_LEN), len, __ATOMIC_RELAXED);
	__atomic_store_n(vs_u32(entry, VS_MOD_STATE), state, __ATOMIC_RELEASE);
}

/*
 * Claims a module slot for `key` with `byte_len` counters in /dev/rewind-cov.
 * Writes the 0-based counter offset to `*out_off` and returns 1 on success,
 * or returns 0 if /dev/rewind-cov is absent, full, or the existing key has a
 * mismatched length.
 */
VS_NO_COV static int vs_claim_module(uint64_t key, size_t byte_len, uint32_t *out_off)
{
	if (byte_len == 0 || byte_len > VS_COV_COUNTERS_LEN)
		return 0;
	unsigned char *cov = vs_cov_region();

	if (!cov)
		return 0;
	long fd_or_err = vs_open(VS_COV_DEV, VS_O_RDWR | VS_O_CLOEXEC);

	if (fd_or_err < 0)
		return 0;
	int fd = (int)fd_or_err;
	static int local_lock;

	while (__atomic_exchange_n(&local_lock, 1, __ATOMIC_ACQUIRE))
		vs_yield();
	if (vs_module_lock(fd, VS_F_WRLCK) < 0) {
		__atomic_store_n(&local_lock, 0, __ATOMIC_RELEASE);
		vs_close(fd);
		return 0;
	}

	uint32_t len = (uint32_t)byte_len;
	unsigned char *found = NULL;

	for (unsigned i = 0; i < VS_COV_MODULES; i++) {
		unsigned char *e = cov + VS_COV_MODULES_OFFSET + (size_t)i * VS_COV_MODULE_SIZE;
		uint64_t *slot = vs_u64(e, VS_MOD_KEY);
		uint64_t have = __atomic_load_n(slot, __ATOMIC_ACQUIRE);

		if (have == 0) {
			__atomic_store_n(slot, key, __ATOMIC_RELAXED);
			vs_finish_claim(cov, e, len);
			found = e;
			break;
		}
		if (have == key) {
			if (__atomic_load_n(vs_u32(e, VS_MOD_STATE), __ATOMIC_ACQUIRE) ==
			    VS_MODULE_CLAIMING)
				vs_finish_claim(cov, e, len);
			found = e;
			break;
		}
	}
	if (!found)
		__atomic_fetch_add(vs_u32(cov, VS_COV_MODULES_FULL), 1, __ATOMIC_RELAXED);

	(void)vs_module_lock(fd, VS_F_UNLCK);
	__atomic_store_n(&local_lock, 0, __ATOMIC_RELEASE);
	vs_close(fd);

	if (!found)
		return 0;
	if (__atomic_load_n(vs_u32(found, VS_MOD_STATE), __ATOMIC_ACQUIRE) != VS_MODULE_READY)
		return 0;
	uint32_t have_len = __atomic_load_n(vs_u32(found, VS_MOD_LEN), __ATOMIC_RELAXED);

	if (have_len != len)
		return 0;
	uint32_t off = __atomic_load_n(vs_u32(found, VS_MOD_OFFSET), __ATOMIC_RELAXED);

	if (off > VS_COV_COUNTERS_LEN || have_len > VS_COV_COUNTERS_LEN - off)
		return 0;

	__atomic_fetch_add(vs_u32(cov, VS_COV_SANCOV_MODULES), 1, __ATOMIC_RELAXED);
	*out_off = off;
	return 1;
}

VS_NO_COV static uint64_t vs_exe_key(uint64_t len, uint64_t ordinal)
{
	char exe[512];
	long n = vs_readlink("/proc/self/exe", exe, sizeof exe);
	uint64_t h = n > 0 ? vs_fnv1a64(exe, (size_t)n) : VS_KEY_SALT;
	uint64_t k = vs_draw(h ^ VS_KEY_SALT, len, ordinal);

	return k ? k : 1;
}

VS_NO_COV static inline void vs_record_counter(size_t idx)
{
	unsigned char *cov = vs_cov_region();

	if (!cov || idx >= VS_COV_COUNTERS_LEN)
		return;
	uint8_t *slot = (uint8_t *)(cov + VS_COV_COUNTERS_OFFSET + idx);
	uint8_t cur = __atomic_load_n(slot, __ATOMIC_RELAXED);

	while (cur < 255u) {
		if (__atomic_compare_exchange_n(slot, &cur, (uint8_t)(cur + 1u), 1,
						__ATOMIC_RELAXED, __ATOMIC_RELAXED))
			break;
	}
}

/* ========================================================================= */
/* Antithesis libvoidstar C ABI                                              */
/* ========================================================================= */

VS_EXPORT VS_NO_COV void fuzz_json_data(const char *data, size_t len)
{
	if (!data || len == 0)
		return;
	int fd = vs_rewind_fd();

	if (fd < 0)
		return;

	/* Strip trailing newlines so the output has exactly one '\n'. */
	while (len > 0 && (data[len - 1] == '\n' || data[len - 1] == '\r'))
		len--;
	if (len == 0)
		return;
	if (len > VS_LINE_MAX - 1u)
		len = VS_LINE_MAX - 1u;

	char buf[VS_LINE_MAX];

	for (size_t i = 0; i < len; i++) {
		char c = data[i];

		buf[i] = (c == '\n' || c == '\r') ? ' ' : c;
	}
	buf[len] = '\n';

	for (;;) {
		long r = vs_write(fd, buf, len + 1u);

		if (r >= 0 || r != -VS_EINTR)
			break;
	}
}

VS_EXPORT VS_NO_COV void fuzz_flush(void)
{
	/* Each fuzz_json_data call already commits synchronously to /dev/rewind. */
}

VS_EXPORT VS_NO_COV uint64_t fuzz_get_random(void)
{
	unsigned char bytes[8];
	size_t got = 0;
	int use_urandom = 0;

	while (got < sizeof bytes) {
		long r = vs_getrandom(bytes + got, sizeof bytes - got);

		if (r > 0) {
			got += (size_t)r;
			continue;
		}
		if (r == -VS_EINTR)
			continue;
		use_urandom = 1;
		break;
	}

	if (use_urandom) {
		int fd = vs_urandom_fd();

		if (fd >= 0) {
			while (got < sizeof bytes) {
				long r = vs_read(fd, bytes + got, sizeof bytes - got);

				if (r > 0) {
					got += (size_t)r;
					continue;
				}
				if (r == -VS_EINTR)
					continue;
				break;
			}
		}
	}

	uint64_t out = 0;

	for (size_t i = 0; i < got; i++)
		out |= ((uint64_t)bytes[i]) << (i * 8u);
	return out;
}

VS_EXPORT VS_NO_COV size_t init_coverage_module(size_t edge_count, const char *symbol_file_name)
{
	static uint64_t dyn_ordinal;

	if (edge_count == 0 || edge_count >= VS_COV_COUNTERS_LEN)
		return VS_COV_COUNTERS_LEN;
	if (!vs_cov_region())
		return 0;

	/*
	 * Reserve edge_count + 1 slots because some Antithesis instrumentors
	 * (including Python and Go) use 1-based edge indices up to edge_count
	 * inclusive, while others use 0-based indices 0..edge_count-1.
	 */
	size_t byte_len = edge_count + 1u;
	uint64_t key;

	if (symbol_file_name && symbol_file_name[0] != '\0') {
		uint64_t h = vs_fnv1a64_cstr(symbol_file_name);

		key = vs_draw(h ^ VS_KEY_SALT, (uint64_t)byte_len, 0);
		if (key == 0)
			key = 1;
	} else {
		uint64_t ord = __atomic_fetch_add(&dyn_ordinal, 1, __ATOMIC_RELAXED);

		key = vs_exe_key((uint64_t)byte_len, ord + 0x10000ull);
	}
	uint32_t off = 0;

	if (!vs_claim_module(key, byte_len, &off))
		return VS_COV_COUNTERS_LEN;
	return (size_t)off;
}

VS_EXPORT VS_NO_COV bool notify_coverage(size_t edge)
{
	vs_record_counter(edge);
	/*
	 * Returning false tells retiring callers (Python sys.monitoring, Go
	 * instrumented binaries) they can retire this edge after its first hit,
	 * avoiding repeated FFI overhead in hot loops while still updating the
	 * counter if called again.
	 */
	return false;
}

VS_EXPORT VS_NO_COV void __sanitizer_cov_trace_pc_guard_init(uint32_t *start, uint32_t *stop)
{
	static uint64_t guard_ordinal;

	if (!start || !stop || start >= stop)
		return;
	/* Standard SanCov idempotency check: constructors may run more than once. */
	if (__atomic_load_n(start, __ATOMIC_RELAXED) != 0)
		return;

	size_t count = (size_t)(stop - start);
	uint64_t ord = __atomic_fetch_add(&guard_ordinal, 1, __ATOMIC_RELAXED);
	uint64_t key = vs_exe_key((uint64_t)count, ord);
	uint32_t off = 0;

	if (!vs_claim_module(key, count, &off))
		return;
	for (size_t i = 0; i < count; i++)
		__atomic_store_n(&start[i], (uint32_t)(off + 1u + i), __ATOMIC_RELAXED);
}

VS_EXPORT VS_NO_COV void __sanitizer_cov_trace_pc_guard_internal(uint32_t *guard, uint64_t edge)
{
	(void)edge;
	if (!guard)
		return;
	uint32_t idx = __atomic_load_n(guard, __ATOMIC_RELAXED);

	if (idx == 0)
		return;
	vs_record_counter((size_t)(idx - 1u));
}

VS_EXPORT VS_NO_COV void __sanitizer_cov_trace_pc_guard(uint32_t *guard)
{
	__sanitizer_cov_trace_pc_guard_internal(guard, 0);
}

VS_EXPORT VS_NO_COV void __sanitizer_cov_pcs_init(const uintptr_t *pcs_beg,
						  const uintptr_t *pcs_end)
{
	(void)pcs_beg;
	(void)pcs_end;
}
