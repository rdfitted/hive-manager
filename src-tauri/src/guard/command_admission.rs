//! Explicitly classified shell operations. Protected policy rules run first.

#[derive(Clone, Copy, Eq, PartialEq)]
pub(in crate::guard) enum Kind {
    Inspected,
    ProjectRunner,
    CredentialBroker,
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
    if let Some(runner) = project_runner(program, args) {
        return if runner {
            Kind::ProjectRunner
        } else {
            Kind::Opaque
        };
    }
    let inspected = match program {
        "git" => git(args),
        "gh" => github(args),
        "curl" => local_http || ordinary_fetch(args),
        "sed" => sed(args),
        "rg" | "grep" => !args.iter().any(|arg| arg.starts_with("--pre")),
        "echo" | "printf" | "pwd" | "true" | "false" | "sleep" | "test" | "[" | "dir" | "ls"
        | "get-childitem" | "get-location" | "write-output" | "select-string" | "cat" | "type"
        | "more" | "head" | "tail" | "get-content" | "gc" | "set-content" | "add-content"
        | "out-file" | "sc" | "copy-item" | "move-item" | "remove-item" | "cp" | "mv" | "rm"
        | "touch" | "mkdir" | "del" | "ren" | "cd" | "chdir" | "set-location" | "sl" | "pushd"
        | "push-location" => true,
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
        ["api", endpoint] => endpoint.starts_with("repos/"),
        ["issue" | "pr", "view", ..] | ["pr", "list" | "diff" | "checks", ..] => !args
            .iter()
            .any(|arg| matches!(*arg, "-w" | "--web" | "--patch" | "--template")),
        _ => false,
    }
}

fn project_runner(program: &str, args: &[&str]) -> Option<bool> {
    let verb = args.first().copied();
    let supported = match program {
        "npm" | "pnpm" | "yarn" => matches!(verb, Some("run" | "run-script" | "test")),
        "cargo" => matches!(verb, Some("build" | "test" | "check" | "clippy" | "fmt")),
        "python" | "python3" | "py" => args.starts_with(&["-m", "pytest"]),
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

fn git(args: &[&str]) -> bool {
    let mut args = args.iter().copied();
    let mut verb = args.next();
    if verb == Some("-C") {
        args.next();
        verb = args.next();
    }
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
                | "restore"
        )
    );
    known
        && !args.any(|arg| {
            [
                "--exec",
                "--ext-diff",
                "--textconv",
                "--receive-pack",
                "--upload-pack",
            ]
            .iter()
            .any(|flag| arg == *flag || arg.starts_with(&format!("{flag}=")))
        })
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
