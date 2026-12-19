// SPDX-License-Identifier: MIT

package lifecycle

import "testing"

func TestLifecycleNoopOutsideRewind(t *testing.T) {
	SetupComplete(map[string]any{"nodes": 3})
	SendEvent("leader elected", map[string]any{"term": 2})
	if got := sanitizeSignal("  leader\t elected "); got != "leader_elected" {
		t.Fatalf("unexpected signal name: %q", got)
	}
}
