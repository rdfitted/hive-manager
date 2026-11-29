use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine as _;
use std::io::{self, Read, Write};

const MARKER: &[u8] = b"[REDACTED]";
const MAX_OUTPUT: usize = 512 * 1024;
const HEX: &[u8; 16] = b"0123456789abcdef";

#[derive(Clone, Copy, Eq, PartialEq)]
struct Byte {
    value: u8,
    fold_ascii: bool,
}

impl Byte {
    fn literal(value: u8) -> Self {
        Self {
            value,
            fold_ascii: false,
        }
    }

    fn hex(value: u8) -> Self {
        Self {
            value: HEX[value as usize],
            fold_ascii: true,
        }
    }

    fn matches(self, actual: u8) -> bool {
        self.value
            == if self.fold_ascii {
                actual.to_ascii_lowercase()
            } else {
                actual
            }
    }
}

pub(super) struct Patterns(Vec<Vec<Byte>>);

impl Patterns {
    pub(super) fn new(secret: &str) -> Self {
        assert!(!secret.is_empty());
        let mut forms = vec![literal(secret.as_bytes())];
        for engine in [STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD] {
            forms.push(literal(engine.encode(secret).as_bytes()));
        }
        for encoding in [UrlEncoding::Component, UrlEncoding::Form, UrlEncoding::All] {
            forms.push(percent_form(secret.as_bytes(), encoding));
        }
        forms.push(secret.bytes().flat_map(hex_pair).collect());
        forms.sort_by_key(|bytes| std::cmp::Reverse(bytes.len()));
        let mut unique = Vec::with_capacity(forms.len());
        for form in forms {
            if !unique.contains(&form) {
                unique.push(form);
            }
        }
        Self(unique)
    }

    pub(super) fn contains(&self, value: &[u8]) -> bool {
        (0..value.len()).any(|index| matches!(self.at(&value[index..], true), Match::Secret(_)))
    }

    fn at(&self, remaining: &[u8], end: bool) -> Match {
        for form in &self.0 {
            if !form
                .iter()
                .zip(remaining)
                .all(|(expected, &actual)| expected.matches(actual))
            {
                continue;
            }
            if remaining.len() >= form.len() {
                return Match::Secret(form.len());
            }
            if !end {
                return Match::Wait;
            }
        }
        Match::Safe
    }

    pub(super) fn read(&self, mut input: impl Read) -> io::Result<Vec<u8>> {
        let mut output = Capped(Vec::new());
        let mut pending = Vec::new();
        let mut buffer = [0u8; 8192];
        loop {
            let read = input.read(&mut buffer)?;
            pending.extend_from_slice(&buffer[..read]);
            self.write_resolved(&mut output, &mut pending, read == 0)?;
            if read == 0 {
                return Ok(output.0);
            }
        }
    }

    fn write_resolved(
        &self,
        mut output: impl Write,
        pending: &mut Vec<u8>,
        end: bool,
    ) -> io::Result<()> {
        let marker = if self.contains(MARKER) {
            b"".as_slice()
        } else {
            MARKER
        };
        let mut current = 0;
        let mut safe_start = 0;
        while current < pending.len() {
            match self.at(&pending[current..], end) {
                Match::Secret(length) => {
                    output.write_all(&pending[safe_start..current])?;
                    output.write_all(marker)?;
                    current += length;
                    safe_start = current;
                }
                Match::Wait => break,
                Match::Safe => current += 1,
            }
        }
        output.write_all(&pending[safe_start..current])?;
        pending.drain(..current);
        Ok(())
    }
}

enum Match {
    Secret(usize),
    Wait,
    Safe,
}

#[derive(Clone, Copy)]
enum UrlEncoding {
    Component,
    Form,
    All,
}

fn literal(value: &[u8]) -> Vec<Byte> {
    value.iter().copied().map(Byte::literal).collect()
}

fn hex_pair(byte: u8) -> [Byte; 2] {
    [Byte::hex(byte >> 4), Byte::hex(byte & 15)]
}

fn percent_form(value: &[u8], encoding: UrlEncoding) -> Vec<Byte> {
    let mut encoded = Vec::new();
    for &byte in value {
        match encoding {
            UrlEncoding::Component if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) => {
                encoded.push(Byte::literal(byte));
            }
            UrlEncoding::Form if byte.is_ascii_alphanumeric() || b"-._*".contains(&byte) => {
                encoded.push(Byte::literal(byte));
            }
            UrlEncoding::Form if byte == b' ' => encoded.push(Byte::literal(b'+')),
            _ => {
                encoded.push(Byte::literal(b'%'));
                encoded.extend(hex_pair(byte));
            }
        }
    }
    encoded
}

struct Capped(Vec<u8>);

impl Write for Capped {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let retained = bytes.len().min(MAX_OUTPUT - self.0.len());
        self.0.extend_from_slice(&bytes[..retained]);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
