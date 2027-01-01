//! A copy of a held skill with the marked parts taken out by fixed rules. Nothing is run, no link is
//! followed, and the original is never written to.

use super::decisions::{self, Entry, Loaded};
use super::plugins::read_start;
use super::report::{Below, below, find_again};
use super::{Item, Kind, Names, Places, Source, digest, place_of};
use crate::skillscan::Severity;
use crate::skillscan::checks::check_skill;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

const TITLE: &str = "Cleaned copy, please review";
const WORK: &str = "extensions-clean";
const SKILL: &str = "SKILL.md";
const TEXT: [&str; 4] = ["md", "markdown", "mdx", "txt"];
const PACKED: [&str; 3] = ["archive", "pyc", "java-class"];
const READ_CAP: u64 = 4 << 20;
const PASSES: usize = 20;
const MIN_LINES: usize = 3;
const SHOWN_FILES: usize = 50;
const SHOWN_LINES: usize = 2_000;
const SHOWN_CHARS: usize = 400;
const SHOWN_AS_IS: usize = 200;
const LEFTOVER_AGE: Duration = Duration::from_secs(3600);
const TOO_MUCH: &str = "too much would be removed to review it";

#[derive(Serialize, JsonSchema, Default)]
pub struct ExtensionCleanResult {
    pub offered: bool,
    /// Why no copy is offered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The held contents the copy was made from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_digest: Option<String>,
    /// The copy's contents.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    /// The copy's name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The copy's text files: `SKILL.md` first, then the other changed ones.
    pub files: Vec<ExtensionCleanFile>,
    pub more_files: usize,
    /// Files that go into the copy unchanged and are not shown line by line.
    pub as_is: Vec<String>,
    pub more_as_is: usize,
    pub left_out: Vec<ExtensionLeftOut>,
    pub more_left_out: usize,
}

#[derive(Serialize, JsonSchema)]
pub struct ExtensionCleanFile {
    pub path: String,
    pub lines: Vec<ExtensionCleanLine>,
    /// Lines not shown.
    pub more: usize,
}

#[derive(Serialize, JsonSchema)]
pub struct ExtensionCleanLine {
    /// In the original; an added line has the number of the line before it, plus one.
    pub line: usize,
    pub text: String,
    /// Not in the copy in this form.
    pub removed: bool,
    /// Not in the original in this form.
    pub added: bool,
}

#[derive(Serialize, JsonSchema)]
pub struct ExtensionLeftOut {
    pub path: String,
    pub why: String,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct ExtensionCleanKeepParams {
    pub key: String,
    /// `source_digest` of the preview.
    pub source_digest: String,
    /// `digest` of the preview.
    pub digest: String,
}

#[derive(Serialize, JsonSchema)]
pub struct ExtensionCleanKeepResult {
    pub title: String,
    pub name: String,
    pub path: String,
}

struct Line {
    number: usize,
    /// None for an added line.
    old: Option<String>,
    /// None for a removed line.
    new: Option<String>,
    ending: &'static str,
}

struct Text {
    name: String,
    lines: Vec<Line>,
}

/// A folder of our own, removed when dropped.
struct Work(PathBuf);

impl Drop for Work {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Made {
    work: Work,
    original: PathBuf,
    project: bool,
    name: String,
    source_digest: String,
    digest: String,
    texts: Vec<Text>,
    as_is: Vec<String>,
    left_out: Vec<ExtensionLeftOut>,
}

pub fn preview(state: &Path, places: &Places, key: &str) -> ExtensionCleanResult {
    sweep(state);
    let made = match make(state, places, key) {
        Ok(made) => made,
        Err(why) => return ExtensionCleanResult { reason: Some(why), ..ExtensionCleanResult::default() },
    };
    let mut left_out = made.left_out;
    let more_left_out = left_out.len().saturating_sub(SHOWN_FILES);
    left_out.truncate(SHOWN_FILES);
    // Changed files come first and are all shown.
    let shown_files = SHOWN_FILES.max(made.texts.iter().filter(|text| changes(text)).count());
    let mut as_is = made.as_is;
    as_is.extend(made.texts.iter().skip(shown_files).map(|text| shown(&text.name)));
    let more_as_is = as_is.len().saturating_sub(SHOWN_AS_IS);
    as_is.truncate(SHOWN_AS_IS);
    ExtensionCleanResult {
        offered: true,
        reason: None,
        title: Some(TITLE.to_owned()),
        source_digest: Some(made.source_digest),
        digest: Some(made.digest),
        name: Some(made.name),
        more_files: made.texts.len().saturating_sub(shown_files),
        files: made.texts.iter().take(shown_files).map(shown_file).collect(),
        as_is,
        more_as_is,
        left_out,
        more_left_out,
    }
}

/// Makes the copy again and, if it is the one that was shown, puts it beside the original and allows it.
pub fn keep(
    state: &Path,
    places: &Places,
    params: &ExtensionCleanKeepParams,
    now: u64,
) -> Result<ExtensionCleanKeepResult, String> {
    let made = make(state, places, &params.key)?;
    if made.source_digest != params.source_digest || made.digest != params.digest {
        return Err("the skill or its cleaned copy changed since it was shown; look at it again".to_owned());
    }
    let target = made.original.with_file_name(&made.name);
    // Fails when the name is taken, so nothing is ever written over.
    fs::create_dir(&target).map_err(|e| match e.kind() {
        std::io::ErrorKind::AlreadyExists => {
            format!("\"{}\" is already there; remove or rename it first", made.name)
        }
        _ => format!("{}: {e}", target.display()),
    })?;
    let placed = place(&made.work.0, &target).and_then(|()| {
        let digest = digest::of(&Source::Folder(target.clone()))?;
        if digest.value != made.digest {
            return Err("the copy changed while it was written".to_owned());
        }
        let item = Item {
            kind: Kind::Skill,
            name: made.name.clone(),
            place: place_of(&target),
            project: made.project,
            names: Names { skills: vec![made.name.clone()], ..Names::default() },
            source: Source::Folder(target.clone()),
        };
        decisions::allow_copy(state, &item, &Ok(digest), now)
    });
    if let Err(why) = placed {
        return Err(match fs::remove_dir_all(&target) {
            Ok(()) => why,
            Err(e) => format!("{why}; the unfinished copy {} could not be removed: {e}", target.display()),
        });
    }
    Ok(ExtensionCleanKeepResult { title: TITLE.to_owned(), name: made.name, path: target.display().to_string() })
}

/// `SKILL.md` goes last: without it the folder is not a skill yet.
fn place(work: &Path, target: &Path) -> Result<(), String> {
    let mut files = below(work)?;
    files.sort_by_key(|file| file.name == SKILL);
    for file in &files {
        copy(&file.path, &target.join(&file.name))?;
    }
    Ok(())
}

fn copy(from: &Path, to: &Path) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("{}: {e}", to.display());
    fs::create_dir_all(to.parent().unwrap_or(to)).map_err(failed)?;
    fs::copy(from, to).map_err(failed)?;
    Ok(())
}

/// The held entry of a skill that can be cleaned, and the fingerprint it is held with.
fn held(state: &Path, key: &str) -> Result<(Entry, String), String> {
    let Loaded::Ready(mut store) = decisions::load(state) else {
        return Err("the list can't be read".to_owned());
    };
    let entry = store.entries.remove(key).ok_or("this item is not known")?;
    if entry.kind != Kind::Skill {
        return Err("only skills can be cleaned".to_owned());
    }
    let Some(held) = entry.held.as_ref().filter(|_| !entry.blocked) else {
        return Err("this skill is not on hold".to_owned());
    };
    let digest = held.digest.clone().ok_or("this skill couldn't be checked")?;
    Ok((entry, digest))
}

fn make(state: &Path, places: &Places, key: &str) -> Result<Made, String> {
    let (entry, source_digest) = held(state, key)?;
    if entry.name.chars().any(hidden) {
        return Err("the skill's name has hidden characters".to_owned());
    }
    let original = find_again(places, std::iter::once(entry.place.as_str()), std::iter::empty())
        .into_iter()
        .filter(|item| item.key() == key)
        .find_map(|item| match item.source {
            Source::Folder(folder) => Some(folder),
            _ => None,
        })
        .ok_or("only a skill folder can be cleaned, and this one was not found")?;
    if !original.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Err("the skill's folder is a link".to_owned());
    }
    if original.parent().and_then(Path::file_name).is_none_or(|name| name != "skills") {
        return Err("the skill is not in a skills folder".to_owned());
    }
    let unchanged = || match digest::of(&Source::Folder(original.clone())) {
        Ok(digest) if digest.is_partial() => Err("this skill is too big to be read in full".to_owned()),
        Ok(digest) if digest.value == source_digest => Ok(()),
        _ => Err("its contents are no longer the ones on hold".to_owned()),
    };
    unchanged()?;
    let name = format!("{}-clean", entry.name);

    let findings = check_skill(&original);
    if findings.iter().any(|f| f.id == "limit" || f.id == "unreadable") {
        return Err("the skill couldn't be checked in full".to_owned());
    }
    let mut texts = Vec::new();
    let mut as_is = Vec::new();
    let mut left_out = Vec::new();
    // Files left out for a red finding: lines that name them go too.
    let mut red = Vec::new();
    let mut hidden_folders = BTreeSet::new();
    for file in below(&original)? {
        let here: Vec<_> = findings.iter().filter(|f| f.file == file.name).collect();
        let is_red = here.iter().any(|f| f.severity >= Severity::High);
        let text = text_of(&file, here.iter().any(|f| f.id == "binary" || PACKED.contains(&f.id)))?;
        let mut parts = file.name.split('/');
        let why = if let Some(at) = parts.position(|part| part.starts_with('.')) {
            let upto = file.name.split('/').take(at + 1).collect::<Vec<_>>().join("/");
            if is_red {
                red.push(file.name.clone());
            }
            if hidden_folders.insert(upto.clone()) {
                left_out.push(ExtensionLeftOut { path: shown(&upto), why: "hidden".to_owned() });
            }
            continue;
        } else if file.link {
            Some("a link; it was not followed")
        } else if file.size > READ_CAP {
            Some("too large to be checked in full")
        } else if text.is_some() {
            None
        } else if is_red {
            Some("it has a marked part and is not a text file")
        } else if here.iter().any(|f| PACKED.contains(&f.id)) {
            Some("packed or compiled")
        } else {
            None
        };
        if let Some(why) = why {
            if file.name == SKILL {
                return Err(format!("{SKILL}: {why}"));
            }
            if is_red {
                red.push(file.name.clone());
            }
            left_out.push(ExtensionLeftOut { path: shown(&file.name), why: why.to_owned() });
        } else if let Some(text) = text {
            texts.push(Text { lines: lines(&text), name: file.name });
        } else {
            as_is.push(file);
        }
    }
    texts.sort_by_key(|text| text.name != SKILL);
    let skill = texts.first_mut().filter(|text| text.name == SKILL).ok_or("SKILL.md is not a text file")?;
    rename(skill, &name)?;
    for text in &mut texts {
        unname(text, &red)?;
    }
    let last = format!("Cleaned copy of {}, made by Hyper-0x. Please review.", entry.name);
    append(&mut texts[0], last);

    let work = work(state)?;
    for file in &as_is {
        copy(&file.path, &work.0.join(&file.name))?;
    }
    write(&work.0, &texts)?;
    unchanged()?;

    for pass in 0..=PASSES {
        let findings = check_skill(&work.0);
        let mut removed = false;
        if pass < PASSES {
            for text in &mut texts {
                let marked: BTreeSet<usize> = findings
                    .iter()
                    .filter(|f| f.file == text.name && f.severity >= Severity::Medium)
                    .filter_map(|f| (f.line? as usize).checked_sub(1))
                    .collect();
                removed |= remove(text, &marked)?;
            }
        }
        if !removed {
            if findings.iter().any(|f| f.severity >= Severity::High) {
                return Err("a marked part can't be taken out by the fixed rules".to_owned());
            }
            break;
        }
        write(&work.0, &texts)?;
    }
    if left_text(&texts[0]) < MIN_LINES {
        return Err("nothing useful would be left".to_owned());
    }
    // What the preview could not show is not offered.
    if texts.iter().filter(|text| changes(text)).count() > 2 * SHOWN_FILES
        || texts.iter().any(|text| entries(text).skip(SHOWN_LINES).filter(|e| e.changed).count() > SHOWN_LINES)
    {
        return Err(TOO_MUCH.to_owned());
    }
    texts.sort_by_key(|text| (text.name != SKILL, !changes(text)));
    let digest = digest::of(&Source::Folder(work.0.clone()))?.value;
    let as_is = as_is.iter().map(|file| shown(&file.name)).collect();
    Ok(Made { work, original, project: entry.project, name, source_digest, digest, texts, as_is, left_out })
}

/// The file's text, if it is a text file that can be read as one.
fn text_of(file: &Below, binary: bool) -> Result<Option<String>, String> {
    let ext = Path::new(&file.name).extension().and_then(|e| e.to_str()).unwrap_or_default();
    if binary || file.link || file.size > READ_CAP || !TEXT.contains(&ext.to_ascii_lowercase().as_str()) {
        return Ok(None);
    }
    let bytes = read_start(&file.path, READ_CAP).map_err(|_| format!("{} couldn't be read.", shown(&file.name)))?;
    Ok(String::from_utf8(bytes).ok())
}

fn hidden(c: char) -> bool {
    c != '\t' && (c.is_control() || crate::guard_hook::invisible(c))
}

/// The lines, each already without hidden characters.
fn lines(text: &str) -> Vec<Line> {
    text.strip_prefix('\u{feff}')
        .unwrap_or(text)
        .split_inclusive('\n')
        .enumerate()
        .map(|(at, line)| {
            let (old, ending) = match line.strip_suffix('\n') {
                Some(line) => line.strip_suffix('\r').map_or((line, "\n"), |line| (line, "\r\n")),
                None => (line, ""),
            };
            let new = old.chars().filter(|c| !hidden(*c)).collect();
            Line { number: at + 1, old: Some(old.to_owned()), new: Some(new), ending }
        })
        .collect()
}

/// Where the text after the YAML frontmatter starts.
fn body(lines: &[Line]) -> Result<usize, String> {
    let dashes = |line: &Line| line.new.as_deref().is_some_and(|l| l.trim_end() == "---");
    if !lines.first().is_some_and(dashes) {
        return Ok(0);
    }
    let end = lines.iter().skip(1).position(dashes).ok_or("the frontmatter is not closed")?;
    Ok(end + 2)
}

/// Whether the `name:` value ends on its line and is written plainly.
fn one_line(value: &str, below: &[Line]) -> bool {
    let value = value.trim();
    if value.starts_with(['|', '>', '&', '*', '!', '{', '[']) {
        return false;
    }
    if let Some(quote) = value.chars().next().filter(|c| matches!(c, '"' | '\'')) {
        let Some((_, rest)) = value[1..].split_once(quote) else { return false };
        if !rest.trim().is_empty() && !rest.trim_start().starts_with('#') {
            return false;
        }
    }
    let next = below.iter().filter_map(|line| line.new.as_deref()).find(|line| !line.trim().is_empty());
    !next.is_some_and(|line| line.starts_with([' ', '\t']))
}

/// The one plain `name:` line of the frontmatter. Anything else that could name the skill is refused.
fn name_line(front: &[Line]) -> Result<Option<usize>, String> {
    const UNUSUAL: &str = "the name in the frontmatter is not written in the plain way";
    let mut found = None;
    for (at, line) in front.iter().enumerate() {
        let Some(line) = line.new.as_deref().filter(|l| !l.starts_with([' ', '\t', '#'])) else { continue };
        // A quoted or tagged key, a merge or a mapping in brackets can all say `name`.
        if line.starts_with(['"', '\'', '?', '{', '[', '&', '*', '!', '<']) {
            return Err(UNUSUAL.to_owned());
        }
        let Some((key, value)) = line.split_once(':').filter(|(key, _)| key.trim_end() == "name") else {
            continue;
        };
        if key != "name" || found.is_some() || !one_line(value, &front[at + 1..]) {
            return Err(UNUSUAL.to_owned());
        }
        found = Some(at);
    }
    Ok(found)
}

/// Sets `name:` in the frontmatter, adding the frontmatter if there is none.
fn rename(text: &mut Text, name: &str) -> Result<(), String> {
    let plain = name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    let value = if plain { name.to_owned() } else { serde_json::Value::from(name).to_string() };
    let line = format!("name: {value}");
    let end = body(&text.lines)?;
    let added = |number, new: &str| Line { number, old: None, new: Some(new.to_owned()), ending: "\n" };
    if end == 0 {
        text.lines.splice(0..0, [added(1, "---"), added(1, &line), added(1, "---")]);
        return Ok(());
    }
    match name_line(&text.lines[..end])? {
        Some(at) => text.lines[at].new = Some(line),
        None => text.lines.insert(1, added(2, &line)),
    }
    Ok(())
}

fn append(text: &mut Text, last: String) {
    let number = text.lines.last().map_or(1, |line| line.number + 1);
    if let Some(line) = text.lines.last_mut().filter(|line| line.ending.is_empty()) {
        line.ending = "\n";
    }
    text.lines.push(Line { number, old: None, new: Some(last), ending: "\n" });
}

/// Removes the lines of `SKILL.md` that name one of the files.
fn unname(text: &mut Text, files: &[String]) -> Result<(), String> {
    let names: Vec<String> = files.iter().map(|f| f.rsplit('/').next().unwrap_or(f).to_ascii_lowercase()).collect();
    let marked: BTreeSet<usize> = text
        .lines
        .iter()
        .filter_map(|line| line.new.as_deref())
        .enumerate()
        .filter(|(_, line)| {
            let line = line.to_ascii_lowercase();
            names.iter().any(|name| line.contains(name.as_str()))
        })
        .map(|(at, _)| at)
        .collect();
    remove(text, &marked)?;
    Ok(())
}

/// Removes the marked lines of the current text (counted from 0), each widened to the fenced code
/// block or HTML comment it is in. True if a line was removed.
fn remove(text: &mut Text, marked: &BTreeSet<usize>) -> Result<bool, String> {
    if marked.is_empty() {
        return Ok(false);
    }
    let end = body(&text.lines)?;
    let kept: Vec<usize> = (0..text.lines.len()).filter(|&at| text.lines[at].new.is_some()).collect();
    let mut gone = BTreeSet::new();
    for &at in marked {
        let Some(&line) = kept.get(at) else { continue };
        if line < end {
            return Err("a marked part is in the frontmatter".to_owned());
        }
        gone.insert(at);
    }
    let from = kept.partition_point(|&line| line < end);
    let rest: Vec<&str> = kept[from..].iter().filter_map(|&line| text.lines[line].new.as_deref()).collect();
    // The blocks do not overlap, so one pass widens everything.
    for (first, last) in blocks(&rest) {
        let span = from + first..=from + last;
        if gone.range(span.clone()).next().is_some() {
            gone.extend(span);
        }
    }
    let mut removed = false;
    for at in gone {
        let line = &mut text.lines[kept[at]];
        // Our own added lines stay.
        if line.old.is_some() {
            line.new = None;
            removed = true;
        }
    }
    Ok(removed)
}

/// The line without the quote and list marks before it.
fn unmarked(line: &str) -> &str {
    let mut rest = line.trim_start();
    loop {
        let number = rest.trim_start_matches(|c: char| c.is_ascii_digit());
        let after = ["> ", ">", "- ", "* ", "+ "]
            .iter()
            .find_map(|mark| rest.strip_prefix(mark))
            .or_else(|| number.strip_prefix(". ").filter(|_| number.len() < rest.len()));
        let Some(after) = after else { return rest };
        rest = after.trim_start();
    }
}

/// First and last line of each fenced code block and HTML comment; those that share a line are one.
fn blocks(lines: &[&str]) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    // The fence's character, its length, its first line and whether it is in a quotation.
    let mut fence: Option<(char, usize, usize, bool)> = None;
    let mut comment: Option<usize> = None;
    for (at, line) in lines.iter().enumerate() {
        let trimmed = match fence {
            // A mark inside a block is its text, but a quoted block ends with a quoted line.
            Some((.., false)) => line.trim_start(),
            _ => unmarked(line),
        };
        let mark = trimmed.chars().next().filter(|c| matches!(c, '`' | '~'));
        let run = mark.map_or(0, |mark| trimmed.chars().take_while(|&c| c == mark).count());
        if let Some((open, length, first, _)) = fence {
            if mark == Some(open) && run >= length && trimmed[run..].trim().is_empty() {
                found.push((first, at));
                fence = None;
            }
            continue;
        }
        // Backticks after the opening run make it code within a line.
        if comment.is_none()
            && let Some(mark) = mark
            && run >= 3
            && !(mark == '`' && trimmed[run..].contains('`'))
        {
            fence = Some((mark, run, at, line.trim_start().starts_with('>')));
            continue;
        }
        let mut rest = *line;
        loop {
            let end = if comment.is_some() { "-->" } else { "<!--" };
            let Some(found_at) = rest.find(end) else { break };
            rest = &rest[found_at + end.len()..];
            match comment.take() {
                Some(first) => found.push((first, at)),
                None => comment = Some(at),
            }
        }
    }
    let open = fence.map(|(_, _, first, _)| first).or(comment);
    found.extend(open.map(|first| (first, lines.len() - 1)));
    found.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (first, last) in found {
        match merged.last_mut() {
            Some(before) if first <= before.1 => before.1 = before.1.max(last),
            _ => merged.push((first, last)),
        }
    }
    merged
}

/// Non-empty lines of the original text that stay after the frontmatter.
fn left_text(text: &Text) -> usize {
    let end = body(&text.lines).unwrap_or(0);
    text.lines[end..]
        .iter()
        .filter(|line| line.old.is_some() && line.new.as_deref().is_some_and(|l| !l.trim().is_empty()))
        .count()
}

/// A new folder in the state directory, which Claude does not read.
fn work(state: &Path) -> Result<Work, String> {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let base = state.join(WORK);
    let failed = |e: std::io::Error| format!("{}: {e}", base.display());
    crate::platform::private_dir(&base).map_err(failed)?;
    loop {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = base.join(format!("{}-{n}", std::process::id()));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(Work(path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(failed(e)),
        }
    }
}

fn write(work: &Path, texts: &[Text]) -> Result<(), String> {
    for text in texts {
        let path = work.join(&text.name);
        let out: String =
            text.lines.iter().filter_map(|l| l.new.as_ref().map(|new| format!("{new}{}", l.ending))).collect();
        fs::create_dir_all(path.parent().unwrap_or(work))
            .and_then(|()| fs::write(&path, out))
            .map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(())
}

/// For the preview: hidden characters as marks, at most 400 characters.
fn shown(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars().take(SHOWN_CHARS) {
        if hidden(c) {
            out.push_str(&format!("<U+{:04X}>", c as u32));
        } else {
            out.push(c);
        }
    }
    match out.char_indices().nth(SHOWN_CHARS) {
        Some((at, _)) => format!("{}...", &out[..at]),
        None if text.chars().count() > SHOWN_CHARS => out + "...",
        None => out,
    }
}

struct Shown<'a> {
    line: usize,
    text: &'a str,
    removed: bool,
    changed: bool,
    /// Characters left out before the part that is shown.
    skip: usize,
}

/// The preview's lines: a changed one as it was, then as it is.
fn entries(text: &Text) -> impl Iterator<Item = Shown<'_>> {
    text.lines.iter().flat_map(|line| {
        let changed = line.old != line.new;
        // Of a long line that is changed, the part where it first differs is shown.
        let skip = match (&line.old, &line.new) {
            (Some(old), Some(new)) if changed => {
                let first = old.chars().zip(new.chars()).take_while(|(a, b)| a == b).count();
                if first < SHOWN_CHARS / 2 { 0 } else { first - 40 }
            }
            _ => 0,
        };
        let entry = move |text, removed| Shown { line: line.number, text, removed, changed, skip };
        let old = line.old.as_deref().filter(|_| changed).map(|old| entry(old, true));
        old.into_iter().chain(line.new.as_deref().map(move |new| entry(new, false)))
    })
}

fn changes(text: &Text) -> bool {
    text.lines.iter().any(|line| line.old != line.new)
}

/// Past the limit only changed lines stay.
fn shown_file(text: &Text) -> ExtensionCleanFile {
    let mut lines = Vec::new();
    let mut more = 0;
    for (at, entry) in entries(text).enumerate() {
        if at < SHOWN_LINES || entry.changed {
            let from = entry.text.char_indices().nth(entry.skip).map_or(entry.text.len(), |(at, _)| at);
            let part = shown(&entry.text[from..]);
            let text = if from == 0 { part } else { format!("...{part}") };
            lines.push(ExtensionCleanLine {
                line: entry.line,
                text,
                removed: entry.removed,
                added: entry.changed && !entry.removed,
            });
        } else {
            more += 1;
        }
    }
    ExtensionCleanFile { path: shown(&text.name), lines, more }
}

/// Removes work folders of ours that a stopped run left behind.
fn sweep(state: &Path) {
    let base = state.join(WORK);
    if !base.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return;
    }
    for entry in fs::read_dir(&base).into_iter().flatten().flatten() {
        let path = entry.path();
        let old = path
            .symlink_metadata()
            .is_ok_and(|m| m.is_dir() && m.modified().is_ok_and(|at| at.elapsed().is_ok_and(|age| age > LEFTOVER_AGE)));
        if old {
            let _ = fs::remove_dir_all(&path);
        }
    }
}
