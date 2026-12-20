/* SPDX-License-Identifier: MIT */
/*
 * Guest test binary exercising Antithesis linkage ABI v2 coverage leases and
 * deterministic EPS-lite edge pausing through auto-injected /usr/lib/libvoidstar.so.
 */

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

extern void fuzz_json_data(const char *data, size_t len);
extern void fuzz_flush(void);
extern size_t init_coverage_module(size_t edge_count, const char *symbol_file_name);
extern uint64_t instrumentation_request_abi_version(uint64_t requested);
extern const uint64_t *coverage_lease_generation_addr(void);
extern uint64_t notify_coverage_v2(size_t edge, uint64_t folded_hits);

#define LEASE_EPOCH_SHIFT 40u
#define LEASE_GRANTED_SHIFT 20u
#define LEASE_FIELD_MASK 0xFFFFFull
#define LEASE_EPOCH_MASK 0xFFFFFFull

static void emit_json(const char *s)
{
	fuzz_json_data(s, strlen(s));
	fuzz_flush();
}

static void assert_always(const char *id, bool cond, const char *detail)
{
	char buf[512];
	int n = snprintf(
		buf, sizeof buf,
		"{\"antithesis_assert\":{\"hit\":true,\"must_hit\":true,\"assert_type\":\"always\","
		"\"condition\":%s,\"id\":\"%s\",\"message\":\"%s\",\"details\":{\"info\":\"%s\"}}}",
		cond ? "true" : "false", id, id, detail);
	if (n > 0)
		emit_json(buf);
}

static uint64_t lease_hit(uint64_t *lease_word, const uint64_t *gen_addr, size_t edge_plus_off,
			  uint64_t *ffi_calls)
{
	uint64_t word = *lease_word;
	uint64_t rem = word & LEASE_FIELD_MASK;
	uint64_t cur_epoch = __atomic_load_n(gen_addr, __ATOMIC_ACQUIRE) & LEASE_EPOCH_MASK;

	if (rem != 0 && ((word >> LEASE_EPOCH_SHIFT) & LEASE_EPOCH_MASK) == cur_epoch) {
		*lease_word = word - 1ull;
		return word - 1ull;
	}
	uint64_t granted = (word >> LEASE_GRANTED_SHIFT) & LEASE_FIELD_MASK;
	uint64_t folded = granted >= rem ? (granted - rem) : 0ull;

	(*ffi_calls)++;
	uint64_t fresh = notify_coverage_v2(edge_plus_off, folded);
	*lease_word = fresh;
	return fresh;
}

int main(void)
{
	uint64_t v1 = instrumentation_request_abi_version(1);
	uint64_t v2 = instrumentation_request_abi_version(2);
	uint64_t v3 = instrumentation_request_abi_version(3);

	assert_always("abi_version_negotiation", v1 == 1 && v2 == 2 && v3 == 2,
		      "expected v1=1, v2=2, v3=2");

	const uint64_t *gen_addr = coverage_lease_generation_addr();
	assert_always("lease_gen_addr_non_null", gen_addr != NULL, "non-null lease gen");
	if (!gen_addr)
		return 2;

	uint64_t gen_boot = __atomic_load_n(gen_addr, __ATOMIC_ACQUIRE);
	assert_always("lease_gen_boot_nonzero", gen_boot >= 1, "boot gen >= 1");

	size_t base_off = init_coverage_module(16, "v2_leases_test.syms");
	uint64_t leases[17];

	memset(leases, 0, sizeof leases);

	/*
	 * Hit edge 1 300 times before setup_complete. When EPS-lite is off
	 * (default), bucket-aware leases cache hits locally so 300 hits take
	 * far fewer than 300 FFI calls (10 calls across AFL buckets 1, 2, 3, 4,
	 * 8, 16, 32, 64, 128, 255, then 0 FFI calls for hits 256..300).
	 */
	uint64_t boot_ffi_calls = 0;

	for (int i = 0; i < 300; i++)
		(void)lease_hit(&leases[1], gen_addr, base_off + 1u, &boot_ffi_calls);

	/*
	 * Hit edge 12 exactly 3 times: AFL bucket 3 (1 << 2) must not be skipped
	 * by a cached lease after count 2, so all 3 hits must call into
	 * notify_coverage_v2 and update the shared counter to 3.
	 */
	uint64_t edge12_calls = 0;

	for (int i = 0; i < 3; i++)
		(void)lease_hit(&leases[12], gen_addr, base_off + 12u, &edge12_calls);
	assert_always("v2_lease_preserves_bucket_3", edge12_calls == 3,
		      "3 hits must each cross AFL buckets 1, 2, 3");

	const char *check_cache = getenv("EXPECT_LEASE_CACHE");

	if (check_cache != NULL && strcmp(check_cache, "1") == 0) {
		char info[64];

		snprintf(info, sizeof info, "boot_ffi_calls=%llu",
			 (unsigned long long)boot_ffi_calls);
		assert_always("v2_lease_caches_hot_edge", boot_ffi_calls > 0 && boot_ffi_calls <= 12,
			      info);
	}

	/* Signal warm-root readiness while edge 1 holds a large cached lease,
	 * then sleep past one slice boundary so the monitor captures the warm
	 * root before the post-branch check executes. */
	emit_json("{\"antithesis_setup\":{\"status\":\"complete\",\"details\":{\"v2\":true}}}");
	{
		struct timespec ts = { .tv_sec = 0, .tv_nsec = 5000000L };
		nanosleep(&ts, NULL);
	}

	/*
	 * After a branch reset from the warm root, the monitor bumps
	 * HDR_LEASE_GENERATION so the cached lease on edge 1 expires immediately
	 * on the very next hit.
	 */
	uint64_t gen_post = __atomic_load_n(gen_addr, __ATOMIC_ACQUIRE);
	uint64_t post_ffi_calls = 0;
	uint64_t fresh = lease_hit(&leases[1], gen_addr, base_off + 1u, &post_ffi_calls);
	uint64_t fresh_epoch = (fresh >> LEASE_EPOCH_SHIFT) & LEASE_EPOCH_MASK;

	char rev_info[128];

	snprintf(rev_info, sizeof rev_info, "gen_boot=%llu gen_post=%llu calls=%llu epoch=%llu",
		 (unsigned long long)gen_boot, (unsigned long long)gen_post,
		 (unsigned long long)post_ffi_calls, (unsigned long long)fresh_epoch);
	assert_always("v2_lease_revoked_on_branch",
		      gen_post > gen_boot && post_ffi_calls == 1 &&
			      fresh_epoch == (gen_post & LEASE_EPOCH_MASK),
		      rev_info);

	/* Exercise additional edges so EPS-lite injects observable sched_yield pauses. */
	for (size_t e = 2; e <= 10; e++) {
		for (int i = 0; i < 4; i++)
			(void)lease_hit(&leases[e], gen_addr, base_off + e, &post_ffi_calls);
	}

	const char *fail_mode = getenv("FAIL_AFTER_PAUSE");

	if (fail_mode != NULL && strcmp(fail_mode, "1") == 0)
		assert_always("v2_deterministic_fail", false, "intentional replay check");

	return 0;
}
