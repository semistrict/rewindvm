// SPDX-License-Identifier: MIT

package random

import "testing"

func TestRandomChoice(t *testing.T) {
	if got := RandomChoice([]string{}); got != "" {
		t.Fatalf("expected empty zero value, got %q", got)
	}
	items := []string{"a", "b", "c"}
	seen := map[string]bool{}
	for i := 0; i < 64; i++ {
		seen[RandomChoice(items)] = true
	}
	if len(seen) < 2 {
		t.Fatalf("expected varied picks from RandomChoice, got %v", seen)
	}
}
