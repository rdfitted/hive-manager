//! Bounded path extraction and reference scanning for structured tool arguments.

use serde_json::{Map, Value};
use std::borrow::Cow;

const MAX_DEPTH: usize = 16;
const MAX_VALUES: usize = 1024;
const MAX_REFERENCES: usize = 4096;
const PATH_KEYS: &[&str] = &[
    "file_path",
    "FilePath",
    "AbsolutePath",
    "TargetFile",
    "absolute_path",
    "notebook_path",
    "path",
    "Path",
    "DirectoryPath",
    "SearchDirectory",
    "SearchPath",
    "BaseDir",
    "directory",
    "source",
    "destination",
    "paths",
    "TargetFiles",
    "ImagePaths",
];
const MCP_PATH_KEYS: &[&str] = &["file", "filename", "target", "dir"];

pub(super) struct Structured {
    pub paths: Vec<String>,
    pub references: Vec<String>,
    pub mcp: bool,
}

pub(super) fn scan(
    args: &Map<String, Value>,
    mcp: bool,
    scan_references: bool,
) -> Result<Structured, &'static str> {
    let mut found = Structured {
        paths: Vec::new(),
        references: Vec::new(),
        mcp,
    };
    let mut remaining = MAX_VALUES;
    for (key, value) in args {
        if scan_references {
            found.visit(value, 1, path_role(key), &mut remaining)?;
        }
        if !mcp && PATH_KEYS.contains(&key.as_str()) {
            collect_native_paths(value, &mut found.paths)?;
        }
    }
    Ok(found)
}

#[derive(Clone, Copy)]
enum PathRole {
    Argument,
    Target,
    Content,
}

impl Structured {
    fn visit(
        &mut self,
        value: &Value,
        depth: usize,
        role: PathRole,
        remaining: &mut usize,
    ) -> Result<(), &'static str> {
        if depth > MAX_DEPTH || *remaining == 0 {
            return Err("payload_invalid");
        }
        *remaining -= 1;
        match value {
            Value::Object(fields) => {
                for (key, value) in fields {
                    let nested = match role {
                        PathRole::Content => PathRole::Content,
                        _ => path_role(key),
                    };
                    self.visit(value, depth + 1, nested, remaining)?;
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.visit(item, depth + 1, role, remaining)?;
                }
            }
            Value::String(text) => {
                if self.mcp
                    && matches!(role, PathRole::Target)
                    && !text.is_empty()
                    && uri_parts(text).is_none()
                {
                    self.paths.push(text.clone());
                }
                self.collect_references(text)?;
            }
            _ => (),
        }
        Ok(())
    }

    fn collect_references(&mut self, text: &str) -> Result<(), &'static str> {
        for span in text.split(reference_delimiter).map(str::trim) {
            for candidate in
                std::iter::once(span).chain(span.split_whitespace().filter(|word| *word != span))
            {
                if !candidate.contains(['/', '\\', '.']) {
                    continue;
                }
                let path = reference_path(candidate);
                if path.is_empty() {
                    continue;
                }
                if self.references.len() >= MAX_REFERENCES {
                    return Err("payload_invalid");
                }
                self.references.push(path.into_owned());
            }
        }
        Ok(())
    }
}

fn path_role(key: &str) -> PathRole {
    if PATH_KEYS
        .iter()
        .chain(MCP_PATH_KEYS)
        .any(|known| key.eq_ignore_ascii_case(known))
    {
        return PathRole::Target;
    }
    if matches!(
        key.to_ascii_lowercase().as_str(),
        "body"
            | "content"
            | "contents"
            | "text"
            | "old_string"
            | "new_string"
            | "replacement"
            | "replacement_text"
            | "patch"
    ) {
        PathRole::Content
    } else {
        PathRole::Argument
    }
}

fn collect_native_paths(value: &Value, paths: &mut Vec<String>) -> Result<(), &'static str> {
    let values = match value {
        Value::Array(values) if !values.is_empty() => values.as_slice(),
        Value::String(_) => std::slice::from_ref(value),
        _ => return Err("payload_invalid"),
    };
    for value in values {
        let path = value
            .as_str()
            .filter(|path| !path.is_empty())
            .ok_or("payload_invalid")?;
        paths.push(path.to_owned());
    }
    Ok(())
}

fn reference_delimiter(ch: char) -> bool {
    matches!(
        ch,
        '"' | '\'' | '`' | '<' | '>' | '(' | ')' | '[' | ']' | '=' | ',' | ';' | '|'
    ) || ch.is_control()
}

fn uri_parts(raw: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = raw.split_once("://")?;
    let mut bytes = scheme.bytes();
    let first = bytes.next()?;
    (scheme.len() > 1
        && first.is_ascii_alphabetic()
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.')))
    .then_some((scheme, rest))
}

fn reference_path(raw: &str) -> Cow<'_, str> {
    let Some((scheme, rest)) = uri_parts(raw) else {
        return Cow::Borrowed(raw);
    };
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    let (host, suffix) = rest.split_at(rest.find(['/', '\\']).unwrap_or(rest.len()));
    let path = if !scheme.eq_ignore_ascii_case("file") {
        return decode_percent(suffix);
    } else if host.is_empty() || host.eq_ignore_ascii_case("localhost") {
        decode_percent(suffix)
    } else {
        return format!("//{host}{}", decode_percent(suffix)).into();
    };
    // A drive in a file URI follows an initial slash, even on Windows.
    if let [b'/', drive, b':', ..] = path.as_bytes() {
        if drive.is_ascii_alphabetic() {
            return path[1..].to_owned().into();
        }
    }
    path
}

fn decode_percent(text: &str) -> Cow<'_, str> {
    if !text.contains('%') {
        return Cow::Borrowed(text);
    }
    let mut output = Vec::with_capacity(text.len());
    let mut bytes = text.as_bytes();
    while let Some((&first, rest)) = bytes.split_first() {
        if let [b'%', high, low, suffix @ ..] = bytes {
            let digits = (*high as char)
                .to_digit(16)
                .zip((*low as char).to_digit(16));
            if let Some((high, low)) = digits {
                output.push((high * 16 + low) as u8);
                bytes = suffix;
                continue;
            }
        }
        output.push(first);
        bytes = rest;
    }
    String::from_utf8_lossy(&output).into_owned().into()
}
