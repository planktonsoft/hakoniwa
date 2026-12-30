//! Which forge a project is on, its words for things, and what Hakoniwa can't do there yet.
//!
//! `[studio] forge` says it, or else the host of `origin` does. It is settled once, as the
//! office opens.

use std::path::Path;

use crate::config::{ConfigError, PipelineStageConfig, TicketSource};

/// Where a project's issues are, and the requests to merge its work.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Forge {
    #[default]
    Github,
    Gitlab,
}

impl Forge {
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        match raw {
            "github" => Ok(Self::Github),
            "gitlab" => Ok(Self::Gitlab),
            _ => Err(ConfigError::new(format!(
                "invalid studio.forge '{raw}' (expected \"github\" or \"gitlab\")"
            ))),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Github => "GitHub",
            Self::Gitlab => "GitLab",
        }
    }

    /// What the forge calls a request to merge a branch.
    pub fn request(self) -> &'static str {
        match self {
            Self::Github => "pull request",
            Self::Gitlab => "merge request",
        }
    }

    /// [`Forge::request`] at the start of a sentence.
    pub fn request_label(self) -> &'static str {
        match self {
            Self::Github => "Pull request",
            Self::Gitlab => "Merge request",
        }
    }

    /// The forge of the `origin` of the repository at `project`.
    pub fn of_project(git: &Path, project: &Path) -> Result<Self, String> {
        // Unlike `git remote get-url`, this is no error without an `origin` or a repository:
        // it prints the name back, which has no host. So an error here is a real one.
        crate::ship::run(git, project, &["ls-remote", "--get-url", "origin"])
            .map(|url| Self::of_remote(&url))
    }

    /// A remote is on GitLab when its host is `gitlab.com` or starts with `gitlab.`, whatever
    /// the case, and on GitHub otherwise.
    fn of_remote(url: &str) -> Self {
        // `gitlab.com` starts with it too.
        let on_gitlab = host(url).to_ascii_lowercase().starts_with("gitlab.");
        if on_gitlab {
            Self::Gitlab
        } else {
            Self::Github
        }
    }
}

/// The host in a remote's URL, with its port if it has one; empty for a path.
fn host(url: &str) -> &str {
    let place = match url.split_once("://") {
        Some((_, rest)) => rest.split('/').next(),
        // `git@host:path`. Git takes it for a path when a slash comes before the colon.
        None => url
            .split_once(':')
            .map(|(place, _)| place)
            .filter(|place| !place.contains('/')),
    };
    // A password may have an `@` in it, a host can't.
    place.and_then(|p| p.rsplit('@').next()).unwrap_or_default()
}

/// Something Hakoniwa can't do on a forge yet.
struct Gap {
    /// Whether a stage needs it, with tickets from this source.
    needed: fn(&PipelineStageConfig, TicketSource) -> bool,
    /// What to tell you, after the stage's name.
    why: &'static str,
}

const GITLAB_GAPS: &[Gap] = &[Gap {
    needed: |stage, tickets| stage.per_ticket && tickets != TicketSource::Local,
    why: "needs the project's issues, which Hakoniwa can't list on GitLab yet: \
          set tickets = \"local\" under [studio] to work ticket files",
}];

/// Whether `stages` can all run on `forge`, or everything that is in the way: a stage that
/// works the forge's issues can't on GitLab yet. One that works local tickets can on both, and
/// ship them too.
pub fn check(
    stages: &[PipelineStageConfig],
    tickets: TicketSource,
    forge: Forge,
) -> Result<(), String> {
    let gaps = match forge {
        Forge::Github => &[],
        Forge::Gitlab => GITLAB_GAPS,
    };
    let problems: Vec<String> = stages
        .iter()
        .flat_map(|stage| {
            let missing = gaps.iter().filter(move |gap| (gap.needed)(stage, tickets));
            missing.map(move |gap| format!("{} {}", stage.name, gap.why))
        })
        .collect();
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::StudioConfig;

    const NO_ISSUES: &str = "tdd needs the project's issues, which Hakoniwa can't list on GitLab \
                             yet: set tickets = \"local\" under [studio] to work ticket files";

    #[test]
    fn a_stage_that_needs_issues_cant_run_on_gitlab() {
        use TicketSource::{Github as Issues, Local};
        for (keys, tickets, on_gitlab) in [
            ("", Issues, None),
            ("", Local, None),
            ("per_ticket = true", Issues, Some(NO_ISSUES)),
            ("per_ticket = true", Local, None),
            ("per_ticket = true\nship = true", Issues, Some(NO_ISSUES)),
            ("per_ticket = true\nship = true", Local, None),
        ] {
            let toml = format!(
                "[[pipeline]]\nname = \"spec\"\nrole = \"dev\"\n\
                 [[pipeline]]\nname = \"tdd\"\nrole = \"dev\"\n{keys}"
            );
            let stages = StudioConfig::parse_toml(&toml).unwrap().pipeline;
            let why = check(&stages, tickets, Forge::Gitlab).err();
            assert_eq!(why.as_deref(), on_gitlab, "{keys} {tickets:?}");
            assert_eq!(check(&stages, tickets, Forge::Github), Ok(()), "{keys}");
        }
    }

    #[test]
    fn a_remote_is_on_gitlab_only_when_its_host_says_so() {
        for url in [
            "git@gitlab.com:o/r.git",
            "gitlab.com:o/r.git",
            "https://gitlab.com/o/r.git",
            "https://user:p@ss@gitlab.com/o/r.git",
            "https://GitLab.com/o/r",
            "ssh://git@gitlab.com/o/r.git",
            "ssh://git@gitlab.example.org:2222/o/r.git",
            "https://gitlab.example.org:8443/group/sub/r.git",
            "git@gitlab.example.org:group/sub/r.git",
        ] {
            assert_eq!(Forge::of_remote(url), Forge::Gitlab, "{url}");
        }
        for url in [
            "git@github.com:o/r.git",
            "https://github.com/o/r.git",
            "ssh://git@github.com:22/o/r.git",
            // GitLab in the path, the user or the middle of the host says nothing.
            "https://github.com/gitlab.com/r.git",
            "git@github.com:gitlab.com/r.git",
            "https://gitlab.com@github.com/o/r.git",
            "https://github.com/o/r@gitlab.com",
            "https://code.example.org:8443/o/r.git",
            "git@my-gitlab.example.org:o/r.git",
            "https://gitlabs.example.org/o/r.git",
            // No host at all.
            "/srv/gitlab.com:mirror/r.git",
            "../gitlab.com/r.git",
            "file:///srv/gitlab.com/r.git",
            "origin",
            "",
        ] {
            assert_eq!(Forge::of_remote(url), Forge::Github, "{url}");
        }
    }
}
