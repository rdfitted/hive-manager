//! Parse options before the Git verb and retain their directory effects.

use super::command::Kind;
use super::paths::Target;
use super::SeatState;
use std::path::{Path, PathBuf};

#[derive(Default)]
pub(super) struct GitCommand<'a> {
    pub verb: Option<&'a str>,
    pub prefix_len: usize,
    directories: Vec<&'a str>,
    git_dirs: Vec<&'a str>,
    work_trees: Vec<&'a str>,
    namespace: bool,
    bare: bool,
    forced_pager: bool,
}

impl<'a> GitCommand<'a> {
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

    pub fn kind(&self, args: impl Iterator<Item = &'a str>) -> Kind {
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
            || args
                .skip(self.prefix_len)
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
