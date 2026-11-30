//! Shared secret-value redaction for callers with the original values.

use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine as _;
use std::collections::HashSet;
use std::fmt::Write as _;

pub fn redact(text: &str, secrets: &[&str]) -> String {
    let mut forms = HashSet::new();
    for secret in secrets.iter().copied().filter(|secret| !secret.is_empty()) {
        forms.insert(secret.to_owned());
        forms.insert(STANDARD.encode(secret));
        forms.insert(STANDARD_NO_PAD.encode(secret));
        forms.insert(URL_SAFE.encode(secret));
        forms.insert(URL_SAFE_NO_PAD.encode(secret));
        forms.extend([
            percent_encode(secret, false, false),
            percent_encode(secret, false, true),
            percent_encode(secret, true, false),
            percent_encode(secret, true, true),
        ]);
    }
    let mut forms: Vec<_> = forms.into_iter().collect();
    forms.sort_unstable_by_key(|form| std::cmp::Reverse(form.len()));
    let mut output = String::with_capacity(text.len());
    let mut remaining = text;
    while !remaining.is_empty() {
        if let Some(form) = forms
            .iter()
            .find(|form| remaining.starts_with(form.as_str()))
        {
            output.push_str("[REDACTED]");
            remaining = &remaining[form.len()..];
        } else if let Some(ch) = remaining.chars().next() {
            output.push(ch);
            remaining = &remaining[ch.len_utf8()..];
        }
    }
    output
}

fn percent_encode(value: &str, plus: bool, lower: bool) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else if plus && byte == b' ' {
            encoded.push('+');
        } else if lower {
            let _ = write!(encoded, "%{byte:02x}");
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}
