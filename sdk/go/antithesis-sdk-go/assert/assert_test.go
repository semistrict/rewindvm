// SPDX-License-Identifier: MIT

package assert

import "testing"

func TestSanitizeIDAndFormatDetails(t *testing.T) {
	if got := sanitizeID("Two leaders using the same term"); got != "Two_leaders_using_the_same_term" {
		t.Fatalf("unexpected sanitized id: %q", got)
	}
	if got := sanitizeID("  hello\t\nworld  "); got != "hello_world" {
		t.Fatalf("unexpected whitespace handling: %q", got)
	}
	if got := sanitizeID(""); got != "antithesis" {
		t.Fatalf("expected fallback id, got %q", got)
	}
	if got := formatDetails(nil); got != "" {
		t.Fatalf("expected empty details, got %q", got)
	}
	if got := formatDetails(map[string]any{"b": 2, "a": 1}); got != `{"a":1,"b":2}` {
		t.Fatalf("expected deterministic sorted JSON, got %q", got)
	}
}

func TestAssertNoopOutsideRewind(t *testing.T) {
	Always(true, "always ok", map[string]any{"n": 1})
	AlwaysOrUnreachable(false, "always fail", nil)
	Sometimes(true, "sometimes hit", nil)
	Reachable("reached state", map[string]any{"ok": true})
	Unreachable("never reached", nil)
}
