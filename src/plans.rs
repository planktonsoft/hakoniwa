//! Local tickets (#201): with `[studio] tickets = "local"`, a `per_ticket` stage works the
//! ticket files under `plans_dir`, as the `to-spec` and `to-tickets` skills write them:
//!
//! ```text
//! .scratch/<feature>/spec.md
//! .scratch/<feature>/issues/01-parse-timeout.md
//! ```
//!
//! Reading and choosing tickets is pure: [`Plan::read`] turns a feature's files into tickets,
//! [`named`] says which of them the pipeline's input is about, and [`Plan::choose`] picks and
//! orders those to work. [`list`] reads the files and [`get_ready`] keeps them out of git; the
//! app core asks for both, and [`Keeper`] does the latter off the UI thread. Once a ticket's
//! pull request is open, [`mark_shipped`] says so in its file. Whether an open blocker keeps a
//! chosen ticket from starting is [`crate::guards::startable`]'s to say, as for issues.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc;

use crate::forge::Forge;
use crate::guards::Skip;
use crate::pipeline::{LocalTicket, OpenBlockers, Ticket, TicketRef};
use crate::tickets::{READY_LABEL, TicketList};

/// What some editors start a file with. It says nothing.
const BOM: char = '\u{feff}';

/// The longest name a feature may have.
const MAX_FEATURE: usize = 64;

/// A feature's name, which is also its folder's: lower-case letters, digits and `-`, starting
/// with a letter or digit. It goes into paths and branch names as it is.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Feature(String);

impl Feature {
    pub fn parse(name: &str) -> Option<Self> {
        let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
        let fits = name.len() <= MAX_FEATURE
            && name.bytes().next().is_some_and(plain)
            && name.bytes().all(|b| plain(b) || b == b'-');
        fits.then(|| Self(name.to_string()))
    }
}

impl fmt::Display for Feature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What a ticket file's `Status:` line says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Ready,
    NeedsTriage,
    NeedsInfo,
    ReadyForHuman,
    Wontfix,
    /// Its pull request is open, but not merged yet.
    Shipped,
    Done,
    Closed,
}

const STATUSES: [(&str, Status); 8] = [
    (READY_LABEL, Status::Ready),
    ("needs-triage", Status::NeedsTriage),
    ("needs-info", Status::NeedsInfo),
    ("ready-for-human", Status::ReadyForHuman),
    ("wontfix", Status::Wontfix),
    ("shipped", Status::Shipped),
    ("done", Status::Done),
    ("closed", Status::Closed),
];

impl Status {
    fn parse(raw: &str) -> Option<Self> {
        let is = |(name, _): &&(&str, Status)| name.eq_ignore_ascii_case(raw);
        STATUSES.iter().find(is).map(|(_, status)| *status)
    }

    fn name(self) -> &'static str {
        let is = |(_, status): &&(&str, Status)| *status == self;
        STATUSES.iter().find(is).map_or("", |(name, _)| *name)
    }

    /// Whether what waits for a ticket with this status can start.
    fn is_finished(self) -> bool {
        matches!(self, Self::Done | Self::Closed)
    }
}

/// How a reason describes a ticket with this status.
fn describe(status: Option<Status>) -> String {
    match status {
        None => "no status".to_string(),
        Some(Status::Shipped) => "shipped, so mark it done once it is merged".to_string(),
        Some(status) => status.name().to_string(),
    }
}

/// A ticket file, as it was read.
#[derive(Clone, Debug, PartialEq, Eq)]
struct TicketFile {
    number: u64,
    name: String,
    title: String,
    /// `None` without a `Status:` line.
    status: Option<Status>,
    /// Each piece of text that says what blocks it. One that is blank says nothing readable.
    blocked_by: Vec<String>,
    text: String,
}

impl TicketFile {
    fn is_finished(&self) -> bool {
        self.status.is_some_and(Status::is_finished)
    }
}

/// `ticket 2`.
fn label(number: u64) -> String {
    let feature = Some("");
    TicketRef { feature, number }.label()
}

/// Reads the file `name` holding `text`. `Ok(None)` for one that isn't a ticket: a hidden file,
/// or one that isn't Markdown. Any other name is an error rather than a ticket nobody works.
fn read_file(name: &str, text: String) -> Result<Option<TicketFile>, String> {
    let stem = name.strip_suffix(".md").filter(|_| is_ticket_name(name));
    let Some(stem) = stem else {
        return Ok(None);
    };
    let (digits, slug) = stem.split_once('-').unwrap_or((stem, ""));
    let number = number(digits)
        .ok_or_else(|| format!("{name} isn't named like a ticket (01-add-parser.md)"))?;
    let lines = said_lines(&text);
    Ok(Some(TicketFile {
        number,
        name: name.to_string(),
        title: title(number, slug, &lines),
        status: status(name, &lines)?,
        blocked_by: blocker_texts(&lines),
        text,
    }))
}

/// A ticket's number: digits only, and never 0.
fn number(digits: &str) -> Option<u64> {
    let plain = digits.bytes().all(|b| b.is_ascii_digit());
    digits.parse().ok().filter(|&n| plain && n > 0)
}

/// The lines of a ticket that say something about it, with their numbers from 1: those in a
/// code block are examples, and those under `## Comments` are a conversation. A code block
/// keeps its place as one blank line.
fn said_lines(text: &str) -> Vec<(usize, &str)> {
    let mut said = lines_out_of_code(text);
    let end = said.iter().position(|(_, line)| starts_comments(line));
    said.truncate(end.unwrap_or(said.len()));
    said
}

/// The lines of `text` with their numbers from 1, each code block as one blank line.
fn lines_out_of_code(text: &str) -> Vec<(usize, &str)> {
    let mut fence: Option<&str> = None;
    let mut said = Vec::new();
    for (i, line) in text.trim_start_matches(BOM).lines().enumerate() {
        let mark = fence_mark(line);
        match fence {
            None => {
                said.push((i + 1, mark.map_or(line, |_| "")));
                fence = mark;
            }
            Some(open) => fence = fence.filter(|_| !mark.is_some_and(|m| closes(open, m, line))),
        }
    }
    said
}

fn starts_comments(line: &str) -> bool {
    heading(line).is_some_and(|h| h.eq_ignore_ascii_case("comments"))
}

/// The backticks or tildes a line starts a code block with, or ends one. A line such as
/// `` ```code``` is new `` does neither: its backticks are closed on the line itself.
fn fence_mark(line: &str) -> Option<&str> {
    let line = line.trim_start();
    let run = |c: char| &line[..line.len() - line.trim_start_matches(c).len()];
    let is_mark = |m: &&str| m.len() >= 3 && !(m.starts_with('`') && line[m.len()..].contains('`'));
    [run('`'), run('~')].into_iter().find(is_mark)
}

/// Whether `line`, starting with `mark`, ends the code block that `open` started.
fn closes(open: &str, mark: &str, line: &str) -> bool {
    mark.starts_with(open) && line.trim() == mark
}

/// The text of a heading, such as `## Blocked by`.
fn heading(line: &str) -> Option<&str> {
    let title = line.trim_start_matches('#');
    let is_heading = title.len() < line.len() && title.starts_with(' ');
    is_heading.then(|| title.trim())
}

/// The first `# Heading`, without the ticket's own number in front (`# 01: Add a parser`).
/// Without one, what the file's name says.
fn title(number: u64, slug: &str, lines: &[(usize, &str)]) -> String {
    let first = lines
        .iter()
        .filter(|(_, line)| line.starts_with("# "))
        .find_map(|(_, line)| heading(line));
    let own = first.map(|h| match numbered(h) {
        Some((n, rest)) if n == number => rest,
        _ => h,
    });
    match own.filter(|t| !t.is_empty()) {
        Some(title) => title.to_string(),
        None if slug.is_empty() => "untitled".to_string(),
        None => {
            let words = slug.replace('-', " ");
            let mut chars = words.chars();
            let first = chars.next().map(|c| c.to_ascii_uppercase());
            first.into_iter().chain(chars).collect()
        }
    }
}

/// What may come between a ticket's number and its title.
const AFTER_NUMBER: [char; 7] = [':', '.', '-', '–', '—', '(', ')'];

/// The number and the rest of `01: Add a parser`, `ticket 1 (Add a parser)` or `1.`: `None`
/// where a number isn't followed by a separator, as in `3 retries`.
fn numbered(text: &str) -> Option<(u64, &str)> {
    let text = without_ticket(text);
    let end = text.find(|c: char| !c.is_ascii_digit())?;
    let number = number(&text[..end])?;
    let rest = text[end..].trim_start();
    rest.starts_with(AFTER_NUMBER)
        .then(|| (number, after_separator(rest)))
}

/// What the separator at the start of `rest` sets apart. Only brackets around all of it go: any
/// others are the title's own, as in `Add retry (with backoff)`.
fn after_separator(rest: &str) -> &str {
    let bracketed = rest.strip_prefix('(').and_then(|r| r.strip_suffix(')'));
    let title = bracketed
        .filter(|t| is_balanced(t))
        .unwrap_or_else(|| rest.trim_start_matches(|c| c != '(' && AFTER_NUMBER.contains(&c)));
    title.trim()
}

/// Whether no bracket closes in `text` that didn't open in it, as one does in `a) and (b`.
fn is_balanced(text: &str) -> bool {
    let mut open = 0;
    text.chars().all(|c| {
        open += match c {
            '(' => 1,
            ')' => -1,
            _ => 0,
        };
        open >= 0
    })
}

/// `text` without the word `ticket` in front.
fn without_ticket(text: &str) -> &str {
    let text = text.trim();
    match text.get(..7) {
        Some(word) if word.eq_ignore_ascii_case("ticket ") => text[7..].trim_start(),
        _ => text,
    }
}

/// `line` without what Markdown adds to a line like `- **Status:** done`.
fn plain(line: &str) -> String {
    let text = line.replace(['*', '`'], "").replace("__", "");
    let text = text.trim();
    let item = text.strip_prefix("- ").or(text.strip_prefix("+ "));
    item.unwrap_or(text).trim().to_string()
}

/// The value of a `key: value` line.
fn field(line: &str, key: &str) -> Option<String> {
    let line = plain(line);
    let (k, value) = line.split_once(':')?;
    let is_key = k.trim().eq_ignore_ascii_case(key);
    is_key.then(|| value.trim().to_string())
}

/// The first `Status:` line's status; `None` without one. One nobody knows is an error, as it
/// could mean the ticket is done.
fn status(name: &str, lines: &[(usize, &str)]) -> Result<Option<Status>, String> {
    let said = lines
        .iter()
        .find_map(|(at, line)| Some((at, field(line, "status")?)));
    let Some((at, raw)) = said else {
        return Ok(None);
    };
    Status::parse(&raw).map(Some).ok_or_else(|| {
        let names = STATUSES.map(|(name, _)| name).join(", ");
        format!("{name}:{at}: unknown status '{raw}' (expected {names})")
    })
}

/// What a file says blocks its ticket: the values of its `Blocked by:` lines, and the entries
/// under `Blocked by` headings. One that is there but says nothing gives a blank text.
fn blocker_texts(lines: &[(usize, &str)]) -> Vec<String> {
    let lines: Vec<&str> = lines.iter().map(|(_, line)| *line).collect();
    let said = |(i, line): (usize, &&str)| {
        let value = blocked_by(line)?;
        let after = &lines[i + 1..];
        let mut texts = if heading(line).is_some() {
            entries(value, after.iter().take_while(|l| in_section(l)))
        } else if value.is_empty() {
            let list = after.iter().skip_while(|l| l.trim().is_empty());
            entries(value, list.take_while(|l| is_bullet(l)))
        } else {
            entries(value, after.iter().take_while(|l| goes_on(l)))
        };
        if texts.is_empty() {
            texts.push(String::new());
        }
        Some(texts)
    };
    lines
        .iter()
        .enumerate()
        .filter_map(said)
        .flatten()
        .collect()
}

/// What follows `Blocked by` on a line or heading that starts with it, colon or not: such a
/// line must never pass for a ticket without blockers.
fn blocked_by(line: &str) -> Option<String> {
    let line = plain(heading(line).unwrap_or(line));
    let (start, rest) = line.split_at_checked("blocked by".len())?;
    let is_key = start.replace('-', " ").eq_ignore_ascii_case("blocked by")
        && !rest.starts_with(char::is_alphanumeric);
    is_key.then(|| rest.trim_start().trim_start_matches(':').trim().to_string())
}

/// Fields that may follow a `Blocked by` section. Only these end it, as any other `words: text`
/// could be the title of a blocker.
const FIELDS_AFTER: [&str; 3] = ["type", "pr", "branch"];

/// Whether a line is still in the `Blocked by` section above it.
fn in_section(line: &str) -> bool {
    let is_field = |key: &&str| field(line, key).is_some();
    let ends = heading(line).is_some()
        || is_rule(line)
        || is_field(&"status")
        || (!is_bullet(line) && FIELDS_AFTER.iter().any(is_field));
    !ends
}

/// A line across the page: three or more of `-`, `*` or `_`, such as `---` or `* * *`.
fn is_rule(line: &str) -> bool {
    let marks: String = line.split_whitespace().collect();
    let all = |mark: char| marks.chars().all(|c| c == mark);
    marks.len() >= 3 && ['-', '*', '_'].into_iter().any(all)
}

fn is_bullet(line: &str) -> bool {
    let markers = ["- ", "* ", "+ "];
    let line = line.trim_start();
    markers.iter().any(|m| line.starts_with(m)) && !is_checkbox(line) && !is_rule(line)
}

/// `- [ ] An acceptance criterion`.
fn is_checkbox(line: &str) -> bool {
    let item = line.trim_start().trim_start_matches(['-', '*', '+']);
    let item = item.trim_start();
    ["[ ]", "[x]", "[X]"].iter().any(|b| item.starts_with(b))
}

/// Whether a line goes on with the `Blocked by:` paragraph above it: it isn't blank, a heading,
/// a rule, a criterion or another field, such as `Type: task`.
fn goes_on(line: &str) -> bool {
    let word = |k: &str| !k.is_empty() && k.chars().all(|c| c.is_alphabetic() || c == ' ');
    let is_field = || plain(line).split_once(':').is_some_and(|(k, _)| word(k));
    !ends_paragraph(line) && (is_bullet(line) || !is_field())
}

fn ends_paragraph(line: &str) -> bool {
    line.trim().is_empty() || heading(line).is_some() || is_rule(line) || is_checkbox(line)
}

/// The separate texts in `first` and the `lines` after it: each bullet, and each paragraph
/// with its lines joined.
fn entries<'a>(first: String, lines: impl Iterator<Item = &'a &'a str>) -> Vec<String> {
    let mut texts = Vec::from_iter(Some(first).filter(|f| !f.is_empty()));
    let mut open = !texts.is_empty();
    for line in lines {
        let text = plain(line);
        let blank = text.is_empty();
        match texts.last_mut() {
            Some(last) if open && !is_bullet(line) => *last = format!("{last} {text}"),
            _ => texts.push(text),
        }
        open = !blank;
    }
    texts
        .iter_mut()
        .for_each(|t| t.truncate(t.trim_end().len()));
    texts.retain(|t| !t.is_empty());
    texts
}

/// The tickets of `files` that a `Blocked by` text names, or `None` when it can't be read.
///
/// It names tickets by number (`1, 2`, `ticket 1 and ticket 2`), by number and title
/// (`01: Add a parser`), by title, or by file (`01-add-parser.md`). `None` and `nothing` name
/// none. Any other text can't be read, also when part of it could: the rest may name a blocker.
fn read_blockers(text: &str, files: &[TicketFile]) -> Option<Vec<u64>> {
    if says_none(text, files) {
        return Some(Vec::new());
    }
    if let Some(n) = titled(text, files) {
        return Some(vec![n]);
    }
    let items: Option<Vec<Vec<u64>>> = text
        .split([',', ';'])
        .map(|item| read_item(item.trim(), files))
        .collect();
    items.map(|items| items.concat())
}

/// `None`, `None (can start immediately)`, `Nothing.`: words after it must be set apart, and
/// name no ticket.
fn says_none(text: &str, files: &[TicketFile]) -> bool {
    let lower = text.trim().to_lowercase();
    let rest = ["none", "nothing", "n/a"]
        .iter()
        .find_map(|w| lower.strip_prefix(w));
    let Some(rest) = rest.map(str::trim_start) else {
        return ["-", "–", "—"].contains(&lower.as_str());
    };
    (rest.is_empty() || rest.starts_with(AFTER_NUMBER)) && !names_another(rest, None, files)
}

/// The ticket whose title `text` is, with or without its number in front.
fn titled(text: &str, files: &[TicketFile]) -> Option<u64> {
    let (own, title) = numbered(text).map_or((None, text), |(n, title)| (Some(n), title));
    let title = words(title);
    let own = files
        .iter()
        .find(|f| Some(f.number) == own && words(&f.title) == title);
    if let Some(own) = own {
        return Some(own.number);
    }
    let text = words(text);
    let mut same = files.iter().filter(|f| words(&f.title) == text);
    // Two tickets may have the same title.
    let first = same.next().filter(|_| same.next().is_none());
    first.map(|f| f.number)
}

/// The tickets one part of a `Blocked by` text names.
fn read_item(item: &str, files: &[TicketFile]) -> Option<Vec<u64>> {
    if let Some(n) = titled(item, files) {
        return Some(vec![n]);
    }
    let item = item.trim_end_matches('.');
    if let Some(stem) = item.strip_suffix(".md") {
        // The number is what counts, as a file may have been given another name.
        let digits = stem.split('-').next().unwrap_or(stem);
        let is_name = !stem.contains(|c: char| c == '/' || c.is_whitespace());
        return number(digits).filter(|_| is_name).map(|n| vec![n]);
    }
    if let Some((n, title)) = numbered(item) {
        return (!names_another(title, Some(n), files)).then(|| vec![n]);
    }
    let joins = |w: &&str| !["and", "&", "ticket", "tickets"].contains(&w.to_lowercase().as_str());
    let numbers: Option<Vec<u64>> = item.split_whitespace().filter(joins).map(number).collect();
    numbers.filter(|n| !n.is_empty())
}

/// Whether `text` may name another ticket than `own`: it has a number, or another's title.
fn names_another(text: &str, own: Option<u64>, files: &[TicketFile]) -> bool {
    let words = words(text);
    let number = words
        .split(' ')
        .any(|w| w.starts_with(|c: char| c.is_ascii_digit()));
    let others = files.iter().filter(|f| Some(f.number) != own);
    let mut titles = others
        .map(|f| self::words(&f.title))
        .filter(|t| !t.is_empty());
    number || titles.any(|t| format!(" {words} ").contains(&format!(" {t} ")))
}

/// The words of `text` in lower case, one space apart.
fn words(text: &str) -> String {
    let words = text.split(|c: char| !c.is_alphanumeric());
    let words: Vec<String> = words
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    words.join(" ")
}

/// What the pipeline's input is about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Named {
    /// No feature: the only one with ready tickets is worked.
    Nothing,
    Feature(Feature),
    /// These ticket files of a feature.
    Tickets(Feature, BTreeSet<String>),
}

/// Where the ticket files are, and what the pipeline was started with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Query {
    pub project: PathBuf,
    /// `plans_dir`, as a full path.
    pub dir: PathBuf,
    pub input: String,
    /// The stage that works the tickets, to say how to start it for one feature.
    pub stage: String,
}

/// Which of the `features` the input names.
///
/// It names a feature when all of it is the feature's name, or when it holds a path to the
/// feature's folder or to anything in it. A path to a ticket names only that ticket. `fix the
/// login` doesn't name `login`: a goal in plain words must never pick a feature by accident.
/// A path to something that isn't there, or to two features, is an error.
pub fn named(query: &Query, features: &BTreeSet<Feature>) -> Result<Named, String> {
    let input = query.input.trim();
    if let Some(feature) = Feature::parse(input).filter(|f| features.contains(f)) {
        return Ok(Named::Feature(feature));
    }
    let words = input.split_whitespace();
    let mut paths: Vec<PathBuf> = words.filter_map(|word| inside(query, word)).collect();
    if paths.is_empty() {
        // The project's own path may have a space in it.
        paths.extend(inside(query, input));
    }
    let places: Result<Vec<Place>, String> = paths
        .iter()
        .map(|path| at_path(path, query, features))
        .collect();
    together(places?)
}

/// What one path leads to: a feature, or a ticket file of it.
type Place = (Feature, Option<String>);

/// The path from `plans_dir` that `word` leads to, if it leads into that folder.
fn inside(query: &Query, word: &str) -> Option<PathBuf> {
    let quotes = ['"', '\'', '`', '(', ')', '<', '>'];
    let word = word.trim_start_matches(quotes);
    let word = word.trim_end_matches(|c| quotes.contains(&c) || ".,;:!?".contains(c));
    let path = tidy(&query.project.join(word));
    let path = path.strip_prefix(tidy(&query.dir)).ok()?;
    (path != Path::new("")).then(|| path.to_path_buf())
}

/// `path` with its `.` and `..` followed.
pub(crate) fn tidy(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    // `components` leaves out each `.` but a first one.
    for part in path.components() {
        if part == Component::ParentDir {
            out.pop();
        } else {
            out.push(part);
        }
    }
    out
}

/// Where `path`, relative to `plans_dir`, leads.
fn at_path(path: &Path, query: &Query, features: &BTreeSet<Feature>) -> Result<Place, String> {
    let parts: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
    let (name, rest) = parts.split_first().unwrap_or((&"", &[]));
    let feature = Feature::parse(name).filter(|f| features.contains(f));
    let feature = feature.ok_or_else(|| match Feature::parse(name) {
        Some(_) => format!("no feature '{name}' in {}", query.dir.display()),
        None => bad_name(name),
    })?;
    let file = match rest {
        ["issues", file] => Some(file.to_string()),
        _ => None,
    };
    Ok((feature, file))
}

/// What several places name together: tickets of one feature add up, and narrow the feature.
fn together(places: Vec<Place>) -> Result<Named, String> {
    let (features, files): (BTreeSet<Feature>, Vec<Option<String>>) = places.into_iter().unzip();
    let names: Vec<String> = features.iter().map(Feature::to_string).collect();
    let mut features = features.into_iter();
    let files: BTreeSet<String> = files.into_iter().flatten().collect();
    match (features.next(), features.next()) {
        (Some(_), Some(_)) => Err(format!(
            "the input names several features, {}; name one",
            names.join(", ")
        )),
        (Some(feature), None) if files.is_empty() => Ok(Named::Feature(feature)),
        (Some(feature), None) => Ok(Named::Tickets(feature, files)),
        (None, _) => Ok(Named::Nothing),
    }
}

/// The unfinished blockers of each ticket of a feature, by its number, or the text about them
/// that can't be read.
type Waits = BTreeMap<u64, Result<BTreeSet<u64>, String>>;

/// Whether a ticket with this status needs your word before it is worked; an error when it
/// can't be worked at all. This and [`blockers_of`] say why in words that follow its name.
fn is_unlabelled(status: Option<Status>) -> Result<bool, String> {
    match status {
        Some(Status::Ready) => Ok(false),
        None | Some(Status::NeedsTriage) => Ok(true),
        status => Err(format!("is {}", describe(status))),
    }
}

/// The unfinished blockers of ticket `n`, unless they can't be read or it waits for itself.
fn blockers_of(n: u64, waits: &Waits) -> Result<BTreeSet<u64>, String> {
    let known = waits.get(&n).cloned().unwrap_or(Ok(BTreeSet::new()));
    let blockers = known.map_err(|text| {
        if text.is_empty() {
            return "has a 'Blocked by' that names nothing; say None if nothing does".to_string();
        }
        format!("has a 'Blocked by' that can't be read ('{text}'); give the tickets' numbers")
    })?;
    match cycle(n, waits) {
        Some(cycle) => {
            let cycle: Vec<String> = cycle.into_iter().map(label).collect();
            Err(format!(
                "waits for itself (in a cycle: {})",
                cycle.join(", ")
            ))
        }
        None => Ok(blockers),
    }
}

/// A feature's tickets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    feature: Feature,
    /// The full path of the folder its ticket files are in.
    folder: PathBuf,
    /// In the order of their numbers.
    files: Vec<TicketFile>,
}

impl Plan {
    /// Reads a feature's `files`, each a name and its text, found in `folder`.
    pub fn read(
        feature: Feature,
        folder: PathBuf,
        files: Vec<(String, String)>,
    ) -> Result<Self, String> {
        let mut read: Vec<TicketFile> = Vec::new();
        for (name, text) in files {
            let file = read_file(&name, text).map_err(|e| format!("{feature}/issues/{e}"))?;
            read.extend(file);
        }
        read.sort_by(|a, b| (a.number, &a.name).cmp(&(b.number, &b.name)));
        if let Some(two) = read.windows(2).find(|two| two[0].number == two[1].number) {
            return Err(format!(
                "{feature} has two tickets {}: {} and {}",
                two[0].number, two[0].name, two[1].name
            ));
        }
        Ok(Self {
            feature,
            folder,
            files: read,
        })
    }

    fn has_ready(&self) -> bool {
        self.files.iter().any(|f| f.status == Some(Status::Ready))
    }

    /// The tickets to work, and why each other one asked for isn't.
    ///
    /// Without `only`, the `ready-for-agent` tickets are asked for; with it, those files,
    /// whatever their status. Readings chosen:
    /// - a ticket with `needs-triage` or no status is worked only when it is named, and then
    ///   counts as unlabelled, so you are asked first. One with any other status isn't worked.
    /// - a blocker is finished when it is `done` or `closed`. A `shipped` one isn't: its work
    ///   isn't merged. Nor is one without a file.
    /// - a ticket whose blockers can't be read, or that waits for itself through others, isn't
    ///   worked.
    /// - tickets are ordered blockers first, then by number. Whether a blocker worked before a
    ///   ticket is enough depends on how the stage works them: see
    ///   [`crate::guards::startable`].
    pub fn choose(&self, only: Option<&BTreeSet<String>>) -> Result<TicketList, String> {
        let named = |name: &String| self.files.iter().any(|f| f.name == *name);
        if let Some(missing) = only.into_iter().flatten().find(|n| !named(n)) {
            return Err(format!("no ticket {missing} in {}", self.folder.display()));
        }
        let asked = |f: &&TicketFile| match only {
            Some(names) => names.contains(&f.name),
            None => f.status == Some(Status::Ready),
        };
        let waits = self.waits();
        let mut chosen = Vec::new();
        let mut skips = Vec::new();
        for file in self.files.iter().filter(asked) {
            match self.ticket(file, &waits) {
                Ok(ticket) => chosen.push(ticket),
                Err(reason) => skips.push(Skip {
                    number: file.number,
                    reason: format!("{} {reason}", label(file.number)),
                }),
            }
        }
        Ok(TicketList {
            tickets: blockers_first(chosen),
            skips,
            ..TicketList::default()
        })
    }

    fn waits(&self) -> Waits {
        let waits = |f: &TicketFile| (f.number, self.unfinished_blockers(f));
        self.files.iter().map(waits).collect()
    }

    fn unfinished_blockers(&self, file: &TicketFile) -> Result<BTreeSet<u64>, String> {
        let mut blockers = BTreeSet::new();
        for text in &file.blocked_by {
            let named = read_blockers(text, &self.files).ok_or_else(|| text.clone())?;
            blockers.extend(named);
        }
        blockers.retain(|n| !self.file(*n).is_some_and(TicketFile::is_finished));
        Ok(blockers)
    }

    fn file(&self, number: u64) -> Option<&TicketFile> {
        self.files.iter().find(|f| f.number == number)
    }

    /// `file` as a ticket to work, or why it can't be one, to follow its name.
    fn ticket(&self, file: &TicketFile, waits: &Waits) -> Result<Ticket, String> {
        let unlabelled = is_unlabelled(file.status)?;
        let blockers = blockers_of(file.number, waits)?;
        Ok(Ticket {
            number: file.number,
            title: file.title.clone(),
            parents: Vec::new(),
            unlabelled,
            open_blockers: Some(OpenBlockers {
                here: blockers.iter().copied().collect(),
                elsewhere: 0,
            }),
            local: Some(LocalTicket {
                feature: self.feature.to_string(),
                file: self.folder.join(&file.name),
                text: file.text.clone(),
                waits_for: self.waits_for(&blockers),
            }),
        })
    }

    /// `ticket 1 (shipped, so mark it done once it is merged), ticket 7 (no such ticket)`.
    fn waits_for(&self, blockers: &BTreeSet<u64>) -> String {
        let told = |&n: &u64| {
            let how = self.file(n).map(|f| describe(f.status));
            let how = how.unwrap_or_else(|| "no such ticket".to_string());
            format!("{} ({how})", label(n))
        };
        blockers.iter().map(told).collect::<Vec<_>>().join(", ")
    }
}

/// The tickets that wait for each other in a circle with ticket `n`, itself too; `None` when
/// it isn't in one.
fn cycle(n: u64, waits: &Waits) -> Option<BTreeSet<u64>> {
    let ahead = |from: u64| {
        let mut seen = BTreeSet::new();
        let mut next = vec![from];
        while let Some(at) = next.pop() {
            let blockers = waits.get(&at).into_iter().flatten().flatten();
            next.extend(blockers.copied().filter(|b| seen.insert(*b)));
        }
        seen
    };
    let mut circle = ahead(n);
    circle.retain(|m| ahead(*m).contains(&n));
    (!circle.is_empty()).then_some(circle)
}

/// `tickets` with each one after its blockers among them, and otherwise by number. None of
/// them is in a cycle.
fn blockers_first(mut tickets: Vec<Ticket>) -> Vec<Ticket> {
    tickets.sort_by_key(|t| t.number);
    let mut ordered = Vec::new();
    while !tickets.is_empty() {
        let free = |t: &Ticket| {
            let blockers = t.open_blockers.iter().flat_map(|b| &b.here);
            !blockers
                .into_iter()
                .any(|b| tickets.iter().any(|t| t.number == *b))
        };
        // Always one, without a cycle; the first otherwise, so this ends whatever it is given.
        let next = tickets.iter().position(free).unwrap_or(0);
        ordered.push(tickets.remove(next));
    }
    ordered
}

/// Lists the tickets of the feature the query is about, from their files.
///
/// Without a feature named, it is the only one with `ready-for-agent` tickets. With several,
/// that is an error that names them, as only you know which is meant. A feature that can't be
/// read is an error when it is named, and otherwise passed over, with the reason in `unread`:
/// `plans_dir` may hold other files than tickets, and they must not stop another feature's.
pub fn list(query: &Query) -> Result<TicketList, String> {
    let (about, features, misnamed) = find_named(query)?;
    match about {
        Named::Nothing => sole(query, features, misnamed),
        Named::Feature(feature) => list_feature(&query.dir, feature, None),
        Named::Tickets(feature, files) => list_feature(&query.dir, feature, Some(&files)),
    }
}

/// What the input names among the features that are there, with what [`features`] found.
fn find_named(query: &Query) -> Result<(Named, BTreeSet<Feature>, Vec<String>), String> {
    let (features, misnamed) = features(&query.dir)?;
    Ok((named(query, &features)?, features, misnamed))
}

/// The tickets of the `feature` the input named, or of `only` these files of it.
fn list_feature(
    dir: &Path,
    feature: Feature,
    only: Option<&BTreeSet<String>>,
) -> Result<TicketList, String> {
    let names: Vec<&str> = only.into_iter().flatten().map(String::as_str).collect();
    let about = format!("{feature} {}", names.join(", "));
    let list = read_plan(dir, feature)?.choose(only)?;
    Ok(TicketList {
        about: Some(about.trim_end().to_string()),
        ..list
    })
}

/// [`list`], with the plans kept out of git first: a pipeline that goes on after a restart
/// may have been started before its tickets were local.
pub fn list_kept(query: &Query) -> Result<TicketList, String> {
    get_ready(&query.project, &query.dir)?;
    list(query)
}

/// The ready tickets of the only one of the `features` that has any. `unread` holds why other
/// folders were passed over; the reasons for these `features` are added to it.
fn sole(
    query: &Query,
    features: BTreeSet<Feature>,
    mut unread: Vec<String>,
) -> Result<TicketList, String> {
    let (ready, failed) = ready_plans(&query.dir, features);
    unread.extend(failed);
    let list = match ready.as_slice() {
        [] => Ok(TicketList::default()),
        [plan] => plan.choose(None),
        several => {
            let names: Vec<String> = several.iter().map(|p| p.feature.to_string()).collect();
            Err(format!(
                "several features have {READY_LABEL} tickets: {}. Name one: /pipeline --from \
                 {} <feature>",
                names.join(", "),
                query.stage
            ))
        }
    }?;
    Ok(TicketList { unread, ..list })
}

/// Those of the `features` with `ready-for-agent` tickets, and why others can't be read.
fn ready_plans(dir: &Path, features: BTreeSet<Feature>) -> (Vec<Plan>, Vec<String>) {
    let read = features.into_iter().map(|f| read_plan(dir, f));
    let (mut plans, unread) = apart(read);
    plans.retain(Plan::has_ready);
    (plans, unread)
}

/// The values and the errors among `results`.
fn apart<T>(results: impl Iterator<Item = Result<T, String>>) -> (Vec<T>, Vec<String>) {
    let (mut values, mut errors) = (Vec::new(), Vec::new());
    for result in results {
        match result {
            Ok(value) => values.push(value),
            Err(error) => errors.push(error),
        }
    }
    (values, errors)
}

fn unreadable(path: &Path) -> impl Fn(std::io::Error) -> String {
    move |e| format!("couldn't read {}: {e}", path.display())
}

/// What is in the folder at `path`, by name: nothing when there is no such folder.
fn entries_of(path: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let dir = match fs::read_dir(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        dir => dir.map_err(unreadable(path))?,
    };
    dir.map(|entry| {
        let entry = entry.map_err(unreadable(path))?;
        Ok((
            entry.file_name().to_string_lossy().into_owned(),
            entry.path(),
        ))
    })
    .collect()
}

/// The features in `dir`, which are its folders, and why others with tickets can't be one.
fn features(dir: &Path) -> Result<(BTreeSet<Feature>, Vec<String>), String> {
    let entries = entries_of(dir)?.into_iter();
    let found = entries.filter_map(|(name, path)| feature_at(&name, &path).transpose());
    let (features, mut misnamed) = apart(found);
    misnamed.sort(); // a folder lists its entries in any order
    Ok((features.into_iter().collect(), misnamed))
}

fn bad_name(name: &str) -> String {
    format!("'{name}' can't be a feature's name; use a-z, 0-9 and '-', up to {MAX_FEATURE}")
}

/// The feature in the folder at `path`. A folder that holds tickets under a name that can't be
/// a feature's is an error, rather than tickets nobody works.
fn feature_at(name: &str, path: &Path) -> Result<Option<Feature>, String> {
    let feature = Feature::parse(name);
    if feature.is_none() && !name.starts_with('.') && path.join("issues").is_dir() {
        return Err(bad_name(name));
    }
    Ok(feature.filter(|_| path.is_dir()))
}

fn read_plan(dir: &Path, feature: Feature) -> Result<Plan, String> {
    let folder = dir.join(&feature.0).join("issues");
    let mut entries = entries_of(&folder)?;
    // Others needn't be text.
    entries.retain(|(name, _)| is_ticket_name(name));
    let read = |(name, path): (String, PathBuf)| {
        let text = fs::read_to_string(&path).map_err(unreadable(&path))?;
        Ok((name, text))
    };
    let files: Result<Vec<_>, String> = entries.into_iter().map(read).collect();
    Plan::read(feature, folder, files?)
}

/// Whether a file with this name should be a ticket: it is Markdown, and not hidden.
fn is_ticket_name(name: &str) -> bool {
    name.ends_with(".md") && !name.starts_with('.')
}

/// What a ticket's file says once its pull request is open: each key with its value.
type ShippedFields<'a> = [(&'static str, &'a str); 3];

fn shipped_fields<'a>(url: &'a str, branch: &'a str) -> ShippedFields<'a> {
    [
        ("Status", Status::Shipped.name()),
        ("PR", url),
        ("Branch", branch),
    ]
}

/// The lines [`mark_shipped`] gives a ticket's file, to set them by hand when it can't.
pub fn shipped_lines(url: &str, branch: &str) -> [String; 3] {
    shipped_fields(url, branch).map(|(key, value)| format!("{key}: {value}"))
}

/// Says in a ticket's `file` that its pull request is open at `url`, from `branch`. Safe to
/// repeat. The next pipeline then leaves the ticket alone until you say it is merged.
pub fn mark_shipped(file: &Path, url: &str, branch: &str) -> Result<(), String> {
    // A link to the file goes on leading to it.
    let file = resolved(file)?;
    let text = fs::read_to_string(&file).map_err(unreadable(&file))?;
    replace(&file, &with_fields(&text, &shipped_fields(url, branch)))
        .map_err(|e| format!("couldn't write {}: {e}", file.display()))
}

/// Writes `text` next to `file` and renames it into place, so nobody reads half a ticket.
fn replace(file: &Path, text: &str) -> std::io::Result<()> {
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    // Hidden, so it is never taken for a ticket.
    let new = file.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let written = fs::write(&new, text)
        .and_then(|()| fs::set_permissions(&new, fs::metadata(file)?.permissions()))
        .and_then(|()| fs::rename(&new, file));
    if written.is_err() {
        // What went wrong before is what counts; there may be no such file.
        let _ = fs::remove_file(&new);
    }
    written
}

/// A ticket's `text` with `fields` set where [`read_file`] looks for them, and otherwise as it
/// was. Readings chosen:
/// - a field that is there keeps its line, with the Markdown around its value. Only the first
///   line of each counts, and none in a code block or under `## Comments`.
/// - the others are added below the status. Without a status line, all of that goes under the
///   title, or on top when there is none.
fn with_fields(text: &str, fields: &ShippedFields) -> String {
    let body = text.trim_start_matches(BOM);
    let said = said_lines(body);
    let mut lines: Vec<String> = body.split_inclusive('\n').map(String::from).collect();
    let mut missing = Vec::new();
    for (key, value) in fields {
        match place_of(key, &said) {
            Some(at) => lines[at - 1] = with_value(&lines[at - 1], key, value),
            None => missing.push(format!("{key}: {value}")),
        }
    }
    let bom = &text[..text.len() - body.len()];
    format!("{bom}{}", with_missing(&lines, &said, missing))
}

/// The number of the line where a ticket's `key` is, if it has one.
fn place_of(key: &str, said: &[(usize, &str)]) -> Option<usize> {
    let line = said.iter().find(|(_, line)| holds(line, key));
    line.map(|(at, _)| *at)
}

/// `lines` with the `missing` fields where a ticket has them: below its status, or set apart
/// when it has none.
fn with_missing(lines: &[String], said: &[(usize, &str)], missing: Vec<String>) -> String {
    if let Some(at) = place_of("status", said) {
        return with_lines(lines, at, &missing);
    }
    let at = above_fields(said);
    with_lines(lines, at, &set_apart(missing, lines, at))
}

/// Whether `line` is where a ticket's `key` is. A bullet such as `- PR: the parser` may be one
/// of its blockers, but the reader takes a status from one.
fn holds(line: &str, key: &str) -> bool {
    let is_status = key.eq_ignore_ascii_case("status");
    field(line, key).is_some() && (is_status || !is_bullet(line))
}

/// How many lines go before a ticket's first fields: those up to its title, or none without one.
fn above_fields(said: &[(usize, &str)]) -> usize {
    // Under a `# Blocked by` heading, they would come between that and the blockers.
    let is_title = |line: &str| line.starts_with("# ") && blocked_by(line).is_none();
    let title = said.iter().find(|(_, line)| is_title(line));
    title.map_or(0, |(at, _)| *at)
}

/// `block`, to go after the first `at` of `lines`, with a blank line on each side that has text.
fn set_apart(block: Vec<String>, lines: &[String], at: usize) -> Vec<String> {
    let gap = |line: Option<&String>| {
        let text = line.filter(|line| !line.trim().is_empty());
        text.map(|_| String::new())
    };
    let above = gap(lines[..at].last());
    above
        .into_iter()
        .chain(block)
        .chain(gap(lines.get(at)))
        .collect()
}

/// How a text with these `lines` ends each, going by the first.
fn line_end(lines: &[String]) -> &'static str {
    match lines.first() {
        Some(line) if line.ends_with("\r\n") => "\r\n",
        _ => "\n",
    }
}

/// `lines` with the `added` ones after the first `at`, ended as the text's own are.
fn with_lines(lines: &[String], at: usize, added: &[String]) -> String {
    let end = line_end(lines);
    let (before, after) = (lines[..at].concat(), lines[at..].concat());
    let added: String = added.iter().map(|line| format!("{line}{end}")).collect();
    if added.is_empty() || before.is_empty() || before.ends_with('\n') {
        return before + &added + &after;
    }
    // The text ends without a line end, and still does.
    before + end + added.trim_end_matches(end)
}

/// `line` with `value` in place of its field's own, and the Markdown around that kept.
fn with_value(line: &str, key: &str, value: &str) -> String {
    let content = line.trim_end_matches(['\r', '\n']);
    let end = &line[content.len()..];
    let (name, rest) = content.split_once(':').unwrap_or((content, ""));
    let is_mark = |c: char| c.is_whitespace() || ['*', '`', '_'].contains(&c);
    let old = rest.trim_matches(is_mark);
    // Without a space after it, `**PR:**` would no longer be read as bold.
    let blank = format!("{} ", rest.trim_end());
    let (before, after) = match rest.split_once(old) {
        Some(around) if !old.is_empty() => around,
        _ => (blank.as_str(), ""),
    };
    let new = format!("{name}:{before}{value}{after}");
    // Where marks would be read as part of the value, or the value's own as marks.
    let reads_back = field(&new, key).as_deref() == Some(value);
    let new = if reads_back {
        new
    } else {
        format!("{key}: {value}")
    };
    new + end
}

/// What every agent of a pipeline is told: where the plans are (`dir`), and where the `ticket`
/// it works on is. Full paths, as it may work in another folder.
pub fn prompt_note(forge: Forge, dir: Option<&Path>, ticket: Option<&Ticket>) -> String {
    let mut note = String::new();
    if let Some(dir) = dir {
        note.push_str(&format!(
            "\n\nThis project's specs and tickets are files in {0}, not {1} issues: \
             {0}/<feature>/spec.md and {0}/<feature>/issues/<NN>-<name>.md. Use that full path \
             to read or write them, also when you work in another folder.",
            dir.display(),
            forge.name()
        ));
    }
    if let Some(local) = ticket.and_then(|t| t.local.as_ref()) {
        note.push_str(&format!(
            "\n\nThe ticket is {}, and its spec is {}.",
            local.file.display(),
            local.spec().display()
        ));
    }
    note
}

/// Gets `dir` ready for a pipeline. It must be there, as harnesses only let a run write to a
/// folder that is, and git must leave it alone.
pub fn get_ready(project: &Path, dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("couldn't make {}: {e}", dir.display()))?;
    if !project.ancestors().any(|p| p.join(".git").exists()) {
        return Ok(()); // nothing can commit them
    }
    keep_out_of_git(project, dir)
}

/// Has the repository `project` is in ignore `dir`, so no commit or stash takes the plans
/// along. Git goes on with files it already tracks, so any in there are an error.
fn keep_out_of_git(project: &Path, dir: &Path) -> Result<(), String> {
    let shown = dir.display();
    let failed = |e| format!("couldn't keep {shown} out of git: {e}");
    let top = crate::dispatch::git(project, &["rev-parse", "--show-toplevel"]).map_err(failed)?;
    // Git gives resolved paths, and the project may have been opened through a symlink.
    let top = resolved(Path::new(&top))?;
    let patterns = exclude_patterns(&top, dir)?;
    if patterns.is_empty() {
        return Ok(());
    }
    crate::dispatch::exclude_from_git(&top, &patterns).map_err(failed)
}

fn resolved(path: &Path) -> Result<PathBuf, String> {
    path.canonicalize().map_err(unreadable(path))
}

/// What git must ignore in the repository at `top` to leave `dir` alone: the folder, and the
/// symlink to it. Nothing for what is outside the repository.
fn exclude_patterns(top: &Path, dir: &Path) -> Result<Vec<String>, String> {
    let mut patterns = Vec::from_iter(link_in(top, dir)?.map(|link| exclude_pattern(&link)));
    if let Ok(inside) = resolved(dir)?.strip_prefix(top) {
        let inside = inside.to_string_lossy();
        check_untracked(top, &inside)?;
        patterns.push(exclude_pattern(&inside) + "/"); // only a folder
    }
    Ok(patterns)
}

/// Where `dir` is in the repository at `top`, when it is a symlink there. Git sees the link
/// itself as a file, wherever it leads.
fn link_in(top: &Path, dir: &Path) -> Result<Option<String>, String> {
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
        return Ok(None);
    };
    let link = resolved(parent)?.join(name);
    let inside = link.strip_prefix(top).ok().filter(|_| link.is_symlink());
    Ok(inside.map(|path| path.to_string_lossy().into_owned()))
}

/// Whether git tracks nothing in the folder `inside` the repository at `top`.
fn check_untracked(top: &Path, inside: &str) -> Result<(), String> {
    if inside.is_empty() {
        return Err(format!(
            "{} is the whole repository, not a folder for plans",
            top.display()
        ));
    }
    let args = ["--literal-pathspecs", "ls-files", "--", inside];
    let tracked = crate::dispatch::git(top, &args)
        .map_err(|e| format!("couldn't tell whether git tracks {inside}: {e}"))?;
    match tracked.lines().next() {
        Some(file) => Err(format!(
            "git tracks files in {inside} ({file}), so they would be committed with the work; \
             run git rm -r --cached {inside} and commit that"
        )),
        None => Ok(()),
    }
}

/// The `.git/info/exclude` line for the path `inside` the repository: `/.scratch`.
fn exclude_pattern(inside: &str) -> String {
    let special = |c: char| ['\\', '*', '?', '['].contains(&c);
    let escape = |c: char| special(c).then_some('\\').into_iter().chain([c]);
    format!("/{}", inside.chars().flat_map(escape).collect::<String>())
}

/// Gets the plans' folder ready off the UI thread.
pub struct Keeper {
    tx: mpsc::Sender<(String, Result<(), String>)>,
    rx: mpsc::Receiver<(String, Result<(), String>)>,
}

impl Keeper {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self { tx, rx }
    }

    /// Starts [`get_ready`]; the answer comes back from [`Keeper::poll`] with `tag`.
    pub fn request(&self, tag: String, project: PathBuf, dir: PathBuf) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            // Nobody waits for it any more when this fails.
            let _ = tx.send((tag, get_ready(&project, &dir)));
        });
    }

    /// The answers that came back since the last call.
    pub fn poll(&self) -> Vec<(String, Result<(), String>)> {
        self.rx.try_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{AgentAction, App, RunAction, TicketAction, WorktreeAction};
    use crate::config::StudioConfig;
    use crate::guards::startable;

    /// A ticket as the `to-tickets` skill's own template has it.
    fn template(number: u64, title: &str, blocked_by: &str, status: &str) -> (String, String) {
        let slug = title.to_lowercase().replace(' ', "-");
        (
            format!("{number:02}-{slug}.md"),
            format!(
                "# {number:02}: {title}\n\n**What to build:** the {title} from end to end.\n\n\
                 **Blocked by:** {blocked_by}\n\n**Status:** {status}\n\n\
                 - [ ] Acceptance criterion 1\n- [ ] Acceptance criterion 2\n"
            ),
        )
    }

    fn feature(name: &str) -> Feature {
        Feature::parse(name).unwrap()
    }

    fn plan(files: Vec<(String, String)>) -> Result<Plan, String> {
        Plan::read(feature("auth"), "/p/.scratch/auth/issues".into(), files)
    }

    fn file(name: &str, text: &str) -> (String, String) {
        (name.into(), text.into())
    }

    /// The unfinished blockers of ticket 9, whose file says `text`, beside unfinished tickets 1
    /// to 3. `None` when they can't be read.
    fn blockers(text: &str) -> Option<Vec<u64>> {
        let plan = plan(vec![
            template(1, "Parse timeout", "None", "ready-for-agent"),
            template(2, "Add retry, with backoff", "None", "ready-for-agent"),
            template(3, "Cap at 5 tries", "None", "ready-for-agent"),
            file(
                "09-last.md",
                &format!("# Last\nStatus: ready-for-agent\n{text}"),
            ),
        ]);
        let waits = plan.unwrap().waits().remove(&9).unwrap();
        waits.ok().map(|b| b.into_iter().collect())
    }

    #[test]
    fn a_ticket_from_the_skills_template_is_read() {
        let plan = plan(vec![
            template(1, "Parse timeout", "None (can start immediately)", "done"),
            template(2, "Add retry", "01: Parse timeout", "ready-for-agent"),
        ]);
        let list = plan.unwrap().choose(None).unwrap();
        assert!(list.skips.is_empty());
        let [ticket] = &list.tickets[..] else {
            panic!("{list:?}")
        };
        assert_eq!(ticket.heading(), "auth ticket 2: Add retry");
        assert!(!ticket.unlabelled);
        assert_eq!(ticket.open_blockers, Some(OpenBlockers::default()));
        let local = ticket.local.as_ref().unwrap();
        assert_eq!(
            local.file,
            Path::new("/p/.scratch/auth/issues/02-add-retry.md")
        );
        assert_eq!(local.spec(), Path::new("/p/.scratch/auth/spec.md"));
        assert!(local.text.starts_with("# 02: Add retry"));
    }

    #[test]
    fn titles_and_statuses_are_read_in_every_form() {
        let read = |name: &str, text: &str| {
            let file = read_file(name, text.into()).unwrap().unwrap();
            (file.title, file.status)
        };
        for (text, title, status) in [
            ("# Fix it\nStatus: done", "Fix it", Some(Status::Done)),
            (
                "# 03. Fix it\r\nstatus:  DONE\r\n",
                "Fix it",
                Some(Status::Done),
            ),
            (
                "# Ticket 3 — Fix it\n- **Status**: `closed`",
                "Fix it",
                Some(Status::Closed),
            ),
            // Not this ticket's number.
            ("# 3 retries\n", "3 retries", None),
            ("# 4: Fix it\n", "4: Fix it", None),
            // No heading: the file's name.
            ("Status: shipped", "Add retry", Some(Status::Shipped)),
            // Examples and conversations say nothing about the ticket.
            (
                "# A\n````\n```\nStatus: done\n````\nStatus: wontfix",
                "A",
                Some(Status::Wontfix),
            ),
            ("# A\n## Comments\nStatus: done", "A", None),
            // Code in a line isn't a block, though a block's first line may name a language.
            (
                "# A\n```code``` is new\nStatus: done",
                "A",
                Some(Status::Done),
            ),
            (
                "# A\n~~~ `sh`\nStatus: done\n~~~\nStatus: wontfix",
                "A",
                Some(Status::Wontfix),
            ),
        ] {
            assert_eq!(
                read("03-add-retry.md", text),
                (title.into(), status),
                "{text}"
            );
        }
        assert_eq!(read("3.md", "").0, "untitled");
    }

    #[test]
    fn blockers_are_read_in_every_form() {
        for (text, expected) in [
            ("", vec![]),
            ("Blocked by: None", vec![]),
            ("**Blocked by:** None (can start immediately).", vec![]),
            ("Blocked by: none - it stands alone", vec![]),
            ("Blocked by: -", vec![]),
            ("Blocked by: 1", vec![1]),
            ("Blocked by 1", vec![1]),
            ("- **Blocked by**: 1, 02; ticket 3", vec![1, 2, 3]),
            ("Blocked by: tickets 1 and 2.", vec![1, 2]),
            (
                "Blocked by: 01-parse-timeout.md, `02-add-retry.md`",
                vec![1, 2],
            ),
            ("Blocked by: 01: Parse timeout", vec![1]),
            ("Blocked by: 01 (the parser)", vec![1]),
            // Titles with a comma or a number in them.
            ("Blocked by: 02: Add retry, with backoff", vec![2]),
            ("Blocked by: Add retry, with backoff", vec![2]),
            ("Blocked by: Parse timeout, 03 — Cap at 5 tries", vec![1, 3]),
            // Wrapped, or as a list.
            ("Blocked by: 1,\n2, 3\nType: task", vec![1, 2, 3]),
            (
                "**Blocked by:**\n\n- 01: Parse timeout\n- 2\n\nMore.",
                vec![1, 2],
            ),
            ("Blocked by: 1\n- [ ] A criterion", vec![1]),
            ("## Blocked by\n\n- None (can start immediately)\n", vec![]),
            (
                "## Blocked by\n\n- 1\n* ticket 2\n\n## Notes\n3",
                vec![1, 2],
            ),
            ("## Blocked by\n1\n\n**Status:** done", vec![1]),
            // Every place counts, and a ticket nobody wrote still blocks.
            ("Blocked by: 1\n\n## Blocked by\n- 7", vec![1, 7]),
            ("```\nBlocked by: 1\n```", vec![]),
        ] {
            assert_eq!(blockers(text), Some(expected), "{text}");
        }
    }

    #[test]
    fn blockers_that_cant_be_read_are_never_taken_for_none() {
        for text in [
            "Blocked by:",
            "## Blocked by\n\n## Notes",
            "Blocked by: the parser",
            "Blocked by: 1-3",
            "Blocked by: 1 to 3",
            "Blocked by: 1, 2 or 3",
            "Blocked by: 1,",
            "Blocked by: 0",
            "Blocked by: #1",
            "Blocked by: none of 1, 2",
            "Blocked by: None, Parse timeout",
            "Blocked by: None (after Parse timeout)",
            "Blocked by: 01: the parser and 02: the retry",
            "Blocked by: 01: the parser and Cap at 5 tries",
            "Blocked by: .scratch/other/issues/01-x.md",
            "Blocked by: 1\nand what it needs",
            "Blocked by: 99999999999999999999",
            "Blocked by the parser",
            "Blocked by: 1\n[02](02-add-retry.md)",
            "Blocked by:\n- 1\n- [02](02-add-retry.md)",
        ] {
            assert_eq!(blockers(text), None, "{text}");
        }
    }

    #[test]
    fn a_rule_or_another_field_ends_what_blocks_a_ticket() {
        for after in [
            "---\n_Generated by Claude Code_",
            "***\nFooter",
            "- - -\nFooter",
            "PR: https://example.com/pull/7\nBranch: hakoniwa/plan-auth-9",
            "**Type:** task",
        ] {
            for (said, expected) in [("None", vec![]), ("- 1\n- 2", vec![1, 2])] {
                let text = format!("## Blocked by\n\n{said}\n\n{after}");
                assert_eq!(blockers(&text), Some(expected), "{text}");
            }
            let text = format!("Blocked by: 1\n{after}");
            assert_eq!(blockers(&text), Some(vec![1]), "{text}");
            // Nothing before it isn't "None".
            let text = format!("## Blocked by\n\n{after}");
            assert_eq!(blockers(&text), None, "{text}");
        }
        // A list entry is a blocker whatever it starts with, and so is any other text.
        for entry in ["- PR: the parser", "Parser: the first part"] {
            let text = format!("## Blocked by\n\n- 1\n\n{entry}");
            assert_eq!(blockers(&text), None, "{text}");
        }
    }

    #[test]
    fn a_title_loses_its_number_and_nothing_else() {
        for (heading, title) in [
            ("01: Add retry (with backoff)", "Add retry (with backoff)"),
            ("01: Support foo()", "Support foo()"),
            ("01 - Say why.", "Say why."),
            ("01: (Optional) Cap tries", "(Optional) Cap tries"),
            ("01: .env support", ".env support"),
            ("1) Add a parser", "Add a parser"),
            ("ticket 1 (Add a parser)", "Add a parser"),
            ("ticket 1 (Support foo())", "Support foo()"),
            ("1 (Fix) it (now)", "(Fix) it (now)"),
            ("1 (Fix()) and (test)", "(Fix()) and (test)"),
            ("01: -v flag", "-v flag"),
        ] {
            let read = read_file("01-x.md", format!("# {heading}")).unwrap();
            assert_eq!(read.unwrap().title, title, "{heading}");
        }
    }

    #[test]
    fn a_ticket_whose_blockers_cant_be_read_is_skipped_with_a_reason() {
        let plan = plan(vec![
            template(1, "A", "whatever comes first", "ready-for-agent"),
            template(2, "B", "", "ready-for-agent"),
        ]);
        let list = plan.unwrap().choose(None).unwrap();
        assert!(list.tickets.is_empty());
        let reasons: Vec<&str> = list.skips.iter().map(|s| s.reason.as_str()).collect();
        assert_eq!(
            reasons,
            [
                "ticket 1 has a 'Blocked by' that can't be read ('whatever comes first'); give \
                 the tickets' numbers",
                "ticket 2 has a 'Blocked by' that names nothing; say None if nothing does",
            ]
        );
    }

    #[test]
    fn a_feature_that_cant_be_read_is_an_error_that_says_where() {
        let two = vec![file("01-a.md", "# A"), file("1-b.md", "# B")];
        assert_eq!(
            plan(two).unwrap_err(),
            "auth has two tickets 1: 01-a.md and 1-b.md"
        );
        let status = vec![file("01-a.md", "# A\n\nStatus: started")];
        assert_eq!(
            plan(status).unwrap_err(),
            "auth/issues/01-a.md:3: unknown status 'started' (expected ready-for-agent, \
             needs-triage, needs-info, ready-for-human, wontfix, shipped, done, closed)"
        );
        for name in ["notes.md", "0-a.md", "+1-a.md", "1a.md"] {
            let e = plan(vec![file(name, "# A")]).unwrap_err();
            assert!(
                e.contains(&format!("{name} isn't named like a ticket")),
                "{e}"
            );
        }
        // Neither is a ticket.
        let others = vec![file(".01-a.md", "Status: x"), file("01-a.txt", "Status: x")];
        assert!(plan(others).unwrap().files.is_empty());
    }

    #[test]
    fn a_features_name_is_safe_in_paths_and_branches() {
        for name in ["a", "0", "auth", "add-2fa", &"a".repeat(64)] {
            assert!(Feature::parse(name).is_some(), "{name}");
        }
        let long = "a".repeat(65);
        for name in [
            "", "-a", "Auth", "a_b", "a/b", "..", "a.b", "a b", "é", &long,
        ] {
            assert!(Feature::parse(name).is_none(), "{name}");
        }
    }

    #[test]
    fn the_input_names_a_feature_only_by_its_whole_name_or_a_path() {
        let features = BTreeSet::from([feature("login"), feature("auth")]);
        let ask = |input: &str| {
            let query = Query {
                project: "/my work/p".into(),
                dir: "/my work/p/.scratch".into(),
                input: input.into(),
                stage: "tdd".into(),
            };
            named(&query, &features)
        };
        let files = |names: &[&str]| {
            let names = names.iter().map(|n| n.to_string()).collect();
            Named::Tickets(feature("login"), names)
        };
        for (input, expected) in [
            ("login", Named::Feature(feature("login"))),
            (" login ", Named::Feature(feature("login"))),
            ("fix the login", Named::Nothing),
            ("login auth", Named::Nothing),
            ("logout", Named::Nothing),
            ("#67", Named::Nothing),
            ("67", Named::Nothing),
            (".scratch", Named::Nothing),
            ("src/login", Named::Nothing),
            (".scratch/login", Named::Feature(feature("login"))),
            ("./.scratch/login/", Named::Feature(feature("login"))),
            (
                "build .scratch/login/spec.md.",
                Named::Feature(feature("login")),
            ),
            (
                "/my work/p/.scratch/login",
                Named::Feature(feature("login")),
            ),
            (".scratch/login/issues", Named::Feature(feature("login"))),
            (".scratch/login/issues/02-b.md", files(&["02-b.md"])),
            (
                "`.scratch/login/issues/02-b.md`, .scratch/login/issues/1.md and .scratch/login",
                files(&["02-b.md", "1.md"]),
            ),
        ] {
            assert_eq!(ask(input), Ok(expected), "{input}");
        }
        assert_eq!(
            ask(".scratch/logout").unwrap_err(),
            "no feature 'logout' in /my work/p/.scratch"
        );
        assert_eq!(
            ask(".scratch/login .scratch/auth/issues/1.md").unwrap_err(),
            "the input names several features, auth, login; name one"
        );
    }

    #[test]
    fn a_named_ticket_is_asked_about_or_refused_by_its_status() {
        for (status, outcome) in [
            ("Status: ready-for-agent", Ok(false)),
            ("Status: needs-triage", Ok(true)),
            ("", Ok(true)),
            ("Status: done", Err("ticket 1 is done")),
            ("Status: closed", Err("ticket 1 is closed")),
            (
                "Status: shipped",
                Err("ticket 1 is shipped, so mark it done once it is merged"),
            ),
            ("Status: wontfix", Err("ticket 1 is wontfix")),
            ("Status: needs-info", Err("ticket 1 is needs-info")),
            (
                "Status: ready-for-human",
                Err("ticket 1 is ready-for-human"),
            ),
        ] {
            let plan = plan(vec![file("1.md", status)]).unwrap();
            let list = plan.choose(Some(&BTreeSet::from(["1.md".into()]))).unwrap();
            let got = match (&list.tickets[..], &list.skips[..]) {
                ([t], []) => Ok(t.unlabelled),
                ([], [skip]) => Err(skip.reason.as_str()),
                _ => panic!("{list:?}"),
            };
            assert_eq!(got, outcome, "{status}");
            // Unless it is named, only a ready one is asked for.
            let ready = plan.choose(None).unwrap();
            assert_eq!(ready.tickets.len(), usize::from(outcome == Ok(false)));
            assert!(ready.skips.is_empty(), "{ready:?}");
        }
        let missing = plan(vec![])
            .unwrap()
            .choose(Some(&BTreeSet::from(["2.md".into()])));
        assert_eq!(
            missing.unwrap_err(),
            "no ticket 2.md in /p/.scratch/auth/issues"
        );
    }

    #[test]
    fn a_blocker_counts_by_its_status_and_the_reason_says_what_to_do() {
        for (blocker, stacked, apart) in [
            (Some("done"), None, None),
            (Some("closed"), None, None),
            (Some("ready-for-agent"), None, Some("ready-for-agent")),
            (
                Some("shipped"),
                Some("shipped, so mark it done once it is merged"),
                Some("shipped, so mark it done once it is merged"),
            ),
            (Some("needs-info"), Some("needs-info"), Some("needs-info")),
            (None, Some("no such ticket"), Some("no such ticket")),
        ] {
            let mut files = vec![template(2, "B", "1", "ready-for-agent")];
            files.extend(blocker.map(|status| template(1, "A", "None", status)));
            let list = plan(files).unwrap().choose(None).unwrap();
            for (stacks, why) in [(true, stacked), (false, apart)] {
                let decided = startable(list.tickets.clone(), stacks);
                let reasons: Vec<String> = decided.skips.into_iter().map(|s| s.reason).collect();
                let expected = why.map(|w| format!("ticket 2 is blocked by ticket 1 ({w})"));
                assert_eq!(
                    reasons,
                    expected.into_iter().collect::<Vec<_>>(),
                    "{blocker:?}, {stacks}"
                );
            }
        }
    }

    #[test]
    fn a_cycle_is_skipped_with_a_reason_and_what_waits_for_it_is_blocked() {
        let plan = plan(vec![
            template(1, "A", "2", "ready-for-agent"),
            template(2, "B", "1", "ready-for-agent"),
            template(3, "C", "3", "ready-for-agent"),
            template(4, "D", "1", "ready-for-agent"),
        ]);
        let list = plan.unwrap().choose(None).unwrap();
        let reasons: Vec<&str> = list.skips.iter().map(|s| s.reason.as_str()).collect();
        assert_eq!(
            reasons,
            [
                "ticket 1 waits for itself (in a cycle: ticket 1, ticket 2)",
                "ticket 2 waits for itself (in a cycle: ticket 1, ticket 2)",
                "ticket 3 waits for itself (in a cycle: ticket 3)",
            ]
        );
        let decided = startable(list.tickets, true);
        assert!(decided.tickets.is_empty());
        assert_eq!(
            decided.skips[0].reason,
            "ticket 4 is blocked by ticket 1 (ready-for-agent)"
        );
    }

    /// A small seeded generator (xorshift), so the laws need no new dependency.
    struct Random(u64);

    impl Random {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    #[test]
    fn the_laws_of_choosing_hold_over_random_tickets_and_blockers() {
        let mut random = Random(0x5EED);
        for round in 0..3000 {
            let count = 1 + random.below(7);
            // Each ticket's status and blockers, kept apart from what the code makes of them.
            let mut truth: BTreeMap<u64, (&str, Option<BTreeSet<u64>>)> = BTreeMap::new();
            for n in 1..=count {
                // Mostly ready ones, so that some are worked.
                let status = STATUSES[(random.below(16) % 9 % 8) as usize].0;
                let some = (0..random.below(3)).map(|_| 1 + random.below(count + 1));
                let blockers: BTreeSet<u64> = some.collect();
                let readable = random.below(8) > 0;
                truth.insert(n, (status, readable.then_some(blockers)));
            }
            let files = truth.iter().map(|(n, (status, blockers))| {
                let said = match blockers {
                    None => "something else".to_string(),
                    Some(b) if b.is_empty() => "None".to_string(),
                    Some(b) => {
                        let numbers: Vec<String> = b.iter().map(u64::to_string).collect();
                        numbers.join(", ")
                    }
                };
                template(*n, "T", &said, status)
            });
            let list = plan(files.collect()).unwrap().choose(None).unwrap();
            for stacks in [true, false] {
                let decided = startable(list.tickets.clone(), stacks);
                let worked: Vec<u64> = decided.tickets.iter().map(|t| t.number).collect();
                let finished = |n: &u64| {
                    truth
                        .get(n)
                        .is_some_and(|(s, _)| ["done", "closed"].contains(s))
                };
                for (at, n) in worked.iter().enumerate() {
                    let blockers = truth[n].1.as_ref().expect("never one that can't be read");
                    let met = |b: &u64| finished(b) || (stacks && worked[..at].contains(b));
                    assert!(
                        blockers.iter().all(met),
                        "round {round}: {truth:?} {worked:?}"
                    );
                }
                // Each ready ticket is worked or has a reason, never both, and no other is here.
                let skips = list.skips.iter().chain(&decided.skips);
                let mut all: Vec<u64> = skips.map(|s| s.number).chain(worked.clone()).collect();
                all.sort_unstable();
                let is_ready = |(n, (s, _)): (&u64, &(&str, _))| (*s == READY_LABEL).then_some(*n);
                let ready: Vec<u64> = truth.iter().filter_map(is_ready).collect();
                assert_eq!(all, ready, "round {round}: {truth:?}");
                // Where tickets stack, nothing that could have been worked is left out.
                if stacks {
                    let left = ready.iter().filter(|n| !worked.contains(n));
                    let could = |n: &&u64| {
                        let blockers = truth[n].1.as_ref();
                        let met = |b: &u64| finished(b) || worked.contains(b);
                        blockers.is_some_and(|b| b.iter().all(met))
                    };
                    assert_eq!(left.filter(could).count(), 0, "round {round}: {truth:?}");
                }
            }
        }
    }

    #[test]
    fn tickets_are_worked_blockers_first_then_by_number() {
        let plan = plan(vec![
            template(1, "A", "3", "ready-for-agent"),
            template(2, "B", "None", "ready-for-agent"),
            template(3, "C", "None", "ready-for-agent"),
        ]);
        let list = plan.unwrap().choose(None).unwrap();
        let order: Vec<u64> = list.tickets.iter().map(|t| t.number).collect();
        assert_eq!(order, [2, 3, 1]);
    }

    const URL: &str = "https://github.com/o/r/pull/7";
    const BRANCH: &str = "hakoniwa/plan-auth-2";

    fn shipped(text: &str) -> String {
        with_fields(text, &shipped_fields(URL, BRANCH))
    }

    /// `PR:` and `Branch:` as they are written, each line ended by `end`.
    fn links(end: &str) -> String {
        format!("PR: {URL}{end}Branch: {BRANCH}{end}")
    }

    #[test]
    fn a_shipped_tickets_status_changes_where_it_is_read_and_keeps_its_markdown() {
        let links = links("\n");
        let block = format!("Status: shipped\n{links}");
        for (before, after) in [
            (
                "# A\n\n**Status:** ready-for-agent\n\n- [ ] B\n",
                format!("# A\n\n**Status:** shipped\n{links}\n- [ ] B\n"),
            ),
            (
                "Status: ready-for-agent\n",
                format!("Status: shipped\n{links}"),
            ),
            (
                "- __Status__ : `needs-triage` \n",
                format!("- __Status__ : `shipped` \n{links}"),
            ),
            (
                "**Status: ready-for-agent**\nB\n",
                format!("**Status: shipped**\n{links}B\n"),
            ),
            // Examples and conversations say nothing about the ticket.
            (
                "# A\n```\nStatus: done\n```\nStatus: ready-for-agent\n## Comments\nStatus: done\n",
                format!(
                    "# A\n```\nStatus: done\n```\nStatus: shipped\n{links}## Comments\nStatus: done\n"
                ),
            ),
            // None that counts: under the title, or else on top.
            ("# A\n\nB\n", format!("# A\n\n{block}\nB\n")),
            ("# A\nB\n", format!("# A\n\n{block}\nB\n")),
            (
                "# A\n\n```\nStatus: done\n```\n\n## Comments\n\n**Status:** done\n",
                format!(
                    "# A\n\n{block}\n```\nStatus: done\n```\n\n## Comments\n\n**Status:** done\n"
                ),
            ),
            (
                "# Blocked by\n- 1\n",
                format!("{block}\n# Blocked by\n- 1\n"),
            ),
            (
                "\u{feff}## Comments\n",
                format!("\u{feff}{block}\n## Comments\n"),
            ),
            ("", block.clone()),
            // Without a last line end, none is added.
            (
                "Status: ready-for-agent",
                format!("Status: shipped\n{}", links.trim_end()),
            ),
            ("# A", format!("# A\n\n{}", block.trim_end())),
        ] {
            assert_eq!(shipped(before), after, "{before}");
        }
        let windows = shipped("# A\r\n**Status:** ready-for-agent\r\nB\r\n");
        let expected = format!("# A\r\n**Status:** shipped\r\n{}B\r\n", self::links("\r\n"));
        assert_eq!(windows, expected);
    }

    #[test]
    fn a_ticket_shipped_again_keeps_one_line_of_each_and_no_blocker_is_taken_for_one() {
        let old = "**Status:** ready-for-agent\n**Branch:** `old`\n\n**PR:** https://x/1\nB\n";
        let again = format!("**Status:** shipped\n**Branch:** `{BRANCH}`\n\n**PR:** {URL}\nB\n");
        assert_eq!(shipped(old), again);
        // A line left blank to be filled in.
        let blank = "Status: done\n**PR:**\nBranch:\n";
        let filled = format!("Status: shipped\n**PR:** {URL}\nBranch: {BRANCH}\n");
        assert_eq!(shipped(blank), filled);
        assert_eq!(shipped(&blank.replace(":**\n", ":** \n")), filled);
        // Markdown would be read into these values, so the line is written plainly.
        let fields = shipped_fields("https://github.com/o/a__b/pull/7", "b");
        let odd = with_fields("Status: done\nPR: `x`_\nBranch: x\n", &fields);
        assert_eq!(
            odd,
            "Status: shipped\nPR: https://github.com/o/a__b/pull/7\nBranch: b\n"
        );
        let blocker = "Status: ready-for-agent\n## Blocked by\n- PR: the parser\n";
        assert!(shipped(blocker).ends_with("## Blocked by\n- PR: the parser\n"));
    }

    /// Texts put together from random lines around a status line, or without one. What must
    /// change is known from how each was put together, not from reading it.
    #[test]
    fn shipping_changes_nothing_else_over_random_texts() {
        const LINES: [&str; 14] = [
            "",
            "# A title",
            "## Notes",
            "Some words, `code` and *marks*: more é",
            "- [ ] A criterion",
            "- PR: the parser",
            "  indented  ",
            "```\nStatus: done\nPR: x\n```",
            "~~~sh\n# no title\nBranch: x\n~~~",
            "```code``` is new",
            "Blocked by: 1\n",
            "## Blocked by\n\n- 2",
            "Statuses: many",
            "---",
        ];
        const STATUS_LINES: [(&str, &str); 4] = [
            ("**Status:** ready-for-agent", "**Status:** shipped"),
            ("Status: ready-for-agent", "Status: shipped"),
            ("- **Status**: `needs-triage`", "- **Status**: `shipped`"),
            ("status:READY-FOR-AGENT  ", "status:shipped  "),
        ];
        let mut random = Random(0xF11E);
        for _ in 0..5000 {
            let end = ["\n", "\r\n"][random.below(2) as usize];
            let mut some = |most: u64| -> String {
                let count = random.below(most);
                let lines = (0..count).map(|_| LINES[random.below(14) as usize]);
                lines.map(|l| l.replace('\n', end) + end).collect()
            };
            let (top, below) = (some(6), some(6));
            let comments = format!("## Comments{end}Status: done{end}PR: y{end}{}", some(3));
            let comments = ["", &comments][random.below(2) as usize];
            let read = |text: &str| read_file("02-b.md", text.into()).unwrap().unwrap();

            let (old, new) = STATUS_LINES[random.below(4) as usize];
            let text = format!("{top}{old}{end}{below}{comments}");
            let out = shipped(&text);
            let links = links(end);
            assert_eq!(out, format!("{top}{new}{end}{links}{below}{comments}"));
            assert_eq!(read(&out).status, Some(Status::Shipped), "{out}");
            assert_eq!(read(&out).blocked_by, read(&text).blocked_by, "{out}");
            assert_eq!(shipped(&out), out, "again");

            // With no status line, one block is added, and the rest reads as it did.
            let text = format!("{top}{below}{comments}");
            let out = shipped(&text);
            let block = format!("Status: shipped{end}{links}");
            // An empty text has no line end to go by.
            let block = if text.is_empty() { out.clone() } else { block };
            let (before, after) = out.split_once(&block).expect(&out);
            let kept = |cut: &str, rest: &str| format!("{cut}{rest}") == text;
            let cut = before.strip_suffix(end).unwrap_or(before);
            let rest = after.strip_prefix(end).unwrap_or(after);
            assert!(
                kept(before, after) || kept(cut, after) || kept(before, rest) || kept(cut, rest),
                "{text:?} {out:?}"
            );
            assert_eq!(read(&out).status, Some(Status::Shipped), "{out}");
            assert_eq!(read(&out).title, read(&text).title, "{out}");
            assert_eq!(read(&out).blocked_by, read(&text).blocked_by, "{out}");
            assert_eq!(shipped(&out), out, "again");
        }
    }

    // Whole pipelines, over real files.

    fn project(name: &str) -> PathBuf {
        let name = format!("hakoniwa-plans-{name}-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn put(dir: &Path, feature: &str, files: Vec<(String, String)>) {
        let folder = dir.join(".scratch").join(feature).join("issues");
        fs::create_dir_all(&folder).unwrap();
        for (name, text) in files {
            fs::write(folder.join(name), text).unwrap();
        }
    }

    const STAGE: &str = "[[pipeline]]\nname = \"tdd\"\nrole = \"dev\"\nskill = \"tdd\"\n\
                         per_ticket = true\nreviewers = [\"sec\"]\n";

    /// An app in `dir` with local tickets and these stages (and any `[worktrees]`).
    fn app(dir: &Path, stages: &str) -> App {
        let toml = format!(
            "[studio]\ntickets = \"local\"\n\
             [[agents]]\nid = \"dev\"\nharness = \"claude\"\n\
             [[agents]]\nid = \"kai\"\nharness = \"claude\"\n\
             [[agents]]\nid = \"sec\"\nharness = \"claude\"\n{stages}"
        );
        let mut app = App::from_config(&StudioConfig::parse_toml(&toml).unwrap());
        app.set_project_dir(dir.to_path_buf());
        app
    }

    fn command(app: &mut App, text: &str) {
        app.input.set(text);
        app.submit_command();
    }

    /// [`go_on_reviewed`], with every review passing.
    fn go_on(app: &mut App) -> Vec<String> {
        go_on_reviewed(app, &[])
    }

    /// Does what the app asks until it asks nothing: each run answers "Done." or, for a
    /// review, the next of `reviews`, and passes after the last. Returns the runs' prompts.
    /// An action `gh` would be needed for fails.
    fn go_on_reviewed(app: &mut App, reviews: &[&'static str]) -> Vec<String> {
        let mut reviews = reviews.iter().copied();
        let tools = crate::ship::Tools {
            git: "git".into(),
            gh: "/no/gh".into(),
            glab: "/no/glab".into(),
        };
        let mut prompts = Vec::new();
        while app.has_run_actions() {
            for action in app.take_run_actions() {
                match action {
                    RunAction::Ticket(TicketAction::ReadyPlans { tag, project, dir }) => {
                        app.apply_plans_ready(&tag, get_ready(&project, &dir))
                    }
                    RunAction::Ticket(TicketAction::List {
                        tag, named, local, ..
                    }) => {
                        assert!(named.is_empty());
                        app.apply_ticket_list(&tag, list_kept(&local.unwrap()));
                    }
                    RunAction::Worktree(WorktreeAction::Prepare { tag, request }) => {
                        let ready = crate::worktrees::ensure(&tools, &request);
                        let answer = crate::worktrees::WorktreeAnswer::Ready(ready);
                        app.apply_worktree_answer(&tag, answer);
                    }
                    RunAction::Worktree(WorktreeAction::Integrate { tag, request }) => {
                        let done = crate::worktrees::integrate(&tools, &request);
                        let answer = crate::worktrees::WorktreeAnswer::Integrated(done);
                        app.apply_worktree_answer(&tag, answer);
                    }
                    RunAction::Worktree(WorktreeAction::Remove { tag, removal }) => {
                        let removed = crate::worktrees::remove(&tools, &removal);
                        let answer = crate::worktrees::WorktreeAnswer::Removed(removed);
                        app.apply_worktree_answer(&tag, answer);
                    }
                    RunAction::Agent(AgentAction::Run {
                        agent,
                        prompt,
                        tag,
                        folder,
                        ..
                    }) => {
                        if let Some(folder) = folder.filter(|_| agent != "sec") {
                            let name = match prompt.contains("Clash") {
                                true => "clash.txt".to_string(),
                                false => format!("work-{}.txt", prompts.len()),
                            };
                            fs::write(folder.join(name), &prompt).unwrap();
                        }
                        let text = if agent == "sec" {
                            reviews.next().unwrap_or("Verdict: pass")
                        } else {
                            "Done."
                        };
                        prompts.push(prompt);
                        app.apply_run_update(&finished(&agent, &tag.unwrap(), text));
                    }
                    other => panic!("{other:?}"),
                }
            }
        }
        prompts
    }

    fn finished(agent: &str, tag: &str, text: &str) -> crate::dispatch::RunUpdate {
        let record = serde_json::json!({
            "v": 1, "agent": agent, "prompt": "", "ok": true, "tag": tag, "result": text,
        });
        crate::dispatch::RunUpdate::Finished(serde_json::from_value(record).unwrap())
    }

    /// The first line of each prompt that isn't a review's.
    fn worked(prompts: &[String]) -> Vec<&str> {
        let work = prompts.iter().filter(|p| !p.starts_with("Review"));
        work.map(|p| p.lines().next().unwrap()).collect()
    }

    fn logged(app: &App, text: &str) -> bool {
        app.logs.iter().any(|l| l.text.contains(text))
    }

    /// Nothing the app said names a local ticket as an issue.
    fn assert_no_issue_named(app: &App, prompts: &[String]) {
        let logs = app.logs.iter().map(|l| l.text.as_str());
        let question = app.current_approval().map(|a| a.summary.as_str());
        for text in logs
            .chain(prompts.iter().map(String::as_str))
            .chain(question)
        {
            let is_issue = |part: &str| part.starts_with(|c: char| c.is_ascii_digit());
            assert!(!text.split('#').skip(1).any(is_issue), "{text}");
        }
    }

    #[test]
    fn a_local_pipeline_works_the_only_ready_feature_and_logs_each_skip() {
        let dir = project("sole");
        put(
            &dir,
            "auth",
            vec![
                template(1, "Parse timeout", "03: Read config", "ready-for-agent"),
                template(2, "Add retry", "4", "ready-for-agent"),
                template(3, "Read config", "None", "ready-for-agent"),
                template(4, "Cap tries", "None", "shipped"),
                template(5, "Say why", "who knows", "ready-for-agent"),
            ],
        );
        put(&dir, "done", vec![template(1, "Old", "None", "done")]);
        let mut app = app(&dir, STAGE);
        command(&mut app, "/pipeline fix the done things of #67");
        let prompts = go_on(&mut app);
        assert_eq!(
            worked(&prompts),
            [
                "/tdd auth ticket 3: Read config",
                "/tdd auth ticket 1: Parse timeout"
            ]
        );
        let scratch = dir.join(".scratch").display().to_string();
        for (prompt, name) in prompts
            .iter()
            .zip(["03-read", "01-parse", "03-read", "01-parse"])
        {
            for path in [
                format!("files in {scratch}, not GitHub issues"),
                format!("The ticket is {scratch}/auth/issues/{name}"),
                format!("its spec is {scratch}/auth/spec.md"),
            ] {
                assert!(prompt.contains(&path), "{path}: {prompt}");
            }
        }
        assert!(logged(&app, "tdd: 2 ready-for-agent tickets for auth"));
        assert!(logged(
            &app,
            "[warn] tdd: ticket 2 is blocked by ticket 4 (shipped, so mark it done once it is merged)"
        ));
        assert!(logged(
            &app,
            "[warn] tdd: ticket 5 has a 'Blocked by' that can't be read"
        ));
        assert_eq!(app.pipeline[0].status, crate::config::StageStatus::Done);
        let issues: Vec<String> = prompts.iter().map(|p| p.replace("#67", "")).collect();
        app.logs.retain(|l| !l.text.contains("#67"));
        assert_no_issue_named(&app, &issues);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn without_ready_tickets_the_stage_says_so_and_ends() {
        let dir = project("none");
        let mut app = app(&dir, STAGE);
        command(&mut app, "/pipeline go");
        assert!(go_on(&mut app).is_empty());
        assert!(logged(&app, "tdd: no ready-for-agent tickets"));
        assert!(
            dir.join(".scratch").is_dir(),
            "there for the agents to write to"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn with_several_ready_features_it_asks_and_names_them() {
        let dir = project("several");
        for feature in ["auth", "login"] {
            put(
                &dir,
                feature,
                vec![template(1, "A", "None", "ready-for-agent")],
            );
        }
        let mut app = app(&dir, STAGE);
        command(&mut app, "/pipeline fix the login");
        assert!(go_on(&mut app).is_empty());
        assert_eq!(
            app.current_approval().unwrap().summary,
            "Pipeline: tdd couldn't list tickets: several features have ready-for-agent tickets: \
             auth, login. Name one: /pipeline --from tdd <feature>. Try again?"
        );
        // Named, it is worked, also from a later stage and by a path.
        for input in [
            "login",
            "--from tdd login",
            "--from tdd .scratch/login/spec.md",
        ] {
            command(&mut app, "/pipeline stop");
            command(&mut app, &format!("/pipeline {input}"));
            let prompts = go_on(&mut app);
            assert_eq!(worked(&prompts), ["/tdd login ticket 1: A"], "{input}");
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_named_ticket_that_isnt_ready_is_asked_about_also_after_a_restart() {
        let dir = project("named");
        put(
            &dir,
            "auth",
            vec![
                template(1, "A", "None", "needs-triage"),
                template(2, "B", "1", "ready-for-agent"),
                template(3, "C", "None", "ready-for-agent"),
            ],
        );
        let ask = || {
            let mut app = app(&dir, STAGE);
            let path = ".scratch/auth/issues";
            command(
                &mut app,
                &format!("/pipeline {path}/01-a.md {path}/02-b.md {path}/03-c.md"),
            );
            assert!(go_on(&mut app).is_empty());
            app
        };
        let question = "Pipeline: tdd: auth ticket 1: A isn't labelled ready-for-agent. Work it \
                        anyway? N works only ticket 3.";
        let mut asked = ask();
        assert_eq!(asked.current_approval().unwrap().summary, question);
        // Saved and loaded, as a restart does.
        let saved = asked.take_chain_change().unwrap().unwrap();
        let saved = serde_json::to_string(&saved).unwrap();
        let mut again = app(&dir, STAGE);
        again.resume_pipeline(serde_json::from_str(&saved).unwrap());
        assert_eq!(again.current_approval().unwrap().summary, question);
        again.approve(true);
        let prompts = go_on(&mut again);
        assert_eq!(
            worked(&prompts),
            [
                "/tdd auth ticket 1: A",
                "/tdd auth ticket 2: B",
                "/tdd auth ticket 3: C"
            ]
        );
        assert!(prompts[1].contains("/auth/issues/02-b.md, and its spec is"));
        assert_no_issue_named(&again, &prompts);

        let mut asked = ask();
        asked.approve(false);
        assert_eq!(worked(&go_on(&mut asked)), ["/tdd auth ticket 3: C"]);
        assert!(logged(
            &asked,
            "ticket 2 is blocked by ticket 1 (needs-triage)"
        ));
        assert_no_issue_named(&asked, &[]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_restart_goes_on_with_the_local_tickets_it_was_working() {
        let dir = project("restart");
        let files = vec![
            template(1, "A", "2", "ready-for-agent"),
            template(2, "B", "None", "ready-for-agent"),
        ];
        put(&dir, "auth", files);
        let mut stopped = app(&dir, STAGE);
        command(&mut stopped, "/pipeline auth");
        // Up to the tickets' runs, which are out when it stops.
        for _ in 0..2 {
            match stopped.take_run_actions().remove(0) {
                RunAction::Ticket(TicketAction::ReadyPlans { tag, .. }) => {
                    stopped.apply_plans_ready(&tag, Ok(()))
                }
                RunAction::Ticket(TicketAction::List { tag, local, .. }) => {
                    stopped.apply_ticket_list(&tag, list(&local.unwrap()))
                }
                other => panic!("{other:?}"),
            }
        }
        let saved = stopped.take_chain_change().unwrap().unwrap();
        let saved = serde_json::to_string(&saved).unwrap();
        let mut again = app(&dir, STAGE);
        again.resume_pipeline(serde_json::from_str(&saved).unwrap());
        let prompts = go_on(&mut again);
        assert_eq!(
            worked(&prompts),
            ["/tdd auth ticket 2: B", "/tdd auth ticket 1: A"]
        );
        let told = |p: &&String| p.matches("The ticket is ").count() == 1;
        assert_eq!(prompts.iter().filter(told).count(), 4, "{prompts:?}");
        assert_no_issue_named(&again, &prompts);
        let _ = fs::remove_dir_all(dir);
    }

    /// Works a ticket whose first review is `review`. The one prompt that sends it back,
    /// which holds the review's `point`, must give the paths of the ticket and its spec.
    fn assert_sent_back_with_its_files(name: &str, stage: &str, review: &'static str, point: &str) {
        let dir = project(name);
        let files = vec![template(1, "A", "None", "ready-for-agent")];
        put(&dir, "auth", files);
        let mut app = app(&dir, stage);
        command(&mut app, "/pipeline auth");
        let prompts = go_on_reviewed(&mut app, &[review]);
        let sent_back: Vec<&String> = prompts
            .iter()
            .filter(|p| p.contains(point) && !p.starts_with("Review"))
            .collect();
        let [prompt] = sent_back[..] else {
            panic!("not sent back once: {prompts:?}");
        };
        let feature = dir.join(".scratch/auth");
        for path in [
            format!("The ticket is {}", feature.join("issues/01-a.md").display()),
            format!("its spec is {}", feature.join("spec.md").display()),
        ] {
            assert!(prompt.contains(&path), "{path}: {prompt}");
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_fix_prompt_gives_the_paths_of_the_ticket_and_its_spec() {
        let review = "No rate limit.\nVerdict: block";
        assert_sent_back_with_its_files("fix-prompt", STAGE, review, "No rate limit.");
    }

    #[test]
    fn a_nit_prompt_gives_the_paths_of_the_ticket_and_its_spec() {
        let stage = format!("{STAGE}nit_round = true\n");
        let review = "Nit: a vague name.\nVerdict: pass with nits";
        assert_sent_back_with_its_files("nit-prompt", &stage, review, "Nit: a vague name.");
    }

    /// A pipeline that was saved while its tickets were being listed asks for the list again,
    /// but not for the plans' folder: listing is then all that can keep the plans out of git.
    #[test]
    fn a_restart_keeps_the_plans_out_of_git_before_it_lists_the_tickets() {
        let dir = repository("restart-exclude");
        let files = vec![template(1, "A", "None", "ready-for-agent")];
        put(&dir, "auth", files);
        let mut stopped = app(&dir, STAGE);
        command(&mut stopped, "/pipeline auth");
        match stopped.take_run_actions().remove(0) {
            RunAction::Ticket(TicketAction::ReadyPlans { tag, .. }) => {
                stopped.apply_plans_ready(&tag, Ok(()))
            }
            other => panic!("{other:?}"),
        }
        let saved = stopped.take_chain_change().unwrap().unwrap();
        let saved = serde_json::to_string(&saved).unwrap();
        assert_ne!(
            git(&dir, &["status", "--porcelain"]),
            "",
            "not kept out yet"
        );
        let mut again = app(&dir, STAGE);
        again.resume_pipeline(serde_json::from_str(&saved).unwrap());
        assert_eq!(worked(&go_on(&mut again)), ["/tdd auth ticket 1: A"]);
        assert_eq!(git(&dir, &["status", "--porcelain"]), "");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_named_feature_or_ticket_with_nothing_to_work_asks_and_says_why() {
        let dir = project("refused");
        put(
            &dir,
            "auth",
            vec![
                template(1, "A", "None", "done"),
                template(2, "B", "3", "needs-triage"),
            ],
        );
        for (input, why) in [
            (
                "auth",
                "found nothing to work for auth: no ready-for-agent tickets",
            ),
            (
                ".scratch/auth/issues/01-a.md",
                "found nothing to work for auth 01-a.md: ticket 1 is done",
            ),
            (
                ".scratch/auth/issues/02-b.md",
                "found nothing to work for auth 02-b.md: ticket 2 is blocked by ticket 3 (no such ticket)",
            ),
        ] {
            let mut app = app(&dir, STAGE);
            command(&mut app, &format!("/pipeline {input}"));
            assert!(go_on(&mut app).is_empty());
            let asked = &app.current_approval().unwrap().summary;
            assert_eq!(asked, &format!("Pipeline: tdd {why}. Try again?"));
        }
        let _ = fs::remove_dir_all(dir);
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let id = ["-c", "user.name=T", "-c", "user.email=t@example.com"];
        crate::dispatch::git(dir, &[&id[..], args].concat()).unwrap()
    }

    fn repository(name: &str) -> PathBuf {
        let dir = project(name);
        git(&dir, &["init", "-q", "-b", "main"]);
        git(&dir, &["commit", "-q", "--allow-empty", "-m", "first"]);
        dir
    }

    const POOL: &str = "[worktrees]\n\n[[pipeline]]\nname = \"tdd\"\nrole = [\"dev\", \"kai\"]\n\
                        skill = \"tdd\"\nper_ticket = true\n";

    #[test]
    fn a_pool_works_each_local_ticket_on_a_branch_of_its_own_feature() {
        let dir = repository("pool");
        for feature in ["auth", "login"] {
            put(
                &dir,
                feature,
                vec![
                    template(1, "A", "None", "ready-for-agent"),
                    template(2, "B", "None", "ready-for-agent"),
                    template(3, "C", "1", "ready-for-agent"),
                ],
            );
        }
        for feature in ["auth", "login"] {
            let mut app = app(&dir, POOL);
            command(&mut app, &format!("/pipeline {feature}"));
            let prompts = go_on(&mut app);
            assert_eq!(worked(&prompts).len(), 2, "{prompts:?}");
            assert!(logged(
                &app,
                "ticket 3 is blocked by ticket 1 (ready-for-agent)"
            ));
            assert!(logged(&app, "integrating ticket 1, ticket 2 in"));
            assert!(logged(&app, "committed what ticket 1 left uncommitted"));
            assert_eq!(app.pipeline[0].status, crate::config::StageStatus::Done);
            assert_no_issue_named(&app, &prompts);
            // The other feature's ticket 1 isn't under this one's, nor are any plans.
            let branch = format!("hakoniwa/plan-{feature}-1");
            let files = git(&dir, &["ls-tree", "-r", "--name-only", &branch]);
            assert_eq!(files.lines().count(), 1, "{files}");
            let message = git(&dir, &["log", "-1", "--format=%B", &branch]);
            assert_eq!(
                message,
                format!("Work on ticket 1 left uncommitted\n\nPlan: {feature} ticket 1")
            );
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn what_was_committed_is_logged_once_when_the_integration_moves_to_the_next_slot() {
        let dir = repository("busy-slot");
        let ready = |n| template(n, "A", "None", "ready-for-agent");
        put(&dir, "auth", vec![ready(1), ready(2)]);
        // The tickets take slots 0 and 1, so the integration's is slot 2, then 3. Below the
        // ports the system hands out, and each run of this test holds a slot 2 of its own.
        let (base, _held) = (21_000..30_000)
            .step_by(10)
            .find_map(|base| {
                let slot_2 = std::net::TcpListener::bind(("127.0.0.1", base + 2)).ok()?;
                let free = |first, count| crate::worktrees::busy_port(first, count).is_none();
                (free(base, 2) && free(base + 3, 1)).then_some((base, slot_2))
            })
            .unwrap();
        let ports = format!("[worktrees]\nport_base = {base}\nport_block = 1\n");
        let mut app = app(&dir, &POOL.replacen("[worktrees]\n", &ports, 1));
        command(&mut app, "/pipeline auth");
        go_on(&mut app);
        let times = |text: &str| app.logs.iter().filter(|l| l.text.contains(text)).count();
        assert_eq!(times("in use by another program; integrating on the"), 1);
        for n in [1, 2] {
            let note = format!("committed what ticket {n} left uncommitted");
            assert_eq!(times(&note), 1, "{note}");
        }
        assert_eq!(app.pipeline[0].status, crate::config::StageStatus::Done);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_conflict_between_local_tickets_names_them_as_tickets() {
        let dir = repository("clash");
        let clash = |n| template(n, "Clash", "None", "ready-for-agent");
        put(&dir, "auth", vec![clash(1), clash(2)]);
        let mut app = app(
            &dir,
            &format!("{POOL}[[pipeline]]\nname = \"qa\"\nrole = \"kai\"\n"),
        );
        command(&mut app, "/pipeline auth");
        go_on(&mut app);
        assert_eq!(
            app.current_approval().unwrap().summary,
            "Pipeline: tdd needs you. auth ticket 2: Clash conflicts with ticket 1 in clash.txt. \
             Go on without ticket 2? Its file stays as it is and its worktree and branch stay."
        );
        app.approve(true);
        let prompts = go_on(&mut app);
        assert!(logged(&app, "integrating again without ticket 2"));
        let handed_on = &prompts[0];
        assert!(
            handed_on.contains("merged ticket 1 in that order."),
            "{handed_on}"
        );
        assert!(handed_on.contains("conflicted: ticket 2. Their files stay as they are;"));
        assert_no_issue_named(&app, &prompts);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_plans_are_kept_out_of_git_once() {
        let dir = repository("exclude");
        put(
            &dir,
            "auth",
            vec![template(1, "A", "None", "ready-for-agent")],
        );
        let plans = dir.join(".scratch");
        for _ in 0..2 {
            get_ready(&dir, &plans).unwrap();
        }
        let exclude = fs::read_to_string(dir.join(".git/info/exclude")).unwrap();
        assert_eq!(exclude.lines().filter(|l| *l == "/.scratch/").count(), 1);
        assert_eq!(git(&dir, &["status", "--porcelain"]), "");

        // A project further down in the repository, and a name git would read as a pattern.
        get_ready(&dir.join("app"), &dir.join("app/[my] plans")).unwrap();
        fs::write(dir.join("app/[my] plans/spec.md"), "x").unwrap();
        assert_eq!(git(&dir, &["status", "--porcelain"]), "");

        let whole = get_ready(&dir, &dir).unwrap_err();
        assert!(whole.ends_with("is the whole repository, not a folder for plans"));

        // Outside the repository there is nothing to keep out.
        let other = project("exclude-other");
        get_ready(&dir, &other).unwrap();
        for dir in [dir, other] {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_the_plans_is_kept_out_of_git_wherever_it_leads() {
        use std::os::unix::fs::symlink;
        let dir = repository("exclude-link");
        let other = project("exclude-link-other");
        fs::create_dir_all(dir.join("plans")).unwrap();
        for (name, target) in [("outside", &other), ("inside", &dir.join("plans"))] {
            symlink(target, dir.join(name)).unwrap();
            for _ in 0..2 {
                get_ready(&dir, &dir.join(name)).unwrap();
            }
            fs::write(dir.join(name).join("spec.md"), "x").unwrap();
            assert_eq!(git(&dir, &["status", "--porcelain"]), "", "{name}");
        }
        let exclude = fs::read_to_string(dir.join(".git/info/exclude")).unwrap();
        for line in ["/outside", "/inside", "/plans/"] {
            assert_eq!(exclude.lines().filter(|l| *l == line).count(), 1, "{line}");
        }
        for dir in [dir, other] {
            let _ = fs::remove_dir_all(dir);
        }
    }

    /// A team may share the link itself. Git then commits where it leads, and never the plans.
    #[cfg(unix)]
    #[test]
    fn a_link_that_git_tracks_takes_no_plans_along() {
        let dir = repository("tracked-link");
        let other = project("tracked-link-other");
        let link = dir.join(".scratch");
        std::os::unix::fs::symlink(&other, &link).unwrap();
        git(&dir, &["add", "--all"]);
        git(&dir, &["commit", "-q", "-m", "link"]);
        get_ready(&dir, &link).unwrap();
        put(
            &dir,
            "auth",
            vec![template(1, "A", "None", "ready-for-agent")],
        );
        git(&dir, &["add", "--all"]);
        assert_eq!(git(&dir, &["status", "--porcelain"]), "");
        assert_eq!(git(&dir, &["ls-files"]), ".scratch");
        for dir in [dir, other] {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_pipeline_doesnt_start_while_git_tracks_its_plans() {
        let dir = repository("tracked");
        put(
            &dir,
            "auth",
            vec![template(1, "A", "None", "ready-for-agent")],
        );
        git(&dir, &["add", "--all"]);
        let mut app = app(&dir, STAGE);
        command(&mut app, "/pipeline auth");
        assert!(go_on(&mut app).is_empty());
        assert!(logged(
            &app,
            "can't start: git tracks files in .scratch (.scratch/auth/issues/01-a.md)"
        ));
        assert!(app.take_chain_change().is_none(), "no pipeline to save");
        // Untracked, it starts.
        git(&dir, &["rm", "-r", "-q", "--cached", ".scratch"]);
        command(&mut app, "/pipeline auth");
        assert_eq!(worked(&go_on(&mut app)), ["/tdd auth ticket 1: A"]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_pipeline_stopped_before_its_plans_are_ready_never_starts() {
        let dir = project("stopped");
        let mut app = app(&dir, STAGE);
        command(&mut app, "/pipeline go");
        command(&mut app, "/pipeline go");
        assert!(logged(&app, "already starting"));
        command(&mut app, "/pipeline");
        assert!(logged(
            &app,
            "starting, once its plans' folder is ready: go"
        ));
        assert!(!logged(&app, "usage:"));
        command(&mut app, "/pipeline stop");
        assert!(go_on(&mut app).is_empty());
        assert!(logged(&app, "stopped before it started"));
        assert!(!logged(&app, "started ("));
        let _ = fs::remove_dir_all(dir);
    }

    /// `plans_dir` holds other things too, such as `/wayfinder`'s maps with statuses of their
    /// own: they must not stop a feature that can be read.
    #[test]
    fn what_cant_be_read_is_passed_over_with_a_warning_unless_it_is_named() {
        let dir = project("unread");
        let ready = |title| template(1, title, "None", "ready-for-agent");
        put(&dir, "auth", vec![ready("A")]);
        put(&dir, "map", vec![template(1, "M", "None", "resolved")]);
        put(&dir, "old", vec![ready("X"), ready("Y")]);
        put(&dir, "My_Notes", vec![ready("N")]);
        fs::create_dir_all(dir.join(".scratch/Notes")).unwrap();
        let warnings = [
            "[warn] tdd: passed over: map/issues/01-m.md:7: unknown status 'resolved'",
            "[warn] tdd: passed over: old has two tickets 1: 01-x.md and 01-y.md",
            "[warn] tdd: passed over: 'My_Notes' can't be a feature's name",
        ];
        for (input, warned) in [("go", true), ("auth", false), (".scratch/auth", false)] {
            let mut app = app(&dir, STAGE);
            command(&mut app, &format!("/pipeline {input}"));
            assert_eq!(
                worked(&go_on(&mut app)),
                ["/tdd auth ticket 1: A"],
                "{input}"
            );
            for warning in warnings {
                assert_eq!(logged(&app, warning), warned, "{input}: {warning}");
            }
            assert!(!logged(&app, "'Notes'"), "it holds no tickets");
        }
        for (input, why) in [
            ("map", "unknown status 'resolved'"),
            ("old", "old has two tickets 1"),
            (".scratch/My_Notes", "'My_Notes' can't be a feature's name"),
        ] {
            let mut app = app(&dir, STAGE);
            command(&mut app, &format!("/pipeline {input}"));
            assert!(go_on(&mut app).is_empty(), "{input}");
            let asked = &app.current_approval().unwrap().summary;
            assert!(asked.contains(why), "{input}: {asked}");
        }
        // With nothing else to work, the log still says what was passed over.
        fs::remove_dir_all(dir.join(".scratch/auth")).unwrap();
        let mut app = app(&dir, STAGE);
        command(&mut app, "/pipeline go");
        assert!(go_on(&mut app).is_empty());
        for warning in warnings {
            assert!(logged(&app, warning), "{warning}");
        }
        assert!(logged(&app, "tdd: no ready-for-agent tickets"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn misnamed_folders_are_named_in_order() {
        let names: Vec<String> = (10..40).map(|n| format!("My_{n}")).collect();
        let dir = project("misnamed-order");
        for name in names.iter().rev() {
            fs::create_dir_all(dir.join(name).join("issues")).unwrap();
        }
        let (_, misnamed) = features(&dir).unwrap();
        let expected: Vec<String> = names.iter().map(|n| bad_name(n)).collect();
        assert_eq!(misnamed, expected);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_git_failure_names_the_plans_folder() {
        let dir = project("broken-git");
        fs::create_dir_all(dir.join(".git")).unwrap();
        let plans = dir.join(".scratch");
        let e = get_ready(&dir, &plans).unwrap_err();
        let start = format!(
            "couldn't keep {} out of git: git rev-parse",
            plans.display()
        );
        assert!(e.starts_with(&start), "{e}");
        let _ = fs::remove_dir_all(dir);
    }
}
