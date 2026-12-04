//! Explicitly classified shell operations. Protected policy rules run first.

use super::{executable, SeatContext, SeatState, Segment, Target};
use crate::guard::paths::within;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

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

fn gate_run(args: &[String]) -> Option<&[String]> {
    let (gate, args) = args.split_first()?;
    if gate != "gate" {
        return None;
    }
    crate::gate::parse_run_args(args).map(|run| run.command)
}

pub(super) fn trusted_gate_child<'a>(
    segment: &'a Segment,
    identity: Option<&SeatContext<'_>>,
) -> Option<&'a [String]> {
    let identity = identity?;
    if segment.program() != "hive-guard"
        || segment.program_index != Some(0)
        || segment.in_pipeline
        || segment.ambiguous()
        || segment.variable_expansion
    {
        return None;
    }
    let (program, arguments) = segment.words.split_first()?;
    let inner = gate_run(arguments)?;
    // The gate launches a native executable, so a shell-only alias
    // cannot establish what child would run.
    if matches!(executable(inner.first()?).as_str(), "call" | "command") {
        return None;
    }
    identity
        .trusted_broker(std::path::Path::new(program))
        .then_some(inner)
}

pub(super) fn requires_literal_curl_argument(words: &[String]) -> bool {
    let words = words
        .split_first()
        .filter(|(exe, _)| executable(exe) == "hive-guard")
        .and_then(|(_, args)| gate_run(args))
        .unwrap_or(words);
    words.first().is_some_and(|word| {
        word.eq_ignore_ascii_case("curl") || word.eq_ignore_ascii_case("curl.exe")
    }) && words.last().is_some_and(|word| word == "--noproxy")
}

pub(super) fn classify(
    program: &str,
    args: &[&str],
    hive_api_port: u16,
    piped: bool,
    cwd: &Path,
) -> Kind {
    if let Some(runner) = project_runner(program, args, cwd) {
        return if runner {
            Kind::ProjectRunner
        } else {
            Kind::Opaque
        };
    }
    let inspected = match program {
        "gh" => github(args),
        "curl" => ordinary_fetch(args, hive_api_port),
        "sed" => sed(args),
        "select-object" | "select" => piped && safe_select_object(args),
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
        _ => powershell_read_cmdlet(program) && args.iter().all(|arg| literal_argument(arg)),
    };
    if inspected {
        Kind::Inspected
    } else {
        Kind::Opaque
    }
}

pub(super) fn powershell_read_cmdlet(program: &str) -> bool {
    matches!(
        program,
        "test-path"
            | "resolve-path"
            | "get-item"
            | "get-itemproperty"
            | "get-psdrive"
            | "split-path"
            | "join-path"
            | "get-acl"
            | "measure-object"
    )
}

fn literal_argument(arg: &str) -> bool {
    !arg.contains(['$', '%', '{', '}', '(', ')', '\u{0060}'])
}

pub(super) fn command_context_allowed(
    segment: &Segment,
    raw: &str,
    cwd: &Path,
    seat: &SeatState,
) -> bool {
    if segment.has_program_path() {
        return worktree_python(segment, raw, cwd, seat);
    }
    if matches!(segment.program(), "npm" | "pnpm" | "yarn")
        && matches!(segment.command_args().next(), Some("install" | "i" | "ci"))
    {
        return worktree_package_manifest(cwd, seat);
    }
    !segment.rg_file_listing()
        || Target::new(".", cwd, seat).is_ok_and(|target| target.inside(seat.worktree.as_deref()))
}

fn worktree_package_manifest(cwd: &Path, seat: &SeatState) -> bool {
    let Some(root) = seat.worktree.as_deref() else {
        return false;
    };
    let Ok(directory) = Target::new(".", cwd, seat) else {
        return false;
    };
    let Some(resolved) = directory.resolved().filter(|path| path.is_dir()) else {
        return false;
    };
    let requested = directory.requested();
    // A linked directory may have different requested and physical ancestors.
    directory.inside(Some(root))
        && nearest_package_manifest(requested, root, seat)
        && (requested == resolved || nearest_package_manifest(resolved, root, seat))
        && !directory.either(|path| outside_workspace_root(path, root, seat))
}

fn nearest_package_manifest(cwd: &Path, root: &Path, seat: &SeatState) -> bool {
    cwd.ancestors()
        .take_while(|directory| within(directory, root))
        .find(|directory| match fs::symlink_metadata(directory.join("package.json")) {
            Err(error) => error.kind() != ErrorKind::NotFound,
            Ok(_) => true,
        })
        .is_some_and(|directory| worktree_file("package.json", directory, seat))
}

fn outside_workspace_root(cwd: &Path, root: &Path, seat: &SeatState) -> bool {
    cwd.ancestors()
        .skip_while(|directory| {
            within(directory, root)
                || seat
                    .worktree_spelling
                    .as_deref()
                    .is_some_and(|spelling| within(directory, spelling))
        })
        .any(|directory| {
            if fs::symlink_metadata(directory.join("pnpm-workspace.yaml")).is_ok() {
                return true;
            }
            let manifest = directory.join("package.json");
            manifest.is_file()
                && fs::read(manifest).is_ok_and(|bytes| {
                    let json = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
                    serde_json::from_slice::<serde_json::Value>(json)
                        .is_ok_and(|package| package.get("workspaces").is_some())
                })
        })
}

fn worktree_python(segment: &Segment, raw: &str, cwd: &Path, seat: &SeatState) -> bool {
    if !matches!(segment.program(), "python" | "python3" | "py")
        || !worktree_file(raw, cwd, seat)
    {
        return false;
    }
    let mut args = segment.command_args();
    let operand = match args.next() {
        Some("-I") => args.next(),
        operand => operand,
    };
    let Some(operand) = operand else {
        return false;
    };
    literal_argument(operand)
        && args.all(literal_argument)
        && (operand == "-m" || worktree_file(operand, cwd, seat))
}

fn worktree_file(raw: &str, cwd: &Path, seat: &SeatState) -> bool {
    !raw.starts_with('~')
        && !raw.contains(['[', ']'])
        && (cfg!(windows) || !raw.contains('\\'))
        && Target::new(raw, cwd, seat).is_ok_and(|target| {
            target.inside(seat.worktree.as_deref()) && target.resolved().is_some_and(Path::is_file)
        })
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

fn project_runner(program: &str, args: &[&str], cwd: &Path) -> Option<bool> {
    let package_args;
    let args = if matches!(program, "npm" | "pnpm" | "yarn") {
        package_args =
            super::options::without_redirections(args.iter().copied()).collect::<Vec<_>>();
        package_args.as_slice()
    } else {
        args
    };
    let verb = args.first().copied();
    let supported = match program {
        "npm" | "pnpm" | "yarn" => package_manager(args, cwd),
        "node" | "tsx" | "ts-node" => node_script(args),
        "npx" => local_node_runner(args, cwd, false),
        "cargo" => matches!(verb, Some("build" | "test" | "check" | "clippy" | "fmt")),
        "python" | "python3" | "py" => python(args),
        "judge" => judge(args),
        "go" => matches!(verb, Some("test" | "build" | "vet")),
        "make" | "ninja" => true,
        "pytest" => args.iter().all(|arg| !arg_escapes_worktree(arg)),
        _ => return None,
    };
    // Alternate project/workspace roots aren't part of the working directory grant.
    let changes_root = args.iter().any(|arg| {
        matches!(*arg, "-C" | "-f" | "-r" | "--recursive")
            || arg.starts_with("-C")
            || [
                "--cwd",
                "--dir",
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

fn package_manager(args: &[&str], cwd: &Path) -> bool {
    match args {
        ["run" | "run-script" | "test" | "ci", ..] => true,
        ["install" | "i", options @ ..] => options.iter().all(|option| {
            matches!(
                *option,
                "--ignore-scripts" | "--frozen-lockfile" | "--immutable" | "--immutable-cache"
                    | "--prefer-offline" | "--offline" | "--no-audit" | "--no-fund"
                    | "--no-progress" | "--legacy-peer-deps" | "--strict-peer-dependencies"
                    | "--production" | "--no-save" | "--silent" | "--quiet"
                    | "--include=dev" | "--include=prod" | "--include=peer" | "--include=optional"
                    | "--omit=dev" | "--omit=prod" | "--omit=peer" | "--omit=optional"
            )
        }),
        ["exec", options @ ..] => local_node_runner(options, cwd, true),
        _ => false,
    }
}

pub(in crate::guard) fn safe_worktree_relative_script(script: &str) -> bool {
    if script.is_empty()
        || script.starts_with(['-', '/', '\\', '~', '$', '%'])
        || script.contains(['\0', '\n', '\r', '*', '?', ':', ';', '`'])
    {
        return false;
    }
    let normalized = script.replace('\\', "/");
    normalized
        .split('/')
        .all(|part| part != ".." && !part.is_empty() || part == ".")
        && normalized.split('/').any(|part| !part.is_empty() && part != ".")
}

fn arg_escapes_worktree(arg: &str) -> bool {
    let value = if arg.starts_with('-') {
        match arg.split_once('=') {
            Some((_, val)) => val,
            None => return false,
        }
    } else {
        arg
    };
    path_escapes_worktree(value)
}

fn path_escapes_worktree(value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    if value.starts_with(['/', '\\', '~'])
        || matches!(value.as_bytes(), [drive, b':', ..] if drive.is_ascii_alphabetic())
    {
        return true;
    }
    value.replace('\\', "/").split('/').any(|part| part == "..")
}

fn node_script(args: &[&str]) -> bool {
    if matches!(args, ["-v"] | ["--version"]) {
        return true;
    }
    let mut index = 0;
    let mut test_mode = false;
    let mut seen_script = false;
    let mut after_double_dash = false;
    while let Some(&arg) = args.get(index) {
        index += 1;
        if after_double_dash {
            if test_mode {
                if !safe_worktree_relative_script(arg) {
                    return false;
                }
            } else if !seen_script {
                if !safe_worktree_relative_script(arg) {
                    return false;
                }
                seen_script = true;
            } else if arg_escapes_worktree(arg) {
                return false;
            }
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            continue;
        }
        if !seen_script || test_mode {
            if !arg.starts_with('-') {
                if !safe_worktree_relative_script(arg) {
                    return false;
                }
                seen_script = true;
                continue;
            }
            match arg {
                "--test" => {
                    test_mode = true;
                }
                "--no-warnings" | "--experimental-strip-types" | "--check" | "-c" => {}
                // Reject inline evaluation (`-e`/`--eval`/`-p`/`--print`), preloads,
                // loaders, REPL, or unknown node options.
                _ => return false,
            }
        } else if arg_escapes_worktree(arg) {
            return false;
        }
    }
    seen_script || test_mode
}

fn local_node_bin_exists(cwd: &Path, tool: &str) -> bool {
    let bin_dir = cwd.join("node_modules").join(".bin");
    if bin_dir.join(tool).is_file() {
        return true;
    }
    if cfg!(windows) {
        if bin_dir.join(format!("{tool}.cmd")).is_file()
            || bin_dir.join(format!("{tool}.ps1")).is_file()
        {
            return true;
        }
    }
    false
}

fn local_node_runner(args: &[&str], cwd: &Path, exec: bool) -> bool {
    const LOCAL_RUNNERS: &[&str] = &[
        "vitest",
        "jest",
        "mocha",
        "tsc",
        "tsx",
        "ts-node",
        "svelte-check",
        "vite",
        "eslint",
        "prettier",
        "biome",
        "playwright",
        "turbo",
        "astro",
        "next",
        "nuxt",
        "rollup",
        "esbuild",
        "webpack",
        "storybook",
        "tailwindcss",
        "knip",
        "oxlint",
        "stylelint",
        "typedoc",
    ];
    let mut index = 0;
    let mut separated = false;
    while let Some(&arg) = args.get(index) {
        if !arg.starts_with('-') {
            break;
        }
        match arg {
            "--" if exec => {
                index += 1;
                separated = true;
                break;
            }
            "--no-install" | "--no" | "-q" | "--quiet" | "--offline" | "--prefer-offline" => {
                index += 1;
            }
            // Reject `-y`/`--yes`, `-p`/`--package`, `-c`/`--call`, registry or
            // workspace overrides, and unknown flags.
            _ => return false,
        }
    }
    let Some(&tool) = args.get(index) else {
        return false;
    };
    if tool.is_empty()
        || tool.starts_with(['.', '-'])
        || tool.contains(['@', '/', '\\', ':', '?', '*'])
        || !tool
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return false;
    }
    let lower = tool.to_ascii_lowercase();
    if !LOCAL_RUNNERS.contains(&lower.as_str()) {
        return false;
    }
    // Require the runner binary to already be installed in `<cwd>/node_modules/.bin`,
    // because npm 7+ ignores `--no-install` and auto-confirms downloads with no TTY.
    if !local_node_bin_exists(cwd, tool) {
        return false;
    }
    let rest = &args[index + 1..];
    // npm exec can interpret options after the runner as npm options unless
    // a separator precedes it. Keep abbreviated package/config switches out.
    if exec
        && rest
            .iter()
            .any(|arg| !literal_argument(arg) || !separated && arg.starts_with('-'))
    {
        return false;
    }
    if rest.iter().any(|arg| {
        matches!(*arg, "-c" | "--call" | "-p" | "--package" | "-y" | "--yes")
            || arg.starts_with("--package=")
            || arg.starts_with("--call=")
    }) {
        return false;
    }
    if matches!(lower.as_str(), "tsx" | "ts-node") {
        node_script(rest)
    } else {
        rest.iter().all(|arg| !arg_escapes_worktree(arg))
    }
}

fn safe_select_object(args: &[&str]) -> bool {
    if args.is_empty()
        || args
            .iter()
            .any(|arg| arg.contains(['{', '}', '(', ')', '@', '$', ';', '`']))
    {
        return false;
    }
    let mut iter = args.iter().copied();
    while let Some(arg) = iter.next() {
        let (param, attached) = if arg.starts_with('-') {
            match arg.split_once(':') {
                Some((name, value)) => (name, Some(value)),
                None => (arg, None),
            }
        } else {
            if !plain_property_list(arg) {
                return false;
            }
            continue;
        };
        let lower = param.to_ascii_lowercase();
        match lower.as_str() {
            "-first" | "-last" | "-skip" | "-skiplast" => {
                let Some(value) = attached.or_else(|| iter.next()) else {
                    return false;
                };
                if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                    return false;
                }
            }
            "-unique" => {
                if attached.is_some() {
                    return false;
                }
            }
            "-property" | "-expandproperty" => {
                let Some(value) = attached.or_else(|| iter.next()) else {
                    return false;
                };
                if !plain_property_list(value) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

fn plain_property_list(value: &str) -> bool {
    !value.is_empty()
        && value.split(',').all(|item| {
            let item = item.trim();
            !item.is_empty()
                && item
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
        })
}

fn python(args: &[&str]) -> bool {
    if let ["-I", "-m", module, rest @ ..] | ["-m", module, rest @ ..] = args {
        return matches!(
            *module,
            "pytest"
                | "unittest"
                | "mypy"
                | "ruff"
                | "flake8"
                | "black"
                | "isort"
                | "py_compile"
                | "compileall"
        ) && rest.iter().all(|arg| !arg_escapes_worktree(arg));
    }
    // The maintain-check protocol (session/maintain_gate.rs) runs the worktree's
    // own checker as `python -I .claude/skills/maintain-check/scripts/maintain_check.py`
    // from the worktree root. Like the other admitted scripts, only that exact
    // worktree-relative path is a project runner: an absolute path could name a
    // same-named script anywhere on disk.
    if let ["-I", script, ..] = args {
        return maintain_checker(script);
    }
    let Some((script, options)) = args.split_first() else {
        return false;
    };
    let path = script.replace('\\', "/");
    match path.strip_prefix("./").unwrap_or(&path) {
        "tools/judgment/judge.py" => judge(options),
        "tools/judgment/ui_slop.py" => matches!(options.first(), Some(&("ask" | "report"))),
        "scripts/check.py" => options.iter().all(|arg| !arg_escapes_worktree(arg)),
        _ => {
            safe_worktree_relative_script(script)
                && path.to_ascii_lowercase().ends_with(".py")
                && options.iter().all(|arg| !arg_escapes_worktree(arg))
        }
    }
}

fn maintain_checker(script: &str) -> bool {
    let path = script.replace('\\', "/").to_ascii_lowercase();
    let path = path.strip_prefix("./").unwrap_or(&path);
    matches!(
        path,
        ".claude/skills/maintain-check/scripts/maintain_check.py"
            | ".agents/skills/maintain-check/scripts/maintain_check.py"
    )
}

fn judge(mut args: &[&str]) -> bool {
    if let ["--redact-dictionary", _, rest @ ..] = args {
        args = rest;
    }
    matches!(args.first(), Some(&("record" | "ask" | "outcome")))
}

fn ordinary_fetch(args: &[&str], hive_api_port: u16) -> bool {
    let Some((url, flags)) = args.split_last() else {
        return false;
    };
    (url.starts_with("https://") || url.starts_with("http://"))
        && !super::super::session_io::hive_api_port(url, hive_api_port)
        && flags
            .iter()
            .all(|flag| matches!(*flag, "-s" | "-S" | "-sS" | "-f" | "-fsS" | "-I" | "--head"))
}

pub(super) fn read_only_sed(segment: &Segment) -> bool {
    segment.program() == "sed"
        && segment.program_index == Some(0)
        && !segment.has_program_path()
        && !segment.ambiguous()
        && !segment.variable_expansion
        && !segment
            .command_args()
            .any(|arg| arg.contains(['*', '?', '[', ']', '{', '}', '%', '~']))
        && sed(&segment.command_args().collect::<Vec<_>>())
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
