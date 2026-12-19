#!/bin/sh
set -eu

OUT="${ANTITHESIS_SDK_LOCAL_OUTPUT:?ANTITHESIS_SDK_LOCAL_OUTPUT must be set}"

# Synthetic degraded-mode property emitted by antithesis-sdk-go when CGO_ENABLED=0.
printf '%s\n' '{"antithesis_assert":{"hit":true,"must_hit":true,"assert_type":"always","display_type":"Always","condition":false,"id":"Go application under test compiled with CGO enabled","message":"Go application under test compiled with CGO enabled"}}' >> "$OUT"

# Setup complete lifecycle event.
printf '%s\n' '{"antithesis_setup":{"status":"complete","details":{"mode":"fallback"}}}' >> "$OUT"

# Custom event signal.
printf '%s\n' '{"fallback_done":{"ok":true}}' >> "$OUT"

# Passing assertion.
printf '%s\n' '{"antithesis_assert":{"hit":true,"must_hit":true,"assert_type":"always","display_type":"Always","condition":true,"id":"fallback_ok","message":"fallback_ok"}}' >> "$OUT"
