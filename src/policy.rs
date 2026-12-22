//! What the gate may let through without asking: edits inside the workspace, and shell
//! commands that only read. Anything this can't prove harmless is [`PolicyDecision::Ask`].

use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use crate::config::GateEditPolicy;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyDecision {
    Allow,
    Ask,
}

impl PolicyDecision {
    fn allow_if(ok: bool) -> Self {
        if ok {
            Self::Allow
        } else {
            Self::Ask
        }
    }
}

// ---------------------------------------------------------------- edits

/// Files and folders that decide what agents may do, or hold secrets. Compared without case,
/// as macOS and Windows open `.GIT/config` as `.git/config`.
const PROTECTED: [&str; 16] = [
    "hakoniwa.toml",
    ".git",
    ".env",
    ".hakoniwa",
    ".agents",
    ".claude",
    ".gemini",
    ".codex",
    ".opencode",
    ".vscode",
    "hooks.json",
    "mcp_config.json",
    // rustup runs the toolchain these name, also for the `cargo --version` let through below.
    "rust-toolchain",
    "rust-toolchain.toml",
    // Its `config.toml` names programs cargo runs, such as `rustc-wrapper`.
    ".cargo",
    // Your Always Allow rules, for a session in the home folder.
    "allow.toml",
];

/// Whether any part of `path` is protected, the folders above the workspace included: a
/// workspace that is itself inside `.git` or `.claude` has nothing safe to edit.
fn is_protected(path: &Path) -> bool {
    path.components().any(|c| {
        let name = c.as_os_str().to_string_lossy().to_lowercase();
        PROTECTED.contains(&name.as_str()) || name.starts_with(".env.")
    })
}

/// `path` made absolute against `cwd`, with `.` and `..` worked out on the text alone.
/// `None` for a relative path without an absolute `cwd`, or a `..` above the top.
fn lexical(path: &Path, cwd: Option<&Path>) -> Option<PathBuf> {
    absolute(path, cwd)?
        .components()
        .try_fold(PathBuf::new(), |mut out, part| match part {
            Component::CurDir => Some(out),
            Component::ParentDir => out.pop().then_some(out),
            other => {
                out.push(other);
                Some(out)
            }
        })
}

fn absolute(path: &Path, cwd: Option<&Path>) -> Option<PathBuf> {
    if path.is_absolute() {
        return Some(path.to_path_buf());
    }
    cwd.filter(|c| c.is_absolute()).map(|c| c.join(path))
}

/// Where a write to `path` would really land, following symlinks. The file, and folders above
/// it, need not exist yet. `None` when that can't be told, such as a symlink to nowhere:
/// writing through it creates its target.
fn resolve_with_ancestors(path: &Path, cwd: Option<&Path>) -> Option<PathBuf> {
    let full = absolute(path, cwd)?;
    let there = full.ancestors().find(|p| !is_missing(p))?;
    let rest = full.strip_prefix(there).ok()?;
    // A `..` below a folder that doesn't exist leads nowhere yet.
    let plain = rest.components().all(|c| matches!(c, Component::Normal(_)));
    let real = fs::canonicalize(there).ok().filter(|_| plain)?;
    Some(real.join(rest))
}

/// Whether nothing is at `path`. A symlink to nowhere is something.
fn is_missing(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err_and(|e| e.kind() == ErrorKind::NotFound)
}

/// Whether `path` is below `root`, by whole parts: `/repo2` isn't in `/repo`. Nothing counts
/// as inside a filesystem's top folder.
fn inside(path: &Path, root: &Path) -> bool {
    root.is_absolute() && root.parent().is_some() && path != root && path.starts_with(root)
}

/// Whether an edit of `path` can skip the gate: `[permissions] edits` is `"allow"`, and the
/// file is inside one of the `workspace_roots` and not protected, both as written and once
/// symlinks are followed.
pub fn decide_edit(
    path: &Path,
    cwd: Option<&Path>,
    workspace_roots: &[PathBuf],
    edits: GateEditPolicy,
) -> PolicyDecision {
    if edits != GateEditPolicy::Allow {
        return PolicyDecision::Ask;
    }
    PolicyDecision::allow_if(plain_workspace_file(path, cwd, workspace_roots))
}

/// Whether `path` is a file of the workspace that isn't protected.
fn plain_workspace_file(path: &Path, cwd: Option<&Path>, workspace_roots: &[PathBuf]) -> bool {
    // A tool may read `~` as the home folder.
    if path.to_string_lossy().starts_with('~') {
        return false;
    }
    let places = lexical(path, cwd).zip(resolve_with_ancestors(path, cwd));
    places.is_some_and(|(written, real)| {
        !is_protected(&written)
            && !is_protected(&real)
            && workspace_roots
                .iter()
                .any(|root| holds_edit(root, &written, &real))
    })
}

/// Whether a file is inside the workspace `root`, both as `written` and where it `real`ly is.
fn holds_edit(root: &Path, written: &Path, real: &Path) -> bool {
    let roots = lexical(root, None).zip(fs::canonicalize(root).ok());
    roots.is_some_and(|(root, real_root)| {
        (inside(written, &root) || inside(written, &real_root)) && inside(real, &real_root)
    })
}

/// The project a session in `cwd` works on: the nearest folder up from it with a `.git`, else
/// `cwd` itself. A home folder kept in git isn't a project: that would make every file in it
/// part of the workspace.
pub fn project_root(cwd: &Path, home: Option<&Path>) -> PathBuf {
    // The two may spell the same folder differently, through a symlink.
    let real = |dir: &Path| fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let home = home.map(real);
    cwd.ancestors()
        .find(|dir| dir.join(".git").exists())
        .filter(|dir| Some(real(dir)) != home)
        .unwrap_or(cwd)
        .to_path_buf()
}

// ---------------------------------------------------------------- shell

/// Whether git, run in `dir`, uses the settings of a checkout in the workspace. A folder with a
/// `HEAD` of its own can be a repository without a `.git`: its `config` is an ordinary file
/// that can name programs for git to run, so nothing run there counts as only reading.
pub fn runs_in_checkout(dir: &Path, cwd: Option<&Path>, workspace_roots: &[PathBuf]) -> bool {
    let real = absolute(dir, cwd).and_then(|d| fs::canonicalize(d).ok());
    // A checkout further up isn't the workspace's: a home folder kept in git, say.
    let in_workspace = |at: &&Path| workspace_roots.iter().any(|root| holds_folder(root, at));
    real.is_some_and(|real| {
        let mut folders = real.ancestors().take_while(in_workspace);
        folders.find_map(checkout_at) == Some(true)
    })
}

/// Whether `dir` is one of the `workspace_roots` or inside one.
pub fn in_workspace(dir: &Path, cwd: Option<&Path>, workspace_roots: &[PathBuf]) -> bool {
    let real = absolute(dir, cwd).and_then(|d| fs::canonicalize(d).ok());
    real.is_some_and(|real| workspace_roots.iter().any(|root| holds_folder(root, &real)))
}

/// Whether the folder at `real` is the workspace `root` or inside it.
fn holds_folder(root: &Path, real: &Path) -> bool {
    root.is_absolute() && fs::canonicalize(root).is_ok_and(|r| r == real || inside(real, &r))
}

/// Whether git, looking for a repository, stops at a checkout in this folder (`true`), at
/// something that may be a bare one (`false`), or goes on to the folder above (`None`).
fn checkout_at(dir: &Path) -> Option<bool> {
    let git = dir.join(".git");
    if git.is_file() || git.join("HEAD").exists() {
        return Some(true);
    }
    fs::symlink_metadata(dir.join("HEAD")).ok().map(|_| false)
}

/// Whether every part of `command` only reads. Parts are joined with `&&`, `||`, `;` or `|`.
pub fn decide_shell_readonly(command: &str) -> PolicyDecision {
    PolicyDecision::allow_if(
        split_commands(command).is_some_and(|parts| parts.iter().all(|p| reads_only(p))),
    )
}

/// One word of a command, with its quotes taken off.
#[derive(Debug, Default)]
struct Word {
    text: String,
    /// A quote came before any `=`: the shell takes `"CI=1"` as a program's name, not as a
    /// variable.
    quoted_name: bool,
}

/// Programs that run what their arguments say.
const WRAPPERS: [&str; 47] = [
    "sudo",
    "doas",
    "su",
    "env",
    "eval",
    "exec",
    "command",
    "builtin",
    "source",
    ".",
    "noglob",
    "nocorrect",
    "coproc",
    "xargs",
    "parallel",
    "watch",
    "timeout",
    "gtimeout",
    "nohup",
    "nice",
    "ionice",
    "time",
    "stdbuf",
    "setsid",
    "script",
    "strace",
    "chroot",
    "unshare",
    "flock",
    "busybox",
    "sh",
    "bash",
    "zsh",
    "fish",
    "dash",
    "ksh",
    "csh",
    "tcsh",
    "pwsh",
    "powershell",
    "cmd",
    "python",
    "node",
    "perl",
    "ruby",
    "php",
    "osascript",
];

/// The words of a command that runs one program and nothing else, without harmless variables
/// in front. `None` for one that joins commands, redirects, expands something, sets another
/// variable, or runs a program that runs others.
pub fn plain_command(command: &str) -> Option<Vec<String>> {
    let mut parts = split_commands(command)?;
    let words: Vec<String> = parts
        .pop()?
        .into_iter()
        .skip_while(is_harmless_assignment)
        .map(|w| w.text)
        .collect();
    let alone = parts.is_empty() && !is_wrapper(words.first()?);
    alone.then_some(words)
}

/// Whether `program`, by its name without a folder or version, is one of [`WRAPPERS`], or
/// isn't a program but a variable.
fn is_wrapper(program: &str) -> bool {
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let name = name.to_lowercase();
    let unversioned = name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    program.contains('=') || WRAPPERS.contains(&name.as_str()) || WRAPPERS.contains(&unversioned)
}

/// `command` as the words of each of its parts, with quotes taken off. `None` for an empty
/// part, an open quote, and anything whose effect the text alone doesn't show.
fn split_commands(command: &str) -> Option<Vec<Vec<Word>>> {
    if command.chars().any(is_untraceable) {
        return None;
    }
    let mut split = Splitter::default();
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        split.take(c, &mut chars)?;
    }
    split.end_part()?;
    Some(split.parts)
}

/// Characters refused in quotes too: they never appear in the commands let through. `$` and
/// `\` are among them because `git log $X` can hold any option.
fn is_untraceable(c: char) -> bool {
    "$`\\<>(){}".contains(c) || (c != '\t' && c.is_control())
}

type Chars<'a> = std::iter::Peekable<std::str::Chars<'a>>;

/// Takes a command apart, one character at a time. Each step gives `None` to refuse it.
#[derive(Default)]
struct Splitter {
    parts: Vec<Vec<Word>>,
    words: Vec<Word>,
    word: Option<Word>,
}

impl Splitter {
    fn take(&mut self, c: char, rest: &mut Chars) -> Option<()> {
        match c {
            '\'' | '"' => self.quoted(c, rest),
            '&' | '|' | ';' => {
                is_separator(c, rest).then_some(())?;
                self.end_part()
            }
            _ => self.unquoted(c),
        }
    }

    /// The text up to the closing `quote`.
    fn quoted(&mut self, quote: char, rest: &mut Chars) -> Option<()> {
        let word = self.word.get_or_insert_default();
        word.quoted_name |= !word.text.contains('=');
        loop {
            match rest.next()? {
                c if c == quote => return Some(()),
                c => word.text.push(c),
            }
        }
    }

    fn unquoted(&mut self, c: char) -> Option<()> {
        // The shell would put file names here, and a file can be named `--output=x`.
        let expands = "*?[".contains(c);
        // The shell would drop the rest as a comment.
        let comments = c == '#' && self.word.is_none();
        if expands || comments {
            return None;
        }
        if " \t".contains(c) {
            self.words.extend(self.word.take());
        } else {
            self.word.get_or_insert_default().text.push(c);
        }
        Some(())
    }

    fn end_part(&mut self) -> Option<()> {
        self.words.extend(self.word.take());
        let words = std::mem::take(&mut self.words);
        (!words.is_empty()).then(|| self.parts.push(words))
    }
}

/// Whether `c`, with a second one if that follows, joins two commands: `&&`, `||`, `|` or `;`.
/// `&` alone runs in the background, and `;;` isn't a separator.
fn is_separator(c: char, rest: &mut Chars) -> bool {
    let doubled = rest.next_if_eq(&c).is_some();
    c == '|' || doubled == (c == '&')
}

/// Variables that can't change what a command runs or writes. Others make the command ask:
/// `GIT_PAGER` names a program, and `GIT_TRACE` a file to write.
const HARMLESS_VARS: [&str; 7] = [
    "RUST_LOG",
    "RUST_BACKTRACE",
    "NO_COLOR",
    "CLICOLOR",
    "CI",
    "LANG",
    "LC_ALL",
];

fn is_harmless_assignment(word: &Word) -> bool {
    !word.quoted_name
        && word
            .text
            .split_once('=')
            .is_some_and(|(name, value)| HARMLESS_VARS.contains(&name) && !value.contains('/'))
}

fn reads_only(words: &[Word]) -> bool {
    let command: Vec<&str> = words
        .iter()
        .skip_while(|w| is_harmless_assignment(w))
        .map(|w| w.text.as_str())
        .collect();
    match command.as_slice() {
        ["git", "--no-pager", sub, args @ ..] | ["git", sub, args @ ..] => {
            git_reads_only(sub, args)
        }
        ["uname", flags @ ..] => flags.iter().all(|f| ["-a", "-s", "-m", "-r"].contains(f)),
        other => [
            &["pwd"][..],
            &["cargo", "--version"],
            &["rustc", "--version"],
        ]
        .contains(&other),
    }
}

/// A git subcommand with the options that only read. An option not listed asks: `--output`
/// writes a file, `--ext-diff` runs a program, and `git branch -D` deletes a branch.
struct GitRead {
    name: &'static str,
    flags: &'static [&'static str],
    /// Options that carry a number.
    numbered: &'static [&'static str],
    /// Whether it may name revisions, and paths inside the folder it runs in.
    takes_args: bool,
}

const GIT_READS: [GitRead; 7] = [
    GitRead {
        name: "status",
        flags: &[
            "--short",
            "-s",
            "--branch",
            "-b",
            "--porcelain",
            "--porcelain=v1",
            "--porcelain=v2",
            "--long",
            "-u",
            "-uno",
            "-unormal",
            "-uall",
            "--untracked-files",
            "--untracked-files=no",
            "--untracked-files=normal",
            "--untracked-files=all",
            "--ignored",
        ],
        numbered: &[],
        takes_args: true,
    },
    GitRead {
        name: "branch",
        flags: &["--list", "--show-current"],
        numbered: &[],
        takes_args: false,
    },
    GitRead {
        name: "diff",
        flags: &[
            "--stat",
            "--numstat",
            "--shortstat",
            "--name-only",
            "--name-status",
            "--summary",
            "--cached",
            "--staged",
            "--no-ext-diff",
            "--no-color",
            "--color=never",
            "-w",
            "-b",
            "--ignore-all-space",
            "--ignore-space-change",
            "--check",
        ],
        numbered: &["--unified=", "-U"],
        takes_args: true,
    },
    GitRead {
        name: "log",
        flags: &[
            "--oneline",
            "--graph",
            "--decorate",
            "--stat",
            "--numstat",
            "--name-only",
            "--name-status",
            "-p",
            "--patch",
            "--no-merges",
            "--merges",
            "--first-parent",
            "--no-color",
            "--no-ext-diff",
            "-n",
            "--pretty=oneline",
            "--pretty=short",
            "--pretty=medium",
            "--pretty=full",
            "--pretty=fuller",
        ],
        numbered: &["--max-count=", "-n", "-"],
        takes_args: true,
    },
    GitRead {
        name: "show",
        flags: &[
            "--stat",
            "--numstat",
            "--name-only",
            "--name-status",
            "--no-patch",
            "-s",
            "--oneline",
            "--no-ext-diff",
            "--no-color",
        ],
        numbered: &[],
        takes_args: true,
    },
    GitRead {
        name: "rev-parse",
        flags: &[
            "--short",
            "--verify",
            "--abbrev-ref",
            "--show-toplevel",
            "--git-dir",
            "--is-inside-work-tree",
        ],
        numbered: &[],
        takes_args: true,
    },
    GitRead {
        name: "ls-files",
        flags: &[
            "--cached",
            "--others",
            "--modified",
            "--deleted",
            "--exclude-standard",
            "-c",
            "-o",
            "-m",
            "-d",
        ],
        numbered: &[],
        takes_args: true,
    },
];

impl GitRead {
    fn allows(&self, args: &[&str]) -> bool {
        let mut halves = args.splitn(2, |a| *a == "--");
        let options = halves.next().unwrap_or_default();
        let paths = halves.next();
        options.iter().all(|a| self.allows_arg(a)) && paths.is_none_or(|p| self.allows_paths(p))
    }

    fn allows_arg(&self, arg: &str) -> bool {
        if arg.starts_with('-') {
            self.flags.contains(&arg) || self.allows_number(arg)
        } else {
            self.takes_args && stays_here(arg)
        }
    }

    fn allows_number(&self, arg: &str) -> bool {
        self.numbered
            .iter()
            .filter_map(|p| arg.strip_prefix(p))
            .any(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    }

    /// What follows `--`.
    fn allows_paths(&self, paths: &[&str]) -> bool {
        self.takes_args && paths.iter().all(|p| !p.starts_with('-') && stays_here(p))
    }
}

fn git_reads_only(sub: &str, args: &[&str]) -> bool {
    GIT_READS.iter().any(|g| g.name == sub && g.allows(args))
}

/// A revision, or a path that doesn't leave the folder. `git diff` compares any two files
/// once one of them is outside the repository.
fn stays_here(arg: &str) -> bool {
    // zsh turns `=name` into that program's path.
    !arg.is_empty() && !arg.starts_with(['/', '~', '=']) && arg.split('/').all(|part| part != "..")
}

#[cfg(test)]
mod tests {
    use super::PolicyDecision::{Allow, Ask};
    use super::*;

    /// A fresh folder with a workspace `repo` in it, by its real path.
    fn workspace(name: &str) -> (PathBuf, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("hakoniwa-policy-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("repo/src")).unwrap();
        let dir = fs::canonicalize(dir).unwrap();
        let repo = dir.join("repo");
        (dir, repo)
    }

    fn edit(path: impl AsRef<Path>, repo: &Path) -> PolicyDecision {
        decide_edit(
            path.as_ref(),
            Some(repo),
            &[repo.to_path_buf()],
            GateEditPolicy::Allow,
        )
    }

    #[test]
    fn only_unprotected_files_inside_the_workspace_can_skip_the_gate() {
        let (dir, repo) = workspace("edits");
        fs::write(repo.join("src/main.rs"), "").unwrap();
        for ok in [
            "src/main.rs",
            "./src/new/deep/file.rs",
            "src/../README.md",
            ".envoy",
            ".gitignore",
            "docs/environment.md",
        ] {
            assert_eq!(edit(ok, &repo), Allow, "{ok}");
            assert_eq!(edit(repo.join(ok), &repo), Allow, "{ok}, absolute");
            let ask = decide_edit(
                Path::new(ok),
                Some(&repo),
                std::slice::from_ref(&repo),
                GateEditPolicy::Ask,
            );
            assert_eq!(ask, Ask, "{ok} with edits = \"ask\"");
        }
        for protected in [
            "hakoniwa.toml",
            ".git/config",
            ".git",
            "vendor/lib/.git/hooks/pre-commit",
            ".GIT/config",
            ".env",
            ".Env",
            ".env.local",
            "app/.env.production",
            ".hakoniwa/events.jsonl",
            ".agents/hooks.json",
            ".claude/settings.json",
            ".gemini/settings.json",
            ".codex/config.toml",
            ".opencode/plugin/x.js",
            ".vscode/settings.json",
            "hooks.json",
            "mcp_config.json",
            "rust-toolchain.toml",
            ".cargo/config.toml",
            "src/../.env",
        ] {
            assert_eq!(edit(protected, &repo), Ask, "{protected}");
            assert_eq!(
                edit(repo.join(protected), &repo),
                Ask,
                "{protected}, absolute"
            );
        }
        fs::create_dir_all(dir.join("repo2")).unwrap();
        for outside in [
            "../secret",
            "src/../../secret",
            "../repo2/a.rs",
            "../../../../../../../../../../etc/passwd",
            "/etc/passwd",
            "~/.bashrc",
            "missing/../../secret",
            "",
            ".",
        ] {
            assert_eq!(edit(outside, &repo), Ask, "{outside}");
        }
        assert_eq!(
            edit(dir.join("repo2/a.rs"), &repo),
            Ask,
            "a sibling's prefix"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn an_edit_needs_a_known_folder_and_workspace() {
        let (dir, repo) = workspace("roots");
        let roots = [repo.clone()];
        let allow = |path: &Path, cwd: Option<&Path>, roots: &[PathBuf]| {
            decide_edit(path, cwd, roots, GateEditPolicy::Allow)
        };
        let file = Path::new("a.rs");
        assert_eq!(allow(file, Some(&repo), &roots), Allow);
        assert_eq!(allow(file, None, &roots), Ask, "relative to nowhere");
        assert_eq!(allow(file, Some(Path::new("repo")), &roots), Ask);
        assert_eq!(allow(&repo.join("a.rs"), None, &roots), Allow);
        assert_eq!(allow(file, Some(&repo), &[]), Ask);
        assert_eq!(allow(file, Some(&repo), &["repo".into()]), Ask);
        assert_eq!(
            allow(file, Some(&repo), &["/".into()]),
            Ask,
            "not everything"
        );
        assert_eq!(
            allow(file, Some(&repo), &[dir.join("gone"), repo.clone()]),
            Allow
        );
        // A session inside `.git` doesn't make its files plain ones.
        let git = repo.join(".git");
        fs::create_dir_all(&git).unwrap();
        assert_eq!(
            allow(Path::new("config"), Some(&git), std::slice::from_ref(&git)),
            Ask
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn read_only_commands_count_only_in_a_checkout_of_the_workspace() {
        let (dir, repo) = workspace("checkout");
        let roots = [repo.clone()];
        let runs = |at: &str| runs_in_checkout(Path::new(at), Some(&repo), &roots);
        assert!(!runs("."), "no repository");
        fs::create_dir_all(repo.join(".git")).unwrap();
        assert!(!runs("."), "an empty .git is none either");
        fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        assert!(runs(".") && runs("src") && runs("src/.."));
        assert!(!runs("..") && !runs("gone"));
        assert!(!runs_in_checkout(Path::new("."), None, &roots));
        // A workspace that is only a folder of a checkout: that one isn't the workspace's.
        let src = [repo.join("src")];
        assert!(!runs_in_checkout(&src[0], None, &src));
        // Someone else's checkout.
        fs::create_dir_all(dir.join("other/.git")).unwrap();
        fs::write(dir.join("other/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
        assert!(!runs("../other"));

        // A planted repository without a `.git`, and a folder below it.
        fs::create_dir_all(repo.join("evil/objects")).unwrap();
        fs::write(repo.join("evil/HEAD"), "ref: refs/heads/main\n").unwrap();
        assert!(!runs("evil") && !runs("evil/objects"));

        // A linked worktree's `.git` is a file.
        let wt = repo.join(".worktrees/issue-1");
        fs::create_dir_all(wt.join("src")).unwrap();
        fs::write(wt.join(".git"), "gitdir: x\n").unwrap();
        assert!(runs(".worktrees/issue-1/src"));

        assert_eq!(project_root(&repo.join("src"), None), repo);
        assert_eq!(project_root(&wt.join("src"), None), wt);
        assert_eq!(project_root(&dir, None), dir);
        assert_eq!(
            project_root(&repo.join("src"), Some(&repo)),
            repo.join("src"),
            "a home folder in git"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_way_back_out_of_a_missing_folder_asks() {
        let (dir, repo) = workspace("missing_parent");
        assert_eq!(edit("missing/new.rs", &repo), Allow);
        assert_eq!(edit("missing/../new.rs", &repo), Ask);
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_home_folder_in_git_is_known_by_any_of_its_names() {
        let (dir, home) = workspace("home_link");
        fs::create_dir_all(home.join(".git")).unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&home, &link).unwrap();
        let src = home.join("src");
        assert_eq!(project_root(&src, Some(&link)), src);
        assert_eq!(
            project_root(&link.join("src"), Some(&home)),
            link.join("src")
        );
        assert_eq!(project_root(&src, Some(&dir.join("gone"))), home);
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_that_leave_the_workspace_ask() {
        use std::os::unix::fs::symlink;
        let (dir, repo) = workspace("symlinks");
        let outside = dir.join("outside");
        fs::create_dir_all(outside.join("sub")).unwrap();
        fs::write(outside.join("secret"), "").unwrap();
        fs::write(repo.join(".env"), "").unwrap();
        symlink(outside.join("secret"), repo.join("file_link")).unwrap();
        symlink(&outside, repo.join("out")).unwrap();
        symlink(outside.join("not-yet"), repo.join("dangling")).unwrap();
        symlink(repo.join(".env"), repo.join("settings")).unwrap();
        symlink(outside.join("sub"), repo.join("sub")).unwrap();
        symlink("loop", repo.join("loop")).unwrap();
        for bad in [
            "file_link",
            "out/secret",
            "out/new.txt",
            "out/new/deep.txt",
            "dangling",
            "settings",
            // The system goes to outside/x, though the text says repo/x.
            "sub/../x",
            "loop",
            "loop/x",
        ] {
            assert_eq!(edit(bad, &repo), Ask, "{bad}");
        }
        symlink(repo.join("src"), repo.join("code")).unwrap();
        assert_eq!(edit("code/new.rs", &repo), Allow, "stays inside");

        // The workspace itself reached through a symlink, as macOS's temp folder is.
        let link = dir.join("link");
        symlink(&repo, &link).unwrap();
        for root in [&link, &repo] {
            for file in [link.join("src/a.rs"), repo.join("src/a.rs")] {
                let d = decide_edit(
                    &file,
                    None,
                    std::slice::from_ref(root),
                    GateEditPolicy::Allow,
                );
                let known = root == &link || file.starts_with(&repo);
                assert_eq!(
                    d == Allow,
                    known,
                    "{} in {}",
                    file.display(),
                    root.display()
                );
            }
        }
        let _ = fs::remove_dir_all(dir);
    }

    const READS: [&str; 30] = [
        "git diff -- src/app.rs",
        "git log -n 5 -- src/main.rs",
        "git show HEAD -- src/main.rs",
        "git status -- src",
        "git log -n5",
        "NO_COLOR=\"1\" git status",
        "git status",
        "git status -s -b src",
        "git status --porcelain=v2",
        "git --no-pager log -n 5 --oneline",
        "git log -5 --max-count=3 --pretty=fuller main..HEAD",
        "git log -p 'src/main.rs'",
        "git branch",
        "git branch --show-current",
        "git diff --stat",
        "git diff -U10 --unified=3 origin/main...HEAD src/app.rs",
        "git show HEAD~2:src/main.rs",
        "git show --stat HEAD^",
        "git rev-parse --abbrev-ref HEAD",
        "git ls-files -o --exclude-standard",
        "NO_COLOR=1 git status",
        "RUST_LOG=debug cargo --version",
        "\"git\" status",
        "pwd",
        "uname",
        "uname -s -m",
        "rustc --version",
        "git status\t--short",
        "git status && git diff --stat",
        "git status; git log --oneline | git status || pwd",
    ];

    const ASKS: [&str; 87] = [
        "\"NO_COLOR=1\" git status",
        "'RUST_LOG=info' git status",
        "NO'_COLOR'=1 git status",
        "git diff -- --output=x",
        "git diff -- /etc/hosts a",
        "git diff --output=x -- a",
        "git diff -- a -- ../b",
        "git branch -- foo",
        "git log -nx",
        "",
        "   ",
        "ls",
        "git",
        "git --no-pager",
        "git push",
        "git commit -m x",
        "git branch -D x",
        "git branch -d x",
        "git branch -m a b",
        "git branch foo",
        "git branch -a",
        "git branch --list foo",
        "git diff --output=/tmp/x",
        "git diff --output /tmp/x",
        "git log --output=/tmp/x",
        "git diff --outpu=x",
        "git diff --ext-diff",
        "git diff --no-index /etc/hosts a",
        "git diff /etc/hosts a",
        "git diff ../../etc/hosts a",
        "git diff ~/.ssh/id_rsa a",
        "git diff =ls a",
        "git diff -U",
        "git diff -U1x",
        "git log -",
        "git log --max-count=",
        "git log --pretty=format:%H",
        "git -c core.pager=sh status",
        "git -C /tmp status",
        "git --git-dir=/tmp/x status",
        "git --exec-path=/tmp status",
        "git --no-pager -c a=b status",
        "/tmp/git status",
        "./git status",
        "GIT_EXTERNAL_DIFF=sh git diff",
        "GIT_PAGER=sh git log",
        "GIT_TRACE=/tmp/x git status",
        "PATH=. git status",
        "LD_PRELOAD=x.so git status",
        "LANG=/tmp/x git status",
        "NO_COLOR=1 PATH=. git status",
        "NO_COLOR=1",
        "env git status",
        "sudo git status",
        "bash -c 'git status'",
        "timeout 5 git status",
        "xargs git status",
        "eval git status",
        "git log $(rm -rf x)",
        "git log `rm -rf x`",
        "git log $X",
        "git log \"$X\"",
        "git log *",
        "git log a?",
        "git log [a]",
        "git log {a,--output=x}",
        "git log \\--output=x",
        "git log '--output=x'",
        "git log --out''put=x",
        "git status > x",
        "git status < x",
        "git diff <(a)",
        "(git status)",
        "git status &",
        "git status & pwd",
        "git status |& pwd",
        "git status &&& pwd",
        "git status\nrm x",
        "git status\rrm x",
        "git status # x",
        "git log 'open",
        "git log \"open",
        "git status &&",
        "&& git status",
        "git status ;; pwd",
        "git status && rm -rf target",
        "cargo --version --verbose",
    ];

    #[test]
    fn commands_that_only_read_can_skip_the_gate_and_others_ask() {
        for cmd in READS {
            assert_eq!(decide_shell_readonly(cmd), Allow, "{cmd}");
        }
        for cmd in ASKS {
            assert_eq!(decide_shell_readonly(cmd), Ask, "{cmd}");
        }
    }

    #[test]
    fn a_compound_command_skips_the_gate_only_if_each_part_does() {
        // Two open quotes would close each other: one command, not two.
        let whole = |c: &&str| !c.contains("open");
        let all: Vec<&str> = READS.into_iter().chain(ASKS).filter(whole).collect();
        for a in &all {
            for b in &all {
                let both = decide_shell_readonly(a) == Allow && decide_shell_readonly(b) == Allow;
                for op in ["&&", "||", ";", "|", " && ", " | "] {
                    let cmd = format!("{a}{op}{b}");
                    assert_eq!(decide_shell_readonly(&cmd) == Allow, both, "{cmd}");
                }
            }
        }
    }

    #[test]
    fn separators_in_quotes_do_not_split() {
        let parts = split_commands("git log 'a && b' \"c;d|e\"").unwrap();
        let words: Vec<&str> = parts[0].iter().map(|w| w.text.as_str()).collect();
        assert_eq!(
            (parts.len(), words),
            (1, vec!["git", "log", "a && b", "c;d|e"])
        );
        assert_eq!(decide_shell_readonly("git log 'x && rm y'"), Allow);
    }
}
