//! Pluggable secret redaction hook for lower-layer agent SDK environment code.
//!
//! Defaults to redacting against `secret_redaction::regexes::DEFAULT_REGEXES_WITH_NAMES` so
//! unit tests and standalone callers redact secrets out of the box. The `warp` app crate
//! registers its telemetry redactor (which layers user/enterprise custom patterns on top of
//! the defaults) via [`set_secret_redactor`].

use std::sync::OnceLock;

use lazy_static::lazy_static;
use regex_automata::meta::Regex;
use secret_redaction::regexes::DEFAULT_REGEXES_WITH_NAMES;

const REDACTION_REPLACEMENT_CHARACTER: &str = "*";

static CUSTOM_REDACTOR: OnceLock<fn(&mut String)> = OnceLock::new();

lazy_static! {
    static ref DEFAULT_SECRETS_REGEX: Regex = Regex::new_many(
        &DEFAULT_REGEXES_WITH_NAMES
            .iter()
            .map(|d| d.pattern)
            .collect::<Vec<_>>()
    )
    .expect("default secret redaction regexes must compile");
}

/// Register the application's secret redaction implementation. Subsequent calls are ignored.
pub fn set_secret_redactor(redactor: fn(&mut String)) {
    let _ = CUSTOM_REDACTOR.set(redactor);
}

/// Redact secrets in `input` in place.
pub fn redact_secrets_in_string(input: &mut String) {
    if let Some(redactor) = CUSTOM_REDACTOR.get() {
        redactor(input);
        return;
    }

    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    for m in DEFAULT_SECRETS_REGEX.find_iter(input.as_str()) {
        let range = m.range();
        if let Some(last) = ranges.last_mut()
            && range.start <= last.end
        {
            last.end = last.end.max(range.end);
            continue;
        }
        ranges.push(range);
    }

    for range in ranges.into_iter().rev() {
        let char_count = input[range.clone()].chars().count();
        let replacement = REDACTION_REPLACEMENT_CHARACTER.repeat(char_count);
        input.replace_range(range, &replacement);
    }
}
