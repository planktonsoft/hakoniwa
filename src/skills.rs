//! Agent skills: finding them where Claude Code and Gemini CLI look, and installing one
//! copy that both can use (`hakoniwa skills add|list|remove`).
//!
//! - Claude Code reads `.claude/skills/<name>/SKILL.md` (project and `~`), and plugin skills
//!   under a plugin folder holding `.claude-plugin/plugin.json`, named `plugin:skill`.
//!   It runs them when a prompt starts with `/name`.
//! - Gemini CLI reads the same `SKILL.md` format from `.gemini/skills/` and `.agents/skills/`
//!   (project and `~`), but picks skills itself, so Hakoniwa asks for one by name.
//! - Antigravity (`agy`) reads the Gemini folders too, and in print mode expands a prompt
//!   starting with `/name` into that skill, so it gets the line as typed, like Claude.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config::{ConfigError, Harness};
use crate::flags::{Flag, Table};

/// Where a skill was found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Project,
    User,
    Plugin(String),
}

impl Source {
    pub fn label(&self) -> String {
        match self {
            Self::Project => "project".into(),
            Self::User => "user".into(),
            Self::Plugin(p) => format!("plugin {p}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    /// What you type after `/`: `tdd`, or `plugin:tdd` for a plugin's skill.
    pub name: String,
    pub description: String,
    pub source: Source,
    pub claude: bool,
    pub gemini: bool,
    /// The folder holding its `SKILL.md`: what a run gets a copy of.
    pub folder: PathBuf,
}

impl Skill {
    /// The name without a plugin prefix.
    pub fn short_name(&self) -> &str {
        self.name.rsplit(':').next().unwrap_or(&self.name)
    }

    pub fn usable_by(&self, harness: Harness) -> bool {
        match harness {
            Harness::Claude => self.claude,
            // Gemini, Antigravity, Codex, and OpenCode all read `.agents/skills/`.
            Harness::Gemini | Harness::Antigravity | Harness::Codex | Harness::OpenCode => {
                self.gemini
            }
        }
    }

    /// The prompt that runs this skill: Claude, Antigravity, and OpenCode take `/name args`;
    /// Gemini and Codex pick skills by name from `.agents/skills/`.
    pub fn prompt_for(&self, harness: Harness, args: &str) -> String {
        let args = args.trim();
        match harness {
            Harness::Gemini | Harness::Codex => {
                let ask = format!("Use the `{}` skill", self.short_name());
                if args.is_empty() {
                    format!("{ask}.")
                } else {
                    format!("{ask}: {args}")
                }
            }
            _ if args.is_empty() => format!("/{}", self.name),
            _ => format!("/{} {args}", self.name),
        }
    }
}

/// Every skill Hakoniwa found, sorted by name; one entry per name.
#[derive(Clone, Debug, Default)]
pub struct SkillIndex {
    pub skills: Vec<Skill>,
}

impl SkillIndex {
    /// Scans the project's and `home`'s skill folders and Claude's plugins.
    pub fn discover(project: &Path, home: Option<&Path>) -> Self {
        let mut found = own_skills(project, Source::Project);
        if let Some(home) = home {
            found.extend(own_skills(home, Source::User));
            found.extend(plugin_skills(&home.join(".claude/plugins")));
        }

        // One entry per name: the first place wins, and a name both harnesses see (like a
        // skill `hakoniwa skills add` put in .agents/ and linked into .claude/) is usable by both.
        let mut skills: Vec<Skill> = Vec::new();
        for skill in found {
            match skills.iter_mut().find(|s| s.name == skill.name) {
                Some(seen) => {
                    seen.claude |= skill.claude;
                    seen.gemini |= skill.gemini;
                }
                None => skills.push(skill),
            }
        }
        skills.sort_by(|a, b| a.name.cmp(&b.name));
        Self { skills }
    }

    /// The skill typed as `/name`: its full name, or a plugin skill's own name when only one
    /// plugin has a skill by that name.
    pub fn find(&self, name: &str) -> Option<&Skill> {
        if let Some(s) = self.skills.iter().find(|s| s.name == name) {
            return Some(s);
        }
        let mut short = self
            .skills
            .iter()
            .filter(|s| s.name.contains(':') && s.short_name() == name);
        match (short.next(), short.next()) {
            (Some(s), None) => Some(s),
            _ => None,
        }
    }
}

/// The skills in `base`'s own folders: Claude's, then those of the other harnesses.
fn own_skills(base: &Path, source: Source) -> Vec<Skill> {
    let dirs = [
        (".claude/skills", true),
        (".gemini/skills", false),
        (".agents/skills", false),
    ];
    let skills = dirs.into_iter().flat_map(|(dir, claude)| {
        let source = source.clone();
        let found = skills_in(&base.join(dir)).into_iter();
        found.map(move |(name, description, folder)| Skill {
            name,
            description,
            source: source.clone(),
            claude,
            gemini: !claude,
            folder,
        })
    });
    skills.collect()
}

/// The skills of the Claude plugins below `dir`.
fn plugin_skills(dir: &Path) -> Vec<Skill> {
    let plugins = plugins_in(dir).into_iter();
    let skills = plugins.flat_map(|(plugin, dir)| {
        let found = skills_below(&dir.join("skills"), 4).into_iter();
        found.map(move |(name, description, folder)| Skill {
            name: format!("{plugin}:{name}"),
            description,
            source: Source::Plugin(plugin.clone()),
            claude: true,
            gemini: false,
            folder,
        })
    });
    skills.collect()
}

/// `<dir>/<name>/SKILL.md` for each skill folder directly in `dir`.
fn skills_in(dir: &Path) -> Vec<(String, String, PathBuf)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let folder = entry.path();
        if let Some((name, description)) = read_skill(&folder) {
            out.push((name, description, folder));
        }
    }
    out
}

/// Skill folders anywhere below `dir`, at most `depth` levels down (plugins may group them).
fn skills_below(dir: &Path, depth: usize) -> Vec<(String, String, PathBuf)> {
    let mut out = Vec::new();
    if let Some((name, description)) = read_skill(dir) {
        out.push((name, description, dir.to_path_buf()));
        return out;
    }
    if depth == 0 {
        return out;
    }
    for sub in subfolders(dir) {
        out.extend(skills_below(&sub, depth - 1));
    }
    out
}

/// `(name, folder)` for each Claude plugin below `dir`: a folder with `.claude-plugin/plugin.json`.
fn plugins_in(dir: &Path) -> Vec<(String, PathBuf)> {
    fn walk(dir: &Path, depth: usize, out: &mut Vec<(String, PathBuf)>) {
        let manifest = dir.join(".claude-plugin/plugin.json");
        if let Ok(text) = fs::read_to_string(&manifest) {
            let name = serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .and_then(|v| v.get("name")?.as_str().map(str::to_string))
                .filter(|n| !n.trim().is_empty());
            if let Some(name) = name {
                out.push((name, dir.to_path_buf()));
            }
            return;
        }
        if depth == 0 {
            return;
        }
        for sub in subfolders(dir) {
            walk(&sub, depth - 1, out);
        }
    }
    let mut out = Vec::new();
    walk(dir, 6, &mut out);
    out
}

fn subfolders(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            !name.starts_with('.') && name != "node_modules"
        })
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs
}

/// The skill in `folder` (`folder/SKILL.md`): its name (from the front matter, else the
/// folder's) and description.
fn read_skill(folder: &Path) -> Option<(String, String)> {
    let text = fs::read_to_string(folder.join("SKILL.md")).ok()?;
    let (name, description) = front_matter(&text);
    let name = name
        .or_else(|| Some(folder.file_name()?.to_string_lossy().into_owned()))
        .filter(|n| valid_name(n))?;
    Some((name, description.unwrap_or_default()))
}

/// `name` and `description` from a `SKILL.md`'s `---` front matter. Handles plain, quoted
/// and folded (`>` / `|`) values.
fn front_matter(text: &str) -> (Option<String>, Option<String>) {
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return (None, None);
    }
    let block: Vec<&str> = lines.take_while(|l| l.trim() != "---").collect();
    let field = |key: &str| -> Option<String> {
        let i = block
            .iter()
            .position(|l| l.strip_prefix(key).is_some_and(|r| r.starts_with(':')))?;
        let raw = block[i][key.len() + 1..].trim();
        let value = if raw.is_empty() || raw.starts_with('>') || raw.starts_with('|') {
            block[i + 1..]
                .iter()
                .take_while(|l| l.starts_with(' ') || l.starts_with('\t') || l.is_empty())
                .map(|l| l.trim())
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            let unquoted = raw
                .strip_prefix('"')
                .and_then(|r| r.strip_suffix('"'))
                .or_else(|| raw.strip_prefix('\'').and_then(|r| r.strip_suffix('\'')));
            unquoted.unwrap_or(raw).to_string()
        };
        Some(value).filter(|v| !v.is_empty())
    };
    (field("name"), field("description"))
}

/// A skill name Hakoniwa will use as a folder name and after `/`.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

// ---------------------------------------------------------------------------
// hakoniwa skills add | list | remove
// ---------------------------------------------------------------------------

/// Marks a skill folder Hakoniwa installed, holding where it came from. Its own skills can be
/// updated and removed; anything else is the user's and is left alone without `--force`.
const MARKER: &str = ".hakoniwa-skill";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkillsCommand {
    Add { source: String, only: Vec<String> },
    List,
    Remove { name: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillsOptions {
    pub command: SkillsCommand,
    /// Install into `~` instead of the project.
    pub global: bool,
    pub force: bool,
}

#[derive(Default)]
struct SkillsArgs {
    global: bool,
    force: bool,
    only: Vec<String>,
    words: Vec<String>,
}

const FLAGS: Table<SkillsArgs> = Table {
    kind: "skills flag",
    word: Some(|o, word| {
        o.words.push(word);
        Ok(())
    }),
    flags: &[
        Flag::on(&["--global", "-g"], |o| o.global = true),
        Flag::on(&["--force", "-f"], |o| o.force = true),
        Flag::value(&["--skill", "-s"], |o, name| {
            o.only.push(name);
            Ok(())
        }),
    ],
};

pub fn parse_args(args: &[String]) -> Result<SkillsOptions, ConfigError> {
    let mut opts = SkillsArgs::default();
    FLAGS.parse(args, &mut opts)?;
    Ok(SkillsOptions {
        command: parse_command(&opts.words, opts.only)?,
        global: opts.global,
        force: opts.force,
    })
}

fn parse_command(words: &[String], only: Vec<String>) -> Result<SkillsCommand, ConfigError> {
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    match words[..] {
        ["add", source] => Ok(SkillsCommand::Add {
            source: source.to_string(),
            only,
        }),
        ["list"] => Ok(SkillsCommand::List),
        ["remove", name] => Ok(SkillsCommand::Remove {
            name: name.to_string(),
        }),
        _ => Err(ConfigError::new(
            "usage: hakoniwa skills add <git-url|path> | list | remove <name>",
        )),
    }
}

/// Runs a `hakoniwa skills` command against `project` (or `home` with `--global`) and
/// returns what to print.
pub fn run(
    opts: &SkillsOptions,
    project: &Path,
    home: Option<&Path>,
) -> Result<String, ConfigError> {
    let base = crate::connect::base_folder(opts.global, project, home)?;
    match &opts.command {
        SkillsCommand::Add { source, only } => add(base, source, only, opts.force),
        SkillsCommand::List => Ok(list(&SkillIndex::discover(project, home))),
        SkillsCommand::Remove { name } => remove(base, name, opts.force),
    }
}

fn is_git_url(source: &str) -> bool {
    ["https://", "http://", "git@", "ssh://", "git://", "file://"]
        .iter()
        .any(|p| source.starts_with(p))
        || source.ends_with(".git")
}

fn add(base: &Path, source: &str, only: &[String], force: bool) -> Result<String, ConfigError> {
    let from = fetch(source)?;
    let found = pick_skills(from.path(), source, only)?;
    // Check everything before changing anything.
    for (name, _) in found.iter().filter(|_| !force) {
        check_replaceable(base, name)?;
    }
    found
        .iter()
        .map(|(name, folder)| install_shared(base, name, folder, source))
        .collect()
}

/// Where the skills to add are.
enum Fetched {
    Folder(PathBuf),
    /// A clone in a temporary folder that goes away afterwards.
    Clone(TempDir),
}

impl Fetched {
    fn path(&self) -> &Path {
        match self {
            Self::Folder(path) => path,
            Self::Clone(tmp) => &tmp.0,
        }
    }
}

fn fetch(source: &str) -> Result<Fetched, ConfigError> {
    let path = PathBuf::from(source);
    if is_git_url(source) && !path.exists() {
        return clone(source).map(Fetched::Clone);
    }
    if !path.is_dir() {
        return Err(ConfigError::new(format!(
            "'{source}' is neither a folder nor a git URL"
        )));
    }
    Ok(Fetched::Folder(path))
}

fn clone(url: &str) -> Result<TempDir, ConfigError> {
    let tmp = TempDir(std::env::temp_dir().join(format!(
        "hakoniwa-skills-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    )));
    let status = Command::new("git")
        .args(["clone", "--quiet", "--depth", "1", url])
        .arg(&tmp.0)
        .status()
        .map_err(|e| ConfigError::new(format!("couldn't run git: {e}")))?;
    if !status.success() {
        return Err(ConfigError::new(format!("git clone {url} failed")));
    }
    Ok(tmp)
}

/// The skills in `root`: those named in `only`, or all of them when it is empty.
fn pick_skills(
    root: &Path,
    source: &str,
    only: &[String],
) -> Result<Vec<(String, PathBuf)>, ConfigError> {
    let mut found = skill_folders(root, 5);
    if let Some(name) = only.iter().find(|o| !found.iter().any(|(n, _)| n == *o)) {
        return Err(ConfigError::new(format!(
            "no skill named '{name}' in {source}"
        )));
    }
    found.retain(|(n, _)| only.is_empty() || only.contains(n));
    if found.is_empty() {
        return Err(ConfigError::new(format!(
            "no skills (folders with a SKILL.md) in {source}"
        )));
    }
    Ok(found)
}

/// An error when installing `name` would replace something Hakoniwa didn't put there.
fn check_replaceable(base: &Path, name: &str) -> Result<(), ConfigError> {
    let (shared, claude) = install_paths(base, name);
    if shared.exists() && !is_ours(&shared) {
        return Err(ConfigError::new(format!(
            "{} already exists and wasn't installed by Hakoniwa; pass --force to replace it",
            shared.display()
        )));
    }
    if claude.symlink_metadata().is_ok() && !links_to(&claude, &shared) {
        return Err(ConfigError::new(format!(
            "{} already exists; pass --force to replace it",
            claude.display()
        )));
    }
    Ok(())
}

/// Hakoniwa installed this skill folder.
fn is_ours(folder: &Path) -> bool {
    folder.join(MARKER).is_file()
}

/// Installs one skill for every harness, and returns the line that says so.
fn install_shared(
    base: &Path,
    name: &str,
    folder: &Path,
    source: &str,
) -> Result<String, ConfigError> {
    let (shared, claude) = install_paths(base, name);
    let done = if is_ours(&shared) {
        "Updated"
    } else {
        "Installed"
    };
    replace_copy(folder, &shared, source)?;
    link_for_claude(&claude, &shared)?;
    Ok(format!(
        "{done} {name}: {} (Gemini) and {} (Claude)\n",
        shared.display(),
        claude.display()
    ))
}

fn link_for_claude(claude: &Path, shared: &Path) -> Result<(), ConfigError> {
    if links_to(claude, shared) {
        return Ok(());
    }
    remove_path(claude)?;
    link_dir(shared, claude)
}

/// Puts a copy of the skill in `folder` at `dest`, marked as ours and as coming from `origin`.
fn replace_copy(folder: &Path, dest: &Path, origin: &str) -> Result<(), ConfigError> {
    remove_path(dest)?;
    copy_dir(folder, dest)?;
    fs::write(dest.join(MARKER), format!("{origin}\n")).map_err(io_err(dest))
}

fn remove(base: &Path, name: &str, force: bool) -> Result<String, ConfigError> {
    let (shared, claude) = install_paths(base, name);
    check_removable(&shared, name, force)?;
    let link = remove_link(&claude, &shared)?;
    remove_path(&shared)?;
    Ok(format!("Removed {}\n{link}", shared.display()))
}

fn check_removable(shared: &Path, name: &str, force: bool) -> Result<(), ConfigError> {
    if !valid_name(name) {
        return Err(ConfigError::new(format!("'{name}' isn't a skill name")));
    }
    if !shared.exists() {
        return Err(ConfigError::new(format!(
            "no skill '{name}' in {}",
            shared.parent().unwrap_or(shared).display()
        )));
    }
    if !force && !is_ours(shared) {
        return Err(ConfigError::new(format!(
            "{} wasn't installed by Hakoniwa; pass --force to remove it anyway",
            shared.display()
        )));
    }
    Ok(())
}

/// Removes Claude's link to the skill, and says what happened to it.
fn remove_link(claude: &Path, shared: &Path) -> Result<String, ConfigError> {
    if links_to(claude, shared) {
        remove_path(claude)?;
        return Ok(format!("Removed {}\n", claude.display()));
    }
    if claude.symlink_metadata().is_ok() {
        return Ok(format!(
            "Left {} alone: it isn't the link Hakoniwa made\n",
            claude.display()
        ));
    }
    Ok(String::new())
}

fn list(index: &SkillIndex) -> String {
    if index.skills.is_empty() {
        return "No skills found. Add some with: hakoniwa skills add <git-url|path>\n".into();
    }
    let width = index.skills.iter().map(|s| s.name.len()).max().unwrap_or(0);
    index.skills.iter().map(|s| list_line(s, width)).collect()
}

fn list_line(skill: &Skill, width: usize) -> String {
    let who = match (skill.claude, skill.gemini) {
        (true, true) => "claude+gemini",
        (true, false) => "claude",
        _ => "gemini",
    };
    let mut description: String = skill.description.chars().take(70).collect();
    if description.len() < skill.description.len() {
        description.push('…');
    }
    format!(
        "/{:<width$}  {who:<13}  {:<10}  {description}\n",
        skill.name,
        skill.source.label()
    )
}

/// What getting an agent's `skills` into a run's folder did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunSkills {
    /// Copied in for the first time.
    pub installed: Vec<String>,
    /// Copied again: the source changed since the last copy.
    pub updated: Vec<String>,
    /// Left as they were: a folder of that name that Hakoniwa didn't install, relative to
    /// the run's folder.
    pub kept: Vec<(String, PathBuf)>,
    /// Hakoniwa's copies in the run's folder, as git exclude patterns (`/.claude/skills/tdd/`).
    pub copies: Vec<String>,
}

impl RunSkills {
    /// Notes a copy of `skill`, which replaced an older one of ours or is new.
    fn note_copy(&mut self, skill: &str, replaced: bool) {
        let done = if replaced {
            &mut self.updated
        } else {
            &mut self.installed
        };
        done.push(skill.to_string());
    }
}

/// Where `harness` reads a folder's skills, relative to that folder.
pub fn run_skills_dir(harness: Harness) -> &'static str {
    match harness {
        Harness::Claude => ".claude/skills",
        // Gemini CLI, Antigravity, Codex, and OpenCode read `.agents/skills/`.
        Harness::Gemini | Harness::Antigravity | Harness::Codex | Harness::OpenCode => {
            ".agents/skills"
        }
    }
}

/// Makes the skills `names` usable by a `harness` run working in `run_dir`, before it starts.
///
/// A skill the harness already sees from there (a Claude plugin for Claude, a user skill
/// in its folder, a project skill when the run is in the project) is left where it is.
/// Any other is copied into the harness's skill folder in `run_dir`, with the same
/// ownership marker `hakoniwa skills add` uses. A folder of that name without the marker
/// is never touched; a marked copy is replaced when its source changed.
pub fn install_for_run(
    index: &SkillIndex,
    project: &Path,
    run_dir: &Path,
    harness: Harness,
    names: &[String],
) -> Result<RunSkills, ConfigError> {
    let skills = find_all(index, names)?;
    let in_project = same_dir(run_dir, project);
    let mut out = RunSkills::default();
    for skill in skills {
        if !sees(skill, harness, in_project) {
            install_copy(skill, run_dir, harness, &mut out)?;
        }
    }
    Ok(out)
}

/// The skills called `names`, or an error naming those Hakoniwa can't find.
fn find_all<'a>(index: &'a SkillIndex, names: &[String]) -> Result<Vec<&'a Skill>, ConfigError> {
    let missing: Vec<String> = names
        .iter()
        .filter(|n| index.find(n).is_none())
        .map(|n| format!("'{n}'"))
        .collect();
    if missing.is_empty() {
        return Ok(names.iter().filter_map(|n| index.find(n)).collect());
    }
    let s = if missing.len() == 1 { "" } else { "s" };
    Err(ConfigError::new(format!(
        "skill{s} {} not found: Hakoniwa looked in .claude/skills, .agents/skills and \
         .gemini/skills (in the project and your home folder) and in Claude's plugins; \
         install it with `hakoniwa skills add` or Claude's /plugin",
        missing.join(", ")
    )))
}

/// Whether a `harness` run finds `skill` by itself, where it is.
fn sees(skill: &Skill, harness: Harness, in_project: bool) -> bool {
    match skill.source {
        Source::Plugin(_) => harness == Harness::Claude,
        Source::User => skill.usable_by(harness),
        Source::Project => in_project && skill.usable_by(harness),
    }
}

/// Copies `skill` to where `harness` reads skills in `run_dir`, and notes in `out` what was
/// done.
fn install_copy(
    skill: &Skill,
    run_dir: &Path,
    harness: Harness,
    out: &mut RunSkills,
) -> Result<(), ConfigError> {
    let short = skill.short_name();
    let rel = Path::new(run_skills_dir(harness)).join(short);
    let dest = run_dir.join(&rel);
    let ours = is_ours(&dest);
    if !ours && dest.symlink_metadata().is_ok() {
        out.kept.push((short.to_string(), rel));
        return Ok(());
    }
    out.copies.push(format!("/{}/", rel.display()));
    if same_content(&skill.folder, &dest) {
        return Ok(());
    }
    let origin = format!("{} from {}", skill.name, skill.folder.display());
    replace_copy(&skill.folder, &dest, &origin)?;
    out.note_copy(short, ours);
    Ok(())
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// `copy` holds what `copy_dir` would copy from `source`, byte for byte.
fn same_content(source: &Path, copy: &Path) -> bool {
    fn files(dir: &Path, rel: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) -> bool {
        let Ok(entries) = fs::read_dir(dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if is_left_out(&name) {
                continue;
            }
            let path = entry.path();
            if path.is_dir() {
                if !files(&path, &rel.join(&name), out) {
                    return false;
                }
            } else if path.is_file() {
                match fs::read(&path) {
                    Ok(bytes) => out.push((rel.join(&name), bytes)),
                    Err(_) => return false,
                }
            }
        }
        true
    }
    let (mut a, mut b) = (Vec::new(), Vec::new());
    if !files(source, Path::new(""), &mut a) || !files(copy, Path::new(""), &mut b) {
        return false;
    }
    a.sort();
    b.sort();
    a == b
}

/// `(<base>/.agents/skills/<name>, <base>/.claude/skills/<name>)`.
fn install_paths(base: &Path, name: &str) -> (PathBuf, PathBuf) {
    (
        base.join(".agents/skills").join(name),
        base.join(".claude/skills").join(name),
    )
}

/// `(name, folder)` for each skill in `root`: `root` itself, or folders below it. The first
/// of a name wins.
fn skill_folders(root: &Path, depth: usize) -> Vec<(String, PathBuf)> {
    let mut seen = HashSet::new();
    skills_below(root, depth)
        .into_iter()
        .filter(|(name, _, _)| seen.insert(name.clone()))
        .map(|(name, _, folder)| (name, folder))
        .collect()
}

/// `link` is a symlink to `target` (as `link_dir` makes it).
fn links_to(link: &Path, target: &Path) -> bool {
    let Ok(dest) = fs::read_link(link) else {
        return false;
    };
    let dest = link.parent().map_or(dest.clone(), |p| p.join(&dest));
    match (dest.canonicalize(), target.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Links `link` to `target` with a relative path, so the pair can move together.
fn link_dir(target: &Path, link: &Path) -> Result<(), ConfigError> {
    let parent = link.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent).map_err(io_err(parent))?;
    #[cfg(unix)]
    {
        let rel = relative_to(target, parent);
        std::os::unix::fs::symlink(&rel, link).map_err(io_err(link))
    }
    #[cfg(not(unix))]
    {
        copy_dir(target, link)
    }
}

/// `target` as seen from the folder `from` (both under the same base).
fn relative_to(target: &Path, from: &Path) -> PathBuf {
    let t: Vec<_> = target.components().collect();
    let f: Vec<_> = from.components().collect();
    let common = t.iter().zip(&f).take_while(|(a, b)| a == b).count();
    let mut rel = PathBuf::new();
    for _ in common..f.len() {
        rel.push("..");
    }
    for c in &t[common..] {
        rel.push(c);
    }
    rel
}

fn copy_dir(from: &Path, to: &Path) -> Result<(), ConfigError> {
    fs::create_dir_all(to).map_err(io_err(to))?;
    let entries = fs::read_dir(from).map_err(io_err(from))?.flatten();
    for name in entries.map(|e| e.file_name()).filter(|n| !is_left_out(n)) {
        copy_entry(&from.join(&name), &to.join(&name))?;
    }
    Ok(())
}

/// What isn't part of a skill: git's data, and our marker.
fn is_left_out(name: &OsStr) -> bool {
    name == ".git" || name == MARKER
}

/// Copies a file or folder. A symlink is followed: a skill's link may point outside the
/// source we are copying.
fn copy_entry(src: &Path, dst: &Path) -> Result<(), ConfigError> {
    if src.is_dir() {
        return copy_dir(src, dst);
    }
    if src.is_file() {
        fs::copy(src, dst).map_err(io_err(src))?;
    }
    Ok(())
}

/// Removes a file, a symlink (not what it points to) or a folder, if there is one.
fn remove_path(path: &Path) -> Result<(), ConfigError> {
    let Ok(meta) = path.symlink_metadata() else {
        return Ok(());
    };
    let result = if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    result.map_err(io_err(path))
}

fn io_err(path: &Path) -> impl Fn(std::io::Error) -> ConfigError + '_ {
    move |e| ConfigError::new(format!("{}: {e}", path.display()))
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("hakoniwa-skills-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn skill(dir: &Path, name: &str, description: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\nDo it.\n"),
        )
        .unwrap();
    }

    /// A project with a Claude skill `tdd`, a home with a plugin skill `pocock:grill`, and
    /// an empty folder for runs to work in.
    fn run_setup(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = tmp(tag);
        let (project, home, wt) = (root.join("project"), root.join("home"), root.join("wt"));
        skill(&project.join(".claude/skills/tdd"), "tdd", "Test first");
        let plugin = home.join(".claude/plugins/cache/market/pocock/1.0");
        fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
        fs::write(
            plugin.join(".claude-plugin/plugin.json"),
            r#"{"name":"pocock"}"#,
        )
        .unwrap();
        skill(&plugin.join("skills/grill"), "grill", "Ask hard questions");
        fs::create_dir_all(plugin.join("skills/grill/refs")).unwrap();
        fs::write(plugin.join("skills/grill/refs/q.md"), "Why?").unwrap();
        fs::create_dir_all(&wt).unwrap();
        (project, home, wt)
    }

    fn install(
        project: &Path,
        home: &Path,
        dir: &Path,
        harness: Harness,
        names: &[&str],
    ) -> Result<RunSkills, ConfigError> {
        let index = SkillIndex::discover(project, Some(home));
        let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        install_for_run(&index, project, dir, harness, &names)
    }

    #[test]
    fn a_run_gets_copies_of_the_skills_its_harness_cant_see_where_it_runs() {
        let (project, home, wt) = run_setup("run-install");
        // A Claude agent in a worktree: the project's skill is copied in, the plugin's isn't.
        let done = install(
            &project,
            &home,
            &wt,
            Harness::Claude,
            &["tdd", "pocock:grill"],
        )
        .unwrap();
        assert_eq!(done.installed, ["tdd"]);
        assert_eq!(done.copies, ["/.claude/skills/tdd/"]);
        assert!(wt.join(".claude/skills/tdd/SKILL.md").is_file());
        let marker = fs::read_to_string(wt.join(".claude/skills/tdd").join(MARKER)).unwrap();
        assert!(marker.starts_with("tdd from "), "{marker}");
        assert!(
            !wt.join(".claude/skills/grill").exists(),
            "Claude sees its plugins"
        );

        // Nothing changed: nothing copied, and the copy is still Hakoniwa's.
        let again = install(&project, &home, &wt, Harness::Claude, &["tdd"]).unwrap();
        assert_eq!((again.installed.len(), again.updated.len()), (0, 0));
        assert_eq!(again.copies, ["/.claude/skills/tdd/"]);

        // The source changed: the copy follows.
        skill(
            &project.join(".claude/skills/tdd"),
            "tdd",
            "Test first, always",
        );
        let changed = install(&project, &home, &wt, Harness::Claude, &["tdd"]).unwrap();
        assert_eq!(changed.updated, ["tdd"]);
        let text = fs::read_to_string(wt.join(".claude/skills/tdd/SKILL.md")).unwrap();
        assert!(text.contains("Test first, always"));

        // An Antigravity agent gets the plugin's skill (by its short name), files and all.
        let agy = install(&project, &home, &wt, Harness::Antigravity, &["grill"]).unwrap();
        assert_eq!(agy.installed, ["grill"]);
        assert_eq!(
            fs::read_to_string(wt.join(".agents/skills/grill/refs/q.md")).unwrap(),
            "Why?"
        );
    }

    #[test]
    fn a_run_in_the_project_uses_its_skills_where_they_are() {
        let (project, home, _) = run_setup("run-in-project");
        let done = install(
            &project,
            &home,
            &project,
            Harness::Claude,
            &["tdd", "grill"],
        )
        .unwrap();
        assert_eq!(done, RunSkills::default());
        // A Gemini agent there doesn't read .claude/skills: it gets a copy.
        let gem = install(&project, &home, &project, Harness::Gemini, &["tdd"]).unwrap();
        assert_eq!(gem.installed, ["tdd"]);
        assert!(project.join(".agents/skills/tdd/SKILL.md").is_file());
    }

    #[test]
    fn a_skill_folder_hakoniwa_didnt_install_is_left_alone() {
        let (project, home, wt) = run_setup("run-keep");
        let mine = wt.join(".agents/skills/grill");
        fs::create_dir_all(&mine).unwrap();
        fs::write(mine.join("SKILL.md"), "my own").unwrap();
        let done = install(&project, &home, &wt, Harness::Antigravity, &["grill"]).unwrap();
        assert_eq!(
            done.kept,
            [("grill".to_string(), PathBuf::from(".agents/skills/grill"))]
        );
        assert!(done.installed.is_empty() && done.copies.is_empty());
        assert_eq!(fs::read_to_string(mine.join("SKILL.md")).unwrap(), "my own");
    }

    #[test]
    fn a_skill_hakoniwa_cant_find_is_named() {
        let (project, home, wt) = run_setup("run-missing");
        let err = install(
            &project,
            &home,
            &wt,
            Harness::Claude,
            &["tdd", "nope", "gone"],
        )
        .unwrap_err()
        .to_string();
        assert!(err.starts_with("skills 'nope', 'gone' not found"), "{err}");
        assert!(err.contains("Claude's plugins") && err.contains("hakoniwa skills add"));
        assert!(!wt.join(".claude/skills/tdd").exists(), "nothing copied");
    }

    #[test]
    fn front_matter_reads_plain_quoted_and_folded_values() {
        let (n, d) = front_matter("---\nname: tdd\ndescription: \"Red, green: refactor\"\n---\n");
        assert_eq!(
            (n.as_deref(), d.as_deref()),
            (Some("tdd"), Some("Red, green: refactor"))
        );
        let (n, d) =
            front_matter("---\nname: 'x'\ndescription: >\n  Two\n  lines\nother: 1\n---\n");
        assert_eq!((n.as_deref(), d.as_deref()), (Some("x"), Some("Two lines")));
        assert_eq!(front_matter("no front matter"), (None, None));
    }

    #[test]
    fn discovery_finds_claude_gemini_and_plugin_skills() {
        let root = tmp("discover");
        let (project, home) = (root.join("project"), root.join("home"));
        skill(&project.join(".claude/skills/tdd"), "tdd", "Test first");
        skill(
            &project.join(".agents/skills/tdd"),
            "tdd",
            "Test first (shared)",
        );
        skill(&project.join(".gemini/skills/qa"), "qa", "Check it");
        skill(&home.join(".claude/skills/notes"), "notes", "Take notes");
        // A plugin, with skills grouped one level down, and a folder that isn't a skill.
        let plugin = home.join(".claude/plugins/cache/market/pocock/1.0");
        fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
        fs::write(
            plugin.join(".claude-plugin/plugin.json"),
            r#"{"name":"pocock"}"#,
        )
        .unwrap();
        skill(
            &plugin.join("skills/engineering/grill"),
            "grill",
            "Ask hard questions",
        );
        fs::create_dir_all(project.join(".claude/skills/empty")).unwrap();

        let index = SkillIndex::discover(&project, Some(&home));
        let names: Vec<_> = index.skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["notes", "pocock:grill", "qa", "tdd"]);

        let tdd = index.find("tdd").unwrap();
        assert!(tdd.claude && tdd.gemini, "seen by both harnesses");
        assert_eq!(tdd.description, "Test first");
        assert_eq!(tdd.source, Source::Project);
        let qa = index.find("qa").unwrap();
        assert!(!qa.claude && qa.gemini);
        let grill = index.find("grill").expect("a plugin skill by its own name");
        assert_eq!(grill.name, "pocock:grill");
        assert_eq!(grill.source, Source::Plugin("pocock".into()));
        assert_eq!(index.find("notes").unwrap().source, Source::User);
        assert!(index.find("nope").is_none());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_short_name_two_plugins_share_needs_the_full_name() {
        let mk = |plugin: &str| Skill {
            name: format!("{plugin}:review"),
            description: String::new(),
            source: Source::Plugin(plugin.into()),
            claude: true,
            gemini: false,
            folder: std::path::PathBuf::new(),
        };
        let index = SkillIndex {
            skills: vec![mk("a"), mk("b")],
        };
        assert!(index.find("review").is_none());
        assert_eq!(index.find("b:review").unwrap().name, "b:review");
    }

    #[test]
    fn prompts_name_the_skill_the_way_each_harness_runs_it() {
        let s = Skill {
            name: "pocock:tdd".into(),
            description: String::new(),
            source: Source::Plugin("pocock".into()),
            claude: true,
            gemini: true,
            folder: std::path::PathBuf::new(),
        };
        assert_eq!(
            s.prompt_for(Harness::Claude, " add a parser "),
            "/pocock:tdd add a parser"
        );
        assert_eq!(s.prompt_for(Harness::Claude, ""), "/pocock:tdd");
        assert_eq!(
            s.prompt_for(Harness::Gemini, "add a parser"),
            "Use the `tdd` skill: add a parser"
        );
        assert_eq!(s.prompt_for(Harness::Gemini, ""), "Use the `tdd` skill.");
        assert_eq!(
            s.prompt_for(Harness::Antigravity, "add a parser"),
            "/pocock:tdd add a parser"
        );
    }

    #[test]
    fn antigravity_uses_the_skills_gemini_can_see() {
        let skill = |claude: bool| Skill {
            name: "tdd".into(),
            description: String::new(),
            source: Source::Project,
            claude,
            gemini: !claude,
            folder: std::path::PathBuf::new(),
        };
        assert!(skill(false).usable_by(Harness::Antigravity));
        assert!(!skill(true).usable_by(Harness::Antigravity));
    }

    fn opts(command: SkillsCommand, force: bool) -> SkillsOptions {
        SkillsOptions {
            command,
            global: false,
            force,
        }
    }

    fn add_cmd(source: &Path) -> SkillsCommand {
        SkillsCommand::Add {
            source: source.display().to_string(),
            only: Vec::new(),
        }
    }

    #[test]
    fn add_installs_once_for_both_harnesses_and_remove_takes_it_away() {
        let root = tmp("add");
        let (project, src) = (root.join("project"), root.join("src"));
        skill(&src.join("skills/tdd"), "tdd", "Test first");
        fs::write(src.join("skills/tdd/notes.md"), "extra").unwrap();
        skill(&src.join("skills/qa"), "qa", "Check it");
        fs::create_dir_all(&project).unwrap();

        let out = run(&opts(add_cmd(&src), false), &project, None).unwrap();
        assert!(
            out.contains("Installed tdd") && out.contains("Installed qa"),
            "{out}"
        );
        let shared = project.join(".agents/skills/tdd");
        assert_eq!(
            fs::read_to_string(shared.join("notes.md")).unwrap(),
            "extra"
        );
        let link = project.join(".claude/skills/tdd");
        assert_eq!(
            fs::read_link(&link).unwrap(),
            Path::new("../../.agents/skills/tdd")
        );
        let index = SkillIndex::discover(&project, None);
        let tdd = index.find("tdd").unwrap();
        assert!(tdd.claude && tdd.gemini);

        // Adding again updates Hakoniwa's own copy without --force.
        let out = run(&opts(add_cmd(&src), false), &project, None).unwrap();
        assert!(out.contains("Updated tdd"), "{out}");

        let out = run(
            &opts(SkillsCommand::Remove { name: "tdd".into() }, false),
            &project,
            None,
        )
        .unwrap();
        assert!(out.contains("Removed"), "{out}");
        assert!(!shared.exists() && link.symlink_metadata().is_err());
        assert!(project.join(".agents/skills/qa").exists(), "only tdd goes");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn add_never_replaces_the_users_own_skill_without_force() {
        let root = tmp("force");
        let (project, src) = (root.join("project"), root.join("src"));
        skill(&src, "tdd", "Theirs");
        skill(&project.join(".claude/skills/tdd"), "tdd", "Mine");

        let err = run(&opts(add_cmd(&src), false), &project, None).unwrap_err();
        assert!(err.to_string().contains("--force"), "{err}");
        let mine = project.join(".claude/skills/tdd/SKILL.md");
        assert!(fs::read_to_string(&mine).unwrap().contains("Mine"));
        assert!(
            !project.join(".agents/skills/tdd").exists(),
            "nothing changed"
        );

        // Nor removes a skill it didn't install.
        skill(&project.join(".agents/skills/own"), "own", "Mine too");
        let err = run(
            &opts(SkillsCommand::Remove { name: "own".into() }, false),
            &project,
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("--force"));
        assert!(project.join(".agents/skills/own").exists());

        run(&opts(add_cmd(&src), true), &project, None).unwrap();
        assert!(links_to(
            &project.join(".claude/skills/tdd"),
            &project.join(".agents/skills/tdd")
        ));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn add_can_pick_skills_and_says_what_it_did_not_find() {
        let root = tmp("pick");
        let (project, src) = (root.join("project"), root.join("src"));
        skill(&src.join("a"), "a", "A");
        skill(&src.join("b"), "b", "B");
        let pick = |only: &[&str]| SkillsCommand::Add {
            source: src.display().to_string(),
            only: only.iter().map(|s| s.to_string()).collect(),
        };
        run(&opts(pick(&["b"]), false), &project, None).unwrap();
        assert!(!project.join(".agents/skills/a").exists());
        assert!(project.join(".agents/skills/b").exists());
        let err = run(&opts(pick(&["zzz"]), false), &project, None).unwrap_err();
        assert!(err.to_string().contains("no skill named 'zzz'"));
        let err = run(&opts(add_cmd(&root.join("missing")), false), &project, None).unwrap_err();
        assert!(err.to_string().contains("neither a folder nor a git URL"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn add_clones_a_git_repository() {
        let root = tmp("git");
        let (project, repo) = (root.join("project"), root.join("repo"));
        skill(&repo.join("skills/tdd"), "tdd", "Test first");
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .args(["-c", "user.email=t@t", "-c", "user.name=t"])
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "skills"]);
        let url = format!("file://{}", repo.display());
        let out = run(
            &opts(
                SkillsCommand::Add {
                    source: url.clone(),
                    only: Vec::new(),
                },
                false,
            ),
            &project,
            None,
        )
        .unwrap();
        assert!(out.contains("Installed tdd"), "{out}");
        let marker = fs::read_to_string(project.join(".agents/skills/tdd").join(MARKER)).unwrap();
        assert_eq!(marker.trim(), url);
        assert!(!project.join(".agents/skills/tdd/.git").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn remove_leaves_claudes_own_skill_and_refuses_what_it_didnt_install() {
        let base = tmp("remove");
        let shared = base.join(".agents/skills/tdd");
        let claude = base.join(".claude/skills/tdd");
        skill(&shared, "tdd", "Shared");
        skill(&claude, "tdd", "Claude's own");
        let err = |name: &str| remove(&base, name, false).unwrap_err().to_string();
        assert!(err("../tdd").contains("isn't a skill name"));
        assert!(err("qa").contains("no skill 'qa'"));
        assert!(err("tdd").contains("wasn't installed by Hakoniwa"));
        assert!(shared.exists());

        let out = remove(&base, "tdd", true).unwrap();
        assert!(out.contains("it isn't the link Hakoniwa made"), "{out}");
        assert!(!shared.exists() && claude.join("SKILL.md").is_file());
        // Without a link or a folder for Claude there is nothing more to say.
        fs::remove_dir_all(&claude).unwrap();
        skill(&shared, "tdd", "Shared");
        let out = remove(&base, "tdd", true).unwrap();
        assert_eq!(out, format!("Removed {}\n", shared.display()));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn list_says_who_can_use_a_skill_and_where_it_is_from() {
        let skill = |name: &str, claude, gemini, source, description: &str| Skill {
            name: name.into(),
            description: description.into(),
            source,
            claude,
            gemini,
            folder: PathBuf::new(),
        };
        let long = "é".repeat(71);
        let index = SkillIndex {
            skills: vec![
                skill("both", true, true, Source::Project, "Short"),
                skill("g", false, true, Source::User, &long),
                skill("p:c", true, false, Source::Plugin("p".into()), ""),
            ],
        };
        let want = format!(
            "/both  claude+gemini  project     Short\n\
             /g     gemini         user        {}…\n\
             /p:c   claude         plugin p    \n",
            "é".repeat(70)
        );
        assert_eq!(list(&index), want);
        assert!(list(&SkillIndex::default()).starts_with("No skills found"));
    }

    #[cfg(unix)]
    #[test]
    fn a_copy_follows_the_skills_links() {
        let root = tmp("links");
        let from = root.join("skill");
        skill(&from, "tdd", "Test first");
        fs::create_dir_all(from.join(".git")).unwrap();
        fs::create_dir_all(root.join("outside")).unwrap();
        fs::write(root.join("outside/a.txt"), "a").unwrap();
        let link = |target: &str, name: &str| {
            std::os::unix::fs::symlink(root.join(target), from.join(name)).unwrap();
        };
        link("outside", "folder");
        link("outside/a.txt", "file.txt");
        link("nowhere", "broken");

        let to = root.join("copy");
        copy_dir(&from, &to).unwrap();
        for file in ["folder/a.txt", "file.txt"] {
            assert_eq!(fs::read_to_string(to.join(file)).unwrap(), "a", "{file}");
            assert!(!to.join(file).is_symlink(), "{file}");
        }
        assert!(to.join("broken").symlink_metadata().is_err());
        assert!(!to.join(".git").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_cli_reads_add_list_and_remove() {
        let a = |s: &[&str]| parse_args(&s.iter().map(|x| x.to_string()).collect::<Vec<_>>());
        assert_eq!(
            a(&["add", "https://x/y.git", "--global", "--skill", "tdd"]).unwrap(),
            SkillsOptions {
                command: SkillsCommand::Add {
                    source: "https://x/y.git".into(),
                    only: vec!["tdd".into()]
                },
                global: true,
                force: false
            }
        );
        assert_eq!(a(&["list"]).unwrap().command, SkillsCommand::List);
        assert_eq!(
            a(&["remove", "tdd", "--force"]).unwrap(),
            SkillsOptions {
                command: SkillsCommand::Remove { name: "tdd".into() },
                global: false,
                force: true
            }
        );
        assert!(a(&["add"]).is_err());
        assert!(a(&["list", "--nope"]).is_err());
    }
}
