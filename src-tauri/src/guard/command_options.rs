//! Argument roles for commands with policy-relevant options.

use super::{finish_word, option_value, path_like, ps_parameter, Access, PathOperand, Segment};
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
            if flag == "data-raw" {
                return sensitive_argument(value);
            }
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
        "x-hive-agent-token",
        "x-hive-operator-token",
        "secret=",
        "password=",
        "api_key",
        "api-key",
        "$env:",
    ]
    .iter()
    .any(|marker| arg.contains(marker))
}

fn curl_attached_path_operand(word: &str) -> Option<(&str, Access, bool)> {
    let short = word.strip_prefix('-')?;
    if short.starts_with('-') {
        return None;
    }
    for (offset, flag) in short.char_indices() {
        let rest = &short[offset + flag.len_utf8()..];
        match flag {
            's' | 'S' | 'f' | 'v' | 'L' | 'k' | 'i' | 'I' | 'G' | 'N' | 'g' | 'q' | '4' | '6'
            | 'O' => {}
            'o' | 'D' | 'c' => {
                return (!rest.is_empty()).then_some((rest, Access::Write, true));
            }
            'T' | 'K' | 'b' | 'E' => {
                return (!rest.is_empty()).then_some((rest, Access::Read, true));
            }
            'd' => {
                return rest
                    .strip_prefix('@')
                    .filter(|path| !path.is_empty() && *path != "-")
                    .map(|path| (path, Access::Read, true));
            }
            'F' => {
                if let Some((_, file)) = rest.split_once("=@").or_else(|| rest.split_once("=<")) {
                    if !file.is_empty() && file != "-" {
                        return Some((file, Access::Read, true));
                    }
                }
                return None;
            }
            _ => return None,
        }
    }
    None
}

pub(super) fn path_operands<'a>(
    segment: &'a Segment,
    git: Option<&super::GitCommand<'a>>,
    arguments: bool,
) -> impl Iterator<Item = PathOperand<'a>> {
    let first = segment.program_index().unwrap_or(0);
    let access = segment.access(git);
    let file_operands = segment.uses_file_operands();
    let arguments = arguments && !segment.changes_directory();
    let is_git = git.is_some();
    let may_use_pathspecs = git.is_some_and(|git| git.verb != Some("push"));
    let mut git_prefix = git.map_or(0, |git| git.prefix_len);
    segment
        .words
        .iter()
        .enumerate()
        .scan(None, move |redirection, (index, word)| {
            if let Some(access) = redirection_access(word) {
                *redirection = Some(access);
                return Some(None);
            }
            let redirected = redirection.take();
            if redirected.is_none() {
                if index <= first || !arguments {
                    return Some(None);
                }
                if git_prefix != 0 {
                    git_prefix -= 1;
                    return Some(None);
                }
            }
            let (flag, argument) = option_value(word);
            if argument.is_some() && ps_parameter(flag, "value") {
                return Some(None);
            }
            if redirected.is_none()
                && argument.is_none()
                && segment.program() == "curl"
            {
                if let Some((attached_path, attached_access, attached_required)) =
                    curl_attached_path_operand(word)
                {
                    let literal_candidate = !attached_path.is_empty()
                        && !attached_path.contains("://")
                        && !attached_path.starts_with("/dev/");
                    return Some(literal_candidate.then_some(PathOperand {
                        spelling: attached_path,
                        access: attached_access,
                        required: attached_required,
                        redirected: false,
                        top_pathspec: false,
                        opaque_pathspec: false,
                    }));
                }
            }
            let git_operand = is_git && redirected.is_none() && argument.is_none();
            let top_pathspec = git_operand && plain_top_pathspec(word);
            let opaque_pathspec =
                may_use_pathspecs && git_operand && unsupported_git_pathspec(word, top_pathspec);
            let word = argument.unwrap_or(word);
            let word = word.trim_start_matches('@');
            let word = if segment.program() == "go" && word.starts_with("./") {
                word.strip_suffix("/...").unwrap_or(word)
            } else {
                word
            };
            let plain_operand =
                file_operands && !word.starts_with('-') && !word.contains(['\n', '\r']);
            let required = redirected.is_some() || plain_operand || top_pathspec;
            let literal_candidate = (required || path_like(word))
                && !word.is_empty()
                && !word.contains("://")
                && !word.starts_with("/dev/");
            Some((opaque_pathspec || literal_candidate).then_some(PathOperand {
                spelling: word,
                access: redirected.unwrap_or(access),
                required,
                redirected: redirected.is_some(),
                top_pathspec,
                opaque_pathspec,
            }))
        })
        .flatten()
        .chain(
            git.filter(|_| arguments)
                .and_then(super::GitCommand::explicit_file_operand)
                .map(|(spelling, access)| PathOperand {
                    spelling,
                    access,
                    required: true,
                    redirected: false,
                    top_pathspec: false,
                    opaque_pathspec: false,
                }),
        )
}

fn plain_top_pathspec(word: &str) -> bool {
    word.strip_prefix(":/")
        .is_some_and(|pattern| !pattern.is_empty() && !pattern.starts_with(['/', '!', '^', ':']))
}

fn unsupported_git_pathspec(word: &str, top_pathspec: bool) -> bool {
    word.strip_prefix(':')
        .is_some_and(|suffix| !top_pathspec && !pure_exclude_pathspec(suffix))
}

fn pure_exclude_pathspec(suffix: &str) -> bool {
    // Git consumes the whole short-magic run before the optional colon.
    // An exclude combined with top magic still needs opaque classification.
    suffix.starts_with(['!', '^'])
        && !suffix
            .bytes()
            .take_while(|byte| matches!(byte, b'/' | b'!' | b'^'))
            .any(|byte| byte == b'/')
}

fn redirection_access(word: &str) -> Option<Access> {
    match word {
        ">" | ">>" => Some(Access::Write),
        "<" | "<<" => Some(Access::Read),
        _ => None,
    }
}

pub(super) fn pipeline_write_without_path(segment: &Segment) -> bool {
    let program = segment.program();
    matches!(
        program,
        "remove-item" | "ri" | "rm" | "del" | "erase" | "rd" | "rmdir"
            | "move-item" | "mi" | "mv" | "move"
            | "copy-item" | "cp" | "cpi" | "copy"
            | "rename-item" | "rni" | "ren"
            | "clear-content" | "clc" | "set-content" | "sc" | "add-content" | "ac"
            | "out-file" | "new-item" | "ni"
    ) && !has_pipeline_write_path(program, segment.command_args())
}

fn has_pipeline_write_path<'a>(program: &str, args: impl Iterator<Item = &'a str>) -> bool {
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        if arg == "--" {
            return args.next().is_some_and(literal_pipeline_operand);
        }
        let (flag, attached) = option_value(arg);
        if !flag.starts_with('-') {
            if dos_write_switch(program, flag) {
                continue;
            }
            return literal_pipeline_operand(arg);
        }
        if ps_parameter(flag, "path")
            || ps_parameter(flag, "literalpath")
            || program == "out-file" && ps_parameter(flag, "filepath")
        {
            return attached.or_else(|| args.next()).is_some_and(literal_pipeline_operand);
        }
        // The destination of a move or copy does not bind its source. Skip
        // named values, including content, filters, encodings and new names.
        let value = match attached {
            Some(value) => Some(value),
            None if !pipeline_write_switch(flag) => args.next_if(|next| !next.starts_with('-')),
            None => None,
        };
        if value.is_some_and(|value| !single_pipeline_value(value)) {
            return false;
        }
    }
    false
}

fn literal_pipeline_operand(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with(['-', '$'])
        && single_pipeline_value(value)
}

fn single_pipeline_value(value: &str) -> bool {
    // A list or expression can consume subsequent tokens as one named value.
    !value.starts_with(['@', ','])
        && !value.ends_with(',')
        && !value.contains(['(', ')', '{', '}', '\n', '\r'])
}

fn pipeline_write_switch(flag: &str) -> bool {
    matches!(
        flag.to_ascii_lowercase().as_str(),
        "-force" | "-recurse" | "-confirm" | "-whatif" | "-passthru" | "-verbose"
            | "-debug" | "-nonewline" | "-noclobber" | "-append" | "-asbytestream"
            | "-r" | "-rf" | "-fr" | "--recursive" | "--force" | "--verbose"
    )
}

fn dos_write_switch(program: &str, flag: &str) -> bool {
    matches!(program, "del" | "erase" | "rd" | "rmdir" | "ren" | "move" | "copy")
        && matches!(flag.as_bytes(), [b'/', letter] if letter.is_ascii_alphabetic())
}

pub(super) fn without_redirections<'a>(
    args: impl Iterator<Item = &'a str>,
) -> impl Iterator<Item = &'a str> {
    without_redirection_tokens(args.enumerate()).map(|(_, token)| token)
}

pub(super) fn without_redirection_tokens<'a>(
    mut args: impl Iterator<Item = (usize, &'a str)>,
) -> impl Iterator<Item = (usize, &'a str)> {
    std::iter::from_fn(move || loop {
        match args.next()? {
            (_, ">" | ">>" | "<" | "<<") => {
                args.next()?;
            }
            token => return Some(token),
        }
    })
}

pub(super) fn search_sources<'a>(
    program: &str,
    args: impl Iterator<Item = &'a str>,
    piped: bool,
) -> Option<Result<Vec<&'a str>, ()>> {
    matches!(program, "rg" | "grep" | "select-string").then(|| bounded_search(program, args, piped))
}

pub(super) fn rg_file_listing<'a>(mut args: impl Iterator<Item = &'a str>) -> bool {
    // File-name listing with a literal basename is distinct from bounded text
    // search. Use the default root and keep config, follow and preprocessor out.
    if args.next() != Some("--files") || args.next() != Some("--hidden") {
        return false;
    }
    let filter = match args.next() {
        Some("-g" | "--glob") => args.next(),
        Some(option) => option.strip_prefix("--glob="),
        None => None,
    };
    args.next().is_none()
        && !search_has_external_options("rg")
        && filter.is_some_and(|filter| {
            filter.starts_with(|ch: char| ch.is_ascii_alphanumeric())
                && filter
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        })
}

fn bounded_search<'a>(
    program: &str,
    mut args: impl Iterator<Item = &'a str>,
    piped: bool,
) -> Result<Vec<&'a str>, ()> {
    let powershell = program == "select-string";
    if search_has_external_options(program) {
        return Err(());
    }
    let mut pattern = false;
    let mut options = true;
    let mut files = Vec::new();
    while let Some(arg) = args.next() {
        if options && arg == "--" {
            options = false;
        } else if options && arg.starts_with('-') {
            match arg {
                "-e" | "--regexp" if !powershell => {
                    args.next().ok_or(())?;
                    pattern = true;
                }
                _ if powershell && arg.eq_ignore_ascii_case("-Pattern") => {
                    args.next().ok_or(())?;
                    pattern = true;
                }
                _ if powershell && arg.eq_ignore_ascii_case("-LiteralPath") => {
                    files.push(args.next().ok_or(())?);
                }
                _ if allowed_search_flag(program, arg) => {}
                _ => return Err(()),
            }
        } else if !pattern {
            pattern = true;
        } else {
            files.push(arg);
        }
    }
    if pattern
        && (!files.is_empty() || piped && !powershell)
        && files.iter().all(|file| literal_search_file(file))
    {
        Ok(files)
    } else {
        Err(())
    }
}

fn search_has_external_options(program: &str) -> bool {
    match program {
        "rg" => std::env::var_os("RIPGREP_CONFIG_PATH").is_some(),
        "grep" => std::env::var_os("GREP_OPTIONS").is_some(),
        _ => false,
    }
}

fn allowed_search_flag(program: &str, arg: &str) -> bool {
    if program == "select-string" {
        return false;
    }
    match arg {
        "--line-number" | "--ignore-case" | "--fixed-strings" => true,
        "--no-config" => program == "rg",
        "--extended-regexp" => program == "grep",
        arg if !arg.starts_with("--") => arg[1..]
            .bytes()
            .all(|flag| b"nivFwxclq".contains(&flag) || program == "grep" && flag == b'E'),
        _ => false,
    }
}

fn literal_search_file(file: &str) -> bool {
    !file.is_empty() && file != "-" && !file.contains(['*', '?', '[', ']', ','])
}
