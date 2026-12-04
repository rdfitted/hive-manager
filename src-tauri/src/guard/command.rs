//! Conservative shell spelling inspection for the v1 policy.

use super::call::Access;
use super::git_command::GitCommand;
use super::paths::Target;
use super::session_io::{body_variable, json_object, LocalRequest, SeatContext};
use super::SeatState;
use std::path::Path;

#[path = "command_admission.rs"]
mod admission;
#[path = "command_options.rs"]
mod options;
pub(super) use admission::{safe_worktree_relative_script, Kind};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ExecutionShell {
    PowerShell,
    Posix,
    Unknown,
}

pub(super) struct Segment {
    words: Vec<String>,
    piped: bool,
    in_pipeline: bool,
    program_index: Option<usize>,
    program: String,
    opaque_wrapper: bool,
    live_expansion: bool,
    /// A `$name` or `${...}` outside single quotes: the outer shell substitutes
    /// it before any wrapped interpreter sees the text.
    variable_expansion: bool,
    local_http_helper: bool,
    powershell_source: bool,
    shell: ExecutionShell,
    sole_segment: bool,
    env_tainted: bool,
}

pub(super) struct PathOperand<'a> {
    pub spelling: &'a str,
    pub access: Access,
    pub required: bool,
    pub redirected: bool,
    pub top_pathspec: bool,
    pub opaque_pathspec: bool,
}

impl Segment {
    fn new(words: Vec<String>, piped: bool) -> Self {
        let program_index =
            options::without_redirection_tokens(words.iter().map(String::as_str).enumerate())
                .find_map(|(index, word)| (!environment_assignment(word)).then_some(index));
        let program = program_index
            .map(|index| executable(&words[index]))
            .unwrap_or_default();
        Self {
            words,
            piped,
            in_pipeline: piped,
            program_index,
            program,
            opaque_wrapper: false,
            live_expansion: false,
            variable_expansion: false,
            local_http_helper: false,
            powershell_source: false,
            shell: ExecutionShell::Unknown,
            sole_segment: false,
            env_tainted: false,
        }
    }

    pub fn parse(command: &str) -> Result<Vec<Self>, &'static str> {
        Self::parse_for(
            command,
            false,
            None,
            super::session_io::DEFAULT_HIVE_API_PORT,
        )
    }

    /// `powershell` is true only when the harness says the command runs in
    /// PowerShell (Claude's PowerShell tool). PowerShell-only syntax, such as a
    /// `$name = '{...}'` assignment, is never trusted under any other shell: a
    /// POSIX shell expands `$name` and runs the result as a program.
    pub fn parse_for(
        command: &str,
        powershell: bool,
        identity: Option<&SeatContext<'_>>,
        hive_api_port: u16,
    ) -> Result<Vec<Self>, &'static str> {
        let shell = if powershell {
            ExecutionShell::PowerShell
        } else {
            ExecutionShell::Unknown
        };
        Self::parse_for_shell(command, shell, identity, hive_api_port)
    }

    pub fn parse_for_shell(
        command: &str,
        shell: ExecutionShell,
        identity: Option<&SeatContext<'_>>,
        hive_api_port: u16,
    ) -> Result<Vec<Self>, &'static str> {
        let command = super::session_io::rendered_heartbeat_command(command).unwrap_or(command);
        let powershell = shell == ExecutionShell::PowerShell;
        let mut expanded = Vec::new();
        for mut segment in Self::tokenize(command)? {
            segment.powershell_source = powershell;
            segment.shell = shell;
            segment.expand(0, &mut expanded, identity)?;
        }
        let single = expanded.len() == 1;
        let mut env_tainted = false;
        for segment in &mut expanded {
            segment.sole_segment = single;
            segment.env_tainted = env_tainted;
            if segment.mutates_environment() {
                env_tainted = true;
            }
        }
        Self::mark_powershell_http_helpers(&mut expanded, hive_api_port);
        Ok(expanded)
    }

    fn mutates_environment(&self) -> bool {
        self.program_index != Some(0)
            || matches!(
                self.program(),
                "export"
                    | "set"
                    | "unset"
                    | "setx"
                    | "env"
                    | "set-item"
                    | "new-item"
                    | "remove-item"
                    | "si"
                    | "ni"
                    | "ri"
            )
            || self.program().contains("::setenvironmentvariable")
            || self.words.first().is_some_and(|word| {
                environment_assignment(word) || word.to_ascii_lowercase().starts_with("$env:")
            })
    }

    pub fn display_summary(&self) -> String {
        let joined = self.words.join(" ");
        let trimmed = joined.trim();
        if trimmed.len() <= 80 {
            trimmed.to_owned()
        } else {
            let mut end = 77;
            while !trimmed.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}...", &trimmed[..end])
        }
    }

    fn mark_powershell_http_helpers(segments: &mut [Self], hive_api_port: u16) {
        for index in 0..segments.len() {
            let (before, rest) = segments.split_at_mut(index);
            let (current, after) = rest.split_first_mut().expect("index is in bounds");
            if !current.is_powershell_http() || !current.powershell_source || current.env_tainted {
                continue;
            }
            let Some(request) = current
                .local_http_request(hive_api_port)
                .filter(|request| request.direct_flags)
            else {
                continue;
            };
            if let (Some(variable), Some(previous)) = (
                request.body.filter(|value| body_variable(value)),
                before.last_mut(),
            ) {
                if !previous.piped
                    && previous.powershell_source
                    && matches!(previous.words.as_slice(), [name, equals, value]
                        if name.eq_ignore_ascii_case(variable) && equals == "=" && json_object(value))
                {
                    previous.local_http_helper = true;
                }
            }
            if let Some(next) = after.first_mut() {
                if next.piped
                    && next.powershell_source
                    && next.program() == "convertto-json"
                    && next.args().map(str::to_ascii_lowercase).eq(["-compress".to_string()])
                    && !next.has_program_path()
                    && next.program_index() == Some(0)
                {
                    next.local_http_helper = true;
                }
            }
        }
    }

    fn expand(
        mut self,
        depth: usize,
        expanded: &mut Vec<Self>,
        identity: Option<&SeatContext<'_>>,
    ) -> Result<(), &'static str> {
        if expanded.len() >= 96 {
            return Err("command_ambiguous");
        }
        let wrapper = if depth >= 6 {
            Err("command_ambiguous")
        } else if let Some(inner) = admission::trusted_gate_child(&self, identity) {
            return Self::new(inner.to_vec(), false).expand(depth + 1, expanded, identity);
        } else {
            self.wrapper()
        };
        let wrapper = match wrapper {
            Ok(wrapper) => wrapper,
            Err(_) => {
                self.opaque_wrapper = true;
                expanded.push(self);
                return Ok(());
            }
        };
        match wrapper {
            Some(Wrapped::Text(command)) => {
                let child_shell = self.unwrapped_shell();
                let mut children = Self::tokenize(&command)?;
                if let Some(first) = children.first_mut() {
                    first.piped |= self.piped;
                    first.live_expansion |= self.live_expansion;
                    first.opaque_wrapper |= self.unsafe_wrapper();
                }
                for mut child in children {
                    child.in_pipeline |= self.in_pipeline;
                    // An outer `$name` taints everything the wrapper runs.
                    child.variable_expansion |= self.variable_expansion;
                    // Only a script the outer shell passed through unchanged is
                    // PowerShell source. In double quotes, Bash (and PowerShell)
                    // substitute `$name` first, so the guard would be checking
                    // different text than the one pwsh runs.
                    child.powershell_source = matches!(self.program(), "pwsh" | "powershell")
                        && !self.variable_expansion;
                    child.shell = child_shell;
                    child.expand(depth + 1, expanded, identity)?;
                }
            }
            Some(Wrapped::Words(words)) => {
                let mut child = Self::new(words, self.piped);
                child.in_pipeline |= self.in_pipeline;
                child.live_expansion = self.live_expansion;
                child.variable_expansion = self.variable_expansion;
                child.powershell_source = self.powershell_source;
                child.shell = self.unwrapped_shell();
                child.opaque_wrapper = self.unsafe_wrapper();
                child.expand(depth + 1, expanded, identity)?;
            }
            None => expanded.push(self),
        }
        Ok(())
    }

    fn unwrapped_shell(&self) -> ExecutionShell {
        match self.program() {
            "pwsh" | "powershell" => ExecutionShell::PowerShell,
            "sh" | "bash" | "zsh" => ExecutionShell::Posix,
            _ => ExecutionShell::Unknown,
        }
    }

    fn unsafe_wrapper(&self) -> bool {
        self.opaque_wrapper
            || self.program_index != Some(0)
            || self.has_program_path()
            || matches!(
                self.program(),
                "env" | "sudo" | "start-process" | "saps" | "invoke-expression" | "iex"
            )
    }

    fn has_program_path(&self) -> bool {
        self.program_index
            .and_then(|index| self.words.get(index))
            .is_some_and(|word| word.contains(['/', '\\', ':']))
    }

    fn wrapper(&self) -> Result<Option<Wrapped>, &'static str> {
        let Some(program) = self.program_index() else {
            return Ok(None);
        };
        let arguments = &self.words[program + 1..];
        match self.program() {
            "cmd" => cmd_wrapper(arguments).map(Some),
            "pwsh" | "powershell" => powershell_wrapper(arguments),
            "sh" | "bash" | "zsh" => {
                let Some(index) = arguments
                    .iter()
                    .position(|arg| matches!(arg.as_str(), "-c" | "-lc"))
                else {
                    return Ok(None);
                };
                shell_body(&arguments[index + 1..], false).map(Some)
            }
            "call" | "command" | "sudo" => wrapped_words(arguments).map(Some),
            "env" if self.kill_switch() => Ok(None),
            "env" => env_wrapper(arguments),
            "start-process" | "saps" => start_process_wrapper(arguments).map(Some),
            "invoke-expression" | "iex" => expression_wrapper(arguments).map(Some),
            _ => Ok(None),
        }
    }

    fn tokenize(command: &str) -> Result<Vec<Self>, &'static str> {
        let mut segments = Vec::new();
        let mut words = Vec::new();
        let mut word = String::new();
        let mut chars = command.chars().peekable();
        let mut quote = None;
        let mut piped = false;
        let mut live_expansion = false;
        let mut variable_expansion = false;
        while let Some(ch) = chars.next() {
            live_expansion |= sees_expansion(ch, chars.peek().copied(), quote);
            variable_expansion |= sees_variable(ch, chars.peek().copied(), quote);
            if let Some((delimiter, keep)) = quote {
                if append_quoted_character(&mut chars, &mut word, delimiter, keep, ch) {
                    quote = None;
                }
                continue;
            }
            match ch {
                '\'' | '"' => {
                    let keep = word.is_empty() && admission::requires_literal_curl_argument(&words);
                    if keep {
                        word.push(ch);
                    }
                    quote = Some((ch, keep));
                }
                '\\' if chars.peek().is_some_and(|next| next.is_whitespace()) => {
                    match chars.next() {
                        Some('\n') => {}
                        Some('\r') if chars.next_if_eq(&'\n').is_some() => {}
                        Some(escaped) => word.push(escaped),
                        None => {}
                    }
                }
                '&' if chars.next_if_eq(&'>').is_some() => {
                    finish_word(&mut word, &mut words);
                    options::push_redirection('>', &mut chars, &mut words);
                }
                ';' | '|' | '&' | '\n' => {
                    finish_word(&mut word, &mut words);
                    let had_command = !words.is_empty();
                    let doubled = matches!(ch, '|' | '&') && chars.peek() == Some(&ch);
                    if had_command {
                        let mut segment = Self::from_tokens(
                            &mut words,
                            piped,
                            &mut live_expansion,
                            &mut variable_expansion,
                        );
                        segment.in_pipeline |= ch == '|' && !doubled;
                        segments.push(segment);
                    }
                    if doubled {
                        chars.next();
                    }
                    match (ch, had_command, doubled) {
                        ('|', _, false) => piped = true,
                        ('&' | '\n', false, false) => {}
                        _ => piped = false,
                    }
                }
                '>' | '<' => {
                    options::redirect(ch, &mut chars, &mut word, &mut words);
                }
                ch if ch.is_whitespace() => finish_word(&mut word, &mut words),
                _ => word.push(ch),
            }
        }
        finish_word(&mut word, &mut words);
        if !words.is_empty() {
            segments.push(Self::from_tokens(
                &mut words,
                piped,
                &mut live_expansion,
                &mut variable_expansion,
            ));
        }
        if quote.is_some() || segments.is_empty() || segments.len() > 96 {
            return Err("command_ambiguous");
        }
        Ok(segments)
    }

    fn from_tokens(
        words: &mut Vec<String>,
        piped: bool,
        live_expansion: &mut bool,
        variable_expansion: &mut bool,
    ) -> Self {
        let mut segment = Self::new(std::mem::take(words), piped);
        segment.live_expansion = std::mem::take(live_expansion);
        segment.variable_expansion = std::mem::take(variable_expansion);
        segment
    }

    pub fn paths<'a>(
        &'a self,
        git: Option<&GitCommand<'a>>,
        arguments: bool,
    ) -> impl Iterator<Item = PathOperand<'a>> {
        options::path_operands(self, git, arguments)
    }

    pub fn git_command(&self) -> Option<GitCommand<'_>> {
        (self.program() == "git").then(|| GitCommand::parse(self.command_args()))
    }

    pub fn ambiguous(&self) -> bool {
        self.opaque_wrapper
            || self.program_index().is_some_and(|index| {
                let name = &self.words[index];
                !self.local_http_helper
                    && (name.starts_with(['@', '(']) || name.contains(['$', '%', '!', '\u{0060}']))
            })
            || self.live_expansion
            || self.stops_processes()
                && (self.piped
                    || self.args().any(|word| {
                        option_value(word)
                            .1
                            .unwrap_or(word)
                            .contains(['*', '?', '$', '%'])
                    }))
    }

    pub fn changes_directory(&self) -> bool {
        matches!(
            self.program(),
            "cd" | "chdir"
                | "set-location"
                | "sl"
                | "pushd"
                | "push-location"
                | "popd"
                | "pop-location"
        )
    }

    pub fn directory_operand(&self) -> Option<&str> {
        options::without_redirections(self.args()).find_map(|arg| {
            if arg.eq_ignore_ascii_case("/d") {
                return None;
            }
            if let Some((flag, Some(value))) = Some(option_value(arg)).filter(|(f, _)| f.starts_with('-')) {
                if ps_parameter(flag, "path") || ps_parameter(flag, "literalpath") {
                    return (!value.is_empty()).then_some(value);
                }
                return None;
            }
            (!arg.starts_with('-')).then_some(arg)
        })
    }

    pub fn search_sources(&self) -> Option<Result<Vec<&str>, ()>> {
        if self.rg_file_listing() {
            return Some(Ok(Vec::new()));
        }
        let args = options::without_redirections(self.args());
        let stdin = self.piped
            || self
                .args()
                .zip(self.args().skip(1))
                .any(|(op, _)| op == "<");
        options::search_sources(self.program(), args, stdin)
    }

    fn rg_file_listing(&self) -> bool {
        self.program() == "rg" && !self.env_tainted && options::rg_file_listing(self.command_args())
    }

    pub fn kill_switch(&self) -> bool {
        let program = self.program();
        let mentions = self
            .words
            .iter()
            .any(|word| word.to_ascii_lowercase().contains("hive_tool_guard"));
        if !mentions {
            return false;
        }
        matches!(
            program,
            "set"
                | "setx"
                | "set-item"
                | "new-item"
                | "remove-item"
                | "si"
                | "ni"
                | "ri"
                | "export"
                | "unset"
                | "env"
        ) || program.contains("::setenvironmentvariable")
            || program == "reg"
                && self.args().next().is_some_and(|arg| {
                    matches!(
                        arg.to_ascii_lowercase().as_str(),
                        "add" | "delete" | "import"
                    )
                })
            || self.words.iter().any(|word| {
                word.to_ascii_lowercase().starts_with("hive_tool_guard=")
                    || word
                        .to_ascii_lowercase()
                        .starts_with("$env:hive_tool_guard=")
            })
            || self
                .words
                .windows(2)
                .any(|pair| pair[0].eq_ignore_ascii_case("$env:hive_tool_guard") && pair[1] == "=")
    }

    pub fn process_control(&self) -> bool {
        let program = self.program();
        if program == "hive-manager" {
            return true;
        }
        if self.stops_processes() {
            return self.args().any(process_target);
        }
        matches!(
            program,
            "start-process" | "start" | "restart-service" | "stop-service"
        ) && self.args().any(|word| executable(word) == "hive-manager")
    }

    pub fn piped_process_control(&self, previous: &Self) -> bool {
        self.piped
            && self.stops_processes()
            && matches!(previous.program(), "get-process" | "gps" | "ps")
            && previous.args().any(process_target)
    }

    fn stops_processes(&self) -> bool {
        let program = self.program();
        matches!(
            program,
            "taskkill" | "stop-process" | "kill" | "pkill" | "killall" | "spps"
        ) || program == "wmic"
            && self.args().any(|word| {
                word.eq_ignore_ascii_case("terminate") || word.eq_ignore_ascii_case("delete")
            })
    }

    fn is_powershell_http(&self) -> bool {
        matches!(
            self.program(),
            "invoke-webrequest" | "invoke-restmethod" | "iwr" | "irm"
        )
    }

    fn local_http_request(&self, hive_api_port: u16) -> Option<LocalRequest<'_>> {
        if self.program_index() != Some(0) || self.has_program_path() || self.ambiguous() {
            return None;
        }
        if self.program() == "curl" {
            LocalRequest::curl(&self.args().collect::<Vec<_>>(), hive_api_port)
        } else if self.is_powershell_http() && self.powershell_source {
            // Under another shell these names can be any program or alias.
            LocalRequest::powershell(&self.args().collect::<Vec<_>>(), hive_api_port)
        } else {
            None
        }
    }

    pub fn upload(&self, hive_api_port: u16) -> bool {
        let program = self.program();
        match program {
            "curl" | "invoke-webrequest" | "invoke-restmethod" | "iwr" | "irm" | "wget" => {
                let args = self.args().collect::<Vec<_>>();
                // A request whose every URL is Hive Manager's own loopback API
                // stays on this machine. If it fails the strict local-request
                // shape it is denied as routine, never frozen as an upload.
                // Shell redirections are NOT skipped here: the tokenizer drops
                // quotes, so a quoted '<' or '>' would be indistinguishable from
                // a real redirect and could hide an off-machine URL after it.
                self.local_http_request(hive_api_port).is_none()
                    && !super::session_io::only_local_hive_destinations(
                        program,
                        &args,
                        hive_api_port,
                    )
                    && options::upload(program, &args)
            }
            _ => false,
        }
    }

    pub fn kind(
        &self,
        identity: &SeatContext<'_>,
        git: Option<&GitCommand<'_>>,
        hive_api_port: u16,
        cwd: &Path,
        seat: &SeatState,
    ) -> Kind {
        let Some(executable) = self.words.first() else {
            return Kind::Opaque;
        };
        if self.program_index != Some(0) {
            return Kind::Opaque;
        }
        let args: Vec<_> = self.args().collect();
        if self.program() == "hive-guard"
            && !self.piped
            && admission::broker_run(&args)
            && identity.trusted_broker(std::path::Path::new(executable))
        {
            return Kind::CredentialBroker;
        }
        if !admission::command_context_allowed(self, executable, cwd, seat)
            || self.piped && options::pipeline_write_without_path(self)
        {
            return Kind::Opaque;
        }
        if let Some(git) = git {
            return git.kind(cwd, seat, self.variable_expansion, &args);
        }
        if self.local_http_helper
            || (!self.env_tainted
                && self
                    .local_http_request(hive_api_port)
                    .is_some_and(|request| {
                        // PowerShell passes a bare star to curl.exe. An unknown shell may
                        // expand it to multiple argv entries before curl ever sees it.
                        (!request.bare_noproxy || self.powershell_source)
                            && (request.direct_flags || (self.sole_segment && !self.in_pipeline))
                            && request.body_file.is_none_or(|path| {
                                Target::new(path, cwd, seat)
                                    .is_ok_and(|target| target.inside(seat.worktree.as_deref()))
                            })
                            && identity.local_request(&request)
                    }))
        {
            return Kind::Inspected;
        }
        let kind = admission::classify(self.program(), &args, hive_api_port, self.piped, cwd);
        if self.piped && kind == Kind::ProjectRunner {
            Kind::Opaque
        } else {
            kind
        }
    }

    fn uses_file_operands(&self) -> bool {
        matches!(
            self.program(),
            "get-content"
                | "gc"
                | "type"
                | "cat"
                | "more"
                | "head"
                | "tail"
                | "copy-item"
                | "move-item"
                | "remove-item"
                | "set-content"
                | "add-content"
                | "out-file"
                | "new-item"
                | "ni"
                | "ri"
                | "sc"
                | "si"
                | "cp"
                | "mv"
                | "rm"
                | "touch"
                | "mkdir"
                | "del"
                | "ren"
        )
    }

    fn access(&self, git: Option<&GitCommand<'_>>) -> Access {
        if git.is_some_and(GitCommand::read_only)
            || admission::read_only_sed(self)
            || admission::powershell_read_cmdlet(self.program())
            || matches!(
                self.program(),
                "get-content"
                    | "gc"
                    | "type"
                    | "cat"
                    | "more"
                    | "head"
                    | "tail"
                    | "rg"
                    | "grep"
                    | "select-string"
                    | "select-object"
                    | "select"
                    | "get-childitem"
                    | "ls"
                    | "dir"
            )
        {
            Access::Read
        } else {
            Access::Write
        }
    }

    fn program_index(&self) -> Option<usize> {
        self.program_index
    }

    pub(super) fn program(&self) -> &str {
        &self.program
    }

    pub(super) fn shell(&self) -> ExecutionShell {
        self.shell
    }

    pub(super) fn command_args(&self) -> impl Iterator<Item = &str> {
        options::without_redirections(self.args())
    }

    pub(super) fn args(&self) -> impl Iterator<Item = &str> {
        self.words
            .iter()
            .skip(
                self.program_index()
                    .map_or(self.words.len(), |index| index + 1),
            )
            .map(String::as_str)
    }
}

fn sees_variable(ch: char, next: Option<char>, quote: Option<(char, bool)>) -> bool {
    !matches!(quote, Some(('\'', _)))
        && ch == '$'
        && next.is_some_and(|next| next.is_ascii_alphanumeric() || matches!(next, '_' | '{'))
}

fn sees_expansion(ch: char, next: Option<char>, quote: Option<(char, bool)>) -> bool {
    !matches!(quote, Some(('\'', _))) && (ch == '\u{0060}' || ch == '$' && next == Some('('))
}

fn append_quoted_character(
    remaining: &mut std::iter::Peekable<std::str::Chars<'_>>,
    word: &mut String,
    delimiter: char,
    keep: bool,
    ch: char,
) -> bool {
    if ch == delimiter {
        let doubled = remaining.next_if_eq(&delimiter).is_some();
        if keep || doubled {
            word.push(ch);
        }
        return !doubled;
    }
    word.push(ch);
    if ch == '\\' {
        word.extend(remaining.next_if_eq(&delimiter));
    }
    false
}

enum Wrapped {
    Text(String),
    Words(Vec<String>),
}

fn environment_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    })
}

fn wrapped_words(arguments: &[String]) -> Result<Wrapped, &'static str> {
    if arguments.is_empty() {
        return Err("command_ambiguous");
    }
    Ok(Wrapped::Words(arguments.to_vec()))
}

fn shell_body(arguments: &[String], cmd: bool) -> Result<Wrapped, &'static str> {
    match arguments {
        [] => Err("command_ambiguous"),
        [script] if cmd => Ok(Wrapped::Text(script.replace('^', ""))),
        [script] => Ok(Wrapped::Text(script.to_owned())),
        _ if cmd => Ok(Wrapped::Words(
            arguments.iter().map(|arg| arg.replace('^', "")).collect(),
        )),
        _ => wrapped_words(arguments),
    }
}

fn cmd_wrapper(arguments: &[String]) -> Result<Wrapped, &'static str> {
    for (index, argument) in arguments.iter().enumerate() {
        let lower = argument.to_ascii_lowercase();
        if lower.starts_with("/c") || lower.starts_with("/k") {
            let suffix = &argument[2..];
            return if suffix.is_empty() {
                shell_body(&arguments[index + 1..], true)
            } else if index + 1 == arguments.len() {
                Ok(Wrapped::Text(suffix.replace('^', "")))
            } else {
                let mut words = vec![suffix.to_owned()];
                words.extend_from_slice(&arguments[index + 1..]);
                shell_body(&words, true)
            };
        }
    }
    Err("command_ambiguous")
}

fn powershell_wrapper(arguments: &[String]) -> Result<Option<Wrapped>, &'static str> {
    for (index, argument) in arguments.iter().enumerate() {
        let (flag, attached) = option_value(argument);
        if flag.eq_ignore_ascii_case("-ec") || ps_parameter(flag, "encodedcommand") {
            return Err("command_ambiguous");
        }
        if ps_parameter(flag, "command") {
            return match attached {
                Some(body) => Ok(Some(Wrapped::Text(body.to_owned()))),
                None => shell_body(&arguments[index + 1..], false).map(Some),
            };
        }
    }
    Ok(None)
}

fn expression_wrapper(arguments: &[String]) -> Result<Wrapped, &'static str> {
    let arguments = if arguments
        .first()
        .is_some_and(|arg| ps_parameter(arg, "command"))
    {
        &arguments[1..]
    } else {
        arguments
    };
    match arguments {
        [body] if !body.trim_start().starts_with(['$', '%', '!', '(', '{']) => {
            Ok(Wrapped::Text(body.to_owned()))
        }
        _ => Err("command_ambiguous"),
    }
}

fn env_wrapper(arguments: &[String]) -> Result<Option<Wrapped>, &'static str> {
    let mut index = 0;
    while let Some(arg) = arguments.get(index) {
        let step = match arg.as_str() {
            "--" => return wrapped_words(&arguments[index + 1..]).map(Some),
            "-u" | "--unset" => 2,
            "-i" | "--ignore-environment" => 1,
            _ if environment_assignment(arg) || arg.starts_with("--unset=") => 1,
            _ if arg.starts_with('-') => return Err("command_ambiguous"),
            _ => return wrapped_words(&arguments[index..]).map(Some),
        };
        index += step;
    }
    Ok(None)
}

fn start_process_wrapper(arguments: &[String]) -> Result<Wrapped, &'static str> {
    let mut args = arguments.iter();
    let first = args.next().ok_or("command_ambiguous")?;
    let (option, attached) = option_value(first);
    let program = if ps_parameter(option, "filepath") {
        attached
            .or_else(|| args.next().map(String::as_str))
            .ok_or("command_ambiguous")?
    } else if first.starts_with('-') {
        return Err("command_ambiguous");
    } else {
        first
    };
    let mut words = vec![program.to_owned()];
    let mut arguments_bound = false;
    for argument in args {
        let (option, value) = option_value(argument);
        if ps_parameter(option, "argumentlist") {
            arguments_bound = true;
            if let Some(value) = value {
                append_process_arguments(value, &mut words)?;
            }
        } else if matches!(
            argument.to_ascii_lowercase().as_str(),
            "-wait" | "-passthru" | "-nonewwindow"
        ) {
            continue;
        } else if argument.starts_with('-') && !arguments_bound {
            return Err("command_ambiguous");
        } else {
            arguments_bound = true;
            append_process_arguments(argument, &mut words)?;
        }
    }
    Ok(Wrapped::Words(words))
}

fn append_process_arguments(arguments: &str, words: &mut Vec<String>) -> Result<(), &'static str> {
    if arguments.contains(char::is_whitespace) {
        let mut parts = Segment::tokenize(arguments)?;
        if parts.len() != 1 {
            return Err("command_ambiguous");
        }
        words.append(&mut parts[0].words);
    } else {
        words.extend(
            arguments
                .split(',')
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
        );
    }
    Ok(())
}

fn ps_parameter(flag: &str, name: &str) -> bool {
    flag.strip_prefix('-')
        .is_some_and(|flag| !flag.is_empty() && name.starts_with(&flag.to_ascii_lowercase()))
}

fn option_value(word: &str) -> (&str, Option<&str>) {
    if word.starts_with('-') {
        if let Some((name, value)) = word.split_once([':', '=']) {
            return (name, Some(value));
        }
    }
    (word, None)
}

fn path_like(word: &str) -> bool {
    let lower = word.to_ascii_lowercase();
    if lower.starts_with(['-', '#']) {
        return false;
    }
    if let Some((prefix, _)) = word.split_once(':') {
        let drive = prefix.len() == 1 && prefix.as_bytes()[0].is_ascii_alphabetic();
        let env = matches!(prefix.to_ascii_lowercase().as_str(), "$env" | "${env");
        if !drive && !env && !prefix.contains(['/', '\\']) {
            return false;
        }
    }
    word.contains('\\')
        || word.contains('/')
        || word.starts_with(['.', '~', '%'])
        || lower.ends_with(".pem")
        || matches!(
            lower.as_str(),
            "hosts.yml" | "credential-profiles.toml" | super::POLICY_FILE
        )
}

fn process_target(word: &str) -> bool {
    let value = option_value(word).1.unwrap_or(word).to_ascii_lowercase();
    let target = value
        .split_once('=')
        .map_or(value.as_str(), |(_, target)| target)
        .trim_matches(['\'', '"']);
    let target = target.rsplit(['\\', '/']).next().unwrap_or(target);
    if target.parse::<u32>().is_ok() {
        return true;
    }
    const PROTECTED: &[&str] = &[
        "hive-manager",
        "hive-guard",
        "codex",
        "claude",
        "antigravity",
        "agy",
    ];
    PROTECTED.iter().any(|name| {
        target == *name
            || target.strip_suffix(".exe") == Some(*name)
            || target.contains(['*', '?']) && {
                let exe = format!("{name}.exe");
                process_glob(target.as_bytes(), name.as_bytes())
                    || process_glob(target.as_bytes(), exe.as_bytes())
            }
    })
}

fn process_glob(mut pattern: &[u8], mut name: &[u8]) -> bool {
    let mut star_suffix = None;
    while let Some((&first, remaining)) = name.split_first() {
        match pattern.split_first() {
            Some((&b'*', suffix)) => {
                star_suffix = Some((suffix, name));
                pattern = suffix;
            }
            Some((&byte, suffix)) if byte == b'?' || byte == first => {
                pattern = suffix;
                name = remaining;
            }
            _ => {
                let Some((suffix, retry)) = star_suffix else {
                    return false;
                };
                let Some((_, remaining)) = retry.split_first() else {
                    return false;
                };
                name = remaining;
                pattern = suffix;
                star_suffix = Some((suffix, remaining));
            }
        }
    }
    pattern.iter().all(|&byte| byte == b'*')
}

fn executable(word: &str) -> String {
    let lower = word
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(word)
        .to_ascii_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_owned()
}

fn finish_word(word: &mut String, words: &mut Vec<String>) {
    if !word.is_empty() {
        words.push(std::mem::take(word));
    }
}
