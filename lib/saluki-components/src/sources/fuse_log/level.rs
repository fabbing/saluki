use saluki_core::data_model::event::log::LogStatus;

// ── Log level extraction ──────────────────────────────────────────────────────
//
// Best-effort heuristic: scan the first N bytes of a log line for common level
// indicators. Zero allocations — operates entirely on `&[u8]`.
//
// Recognition order (highest precedence first):
//   1. Bracket prefix:   `[ERROR]`, `[ WARN ]`, `[NOTICE]:` …
//   2. Bare-word prefix: `ERROR:`, `warn `, `FATAL/` …
//   3. Key-value pair:   `level=error`, `severity=WARN`, `"level":"info"` …
//
// Timestamp-prefixed formats (e.g. `2024-01-01 ERROR msg`) are handled by the
// KV scan when structured, but bare-word detection won't fire when the leading
// token is a date. This is intentional: auto-detection is best-effort; writers
// should use structured output (`level=xxx`) for reliable extraction.

/// Only scan this many leading bytes — enough for any realistic log prefix.
const LEVEL_SCAN_WINDOW: usize = 256;

/// Ordered table of lowercase keyword bytes → `LogStatus`.
const LEVEL_KEYWORDS: &[(&[u8], LogStatus)] = &[
    (b"emergency", LogStatus::Emergency),
    (b"alert",     LogStatus::Alert),
    (b"critical",  LogStatus::Fatal),
    (b"fatal",     LogStatus::Fatal),
    (b"error",     LogStatus::Error),
    (b"err",       LogStatus::Error),
    (b"warning",   LogStatus::Warning),
    (b"warn",      LogStatus::Warning),
    (b"notice",    LogStatus::Notice),
    (b"info",      LogStatus::Info),
    (b"debug",     LogStatus::Debug),
    (b"trace",     LogStatus::Trace),
];

/// Exact case-insensitive match of `word` against `LEVEL_KEYWORDS`.
fn match_level(word: &[u8]) -> Option<LogStatus> {
    LEVEL_KEYWORDS
        .iter()
        .find(|(kw, _)| word.eq_ignore_ascii_case(kw))
        .map(|(_, s)| *s)
}

/// Tries `[LEVEL]` or `[ LEVEL ]` at the start of the line (after optional whitespace).
fn try_bracket_level(msg: &[u8]) -> Option<LogStatus> {
    let rest = msg.trim_ascii_start().strip_prefix(b"[")?;
    let end = memchr::memchr(b']', rest)?;
    match_level(rest[..end].trim_ascii())
}

/// Tries a bare-word level at the start of the line (after optional whitespace).
/// The word must be bounded by a non-alphabetic byte or be the entire window.
/// Examples: `ERROR:`, `warn `, `FATAL/`, `info`.
fn try_word_prefix(msg: &[u8]) -> Option<LogStatus> {
    let msg = msg.trim_ascii_start();
    let end = msg.iter().position(|b| !b.is_ascii_alphabetic()).unwrap_or(msg.len());
    if end == 0 {
        return None;
    }
    match_level(&msg[..end])
}

/// Tries `key=value` or `"key":"value"` (JSON) anywhere in the window.
/// Keys recognised: `level`, `severity`, `lvl`.
fn try_kv_level(msg: &[u8]) -> Option<LogStatus> {
    const KEYS: &[&[u8]] = &[b"level", b"severity", b"lvl"];
    for &key in KEYS {
        let Some(pos) = msg.windows(key.len()).position(|w| w == key) else {
            continue;
        };
        let after = &msg[pos + key.len()..];
        // Accept `=value`, `":"value"` (JSON with quotes), or `":value` (JSON without closing quote).
        let value = after
            .strip_prefix(b"=")
            .or_else(|| after.strip_prefix(b"\":\""))
            .or_else(|| after.strip_prefix(b"\":"))?;
        // Strip an optional opening quote (the value itself may or may not be quoted).
        let value = value.strip_prefix(b"\"").unwrap_or(value);
        let word_end = value.iter().position(|b| !b.is_ascii_alphabetic()).unwrap_or(value.len());
        if let Some(status) = match_level(&value[..word_end]) {
            return Some(status);
        }
    }
    None
}

/// Heuristically extract a `LogStatus` from the leading bytes of a log line.
///
/// Returns `None` if no recognisable level indicator is found — callers should
/// leave the field unset rather than defaulting to `Info`, so the Datadog intake
/// can apply its own classification rules.
pub(super) fn extract_log_level(msg: &[u8]) -> Option<LogStatus> {
    let window = &msg[..msg.len().min(LEVEL_SCAN_WINDOW)];
    try_bracket_level(window)
        .or_else(|| try_word_prefix(window))
        .or_else(|| try_kv_level(window))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_log_level() {
        let cases: &[(&[u8], Option<LogStatus>)] = &[
            // ── Bracket prefix ───────────────────────────────────────────────
            (b"[ERROR] something went wrong",      Some(LogStatus::Error)),
            (b"[ WARN ] disk almost full",         Some(LogStatus::Warning)),
            (b"[info]: server started on :8080",   Some(LogStatus::Info)),
            (b"[DEBUG]no separator needed",        Some(LogStatus::Debug)),
            (b"[FATAL] out of memory",             Some(LogStatus::Fatal)),
            (b"[CRITICAL] unreachable",            Some(LogStatus::Fatal)),
            (b"[NOTICE] config reloaded",          Some(LogStatus::Notice)),
            // ── Bare-word prefix ─────────────────────────────────────────────
            (b"ERROR: connection refused",         Some(LogStatus::Error)),
            (b"err ",                              Some(LogStatus::Error)),
            (b"WARN  low memory",                  Some(LogStatus::Warning)),
            (b"warn: retrying",                    Some(LogStatus::Warning)),
            (b"FATAL/core dumped",                 Some(LogStatus::Fatal)),
            (b"trace span started",                Some(LogStatus::Trace)),
            (b"  INFO ready",                      Some(LogStatus::Info)), // leading whitespace
            // ── Key-value pair ───────────────────────────────────────────────
            (b"time=2024-01-01 level=error msg=oops",   Some(LogStatus::Error)),
            (b"severity=WARN caller=main.go:42",        Some(LogStatus::Warning)),
            (b"lvl=debug component=db query=select",    Some(LogStatus::Debug)),
            (b"{\"level\":\"info\",\"msg\":\"ok\"}",    Some(LogStatus::Info)),
            (b"{\"level\":\"ERROR\",\"ts\":1234}",      Some(LogStatus::Error)),
            // ── No match ─────────────────────────────────────────────────────
            (b"plain message with no level indicator",  None),
            (b"2024-01-01T00:00:00Z some log line",     None), // timestamp prefix, no KV
            (b"",                                        None),
        ];

        for (input, expected) in cases {
            let got = extract_log_level(input);
            assert_eq!(
                got, *expected,
                "input: {:?}",
                std::str::from_utf8(input).unwrap_or("<invalid utf-8>")
            );
        }
    }
}
