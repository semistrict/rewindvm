#!/bin/sh
set -eu

OUT="${ANTITHESIS_SDK_LOCAL_OUTPUT:-/dev/rewind}"

# Startup property catalog declarations (hit: false).
printf '%s\n' '{"antithesis_assert":{"hit":false,"must_hit":true,"assert_type":"always","condition":false,"id":"always_required","message":"always_required"}}' > "$OUT"
printf '%s\n' '{"antithesis_assert":{"hit":false,"must_hit":false,"assert_type":"always","condition":false,"id":"always_optional","message":"always_optional"}}' > "$OUT"
printf '%s\n' '{"antithesis_assert":{"hit":false,"must_hit":true,"assert_type":"sometimes","condition":false,"id":"sometimes_hit","message":"sometimes_hit"}}' > "$OUT"
printf '%s\n' '{"antithesis_assert":{"hit":false,"must_hit":true,"assert_type":"sometimes","condition":false,"id":"sometimes_never","message":"sometimes_never"}}' > "$OUT"
printf '%s\n' '{"antithesis_assert":{"hit":false,"must_hit":true,"assert_type":"reachability","condition":false,"id":"reachable_never","message":"reachable_never"}}' > "$OUT"
printf '%s\n' '{"antithesis_assert":{"hit":false,"must_hit":false,"assert_type":"reachability","condition":false,"id":"unreachable_safe","message":"unreachable_safe"}}' > "$OUT"

# Pre-warm-root Sometimes hit (must be counted once in the campaign, NOT once per branch).
printf '%s\n' '{"antithesis_assert":{"hit":true,"must_hit":true,"assert_type":"sometimes","condition":true,"id":"sometimes_warmup_only","message":"sometimes_warmup_only"}}' > "$OUT"

# Signal warm-root readiness after catalog registration so child branches
# inherit registered properties across warm-root snapshots.
printf '%s\n' '{"antithesis_setup":{"status":"complete","details":{"suite":"guidance_catalog"}}}' > "$OUT"
sleep 0.01

# Numeric guidance (maximize: true -> best left - right = -3.0).
printf '%s\n' '{"antithesis_guidance":{"guidance_type":"numeric","id":"lag_margin","message":"lag_margin","hit":true,"maximize":true,"guidance_data":{"left":2.0,"right":10.0}}}' > "$OUT"
printf '%s\n' '{"antithesis_guidance":{"guidance_type":"numeric","id":"lag_margin","message":"lag_margin","hit":true,"maximize":true,"guidance_data":{"left":7.0,"right":10.0}}}' > "$OUT"
# Catalog guidance (hit: false) must be ignored.
printf '%s\n' '{"antithesis_guidance":{"guidance_type":"numeric","id":"lag_margin","message":"lag_margin","hit":false,"maximize":true,"guidance_data":{"left":999.0,"right":0.0}}}' > "$OUT"

# Numeric guidance (maximize: false -> best left - right = 1.0).
printf '%s\n' '{"antithesis_guidance":{"guidance_type":"numeric","id":"headroom","message":"headroom","hit":true,"maximize":false,"guidance_data":{"left":9.0,"right":4.0}}}' > "$OUT"
printf '%s\n' '{"antithesis_guidance":{"guidance_type":"numeric","id":"headroom","message":"headroom","hit":true,"maximize":false,"guidance_data":{"left":5.0,"right":4.0}}}' > "$OUT"

# Boolean guidance (maximize: true -> best true_count = 2.0).
printf '%s\n' '{"antithesis_guidance":{"guidance_type":"boolean","id":"all_checks","message":"all_checks","hit":true,"maximize":true,"guidance_data":{"a":true,"b":false}}}' > "$OUT"
printf '%s\n' '{"antithesis_guidance":{"guidance_type":"boolean","id":"all_checks","message":"all_checks","hit":true,"maximize":true,"guidance_data":{"a":true,"b":true}}}' > "$OUT"

# Live property evaluations.
printf '%s\n' '{"antithesis_assert":{"hit":true,"must_hit":true,"assert_type":"always","condition":true,"id":"always_required","message":"always_required"}}' > "$OUT"
printf '%s\n' '{"antithesis_assert":{"hit":true,"must_hit":true,"assert_type":"sometimes","condition":true,"id":"sometimes_hit","message":"sometimes_hit"}}' > "$OUT"
printf '%s\n' '{"antithesis_assert":{"hit":true,"must_hit":true,"assert_type":"sometimes","condition":false,"id":"sometimes_never","message":"sometimes_never"}}' > "$OUT"

if [ "${SATISFY_ALL:-0}" = "1" ]; then
    printf '%s\n' '{"antithesis_assert":{"hit":true,"must_hit":true,"assert_type":"sometimes","condition":true,"id":"sometimes_never","message":"sometimes_never"}}' > "$OUT"
    printf '%s\n' '{"antithesis_assert":{"hit":true,"must_hit":true,"assert_type":"reachability","condition":true,"id":"reachable_never","message":"reachable_never"}}' > "$OUT"
fi
