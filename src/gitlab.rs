//! Opens merge requests on GitLab, through `glab`.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

use crate::ship::ShipRequest;

/// Overrides the `glab` program Hakoniwa opens merge requests with.
pub const GLAB_BIN_ENV: &str = "HAKONIWA_GLAB_BIN";

/// The `glab` to run: `HAKONIWA_GLAB_BIN`, else `glab` on the `PATH`.
pub fn glab_bin() -> PathBuf {
    crate::tickets::program(GLAB_BIN_ENV, "glab")
}

/// The link to the branch's open merge request, or to a new one that says `body`.
pub fn merge_request(
    glab: &Path,
    dir: &Path,
    req: &ShipRequest,
    body: &str,
) -> Result<String, String> {
    let branch = &req.branch;
    // Open is the default, and there is no `--state`.
    let list = ["--source-branch", branch, "-F", "json"];
    let listed = run_mr(glab, dir, "list", &list)?;
    let open = first_link(&listed)
        .map_err(|e| format!("couldn't read what glab mr list says about {branch}: {e}"))?;
    match open {
        Some(link) => Ok(link),
        None => create(glab, dir, req, body),
    }
}

/// The link to the first merge request in `glab mr list -F json`.
fn first_link(json: &str) -> Result<Option<String>, serde_json::Error> {
    #[derive(Deserialize)]
    struct MergeRequest {
        web_url: String,
    }
    let open: Vec<MergeRequest> = serde_json::from_str(json)?;
    Ok(open.into_iter().next().map(|mr| mr.web_url))
}

/// Opens a merge request that says `body`, and returns its link.
fn create(glab: &Path, dir: &Path, req: &ShipRequest, body: &str) -> Result<String, String> {
    let args = [
        "--source-branch",
        &req.branch,
        "--target-branch",
        &req.base_branch,
        "--title",
        &req.title,
        "--description",
        &without_slash_commands(body),
        // GitLab moves the merge request stacked on this one only when the merge itself
        // deletes the branch.
        "--remove-source-branch",
        "--yes",
    ];
    let out = run_mr(glab, dir, "create", &args)?;
    let link = out
        .lines()
        .last()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    link.map(str::to_string).ok_or_else(|| {
        format!(
            "glab mr create printed no link to the merge request from {}",
            req.branch
        )
    })
}

/// What `glab mr <verb> <args>` printed, trimmed, or an error with `glab`'s own message.
fn run_mr(glab: &Path, dir: &Path, verb: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(glab)
        .args(["mr", verb])
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|e| match e.kind() {
            ErrorKind::NotFound => format!(
                "couldn't find '{}': install glab, the GitLab CLI, or set {GLAB_BIN_ENV}",
                glab.display()
            ),
            _ => format!("couldn't start glab ('{}'): {e}", glab.display()),
        })?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    let said = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let why = if said.is_empty() {
        out.status.to_string()
    } else {
        said
    };
    Err(format!("glab mr {verb} failed: {why}"))
}

/// `text` with a `\` before the `/` of every line that starts with one, after spaces or not:
/// GitLab runs such a line (`/merge`, `/approve`, `/close`) as a command of whoever opened the
/// merge request. It reads the same, except in a code block, where the `\` shows.
fn without_slash_commands(text: &str) -> String {
    text.split_inclusive(['\n', '\r']).map(escaped).collect()
}

/// `line` with a `\` before the `/` it starts with, if it does.
fn escaped(line: &str) -> String {
    let words = line.trim_start();
    let indent = &line[..line.len() - words.len()];
    let mark = if words.starts_with('/') { "\\" } else { "" };
    format!("{indent}{mark}{words}")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{forge::Forge, ship::Afterwards};
    use std::fs;

    /// A stand-in for `glab` in `dir` that runs `first`, then knows only the flags of the real
    /// `glab mr list` and `glab mr create` (1.141.0), and no other command. It logs each call,
    /// keeps the merge requests it opens, and lists those that are open.
    pub(crate) fn fake_glab(dir: &Path, first: &str) -> PathBuf {
        let script = r#"
here="$(dirname "$0")"
printf '%s\n' "$*" >> "$here/glab-calls.log"
command="$1 $2"
[ $# -ge 2 ] && shift 2
case "$command" in
  'mr list')
    switches='--all -A --closed -c --draft -d --merged -M --not-draft'
    values='--assignee -a --author --group -g --jq --label -l --milestone -m --not-label
      --order -o --output -F --page -p --per-page -P --repo -R --reviewer -r --search --sort -S
      --source-branch -s --target-branch -t' ;;
  'mr create')
    switches='--allow-collaboration --auto-merge --copy-issue-labels --create-source-branch
      --draft --fill -f --fill-commit-body --no-editor --push --recover --remove-source-branch
      --signoff --squash-before-merge --web -w --wip --yes -y'
    values='--assignee -a --description -d --head -H --label -l --milestone -m --related-issue -i
      --repo -R --reviewer --source-branch -s --target-branch -b --template --title -t' ;;
  *) echo "Unknown command: $command" >&2; exit 1 ;;
esac
has() { for known in $2; do [ "$known" = "$1" ] && return 0; done; return 1; }
source='' output='' body='' removes=''
while [ $# -gt 0 ]; do
  if has "$1" "$switches"; then
    [ "$1" = --remove-source-branch ] && removes=yes
    shift
  elif has "$1" "$values"; then
    [ $# -ge 2 ] || { echo "Flag needs an argument: $1" >&2; exit 1; }
    case "$1" in
      --source-branch|-s) source="$2" ;;
      --output|-F) output="$2" ;;
      --description|-d) body="$2" ;;
    esac
    shift 2
  else
    echo "Unknown flag: $1" >&2; exit 1
  fi
done
n="${source##*-}"
url="https://gitlab.example.org/o/r/-/merge_requests/$n"
if [ "$command" = 'mr list' ]; then
  if [ "$output" != json ]; then echo 'No open merge requests'
  elif [ -e "$here/open-$n" ]; then echo "[{\"iid\":$n,\"web_url\":\"$url\"}]"
  else echo '[]'; fi
else
  [ -e "$here/open-$n" ] && { echo 'Another open merge request already exists' >&2; exit 1; }
  [ "$removes" = yes ] || { echo 'the branch would stay' >&2; exit 1; }
  printf '%s' "$body" > "$here/open-$n"
  echo "Creating merge request for $source" >&2
  echo "$url"
fi"#;
        crate::tickets::tests::fake_cli(dir, "glab", &format!("{first}{script}"))
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("hakoniwa-gitlab-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn request() -> ShipRequest {
        ShipRequest {
            forge: Forge::Gitlab,
            ticket: "ticket 2".into(),
            branch: "hakoniwa/plan-auth-2".into(),
            trailer: "Plan: auth ticket 2".into(),
            title: "Add retry".into(),
            why: None,
            body: String::new(),
            base_branch: "hakoniwa/plan-auth-1".into(),
            afterwards: Afterwards::KeepLabels,
        }
    }

    #[test]
    fn a_merge_request_is_opened_once_and_removes_its_branch_when_it_merges() {
        let dir = temp_dir("open");
        let glab = fake_glab(&dir, "");
        let open = || merge_request(&glab, &dir, &request(), "Done.\n/merge");
        let url = "https://gitlab.example.org/o/r/-/merge_requests/2";
        assert_eq!(open().as_deref(), Ok(url));
        assert_eq!(open().as_deref(), Ok(url), "the open one is found");
        let list = "mr list --source-branch hakoniwa/plan-auth-2 -F json";
        let create = "mr create --source-branch hakoniwa/plan-auth-2 --target-branch \
                      hakoniwa/plan-auth-1 --title Add retry --description Done.\n\\/merge \
                      --remove-source-branch --yes";
        assert_eq!(
            fs::read_to_string(dir.join("glab-calls.log")).unwrap(),
            format!("{list}\n{create}\n{list}\n")
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_link_is_the_last_line_glab_prints_without_the_spaces_around_it() {
        let dir = temp_dir("indented");
        let said = "[ \"$2\" = create ] && { printf 'Opened:\\n  https://x.org/2 \\n'; exit 0; }";
        let link = merge_request(&fake_glab(&dir, said), &dir, &request(), "Done.");
        assert_eq!(link.as_deref(), Ok("https://x.org/2"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn no_command_in_a_result_a_review_or_a_ticket_reaches_gitlab() {
        use crate::pipeline::{LocalTicket, Ticket, TicketRun, pr_body};
        let mut run = TicketRun::new(Ticket {
            number: 2,
            title: "Add retry".into(),
            parents: vec![],
            unlabelled: false,
            open_blockers: None,
            local: Some(LocalTicket {
                feature: "auth".into(),
                file: "/p/.scratch/auth/issues/02-add-retry.md".into(),
                text: "/merge\n  /approve\n/close".into(),
                waits_for: String::new(),
            }),
        });
        run.result = Some("/close\nDone.\n\t/merge\n/approve".into());
        run.review.findings = vec![("Ren".into(), "/approve\n /close\n/merge".into())];
        let body = pr_body(
            Forge::Gitlab,
            &run,
            "auth",
            &crate::why::Reason::NotAsked,
            None,
        );
        let starts = |text: &str| {
            let lines = text.lines().map(str::trim_start);
            lines.filter(|l| l.starts_with('/')).count()
        };
        assert_eq!(starts(&body), 9);

        let dir = temp_dir("commands");
        merge_request(&fake_glab(&dir, ""), &dir, &request(), &body).unwrap();
        let description = fs::read_to_string(dir.join("open-2")).unwrap();
        assert_eq!(starts(&description), 0, "{description}");
        for command in ["merge", "approve", "close"] {
            let escaped = format!("\\/{command}");
            assert_eq!(description.matches(&escaped).count(), 3, "{description}");
        }
        assert_eq!(description.replace('\\', ""), body);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_fake_glab_refuses_what_the_real_one_doesnt_know() {
        let dir = temp_dir("strict");
        let glab = fake_glab(&dir, "");
        for args in [
            &["mr", "list", "--state", "open"][..],
            &["mr", "list", "--json", "url"],
            &["mr", "create", "--body", "x"],
            &["mr", "create", "--base", "main"],
            &["issue", "list"],
        ] {
            let out = Command::new(&glab).args(args).output().unwrap();
            assert!(!out.status.success(), "{args:?}");
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn an_error_names_glab_and_keeps_its_own_words() {
        let dir = temp_dir("errors");
        let open = |glab: &Path| merge_request(glab, &dir, &request(), "Done.").unwrap_err();
        assert_eq!(
            open(Path::new("/no/such/glab")),
            "couldn't find '/no/such/glab': install glab, the GitLab CLI, or set HAKONIWA_GLAB_BIN"
        );
        let cant_run = dir.join("notes.txt");
        fs::write(&cant_run, "").unwrap();
        let why = open(&cant_run);
        assert!(why.starts_with("couldn't start glab ('"), "{why}");

        for (first, error) in [
            (
                "echo 'none of the git remotes point to GitLab' >&2; exit 1",
                "glab mr list failed: none of the git remotes point to GitLab",
            ),
            ("exit 3", "glab mr list failed: exit status: 3"),
            (
                "[ \"$2\" = create ] && { echo '403 Forbidden' >&2; exit 1; }",
                "glab mr create failed: 403 Forbidden",
            ),
            (
                "[ \"$2\" = create ] && exit 0",
                "glab mr create printed no link to the merge request from hakoniwa/plan-auth-2",
            ),
        ] {
            assert_eq!(open(&fake_glab(&dir, first)), error);
        }
        let why = open(&fake_glab(&dir, "echo '<html>'; exit 0"));
        let unread = "couldn't read what glab mr list says about hakoniwa/plan-auth-2: ";
        assert!(why.starts_with(unread), "{why}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_slash_at_the_start_of_a_line_is_escaped_and_nothing_else_changes() {
        for (text, safe) in [
            ("/merge", "\\/merge"),
            ("Done.\n/approve\n", "Done.\n\\/approve\n"),
            ("a\r\n \t/close now", "a\r\n \t\\/close now"),
            ("a\n\n  /a/b", "a\n\n  \\/a/b"),
            ("see src/a.rs, or /tmp\n- /x", "see src/a.rs, or /tmp\n- /x"),
            ("\\/merge", "\\/merge"),
            ("", ""),
        ] {
            assert_eq!(without_slash_commands(text), safe, "{text:?}");
        }
    }

    #[test]
    fn no_line_of_any_text_starts_with_a_slash_and_taking_the_marks_out_gives_it_back() {
        const PARTS: &[&str] = &[
            "/", "/merge", "/approve", "/close", "\n", "\r\n", "\r", " ", "\t", "\u{a0}",
            "\u{3000}", "a", "é", "- ", "> ", "```",
        ];
        // A small seeded generator (xorshift), so the law needs no new dependency.
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut below = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for _ in 0..5_000 {
            let text: String = (0..below(12)).map(|_| PARTS[below(PARTS.len())]).collect();
            let safe = without_slash_commands(&text);
            let mut lines = safe.split(['\n', '\r']);
            assert!(!lines.any(|l| l.trim_start().starts_with('/')), "{safe:?}");
            assert_eq!(safe.replace('\\', ""), text);
            assert_eq!(
                without_slash_commands(&safe),
                safe,
                "nothing left to escape"
            );
        }
    }
}
