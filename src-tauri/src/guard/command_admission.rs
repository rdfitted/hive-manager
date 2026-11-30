//! Explicitly classified shell operations. Protected policy rules run first.

#[derive(Clone, Copy, Eq, PartialEq)]
pub(in crate::guard) enum Kind {
    Inspected,
    ProjectRunner,
    CredentialBroker,
    WorktreeGit,
    Opaque,
}

pub(super) fn broker_run(args: &[&str]) -> bool {
    let ["cred", "run", label, "--", executable, ..] = args else {
        return false;
    };
    matches!(label.len(), 1..=64)
        && label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        && std::path::Path::new(executable).is_absolute()
}

pub(super) fn classify(program: &str, args: &[&str], local_http: bool) -> Kind {
    if program == "git" {
        return git(args);
    }
    if let Some(runner) = project_runner(program, args) {
        return if runner {
            Kind::ProjectRunner
        } else {
            Kind::Opaque
        };
    }
    let inspected = match program {
        "gh" => github(args),
        "curl" => local_http || ordinary_fetch(args),
        "sed" => sed(args),
        "get-childitem" | "ls" | "dir" => !args.iter().any(|arg| {
            let flag = arg.to_ascii_lowercase();
            let flag = flag.split([':', '=']).next().unwrap_or_default();
            flag.starts_with('-') && ("-recurse".starts_with(flag) || "-depth".starts_with(flag))
                || matches!(*arg, "-R" | "--recursive" | "/s" | "/S")
                || arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('R')
        }),
        "rg" | "grep" => true,
        "echo" | "printf" | "pwd" | "true" | "false" | "sleep" | "test" | "[" | "get-location"
        | "write-output" | "select-string" | "cat" | "type" | "more" | "head" | "tail"
        | "get-content" | "gc" | "set-content" | "add-content" | "out-file" | "sc"
        | "copy-item" | "move-item" | "remove-item" | "cp" | "mv" | "rm" | "touch" | "mkdir"
        | "del" | "ren" | "cd" | "chdir" | "set-location" | "sl" | "pushd" | "push-location" => {
            true
        }
        _ => false,
    };
    if inspected {
        Kind::Inspected
    } else {
        Kind::Opaque
    }
}

fn github(args: &[&str]) -> bool {
    match args {
        ["api", options @ ..] => github_api_read(options),
        ["issue" | "pr", "view", options @ ..]
        | ["pr", "list" | "diff" | "checks" | "create" | "comment", options @ ..] => {
            !options.iter().any(|arg| {
                matches!(
                    arg.split('=').next(),
                    Some("-w" | "--web" | "--editor" | "-e" | "--template")
                )
            })
        }
        _ => false,
    }
}

fn github_api_read(options: &[&str]) -> bool {
    let mut options = options.iter().copied();
    let mut endpoint = false;
    while let Some(option) = options.next() {
        match option {
            "--paginate" | "--slurp" | "--silent" | "--include" | "-i" | "--method=GET" => {}
            "-X" | "--method" if options.next() == Some("GET") => {}
            "-q" | "--jq" | "--cache" if options.next().is_some() => {}
            option if option.starts_with("--jq=") || option.starts_with("--cache=") => {}
            option if !endpoint && option.starts_with("repos/") => endpoint = true,
            _ => return false,
        }
    }
    endpoint
}

fn project_runner(program: &str, args: &[&str]) -> Option<bool> {
    let verb = args.first().copied();
    let supported = match program {
        "npm" | "pnpm" | "yarn" => matches!(verb, Some("run" | "run-script" | "test")),
        "cargo" => matches!(verb, Some("build" | "test" | "check" | "clippy" | "fmt")),
        "python" | "python3" | "py" => python(args),
        "judge" => judge(args),
        "go" => matches!(verb, Some("test" | "build" | "vet")),
        "make" | "ninja" | "pytest" => true,
        _ => return None,
    };
    // Alternate project/workspace roots aren't part of the working directory grant.
    let changes_root = args.iter().any(|arg| {
        matches!(*arg, "-C" | "-f" | "-r" | "--recursive")
            || arg.starts_with("-C")
            || [
                "--cwd",
                "--directory",
                "--prefix",
                "--manifest-path",
                "--workspace-dir",
                "--rootdir",
                "--project",
                "--file",
                "--makefile",
                "--config",
                "--eval",
                "--filter",
            ]
            .iter()
            .any(|option| arg == option || arg.starts_with(&format!("{option}=")))
    });
    Some(supported && !changes_root)
}

fn python(args: &[&str]) -> bool {
    let Some((script, options)) = args.split_first() else {
        return false;
    };
    let path = script.replace('\\', "/");
    match path.strip_prefix("./").unwrap_or(&path) {
        "tools/judgment/judge.py" => judge(options),
        "tools/judgment/ui_slop.py" => matches!(options.first(), Some(&("ask" | "report"))),
        "scripts/check.py" => true,
        _ => args.starts_with(&["-m", "pytest"]),
    }
}

fn judge(mut args: &[&str]) -> bool {
    if let ["--redact-dictionary", _, rest @ ..] = args {
        args = rest;
    }
    matches!(args.first(), Some(&("record" | "ask" | "outcome")))
}

fn git_verb<'a>(args: &mut impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let verb = args.next()?;
    if verb == "-C" {
        args.next()?;
        args.next()
    } else {
        Some(verb)
    }
}

pub(super) fn git_read_only<'a>(mut args: impl Iterator<Item = &'a str>) -> bool {
    matches!(
        git_verb(&mut args),
        Some(
            "status"
                | "diff"
                | "log"
                | "show"
                | "rev-parse"
                | "ls-files"
                | "ls-tree"
                | "check-ignore"
                | "describe"
                | "blame"
                | "cat-file"
        )
    )
}

fn git(args: &[&str]) -> Kind {
    let mut args = args.iter().copied();
    let verb = git_verb(&mut args);
    let known = matches!(
        verb,
        Some(
            "status"
                | "diff"
                | "log"
                | "show"
                | "rev-parse"
                | "ls-files"
                | "ls-tree"
                | "branch"
                | "fetch"
                | "pull"
                | "push"
                | "add"
                | "commit"
                | "merge"
                | "cherry-pick"
                | "check-ignore"
                | "describe"
                | "blame"
                | "remote"
                | "switch"
                | "checkout"
                | "rebase"
                | "cat-file"
                | "restore"
        )
    );
    if !known
        || args.any(|arg| {
            [
                "--exec",
                "--no-index",
                "--output",
                "-x",
                "--ext-diff",
                "--textconv",
                "--receive-pack",
                "--upload-pack",
            ]
            .iter()
            .any(|flag| arg == *flag || arg.starts_with(&format!("{flag}=")))
        })
    {
        return Kind::Opaque;
    }
    if matches!(verb, Some("pull" | "checkout" | "switch" | "rebase")) {
        Kind::WorktreeGit
    } else {
        Kind::Inspected
    }
}

fn ordinary_fetch(args: &[&str]) -> bool {
    let Some((url, flags)) = args.split_last() else {
        return false;
    };
    (url.starts_with("https://") || url.starts_with("http://"))
        && flags
            .iter()
            .all(|flag| matches!(*flag, "-s" | "-S" | "-sS" | "-f" | "-fsS" | "-I" | "--head"))
}

fn sed(args: &[&str]) -> bool {
    let mut args = args.iter().copied();
    let script = match args.next() {
        Some("-n" | "-e") => args.next(),
        first => first,
    };
    script.is_some_and(read_only_sed_script) && args.all(|arg| !arg.starts_with('-'))
}

fn read_only_sed_script(script: &str) -> bool {
    if let Some(substitution) = script.strip_prefix("s/") {
        let mut parts = substitution.split('/');
        return parts.next().is_some()
            && parts
                .next()
                .is_some_and(|replacement| !replacement.contains(['\n', '\r']))
            && parts.next().is_some_and(|flags| {
                flags
                    .bytes()
                    .all(|flag| flag.is_ascii_digit() || matches!(flag, b'g' | b'i' | b'p'))
            })
            && parts.next().is_none();
    }
    script.strip_suffix('p').is_some_and(|range| {
        !range.is_empty()
            && range
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b',')
    })
}
