// SPDX-License-Identifier: MIT

// Package random is a drop-in Rewind VM bridge for
// github.com/antithesishq/antithesis-sdk-go/random. Inside Rewind VM guests,
// crypto/rand reads from KVM's deterministic virtio-rng / getrandom stream,
// keeping every draw reproducible per branch seed.
package random

import (
	crand "crypto/rand"
	"encoding/binary"
)

// GetRandom returns a uniformly distributed uint64 drawn from crypto/rand.
func GetRandom() uint64 {
	var buf [8]byte
	if _, err := crand.Read(buf[:]); err != nil {
		return 0
	}
	return binary.LittleEndian.Uint64(buf[:])
}

// RandomChoice picks one element uniformly from things, or returns the zero
// value of T when things is empty.
func RandomChoice[T any](things []T) T {
	var zero T
	n := len(things)
	if n == 0 {
		return zero
	}
	return things[GetRandom()%uint64(n)]
}
