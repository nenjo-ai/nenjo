use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// How much autonomy the agent has
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutonomyLevel {
    /// Read-only: can observe but not act
    ReadOnly,
    /// Supervised: retained for configuration compatibility; acts within policy bounds
    #[default]
    Supervised,
    /// Full: autonomous execution within policy bounds
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellDenialRule {
    ReadOnly,
    CommandExpansion,
    OutputRedirection,
    NoCd,
    BlockedExecutable,
    ParentTraversal,
    OutsideWorkspace,
    EmptyCommand,
    HighRisk,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShellDenial {
    #[serde(rename = "type")]
    denial_type: &'static str,
    pub rule: ShellDenialRule,
    pub message: String,
    pub working_directory: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offending_value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<ShellSuggestion>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShellSuggestion {
    pub tool: &'static str,
    pub instruction: String,
}

/// Sliding-window action tracker for rate limiting.
#[derive(Debug)]
pub struct ActionTracker {
    /// Timestamps of recent actions (kept within the last hour).
    actions: Mutex<Vec<Instant>>,
}

impl Default for ActionTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl ActionTracker {
    pub fn new() -> Self {
        Self {
            actions: Mutex::new(Vec::new()),
        }
    }

    /// Record an action and return the current count within the window.
    pub fn record(&self) -> usize {
        let mut actions = self.actions.lock();
        let cutoff = Instant::now()
            .checked_sub(std::time::Duration::from_secs(3600))
            .unwrap_or_else(Instant::now);
        actions.retain(|t| *t > cutoff);
        actions.push(Instant::now());
        actions.len()
    }

    /// Count of actions in the current window without recording.
    pub fn count(&self) -> usize {
        let mut actions = self.actions.lock();
        let cutoff = Instant::now()
            .checked_sub(std::time::Duration::from_secs(3600))
            .unwrap_or_else(Instant::now);
        actions.retain(|t| *t > cutoff);
        actions.len()
    }
}

impl Clone for ActionTracker {
    fn clone(&self) -> Self {
        let actions = self.actions.lock();
        Self {
            actions: Mutex::new(actions.clone()),
        }
    }
}

/// Security policy enforced on all tool executions
#[derive(Debug, Clone)]
pub struct SecurityPolicy {
    pub autonomy: AutonomyLevel,
    pub workspace_dir: PathBuf,
    pub workspace_only: bool,
    pub allowed_runtime_roots: Vec<PathBuf>,
    pub blocked_commands: Vec<String>,
    pub forbidden_paths: Vec<String>,
    pub max_actions_per_hour: u32,
    pub max_cost_per_day_cents: u32,
    pub block_high_risk_commands: bool,
    pub tracker: ActionTracker,
    /// Extra environment variables forwarded to shell subprocesses.
    /// Used for tool-specific credentials like GITHUB_TOKEN that agents
    /// need at runtime (e.g. for `gh` CLI).  Populated from the worker
    /// process environment during policy construction.
    pub forwarded_env: Vec<(String, String)>,
}

impl Default for SecurityPolicy {
    fn default() -> Self {
        let home = std::env::var("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("."));
        Self {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: home.join(".nenjo").join("workspace"),
            workspace_only: true,
            allowed_runtime_roots: default_runtime_roots(&home.join(".nenjo").join("workspace")),
            blocked_commands: default_blocked_commands(),
            forbidden_paths: vec![
                // System directories (blocked even when workspace_only=false)
                "/etc".into(),
                "/root".into(),
                "/home".into(),
                "/usr".into(),
                "/bin".into(),
                "/sbin".into(),
                "/lib".into(),
                "/opt".into(),
                "/boot".into(),
                "/dev".into(),
                "/proc".into(),
                "/sys".into(),
                "/var".into(),
                "/tmp".into(),
                // Sensitive dotfiles
                "~/.ssh".into(),
                "~/.gnupg".into(),
                "~/.aws".into(),
                "~/.config".into(),
            ],
            max_actions_per_hour: 1000,
            max_cost_per_day_cents: 500,
            block_high_risk_commands: true,
            tracker: ActionTracker::new(),
            forwarded_env: collect_forwarded_env(),
        }
    }
}

fn default_runtime_roots(workspace_dir: &Path) -> Vec<PathBuf> {
    let runtime_home = workspace_dir.join(".nenjo");
    ["packages", "skills", "plugins"]
        .into_iter()
        .map(|name| runtime_home.join(name))
        .collect()
}

/// Collect environment variables that should be forwarded to shell subprocesses.
fn collect_forwarded_env() -> Vec<(String, String)> {
    let mut env = Vec::new();

    if let Ok(token) = std::env::var("GITHUB_TOKEN") {
        env.push(("GITHUB_TOKEN".into(), token.clone()));
        if std::env::var("GH_TOKEN").is_err() {
            env.push(("GH_TOKEN".into(), token));
        }
    }
    if let Ok(token) = std::env::var("GH_TOKEN") {
        if !env.iter().any(|(k, _)| k == "GH_TOKEN") {
            env.push(("GH_TOKEN".into(), token.clone()));
        }
        if !env.iter().any(|(k, _)| k == "GITHUB_TOKEN") {
            env.push(("GITHUB_TOKEN".into(), token));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let global_config = Path::new(&home).join(".gitconfig");
        if global_config.exists() {
            env.push((
                "GIT_CONFIG_GLOBAL".into(),
                global_config.to_string_lossy().into_owned(),
            ));
        }
    }
    env.push(("GIT_CONFIG_SYSTEM".into(), "/dev/null".into()));

    env
}

/// Default blocked commands for agent shell execution.
fn default_blocked_commands() -> Vec<String> {
    vec![
        // Destructive / filesystem
        "rm".into(),
        "mkfs".into(),
        "dd".into(),
        // System power
        "shutdown".into(),
        "reboot".into(),
        "halt".into(),
        "poweroff".into(),
        // Privilege escalation
        "sudo".into(),
        "su".into(),
        // Permissions / user management
        "chown".into(),
        "chmod".into(),
        "useradd".into(),
        "userdel".into(),
        "usermod".into(),
        "passwd".into(),
        // Mount / unmount
        "mount".into(),
        "umount".into(),
        // Firewall
        "iptables".into(),
        "ufw".into(),
        "firewall-cmd".into(),
        // Network / data exfiltration
        "curl".into(),
        "wget".into(),
        "nc".into(),
        "ncat".into(),
        "netcat".into(),
        "scp".into(),
        "ssh".into(),
        "ftp".into(),
        "telnet".into(),
        // Process / service management
        "killall".into(),
        "kill".into(),
        "pkill".into(),
        "crontab".into(),
        "at".into(),
        "systemctl".into(),
        "service".into(),
    ]
}

/// Check if a character appears outside of single/double quotes.
fn contains_unquoted(s: &str, ch: char) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for c in s.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' && !in_single {
            escaped = true;
            continue;
        }
        if c == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if c == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if !in_single && !in_double && c == ch {
            return true;
        }
    }
    false
}

/// Detect a heredoc or here-string redirection outside quotes and comments.
fn contains_unquoted_heredoc(s: &str) -> bool {
    let mut chars = s.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;
    let mut in_ansi_c = false;
    let mut at_word_start = true;
    let mut previous_was_lt = false;

    while let Some(c) = chars.next() {
        if in_single {
            if c == '\'' {
                in_single = false;
            }
            continue;
        }
        if in_ansi_c {
            match c {
                '\\' => {
                    let _ = chars.next();
                }
                '\'' => in_ansi_c = false,
                _ => {}
            }
            continue;
        }
        if in_double {
            match c {
                '\\' => {
                    let _ = chars.next();
                }
                '"' => in_double = false,
                _ => {}
            }
            continue;
        }

        match c {
            '\\' => match chars.next() {
                // Backslash-newline is a line continuation, so adjacent tokens
                // remain adjacent after the shell removes both characters.
                Some('\n') => {}
                Some(_) => {
                    at_word_start = false;
                    previous_was_lt = false;
                }
                None => {}
            },
            '#' if at_word_start => {
                for next in chars.by_ref() {
                    if next == '\n' {
                        break;
                    }
                }
                at_word_start = true;
                previous_was_lt = false;
            }
            '$' if chars.peek() == Some(&'\'') => {
                chars.next();
                in_ansi_c = true;
                at_word_start = false;
                previous_was_lt = false;
            }
            '\'' => {
                in_single = true;
                at_word_start = false;
                previous_was_lt = false;
            }
            '"' => {
                in_double = true;
                at_word_start = false;
                previous_was_lt = false;
            }
            '<' => {
                if previous_was_lt {
                    return true;
                }
                previous_was_lt = true;
                at_word_start = true;
            }
            _ => {
                previous_was_lt = false;
                at_word_start =
                    c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')' | '<' | '>');
            }
        }
    }
    false
}

/// Split a shell command on unquoted separators (`|`, `||`, `&&`, `;`, `\n`).
fn split_on_unquoted_separators(command: &str) -> Vec<String> {
    let mut segments: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let chars: Vec<char> = command.chars().collect();
    let len = chars.len();
    let mut i = 0;

    while i < len {
        let c = chars[i];

        if escaped {
            current.push(c);
            escaped = false;
            i += 1;
            continue;
        }

        if c == '\\' && !in_single {
            current.push(c);
            escaped = true;
            i += 1;
            continue;
        }

        if c == '\'' && !in_double {
            in_single = !in_single;
            current.push(c);
            i += 1;
            continue;
        }

        if c == '"' && !in_single {
            in_double = !in_double;
            current.push(c);
            i += 1;
            continue;
        }

        if !in_single && !in_double {
            // Check two-char operators first
            if i + 1 < len {
                let two = &command[i..][..chars[i].len_utf8() + chars[i + 1].len_utf8()];
                if two == "&&" || two == "||" {
                    if !current.trim().is_empty() {
                        segments.push(current.clone());
                    }
                    current.clear();
                    i += 2;
                    continue;
                }
            }
            // Single-char separators
            if c == '|' || c == ';' || c == '\n' {
                if !current.trim().is_empty() {
                    segments.push(current.clone());
                }
                current.clear();
                i += 1;
                continue;
            }
        }

        current.push(c);
        i += 1;
    }

    if !current.trim().is_empty() {
        segments.push(current);
    }
    segments
}

/// Skip leading environment variable assignments (e.g. `FOO=bar cmd args`).
fn skip_env_assignments(s: &str) -> &str {
    let mut rest = s;
    loop {
        let Some(word) = rest.split_whitespace().next() else {
            return rest;
        };
        if word.contains('=')
            && word
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        {
            rest = rest[word.len()..].trim_start();
        } else {
            return rest;
        }
    }
}

fn strip_grouping_prefix(mut segment: &str) -> &str {
    segment = segment.trim_start();
    loop {
        if let Some(rest) = segment.strip_prefix('(') {
            segment = rest.trim_start();
            continue;
        }
        if let Some(rest) = segment.strip_prefix('{')
            && (rest.is_empty() || rest.chars().next().is_some_and(char::is_whitespace))
        {
            segment = rest.trim_start();
            continue;
        }
        break;
    }
    segment
}

/// Resolve the command word that will actually run after shell grouping,
/// environment assignments, and `command` / `builtin` wrappers.
fn effective_base_command(segment: &str) -> &str {
    let mut command = strip_grouping_prefix(skip_env_assignments(segment));
    loop {
        let (word, rest) = command
            .split_once(char::is_whitespace)
            .unwrap_or((command, ""));
        let base = word.rsplit('/').next().unwrap_or("");
        match base {
            "command" => {
                let mut tail = rest.trim_start();
                let mut query = false;
                loop {
                    let Some((flag, next)) = tail.split_once(char::is_whitespace) else {
                        if matches!(tail, "-v" | "-V" | "-pv" | "-pV") {
                            query = true;
                        }
                        break;
                    };
                    if flag == "--" {
                        tail = next.trim_start();
                        break;
                    }
                    if !flag.starts_with('-') {
                        break;
                    }
                    if matches!(flag, "-v" | "-V" | "-pv" | "-pV") {
                        query = true;
                        break;
                    }
                    tail = next.trim_start();
                }
                if query || tail.is_empty() || tail.starts_with('-') {
                    return "command";
                }
                command = strip_grouping_prefix(tail);
            }
            "builtin" => {
                let mut tail = rest.trim_start();
                loop {
                    let Some((flag, next)) = tail.split_once(char::is_whitespace) else {
                        break;
                    };
                    if flag == "--" {
                        tail = next.trim_start();
                        break;
                    }
                    if flag.starts_with('-') {
                        tail = next.trim_start();
                        continue;
                    }
                    break;
                }
                if tail.is_empty() || tail.starts_with('-') {
                    return "builtin";
                }
                command = strip_grouping_prefix(tail);
            }
            _ => return base,
        }
    }
}

fn blocked_command_suggestion(command: &str) -> Option<ShellSuggestion> {
    match command {
        "rm" => Some(ShellSuggestion {
            tool: "remove",
            instruction: "Remove the scoped file or directory with remove".into(),
        }),
        "curl" | "wget" => Some(ShellSuggestion {
            tool: "fetch_web_page",
            instruction: "Fetch the resource with fetch_web_page or http_request".into(),
        }),
        "kill" | "killall" | "pkill" => Some(ShellSuggestion {
            tool: "stop",
            instruction: "Stop the async shell operation with stop".into(),
        }),
        "mkfs" | "dd" | "shutdown" | "reboot" | "halt" | "poweroff" | "sudo" | "su" | "chown"
        | "chmod" | "useradd" | "userdel" | "usermod" | "passwd" | "mount" | "umount"
        | "iptables" | "ufw" | "firewall-cmd" | "nc" | "ncat" | "netcat" | "scp" | "ssh"
        | "ftp" | "telnet" | "crontab" | "at" | "systemctl" | "service" => None,
        _ => None,
    }
}

impl SecurityPolicy {
    fn shell_denial(
        &self,
        rule: ShellDenialRule,
        message: impl Into<String>,
        offending_value: Option<String>,
        suggestion: Option<ShellSuggestion>,
    ) -> ShellDenial {
        ShellDenial {
            denial_type: "scope_violation",
            rule,
            message: message.into(),
            working_directory: self.workspace_dir.clone(),
            offending_value,
            suggestion,
        }
    }

    /// Create a SecurityPolicy with a specific workspace directory.
    ///
    /// Use this instead of `Default` when a custom nenjo directory is configured
    /// so tool scoping and runtime context resolve to the correct paths.
    pub fn with_workspace_dir(workspace_dir: PathBuf) -> Self {
        Self {
            allowed_runtime_roots: default_runtime_roots(&workspace_dir),
            workspace_dir,
            ..Default::default()
        }
    }

    pub fn with_workspace_and_runtime_roots(
        workspace_dir: PathBuf,
        runtime_roots: Vec<PathBuf>,
    ) -> Self {
        Self {
            workspace_dir,
            allowed_runtime_roots: runtime_roots,
            ..Default::default()
        }
    }

    pub fn is_managed_runtime_path(&self, path: &Path) -> bool {
        self.allowed_runtime_roots.iter().any(|root| {
            let root = root.canonicalize().unwrap_or_else(|_| root.clone());
            path.starts_with(root)
        })
    }

    fn is_high_risk_command(&self, command: &str) -> bool {
        let segments = split_on_unquoted_separators(command);

        for segment in segments.iter().map(|s| s.trim()) {
            let segment = segment.trim();
            if segment.is_empty() {
                continue;
            }

            let cmd_part = skip_env_assignments(segment);
            let mut words = cmd_part.split_whitespace();
            let Some(base_raw) = words.next() else {
                continue;
            };

            let base = base_raw
                .rsplit('/')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();

            let joined_segment = cmd_part.to_ascii_lowercase();

            // High-risk commands
            if matches!(
                base.as_str(),
                "rm" | "mkfs"
                    | "dd"
                    | "shutdown"
                    | "reboot"
                    | "halt"
                    | "poweroff"
                    | "sudo"
                    | "su"
                    | "chown"
                    | "chmod"
                    | "useradd"
                    | "userdel"
                    | "usermod"
                    | "passwd"
                    | "mount"
                    | "umount"
                    | "iptables"
                    | "ufw"
                    | "firewall-cmd"
                    | "curl"
                    | "wget"
                    | "nc"
                    | "ncat"
                    | "netcat"
                    | "scp"
                    | "ssh"
                    | "ftp"
                    | "telnet"
            ) {
                return true;
            }

            if joined_segment.contains("rm -rf /")
                || joined_segment.contains("rm -fr /")
                || joined_segment.contains(":(){:|:&};:")
            {
                return true;
            }
        }
        false
    }

    /// Validate command execution against the current scope compatibility policy.
    pub fn validate_command_execution(&self, command: &str) -> Result<(), Box<ShellDenial>> {
        self.check_command_scope(command)?;

        if self.block_high_risk_commands && self.is_high_risk_command(command) {
            return Err(Box::new(self.shell_denial(
                ShellDenialRule::HighRisk,
                "Command is blocked by the compatibility policy until verified sandbox isolation is enabled",
                Some(command.to_owned()),
                None,
            )));
        }

        Ok(())
    }

    /// Check if a path (absolute, `~/`-prefixed, or relative) resolves within
    /// the workspace directory.
    fn is_within_workspace(&self, arg: &str) -> bool {
        let expanded = if let Some(stripped) = arg.strip_prefix("~/") {
            if let Ok(home) = std::env::var("HOME") {
                PathBuf::from(home).join(stripped)
            } else {
                return false;
            }
        } else {
            PathBuf::from(arg)
        };

        match (expanded.canonicalize(), self.workspace_dir.canonicalize()) {
            (Ok(resolved), Ok(workspace)) => resolved.starts_with(&workspace),
            _ => expanded.starts_with(&self.workspace_dir),
        }
    }

    fn is_within_allowed_runtime_root(&self, arg: &str) -> bool {
        let expanded = if let Some(stripped) = arg.strip_prefix("~/") {
            if let Ok(home) = std::env::var("HOME") {
                PathBuf::from(home).join(stripped)
            } else {
                return false;
            }
        } else {
            PathBuf::from(arg)
        };

        self.allowed_runtime_roots.iter().any(|root| {
            match (expanded.canonicalize(), root.canonicalize()) {
                (Ok(resolved), Ok(root)) => resolved.starts_with(root),
                _ => expanded.starts_with(root),
            }
        })
    }

    pub fn is_command_allowed(&self, command: &str) -> bool {
        self.check_command_scope(command).is_ok()
    }

    pub fn check_command_scope(&self, command: &str) -> Result<(), Box<ShellDenial>> {
        if self.autonomy == AutonomyLevel::ReadOnly {
            return Err(Box::new(self.shell_denial(
                ShellDenialRule::ReadOnly,
                "Shell execution is disabled for this read-only scope",
                None,
                None,
            )));
        }

        // Block subshell/expansion operators outside of any quotes
        {
            let mut outside_quotes = String::new();
            let mut in_single = false;
            let mut in_double = false;
            let mut escaped = false;
            for c in command.chars() {
                if escaped {
                    escaped = false;
                    continue;
                }
                if c == '\\' && !in_single {
                    escaped = true;
                    continue;
                }
                if c == '\'' && !in_double {
                    in_single = !in_single;
                    continue;
                }
                if c == '"' && !in_single {
                    in_double = !in_double;
                    continue;
                }
                if !in_single && !in_double {
                    outside_quotes.push(c);
                }
            }
            if outside_quotes.contains('`')
                || outside_quotes.contains("$(")
                || outside_quotes.contains("${")
            {
                return Err(Box::new(self.shell_denial(
                    ShellDenialRule::CommandExpansion,
                    "Command expansion is unavailable under the compatibility policy",
                    Some(command.to_owned()),
                    Some(ShellSuggestion {
                        tool: "shell",
                        instruction: "Run the producing command first, then pass its concrete output to a second shell call".into(),
                    }),
                )));
            }
        }

        // Block output redirections — but allow safe patterns like 2>&1 and >/dev/null
        {
            let stripped = command
                .replace("2>&1", "")
                .replace(">&2", "")
                .replace(">/dev/null", "")
                .replace("2>/dev/null", "")
                .replace("1>/dev/null", "");
            if contains_unquoted(&stripped, '>') {
                return Err(Box::new(self.shell_denial(
                    ShellDenialRule::OutputRedirection,
                    "Output redirection is unavailable under the compatibility policy",
                    Some(command.to_owned()),
                    Some(ShellSuggestion {
                        tool: "write",
                        instruction: "Run the command without redirection, then write the required content with write".into(),
                    }),
                )));
            }
        }

        // Heredoc and here-string redirections (`<<`, `<<<`) are rejected before
        // argument scanning so the heredoc body is not parsed as shell arguments.
        if contains_unquoted_heredoc(command) {
            return Err(Box::new(self.shell_denial(
                ShellDenialRule::OutputRedirection,
                "Heredoc and here-string redirection (<<) are unavailable under the compatibility policy",
                Some(command.to_owned()),
                Some(ShellSuggestion {
                    tool: "write",
                    instruction: "Write the script or input to a workspace file with write, then run the interpreter on that file (for example `python3 script.py`)".into(),
                }),
            )));
        }

        let segments = split_on_unquoted_separators(command);

        for segment in segments.iter().map(|s| s.trim()) {
            let segment = segment.trim();
            if segment.is_empty() {
                continue;
            }

            let cmd_part = skip_env_assignments(segment);
            let base_cmd = effective_base_command(segment);

            if base_cmd.is_empty() {
                continue;
            }

            if base_cmd == "cd" {
                return Err(Box::new(self.shell_denial(
                    ShellDenialRule::NoCd,
                    format!(
                        "Changing directories with `cd` is unavailable under the compatibility policy; the shell starts in '{}'",
                        self.workspace_dir.display()
                    ),
                    Some(segment.to_owned()),
                    Some(ShellSuggestion {
                        tool: "shell",
                        instruction: "Omit `cd` and pass workspace-relative paths to the command (for example `python3 path/to/script.py`)".into(),
                    }),
                )));
            }

            if self
                .blocked_commands
                .iter()
                .any(|blocked| blocked == base_cmd)
            {
                return Err(Box::new(self.shell_denial(
                    ShellDenialRule::BlockedExecutable,
                    format!(
                        "Executable '{base_cmd}' is blocked by the compatibility policy. `command -v` may still find it on PATH, but does not bypass this policy."
                    ),
                    Some(base_cmd.to_owned()),
                    blocked_command_suggestion(base_cmd),
                )));
            }

            // When workspace_only is set, scan arguments for path escapes.
            if self.workspace_only {
                for arg in cmd_part.split_whitespace().skip(1) {
                    if arg.starts_with('-') {
                        continue;
                    }
                    if Path::new(arg)
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir))
                    {
                        return Err(Box::new(self.shell_denial(
                            ShellDenialRule::ParentTraversal,
                            format!(
                                "Path traversal is outside the scoped working directory: {arg}"
                            ),
                            Some(arg.to_owned()),
                            Some(ShellSuggestion {
                                tool: "shell",
                                instruction: "Use a path relative to the scoped working directory without '..' components".into(),
                            }),
                        )));
                    }
                    if (arg.starts_with('/') || arg.starts_with("~/"))
                        && !self.is_within_workspace(arg)
                        && !self.is_within_allowed_runtime_root(arg)
                    {
                        return Err(Box::new(self.shell_denial(
                            ShellDenialRule::OutsideWorkspace,
                            format!(
                                "Path is outside the scoped working directory '{}': {arg}",
                                self.workspace_dir.display()
                            ),
                            Some(arg.to_owned()),
                            Some(ShellSuggestion {
                                tool: "shell",
                                instruction:
                                    "Use a path inside the scoped working directory".into(),
                            }),
                        )));
                    }
                }
            }
        }

        if segments.iter().any(|s| {
            let s = skip_env_assignments(s.trim());
            s.split_whitespace().next().is_some_and(|w| !w.is_empty())
        }) {
            Ok(())
        } else {
            Err(Box::new(self.shell_denial(
                ShellDenialRule::EmptyCommand,
                "Shell command does not contain an executable",
                Some(command.to_owned()),
                None,
            )))
        }
    }

    /// Check if a file path is allowed (no path traversal, within workspace)
    pub fn is_path_allowed(&self, path: &str) -> bool {
        if path.contains('\0') {
            return false;
        }

        if Path::new(path)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return false;
        }

        let lower = path.to_lowercase();
        if lower.contains("..%2f") || lower.contains("%2f..") {
            return false;
        }

        let expanded = if let Some(stripped) = path.strip_prefix("~/") {
            if let Some(home) = std::env::var("HOME").ok().map(PathBuf::from) {
                home.join(stripped).to_string_lossy().to_string()
            } else {
                path.to_string()
            }
        } else {
            path.to_string()
        };

        if self.workspace_only
            && Path::new(&expanded).is_absolute()
            && !self.is_within_workspace(path)
            && !self.is_within_allowed_runtime_root(path)
        {
            return false;
        }

        let expanded_path = Path::new(&expanded);
        for forbidden in &self.forbidden_paths {
            let forbidden_expanded = if let Some(stripped) = forbidden.strip_prefix("~/") {
                if let Some(home) = std::env::var("HOME").ok().map(PathBuf::from) {
                    home.join(stripped).to_string_lossy().to_string()
                } else {
                    forbidden.clone()
                }
            } else {
                forbidden.clone()
            };
            let forbidden_path = Path::new(&forbidden_expanded);
            if expanded_path.starts_with(forbidden_path) {
                return false;
            }
        }

        true
    }

    /// Validate that a resolved path is still inside the workspace.
    pub fn is_resolved_path_allowed(&self, resolved: &Path) -> bool {
        let workspace_root = self
            .workspace_dir
            .canonicalize()
            .unwrap_or_else(|_| self.workspace_dir.clone());
        resolved.starts_with(workspace_root)
            || self.allowed_runtime_roots.iter().any(|root| {
                let root = root.canonicalize().unwrap_or_else(|_| root.clone());
                resolved.starts_with(root)
            })
    }

    /// Check if autonomy level permits any action at all
    pub fn can_act(&self) -> bool {
        self.autonomy != AutonomyLevel::ReadOnly
    }

    /// Record an action and check if the rate limit has been exceeded.
    pub fn record_action(&self) -> bool {
        let count = self.tracker.record();
        count <= self.max_actions_per_hour as usize
    }

    /// Check if the rate limit would be exceeded without recording.
    pub fn is_rate_limited(&self) -> bool {
        self.tracker.count() >= self.max_actions_per_hour as usize
    }

    /// Return a human-readable error message when a resolved path escapes the workspace.
    pub fn resolved_path_violation_message(&self, resolved: &Path) -> String {
        format!(
            "Path escapes workspace: resolved to '{}' which is outside '{}'",
            resolved.display(),
            self.workspace_dir.display()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_policy() -> SecurityPolicy {
        SecurityPolicy::default()
    }

    fn readonly_policy() -> SecurityPolicy {
        SecurityPolicy {
            autonomy: AutonomyLevel::ReadOnly,
            ..SecurityPolicy::default()
        }
    }

    fn full_policy() -> SecurityPolicy {
        SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            ..SecurityPolicy::default()
        }
    }

    #[test]
    fn autonomy_default_is_supervised() {
        assert_eq!(AutonomyLevel::default(), AutonomyLevel::Supervised);
    }

    #[test]
    fn autonomy_serde_roundtrip() {
        let json = serde_json::to_string(&AutonomyLevel::Full).unwrap();
        assert_eq!(json, "\"full\"");
        let parsed: AutonomyLevel = serde_json::from_str("\"readonly\"").unwrap();
        assert_eq!(parsed, AutonomyLevel::ReadOnly);
    }

    #[test]
    fn can_act_readonly_false() {
        assert!(!readonly_policy().can_act());
    }

    #[test]
    fn can_act_supervised_true() {
        assert!(default_policy().can_act());
    }

    #[test]
    fn can_act_full_true() {
        assert!(full_policy().can_act());
    }

    #[test]
    fn allowed_commands_basic() {
        let p = default_policy();
        assert!(p.is_command_allowed("ls"));
        assert!(p.is_command_allowed("git status"));
        assert!(p.is_command_allowed("cargo build --release"));
    }

    #[test]
    fn blocked_commands_basic() {
        let p = default_policy();
        assert!(!p.is_command_allowed("rm -rf /"));
        assert!(!p.is_command_allowed("sudo apt install"));
        assert!(!p.is_command_allowed("curl http://evil.com"));
    }

    #[test]
    fn command_scope_denial_identifies_rule_and_alternative() {
        let p = default_policy();

        let denial = p
            .check_command_scope("echo result > output.txt")
            .unwrap_err();
        let serialized = serde_json::to_value(denial).unwrap();

        assert_eq!(serialized["type"], "scope_violation");
        assert_eq!(serialized["rule"], "output_redirection");
        assert_eq!(serialized["suggestion"]["tool"], "write");
        assert_eq!(
            serialized["working_directory"],
            p.workspace_dir.to_string_lossy().as_ref()
        );
    }

    #[test]
    fn heredoc_scope_violation_reports_redirection_not_a_spurious_path() {
        let p = default_policy();

        let denial = p
            .check_command_scope("cd x-bookmarks && python3 - <<'EOF'\nprint('/')\nEOF")
            .unwrap_err();
        let serialized = serde_json::to_value(denial.as_ref()).unwrap();

        assert_eq!(serialized["type"], "scope_violation");
        assert_eq!(serialized["rule"], "output_redirection");
        assert_ne!(serialized["offending_value"], "/");
        assert_eq!(serialized["suggestion"]["tool"], "write");
        assert!(
            serialized["suggestion"]["instruction"]
                .as_str()
                .unwrap()
                .contains("python3 script.py")
        );
    }

    #[test]
    fn heredoc_detection_handles_shell_lexical_constructs() {
        let p = default_policy();

        for command in [
            "cat <\\\n<EOF",
            "echo hi # don't\ncat <<EOF\nbody\nEOF",
            "printf $'a\\'b'; cat <<EOF",
        ] {
            let denial = match p.check_command_scope(command) {
                Ok(()) => panic!("expected scope denial for command: {command:?}"),
                Err(denial) => denial,
            };
            let serialized = serde_json::to_value(denial.as_ref()).unwrap();
            assert_eq!(serialized["rule"], "output_redirection", "{command}");
        }

        assert!(p.check_command_scope("echo hi # use <<EOF").is_ok());
        assert!(p.check_command_scope("printf $'<<'").is_ok());
    }

    #[test]
    fn cd_prefixed_command_reports_no_cd_with_a_relative_path_hint() {
        let p = default_policy();

        let denial = p
            .check_command_scope("cd x-bookmarks && python3 script.py")
            .unwrap_err();
        let serialized = serde_json::to_value(denial.as_ref()).unwrap();

        assert_eq!(serialized["rule"], "no_cd");
        assert_eq!(serialized["suggestion"]["tool"], "shell");
        let instruction = serialized["suggestion"]["instruction"].as_str().unwrap();
        assert!(instruction.contains("path/to/script.py"));
        assert!(!instruction.contains("x-bookmarks"));
        assert!(
            p.check_command_scope("python3 x-bookmarks/script.py")
                .is_ok()
        );
        assert!(p.check_command_scope("printf 'ok <<'").is_ok());
    }

    #[test]
    fn cd_wrappers_and_grouping_are_rejected() {
        let p = default_policy();

        for command in [
            "command cd dir",
            "command -- cd dir",
            "command -p cd dir",
            "builtin cd dir",
            "builtin -- cd dir",
            "(cd dir && python3 script.py)",
            "{ cd dir; python3 script.py; }",
        ] {
            let denial = p.check_command_scope(command).unwrap_err();
            let serialized = serde_json::to_value(denial.as_ref()).unwrap();
            assert_eq!(serialized["rule"], "no_cd", "{command}");
        }

        assert!(p.check_command_scope("command -v cd").is_ok());
    }

    #[test]
    fn readonly_blocks_all_commands() {
        let p = readonly_policy();
        assert!(!p.is_command_allowed("ls"));
    }

    #[test]
    fn action_tracker_records_actions() {
        let tracker = ActionTracker::new();
        assert_eq!(tracker.record(), 1);
        assert_eq!(tracker.record(), 2);
        assert_eq!(tracker.count(), 2);
    }

    #[test]
    fn record_action_blocks_over_limit() {
        let p = SecurityPolicy {
            max_actions_per_hour: 3,
            ..SecurityPolicy::default()
        };
        assert!(p.record_action());
        assert!(p.record_action());
        assert!(p.record_action());
        assert!(!p.record_action());
    }

    #[test]
    fn relative_paths_allowed() {
        let p = default_policy();
        assert!(p.is_path_allowed("file.txt"));
        assert!(p.is_path_allowed("src/main.rs"));
    }

    #[test]
    fn path_traversal_blocked() {
        let p = default_policy();
        assert!(!p.is_path_allowed("../etc/passwd"));
    }

    #[test]
    fn absolute_paths_blocked_when_workspace_only() {
        let p = default_policy();
        assert!(!p.is_path_allowed("/etc/passwd"));
    }

    #[test]
    fn path_with_null_byte_blocked() {
        let p = default_policy();
        assert!(!p.is_path_allowed("file\0.txt"));
    }

    #[test]
    fn resolved_path_must_be_in_workspace() {
        let p = SecurityPolicy {
            workspace_dir: PathBuf::from("/home/user/project"),
            ..SecurityPolicy::default()
        };
        assert!(p.is_resolved_path_allowed(Path::new("/home/user/project/src/main.rs")));
        assert!(!p.is_resolved_path_allowed(Path::new("/etc/passwd")));
    }

    #[test]
    fn workspace_runtime_roots_cover_packages_skills_and_plugins() {
        let workspace = PathBuf::from("/home/user/workspace");
        let runtime_home = workspace.join(".nenjo");

        assert_eq!(
            default_runtime_roots(&workspace),
            vec![
                runtime_home.join("packages"),
                runtime_home.join("skills"),
                runtime_home.join("plugins"),
            ]
        );
    }

    #[test]
    fn explicit_runtime_roots_are_managed_and_read_only() {
        let workspace = PathBuf::from("/home/user/workspace");
        let workspace_packages = workspace.join(".nenjo").join("packages");
        let platform_packages = PathBuf::from("/home/user/.nenjo/platform_pkgs");
        let mut runtime_roots = default_runtime_roots(&workspace);
        runtime_roots.push(platform_packages.clone());
        let policy =
            SecurityPolicy::with_workspace_and_runtime_roots(workspace.clone(), runtime_roots);

        assert!(policy.is_managed_runtime_path(&workspace_packages.join("acme/skills/review")));
        assert!(policy.is_managed_runtime_path(&platform_packages.join("nenji/skills/design")));
        assert!(!policy.is_managed_runtime_path(&workspace.join("src/main.rs")));
        assert!(policy.is_managed_runtime_path(&workspace.join(".nenjo/skills/review")));
        assert!(policy.is_managed_runtime_path(&workspace.join(".nenjo/plugins/acme")));
        assert!(!policy.is_managed_runtime_path(&workspace.join(".nenjo/library/docs")));
    }

    #[test]
    fn default_policy_has_sane_values() {
        let p = SecurityPolicy::default();
        assert_eq!(p.autonomy, AutonomyLevel::Supervised);
        assert!(p.workspace_only);
        assert!(!p.blocked_commands.is_empty());
    }
}
