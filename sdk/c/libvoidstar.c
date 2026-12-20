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
 *   - init_coverage_module / notify_coverage / notify_coverage_v2 /
 *     coverage_lease_generation_addr / instrumentation_request_abi_version:
 *     registers dynamic-language edge tables (Go, Python, Java, JS/TS, .NET)
 *     in /dev/rewind-cov, records hits with zero VM exits, supports v2
 *     revocable coverage leases, and optional deterministic edge pausing
 *     (EPS-lite via HDR_EDGE_PAUSE_PPM or REWIND_EDGE_PAUSE_PPM).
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

#define VS_COV_SIZE (4u << 20)
#define VS_COV_CONTROL_LEN 0x28000u
#define VS_COV_MAGIC 0x564f4352u /* "RCOV" */
#define VS_COV_VERSION 3u
#define VS_COV_BUGGIFY_SEED 24u
#define VS_COV_SANCOV_MODULES 44u
#define VS_COV_COUNTERS_USED 64u
#define VS_COV_MODULES_FULL 68u
#define VS_COV_LEASE_GENERATION 88u
#define VS_COV_EDGE_PAUSE_PPM 96u
#define VS_COV_EDGE_PAUSES 104u
#define VS_COV_EDGE_PAUSE_MODE 112u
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

/* Antithesis linkage ABI v2 coverage lease word packing (instrumentation.h). */
#define VS_LEASE_EPOCH_SHIFT 40u
#define VS_LEASE_GRANTED_SHIFT 20u
#define VS_LEASE_FIELD_MASK 0xFFFFFull
#define VS_LEASE_EPOCH_MASK 0xFFFFFFull

/* Domain separation salts for libvoidstar module keys and EPS-lite draws. */
#define VS_KEY_SALT 0x766f696473746172ull /* "voidstar" */
#define VS_EPS_SALT 0x4550535f50415553ull /* "EPS_PAUS" */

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
#define VS_ENOENT 2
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
#define VS_SYS_getpid 39L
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
#define VS_SYS_getpid 172L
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

VS_NO_COV static inline int32_t vs_getpid(void)
{
	long pid = vs_syscall0(VS_SYS_getpid);

	return pid > 0 ? (int32_t)pid : 1;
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

VS_NO_COV static inline int32_t vs_getpid(void)
{
	pid_t pid = getpid();

	return pid > 0 ? (int32_t)pid : 1;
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

/* Fork-safe coverage region mapping (MAP_SHARED stays valid across fork). */

/*
 * Maps the full 4 MiB /dev/rewind-cov region once per process; NULL outside
 * Rewind. `state` encodes 0 = unmapped, >0 = PID currently mapping, -1 = done.
 * If a multithreaded parent forks while mapping, the child observes a foreign
 * PID and recovers via CAS instead of spinning forever.
 */
VS_NO_COV static unsigned char *vs_cov_region(void)
{
	static unsigned char *region;
	static int32_t state;
	int32_t seen = __atomic_load_n(&state, __ATOMIC_ACQUIRE);

	if (seen < 0)
		return region;

	int32_t self = vs_getpid();

	for (;;) {
		if (seen < 0)
			return region;
		if (seen == self) {
			vs_yield();
			seen = __atomic_load_n(&state, __ATOMIC_ACQUIRE);
			continue;
		}
		if (__atomic_compare_exchange_n(&state, &seen, self, 0, __ATOMIC_ACQ_REL,
						__ATOMIC_ACQUIRE))
			break;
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
	__atomic_store_n(&state, -1, __ATOMIC_RELEASE);
	return mapped;
}

/*
 * Fork-safe intra-process spinlock storing the owning PID (0 = unlocked).
 * Threads within the same process share the same PID and wait; a forked child
 * sees a foreign PID and steals the orphaned lock via CAS.
 */
VS_NO_COV static void vs_pid_lock(int32_t *lock, int32_t self)
{
	int32_t cur = __atomic_load_n(lock, __ATOMIC_ACQUIRE);

	for (;;) {
		if (cur == self) {
			vs_yield();
			cur = __atomic_load_n(lock, __ATOMIC_ACQUIRE);
			continue;
		}
		if (__atomic_compare_exchange_n(lock, &cur, self, 0, __ATOMIC_ACQ_REL,
						__ATOMIC_ACQUIRE))
			return;
	}
}

VS_NO_COV static void vs_pid_unlock(int32_t *lock)
{
	__atomic_store_n(lock, 0, __ATOMIC_RELEASE);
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
	static int32_t local_lock;
	int32_t self = vs_getpid();

	vs_pid_lock(&local_lock, self);
	if (vs_module_lock(fd, VS_F_WRLCK) < 0) {
		vs_pid_unlock(&local_lock);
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
	vs_pid_unlock(&local_lock);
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

/*
 * Streams /proc/self/environ without libc or heap allocation to parse an
 * optional `REWIND_EDGE_PAUSE_PPM=<0..1000000>` setting once per process.
 */
VS_NO_COV static uint32_t vs_env_edge_pause_ppm(void)
{
	static int32_t cached = -1;
	int32_t have = __atomic_load_n(&cached, __ATOMIC_RELAXED);

	if (have >= 0)
		return (uint32_t)have;

	static const char prefix[] = "REWIND_EDGE_PAUSE_PPM=";
	const size_t prefix_len = sizeof(prefix) - 1u;
	uint32_t parsed = 0;

	long fd_or_err = vs_open("/proc/self/environ", VS_O_RDONLY | VS_O_CLOEXEC);

	if (fd_or_err >= 0) {
		int fd = (int)fd_or_err;
		char buf[512];
		/* state: 0 = matching prefix at idx `matched`, 1 = reading value, 2 = skip entry */
		int state = 0;
		size_t matched = 0;
		uint64_t val = 0;
		int any_digit = 0;
		int bad_val = 0;

		for (;;) {
			long n = vs_read(fd, buf, sizeof buf);

			if (n < 0) {
				if (n == -VS_EINTR)
					continue;
				break;
			}
			if (n == 0)
				break;
			for (long i = 0; i < n; i++) {
				char c = buf[i];

				if (c == '\0') {
					if (state == 1 && any_digit && !bad_val) {
						parsed = val > 1000000ull ? 1000000u
									  : (uint32_t)val;
					}
					state = 0;
					matched = 0;
					val = 0;
					any_digit = 0;
					bad_val = 0;
					continue;
				}
				if (state == 0) {
					if (c == prefix[matched]) {
						matched++;
						if (matched == prefix_len)
							state = 1;
					} else {
						state = 2;
					}
				} else if (state == 1) {
					if (c >= '0' && c <= '9') {
						any_digit = 1;
						if (val <= 1000000ull)
							val = val * 10ull + (uint64_t)(c - '0');
					} else {
						bad_val = 1;
					}
				}
			}
		}
		if (state == 1 && any_digit && !bad_val)
			parsed = val > 1000000ull ? 1000000u : (uint32_t)val;
		vs_close(fd);
	}

	__atomic_store_n(&cached, (int32_t)parsed, __ATOMIC_RELAXED);
	return parsed;
}

VS_NO_COV static inline uint32_t vs_effective_edge_pause_ppm(unsigned char *cov)
{
	uint32_t hdr = __atomic_load_n(vs_u32(cov, VS_COV_EDGE_PAUSE_PPM), __ATOMIC_RELAXED);

	if (hdr > 0)
		return hdr > 1000000u ? 1000000u : hdr;
	return vs_env_edge_pause_ppm();
}

VS_NO_COV static inline uint32_t vs_adaptive_edge_pause_ppm(uint32_t base_ppm, uint32_t mode,
							    uint8_t count)
{
	if (base_ppm == 0u || mode == 0u)
		return base_ppm;
	if (count <= 4u)
		return base_ppm;
	if (count <= 16u)
		return base_ppm / 4u;
	if (count < 255u)
		return base_ppm / 32u;
	return 0u;
}

VS_NO_COV static inline void vs_maybe_edge_pause(unsigned char *cov, size_t idx, uint32_t ppm)
{
	static uint64_t eps_ordinal;

	if (__builtin_expect(ppm == 0, 1))
		return;
	uint64_t seed = __atomic_load_n(vs_u64(cov, VS_COV_BUGGIFY_SEED), __ATOMIC_RELAXED);
	uint64_t ord = __atomic_fetch_add(&eps_ordinal, 1, __ATOMIC_RELAXED);
	uint64_t r = vs_draw(seed ^ VS_EPS_SALT, (uint64_t)idx, ord) % 1000000ull;

	if (r < (uint64_t)ppm) {
		__atomic_fetch_add(vs_u64(cov, VS_COV_EDGE_PAUSES), 1, __ATOMIC_RELAXED);
		vs_yield();
	}
}

VS_NO_COV static inline uint8_t vs_record_counter_n(unsigned char *cov, size_t idx, uint64_t delta)
{
	uint8_t *slot = (uint8_t *)(cov + VS_COV_COUNTERS_OFFSET + idx);
	uint8_t cur = __atomic_load_n(slot, __ATOMIC_RELAXED);
	uint64_t add = delta > 255ull ? 255ull : delta;

	while (cur < 255u) {
		uint64_t sum = (uint64_t)cur + add;
		uint8_t next = sum >= 255ull ? 255u : (uint8_t)sum;

		if (__atomic_compare_exchange_n(slot, &cur, next, 1, __ATOMIC_RELAXED,
						__ATOMIC_RELAXED))
			return next;
	}
	return 255u;
}

VS_NO_COV static inline void vs_record_counter(size_t idx)
{
	unsigned char *cov = vs_cov_region();

	if (!cov || idx >= VS_COV_COUNTERS_LEN)
		return;
	uint8_t count = vs_record_counter_n(cov, idx, 1u);
	uint32_t base_ppm = vs_effective_edge_pause_ppm(cov);
	uint32_t mode = __atomic_load_n(vs_u32(cov, VS_COV_EDGE_PAUSE_MODE), __ATOMIC_RELAXED);

	vs_maybe_edge_pause(cov, idx, vs_adaptive_edge_pause_ppm(base_ppm, mode, count));
}

VS_NO_COV static inline uint64_t vs_bucket_grant(uint8_t count)
{
	if (count >= 255u)
		return VS_LEASE_FIELD_MASK;
	uint32_t next;

	if (count < 2u)
		next = 2u;
	else if (count < 3u)
		next = 3u;
	else if (count < 4u)
		next = 4u;
	else if (count < 8u)
		next = 8u;
	else if (count < 16u)
		next = 16u;
	else if (count < 32u)
		next = 32u;
	else if (count < 64u)
		next = 64u;
	else if (count < 128u)
		next = 128u;
	else
		next = 255u;
	return (uint64_t)(next - (uint32_t)count - 1u);
}

/* ========================================================================= */
/* Compacting oversized JSONL (> 4095 bytes) so /dev/rewind stays valid JSON */
/* ========================================================================= */

VS_NO_COV static int vs_streq(const char *a, const char *b)
{
	while (*a && *b) {
		if (*a != *b)
			return 0;
		a++;
		b++;
	}
	return *a == '\0' && *b == '\0';
}

VS_NO_COV static void vs_buf_append(char *out, size_t *pos, size_t cap, const char *s)
{
	while (*s && *pos + 1u < cap) {
		char c = *s++;

		out[(*pos)++] = (c == '\n' || c == '\r') ? ' ' : c;
	}
}

VS_NO_COV static void vs_buf_append_u64(char *out, size_t *pos, size_t cap, uint64_t val)
{
	char tmp[24];
	size_t n = 0;

	if (val == 0u) {
		tmp[n++] = '0';
	} else {
		while (val > 0u && n < sizeof tmp) {
			tmp[n++] = (char)('0' + (val % 10u));
			val /= 10u;
		}
	}
	while (n > 0u && *pos + 1u < cap)
		out[(*pos)++] = tmp[--n];
}

VS_NO_COV static void vs_json_skip_ws(const char *s, size_t len, size_t *pos)
{
	while (*pos < len) {
		char c = s[*pos];

		if (c == ' ' || c == '\t' || c == '\n' || c == '\r')
			(*pos)++;
		else
			break;
	}
}

/*
 * Reads a JSON string literal starting at s[*pos] == '"', copying its raw
 * escaped contents (without quotes) into `dst` (up to cap - 1 bytes, stripping
 * any trailing odd backslash so truncation never leaves an invalid escape),
 * and advances *pos past the closing '"'. Returns 1 on success.
 */
VS_NO_COV static int vs_json_read_string(const char *s, size_t len, size_t *pos, char *dst,
					 size_t cap)
{
	vs_json_skip_ws(s, len, pos);
	if (*pos >= len || s[*pos] != '"')
		return 0;
	(*pos)++;

	size_t out = 0;
	int escaped = 0;

	while (*pos < len) {
		char c = s[(*pos)++];

		if (escaped) {
			if (dst && out + 1u < cap)
				dst[out++] = (c == '\n' || c == '\r') ? ' ' : c;
			escaped = 0;
			continue;
		}
		if (c == '"') {
			if (dst && cap > 0) {
				/* Strip trailing lone backslash if truncated mid-escape. */
				size_t bs = 0;

				while (bs < out && dst[out - 1u - bs] == '\\')
					bs++;
				if (bs & 1u)
					out--;
				dst[out] = '\0';
			}
			return 1;
		}
		if (c == '\\')
			escaped = 1;
		if (dst && out + 1u < cap)
			dst[out++] = (c == '\n' || c == '\r') ? ' ' : c;
	}
	if (dst && cap > 0)
		dst[0] = '\0';
	return 0;
}

VS_NO_COV static int vs_json_read_bool(const char *s, size_t len, size_t *pos, int *out)
{
	vs_json_skip_ws(s, len, pos);
	if (*pos + 4u <= len && s[*pos] == 't' && s[*pos + 1] == 'r' && s[*pos + 2] == 'u' &&
	    s[*pos + 3] == 'e') {
		*pos += 4u;
		*out = 1;
		return 1;
	}
	if (*pos + 5u <= len && s[*pos] == 'f' && s[*pos + 1] == 'a' && s[*pos + 2] == 'l' &&
	    s[*pos + 3] == 's' && s[*pos + 4] == 'e') {
		*pos += 5u;
		*out = 0;
		return 1;
	}
	return 0;
}

/* Skips one complete JSON value (string, nested object/array, or primitive). */
VS_NO_COV static void vs_json_skip_value(const char *s, size_t len, size_t *pos)
{
	vs_json_skip_ws(s, len, pos);
	if (*pos >= len)
		return;
	char c = s[*pos];

	if (c == '"') {
		(void)vs_json_read_string(s, len, pos, NULL, 0);
		return;
	}
	if (c == '{' || c == '[') {
		size_t depth = 0;
		int in_str = 0;
		int esc = 0;

		while (*pos < len) {
			char ch = s[(*pos)++];

			if (in_str) {
				if (esc)
					esc = 0;
				else if (ch == '\\')
					esc = 1;
				else if (ch == '"')
					in_str = 0;
				continue;
			}
			if (ch == '"') {
				in_str = 1;
			} else if (ch == '{' || ch == '[') {
				depth++;
			} else if (ch == '}' || ch == ']') {
				if (depth > 0)
					depth--;
				if (depth == 0)
					return;
			}
		}
		return;
	}
	while (*pos < len) {
		char ch = s[*pos];

		if (ch == ',' || ch == '}' || ch == ']' || ch == ' ' || ch == '\t' || ch == '\n' ||
		    ch == '\r')
			break;
		(*pos)++;
	}
}

/* Reads one JSON number token into `dst` (null-terminated). Returns 1 on success. */
VS_NO_COV static int vs_json_read_number(const char *s, size_t len, size_t *pos, char *dst,
					 size_t cap)
{
	vs_json_skip_ws(s, len, pos);
	size_t start = *pos;

	if (start >= len)
		return 0;
	if (s[*pos] == '-')
		(*pos)++;
	int digits = 0;

	while (*pos < len && s[*pos] >= '0' && s[*pos] <= '9') {
		(*pos)++;
		digits = 1;
	}
	if (!digits) {
		*pos = start;
		return 0;
	}
	if (*pos < len && s[*pos] == '.') {
		(*pos)++;
		int frac = 0;

		while (*pos < len && s[*pos] >= '0' && s[*pos] <= '9') {
			(*pos)++;
			frac = 1;
		}
		if (!frac) {
			*pos = start;
			return 0;
		}
	}
	if (*pos < len && (s[*pos] == 'e' || s[*pos] == 'E')) {
		(*pos)++;
		if (*pos < len && (s[*pos] == '+' || s[*pos] == '-'))
			(*pos)++;
		int exp_digits = 0;

		while (*pos < len && s[*pos] >= '0' && s[*pos] <= '9') {
			(*pos)++;
			exp_digits = 1;
		}
		if (!exp_digits) {
			*pos = start;
			return 0;
		}
	}
	size_t n = *pos - start;

	if (dst && cap > 0) {
		if (n + 1u > cap)
			return 0;
		for (size_t i = 0; i < n; i++)
			dst[i] = s[start + i];
		dst[n] = '\0';
	}
	return 1;
}

/*
 * Copies one balanced JSON object `{...}` into `dst` if it fits in `cap`
 * (sanitizing CR/LF to space). If the object exceeds `cap`, falls back to
 * extracting numeric `left`/`right` fields into `{"left":...,"right":...}`.
 * Returns 1 when a valid JSON object was written into `dst`.
 */
VS_NO_COV static int vs_json_read_guidance_data(const char *s, size_t len, size_t *pos, char *dst,
						size_t cap)
{
	vs_json_skip_ws(s, len, pos);
	if (*pos >= len || s[*pos] != '{')
		return 0;
	size_t start = *pos;

	vs_json_skip_value(s, len, pos);
	size_t end = *pos;

	if (end <= start + 1u || s[end - 1u] != '}')
		return 0;
	size_t raw_len = end - start;

	if (raw_len + 1u <= cap) {
		for (size_t i = 0; i < raw_len; i++) {
			char c = s[start + i];

			dst[i] = (c == '\n' || c == '\r') ? ' ' : c;
		}
		dst[raw_len] = '\0';
		return 1;
	}

	/* Oversized guidance_data: salvage numeric left/right or boolean counts. */
	size_t p = start + 1u;
	char left_num[64];
	char right_num[64];
	uint64_t bool_true = 0;
	uint64_t bool_false = 0;

	left_num[0] = '\0';
	right_num[0] = '\0';
	while (p < end) {
		vs_json_skip_ws(s, end, &p);
		if (p >= end || s[p] == '}')
			break;
		if (s[p] == ',') {
			p++;
			continue;
		}
		char k[32];

		if (!vs_json_read_string(s, end, &p, k, sizeof k))
			break;
		vs_json_skip_ws(s, end, &p);
		if (p >= end || s[p] != ':')
			break;
		p++;
		vs_json_skip_ws(s, end, &p);
		if (p < end && (s[p] == 't' || s[p] == 'f')) {
			int bval = 0;

			if (vs_json_read_bool(s, end, &p, &bval)) {
				if (bval)
					bool_true++;
				else
					bool_false++;
				continue;
			}
		}
		if (vs_streq(k, "left"))
			(void)vs_json_read_number(s, end, &p, left_num, sizeof left_num);
		else if (vs_streq(k, "right"))
			(void)vs_json_read_number(s, end, &p, right_num, sizeof right_num);
		else
			vs_json_skip_value(s, end, &p);
	}
	size_t n = 0;

	if (left_num[0] != '\0' && right_num[0] != '\0') {
		vs_buf_append(dst, &n, cap, "{\"left\":");
		vs_buf_append(dst, &n, cap, left_num);
		vs_buf_append(dst, &n, cap, ",\"right\":");
		vs_buf_append(dst, &n, cap, right_num);
		vs_buf_append(dst, &n, cap, "}");
	} else if (bool_true > 0 || bool_false > 0) {
		if (bool_true + bool_false <= 128u) {
			vs_buf_append(dst, &n, cap, "{");
			int first = 1;

			for (uint64_t i = 0; i < bool_true; i++) {
				if (!first)
					vs_buf_append(dst, &n, cap, ",");
				first = 0;
				vs_buf_append(dst, &n, cap, "\"t");
				vs_buf_append_u64(dst, &n, cap, i);
				vs_buf_append(dst, &n, cap, "\":true");
			}
			for (uint64_t i = 0; i < bool_false; i++) {
				if (!first)
					vs_buf_append(dst, &n, cap, ",");
				first = 0;
				vs_buf_append(dst, &n, cap, "\"f");
				vs_buf_append_u64(dst, &n, cap, i);
				vs_buf_append(dst, &n, cap, "\":false");
			}
			vs_buf_append(dst, &n, cap, "}");
		} else {
			vs_buf_append(dst, &n, cap, "{\"_true_count\":");
			vs_buf_append_u64(dst, &n, cap, bool_true);
			vs_buf_append(dst, &n, cap, ",\"_false_count\":");
			vs_buf_append_u64(dst, &n, cap, bool_false);
			vs_buf_append(dst, &n, cap, "}");
		}
	} else {
		return 0;
	}
	if (n + 1u >= cap || dst[n - 1u] != '}')
		return 0;
	dst[n] = '\0';
	return 1;
}

/*
 * Rewrites an oversized (> 4095 byte) Antithesis JSON payload into a compact,
 * guaranteed-valid JSON line keeping the core assertion, guidance, or lifecycle
 * fields and `"details":{"_truncated":true}` so `/dev/rewind` never silently
 * drops a failing assertion or guidance event with bulky metadata. Returns
 * bytes written (excluding trailing '\n'), or 0 if `data` is not a recognizable
 * JSON object.
 */
VS_NO_COV static size_t vs_compact_oversized_json(const char *s, size_t len, char *out, size_t cap)
{
	size_t pos = 0;
	char top_key[128];

	vs_json_skip_ws(s, len, &pos);
	if (pos >= len || s[pos] != '{')
		return 0;
	pos++;
	if (!vs_json_read_string(s, len, &pos, top_key, sizeof top_key))
		return 0;
	vs_json_skip_ws(s, len, &pos);
	if (pos >= len || s[pos] != ':')
		return 0;
	pos++;
	vs_json_skip_ws(s, len, &pos);

	size_t n = 0;

	if (vs_streq(top_key, "antithesis_assert") && pos < len && s[pos] == '{') {
		int has_hit = 0, hit = 0;
		int has_must_hit = 0, must_hit = 0;
		int has_cond = 0, cond = 0;
		char assert_type[32];
		char id[256];
		char msg[256];

		assert_type[0] = '\0';
		id[0] = '\0';
		msg[0] = '\0';
		pos++;

		while (pos < len) {
			vs_json_skip_ws(s, len, &pos);
			if (pos >= len || s[pos] == '}')
				break;
			if (s[pos] == ',') {
				pos++;
				continue;
			}
			char key[64];

			if (!vs_json_read_string(s, len, &pos, key, sizeof key))
				break;
			vs_json_skip_ws(s, len, &pos);
			if (pos >= len || s[pos] != ':')
				break;
			pos++;
			if (vs_streq(key, "hit")) {
				has_hit = vs_json_read_bool(s, len, &pos, &hit);
			} else if (vs_streq(key, "must_hit")) {
				has_must_hit = vs_json_read_bool(s, len, &pos, &must_hit);
			} else if (vs_streq(key, "condition")) {
				has_cond = vs_json_read_bool(s, len, &pos, &cond);
			} else if (vs_streq(key, "assert_type")) {
				(void)vs_json_read_string(s, len, &pos, assert_type,
							  sizeof assert_type);
			} else if (vs_streq(key, "id")) {
				(void)vs_json_read_string(s, len, &pos, id, sizeof id);
			} else if (vs_streq(key, "message")) {
				(void)vs_json_read_string(s, len, &pos, msg, sizeof msg);
			} else {
				vs_json_skip_value(s, len, &pos);
			}
		}

		if (!has_hit || !has_cond || assert_type[0] == '\0' ||
		    (id[0] == '\0' && msg[0] == '\0'))
			return 0;

		vs_buf_append(out, &n, cap, "{\"antithesis_assert\":{\"hit\":");
		vs_buf_append(out, &n, cap, hit ? "true" : "false");
		if (has_must_hit) {
			vs_buf_append(out, &n, cap, ",\"must_hit\":");
			vs_buf_append(out, &n, cap, must_hit ? "true" : "false");
		}
		vs_buf_append(out, &n, cap, ",\"assert_type\":\"");
		vs_buf_append(out, &n, cap, assert_type);
		vs_buf_append(out, &n, cap, "\",\"condition\":");
		vs_buf_append(out, &n, cap, cond ? "true" : "false");
		if (id[0] != '\0') {
			vs_buf_append(out, &n, cap, ",\"id\":\"");
			vs_buf_append(out, &n, cap, id);
			vs_buf_append(out, &n, cap, "\"");
		}
		if (msg[0] != '\0') {
			vs_buf_append(out, &n, cap, ",\"message\":\"");
			vs_buf_append(out, &n, cap, msg);
			vs_buf_append(out, &n, cap, "\"");
		}
		vs_buf_append(out, &n, cap, ",\"details\":{\"_truncated\":true}}}");
		return n;
	}

	if (vs_streq(top_key, "antithesis_guidance") && pos < len && s[pos] == '{') {
		int has_hit = 0, hit = 0;
		int has_max = 0, maximize = 0;
		int has_data = 0;
		char guidance_type[32];
		char id[256];
		char msg[256];
		char data_obj[2048];

		guidance_type[0] = '\0';
		id[0] = '\0';
		msg[0] = '\0';
		data_obj[0] = '\0';
		pos++;

		while (pos < len) {
			vs_json_skip_ws(s, len, &pos);
			if (pos >= len || s[pos] == '}')
				break;
			if (s[pos] == ',') {
				pos++;
				continue;
			}
			char key[64];

			if (!vs_json_read_string(s, len, &pos, key, sizeof key))
				break;
			vs_json_skip_ws(s, len, &pos);
			if (pos >= len || s[pos] != ':')
				break;
			pos++;
			if (vs_streq(key, "hit")) {
				has_hit = vs_json_read_bool(s, len, &pos, &hit);
			} else if (vs_streq(key, "maximize")) {
				has_max = vs_json_read_bool(s, len, &pos, &maximize);
			} else if (vs_streq(key, "guidance_type")) {
				(void)vs_json_read_string(s, len, &pos, guidance_type,
							  sizeof guidance_type);
			} else if (vs_streq(key, "id")) {
				(void)vs_json_read_string(s, len, &pos, id, sizeof id);
			} else if (vs_streq(key, "message")) {
				(void)vs_json_read_string(s, len, &pos, msg, sizeof msg);
			} else if (vs_streq(key, "guidance_data")) {
				has_data = vs_json_read_guidance_data(s, len, &pos, data_obj,
								      sizeof data_obj);
			} else {
				vs_json_skip_value(s, len, &pos);
			}
		}

		if (!has_hit || !has_max || !has_data || guidance_type[0] == '\0' ||
		    (id[0] == '\0' && msg[0] == '\0'))
			return 0;

		vs_buf_append(out, &n, cap, "{\"antithesis_guidance\":{\"guidance_type\":\"");
		vs_buf_append(out, &n, cap, guidance_type);
		vs_buf_append(out, &n, cap, "\",\"hit\":");
		vs_buf_append(out, &n, cap, hit ? "true" : "false");
		vs_buf_append(out, &n, cap, ",\"maximize\":");
		vs_buf_append(out, &n, cap, maximize ? "true" : "false");
		if (id[0] != '\0') {
			vs_buf_append(out, &n, cap, ",\"id\":\"");
			vs_buf_append(out, &n, cap, id);
			vs_buf_append(out, &n, cap, "\"");
		}
		if (msg[0] != '\0') {
			vs_buf_append(out, &n, cap, ",\"message\":\"");
			vs_buf_append(out, &n, cap, msg);
			vs_buf_append(out, &n, cap, "\"");
		}
		vs_buf_append(out, &n, cap, ",\"guidance_data\":");
		vs_buf_append(out, &n, cap, data_obj);
		vs_buf_append(out, &n, cap, "}}");
		return n;
	}

	if (vs_streq(top_key, "antithesis_setup") && pos < len && s[pos] == '{') {
		char status[64];

		status[0] = '\0';
		pos++;
		while (pos < len) {
			vs_json_skip_ws(s, len, &pos);
			if (pos >= len || s[pos] == '}')
				break;
			if (s[pos] == ',') {
				pos++;
				continue;
			}
			char key[64];

			if (!vs_json_read_string(s, len, &pos, key, sizeof key))
				break;
			vs_json_skip_ws(s, len, &pos);
			if (pos >= len || s[pos] != ':')
				break;
			pos++;
			if (vs_streq(key, "status"))
				(void)vs_json_read_string(s, len, &pos, status, sizeof status);
			else
				vs_json_skip_value(s, len, &pos);
		}
		if (status[0] == '\0')
			return 0;
		vs_buf_append(out, &n, cap, "{\"antithesis_setup\":{\"status\":\"");
		vs_buf_append(out, &n, cap, status);
		vs_buf_append(out, &n, cap, "\",\"details\":{\"_truncated\":true}}}");
		return n;
	}

	if (top_key[0] != '\0') {
		vs_buf_append(out, &n, cap, "{\"");
		vs_buf_append(out, &n, cap, top_key);
		vs_buf_append(out, &n, cap, "\":{\"_truncated\":true}}");
		return n;
	}
	return 0;
}

/* ========================================================================= */
/* Antithesis libvoidstar C ABI                                              */
/* ========================================================================= */

VS_EXPORT VS_NO_COV void fuzz_json_data(const char *data, size_t len)
{
	/* Cache only absence (-ENOENT) so outside Rewind calls stay zero-syscall,
	 * while inside Rewind we open/write/close per call and never hold a stale fd. */
	static int rewind_absent;

	if (!data || len == 0)
		return;
	if (__atomic_load_n(&rewind_absent, __ATOMIC_RELAXED))
		return;

	/* Strip trailing newlines so the output has exactly one '\n'. */
	while (len > 0 && (data[len - 1] == '\n' || data[len - 1] == '\r'))
		len--;
	if (len == 0)
		return;

	long fd_or_err = vs_open(VS_REWIND_DEV, VS_O_WRONLY | VS_O_CLOEXEC);

	if (fd_or_err < 0) {
		if (fd_or_err == -VS_ENOENT)
			__atomic_store_n(&rewind_absent, 1, __ATOMIC_RELAXED);
		return;
	}

	char buf[VS_LINE_MAX];
	size_t out_len = 0;

	if (len <= VS_LINE_MAX - 1u) {
		for (size_t i = 0; i < len; i++) {
			char c = data[i];

			buf[i] = (c == '\n' || c == '\r') ? ' ' : c;
		}
		out_len = len;
	} else {
		out_len = vs_compact_oversized_json(data, len, buf, sizeof buf);
		if (out_len == 0) {
			vs_close((int)fd_or_err);
			return;
		}
	}
	buf[out_len] = '\n';

	for (;;) {
		long r = vs_write((int)fd_or_err, buf, out_len + 1u);

		if (r >= 0 || r != -VS_EINTR)
			break;
	}
	vs_close((int)fd_or_err);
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
		long fd_or_err = vs_open(VS_URANDOM_DEV, VS_O_RDONLY | VS_O_CLOEXEC);

		if (fd_or_err >= 0) {
			while (got < sizeof bytes) {
				long r = vs_read((int)fd_or_err, bytes + got, sizeof bytes - got);

				if (r > 0) {
					got += (size_t)r;
					continue;
				}
				if (r == -VS_EINTR)
					continue;
				break;
			}
			vs_close((int)fd_or_err);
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

VS_EXPORT VS_NO_COV uint64_t instrumentation_request_abi_version(uint64_t requested)
{
	return requested < 2ull ? requested : 2ull;
}

VS_EXPORT VS_NO_COV const uint64_t *coverage_lease_generation_addr(void)
{
	static uint64_t fallback_gen = 1ull;
	unsigned char *cov = vs_cov_region();

	if (!cov)
		return &fallback_gen;
	uint64_t *gen = vs_u64(cov, VS_COV_LEASE_GENERATION);
	uint64_t zero = 0ull;

	(void)__atomic_compare_exchange_n(gen, &zero, 1ull, 0, __ATOMIC_RELEASE, __ATOMIC_RELAXED);
	return gen;
}

VS_EXPORT VS_NO_COV uint64_t notify_coverage_v2(size_t edge, uint64_t folded_hits)
{
	unsigned char *cov = vs_cov_region();

	if (!cov)
		return (1ull << VS_LEASE_EPOCH_SHIFT) | (VS_LEASE_FIELD_MASK << VS_LEASE_GRANTED_SHIFT) |
		       VS_LEASE_FIELD_MASK;

	uint64_t delta = folded_hits < 255ull ? folded_hits + 1ull : 255ull;
	uint8_t count = 255u;
	uint32_t base_ppm = vs_effective_edge_pause_ppm(cov);
	uint32_t mode = __atomic_load_n(vs_u32(cov, VS_COV_EDGE_PAUSE_MODE), __ATOMIC_RELAXED);
	uint32_t eff_ppm = base_ppm;

	if (edge < VS_COV_COUNTERS_LEN) {
		count = vs_record_counter_n(cov, edge, delta);
		eff_ppm = vs_adaptive_edge_pause_ppm(base_ppm, mode, count);
		vs_maybe_edge_pause(cov, edge, eff_ppm);
	}

	uint64_t grant = vs_bucket_grant(count);

	if (eff_ppm > 0u) {
		uint64_t eps_cap = eff_ppm >= 500000u ? 0ull : (uint64_t)(1000000u / eff_ppm - 1u);

		if (eps_cap > VS_LEASE_FIELD_MASK)
			eps_cap = VS_LEASE_FIELD_MASK;
		if (grant > eps_cap)
			grant = eps_cap;
	}

	uint64_t epoch = __atomic_load_n(vs_u64(cov, VS_COV_LEASE_GENERATION), __ATOMIC_ACQUIRE) &
			 VS_LEASE_EPOCH_MASK;

	return (epoch << VS_LEASE_EPOCH_SHIFT) | ((grant & VS_LEASE_FIELD_MASK) << VS_LEASE_GRANTED_SHIFT) |
	       (grant & VS_LEASE_FIELD_MASK);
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
