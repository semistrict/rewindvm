// SPDX-License-Identifier: MIT

// Package wire implements the minimal /dev/rewind and http://rewind/signal
// protocol using only the Go standard library so sdk/go/antithesis-sdk-go has
// zero external module dependencies and works with a single go.mod replace.
package wire

import (
	"encoding/json"
	"io"
	"net/http"
	"net/url"
	"os"
	"strings"
	"sync"
	"time"
)

const (
	device  = "/dev/rewind"
	prefix  = "rewind-sdk 1"
	lineMax = 4000
)

var (
	openOnce sync.Once
	devFile  *os.File
	sentMu   sync.Mutex
	sent     = map[string]bool{}
)

func dev() *os.File {
	openOnce.Do(func() {
		f, err := os.OpenFile(device, os.O_WRONLY, 0)
		if err == nil {
			devFile = f
		}
	})
	return devFile
}

func say(words string) {
	f := dev()
	if f == nil {
		return
	}
	line := prefix + " " + strings.ReplaceAll(words, "\n", " ")
	if len(line) > lineMax {
		line = line[:lineMax]
	}
	_, _ = f.Write([]byte(line + "\n"))
}

// SayOnce writes a /dev/rewind mark line once per (key, process).
func SayOnce(key string, line func() string) {
	if dev() == nil {
		return
	}
	sentMu.Lock()
	first := !sent[key]
	sent[key] = true
	sentMu.Unlock()
	if first {
		say(line())
	}
}

// Signal posts a deterministic control signal to http://rewind/signal/<name>
// when running inside a Rewind VM guest (/dev/rewind present).
func Signal(name string, payload string) {
	if dev() == nil || strings.TrimSpace(name) == "" {
		return
	}
	target := "http://rewind/signal/" + url.PathEscape(name)
	client := &http.Client{Timeout: 30 * time.Second}
	resp, err := client.Post(target, "text/plain; charset=utf-8", strings.NewReader(payload))
	if err != nil {
		return
	}
	_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, 4096))
	_ = resp.Body.Close()
}

// SanitizeID normalizes a human-readable assertion or signal message into a
// space-free /dev/rewind identifier.
func SanitizeID(message, fallback string) string {
	trimmed := strings.TrimSpace(message)
	if trimmed == "" {
		return fallback
	}
	var b strings.Builder
	b.Grow(len(trimmed))
	lastSep := false
	for _, r := range trimmed {
		if r <= 0x20 || r == 0x7f {
			if !lastSep {
				b.WriteByte('_')
				lastSep = true
			}
		} else {
			b.WriteRune(r)
			lastSep = false
		}
	}
	out := strings.Trim(b.String(), "_")
	if out == "" {
		return fallback
	}
	return out
}

// FormatDetails encodes a detail map as deterministic sorted JSON.
func FormatDetails(details map[string]any) string {
	if len(details) == 0 {
		return ""
	}
	raw, err := json.Marshal(details)
	if err != nil {
		return ""
	}
	return string(raw)
}
