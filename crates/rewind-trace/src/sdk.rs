//! The marks the Rewind SDK (and Antithesis SDKs) write from inside a job.
//!
//! A program asserts what must hold, and marks where its tests start and
//! end, by writing a line to `/dev/rewind`, which the trace keeps as a mark
//! with the process, thread and step that wrote it. Native Rewind SDK
//! libraries under `sdk/` write lines of the form:
//!
//! ```text
//! rewind-sdk 1 always pass <id>
//! rewind-sdk 1 always fail <id> <message>
//! rewind-sdk 1 sometimes hit <id>
//! rewind-sdk 1 sometimes miss <id>
//! rewind-sdk 1 unreachable <id> <message>
//! rewind-sdk 1 test-begin <name>
//! rewind-sdk 1 test-end pass|fail|skip <name>
//! ```
//!
//! where an id has no spaces and a message or a test's name is the rest
//! of the line.
//!
//! Programs instrumented with any official Antithesis SDK (Rust, C, C++, Go,
//! Python, Java, JS/TS, .NET) or the Antithesis JSONL Fallback API also write
//! single-line JSON objects to `/dev/rewind` (via Rewind's `libvoidstar.so`
//! shim or `ANTITHESIS_SDK_LOCAL_OUTPUT=/dev/rewind`). This module decodes
//! `antithesis_assert` records into [`SdkMark`] values and decodes
//! `antithesis_setup` / custom event records via [`parse_antithesis_signal`].

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Event;

/// The word every SDK mark starts with.
pub const PREFIX: &str = "rewind-sdk";

/// The version of the lines this module reads. A library that writes
/// another is not one this build reads.
pub const VERSION: &str = "1";

const ALWAYS: &str = "always";
const SOMETIMES: &str = "sometimes";
const UNREACHABLE: &str = "unreachable";
const TEST_BEGIN: &str = "test-begin";
const TEST_END: &str = "test-end";
const PASS: &str = "pass";
const FAIL: &str = "fail";
const SKIP: &str = "skip";
const HIT: &str = "hit";
const MISS: &str = "miss";

/// One SDK mark.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SdkMark {
    /// A condition that must hold every time the program checks it: held
    /// or not, with what the program said when it did not.
    Always {
        id: String,
        held: bool,
        message: String,
    },
    /// A condition some run should make true: whether this check of it
    /// was true.
    Sometimes { id: String, hit: bool },
    /// A place no run should reach, reached.
    Unreachable { id: String, message: String },
    /// A test started.
    TestBegin { name: String },
    /// A test ended.
    TestEnd { name: String, result: TestResult },
}

/// How a test ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TestResult {
    Pass,
    Fail,
    Skip,
}

impl fmt::Display for TestResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let word = match self {
            TestResult::Pass => PASS,
            TestResult::Fail => FAIL,
            TestResult::Skip => SKIP,
        };
        write!(f, "{word}")
    }
}

/// Antithesis Go SDK degraded-mode synthetic assertion emitted whenever a Go
/// binary is built with `CGO_ENABLED=0` and uses local JSONL output. Ignoring
/// it keeps static Go binaries usable without spurious assertion failures.
const GO_CGO_DEGRADED_ASSERT_ID: &str = "Go application under test compiled with CGO enabled";

fn sanitize_antithesis_id(raw: &str, fallback: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return fallback.to_string();
    }
    let mut out = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        if ch.is_ascii_whitespace() || ch.is_control() {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    out
}

fn format_antithesis_value(value: Option<&Value>) -> String {
    let Some(v) = value else {
        return String::new();
    };
    let raw = match v {
        Value::Null => return String::new(),
        Value::Object(map) if map.is_empty() => return String::new(),
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    };
    raw.chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_string()
}

fn parse_antithesis_mark(text: &str) -> Option<SdkMark> {
    let root: Value = serde_json::from_str(text).ok()?;
    let assert_obj = root.as_object()?.get("antithesis_assert")?.as_object()?;

    let hit = assert_obj.get("hit").and_then(Value::as_bool)?;
    let raw_id = assert_obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            assert_obj
                .get("message")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
        })?;
    let raw_message = assert_obj
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if raw_id == GO_CGO_DEGRADED_ASSERT_ID || raw_message == GO_CGO_DEGRADED_ASSERT_ID {
        return None;
    }

    let id = sanitize_antithesis_id(raw_id, "antithesis");
    let assert_type = assert_obj.get("assert_type").and_then(Value::as_str)?;
    let must_hit = assert_obj
        .get("must_hit")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // Startup catalog declarations emit `hit: false`. Skip `always` and
    // `unreachable` declarations (they must not fail the run), while mapping
    // `sometimes` / `reachable` (`must_hit: true`) declarations to
    // `Sometimes { id, hit: false }` so never-reached properties still appear
    // in coverage reports without failing the run.
    if !hit {
        return match assert_type {
            "sometimes" => Some(SdkMark::Sometimes { id, hit: false }),
            "reachability" if must_hit => Some(SdkMark::Sometimes { id, hit: false }),
            _ => None,
        };
    }

    let condition = assert_obj.get("condition").and_then(Value::as_bool)?;

    let details = format_antithesis_value(assert_obj.get("details"));
    let message = if !raw_message.is_empty() && raw_message != raw_id {
        if details.is_empty() {
            raw_message.to_string()
        } else {
            format!("{raw_message} {details}")
        }
    } else {
        details
    };

    match assert_type {
        "always" => Some(SdkMark::Always {
            id,
            held: condition,
            message,
        }),
        "sometimes" => Some(SdkMark::Sometimes { id, hit: condition }),
        "reachability" => {
            if !must_hit && !condition {
                Some(SdkMark::Unreachable { id, message })
            } else {
                Some(SdkMark::Sometimes { id, hit: condition })
            }
        }
        _ => None,
    }
}

/// Kind of Antithesis guided assertion (`numeric` or `boolean`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GuidanceKind {
    Numeric,
    Boolean,
}

/// One live (`hit: true`) Antithesis guidance observation parsed from
/// `/dev/rewind` JSONL (`{"antithesis_guidance": {...}}`).
#[derive(Clone, Debug, PartialEq)]
pub struct AntithesisGuidance {
    pub id: String,
    pub kind: GuidanceKind,
    pub maximize: bool,
    /// Order-preserving score to maximize in guided search: higher is always
    /// closer to the guidance objective (breaking `always_*` or hitting
    /// `sometimes_*`).
    pub score: u64,
    /// Human-readable metric (`left - right` for numeric; count of `true` keys
    /// for `maximize: true` boolean or `false` keys for `maximize: false`).
    pub value: f64,
}

/// Maps any finite `f64` onto a `u64` with the exact same total order
/// (`a < b` implies `f64_to_sortable_u64(a) < f64_to_sortable_u64(b)`).
/// Canonicalizes `-0.0` to `+0.0` and returns `None` for `NaN` or infinities.
pub fn f64_to_sortable_u64(val: f64) -> Option<u64> {
    if !val.is_finite() {
        return None;
    }
    let canonical = if val == 0.0 { 0.0f64 } else { val };
    let bits = canonical.to_bits();
    Some(if bits & (1u64 << 63) != 0 {
        !bits
    } else {
        bits ^ (1u64 << 63)
    })
}

/// Inverse of [`f64_to_sortable_u64`].
pub fn sortable_u64_to_f64(sortable: u64) -> f64 {
    let bits = if sortable & (1u64 << 63) != 0 {
        sortable ^ (1u64 << 63)
    } else {
        !sortable
    };
    f64::from_bits(bits)
}

/// Parses a live (`hit: true`) Antithesis `numeric` or `boolean` guidance
/// record (`{"antithesis_guidance": {...}}`). Startup catalog declarations
/// (`hit: false`), non-finite operands, and unsupported guidance types return
/// `None`.
pub fn parse_antithesis_guidance(text: &str) -> Option<AntithesisGuidance> {
    let trimmed = text.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let root: Value = serde_json::from_str(trimmed).ok()?;
    let g = root.as_object()?.get("antithesis_guidance")?.as_object()?;
    if g.get("hit").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let raw_id = g
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            g.get("message")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
        })?;
    let id = sanitize_antithesis_id(raw_id, "guidance");
    let maximize = g.get("maximize").and_then(Value::as_bool)?;
    let data = g.get("guidance_data")?.as_object()?;
    let gtype = g.get("guidance_type").and_then(Value::as_str)?;

    match gtype {
        "numeric" => {
            let left = data.get("left").and_then(Value::as_f64)?;
            let right = data.get("right").and_then(Value::as_f64)?;
            if !left.is_finite() || !right.is_finite() {
                return None;
            }
            let diff = left - right;
            if !diff.is_finite() {
                return None;
            }
            let objective = if maximize { diff } else { -diff };
            let score = f64_to_sortable_u64(objective)?;
            Some(AntithesisGuidance {
                id,
                kind: GuidanceKind::Numeric,
                maximize,
                score,
                value: diff,
            })
        }
        "boolean" => {
            let mut true_count = data
                .get("_true_count")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let mut false_count = data
                .get("_false_count")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            for v in data.values() {
                if let Some(b) = v.as_bool() {
                    if b {
                        true_count = true_count.saturating_add(1);
                    } else {
                        false_count = false_count.saturating_add(1);
                    }
                }
            }
            if true_count == 0 && false_count == 0 {
                return None;
            }
            let score = if maximize { true_count } else { false_count };
            Some(AntithesisGuidance {
                id,
                kind: GuidanceKind::Boolean,
                maximize,
                score,
                value: score as f64,
            })
        }
        _ => None,
    }
}

/// Property category for campaign-level property catalog aggregation across
/// both native Rewind SDK assertions and Antithesis JSONL assertions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PropertyKind {
    Always,
    AlwaysOrUnreachable,
    Sometimes,
    Reachable,
    Unreachable,
}

impl PropertyKind {
    pub fn as_str(self) -> &'static str {
        match self {
            PropertyKind::Always => "always",
            PropertyKind::AlwaysOrUnreachable => "always_or_unreachable",
            PropertyKind::Sometimes => "sometimes",
            PropertyKind::Reachable => "reachable",
            PropertyKind::Unreachable => "unreachable",
        }
    }
}

/// One property catalog registration (`hit: false`) or live evaluation
/// (`hit: true`) parsed from a `/dev/rewind` mark line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SdkPropertyEvent {
    pub id: String,
    pub kind: PropertyKind,
    pub must_hit: bool,
    pub hit: bool,
    pub condition: bool,
}

/// Single-authority parser for campaign-level property catalog & evaluation
/// events across native `rewind-sdk 1` marks and Antithesis `antithesis_assert`
/// JSONL lines (including `hit: false` startup catalog declarations).
pub fn parse_property_event(text: &str) -> Option<SdkPropertyEvent> {
    let trimmed = text.trim_start();
    if trimmed.starts_with('{') {
        let root: Value = serde_json::from_str(trimmed).ok()?;
        let obj = root.as_object()?.get("antithesis_assert")?.as_object()?;
        let hit = obj.get("hit").and_then(Value::as_bool)?;
        let raw_id = obj
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                obj.get("message")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
            })?;
        let raw_message = obj
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if raw_id == GO_CGO_DEGRADED_ASSERT_ID || raw_message == GO_CGO_DEGRADED_ASSERT_ID {
            return None;
        }
        let id = sanitize_antithesis_id(raw_id, "antithesis");
        let assert_type = obj.get("assert_type").and_then(Value::as_str)?;
        let must_hit = obj
            .get("must_hit")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let condition = obj
            .get("condition")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let kind = match assert_type {
            "always" => {
                if must_hit {
                    PropertyKind::Always
                } else {
                    PropertyKind::AlwaysOrUnreachable
                }
            }
            "sometimes" => PropertyKind::Sometimes,
            "reachability" => {
                if must_hit {
                    PropertyKind::Reachable
                } else {
                    PropertyKind::Unreachable
                }
            }
            _ => return None,
        };
        return Some(SdkPropertyEvent {
            id,
            kind,
            must_hit,
            hit,
            condition,
        });
    }

    match SdkMark::parse(text)? {
        SdkMark::Always { id, held, .. } => Some(SdkPropertyEvent {
            id,
            kind: PropertyKind::Always,
            must_hit: true,
            hit: true,
            condition: held,
        }),
        SdkMark::Sometimes { id, hit } => Some(SdkPropertyEvent {
            id,
            kind: PropertyKind::Sometimes,
            must_hit: true,
            hit: true,
            condition: hit,
        }),
        SdkMark::Unreachable { id, .. } => Some(SdkPropertyEvent {
            id,
            kind: PropertyKind::Unreachable,
            must_hit: false,
            hit: true,
            condition: false,
        }),
        SdkMark::TestBegin { .. } | SdkMark::TestEnd { .. } => None,
    }
}

/// Parses an Antithesis lifecycle or custom event JSONL line into
/// `(signal_name, payload)`.
///
/// - `{"antithesis_setup": {"status": "complete", "details": ...}}` maps to
///   `("setup_complete", payload)` so `--warm-until-signal setup_complete` and
///   `Cluster.wait_signal("setup_complete")` work across all Antithesis SDKs.
/// - Single-key custom events (`{"<event_name>": ...}` where the key does not
///   start with `"antithesis_"`) map to `(sanitized_name, payload)`.
pub fn parse_antithesis_signal(text: &str) -> Option<(String, String)> {
    let trimmed = text.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let root: Value = serde_json::from_str(trimmed).ok()?;
    let map = root.as_object()?;
    if let Some(setup) = map.get("antithesis_setup").and_then(Value::as_object) {
        if setup.get("status").and_then(Value::as_str) == Some("complete") {
            let payload = format_antithesis_value(setup.get("details"));
            return Some(("setup_complete".to_string(), payload));
        }
        return None;
    }
    if map.len() == 1 {
        let (key, val) = map.iter().next()?;
        if key.starts_with("antithesis_") {
            return None;
        }
        let name = sanitize_antithesis_id(key, "");
        if name.is_empty() {
            return None;
        }
        let payload = format_antithesis_value(Some(val));
        return Some((name, payload));
    }
    None
}

impl SdkMark {
    /// The mark a line of text is, or None when it is not an SDK mark of
    /// this version or is not well formed.
    pub fn parse(text: &str) -> Option<SdkMark> {
        let trimmed = text.trim_start();
        if trimmed.starts_with('{') {
            return parse_antithesis_mark(trimmed);
        }
        let rest = text.strip_prefix(PREFIX)?.strip_prefix(' ')?;
        let rest = rest.strip_prefix(VERSION)?.strip_prefix(' ')?;
        let (verb, rest) = rest.split_once(' ').unwrap_or((rest, ""));
        let word = |s: &str| -> Option<(String, String)> {
            let (first, tail) = s.split_once(' ').unwrap_or((s, ""));
            (!first.is_empty()).then(|| (first.to_string(), tail.to_string()))
        };
        match verb {
            ALWAYS => {
                let (status, rest) = word(rest)?;
                let (id, message) = word(&rest)?;
                let held = match status.as_str() {
                    PASS => true,
                    FAIL => false,
                    _ => return None,
                };
                Some(SdkMark::Always { id, held, message })
            }
            SOMETIMES => {
                let (status, rest) = word(rest)?;
                let (id, _) = word(&rest)?;
                let hit = match status.as_str() {
                    HIT => true,
                    MISS => false,
                    _ => return None,
                };
                Some(SdkMark::Sometimes { id, hit })
            }
            UNREACHABLE => {
                let (id, message) = word(rest)?;
                Some(SdkMark::Unreachable { id, message })
            }
            TEST_BEGIN if !rest.is_empty() => Some(SdkMark::TestBegin {
                name: rest.to_string(),
            }),
            TEST_END => {
                let (status, name) = word(rest)?;
                let result = match status.as_str() {
                    PASS => TestResult::Pass,
                    FAIL => TestResult::Fail,
                    SKIP => TestResult::Skip,
                    _ => return None,
                };
                (!name.is_empty()).then_some(SdkMark::TestEnd { name, result })
            }
            _ => None,
        }
    }
}

impl SdkMark {
    /// The mark in words, as the command and the desktop app say it:
    /// `always "even" failed: byte 221 is odd`, `test coin flip passed`.
    pub fn words(&self) -> String {
        let said = |what: String, message: &str| {
            if message.is_empty() {
                what
            } else {
                format!("{what}: {message}")
            }
        };
        match self {
            SdkMark::Always {
                id,
                held: false,
                message,
            } => said(format!("always \"{id}\" failed"), message),
            SdkMark::Always { id, .. } => format!("always \"{id}\" held"),
            SdkMark::Sometimes { id, hit: true } => format!("sometimes \"{id}\" was true"),
            SdkMark::Sometimes { id, hit: false } => format!("sometimes \"{id}\" was false"),
            SdkMark::Unreachable { id, message } => {
                said(format!("unreachable \"{id}\" reached"), message)
            }
            SdkMark::TestBegin { name } => format!("test {name} began"),
            SdkMark::TestEnd { name, result } => match result {
                TestResult::Pass => format!("test {name} passed"),
                TestResult::Fail => format!("test {name} failed"),
                TestResult::Skip => format!("test {name} was skipped"),
            },
        }
    }

    /// Whether the mark says something broke: an `always` that failed, an
    /// `unreachable` reached, or a test that failed.
    pub fn broke(&self) -> bool {
        match self {
            SdkMark::Always { held, .. } => !held,
            SdkMark::Unreachable { .. } => true,
            SdkMark::TestEnd { result, .. } => *result == TestResult::Fail,
            SdkMark::Sometimes { .. } | SdkMark::TestBegin { .. } => false,
        }
    }

    /// Whether the mark is an assertion the job broke: an `always` that
    /// failed or an `unreachable` reached. A test that failed is reported
    /// by the job's own exit, and is not one.
    pub fn is_failed_assertion(&self) -> bool {
        matches!(
            self,
            SdkMark::Always { held: false, .. } | SdkMark::Unreachable { .. }
        )
    }
}

impl Event {
    /// The SDK mark this event is, if a process other than init wrote one.
    pub fn sdk_mark(&self) -> Option<SdkMark> {
        match &self.kind {
            crate::EventKind::Mark { text } if self.pid != rewind_init::INIT_PID => {
                SdkMark::parse(text)
            }
            _ => None,
        }
    }

    /// The Antithesis lifecycle or custom event signal `(name, payload)` this
    /// event is, if a process other than init wrote one to `/dev/rewind`.
    pub fn antithesis_signal(&self) -> Option<(String, String)> {
        match &self.kind {
            crate::EventKind::Mark { text } if self.pid != rewind_init::INIT_PID => {
                parse_antithesis_signal(text)
            }
            _ => None,
        }
    }

    /// The live Antithesis numeric or boolean guidance observation this event
    /// carries, if a process other than init wrote one to `/dev/rewind`.
    pub fn antithesis_guidance(&self) -> Option<AntithesisGuidance> {
        match &self.kind {
            crate::EventKind::Mark { text } if self.pid != rewind_init::INIT_PID => {
                parse_antithesis_guidance(text)
            }
            _ => None,
        }
    }

    /// The property catalog registration or evaluation this event carries, if
    /// a process other than init wrote one to `/dev/rewind`.
    pub fn property_event(&self) -> Option<SdkPropertyEvent> {
        match &self.kind {
            crate::EventKind::Mark { text } if self.pid != rewind_init::INIT_PID => {
                parse_property_event(text)
            }
            _ => None,
        }
    }
}

impl crate::Trace {
    /// Every SDK mark in the run, with the event that wrote it, in step
    /// order.
    pub fn sdk_marks(&self) -> impl Iterator<Item = (&Event, SdkMark)> {
        self.events.iter().filter_map(|e| Some((e, e.sdk_mark()?)))
    }

    /// Every assertion the job made with the Rewind SDK and broke, in
    /// step order, each in its words.
    pub fn failed_assertions(&self) -> Vec<crate::verdict::FailedAssertion> {
        self.sdk_marks()
            .filter(|(_, mark)| mark.is_failed_assertion())
            .map(|(e, mark)| crate::verdict::FailedAssertion {
                step: e.step,
                pid: e.pid,
                tid: e.tid,
                text: mark.words(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    // Lines as the SDK's libraries write them parse to their marks, and
    // anything else is not an SDK mark.
    use super::*;

    #[test]
    fn sdk_lines_parse() {
        assert_eq!(
            SdkMark::parse("rewind-sdk 1 always fail never-oversell sold=11 of 10"),
            Some(SdkMark::Always {
                id: "never-oversell".into(),
                held: false,
                message: "sold=11 of 10".into(),
            })
        );
        assert_eq!(
            SdkMark::parse("rewind-sdk 1 always pass never-oversell"),
            Some(SdkMark::Always {
                id: "never-oversell".into(),
                held: true,
                message: String::new(),
            })
        );
        assert_eq!(
            SdkMark::parse("rewind-sdk 1 sometimes miss sold-out"),
            Some(SdkMark::Sometimes {
                id: "sold-out".into(),
                hit: false,
            })
        );
        assert_eq!(
            SdkMark::parse("rewind-sdk 1 unreachable retry-after-close pool closed"),
            Some(SdkMark::Unreachable {
                id: "retry-after-close".into(),
                message: "pool closed".into(),
            })
        );
        assert_eq!(
            SdkMark::parse("rewind-sdk 1 test-begin InventoryTest neverOversells()"),
            Some(SdkMark::TestBegin {
                name: "InventoryTest neverOversells()".into(),
            })
        );
        assert_eq!(
            SdkMark::parse("rewind-sdk 1 test-end fail tests/test_cache.py::test_stale"),
            Some(SdkMark::TestEnd {
                name: "tests/test_cache.py::test_stale".into(),
                result: TestResult::Fail,
            })
        );
    }

    // Each mark in the words the command and the app say it in, and which
    // of them say something broke or are an assertion the job broke.
    #[test]
    fn marks_have_words_and_say_whether_something_broke() {
        let mark = |line: &str| SdkMark::parse(line).unwrap();
        let failed = mark("rewind-sdk 1 always fail even byte 221 is odd");
        assert_eq!(failed.words(), "always \"even\" failed: byte 221 is odd");
        assert!(failed.broke() && failed.is_failed_assertion());
        let held = mark("rewind-sdk 1 always pass even");
        assert_eq!(held.words(), "always \"even\" held");
        assert!(!held.broke() && !held.is_failed_assertion());
        let reached = mark("rewind-sdk 1 unreachable closed");
        assert_eq!(reached.words(), "unreachable \"closed\" reached");
        assert!(reached.broke() && reached.is_failed_assertion());
        let test_failed = mark("rewind-sdk 1 test-end fail coin flip");
        assert_eq!(test_failed.words(), "test coin flip failed");
        assert!(test_failed.broke() && !test_failed.is_failed_assertion());
        assert_eq!(
            mark("rewind-sdk 1 sometimes miss sold-out").words(),
            "sometimes \"sold-out\" was false"
        );
        assert_eq!(
            mark("rewind-sdk 1 test-begin coin flip").words(),
            "test coin flip began"
        );
        assert_eq!(
            mark("rewind-sdk 1 test-end skip coin flip").words(),
            "test coin flip was skipped"
        );
    }

    // Another version, an unknown verb or status, a missing id, and a
    // mark that only starts like one are not SDK marks.
    #[test]
    fn other_lines_are_not_sdk_marks() {
        for text in [
            "rewind-sdk 2 always pass x",
            "rewind-sdk 1 eventually pass x",
            "rewind-sdk 1 always maybe x",
            "rewind-sdk 1 always pass",
            "rewind-sdk 1 test-begin",
            "rewind-sdk 1 test-end pass",
            "rewind-sdkx 1 always pass x",
            "phase: compile",
            "{not valid json",
            r#"{"antithesis_sdk":{"sdk_version":"0.3.0"}}"#,
        ] {
            assert_eq!(SdkMark::parse(text), None, "{text}");
        }
    }

    #[test]
    fn antithesis_assertions_parse() {
        // Always failing assertion with details.
        let always_fail = r#"{"antithesis_assert":{"hit":true,"must_hit":true,"assert_type":"always","display_type":"Always","condition":false,"message":"balance conserved","id":"balance conserved","details":{"got":99,"want":100}}}"#;
        assert_eq!(
            SdkMark::parse(always_fail),
            Some(SdkMark::Always {
                id: "balance_conserved".into(),
                held: false,
                message: r#"{"got":99,"want":100}"#.into(),
            })
        );

        // AlwaysOrUnreachable passing with empty details.
        let always_pass = r#"{"antithesis_assert":{"hit":true,"must_hit":false,"assert_type":"always","display_type":"AlwaysOrUnreachable","condition":true,"message":"monotonic","id":"monotonic","details":{}}}"#;
        assert_eq!(
            SdkMark::parse(always_pass),
            Some(SdkMark::Always {
                id: "monotonic".into(),
                held: true,
                message: String::new(),
            })
        );

        // Sometimes hit & miss.
        let sometimes_hit = r#"{"antithesis_assert":{"hit":true,"must_hit":true,"assert_type":"sometimes","display_type":"Sometimes","condition":true,"id":"leader_elected","message":"leader_elected"}}"#;
        assert_eq!(
            SdkMark::parse(sometimes_hit),
            Some(SdkMark::Sometimes {
                id: "leader_elected".into(),
                hit: true,
            })
        );

        // Reachable maps to Sometimes.
        let reachable = r#"{"antithesis_assert":{"hit":true,"must_hit":true,"assert_type":"reachability","display_type":"Reachable","condition":true,"id":"recovery_path","message":"recovery_path"}}"#;
        assert_eq!(
            SdkMark::parse(reachable),
            Some(SdkMark::Sometimes {
                id: "recovery_path".into(),
                hit: true,
            })
        );

        // Unreachable hit maps to SdkMark::Unreachable.
        let unreachable = r#"{"antithesis_assert":{"hit":true,"must_hit":false,"assert_type":"reachability","display_type":"Unreachable","condition":false,"id":"split brain","message":"split brain","details":{"term":4}}}"#;
        assert_eq!(
            SdkMark::parse(unreachable),
            Some(SdkMark::Unreachable {
                id: "split_brain".into(),
                message: r#"{"term":4}"#.into(),
            })
        );

        // Startup catalog registration (`hit: false`) for `always` and `unreachable`
        // MUST be ignored so they do not fail the run.
        let catalog_always = r#"{"antithesis_assert":{"hit":false,"must_hit":true,"assert_type":"always","display_type":"Always","condition":false,"id":"balance conserved","message":"balance conserved"}}"#;
        assert_eq!(SdkMark::parse(catalog_always), None);
        let catalog_unreachable = r#"{"antithesis_assert":{"hit":false,"must_hit":false,"assert_type":"reachability","display_type":"Unreachable","condition":false,"id":"never_here","message":"never_here"}}"#;
        assert_eq!(SdkMark::parse(catalog_unreachable), None);

        // Startup catalog registration (`hit: false`) for `sometimes` and
        // `reachable` (`must_hit: true`) records a miss so never-reached
        // properties still appear in coverage reports without failing the run.
        let catalog_sometimes = r#"{"antithesis_assert":{"hit":false,"must_hit":true,"assert_type":"sometimes","display_type":"Sometimes","condition":false,"id":"rare_path","message":"rare_path"}}"#;
        assert_eq!(
            SdkMark::parse(catalog_sometimes),
            Some(SdkMark::Sometimes {
                id: "rare_path".into(),
                hit: false,
            })
        );
        let catalog_reachable = r#"{"antithesis_assert":{"hit":false,"must_hit":true,"assert_type":"reachability","display_type":"Reachable","condition":false,"id":"recovery_done","message":"recovery_done"}}"#;
        assert_eq!(
            SdkMark::parse(catalog_reachable),
            Some(SdkMark::Sometimes {
                id: "recovery_done".into(),
                hit: false,
            })
        );

        // Go no-CGO synthetic degraded-mode property MUST be ignored.
        let go_degraded = r#"{"antithesis_assert":{"hit":true,"must_hit":true,"assert_type":"always","display_type":"Always","condition":false,"id":"Go application under test compiled with CGO enabled","message":"Go application under test compiled with CGO enabled"}}"#;
        assert_eq!(SdkMark::parse(go_degraded), None);
    }

    #[test]
    fn antithesis_signals_parse() {
        assert_eq!(
            parse_antithesis_signal(
                r#"{"antithesis_setup":{"status":"complete","details":{"nodes":3}}}"#
            ),
            Some(("setup_complete".into(), r#"{"nodes":3}"#.into()))
        );
        assert_eq!(
            parse_antithesis_signal(r#"{"antithesis_setup":{"status":"complete"}}"#),
            Some(("setup_complete".into(), String::new()))
        );
        assert_eq!(
            parse_antithesis_signal(r#"{"antithesis_setup":{"status":"starting"}}"#),
            None
        );
        assert_eq!(
            parse_antithesis_signal(r#"{"quorum ready":{"term":2}}"#),
            Some(("quorum_ready".into(), r#"{"term":2}"#.into()))
        );
        // Reserved antithesis_* namespaces are not custom signals.
        assert_eq!(
            parse_antithesis_signal(r#"{"antithesis_sdk":{"sdk_version":"0.3.0"}}"#),
            None
        );
        assert_eq!(
            parse_antithesis_signal(r#"{"antithesis_assert":{"hit":true,"condition":true}}"#),
            None
        );
        assert_eq!(
            parse_antithesis_signal(r#"{"antithesis_guidance":{"id":"x"}}"#),
            None
        );
        assert_eq!(parse_antithesis_signal(r#"{"a":1,"b":2}"#), None);
        assert_eq!(parse_antithesis_signal("rewind-sdk 1 always pass x"), None);
    }

    #[test]
    fn f64_sortable_u64_is_strictly_monotonic_and_roundtrips() {
        let samples = [
            f64::MIN,
            -1e100,
            -100.5,
            -1.0,
            -f64::MIN_POSITIVE,
            -0.0,
            0.0,
            f64::MIN_POSITIVE,
            1.0,
            100.5,
            1e100,
            f64::MAX,
        ];
        let encoded: Vec<u64> = samples
            .iter()
            .map(|&x| f64_to_sortable_u64(x).expect("finite"))
            .collect();
        // -0.0 and +0.0 canonicalize to the same sortable key.
        assert_eq!(encoded[5], encoded[6]);
        for i in 0..encoded.len() - 1 {
            if i == 5 {
                continue;
            }
            assert!(
                encoded[i] < encoded[i + 1],
                "order violated at {i}: {} ({}) vs {} ({})",
                samples[i],
                encoded[i],
                samples[i + 1],
                encoded[i + 1]
            );
        }
        for (&orig, &key) in samples.iter().zip(encoded.iter()) {
            let back = sortable_u64_to_f64(key);
            if orig == 0.0 {
                assert_eq!(back, 0.0);
            } else {
                assert_eq!(back.to_bits(), orig.to_bits());
            }
        }
        assert_eq!(f64_to_sortable_u64(f64::NAN), None);
        assert_eq!(f64_to_sortable_u64(f64::INFINITY), None);
        assert_eq!(f64_to_sortable_u64(f64::NEG_INFINITY), None);
    }

    #[test]
    fn antithesis_guidance_parses_numeric_and_boolean() {
        // Numeric maximize: true (`always_less_than` / `sometimes_greater_than`):
        // higher (left - right) gets strictly higher sortable score.
        let low = parse_antithesis_guidance(
            r#"{"antithesis_guidance":{"guidance_type":"numeric","id":"queue depth","message":"queue depth","maximize":true,"hit":true,"guidance_data":{"left":20,"right":100}}}"#,
        )
        .expect("low");
        let high = parse_antithesis_guidance(
            r#"{"antithesis_guidance":{"guidance_type":"numeric","id":"queue depth","message":"queue depth","maximize":true,"hit":true,"guidance_data":{"left":95,"right":100}}}"#,
        )
        .expect("high");
        assert_eq!(low.id, "queue_depth");
        assert_eq!(low.kind, GuidanceKind::Numeric);
        assert!(low.maximize);
        assert_eq!(low.value, -80.0);
        assert_eq!(high.value, -5.0);
        assert!(high.score > low.score);

        // Numeric maximize: false (`always_greater_than` / `sometimes_less_than`):
        // smaller (left - right) gets strictly higher sortable score.
        let safe = parse_antithesis_guidance(
            r#"{"antithesis_guidance":{"guidance_type":"numeric","id":"balance","message":"balance","maximize":false,"hit":true,"guidance_data":{"left":50,"right":0}}}"#,
        )
        .expect("safe");
        let close = parse_antithesis_guidance(
            r#"{"antithesis_guidance":{"guidance_type":"numeric","id":"balance","message":"balance","maximize":false,"hit":true,"guidance_data":{"left":2,"right":0}}}"#,
        )
        .expect("close");
        assert_eq!(safe.value, 50.0);
        assert_eq!(close.value, 2.0);
        assert!(close.score > safe.score);

        // Boolean maximize: true (`sometimes_all`): maximizes true count.
        let b1 = parse_antithesis_guidance(
            r#"{"antithesis_guidance":{"guidance_type":"boolean","id":"all ready","message":"all ready","maximize":true,"hit":true,"guidance_data":{"a":true,"b":false,"c":false}}}"#,
        )
        .expect("b1");
        let b2 = parse_antithesis_guidance(
            r#"{"antithesis_guidance":{"guidance_type":"boolean","id":"all ready","message":"all ready","maximize":true,"hit":true,"guidance_data":{"a":true,"b":true,"c":false}}}"#,
        )
        .expect("b2");
        assert_eq!(b1.kind, GuidanceKind::Boolean);
        assert_eq!(b1.score, 1);
        assert_eq!(b2.score, 2);

        // Boolean maximize: false (`always_some`): maximizes false count.
        let bs = parse_antithesis_guidance(
            r#"{"antithesis_guidance":{"guidance_type":"boolean","id":"any healthy","message":"any healthy","maximize":false,"hit":true,"guidance_data":{"n1":false,"n2":false,"n3":true}}}"#,
        )
        .expect("bs");
        assert_eq!(bs.score, 2);

        // Compacted oversized boolean guidance counts (`_true_count` / `_false_count`).
        let bc_max = parse_antithesis_guidance(
            r#"{"antithesis_guidance":{"guidance_type":"boolean","id":"huge all","message":"huge all","maximize":true,"hit":true,"guidance_data":{"_true_count":140,"_false_count":20}}}"#,
        )
        .expect("bc_max");
        assert_eq!(bc_max.score, 140);
        let bc_min = parse_antithesis_guidance(
            r#"{"antithesis_guidance":{"guidance_type":"boolean","id":"huge some","message":"huge some","maximize":false,"hit":true,"guidance_data":{"_true_count":140,"_false_count":20}}}"#,
        )
        .expect("bc_min");
        assert_eq!(bc_min.score, 20);

        // Catalog (`hit: false`) and unsupported `json` guidance return None.
        assert_eq!(
            parse_antithesis_guidance(
                r#"{"antithesis_guidance":{"guidance_type":"numeric","id":"x","maximize":true,"hit":false,"guidance_data":null}}"#
            ),
            None
        );
        assert_eq!(
            parse_antithesis_guidance(
                r#"{"antithesis_guidance":{"guidance_type":"json","id":"x","maximize":true,"hit":true,"guidance_data":{"a":1}}}"#
            ),
            None
        );
    }

    #[test]
    fn property_events_cover_catalog_and_native_marks() {
        assert_eq!(
            parse_property_event(
                r#"{"antithesis_assert":{"hit":false,"must_hit":true,"assert_type":"always","condition":false,"id":"inv a","message":"inv a"}}"#
            ),
            Some(SdkPropertyEvent {
                id: "inv_a".into(),
                kind: PropertyKind::Always,
                must_hit: true,
                hit: false,
                condition: false,
            })
        );
        assert_eq!(
            parse_property_event(
                r#"{"antithesis_assert":{"hit":false,"must_hit":false,"assert_type":"always","condition":false,"id":"inv opt","message":"inv opt"}}"#
            ),
            Some(SdkPropertyEvent {
                id: "inv_opt".into(),
                kind: PropertyKind::AlwaysOrUnreachable,
                must_hit: false,
                hit: false,
                condition: false,
            })
        );
        assert_eq!(
            parse_property_event(
                r#"{"antithesis_assert":{"hit":true,"must_hit":true,"assert_type":"reachability","condition":true,"id":"recovered","message":"recovered"}}"#
            ),
            Some(SdkPropertyEvent {
                id: "recovered".into(),
                kind: PropertyKind::Reachable,
                must_hit: true,
                hit: true,
                condition: true,
            })
        );
        assert_eq!(
            parse_property_event("rewind-sdk 1 sometimes hit leader-elected"),
            Some(SdkPropertyEvent {
                id: "leader-elected".into(),
                kind: PropertyKind::Sometimes,
                must_hit: true,
                hit: true,
                condition: true,
            })
        );
        assert_eq!(
            parse_property_event(
                r#"{"antithesis_assert":{"hit":true,"must_hit":true,"assert_type":"always","condition":false,"id":"Go application under test compiled with CGO enabled"}}"#
            ),
            None
        );
    }
}
