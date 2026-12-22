//! Non-blocking git status and diff inspector for agent worktrees.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;

/// Maximum number of lines kept from `git diff` so huge generated diffs never stall the TUI.
const MAX_DIFF_LINES: usize = 2_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffLineKind {
    Meta,
    FileHeader,
    Hunk,
    Added,
    Removed,
    Context,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffResult {
    pub worktree: PathBuf,
    pub branch: String,
    pub lines: Vec<DiffLine>,
    pub error: Option<String>,
}

/// Runs `git status` and `git diff` in background threads so the TUI tick loop never blocks.
pub struct DiffWorker {
    tx: mpsc::Sender<DiffResult>,
    rx: mpsc::Receiver<DiffResult>,
}

impl DiffWorker {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self { tx, rx }
    }

    pub fn request(&self, worktree: PathBuf) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = collect_diff(&worktree);
            let _ = tx.send(result);
        });
    }

    pub fn poll(&self) -> Vec<DiffResult> {
        let mut out = Vec::new();
        while let Ok(res) = self.rx.try_recv() {
            out.push(res);
        }
        out
    }
}

impl Default for DiffWorker {
    fn default() -> Self {
        Self::new()
    }
}

pub fn collect_diff(worktree: &Path) -> DiffResult {
    if !worktree.is_dir() {
        return DiffResult {
            worktree: worktree.to_path_buf(),
            branch: String::new(),
            lines: Vec::new(),
            error: Some(format!(
                "Folder '{}' does not exist yet.",
                worktree.display()
            )),
        };
    }

    let branch = match run_git(worktree, &["rev-parse", "--abbrev-ref", "HEAD"]) {
        Ok(b) => b.trim().to_string(),
        Err(e) => {
            return DiffResult {
                worktree: worktree.to_path_buf(),
                branch: String::new(),
                lines: Vec::new(),
                error: Some(e),
            };
        }
    };

    let status = run_git(worktree, &["status", "--short"]).unwrap_or_default();
    let stat = run_git(worktree, &["diff", "HEAD", "--stat"])
        .or_else(|_| run_git(worktree, &["diff", "--stat"]))
        .unwrap_or_default();
    let diff = run_git(worktree, &["diff", "HEAD"])
        .or_else(|_| run_git(worktree, &["diff"]))
        .unwrap_or_default();

    let lines = parse_diff_lines(&status, &stat, &diff);
    DiffResult {
        worktree: worktree.to_path_buf(),
        branch,
        lines,
        error: None,
    }
}

fn run_git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| format!("failed to run git: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() {
            format!("git {} failed", args.join(" "))
        } else {
            err
        })
    }
}

/// Formats `git status --short`, `git diff --stat`, and unified `git diff` output into styled lines.
pub fn parse_diff_lines(status: &str, stat: &str, diff: &str) -> Vec<DiffLine> {
    let mut out = Vec::new();
    let status_trimmed = status.trim_end();
    if !status_trimmed.is_empty() {
        out.push(DiffLine {
            kind: DiffLineKind::FileHeader,
            text: "Working tree status".into(),
        });
        for line in status_trimmed.lines() {
            let kind = if line.starts_with("??") || line.starts_with('A') {
                DiffLineKind::Added
            } else if line.starts_with('D') || line.starts_with(" D") {
                DiffLineKind::Removed
            } else {
                DiffLineKind::Meta
            };
            out.push(DiffLine {
                kind,
                text: format!("  {line}"),
            });
        }
        out.push(DiffLine {
            kind: DiffLineKind::Context,
            text: String::new(),
        });
    }

    let stat_trimmed = stat.trim_end();
    if !stat_trimmed.is_empty() {
        out.push(DiffLine {
            kind: DiffLineKind::FileHeader,
            text: "Diff summary".into(),
        });
        for line in stat_trimmed.lines() {
            out.push(DiffLine {
                kind: DiffLineKind::Meta,
                text: format!("  {line}"),
            });
        }
        out.push(DiffLine {
            kind: DiffLineKind::Context,
            text: String::new(),
        });
    }

    let diff_trimmed = diff.trim_end();
    if !diff_trimmed.is_empty() {
        for (count, line) in diff_trimmed.lines().enumerate() {
            if count >= MAX_DIFF_LINES {
                out.push(DiffLine {
                    kind: DiffLineKind::Meta,
                    text: format!("… diff truncated after {MAX_DIFF_LINES} lines …"),
                });
                break;
            }
            let kind = if line.starts_with("diff --git")
                || line.starts_with("index ")
                || line.starts_with("--- ")
                || line.starts_with("+++ ")
            {
                DiffLineKind::FileHeader
            } else if line.starts_with("@@") {
                DiffLineKind::Hunk
            } else if line.starts_with('+') {
                DiffLineKind::Added
            } else if line.starts_with('-') {
                DiffLineKind::Removed
            } else {
                DiffLineKind::Context
            };
            out.push(DiffLine {
                kind,
                text: line.to_string(),
            });
        }
    }

    if out.is_empty() {
        out.push(DiffLine {
            kind: DiffLineKind::Meta,
            text: "Working tree clean — no uncommitted changes.".into(),
        });
    }
    // The diff is what you check before approving, so it hides nothing: a bidi override in
    // the code shows as `⟨U+202E⟩` (see `sanitize`). Tabs keep their indentation.
    for line in &mut out {
        line.text = crate::sanitize::visible(&line.text.replace('\t', "    "));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{Duration, Instant};

    #[test]
    fn diff_lines_show_hidden_characters_and_keep_tab_indentation() {
        // "Trojan Source": the override makes a reviewer read the check as a comment.
        let diff = "+++ b/a.rs\n+\tif admin { /*\u{202e} } if is_admin {\u{2066} */\n";
        let lines = parse_diff_lines("", "", diff);
        let added = lines
            .iter()
            .find(|l| l.kind == DiffLineKind::Added && l.text.contains("admin"))
            .expect("added line");
        assert_eq!(
            added.text,
            "+    if admin { /*⟨U+202E⟩ } if is_admin {⟨U+2066⟩ */"
        );
    }

    #[test]
    fn parses_status_stat_and_unified_diff_lines() {
        let lines = parse_diff_lines(
            " M src/lib.rs\n?? new.txt\n",
            " src/lib.rs | 2 +-\n",
            "diff --git a/src/lib.rs b/src/lib.rs\n@@ -1,2 +1,2 @@\n-old\n+new\n ctx\n",
        );
        assert!(lines
            .iter()
            .any(|l| l.kind == DiffLineKind::FileHeader && l.text.starts_with("diff --git")));
        assert!(lines
            .iter()
            .any(|l| l.kind == DiffLineKind::Hunk && l.text.starts_with("@@")));
        assert!(lines
            .iter()
            .any(|l| l.kind == DiffLineKind::Removed && l.text == "-old"));
        assert!(lines
            .iter()
            .any(|l| l.kind == DiffLineKind::Added && l.text == "+new"));
        assert!(lines
            .iter()
            .any(|l| l.kind == DiffLineKind::Added && l.text.contains("?? new.txt")));

        let clean = parse_diff_lines("", "", "");
        assert_eq!(clean.len(), 1);
        assert!(clean[0].text.contains("Working tree clean"));
    }

    #[test]
    fn a_folder_that_is_missing_or_has_no_git_says_so() {
        let dir = std::env::temp_dir().join(format!("hakoniwa-no-git-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let error = |res: DiffResult| {
            assert!(res.lines.is_empty() && res.branch.is_empty());
            res.error.unwrap()
        };
        assert!(error(collect_diff(&dir)).contains("does not exist yet"));
        fs::create_dir_all(&dir).unwrap();
        // What git says, in whatever language.
        assert!(!error(collect_diff(&dir)).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn worker_collects_diff_from_a_git_repo_without_blocking() {
        let dir = std::env::temp_dir().join(format!("hakoniwa-diff-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let g = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{:?}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        g(&["init", "-q", "-b", "main"]);
        fs::write(dir.join("hello.txt"), "hello\n").unwrap();
        g(&["add", "hello.txt"]);
        g(&[
            "-c",
            "user.email=test@example.com",
            "-c",
            "user.name=Test",
            "commit",
            "-q",
            "-m",
            "init",
        ]);
        fs::write(dir.join("hello.txt"), "hello world\n").unwrap();

        let worker = DiffWorker::new();
        worker.request(dir.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut got = None;
        while Instant::now() < deadline {
            if let Some(res) = worker.poll().into_iter().next() {
                got = Some(res);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let res = got.expect("diff worker should return a result");
        assert!(res.error.is_none(), "{:?}", res.error);
        assert_eq!(res.branch, "main");
        assert!(res
            .lines
            .iter()
            .any(|l| l.kind == DiffLineKind::Added && l.text == "+hello world"));
        let _ = fs::remove_dir_all(&dir);
    }
}
