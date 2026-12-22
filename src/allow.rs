//! `[A]` Always Allow: what a rule covers, and the file that keeps your rules.
//!
//! The file is outside the project, where an agent working in the project can't edit it. Every
//! worktree of a project shares one.

use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use toml_edit::{value, Array, ArrayOfTables, DocumentMut, Item, Table};

use crate::config::{ConfigError, DEFAULT_CONFIG_PATH};
use crate::gate::GatedTool;
use crate::{hook, policy};

/// What one rule allows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AllowPattern {
    /// One shell command, exactly.
    ShellExact(String),
    /// Shell commands that start with these words: a program and what it is told to do.
    ShellPrefix(Vec<String>),
    /// Edits inside the project, except of protected files.
    WorkspaceEdits,
    /// Every call of a tool that neither edits nor runs commands, by its lowercase name.
    Tool(String),
}

/// A pattern, for the one agent you allowed it to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllowRule {
    /// The agent's id, lowercase.
    pub agent: String,
    pub pattern: AllowPattern,
}

impl AllowPattern {
    /// Whether this rule lets the call through.
    pub fn covers(&self, tool: &GatedTool) -> bool {
        patterns(tool).is_ok_and(|all| all.contains(self))
    }

    /// The rule in a few words, for the log.
    pub fn describe(&self, tool: &str) -> String {
        match self {
            Self::WorkspaceEdits => "edits in the project".to_string(),
            Self::Tool(_) => tool.to_string(),
            Self::ShellExact(_) | Self::ShellPrefix(_) => format!("{tool}: {}", self.scope()),
        }
    }

    /// The commands a shell rule covers, as the approval bar names them.
    pub fn scope(&self) -> String {
        match self {
            Self::ShellExact(command) => crate::sanitize::visible(command),
            Self::ShellPrefix(words) => format!("{} …", words.join(" ")),
            _ => String::new(),
        }
    }
}

/// The rules `[A]` can make from this call, in the order `[S]` goes through them: the exact
/// command, then prefixes from the widest to the narrowest. Or why it can't make one.
pub fn choices(tool: &GatedTool) -> Result<Vec<AllowPattern>, &'static str> {
    let mut all = patterns(tool)?;
    let words = tool.command.and_then(policy::plain_command);
    let whole = words.map(AllowPattern::ShellPrefix);
    // The whole command as a prefix adds little to the exact command, unless it is the only
    // prefix there is.
    if all.len() > 2 && all.last() == whole.as_ref() {
        all.pop();
    }
    Ok(all)
}

/// Every rule that covers this call.
fn patterns(tool: &GatedTool) -> Result<Vec<AllowPattern>, &'static str> {
    let name = tool.name.map(str::trim).unwrap_or_default();
    if name.is_empty() {
        return Err("it names no tool to always allow");
    }
    if tool.protected_or_outside == Some(true) {
        return Err("it is protected or outside the project");
    }
    if hook::is_shell_tool(name) {
        return shell_patterns(tool.command.unwrap_or_default().trim());
    }
    Ok(vec![if hook::is_edit_tool(name) {
        AllowPattern::WorkspaceEdits
    } else {
        AllowPattern::Tool(name.to_lowercase())
    }])
}

fn shell_patterns(command: &str) -> Result<Vec<AllowPattern>, &'static str> {
    if command.is_empty() {
        return Err("it names no command to always allow");
    }
    let words = policy::plain_command(command)
        .ok_or("the command does more than run one program, so it could hide another")?;
    let exact = AllowPattern::ShellExact(command.to_string());
    let prefixes = (2..=prefix_len(&words)).map(|n| AllowPattern::ShellPrefix(words[..n].to_vec()));
    Ok(std::iter::once(exact).chain(prefixes).collect())
}

/// How many of the first words a prefix may have, or 0 for none.
fn prefix_len(words: &[String]) -> usize {
    // `rm -rf`, `git -C` and `cargo +nightly` say no more than the program alone would.
    let says_what = words.get(1).is_some_and(|w| !w.starts_with(['-', '+']));
    if says_what {
        words.iter().take_while(|w| is_plain_word(w)).count()
    } else {
        0
    }
}

/// A word that reads the same with or without quotes.
fn is_plain_word(word: &str) -> bool {
    !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_alphanumeric() || "-_./:=@%+,".contains(c))
}

// ---------------------------------------------------------------- Claude Code

/// The rules Claude Code suggests with a request that say no more than the one you chose, and
/// last only for its session.
///
/// Its suggestion to accept every edit is never among them: Claude would then edit protected
/// files without asking.
pub fn matching_suggestions(rule: &AllowPattern, payload: &Value) -> Vec<Value> {
    payload
        .get("permission_suggestions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|s| added_rule(s).is_some_and(|r| says_no_more(rule, r)))
        .cloned()
        .collect()
}

/// The rule a suggestion allows for Claude's session, if it does only that.
fn added_rule(suggestion: &Value) -> Option<&Value> {
    let only_adds = [
        ("destination", "session"),
        ("type", "addRules"),
        ("behavior", "allow"),
    ];
    let rules = suggestion["rules"].as_array()?;
    (rules.len() == 1 && only_adds.iter().all(|(key, v)| suggestion[key] == *v)).then(|| &rules[0])
}

fn says_no_more(rule: &AllowPattern, claudes: &Value) -> bool {
    let tool = claudes["toolName"].as_str().unwrap_or_default();
    let command = claudes["ruleContent"].as_str().filter(|_| tool == "Bash");
    match rule {
        AllowPattern::ShellExact(yours) => is_exact_rule(command, yours),
        AllowPattern::ShellPrefix(words) => is_prefix_rule(command, words),
        AllowPattern::Tool(name) => is_tool_rule(claudes, tool, name),
        AllowPattern::WorkspaceEdits => false,
    }
}

fn is_tool_rule(claudes: &Value, tool: &str, name: &str) -> bool {
    tool.to_lowercase() == name && claudes["ruleContent"].is_null()
}

/// Claude reads a `*` as a wildcard.
fn is_exact_rule(content: Option<&str>, command: &str) -> bool {
    content == Some(command) && !command.contains('*')
}

/// Claude writes a prefix as `cargo test *` or `cargo test:*`.
fn is_prefix_rule(content: Option<&str>, words: &[String]) -> bool {
    let rest = content.and_then(|c| c.strip_prefix(&words.join(" ")));
    matches!(rest, Some(" *" | ":*"))
}

// ---------------------------------------------------------------- the file

/// The rules saved for one project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllowFile {
    path: PathBuf,
    /// The project's main checkout, also written in the file: a file is used only for it.
    project: PathBuf,
}

/// The folder all projects' rules are under: `$HAKONIWA_STATE_DIR`, or `hakoniwa` in
/// `$XDG_STATE_HOME` or `~/.local/state`.
pub fn state_dir(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let folder = |name| var(name).map(PathBuf::from).filter(|p| p.is_absolute());
    folder("HAKONIWA_STATE_DIR")
        .or_else(|| folder("XDG_STATE_HOME").map(|d| d.join("hakoniwa")))
        .or_else(|| folder("HOME").map(|d| d.join(".local/state/hakoniwa")))
}

impl AllowFile {
    /// The file for the project of `--config`, else of the nearest `hakoniwa.toml` up from
    /// `cwd`, else of `cwd`.
    pub fn find(state_dir: &Path, config: Option<&Path>, cwd: &Path) -> Option<Self> {
        let start = match config {
            Some(file) => parent_folder(file)?,
            None => configured_folder(&fs::canonicalize(cwd).ok()?),
        };
        let project = main_project(&start);
        let path = state_dir.join(project_id(&project)).join("allow.toml");
        Some(Self { path, project })
    }

    /// The file for a Hakoniwa started here.
    pub fn from_env(config: Option<&Path>) -> Option<Self> {
        let state = state_dir(|name| std::env::var_os(name))?;
        Self::find(&state, config, &std::env::current_dir().ok()?)
    }

    /// Whether `folder` is in this project or one of its worktrees.
    pub fn is_for(&self, folder: &Path) -> bool {
        fs::canonicalize(folder)
            .is_ok_and(|f| f.starts_with(&self.project) || main_project(&f) == self.project)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The saved rules; none if there is no file. An entry it can't read is skipped, so it
    /// asks.
    pub fn load(&self) -> Result<Vec<AllowRule>, ConfigError> {
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(self.error("can't read", e)),
        };
        self.parse(&text)
    }

    fn parse(&self, text: &str) -> Result<Vec<AllowRule>, ConfigError> {
        let doc: DocumentMut = text.parse().map_err(|e| self.error("can't read", e))?;
        if doc.get("project").and_then(Item::as_str) != Some(&self.project.to_string_lossy()) {
            return Err(ConfigError::new(format!(
                "{} isn't for {}",
                self.path.display(),
                self.project.display()
            )));
        }
        let entries = doc.get("allow").and_then(Item::as_array_of_tables);
        Ok(entries
            .into_iter()
            .flatten()
            .filter_map(parse_rule)
            .collect())
    }

    /// Adds `rule` to the file. It is read again first: another Hakoniwa may have added some.
    pub fn add(&self, rule: &AllowRule) -> Result<(), ConfigError> {
        let mut rules = self.load()?;
        if rules.contains(rule) {
            return Ok(());
        }
        rules.push(rule.clone());
        let mut doc = DocumentMut::new();
        doc["project"] = value(self.project.to_string_lossy().as_ref());
        let entries: ArrayOfTables = rules.iter().map(rule_table).collect();
        doc["allow"] = Item::ArrayOfTables(entries);
        let text = format!(
            "# What [A] Always Allow in Hakoniwa lets through. Delete an entry, or this file,\n\
             # and restart Hakoniwa to be asked again.\n{doc}"
        );
        write_private(&self.path, &text).map_err(|e| self.error("can't write", e))
    }

    fn error(&self, what: &str, e: impl std::error::Error + Send + Sync + 'static) -> ConfigError {
        ConfigError::with_cause(format!("{what} {}", self.path.display()), e)
    }
}

fn parent_folder(file: &Path) -> Option<PathBuf> {
    let file = fs::canonicalize(file).ok()?;
    file.parent().map(Path::to_path_buf)
}

/// The nearest folder with a `hakoniwa.toml`, from `cwd` up; `cwd` if there is none.
fn configured_folder(cwd: &Path) -> PathBuf {
    cwd.ancestors()
        .find(|d| d.join(DEFAULT_CONFIG_PATH).is_file())
        .unwrap_or(cwd)
        .to_path_buf()
}

/// The main checkout of the project that the folder `start` belongs to.
fn main_project(start: &Path) -> PathBuf {
    let home = std::env::var_os("HOME").and_then(|h| fs::canonicalize(h).ok());
    let checkout = policy::project_root(start, home.as_deref());
    crate::gate::main_checkout(&checkout).unwrap_or(checkout)
}

/// The folder name for a project: its own name, for you, and a hash of its path.
fn project_id(project: &Path) -> String {
    let name = project.file_name().unwrap_or_default().to_string_lossy();
    let name: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(40)
        .collect();
    // FNV-1a: the same in every build, unlike the standard library's hasher.
    let hash = project
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
        });
    format!("{name}-{hash:016x}")
}

fn rule_table(rule: &AllowRule) -> Table {
    let mut t = Table::new();
    t["agent"] = value(&rule.agent);
    match &rule.pattern {
        AllowPattern::ShellExact(command) => t["command"] = value(command),
        AllowPattern::ShellPrefix(words) => {
            t["command_prefix"] = value(words.iter().collect::<Array>());
        }
        AllowPattern::WorkspaceEdits => t["edits"] = value(true),
        AllowPattern::Tool(name) => t["tool"] = value(name),
    }
    t
}

fn parse_rule(t: &Table) -> Option<AllowRule> {
    let text = |key| t.get(key).and_then(Item::as_str).map(str::to_string);
    let edits = t.get("edits").and_then(Item::as_bool) == Some(true);
    let pattern = text("command")
        .map(AllowPattern::ShellExact)
        .or_else(|| parse_prefix(t).map(AllowPattern::ShellPrefix))
        .or_else(|| text("tool").map(|t| AllowPattern::Tool(t.to_lowercase())))
        .or_else(|| edits.then_some(AllowPattern::WorkspaceEdits))?;
    Some(AllowRule {
        agent: text("agent")?.to_ascii_lowercase(),
        pattern,
    })
}

fn parse_prefix(t: &Table) -> Option<Vec<String>> {
    t.get("command_prefix")?
        .as_array()?
        .iter()
        .map(|w| w.as_str().map(str::to_string))
        .collect()
}

/// Writes a file only you can read or change, whole or not at all.
fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    let mut dir = fs::DirBuilder::new();
    let mut open = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        dir.mode(0o700);
        open.mode(0o600);
    }
    dir.recursive(true)
        .create(path.parent().unwrap_or(Path::new(".")))?;
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let _ = fs::remove_file(&tmp);
    open.write(true)
        .create_new(true)
        .open(&tmp)?
        .write_all(text.as_bytes())?;
    fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn shell(command: &str) -> GatedTool<'_> {
        GatedTool {
            name: Some("Bash"),
            command: Some(command),
            protected_or_outside: None,
        }
    }

    fn tool(name: &str) -> GatedTool<'_> {
        GatedTool {
            name: Some(name),
            ..GatedTool::default()
        }
    }

    fn prefix(words: &str) -> AllowPattern {
        AllowPattern::ShellPrefix(words.split(' ').map(String::from).collect())
    }

    fn exact(command: &str) -> AllowPattern {
        AllowPattern::ShellExact(command.to_string())
    }

    #[test]
    fn a_shell_rule_is_the_exact_command_or_a_prefix_of_two_words_or_more() {
        assert_eq!(
            choices(&shell(" cargo test -p core --release ")).unwrap(),
            [
                exact("cargo test -p core --release"),
                prefix("cargo test"),
                prefix("cargo test -p"),
                prefix("cargo test -p core"),
            ]
        );
        assert_eq!(
            choices(&shell("cargo test")).unwrap(),
            [exact("cargo test"), prefix("cargo test")]
        );
        assert_eq!(
            choices(&shell("CI=1 git commit -m 'fix it'")).unwrap(),
            [
                exact("CI=1 git commit -m 'fix it'"),
                prefix("git commit"),
                prefix("git commit -m")
            ]
        );
        // Prefixes that would say no more than the program's name.
        for only_exact in [
            "make",
            "rm -rf build",
            "git -C sub status",
            "cargo +nightly test",
        ] {
            assert_eq!(
                choices(&shell(only_exact)).unwrap(),
                [exact(only_exact)],
                "{only_exact}"
            );
        }
    }

    #[test]
    fn a_prefix_covers_whole_words_only() {
        let rule = prefix("cargo test");
        for ok in ["cargo test", "cargo test --doc", "CI=1 cargo  test -p cli"] {
            assert!(rule.covers(&shell(ok)), "{ok}");
        }
        for no in [
            "cargo testx",
            "cargo",
            "cargo fmt",
            "xcargo test",
            "./cargo test",
        ] {
            assert!(!rule.covers(&shell(no)), "{no}");
        }
        // Written into the file by hand: too wide, so they cover nothing.
        for wide in ["cargo", "rm -rf", "sudo cargo"] {
            for command in ["cargo test", "rm -rf /", "sudo cargo test"] {
                assert!(!prefix(wide).covers(&shell(command)), "{wide}: {command}");
            }
        }
    }

    #[test]
    fn a_command_that_could_hide_another_is_never_covered() {
        for command in [
            "cargo test && rm -rf /",
            "cargo test || rm x",
            "cargo test; rm x",
            "cargo test | sh",
            "cargo test & rm x",
            "cargo test $(rm x)",
            "cargo test `rm x`",
            "cargo test <(rm x)",
            "cargo test > .env",
            "cargo test < x",
            "cargo test\nrm x",
            "cargo test\rrm x",
            "cargo test {a,b}",
            "cargo test $X",
            "cargo test *",
            "PATH=/tmp cargo test",
            "LD_PRELOAD=x.so cargo test",
            "GIT_SSH_COMMAND=x cargo test",
            "sudo cargo test",
            "/usr/bin/env cargo test",
            "timeout 5 cargo test",
            "xargs cargo test",
            "bash -c 'cargo test'",
            "python3.12 cargo test",
            "SUDO cargo test",
            "eval cargo test",
        ] {
            assert!(choices(&shell(command)).is_err(), "{command}");
            for rule in [exact(command), prefix("cargo test")] {
                assert!(!rule.covers(&shell(command)), "{command}");
            }
        }
    }

    #[test]
    fn an_edit_rule_covers_every_edit_tool_but_no_protected_file() {
        let rule = AllowPattern::WorkspaceEdits;
        assert_eq!(choices(&tool("Edit")).unwrap(), std::slice::from_ref(&rule));
        for edit in ["Edit", "Write", "MultiEdit", "write_file", "apply_patch"] {
            assert!(rule.covers(&tool(edit)), "{edit}");
            let protected = GatedTool {
                protected_or_outside: Some(true),
                ..tool(edit)
            };
            assert!(!rule.covers(&protected), "{edit}");
            assert!(choices(&protected).is_err());
        }
        assert!(!rule.covers(&shell("rm x")) && !rule.covers(&tool("WebFetch")));

        let fetch = AllowPattern::Tool("webfetch".into());
        assert_eq!(
            choices(&tool("WebFetch")).unwrap(),
            std::slice::from_ref(&fetch)
        );
        assert!(fetch.covers(&tool("webfetch")) && !fetch.covers(&tool("WebSearch")));
        // By hand: a tool rule can't stand in for a shell or edit rule.
        assert!(!AllowPattern::Tool("bash".into()).covers(&shell("ls")));
        assert!(!AllowPattern::Tool("edit".into()).covers(&tool("Edit")));
    }

    #[test]
    fn claude_is_told_only_a_session_rule_no_wider_than_yours() {
        let add = |destination: &str, tool: &str, content: Value| {
            json!({ "type": "addRules", "behavior": "allow", "destination": destination,
                    "rules": [{ "toolName": tool, "ruleContent": content }] })
        };
        let told = |rule: &AllowPattern, suggestion: &Value| {
            !matching_suggestions(rule, &json!({ "permission_suggestions": [suggestion] }))
                .is_empty()
        };
        let test = prefix("cargo test");
        for content in ["cargo test *", "cargo test:*"] {
            assert!(told(&test, &add("session", "Bash", json!(content))));
        }
        let one = exact("cargo test --lib");
        assert!(told(
            &one,
            &add("session", "Bash", json!("cargo test --lib"))
        ));
        for wide in ["cargo:*", "cargo *", "cargo test:*", "*", "cargo test*"] {
            assert!(!told(&one, &add("session", "Bash", json!(wide))), "{wide}");
        }
        assert!(!told(&test, &add("session", "Bash", json!("cargo:*"))));
        assert!(!told(&test, &add("session", "Bash", json!("cargo test*"))));
        assert!(!told(&test, &add("session", "Bash", Value::Null)));
        for elsewhere in ["localSettings", "projectSettings", "userSettings", ""] {
            let s = add(elsewhere, "Bash", json!("cargo test:*"));
            assert!(!told(&test, &s), "{elsewhere}");
        }
        // Claude reads a `*` in an exact rule as a wildcard.
        let glob = exact("rg 'a*'");
        assert!(!told(&glob, &add("session", "Bash", json!("rg 'a*'"))));

        let mut two = add("session", "Bash", json!("cargo test:*"));
        two["rules"] = json!([two["rules"][0], { "toolName": "Bash" }]);
        assert!(!told(&test, &two), "a second rule comes along");
        let mut deny = add("session", "Bash", json!("cargo test:*"));
        deny["behavior"] = json!("deny");
        assert!(!told(&test, &deny));

        let fetch = AllowPattern::Tool("webfetch".into());
        assert!(told(&fetch, &add("session", "WebFetch", Value::Null)));
        assert!(!told(&fetch, &add("session", "WebSearch", Value::Null)));
        // In that mode Claude would edit `.env` without asking.
        let mode = json!({ "type": "setMode", "mode": "acceptEdits", "destination": "session" });
        assert!(!told(&AllowPattern::WorkspaceEdits, &mode));
    }

    /// A fresh folder, by its real path.
    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("hakoniwa-allow-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(dir).unwrap()
    }

    #[test]
    fn rules_are_saved_outside_the_project_for_you_alone() {
        let dir = temp_dir("save");
        let (state, repo) = (dir.join("state"), dir.join("repo"));
        fs::create_dir_all(repo.join(".git")).unwrap();
        let file = AllowFile::find(&state, None, &repo).unwrap();
        assert!(file.path().starts_with(&state));
        assert_eq!(file.load().unwrap(), []);

        let rule = |agent: &str, pattern| AllowRule {
            agent: agent.into(),
            pattern,
        };
        let rules = [
            rule("mina", exact("rg \"a b\" src")),
            rule("mina", prefix("cargo test")),
            rule("ren", AllowPattern::WorkspaceEdits),
            rule("ren", AllowPattern::Tool("webfetch".into())),
        ];
        for r in &rules {
            file.add(r).unwrap();
            file.add(r).unwrap();
        }
        assert_eq!(file.load().unwrap(), rules);
        let left = fs::read_dir(file.path().parent().unwrap()).unwrap().count();
        assert_eq!(left, 1, "no temporary file stays");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(file.path()), 0o600);
            assert_eq!(mode(file.path().parent().unwrap()), 0o700);
        }

        // Entries that say nothing are skipped; a file for another project isn't used, and
        // one that can't be read isn't written over.
        let text = fs::read_to_string(file.path()).unwrap();
        let odd = format!("{text}\n[[allow]]\nagent = \"ren\"\n\n[[allow]]\ntool = \"x\"\n");
        fs::write(file.path(), odd).unwrap();
        assert_eq!(file.load().unwrap().len(), 4);
        for bad in [text.replace("/repo", "/other"), "oops".to_string()] {
            fs::write(file.path(), &bad).unwrap();
            assert!(file.load().is_err() && file.add(&rules[0]).is_err());
            assert_eq!(fs::read_to_string(file.path()).unwrap(), bad);
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_state_folder_comes_from_the_environment() {
        let with = |vars: &[(&str, &str)]| {
            state_dir(|name| {
                let found = vars.iter().find(|(n, _)| *n == name);
                found.map(|(_, v)| OsString::from(v))
            })
        };
        let home = ("HOME", "/home/me");
        assert_eq!(
            with(&[home]).unwrap(),
            Path::new("/home/me/.local/state/hakoniwa")
        );
        let xdg = ("XDG_STATE_HOME", "/xdg");
        assert_eq!(with(&[home, xdg]).unwrap(), Path::new("/xdg/hakoniwa"));
        let own = ("HAKONIWA_STATE_DIR", "/own");
        assert_eq!(with(&[home, xdg, own]).unwrap(), Path::new("/own"));
        // A relative folder would be inside the project.
        let relative = ("XDG_STATE_HOME", "state");
        assert_eq!(with(&[home, relative]), with(&[home]));
        assert_eq!(with(&[]), None);

        let mut start = AllowFile::from_env(None).unwrap();
        start.path = PathBuf::new();
        let here = fs::canonicalize(env!("CARGO_MANIFEST_DIR")).unwrap();
        assert_eq!(start.project, main_project(&here));
    }

    #[test]
    fn worktrees_share_the_main_checkouts_rules() {
        let dir = temp_dir("worktrees");
        let (state, repo) = (dir.join("state"), dir.join("repo"));
        let wt = repo.join(".worktrees/team");
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(repo.join("hakoniwa.toml"), "").unwrap();
        let git = |args: &[&str]| {
            let ran = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(ran.status.success(), "{args:?}: {ran:?}");
        };
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-qm", "x"]);
        git(&["worktree", "add", "-q", ".worktrees/team"]);
        assert!(wt.join("hakoniwa.toml").is_file());

        let find =
            |config: Option<&Path>, cwd: &Path| AllowFile::find(&state, config, cwd).unwrap();
        let main = find(None, &repo);
        assert_eq!(find(None, &repo.join("src")), main);
        assert_eq!(find(None, &wt), main);
        assert_eq!(find(Some(&wt.join("hakoniwa.toml")), &dir), main);
        assert_eq!(find(Some(&repo.join("hakoniwa.toml")), &dir), main);

        // A folder that only claims to be a worktree of the repository gets none of its rules.
        let fake = dir.join("fake");
        fs::create_dir_all(fake.join("git")).unwrap();
        fs::write(fake.join(".git"), "gitdir: git\n").unwrap();
        fs::write(
            fake.join("git/commondir"),
            repo.join(".git").to_str().unwrap(),
        )
        .unwrap();
        fs::write(fake.join("git/gitdir"), fake.join(".git").to_str().unwrap()).unwrap();
        assert_ne!(find(None, &fake).path(), main.path());
        let real = repo.join(".git/worktrees/team");
        fs::write(fake.join(".git"), format!("gitdir: {}\n", real.display())).unwrap();
        assert_ne!(find(None, &fake).path(), main.path());
        #[cfg(unix)]
        for theirs in [wt.join(".git"), real, repo.join(".git")] {
            fs::remove_file(fake.join(".git")).unwrap();
            std::os::unix::fs::symlink(&theirs, fake.join(".git")).unwrap();
            assert_ne!(find(None, &fake).path(), main.path(), "{theirs:?}");
        }

        for (folder, ours) in [(&repo, true), (&wt, true), (&fake, false), (&dir, false)] {
            assert_eq!(main.is_for(folder), ours, "{folder:?}");
        }
        assert!(!main.is_for(&dir.join("gone")));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_rule_written_by_hand_may_use_capitals() {
        let rule =
            |text: &str| parse_rule(text.parse::<DocumentMut>().unwrap().as_table()).unwrap();
        let fetch = rule("agent = \"Mina\"\ntool = \"WebFetch\"");
        assert_eq!(fetch.agent, "mina");
        assert_eq!(fetch.pattern, AllowPattern::Tool("webfetch".into()));
    }
}
