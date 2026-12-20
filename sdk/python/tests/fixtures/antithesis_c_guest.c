/* SPDX-License-Identifier: MIT */
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

extern void fuzz_json_data(const char *data, size_t len);
extern void fuzz_flush(void);
extern uint64_t fuzz_get_random(void);
extern size_t init_coverage_module(size_t edge_count, const char *symbol_file_name);
extern bool notify_coverage(size_t edge);
extern void __sanitizer_cov_trace_pc_guard_init(uint32_t *start, uint32_t *stop);
extern void __sanitizer_cov_trace_pc_guard_internal(uint32_t *guard, uint64_t edge);
extern void __sanitizer_cov_trace_pc_guard(uint32_t *guard);

static void emit(const char *json)
{
	fuzz_json_data(json, strlen(json));
	fuzz_flush();
}

static uint32_t manual_guards[8];

__attribute__((noinline)) static uint64_t exercise_edges(uint64_t r)
{
	uint64_t acc = 0;

	if (r & 1u) {
		__sanitizer_cov_trace_pc_guard(&manual_guards[0]);
		acc += 11u;
	} else {
		__sanitizer_cov_trace_pc_guard(&manual_guards[1]);
		acc += 23u;
	}
	if (r & 2u) {
		__sanitizer_cov_trace_pc_guard_internal(&manual_guards[2], 2u);
		acc ^= 0x55aa55aau;
	}
	if (r & 4u) {
		__sanitizer_cov_trace_pc_guard_internal(&manual_guards[3], 3u);
		acc += 37u;
	}
	return acc;
}

int main(void)
{
	__sanitizer_cov_trace_pc_guard_init(manual_guards, manual_guards + 8);
	uint64_t r = fuzz_get_random();
	uint64_t acc = exercise_edges(r);

	/* Startup catalog entry (hit: false) must never fail a run. */
	emit("{\"antithesis_assert\":{\"hit\":false,\"must_hit\":true,"
	     "\"assert_type\":\"always\",\"display_type\":\"Always\","
	     "\"condition\":false,\"id\":\"catalog_only\",\"message\":\"catalog_only\"}}");

	/* Exercise dynamic coverage module registration + 1-based max edge index. */
	size_t off = init_coverage_module(32, "c_dyn.sym");
	bool ret1 = notify_coverage(off + 1);
	bool ret32 = notify_coverage(off + 32);

	char line[512];

	snprintf(line, sizeof line,
		 "{\"antithesis_assert\":{\"hit\":true,\"must_hit\":true,"
		 "\"assert_type\":\"always\",\"display_type\":\"Always\","
		 "\"condition\":%s,\"id\":\"c_libvoidstar_abi\",\"message\":\"c_libvoidstar_abi\","
		 "\"details\":{\"rand\":%llu,\"acc\":%llu,\"ret1\":%d,\"ret32\":%d}}}",
		 (r != 0 && !ret1 && !ret32) ? "true" : "false",
		 (unsigned long long)r, (unsigned long long)acc, (int)ret1, (int)ret32);
	emit(line);

	/* Emit Antithesis setup_complete so --warm-until-signal and wait_signal wake. */
	snprintf(line, sizeof line,
		 "{\"antithesis_setup\":{\"status\":\"complete\","
		 "\"details\":{\"lang\":\"c\",\"rand\":%llu}}}",
		 (unsigned long long)r);
	emit(line);

	/* Pause briefly in virtual time so warm-root snapshots pause cleanly
	 * before post-setup branch work and randomness draws execute. */
	struct timespec ts = { .tv_sec = 0, .tv_nsec = 2000000L };

	nanosleep(&ts, NULL);

	/* Draw fresh randomness after setup_complete so post-warm branches diverge. */
	uint64_t post = fuzz_get_random();
	uint64_t post_acc = exercise_edges(post);
	const char *mode = getenv("FAIL_MODE");

	if (mode && strcmp(mode, "always") == 0) {
		snprintf(line, sizeof line,
			 "{\"antithesis_assert\":{\"hit\":true,\"must_hit\":true,"
			 "\"assert_type\":\"always\",\"display_type\":\"Always\","
			 "\"condition\":false,\"id\":\"c_invariant\",\"message\":\"c_invariant\","
			 "\"details\":{\"post\":%llu,\"acc\":%llu}}}",
			 (unsigned long long)post, (unsigned long long)post_acc);
		emit(line);
	} else if (mode && strcmp(mode, "oversized") == 0) {
		/* Emit a >6 KiB JSON payload with a nested `id` inside `details` before the
		 * real assertion fields to verify libvoidstar compacts it into valid JSON. */
		static char big[7168];
		size_t p = (size_t)snprintf(
			big, sizeof big,
			"{\"antithesis_assert\":{\"details\":{\"id\":\"nested_decoy\",\"blob\":\"");
		for (size_t i = 0; i < 5200 && p + 512 < sizeof big; i++)
			big[p++] = (char)('a' + (i % 26));
		snprintf(big + p, sizeof big - p,
			 "\"},\"hit\":true,\"must_hit\":true,\"assert_type\":\"always\","
			 "\"display_type\":\"Always\",\"condition\":false,"
			 "\"id\":\"c_oversized_invariant\",\"message\":\"c_oversized_invariant\"}}");
		emit(big);
	} else if (mode && strcmp(mode, "oversized_guidance") == 0) {
		/* Emit >6 KiB numeric and boolean antithesis_guidance payloads with bulky
		 * location metadata to verify libvoidstar compacts them cleanly. */
		static char big[7168];
		size_t p = (size_t)snprintf(
			big, sizeof big,
			"{\"antithesis_guidance\":{\"location\":{\"id\":\"decoy\",\"pad\":\"");
		for (size_t i = 0; i < 5200 && p + 512 < sizeof big; i++)
			big[p++] = (char)('a' + (i % 26));
		snprintf(big + p, sizeof big - p,
			 "\"},\"guidance_type\":\"numeric\",\"hit\":true,\"maximize\":true,"
			 "\"id\":\"c_oversized_num\",\"message\":\"c_oversized_num\","
			 "\"guidance_data\":{\"left\":6.5,\"right\":10.0}}}");
		emit(big);

		p = (size_t)snprintf(
			big, sizeof big,
			"{\"antithesis_guidance\":{\"location\":{\"pad\":\"");
		for (size_t i = 0; i < 5200 && p + 512 < sizeof big; i++)
			big[p++] = (char)('a' + (i % 26));
		snprintf(big + p, sizeof big - p,
			 "\"},\"guidance_type\":\"boolean\",\"hit\":true,\"maximize\":true,"
			 "\"id\":\"c_oversized_bool\",\"message\":\"c_oversized_bool\","
			 "\"guidance_data\":{\"a\":true,\"b\":false,\"c\":true}}}");
		emit(big);

		/* Also test an oversized (>4.8 KiB) boolean guidance_data object itself. */
		p = (size_t)snprintf(
			big, sizeof big,
			"{\"antithesis_guidance\":{\"guidance_type\":\"boolean\",\"hit\":true,"
			"\"maximize\":true,\"id\":\"c_oversized_bool_map\","
			"\"message\":\"c_oversized_bool_map\",\"guidance_data\":{");
		for (int k = 0; k < 7; k++) {
			if (k > 0)
				big[p++] = ',';
			big[p++] = '"';
			for (int j = 0; j < 700 && p + 64 < sizeof big; j++)
				big[p++] = (char)('a' + ((k + j) % 26));
			p += (size_t)snprintf(big + p, sizeof big - p, "_%d\":%s", k,
					      (k < 3) ? "true" : "false");
		}
		snprintf(big + p, sizeof big - p, "}}}");
		emit(big);
	} else if (mode && strcmp(mode, "branch") == 0 && (post & 3u) == 0u) {
		snprintf(line, sizeof line,
			 "{\"antithesis_assert\":{\"hit\":true,\"must_hit\":true,"
			 "\"assert_type\":\"always\",\"display_type\":\"Always\","
			 "\"condition\":false,\"id\":\"c_branch_bug\",\"message\":\"c_branch_bug\","
			 "\"details\":{\"post\":%llu}}}",
			 (unsigned long long)post);
		emit(line);
	}

	return 0;
}
