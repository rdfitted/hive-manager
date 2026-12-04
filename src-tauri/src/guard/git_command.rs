//! Parse options before the Git verb and retain their directory effects.

use super::call::Access;
use super::command::Kind;
use super::paths::Target;
use super::SeatState;
use std::path::{Path, PathBuf};

#[derive(Default)]
pub(super) struct GitCommand<'a> {
    pub verb: Option<&'a str>,
    pub prefix_len: usize,
    operands: Vec<&'a str>,
    directories: Vec<&'a str>,
    git_dirs: Vec<&'a str>,
    work_trees: Vec<&'a str>,
    namespace: bool,
    bare: bool,
    forced_pager: bool,
    environment_override: bool,
}

impl<'a> GitCommand<'a> {
    pub fn with_environment_override(mut self, environment_override: bool) -> Self {
        self.environment_override = environment_override;
        self
    }

    pub fn parse(mut args: impl Iterator<Item = &'a str>) -> Self {
        let mut command = Self::default();
        while let Some(argument) = args.next() {
            command.prefix_len += 1;
            let (flag, value) = argument.split_once('=').unwrap_or((argument, ""));
            match flag {
                "--no-pager" | "-P" if argument == flag => command.forced_pager = false,
                "--paginate" | "-p" if argument == flag => command.forced_pager = true,
                "--no-optional-locks"
                | "--literal-pathspecs"
                | "--glob-pathspecs"
                | "--noglob-pathspecs"
                | "--icase-pathspecs"
                | "--no-replace-objects"
                    if argument == flag => {}
                "--bare" if argument == flag => command.bare = true,
                "-C" if argument == flag => {
                    let Some(directory) = args.next() else {
                        return command;
                    };
                    command.prefix_len += 1;
                    command.directories.push(directory);
                }
                "--git-dir" | "--work-tree" | "--namespace" => {
                    let value = if argument == flag {
                        let Some(value) = args.next() else {
                            return command;
                        };
                        command.prefix_len += 1;
                        value
                    } else {
                        value
                    };
                    if value.is_empty() {
                        return command;
                    }
                    match flag {
                        "--git-dir" => command.git_dirs.push(value),
                        "--work-tree" => command.work_trees.push(value),
                        _ => command.namespace = true,
                    }
                }
                _ if !argument.starts_with('-') => {
                    command.verb = Some(argument);
                    command.operands = args.collect();
                    return command;
                }
                // Configuration overrides and unknown options make the invocation opaque.
                // Shell redirects are checked separately.
                _ => return command,
            }
        }
        command
    }

    pub fn read_only(&self) -> bool {
        match self.verb {
            Some("tag") => return matches!(tag_operation(&self.operands), Some((Access::Read, _))),
            Some("worktree") => return worktree_list(&self.operands),
            Some("ls-remote") => return ls_remote(&self.operands),
            Some("archive") => return self.archive_output().is_some(),
            _ => {}
        }
        matches!(
            self.verb,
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

    pub fn kind(
        &self,
        cwd: &Path,
        seat: &SeatState,
        variable_expansion: bool,
        shell_arguments: &[&str],
    ) -> Kind {
        if let Some(operation) = self.scoped_operation(cwd, seat, shell_arguments) {
            return if operation && !variable_expansion && literal_git_arguments(&self.operands) {
                Kind::Inspected
            } else {
                Kind::Opaque
            };
        }
        let known = self.read_only()
            || matches!(
                self.verb,
                Some(
                    "branch"
                        | "fetch"
                        | "pull"
                        | "push"
                        | "add"
                        | "commit"
                        | "merge"
                        | "cherry-pick"
                        | "remote"
                        | "switch"
                        | "checkout"
                        | "rebase"
                        | "restore"
                )
            );
        if !known
            || self
                .operands
                .iter()
                .copied()
                .take_while(|arg| *arg != "--")
                .any(unsafe_operand)
        {
            return Kind::Opaque;
        }
        if matches!(self.verb, Some("pull" | "checkout" | "switch" | "rebase")) {
            Kind::WorktreeGit
        } else {
            Kind::Inspected
        }
    }

    fn scoped_operation(
        &self,
        cwd: &Path,
        seat: &SeatState,
        shell_arguments: &[&str],
    ) -> Option<bool> {
        match self.verb? {
            "tag" => Some(match tag_operation(&self.operands) {
                Some((Access::Read, _)) => true,
                Some((Access::Write, _)) => {
                    !self.environment_override && scoped_directory(".", cwd, seat).is_some()
                }
                None => false,
            }),
            "ls-remote" | "worktree" => Some(self.read_only()),
            "archive" => Some(
                !self.environment_override
                    && self.archive_output().is_some_and(|output| {
                        output.is_none_or(|path| {
                            !path.contains(['[', ']'])
                                && Target::new(path, cwd, seat)
                                    .is_ok_and(|target| target.inside(seat.worktree.as_deref()))
                        })
                    })
                    && !shell_arguments
                        .iter()
                        .any(|arg| matches!(*arg, ">" | ">>")),
            ),
            _ => None,
        }
    }

    pub fn explicit_file_operand(&self) -> Option<(&'a str, Access)> {
        match self.verb? {
            "archive" => self.archive_output()?.map(|path| (path, Access::Write)),
            "tag" => tag_operation(&self.operands)?.1.map(|path| (path, Access::Read)),
            _ => None,
        }
    }

    /// A valid archive uses a built-in format and at most one output path. Other operands
    /// select tree contents and must stay reads in the path policy.
    fn archive_output(&self) -> Option<Option<&'a str>> {
        if self.verb != Some("archive") {
            return None;
        }
        let mut args = self.operands.iter().copied();
        let mut output = None;
        let mut explicit_format = false;
        let mut tree = false;
        while let Some(arg) = args.next() {
            let (flag, attached) = arg
                .split_once('=')
                .map_or((arg, None), |(flag, value)| (flag, Some(value)));
            match flag {
                "--" if arg == flag => {
                    tree = tree || args.next().is_some();
                    break;
                }
                "--output" if output.is_none() => {
                    output = Some(
                        attached
                            .or_else(|| args.next())
                            .filter(|path| !path.is_empty())?,
                    );
                }
                "-o" if arg == flag && output.is_none() => {
                    output = Some(args.next().filter(|path| !path.is_empty())?);
                }
                "--format" => {
                    if !matches!(attached.or_else(|| args.next())?, "tar" | "zip") {
                        return None;
                    }
                    explicit_format = true;
                }
                "--prefix" => {
                    attached.or_else(|| args.next())?;
                }
                _ if arg.starts_with("-o") && arg.len() > 2 && output.is_none() => {
                    output = Some(&arg[2..]);
                }
                _ if !arg.starts_with('-') => tree = true,
                _ => return None,
            }
        }
        let builtin_format = explicit_format
            || output.is_none_or(|path| {
                matches!(
                    Path::new(path).extension().and_then(|ext| ext.to_str()),
                    Some("tar" | "zip")
                )
            });
        (tree && builtin_format).then_some(output)
    }

    pub fn selects_repository(&self) -> bool {
        self.bare || self.namespace || !self.git_dirs.is_empty() || !self.work_trees.is_empty()
    }

    pub fn directory(&self, cwd: &Path, seat: &SeatState) -> Option<PathBuf> {
        self.verb?;
        // The forced pager can start a configured external program.
        if self.forced_pager {
            return None;
        }
        self.directories
            .iter()
            .try_fold(cwd.to_path_buf(), |cwd, directory| {
                let target = Target::new(directory, &cwd, seat).ok()?;
                target.resolved().filter(|physical| physical.is_dir())?;
                Some(target.requested().to_path_buf())
            })
    }

    pub fn work_tree(&self, cwd: &Path, seat: &SeatState) -> Option<Option<PathBuf>> {
        if self.bare {
            scoped_directory(".", cwd, seat)?;
        }
        for path in &self.git_dirs {
            scoped_directory(path, cwd, seat)?;
        }
        self.work_trees
            .iter()
            .try_fold(None, |_, path| scoped_directory(path, cwd, seat).map(Some))
    }
}

fn literal_git_arguments(args: &[&str]) -> bool {
    !args.iter().any(|arg| {
        arg.contains(['%', '{', '}', '(', ')']) || arg.starts_with(['*', '?', '[', '~'])
    })
}

fn tag_operation<'a>(args: &[&'a str]) -> Option<(Access, Option<&'a str>)> {
    match args {
        [] => return Some((Access::Read, None)),
        ["-l" | "--list", patterns @ ..] if patterns.iter().all(|p| !p.starts_with('-')) => {
            return Some((Access::Read, None));
        }
        _ => {}
    }
    let mut args = args.iter().copied();
    let mut names = 0;
    let mut annotate = false;
    let mut has_message = false;
    let mut message_file = None;
    while let Some(arg) = args.next() {
        let (option, attached) = arg
            .split_once('=')
            .map_or((arg, None), |(option, value)| (option, Some(value)));
        match option {
            "-a" | "--annotate" if attached.is_none() => annotate = true,
            "-m" | "--message" if option == "--message" || attached.is_none() => {
                attached.or_else(|| args.next()).filter(|value| !value.is_empty())?;
                has_message = true;
            }
            "-F" | "--file"
                if message_file.is_none() && (option == "--file" || attached.is_none()) =>
            {
                message_file = Some(
                    attached
                        .or_else(|| args.next())
                        .filter(|value| !value.is_empty() && *value != "-")?,
                );
            }
            _ if !arg.starts_with('-') => names += 1,
            _ => return None,
        }
    }
    (matches!(names, 1 | 2) && (!annotate || has_message || message_file.is_some()))
        .then_some((Access::Write, message_file))
}

fn worktree_list(args: &[&str]) -> bool {
    matches!(args, ["list", options @ ..] if options.iter().all(|arg|
        matches!(*arg, "--porcelain" | "-z" | "-v" | "--verbose")))
}

fn ls_remote(args: &[&str]) -> bool {
    args.iter().all(|arg| {
        matches!(
            *arg,
            "--branches" | "--heads" | "-h" | "--tags" | "-t" | "--refs" | "--get-url"
                | "--exit-code" | "--symref" | "--quiet" | "-q"
        ) || arg.starts_with("--sort=")
            || !arg.starts_with('-') && !arg.contains("::")
    })
}

fn scoped_directory(raw: &str, cwd: &Path, seat: &SeatState) -> Option<PathBuf> {
    let target = Target::new(raw, cwd, seat).ok()?;
    let physical = target.resolved()?;
    (target.inside(seat.worktree.as_deref()) && physical.is_dir())
        .then(|| target.requested().to_path_buf())
}

fn unsafe_operand(arg: &str) -> bool {
    let flag = arg.split_once('=').map_or(arg, |(flag, _)| flag);
    matches!(
        flag,
        "--exec"
            | "--no-index"
            | "--output"
            | "-x"
            | "--ext-diff"
            | "--textconv"
            | "--receive-pack"
            | "--upload-pack"
    )
}
