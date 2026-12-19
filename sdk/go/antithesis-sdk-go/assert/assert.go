// SPDX-License-Identifier: MIT

// Package assert is a zero-dependency drop-in Rewind VM bridge for
// github.com/antithesishq/antithesis-sdk-go/assert. Add a single replace
// directive in go.mod to route embedded Antithesis assertions to /dev/rewind:
//
//	replace github.com/antithesishq/antithesis-sdk-go => /path/to/rewindvm/sdk/go/antithesis-sdk-go
package assert

import "github.com/antithesishq/antithesis-sdk-go/internal/wire"

func sanitizeID(message string) string {
	return wire.SanitizeID(message, "antithesis")
}

func formatDetails(details map[string]any) string {
	return wire.FormatDetails(details)
}

func withDetails(words, details string) string {
	if details == "" {
		return words
	}
	return words + " " + details
}

// Always asserts that condition is true every time this line executes.
func Always(condition bool, message string, details map[string]any) {
	id := sanitizeID(message)
	if condition {
		wire.SayOnce("always pass "+id, func() string { return "always pass " + id })
	} else {
		d := formatDetails(details)
		wire.SayOnce("always fail "+id, func() string { return withDetails("always fail "+id, d) })
	}
}

// AlwaysOrUnreachable asserts that condition is true whenever this line is
// reached (passing even if the line never executes in a given run).
func AlwaysOrUnreachable(condition bool, message string, details map[string]any) {
	Always(condition, message, details)
}

// Sometimes records that some exploration run should observe condition == true.
func Sometimes(condition bool, message string, details map[string]any) {
	id := sanitizeID(message)
	words := "sometimes miss " + id
	if condition {
		words = "sometimes hit " + id
	}
	wire.SayOnce(words, func() string { return words })
}

// Reachable records that some exploration run should reach this line.
func Reachable(message string, details map[string]any) {
	id := sanitizeID(message)
	words := "sometimes hit " + id
	wire.SayOnce(words, func() string { return words })
}

// Unreachable asserts that no run should ever reach this line.
func Unreachable(message string, details map[string]any) {
	id := sanitizeID(message)
	d := formatDetails(details)
	wire.SayOnce("unreachable "+id, func() string { return withDetails("unreachable "+id, d) })
}
