//! Argument roles for commands with policy-relevant options.

use super::{finish_word, option_value, ps_parameter};
use std::iter::Peekable;
use std::str::Chars;

pub(super) fn redirect(
    direction: char,
    chars: &mut Peekable<Chars<'_>>,
    word: &mut String,
    words: &mut Vec<String>,
) {
    if word.bytes().all(|byte| byte.is_ascii_digit()) {
        word.clear();
    } else {
        finish_word(word, words);
    }
    if chars.next_if_eq(&'&').is_none() || !consume_descriptor(chars) {
        push_redirection(direction, chars, words);
    }
}

pub(super) fn push_redirection(
    direction: char,
    chars: &mut Peekable<Chars<'_>>,
    words: &mut Vec<String>,
) {
    let mut operator = direction.to_string();
    operator.extend(chars.next_if_eq(&direction));
    words.push(operator);
}

fn consume_descriptor(chars: &mut Peekable<Chars<'_>>) -> bool {
    let mut candidate = chars.clone();
    while candidate.next_if(|ch| matches!(ch, ' ' | '\t')).is_some() {}
    if candidate.next_if_eq(&'-').is_none() {
        if candidate.next_if(char::is_ascii_digit).is_none() {
            return false;
        }
        while candidate.next_if(char::is_ascii_digit).is_some() {}
    }
    if candidate
        .peek()
        .is_some_and(|ch| !ch.is_whitespace() && !matches!(ch, ';' | '|' | '&' | '<' | '>'))
    {
        return false;
    }
    *chars = candidate;
    true
}

pub(super) fn unsafe_git_push<'a>(mut args: impl Iterator<Item = &'a str>) -> bool {
    let mut push_aliases = Vec::new();
    while let Some(arg) = args.next() {
        let config = match arg {
            "-c" => args.next(),
            "-C" | "--config-env" | "--git-dir" | "--work-tree" | "--namespace" => {
                args.next();
                None
            }
            _ if arg.starts_with("-c") => arg.get(2..),
            _ if arg.starts_with('-') => None,
            _ if arg.eq_ignore_ascii_case("push") => return unsafe_push_arguments(args),
            _ => {
                return push_aliases
                    .iter()
                    .any(|alias: &&str| alias.eq_ignore_ascii_case(arg))
            }
        };
        if let Some(alias) = config.and_then(push_alias) {
            push_aliases.push(alias);
        }
    }
    false
}

fn push_alias(config: &str) -> Option<&str> {
    let (name, body) = config.split_once('=')?;
    let prefix = name.get(..6)?;
    if !prefix.eq_ignore_ascii_case("alias.") {
        return None;
    }
    let body = body.trim_start();
    let pushes = body.starts_with('!')
        || body
            .split_ascii_whitespace()
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case("push"));
    pushes.then_some(&name[6..])
}

fn unsafe_push_arguments<'a>(mut args: impl Iterator<Item = &'a str>) -> bool {
    let mut operands = 0;
    let mut flags = true;
    while let Some(arg) = args.next() {
        if flags && arg == "--" {
            flags = false;
        } else if flags && arg.starts_with('-') {
            if unsafe_push_flag(arg) {
                return true;
            }
            if matches!(
                arg,
                "-o" | "--push-option" | "--receive-pack" | "--exec" | "--repo"
            ) {
                args.next();
            }
        } else {
            let destination = arg.rsplit(':').next().unwrap_or(arg).to_ascii_lowercase();
            if arg.starts_with('+')
                || matches!(
                    destination.as_str(),
                    "main" | "refs/heads/main" | "head" | "@" | ""
                )
            {
                return true;
            }
            operands += 1;
        }
    }
    operands < 2
}

fn unsafe_push_flag(arg: &str) -> bool {
    if let Some(long) = arg.strip_prefix("--") {
        return long.starts_with("force")
            || matches!(long, "all" | "branches" | "mirror" | "prune" | "delete");
    }
    arg.strip_prefix('-').is_some_and(|short| {
        short
            .chars()
            .take_while(|&flag| flag != 'o')
            .any(|flag| flag == 'f' || flag == 'd')
    })
}

pub(super) fn upload(program: &str, args: &[&str]) -> bool {
    let curl = program == "curl";
    (curl && curl_upload(args)) || powershell_upload(args, curl)
}

fn powershell_upload(args: &[&str], curl_alias: bool) -> bool {
    args.iter().enumerate().any(|(index, arg)| {
        let (flag, attached) = option_value(arg);
        if curl_alias && flag.len() <= 2 {
            return false;
        }
        let value = attached
            .or_else(|| args.get(index + 1).copied())
            .unwrap_or_default();
        let lower = flag.to_ascii_lowercase();
        ps_parameter(flag, "infile")
            || matches!(lower.as_str(), "--post-file" | "--body-file")
            || ps_parameter(flag, "form")
                && (file_argument(value) || value.starts_with(['@', '$', '(']))
            || (ps_parameter(flag, "body")
                || ps_parameter(flag, "headers")
                || lower == "--post-data")
                && (sensitive_argument(value) || value.starts_with('('))
    })
}

fn curl_upload(args: &[&str]) -> bool {
    args.iter().enumerate().any(|(index, arg)| {
        let next = args.get(index + 1).copied().unwrap_or_default();
        if let Some(long) = arg.strip_prefix("--") {
            let (flag, value) = long.split_once('=').unwrap_or((long, next));
            return flag == "upload-file"
                || flag.starts_with("form") && file_argument(value)
                || flag == "data-urlencode"
                    && value
                        .split_once('@')
                        .is_some_and(|(name, _)| !name.contains('='))
                || (flag.starts_with("data") || matches!(flag, "json" | "header"))
                    && (file_argument(value) || sensitive_argument(value));
        }
        arg.strip_prefix('-')
            .is_some_and(|short| short_curl_upload(short, next))
    })
}

fn short_curl_upload(short: &str, next: &str) -> bool {
    for (offset, flag) in short.char_indices() {
        let attached = &short[offset + flag.len_utf8()..];
        let value = if attached.is_empty() { next } else { attached };
        match flag {
            'T' => return true,
            'F' => return file_argument(value),
            'd' | 'H' => return file_argument(value) || sensitive_argument(value),
            's' | 'S' | 'f' | 'v' | 'L' | 'k' | 'i' | 'I' | 'G' | 'N' | 'g' | 'q' => {}
            _ => return false,
        }
    }
    false
}

fn file_argument(arg: &str) -> bool {
    arg.starts_with('@') || arg.contains("=@") || arg.contains("=<")
}

fn sensitive_argument(arg: &str) -> bool {
    let arg = arg.to_ascii_lowercase();
    [
        "authorization",
        "bearer ",
        "token=",
        "secret=",
        "password=",
        "api_key",
        "api-key",
        "$env:",
    ]
    .iter()
    .any(|marker| arg.contains(marker))
}
