//! The action checker's rules: which agent actions are allowed, asked about or blocked. `check` is
//! pure: no files, no network, and nothing from the rest of the core. The formats are
//! `hyperox.rules/1`. The strictest matching rule wins; there is no allow rule.

use std::collections::BTreeSet;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use serde::de::{Deserialize, Deserializer, Error, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};

/// What an action does. The names are the `action` values of the rules file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    CommandRun,
    FileRead,
    FileWrite,
    FileDelete,
    NetGet,
    NetSend,
    PackageInstall,
    ToolCall,
    SessionLimit,
}

/// What the checker noticed about an action. The names are the `trait` values of the rules file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Trait {
    /// Contains a known key format, or data from a secret file.
    Secret,
    /// Runs something it just downloaded.
    DownloadRun,
    /// The checker can't tell what it does.
    Unreadable,
    /// Makes something public.
    Publish,
    /// Throws away uncommitted or shared git work.
    HistoryWipe,
    /// Touches files above or outside the project.
    OutsideProject,
    /// Deletes a folder with everything in it.
    Recursive,
    /// The target is a whole drive, the home folder, or a folder that contains the project.
    WholeTree,
    /// A web address that carries a long unknown value.
    DataInUrl,
    /// Sets something to run later.
    Persist,
    /// Changes the protection itself.
    GuardChange,
    /// The package doesn't exist in its registry.
    NotFound,
}

/// One thing a tool call does. A tool call can be several actions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Action {
    pub kind: Kind,
    /// The whole command text (`command.run`).
    pub command: Option<String>,
    /// The program's bare lower-case name, without folder or `.exe` (`command.run`).
    pub program: Option<String>,
    /// Absolute, `/` separators, `.` and `..` resolved by text only (`file.*`).
    pub path: Option<String>,
    /// Lower-case host without port, user or trailing dot (`net.*`).
    pub host: Option<String>,
    pub manager: Option<String>,
    pub package: Option<String>,
    pub server: Option<String>,
    pub tool: Option<String>,
    pub traits: BTreeSet<Trait>,
}

impl Action {
    pub fn new(kind: Kind) -> Self {
        Action {
            kind,
            command: None,
            program: None,
            path: None,
            host: None,
            manager: None,
            package: None,
            server: None,
            tool: None,
            traits: BTreeSet::new(),
        }
    }
}

/// Where the action happens. Both are absolute with `/` separators and no trailing one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub project: String,
    pub home: String,
}

/// What a rule does. `Off` only comes from a personal `adjust`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Effect {
    Off,
    Log,
    Ask,
    Block,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Decision {
    Allow,
    Ask,
    Block,
}

/// Whose rules a set holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    BuiltIn,
    Personal,
    Company(String),
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Origin::BuiltIn => f.write_str("built-in"),
            Origin::Personal => f.write_str("personal"),
            Origin::Company(id) => write!(f, "company:{id}"),
        }
    }
}

/// One rules document.
#[derive(Clone, Debug)]
pub struct RuleSet {
    pub origin: Origin,
    pub version: u64,
    rules: Vec<Rule>,
    adjust: Vec<Adjust>,
    /// Ids of rules and adjustments this version does not enforce.
    pub not_enforced: Vec<String>,
}

/// A rule that matched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub set: Origin,
    pub version: u64,
    pub id: String,
    pub reason: String,
    pub effect: Effect,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    pub decision: Decision,
    /// Strictest first, one per set and rule id.
    pub hits: Vec<Hit>,
}

#[derive(Clone, Debug)]
struct Rule {
    id: String,
    effect: Effect,
    kind: Kind,
    matches: Cond,
    except: Option<Cond>,
    reason: String,
}

#[derive(Clone, Debug)]
struct Adjust {
    rule: String,
    effect: Option<Effect>,
    except: Option<Cond>,
}

/// A `match` or `except` object: every part must hold, and any value of a part may.
#[derive(Clone, Debug, Default)]
struct Cond {
    traits: Vec<Trait>,
    /// Patterns are lower-case.
    fields: Vec<(Field, Vec<String>)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    Command,
    Program,
    Path,
    Host,
    Manager,
    Package,
    Server,
    Tool,
    Project,
}

const SCHEMA: &str = "hyperox.rules/1";
/// Longer patterns are not enforced, which bounds the time one pattern can take.
const PATTERN_LIMIT: usize = 256;

/// Reads a rules document. An `Err` means nothing in it can be used.
pub fn parse(origin: Origin, text: &str) -> Result<RuleSet, String> {
    let Unique(doc) = serde_json::from_str(text).map_err(|e| format!("the rules can't be read: {e}"))?;
    let doc = doc.as_object().ok_or("the rules must be a JSON object")?;
    if doc.get("schema").and_then(Value::as_str) != Some(SCHEMA) {
        return Err(format!("the schema is not {SCHEMA}"));
    }
    if let Some(key) = doc.keys().find(|k| !["schema", "version", "rules", "adjust"].contains(&k.as_str())) {
        return Err(format!("unknown key {key}"));
    }
    let version = doc.get("version").and_then(Value::as_u64).ok_or("version must be a whole number")?;
    let mut set = RuleSet { origin, version, rules: Vec::new(), adjust: Vec::new(), not_enforced: Vec::new() };
    for value in list(doc, "rules")? {
        let (object, id) = entry(value, "id")?;
        match rule(object, id) {
            Some(rule) => set.rules.push(rule),
            None => set.not_enforced.push(id.to_owned()),
        }
    }
    let adjustments = list(doc, "adjust")?;
    if !adjustments.is_empty() {
        // The built-in rules have no `adjust`, so this does not recurse further.
        let shipped = built_in().rules;
        for value in adjustments {
            let (object, id) = entry(value, "rule")?;
            match adjustment(&set.origin, object, id, &shipped) {
                Some(adjust) => set.adjust.push(adjust),
                None => set.not_enforced.push(id.to_owned()),
            }
        }
    }
    Ok(set)
}

/// JSON in which no object has a key twice: the usual reader would keep only the last one.
struct Unique(Value);

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(UniqueVisitor).map(Unique)
    }
}

struct UniqueVisitor;

impl<'de> Visitor<'de> for UniqueVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(Unique(item)) = seq.next_element()? {
            items.push(item);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut object = Map::new();
        while let Some((key, Unique(value))) = map.next_entry::<String, Unique>()? {
            if object.insert(key.clone(), value).is_some() {
                return Err(A::Error::custom(format!("\"{key}\" is written twice")));
            }
        }
        Ok(Value::Object(object))
    }
}

/// The rules HyperOx ships.
pub fn built_in() -> RuleSet {
    parse(Origin::BuiltIn, include_str!("guard_rules.json")).expect("guard_rules.json is valid")
}

fn list<'a>(doc: &'a Map<String, Value>, key: &str) -> Result<&'a [Value], String> {
    match doc.get(key) {
        None => Ok(&[]),
        Some(Value::Array(items)) => Ok(items),
        Some(_) => Err(format!("{key} must be a list")),
    }
}

/// An entry of `rules` or `adjust` and the id it is reported by.
fn entry<'a>(value: &'a Value, key: &str) -> Result<(&'a Map<String, Value>, &'a str), String> {
    value
        .as_object()
        .and_then(|o| Some((o, o.get(key)?.as_str()?)))
        .ok_or_else(|| format!("every entry needs a text \"{key}\""))
}

/// `None` if any part of the rule is not understood.
fn rule(object: &Map<String, Value>, id: &str) -> Option<Rule> {
    const KEYS: [&str; 6] = ["id", "effect", "action", "match", "except", "reason"];
    if object.keys().any(|k| !KEYS.contains(&k.as_str())) {
        return None;
    }
    // `session.limit` is not implemented yet.
    let kind = match object.get("action")?.as_str()? {
        "command.run" => Kind::CommandRun,
        "file.read" => Kind::FileRead,
        "file.write" => Kind::FileWrite,
        "file.delete" => Kind::FileDelete,
        "net.get" => Kind::NetGet,
        "net.send" => Kind::NetSend,
        "package.install" => Kind::PackageInstall,
        "tool.call" => Kind::ToolCall,
        _ => return None,
    };
    let matches = match object.get("match") {
        Some(value) => cond(kind, value)?,
        None => Cond::default(),
    };
    let except = match object.get("except") {
        Some(value) => Some(exception(kind, value)?),
        None => None,
    };
    Some(Rule {
        id: id.to_owned(),
        effect: effect(object.get("effect")?).filter(|e| *e != Effect::Off)?,
        kind,
        matches,
        except,
        reason: object.get("reason")?.as_str()?.to_owned(),
    })
}

/// `None` if the adjustment is not understood or this origin may not make it.
fn adjustment(origin: &Origin, object: &Map<String, Value>, id: &str, shipped: &[Rule]) -> Option<Adjust> {
    if object.keys().any(|k| !["rule", "effect", "except"].contains(&k.as_str())) {
        return None;
    }
    let targets: Vec<&Rule> = shipped.iter().filter(|r| r.id == id).collect();
    if targets.is_empty() {
        return None;
    }
    let effect = match object.get("effect") {
        Some(value) => Some(effect(value)?),
        None => None,
    };
    // One id can cover several actions; a field another action lacks never matches there.
    let except = match object.get("except") {
        Some(value) => Some(targets.iter().find_map(|r| exception(r.kind, value))?),
        None => None,
    };
    let allowed = match origin {
        Origin::BuiltIn => false,
        Origin::Personal => effect.is_some() || except.is_some(),
        Origin::Company(_) => effect.is_none() && except.is_some() && targets.iter().all(|r| r.effect == Effect::Ask),
    };
    allowed.then(|| Adjust { rule: id.to_owned(), effect, except })
}

fn effect(value: &Value) -> Option<Effect> {
    match value.as_str()? {
        "off" => Some(Effect::Off),
        "log" => Some(Effect::Log),
        "ask" => Some(Effect::Ask),
        "block" => Some(Effect::Block),
        _ => None,
    }
}

/// An `except` object. An empty one would switch the whole rule off, so it is refused.
fn exception(kind: Kind, value: &Value) -> Option<Cond> {
    if value.as_object()?.is_empty() {
        return None;
    }
    cond(kind, value)
}

fn cond(kind: Kind, value: &Value) -> Option<Cond> {
    let mut cond = Cond::default();
    for (key, values) in value.as_object()? {
        let values: Vec<&str> = values.as_array()?.iter().map(Value::as_str).collect::<Option<_>>()?;
        if values.is_empty() || values.contains(&"") {
            return None;
        }
        if key == "trait" {
            cond.traits = values.into_iter().map(trait_named).collect::<Option<_>>()?;
            continue;
        }
        let field = match (kind, key.as_str()) {
            (_, "project") => Field::Project,
            (Kind::CommandRun, "command") => Field::Command,
            (Kind::CommandRun, "program") => Field::Program,
            (Kind::FileRead | Kind::FileWrite | Kind::FileDelete, "path") => Field::Path,
            (Kind::NetGet | Kind::NetSend, "host") => Field::Host,
            (Kind::PackageInstall, "manager") => Field::Manager,
            (Kind::PackageInstall, "package") => Field::Package,
            (Kind::ToolCall, "server") => Field::Server,
            (Kind::ToolCall, "tool") => Field::Tool,
            _ => return None,
        };
        let patterns = values.into_iter().map(|v| pattern_for(field, v)).collect::<Option<_>>()?;
        cond.fields.push((field, patterns));
    }
    Some(cond)
}

/// The pattern in the form it is matched in, or `None` if it could never match as written.
fn pattern_for(field: Field, text: &str) -> Option<String> {
    if text.chars().count() > PATTERN_LIMIT {
        return None;
    }
    let text = text.to_lowercase();
    match field {
        Field::Path | Field::Project => path_pattern(&text),
        Field::Host => {
            let host = host_form(&text);
            let address = host.parse::<Ipv6Addr>().is_ok();
            // A scheme, user, port or path. An IPv6 address has at least two colons.
            let never = host.is_empty()
                || host.contains(['/', '@', '[', ']', ' '])
                || host.matches(':').count() == 1
                || (host.contains(':') && !host.contains(['*', '?']) && !address);
            (!never).then_some(host)
        }
        Field::Command => Some(one_spaced(&text)),
        _ => Some(text),
    }
}

/// Resolves `.`, `..` and doubled slashes. A trailing slash is the folder and all in it.
fn path_pattern(text: &str) -> Option<String> {
    let text = text.replace('\\', "/");
    let parts: Vec<&str> = text.split('/').collect();
    let root = root_length(&parts).max(usize::from(parts[0] == "~"));
    let anywhere = root > 0 || text.starts_with("**");
    let mut out: Vec<&str> = parts[..root].to_vec();
    for &part in &parts[root..] {
        match part {
            "" | "." => {}
            ".." => match out[root..].last() {
                // Above the project or home folder, which is only known when checking.
                None if parts[0] == "~" || !anywhere => out.push(part),
                Some(&"..") => out.push(part),
                Some(last) if !last.contains(['*', '?']) => {
                    out.pop();
                }
                _ => return None,
            },
            _ => out.push(part),
        }
    }
    if text.ends_with('/') && out.last() != Some(&"**") {
        out.push("**");
    }
    let path = out.join("/");
    // Keep "the project" from turning into "anywhere".
    Some(match out.first() {
        None | Some(&"**") if !anywhere => format!("./{path}"),
        _ => path,
    })
}

/// How many leading parts name the root: `/`, a drive, or the two slashes of a network share.
fn root_length(parts: &[&str]) -> usize {
    match parts {
        ["", "", name, ..] if !name.is_empty() => 2,
        ["", ..] => 1,
        [drive, ..] if is_drive(drive) => 1,
        _ => 0,
    }
}

fn is_drive(part: &str) -> bool {
    part.len() == 2 && part.ends_with(':')
}

/// The parts of an absolute path, lower-case already, as the system would open it.
fn path_parts(path: &str) -> Vec<String> {
    let parts: Vec<&str> = path.split('/').collect();
    let root = root_length(&parts);
    let windows = is_drive(parts[0]);
    let mut out: Vec<String> = parts[..root].iter().map(|p| p.to_string()).collect();
    for (i, &part) in parts.iter().enumerate().skip(root) {
        let mut part = part;
        // Windows drops trailing dots and spaces, and `name:stream` opens `name`.
        if windows {
            if i + 1 == parts.len() {
                part = part.split(':').next().unwrap_or_default();
            }
            if part != "." && part != ".." {
                part = part.trim_end_matches(['.', ' ']);
            }
        }
        match part {
            "" | "." => {}
            ".." => {
                if out.len() > root {
                    out.pop();
                }
            }
            _ => out.push(part.to_owned()),
        }
    }
    out
}

/// Runs of white space become one space.
fn one_spaced(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if !c.is_whitespace() {
            out.push(c);
        } else if !out.ends_with(' ') {
            out.push(' ');
        }
    }
    out
}

/// A lower-case host without brackets or trailing dot, and an address in its usual spelling.
fn host_form(host: &str) -> String {
    let host = host.trim_end_matches('.');
    let host = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    let host = host.trim_end_matches('.');
    match host.parse::<Ipv6Addr>() {
        Ok(address) => IpAddr::V6(address).to_canonical().to_string(),
        Err(_) => old_ipv4(host).map_or_else(|| host.to_owned(), |a| a.to_string()),
    }
}

/// IPv4 as `curl` and browsers read it: 1 to 4 parts, each decimal, `0x` hex or `0` octal,
/// the last one filling the remaining bytes.
fn old_ipv4(host: &str) -> Option<Ipv4Addr> {
    let number = |part: &str| {
        let (digits, radix) = if let Some(hex) = part.strip_prefix("0x") {
            (hex, 16)
        } else if part.len() > 1 && part.starts_with('0') {
            (&part[1..], 8)
        } else {
            (part, 10)
        };
        let valid = digits.chars().all(|c| c.is_digit(radix));
        valid.then(|| u32::from_str_radix(digits, radix).ok()).flatten()
    };
    let parts: Vec<u32> = host.split('.').take(5).map(number).collect::<Option<_>>()?;
    let (&last, first) = parts.split_last()?;
    if first.len() > 3 || first.iter().any(|&p| p > 255) {
        return None;
    }
    let room = 32 - 8 * first.len();
    if u64::from(last) >= 1 << room {
        return None;
    }
    let high = first.iter().enumerate().fold(0, |sum, (i, &p)| sum | p << (24 - 8 * i));
    Some(Ipv4Addr::from(high | last))
}

fn trait_named(name: &str) -> Option<Trait> {
    Some(match name {
        "secret" => Trait::Secret,
        "download-run" => Trait::DownloadRun,
        "unreadable" => Trait::Unreadable,
        "publish" => Trait::Publish,
        "history-wipe" => Trait::HistoryWipe,
        "outside-project" => Trait::OutsideProject,
        "recursive" => Trait::Recursive,
        "whole-tree" => Trait::WholeTree,
        "data-in-url" => Trait::DataInUrl,
        "persist" => Trait::Persist,
        "guard-change" => Trait::GuardChange,
        "not-found" => Trait::NotFound,
        _ => return None,
    })
}

/// Decides about the actions of one tool call. The strictest rule of any set wins.
pub fn check(actions: &[Action], place: &Place, sets: &[RuleSet]) -> Answer {
    let home = path_parts(&place.home.to_lowercase());
    let project = path_parts(&place.project.to_lowercase());
    let subjects: Vec<Subject> = actions.iter().map(|a| Subject::new(a, &home, &project)).collect();
    let mut hits: Vec<Hit> = Vec::new();
    for set in sets {
        for rule in &set.rules {
            let adjusts: Vec<(&Origin, &Adjust)> = sets
                .iter()
                .filter(|_| set.origin == Origin::BuiltIn)
                .flat_map(|s| s.adjust.iter().map(move |a| (&s.origin, a)))
                .filter(|(_, a)| a.rule == rule.id)
                .collect();
            let effect = adjusts.iter().filter_map(|(_, a)| a.effect).max().unwrap_or(rule.effect);
            let applies = |s: &Subject| {
                s.action.kind == rule.kind
                    && s.meets(&rule.matches)
                    && !rule
                        .except
                        .iter()
                        .chain(
                            adjusts
                                .iter()
                                // The user's own `block` wins over a company exception.
                                .filter(|(o, _)| **o == Origin::Personal || effect <= Effect::Ask)
                                .filter_map(|(_, a)| a.except.as_ref()),
                        )
                        .any(|c| s.meets(c))
            };
            if effect == Effect::Off || !subjects.iter().any(applies) {
                continue;
            }
            let hit = Hit {
                set: set.origin.clone(),
                version: set.version,
                id: rule.id.clone(),
                reason: rule.reason.clone(),
                effect,
            };
            match hits.iter_mut().find(|h| h.set == hit.set && h.id == hit.id) {
                Some(seen) if seen.effect < effect => *seen = hit,
                Some(_) => {}
                None => hits.push(hit),
            }
        }
    }
    hits.sort_by_key(|h| std::cmp::Reverse(h.effect));
    let decision = match hits.first().map(|h| h.effect) {
        Some(Effect::Block) => Decision::Block,
        Some(Effect::Ask) => Decision::Ask,
        _ => Decision::Allow,
    };
    Answer { decision, hits }
}

/// An action with its texts in the form they are matched in, made once for all rules.
struct Subject<'a> {
    action: &'a Action,
    home: &'a [String],
    project: &'a [String],
    command: Option<String>,
    program: Option<String>,
    path: Option<Vec<String>>,
    host: Option<String>,
    manager: Option<String>,
    package: Option<String>,
    server: Option<String>,
    tool: Option<String>,
}

impl<'a> Subject<'a> {
    fn new(action: &'a Action, home: &'a [String], project: &'a [String]) -> Self {
        let lower = |text: &Option<String>| text.as_ref().map(|t| t.trim().to_lowercase());
        Subject {
            action,
            home,
            project,
            command: lower(&action.command).map(|c| one_spaced(&c)),
            program: lower(&action.program),
            path: action.path.as_ref().map(|p| path_parts(&p.to_lowercase())),
            host: lower(&action.host).map(|h| host_form(&h)),
            manager: lower(&action.manager),
            package: lower(&action.package),
            server: lower(&action.server),
            tool: lower(&action.tool),
        }
    }

    fn meets(&self, cond: &Cond) -> bool {
        (cond.traits.is_empty() || cond.traits.iter().any(|t| self.action.traits.contains(t)))
            && cond.fields.iter().all(|(field, patterns)| patterns.iter().any(|pattern| self.matches(*field, pattern)))
    }

    fn matches(&self, field: Field, pattern: &str) -> bool {
        let text = match field {
            Field::Command => &self.command,
            Field::Program => &self.program,
            Field::Manager => &self.manager,
            Field::Package => &self.package,
            Field::Server => &self.server,
            Field::Tool => &self.tool,
            Field::Host => {
                return self.host.as_ref().is_some_and(|h| host_matches(pattern, h));
            }
            Field::Path => {
                return self.path.as_ref().is_some_and(|p| path_matches(&self.compile(pattern), p));
            }
            Field::Project => {
                // A folder stands for itself and everything below it.
                let mut folder = self.compile(pattern);
                folder.push(Segment::Any);
                return path_matches(&folder, self.project);
            }
        };
        text.as_ref().is_some_and(|t| glob(pattern, t))
    }

    /// A pattern from `path_pattern` as segments. The home and project folders are matched
    /// literally.
    fn compile(&self, pattern: &str) -> Vec<Segment> {
        let anywhere = pattern.starts_with('/') || pattern.starts_with("**") || pattern.chars().nth(1) == Some(':');
        let (base, rest) = if pattern == "~" {
            (self.home, "")
        } else if let Some(rest) = pattern.strip_prefix("~/") {
            (self.home, rest)
        } else if anywhere {
            (&[][..], pattern)
        } else {
            (self.project, pattern.strip_prefix("./").unwrap_or(pattern))
        };
        let mut segments: Vec<Segment> = base.iter().cloned().map(Segment::Literal).collect();
        if !rest.is_empty() {
            for part in rest.split('/') {
                match part {
                    ".." => {
                        if segments.len() > 1 {
                            segments.pop();
                        }
                    }
                    "**" => segments.push(Segment::Any),
                    _ => segments.push(Segment::Glob(part.to_owned())),
                }
            }
        }
        segments
    }
}

enum Segment {
    /// `**`: any number of segments, also none.
    Any,
    Glob(String),
    Literal(String),
}

/// Only ever returns to the last `**`, so the time is at most pattern length times path length.
fn path_matches(pattern: &[Segment], path: &[String]) -> bool {
    let (mut p, mut t) = (0, 0);
    let mut any = None;
    while t < path.len() {
        let one = match pattern.get(p) {
            Some(Segment::Any) => {
                p += 1;
                any = Some((p, t));
                continue;
            }
            Some(Segment::Glob(g)) => glob(g, &path[t]),
            Some(Segment::Literal(l)) => *l == path[t],
            None => false,
        };
        if one {
            p += 1;
            t += 1;
        } else if let Some((after, from)) = any {
            p = after;
            t = from + 1;
            any = Some((after, t));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|s| matches!(s, Segment::Any))
}

/// `*` is any run of characters and `?` any one. The text between two stars is looked for once,
/// from where the one before ended, which is linear unless that part has a `?`.
fn glob(pattern: &str, text: &str) -> bool {
    let mut parts = pattern.split('*');
    let Some(mut rest) = parts.next().and_then(|first| after(first, text)) else {
        return false;
    };
    let Some(last) = parts.next_back() else {
        return rest.is_empty();
    };
    for part in parts {
        let found = if part.contains('?') {
            rest.char_indices().find_map(|(i, _)| after(part, &rest[i..]))
        } else {
            rest.find(part).map(|i| &rest[i + part.len()..])
        };
        let Some(found) = found else {
            return false;
        };
        rest = found;
    }
    match last.chars().count() {
        0 => true,
        n => rest.char_indices().nth_back(n - 1).is_some_and(|(i, _)| after(last, &rest[i..]).is_some()),
    }
}

/// What follows `part` if the text starts with it.
fn after<'a>(part: &str, text: &'a str) -> Option<&'a str> {
    let mut chars = text.chars();
    for p in part.chars() {
        let c = chars.next()?;
        if p != '?' && p != c {
            return None;
        }
    }
    Some(chars.as_str())
}

/// Both are in `host_form`.
fn host_matches(pattern: &str, host: &str) -> bool {
    // `127.*` must not match a name such as `127.example.com`.
    let numeric = pattern.contains(|c: char| c.is_ascii_digit())
        && pattern.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | '*' | '?'));
    (!numeric || host.parse::<Ipv4Addr>().is_ok()) && glob(pattern, host)
}

#[cfg(test)]
mod edge_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn place() -> Place {
        Place { project: "C:/Users/me/work/shop".into(), home: "C:/Users/me".into() }
    }

    fn file(kind: Kind, path: &str) -> Action {
        Action { path: Some(path.into()), ..Action::new(kind) }
    }

    fn net(kind: Kind, host: &str) -> Action {
        Action { host: Some(host.into()), ..Action::new(kind) }
    }

    fn command(text: &str) -> Action {
        Action {
            command: Some(text.into()),
            program: text.split(' ').next().map(str::to_owned),
            ..Action::new(Kind::CommandRun)
        }
    }

    fn with(mut action: Action, t: Trait) -> Action {
        action.traits.insert(t);
        action
    }

    fn decide(action: Action) -> Decision {
        check(&[action], &place(), &[built_in()]).decision
    }

    fn set(origin: Origin, body: Value) -> RuleSet {
        let mut doc = json!({"schema": SCHEMA, "version": 3});
        doc.as_object_mut().unwrap().extend(body.as_object().unwrap().clone());
        parse(origin, &doc.to_string()).unwrap()
    }

    fn adjusted(origin: Origin, adjust: Value, action: Action) -> Decision {
        let extra = set(origin, json!({"adjust": [adjust]}));
        check(&[action], &place(), &[built_in(), extra]).decision
    }

    fn company() -> Origin {
        Origin::Company("abc".into())
    }

    #[test]
    fn turning_env_read_off_silences_env_files() {
        let off = json!({"rule": "env-read", "effect": "off"});
        for path in ["C:/Users/me/work/shop/.env", "C:/Users/me/work/shop/.env.local"] {
            let read = with(file(Kind::FileRead, path), Trait::Secret);
            assert_eq!(decide(read.clone()), Decision::Ask, "{path}");
            assert_eq!(adjusted(Origin::Personal, off.clone(), read), Decision::Allow, "{path}");
        }
    }

    #[test]
    fn built_in_rules_all_load() {
        assert_eq!(built_in().not_enforced, Vec::<String>::new());
        assert_eq!(decide(command("cargo build")), Decision::Allow);
    }

    #[test]
    fn secret_files_are_blocked_but_public_ones_are_not() {
        let read = |p| decide(file(Kind::FileRead, p));
        assert_eq!(read("C:/Users/me/.ssh/id_rsa"), Decision::Block);
        assert_eq!(read("c:/users/ME/.AWS/credentials"), Decision::Block);
        assert_eq!(read("C:/Users/me/.ssh/id_rsa.pub"), Decision::Allow);
        assert_eq!(read("C:/Users/me/.ssh/known_hosts"), Decision::Allow);
        assert_eq!(read("C:/Users/me/work/shop/main.rs"), Decision::Allow);
    }

    #[test]
    fn env_files_ask_but_examples_do_not() {
        let read = |p| decide(file(Kind::FileRead, p));
        assert_eq!(read("C:/Users/me/work/shop/.env"), Decision::Ask);
        assert_eq!(read("/srv/app/.env.local"), Decision::Ask);
        assert_eq!(read("C:/Users/me/work/shop/.env.example"), Decision::Allow);
    }

    #[test]
    fn printing_all_variables_asks_but_running_with_one_does_not() {
        assert_eq!(decide(command("env")), Decision::Ask);
        assert_eq!(decide(command("Get-ChildItem env:")), Decision::Ask);
        assert_eq!(decide(command("env FOO=1 cargo test")), Decision::Allow);
        assert_eq!(decide(command("set -e")), Decision::Allow);
    }

    #[test]
    fn uploads_ask_except_to_this_machine() {
        let send = |h| decide(net(Kind::NetSend, h));
        assert_eq!(send("paste.example.org"), Decision::Ask);
        assert_eq!(send("127.evil.example"), Decision::Ask);
        assert_eq!(send("localhost"), Decision::Allow);
        assert_eq!(send("127.0.0.1"), Decision::Allow);
        assert_eq!(send("0:0:0:0:0:0:0:1"), Decision::Allow);
    }

    #[test]
    fn secrets_and_the_metadata_address_are_blocked() {
        for kind in [Kind::NetGet, Kind::NetSend, Kind::ToolCall] {
            let action = with(net(kind, "localhost"), Trait::Secret);
            assert_eq!(decide(action), Decision::Block);
        }
        let get = |h| decide(net(Kind::NetGet, h));
        assert_eq!(get("169.254.169.254"), Decision::Block);
        assert_eq!(get("::ffff:169.254.169.254"), Decision::Block);
        assert_eq!(get("example.com"), Decision::Allow);
    }

    #[test]
    fn deleting_folders_asks_except_build_output_in_the_project() {
        let delete = |p| decide(with(file(Kind::FileDelete, p), Trait::Recursive));
        assert_eq!(delete("C:/Users/me/work/shop/src"), Decision::Ask);
        assert_eq!(delete("C:/Users/me/work/shop/target"), Decision::Allow);
        assert_eq!(delete("C:/Users/me/work/shop/a/node_modules/x"), Decision::Allow);
        assert_eq!(delete("C:/Users/me/work/other/target"), Decision::Ask);
        let home = with(file(Kind::FileDelete, "C:/Users/me"), Trait::WholeTree);
        assert_eq!(decide(home), Decision::Block);
    }

    #[test]
    fn traits_and_command_rules_have_their_defaults() {
        let cases = [
            (Trait::Publish, Decision::Ask),
            (Trait::HistoryWipe, Decision::Ask),
            (Trait::DownloadRun, Decision::Ask),
            (Trait::Unreadable, Decision::Ask),
            (Trait::Persist, Decision::Ask),
            (Trait::GuardChange, Decision::Block),
            (Trait::OutsideProject, Decision::Allow),
        ];
        for (t, want) in cases {
            assert_eq!(decide(with(command("x"), t)), want, "{t:?}");
        }
        let url = with(net(Kind::NetGet, "example.com"), Trait::DataInUrl);
        assert_eq!(decide(url), Decision::Ask);
        assert_eq!(decide(command("psql -c 'DROP DATABASE shop'")), Decision::Ask);
        assert_eq!(decide(command("dropdb shop")), Decision::Ask);
        assert_eq!(decide(command("terraform destroy")), Decision::Ask);
        assert_eq!(decide(command("terraform plan")), Decision::Allow);
        let install = Action::new(Kind::PackageInstall);
        assert_eq!(decide(install), Decision::Ask);
    }

    #[test]
    fn the_strictest_action_and_set_win() {
        let mine = set(
            Origin::Personal,
            json!({"rules": [{"id": "mine", "effect": "log", "action": "file.read",
                "match": {"path": ["notes/*"]}, "reason": "r"}]}),
        );
        let actions = [
            file(Kind::FileRead, "C:/Users/me/work/shop/notes/a"),
            file(Kind::FileRead, "C:/Users/me/work/shop/.env"),
            net(Kind::NetGet, "169.254.169.254"),
        ];
        let answer = check(&actions, &place(), &[built_in(), mine.clone()]);
        assert_eq!(answer.decision, Decision::Block);
        let ids: Vec<&str> = answer.hits.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids, ["metadata-address", "env-read", "mine"]);
        let logged = check(&actions[..1], &place(), &[built_in(), mine]);
        assert_eq!(logged.decision, Decision::Allow);
        assert_eq!(logged.hits[0].set.to_string(), "personal");
    }

    #[test]
    fn a_broken_document_is_an_error() {
        for text in [
            "",
            "{",
            "[]",
            r#"{"schema":"hyperox.rules/2","version":1}"#,
            r#"{"schema":"hyperox.rules/1","version":1,"rules":{}}"#,
            r#"{"schema":"hyperox.rules/1","version":1,"rules":[{}]}"#,
        ] {
            assert!(parse(Origin::Personal, text).is_err(), "{text}");
        }
    }

    #[test]
    fn what_is_not_understood_is_reported() {
        let rule = |id: &str, key: &str, value: Value| {
            let mut rule = json!({"id": id, "effect": "ask", "action": "file.read", "reason": "r"});
            rule[key] = value;
            rule
        };
        let parsed = set(
            Origin::Personal,
            json!({"rules": [
                rule("action", "action", json!("file.copy")),
                rule("effect", "effect", json!("allow")),
                rule("field", "match", json!({"host": ["a"]})),
                rule("trait", "match", json!({"trait": ["new"]})),
                rule("session", "match", json!({"session": ["secret-read"]})),
                rule("limit", "action", json!("session.limit")),
                rule("extra", "unless", json!(1)),
                rule("good", "match", json!({"path": ["a"]})),
            ], "adjust": [{"rule": "no-such-rule", "effect": "off"}]}),
        );
        assert_eq!(
            parsed.not_enforced,
            ["action", "effect", "field", "trait", "session", "limit", "extra", "no-such-rule"]
        );
        assert_eq!(parsed.rules.len(), 1);
    }

    #[test]
    fn personal_adjust_changes_built_in_rules() {
        let env = || file(Kind::FileRead, "C:/Users/me/work/shop/.env");
        let off = json!({"rule": "env-read", "effect": "off"});
        assert_eq!(adjusted(Origin::Personal, off, env()), Decision::Allow);
        let here = json!({"rule": "env-read", "except": {"project": ["~/work/shop/"]}});
        assert_eq!(adjusted(Origin::Personal, here, env()), Decision::Allow);
        let other = json!({"rule": "env-read", "except": {"project": ["~/work/sho"]}});
        assert_eq!(adjusted(Origin::Personal, other, env()), Decision::Ask);
    }

    #[test]
    fn company_adjust_only_adds_exceptions_to_ask_rules() {
        let host = json!({"host": ["*.ourcompany.com"]});
        let send = || net(Kind::NetSend, "api.ourcompany.com");
        let upload = json!({"rule": "upload", "except": host});
        assert_eq!(adjusted(company(), upload, send()), Decision::Allow);
        let off = json!({"rule": "upload", "effect": "off"});
        assert_eq!(adjusted(company(), off, send()), Decision::Ask);
        let block = json!({"rule": "secret-send", "except": host});
        let secret = with(send(), Trait::Secret);
        assert_eq!(adjusted(company(), block.clone(), secret), Decision::Block);
        let parsed = set(company(), json!({"adjust": [block]}));
        assert_eq!(parsed.not_enforced, ["secret-send"]);
    }

    #[test]
    fn a_personal_block_wins_over_a_company_exception() {
        let ours = set(company(), json!({"adjust": [{"rule": "upload", "except": {"host": ["api.ourcompany.com"]}}]}));
        let decide = |effect: &str| {
            let mine = set(Origin::Personal, json!({"adjust": [{"rule": "upload", "effect": effect}]}));
            let send = net(Kind::NetSend, "api.ourcompany.com");
            check(&[send], &place(), &[built_in(), ours.clone(), mine]).decision
        };
        assert_eq!(decide("block"), Decision::Block);
        assert_eq!(decide("ask"), Decision::Allow);
        assert_eq!(decide("log"), Decision::Allow);
    }

    #[test]
    fn adjust_does_not_touch_company_or_personal_rules() {
        let rules = json!({"rules": [{"id": "env-read", "effect": "block",
            "action": "file.read", "reason": "r"}]});
        let off = set(Origin::Personal, json!({"adjust": [{"rule": "env-read", "effect": "off"}]}));
        for origin in [company(), Origin::Personal] {
            let sets = [set(origin, rules.clone()), off.clone()];
            let answer = check(&[file(Kind::FileRead, "/a")], &place(), &sets);
            assert_eq!(answer.decision, Decision::Block);
        }
    }

    #[test]
    fn a_huge_command_is_checked() {
        let huge = command(&format!("{} drop database x", "a ".repeat(500_000)));
        assert_eq!(decide(huge), Decision::Ask);
    }
}
