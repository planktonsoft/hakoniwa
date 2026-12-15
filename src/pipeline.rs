//! The `/pipeline` chain's saved state and the prompts its stages get.
//!
//! [`crate::app::App`] runs the chain: it starts each stage's run, waits for the result,
//! runs the stage's reviewers, asks for a Y/N at gates, and moves on. The state is saved
//! after every step, so a restart picks up at the stage it stopped at.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::{ConfigError, Harness};
use crate::skills::{Skill, SkillIndex, Source};

pub const STATE_VERSION: u32 = 1;

/// Runs a pipeline starts carry a tag with this prefix.
pub const TAG_PREFIX: &str = "pipeline:";

/// Where the current stage is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    /// The stage's own agent is working.
    Main,
    /// Its reviewers are.
    Review,
    /// Waiting for Y/N in the approval bar.
    Gate,
}

/// A run the chain is waiting for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub tag: String,
    pub agent: String,
    pub prompt: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineState {
    pub v: u32,
    /// What `/pipeline <input>` was started with.
    pub input: String,
    /// The current stage, as an index into the configured stages.
    pub stage: usize,
    pub phase: Phase,
    /// What each finished stage handed on, in order.
    pub outputs: Vec<String>,
    /// The current stage's own result, once its agent finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// The current stage's review findings so far: `(reviewer, findings)`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<(String, String)>,
    /// Runs still out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting: Vec<Pending>,
    /// Makes each run's tag unique.
    pub serial: u64,
}

impl PipelineState {
    pub fn new(input: &str) -> Self {
        Self {
            v: STATE_VERSION,
            input: input.trim().to_string(),
            stage: 0,
            phase: Phase::Main,
            outputs: Vec::new(),
            result: None,
            findings: Vec::new(),
            waiting: Vec::new(),
            serial: 0,
        }
    }

    /// A new tag for a run of the current stage.
    pub fn next_tag(&mut self) -> String {
        self.serial += 1;
        format!("{TAG_PREFIX}{}:{}", self.stage, self.serial)
    }

    /// What the current stage hands on: its result and the reviewers' findings.
    pub fn stage_output(&self) -> String {
        let mut out = self.result.clone().unwrap_or_default().trim().to_string();
        for (who, text) in &self.findings {
            out.push_str(&format!("\n\nReview by {who}:\n{}", text.trim()));
        }
        out
    }
}

/// The prompt for a stage's agent: its skill (worded for the harness) on the chain's input,
/// followed by what the previous stage handed on.
pub fn stage_prompt(
    skills: &SkillIndex,
    skill: Option<&str>,
    harness: Harness,
    input: &str,
    previous: Option<(&str, &str)>,
) -> String {
    let mut prompt = match skill {
        Some(name) => {
            // A skill Hakoniwa didn't find is still asked for by name.
            let found = skills.find(name).cloned().unwrap_or_else(|| Skill {
                name: name.to_string(),
                description: String::new(),
                source: Source::Project,
                claude: true,
                gemini: true,
            });
            found.prompt_for(harness, input)
        }
        None => input.trim().to_string(),
    };
    if let Some((stage, output)) = previous.filter(|(_, o)| !o.trim().is_empty()) {
        prompt.push_str(&format!(
            "\n\nThe previous stage ({stage}) handed on:\n{}",
            output.trim()
        ));
    }
    prompt
}

/// The prompt for a reviewer of `stage`.
pub fn review_prompt(stage: &str, input: &str, result: &str) -> String {
    format!(
        "Review the result of the {stage} stage, for: {}\n\nReply with your findings, most important first.\n\nResult:\n{}",
        input.trim(),
        result.trim()
    )
}

/// `.hakoniwa/pipeline.json`, next to the events file.
pub fn state_file(events_file: &Path) -> PathBuf {
    events_file
        .parent()
        .unwrap_or(Path::new("."))
        .join("pipeline.json")
}

/// Saves the state (written whole, then renamed into place), or removes the file when the
/// chain isn't running.
pub fn save(path: &Path, state: Option<&PipelineState>) -> Result<(), ConfigError> {
    let err = |e: std::io::Error| ConfigError::new(format!("{}: {e}", path.display()));
    let Some(state) = state else {
        return match fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(err(e)),
            _ => Ok(()),
        };
    };
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(err)?;
    }
    let json = serde_json::to_string_pretty(state)
        .map_err(|e| ConfigError::new(format!("pipeline state: {e}")))?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, json + "\n").map_err(err)?;
    fs::rename(&tmp, path).map_err(err)
}

/// The saved state, if a chain was running.
pub fn load(path: &Path) -> Result<Option<PipelineState>, ConfigError> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ConfigError::new(format!("{}: {e}", path.display()))),
    };
    let state: PipelineState = serde_json::from_str(&text)
        .map_err(|e| ConfigError::new(format!("{}: {e}", path.display())))?;
    if state.v != STATE_VERSION {
        return Err(ConfigError::new(format!(
            "{}: version {} (this Hakoniwa reads {STATE_VERSION})",
            path.display(),
            state.v
        )));
    }
    Ok(Some(state))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stage_prompt_runs_its_skill_on_the_input_and_passes_the_last_result_on() {
        let skills = SkillIndex::default();
        assert_eq!(
            stage_prompt(&skills, Some("tdd"), Harness::Claude, "fix login", None),
            "/tdd fix login"
        );
        assert_eq!(
            stage_prompt(
                &skills,
                Some("tdd"),
                Harness::Gemini,
                "fix login",
                Some(("spec", "Spec in docs/login.md"))
            ),
            "Use the `tdd` skill: fix login\n\nThe previous stage (spec) handed on:\nSpec in docs/login.md"
        );
        assert_eq!(
            stage_prompt(
                &skills,
                None,
                Harness::Claude,
                " fix login ",
                Some(("x", "  "))
            ),
            "fix login"
        );
    }

    #[test]
    fn a_stage_hands_on_its_result_and_its_reviews() {
        let mut s = PipelineState::new("fix login");
        s.result = Some("Spec written.\n".into());
        s.findings = vec![("Kai".into(), "Check rate limits.".into())];
        assert_eq!(
            s.stage_output(),
            "Spec written.\n\nReview by Kai:\nCheck rate limits."
        );
        assert_eq!(s.next_tag(), "pipeline:0:1");
        assert_eq!(s.next_tag(), "pipeline:0:2");
    }

    #[test]
    fn the_state_survives_a_save_and_load_and_goes_when_the_chain_ends() {
        let dir = std::env::temp_dir().join(format!("hakoniwa-pipeline-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = state_file(&dir.join(".hakoniwa/events.jsonl"));
        assert_eq!(load(&path).unwrap(), None);

        let mut s = PipelineState::new("fix login");
        s.stage = 2;
        s.phase = Phase::Review;
        s.waiting.push(Pending {
            tag: "pipeline:2:5".into(),
            agent: "kai".into(),
            prompt: "Review …".into(),
        });
        save(&path, Some(&s)).unwrap();
        assert_eq!(load(&path).unwrap(), Some(s));

        save(&path, None).unwrap();
        assert!(!path.exists());
        save(&path, None).unwrap();

        fs::write(
            &path,
            r#"{"v":9,"input":"x","stage":0,"phase":"main","outputs":[],"serial":0}"#,
        )
        .unwrap();
        assert!(load(&path).unwrap_err().to_string().contains("version 9"));
        let _ = fs::remove_dir_all(dir);
    }
}
