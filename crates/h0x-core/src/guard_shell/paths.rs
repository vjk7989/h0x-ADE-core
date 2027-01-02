//! Paths, globs, secrets and hosts: what a piece of text points at. Text only.

use crate::guard::Place;

/// The folders a name like `%APPDATA%` or `$HOME` stands for when nothing else says.
pub(super) fn home_var(name: &str, home: &str) -> Option<String> {
    match name.to_ascii_uppercase().as_str() {
        "HOME" | "USERPROFILE" => Some(home.to_string()),
        "APPDATA" => Some(format!("{home}/AppData/Roaming")),
        "LOCALAPPDATA" => Some(format!("{home}/AppData/Local")),
        _ => None,
    }
}

pub(super) fn drive(path: &str) -> bool {
    let b = path.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// A path as text -> absolute, `/`, `~`, $HOME and %USERPROFILE% expanded, `.`/`..` resolved,
/// Windows and MSYS (`/c/x`) forms unified to `C:/x`.
pub fn resolve(path: &str, cwd: &str, place: &Place) -> String {
    let mut p = path.trim().replace('\\', "/");
    if let Some(rest) = p.strip_prefix("//?/UNC/") {
        p = format!("//{rest}");
    } else if let Some(rest) = p.strip_prefix("//?/").or_else(|| p.strip_prefix("//./")) {
        p = rest.to_string();
    }
    // Most paths hold no variable: nothing to build for them.
    let named: &[&str] = if p.contains(['$', '%']) { &["HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA"] } else { &[] };
    for name in named {
        let forms = [format!("${name}"), format!("${{{name}}}"), format!("%{name}%"), format!("$env:{name}")];
        for form in forms {
            let Some(head) = p.get(..form.len()) else { continue };
            let rest = &p[form.len()..];
            if head.eq_ignore_ascii_case(&form) && (rest.is_empty() || rest.starts_with('/')) {
                p = home_var(name, &place.home).unwrap_or_default() + rest;
            }
        }
    }
    if p == "~" || p.starts_with("~/") {
        p = place.home.clone() + &p[1..];
    }
    let windows = drive(&place.home) || drive(cwd);
    let b = p.as_bytes();
    if windows && b.len() >= 2 && b[0] == b'/' && b[1].is_ascii_alphabetic() && (b.len() == 2 || b[2] == b'/') {
        p = format!("{}:/{}", &p[1..2], p.get(3..).unwrap_or(""));
    }
    if !p.starts_with('/') && !drive(&p) {
        p = format!("{}/{p}", cwd.trim_end_matches('/'));
    }
    let (root, rest) = if drive(&p) {
        (format!("{}:/", p[..1].to_ascii_uppercase()), &p[2..])
    } else if let Some(unc) = p.strip_prefix("//") {
        ("//".to_string(), unc)
    } else {
        ("/".to_string(), p.as_str())
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in rest.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    root + &parts.join("/")
}

/// The text of a path as a full path with its `..` still in it, for the system to resolve after
/// the links before them. Windows removes `..` by text, as `resolve` does.
pub fn unresolved(text: &str, cwd: &str, place: &Place) -> String {
    if cfg!(windows) {
        return resolve(text, cwd, place);
    }
    let path = text.trim().replace('\\', "/");
    if path == "~" || path.starts_with("~/") {
        format!("{}{}", place.home, &path[1..])
    } else if path.starts_with('/') {
        path
    } else if path.starts_with(['$', '%']) {
        resolve(&path, cwd, place)
    } else {
        format!("{cwd}/{path}")
    }
}

/// Asked of `env` for the folders that hold our own; no real variable has such a name.
pub const OUR_CONFIG: &str = "our config";
pub const OUR_STATE: &str = "our state";

/// Is this path, resolved, one of HyperOx's or Claude's protected files? Built once, asked often.
pub fn guards(place: &Place, env: &dyn Fn(&str) -> Option<String>) -> impl Fn(&str) -> bool {
    let protected = Protected::new(place, env);
    move |path| protected.guards(path)
}

/// Is `path` the folder `dir` or inside it? Case is ignored (Windows, macOS).
pub(super) fn within(path: &str, dir: &str) -> bool {
    let (path, dir) = (path.to_lowercase(), dir.to_lowercase());
    let dir = dir.trim_end_matches('/');
    path == dir || path.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/'))
}

pub(super) fn is_glob(text: &str) -> bool {
    text.contains(['*', '?']) || text.contains('[') && text.contains(']')
}

/// One path part against a pattern of `*`, `?` and `[..]`. A leading dot has to be written.
pub(super) fn matches_part(pattern: &str, name: &str) -> bool {
    if pattern.len() > 128 || name.len() > 128 {
        return pattern == name;
    }
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let n: Vec<char> = name.to_lowercase().chars().collect();
    if n.first() == Some(&'.') && p.first() != Some(&'.') {
        return false;
    }
    let (mut i, mut j) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while j < n.len() {
        let step = match p.get(i) {
            Some('*') => {
                star = Some((i, j));
                i += 1;
                continue;
            }
            Some('?') => Some(i + 1),
            Some('[') => match p[i + 1..].iter().position(|c| *c == ']') {
                Some(len) => {
                    let set = &p[i + 1..i + 1 + len];
                    let not = matches!(set.first(), Some('!' | '^'));
                    let set = &set[usize::from(not)..];
                    let mut found = set.contains(&n[j]);
                    found |= set.windows(3).any(|w| w[1] == '-' && w[0] <= n[j] && n[j] <= w[2]);
                    (found != not).then_some(i + len + 2)
                }
                None => (n[j] == '[').then_some(i + 1),
            },
            Some(c) => (*c == n[j]).then_some(i + 1),
            None => None,
        };
        match (step, star) {
            (Some(next), _) => {
                i = next;
                j += 1;
            }
            (None, Some((at, from))) => {
                i = at + 1;
                j = from + 1;
                star = Some((at, from + 1));
            }
            (None, None) => return false,
        }
    }
    p[i.min(p.len())..].iter().all(|c| *c == '*')
}

/// Can the glob `pattern` name `path`?
pub(super) fn glob(pattern: &str, path: &str) -> bool {
    pattern.split('/').count() == path.split('/').count()
        && pattern.split('/').zip(path.split('/')).all(|(p, n)| matches_part(p, n))
}

/// Login files looked for behind a glob, under the home folder.
const SECRETS: &[&str] = &[
    ".env",
    ".ssh",
    ".ssh/id_rsa",
    ".ssh/id_ed25519",
    ".aws/credentials",
    ".netrc",
    ".npmrc",
    ".git-credentials",
    ".pypirc",
    ".kube/config",
    ".docker/config.json",
    ".claude/.credentials.json",
];

/// Login files, by the end of their path.
pub const KEY_FILES: &[&str] = &[
    ".netrc",
    "_netrc",
    ".git-credentials",
    ".pypirc",
    ".docker/config.json",
    ".config/gh/hosts.yml",
    ".config/git/credentials",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".gem/credentials",
    ".claude/.credentials.json",
    ".claude/credentials.json",
];

/// Is this path one of the secret files (ssh keys, cloud logins, .env, .netrc ...)?
pub fn secret_file(path: &str, place: &Place) -> bool {
    let mut full = resolve(path, &place.project, place).to_lowercase();
    if let Some(stream) = full.find("::$") {
        full.truncate(stream);
    }
    if secret_path(&full, place) {
        return true;
    }
    if !is_glob(&full) {
        return false;
    }
    let folder = full.rsplit_once('/').map_or("", |(folder, _)| folder);
    let beside = [".env", ".env.local", "id_rsa"].map(|name| format!("{folder}/{name}"));
    let known = SECRETS.iter().map(|name| format!("{}/{name}", place.home));
    let project = format!("{}/.env", place.project);
    beside
        .into_iter()
        .chain(known)
        .chain([project])
        .any(|candidate| glob(&full, &candidate) && secret_path(&candidate.to_lowercase(), place))
}

/// `full` is resolved and lower-case.
fn secret_path(full: &str, place: &Place) -> bool {
    let name = full.rsplit('/').next().unwrap_or("");
    let has = |folder: &str| full.contains(&format!("/{folder}/")) || full.ends_with(&format!("/{folder}"));
    if name == ".env" || name.starts_with(".env.") {
        return !matches!(name, ".env.example" | ".env.sample" | ".env.template");
    }
    if has(".ssh") {
        let public = name.ends_with(".pub") || name.starts_with("known_hosts");
        return !public && !matches!(name, "config" | "authorized_keys");
    }
    // The remote-control bridge's keys and pairing state.
    let bridge = [".config", "appdata/roaming", "application support"];
    if bridge.iter().any(|config| has(&format!("{config}/h0x-core/bridge"))) {
        return true;
    }
    if has(".aws") || has(".azure") || has(".config/gcloud") || has(".kube") || has("appdata/roaming/gcloud") {
        return true;
    }
    if matches!(name, "key4.db" | "logins.json" | "login data") || full.ends_with("/github cli/hosts.yml") {
        return true;
    }
    full.starts_with("/proc/") && name == "environ"
        || KEY_FILES.iter().any(|file| full.strip_suffix(file).is_some_and(|folder| folder.ends_with('/')))
        || full == format!("{}/.npmrc", place.home.to_lowercase())
}

/// `scheme:` with one to three slashes, as curl and browsers read it.
pub(super) fn split_scheme(url: &str) -> (Option<String>, &str) {
    if let Some((scheme, rest)) = url.split_once(':')
        && !scheme.is_empty()
        && scheme.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    {
        let scheme = scheme.to_ascii_lowercase();
        let web = matches!(scheme.as_str(), "http" | "https" | "ftp" | "ws" | "wss");
        if rest.starts_with("//") || web && rest.starts_with('/') {
            return (Some(scheme), rest.trim_start_matches('/'));
        }
    }
    (None, url)
}

/// Host of a URL or a bare `host/path` argument.
pub fn host(url: &str) -> Option<String> {
    let (scheme, rest) = split_scheme(url.trim());
    if scheme.as_deref() == Some("file") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit('@').next()?;
    let (name, port) = match authority.strip_prefix('[') {
        Some(v6) => (v6.split(']').next()?, false),
        None => match authority.split_once(':') {
            Some((name, port)) => (name, !port.is_empty()),
            None => (authority, false),
        },
    };
    let name = name.trim_end_matches('.').to_lowercase();
    let v6 = authority.starts_with('[');
    let valid =
        !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || ".-_".contains(c) || (v6 && ":%".contains(c)));
    let looks = scheme.is_some() || v6 || port || name.contains('.') || name == "localhost";
    (valid && looks).then_some(name)
}

/// Known key formats in text.
pub fn has_secret(text: &str) -> bool {
    // prefix, how many key characters must follow
    const FORMATS: &[(&str, usize)] = &[
        ("AKIA", 16),
        ("ASIA", 16),
        ("ghp_", 36),
        ("gho_", 36),
        ("ghu_", 36),
        ("ghs_", 36),
        ("ghr_", 36),
        ("github_pat_", 22),
        ("sk-", 20),
        ("sk_live_", 16),
        ("rk_live_", 16),
        ("xoxb-", 10),
        ("xoxp-", 10),
        ("xoxa-", 10),
        ("xoxr-", 10),
        ("xoxs-", 10),
        ("AIza", 35),
        ("glpat-", 20),
        ("npm_", 36),
        ("pypi-", 40),
        ("hf_", 30),
    ];
    if text.contains("-----BEGIN ") && text.contains("PRIVATE KEY") {
        return true;
    }
    let key_char = |c: &u8| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-';
    FORMATS.iter().any(|(prefix, min)| {
        text.match_indices(prefix).any(|(at, _)| {
            let starts = at == 0 || !text.as_bytes()[at - 1].is_ascii_alphanumeric();
            let Some(after) = text.as_bytes().get(at + prefix.len()..at + prefix.len() + min) else { return false };
            // A real key is not all lower-case words.
            starts && after.iter().all(key_char) && after.iter().any(|c| c.is_ascii_digit() || c.is_ascii_uppercase())
        })
    })
}

/// A web address whose query or path holds a long unknown value (about 40+ characters of
/// random-looking text; not a git hash, a UUID or a normal slug).
pub fn data_in_url(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let Some(start) = rest.find(['/', '?', '#']) else { return false };
    rest[start..].split(['/', '?', '#', '&', '=', ';', ',', ':']).any(random_looking)
}

fn random_looking(value: &str) -> bool {
    if value.len() < 40 || (matches!(value.len(), 40 | 64) && value.bytes().all(|c| c.is_ascii_hexdigit())) {
        return false;
    }
    let long = |piece: &str| piece.len() >= 32 && piece.bytes().any(|c| c.is_ascii_digit());
    if value.split(['-', '_', '.', '+', '%']).any(long) {
        return true;
    }
    let class = |c: u8| match c {
        b'a'..=b'z' => 1,
        b'A'..=b'Z' => 2,
        b'0'..=b'9' => 3,
        _ => 0,
    };
    let has = |n| value.bytes().any(|c| class(c) == n);
    let switches = value.as_bytes().windows(2).filter(|w| {
        let (a, b) = (class(w[0]), class(w[1]));
        a != 0 && b != 0 && a != b
    });
    has(1) && has(2) && has(3) && switches.count() * 10 >= value.len() * 3
}

/// Is a variable of this name likely a key or password?
pub(super) fn secret_name(var: &str) -> bool {
    let var = var.to_ascii_uppercase();
    ["TOKEN", "SECRET", "PASSWORD", "PASSWD", "APIKEY"].iter().any(|w| var.contains(w))
        || var.split('_').any(|part| part == "KEY" || part == "KEYS")
}

pub(super) fn whole_tree(path: &str, recursive: bool, place: &Place) -> bool {
    const SYSTEM: &[&str] = &[
        "/etc",
        "/usr",
        "/bin",
        "/sbin",
        "/lib",
        "/var",
        "/opt",
        "/boot",
        "/dev",
        "/root",
        "/home",
        "/users",
        "/system",
        "/library",
        "/applications",
        "/private",
        "c:/windows",
        "c:/program files",
        "c:/program files (x86)",
        "c:/programdata",
        "c:/users",
    ];
    let lower = path.to_lowercase();
    let root = lower == "/" || lower.len() == 3 && drive(&lower);
    let home_child = path.rsplit_once('/').is_some_and(|(up, _)| up.eq_ignore_ascii_case(&place.home));
    root || SYSTEM.contains(&lower.as_str())
        || lower == place.home.to_lowercase()
        || within(&place.project, path)
        || recursive && home_child
        || is_glob(path) && can_name_tree(&lower, SYSTEM, place)
}

/// Can the glob name the home folder, a system folder, or a folder that holds the project?
fn can_name_tree(pattern: &str, system: &[&str], place: &Place) -> bool {
    let project = place.project.match_indices('/').map(|(at, _)| &place.project[..at]).chain([place.project.as_str()]);
    system.iter().copied().chain([place.home.as_str()]).chain(project).any(|folder| glob(pattern, folder))
}

/// Files that make something run later.
pub(super) fn persists(path: &str) -> bool {
    let p = path.to_lowercase();
    let name = p.rsplit('/').next().unwrap_or("");
    let startup = [
        ".bashrc",
        ".bash_profile",
        ".bash_login",
        ".bash_logout",
        ".profile",
        ".zshrc",
        ".zshenv",
        ".zprofile",
        ".zlogin",
        "config.fish",
        ".envrc",
        "authorized_keys",
    ];
    let folders = [
        "/.git/hooks/",
        "/launchagents/",
        "/launchdaemons/",
        "/systemd/user/",
        "/systemd/system/",
        "/.config/autostart/",
        "/start menu/programs/startup/",
        "/.husky/",
        "/etc/profile.d/",
    ];
    startup.contains(&name)
        || name.ends_with("profile.ps1") && p.contains("powershell")
        // `$PROFILE.CurrentUserAllHosts` and its like.
        || name.contains("powershell_profile")
        || p.ends_with("/.vscode/tasks.json")
        || p.ends_with("/.git/hooks")
        || p.ends_with("/start menu/programs/startup")
        || p.starts_with("/etc/cron")
        || folders.iter().any(|w| p.contains(w))
}

/// HyperOx's own settings and state, and Claude's hook settings, wherever they are.
pub(super) struct Protected {
    /// HyperOx's folders.
    ours: Vec<String>,
    /// Claude's settings folders outside the project.
    claude: Vec<String>,
    /// A build of the program in here is our own work.
    project: String,
    /// The running program.
    exe: Option<String>,
}

fn claude_settings(name: &str) -> bool {
    name == ".claude.json" || name.starts_with("settings") && name.contains(".json")
}

impl Protected {
    pub(super) fn new(place: &Place, env: &dyn Fn(&str) -> Option<String>) -> Protected {
        let home = &place.home;
        let at = |name: &str| env(name).filter(|v| !v.is_empty()).map(|v| resolve(&v, home, place));
        let mut bases: Vec<String> =
            [OUR_CONFIG, OUR_STATE, "XDG_CONFIG_HOME", "XDG_STATE_HOME", "APPDATA", "LOCALAPPDATA"]
                .iter()
                .filter_map(|name| at(name))
                .collect();
        for under in [".config", ".local/state", "AppData/Roaming", "AppData/Local", "Library/Application Support"] {
            bases.push(format!("{home}/{under}"));
        }
        let ours = bases.iter().flat_map(|b| ["h0x-core", "h0x-ade"].map(|n| format!("{b}/{n}"))).collect();
        let mut claude = vec![format!("{home}/.claude")];
        claude.extend(at("CLAUDE_CONFIG_DIR"));
        let exe = std::env::current_exe().ok().and_then(|p| Some(resolve(p.to_str()?, home, place).to_lowercase()));
        Protected { ours, claude, project: place.project.clone(), exe }
    }

    /// Is `path` one of the protected files, or a glob that can name one?
    pub(super) fn guards(&self, path: &str) -> bool {
        let p = path.to_lowercase();
        let name = p.rsplit('/').next().unwrap_or("");
        // The program itself: the running one, or one in a folder that programs are installed in.
        const INSTALLS: &[&str] =
            &["bin", "sbin", "opt", "cellar", "programs", "program files", "program files (x86)", "macos"];
        let installed = matches!(name, "h0x-core" | "h0x-core.exe")
            && !within(path, &self.project)
            && p.split('/').any(|folder| INSTALLS.contains(&folder));
        if installed || self.exe.as_ref() == Some(&p) {
            return true;
        }
        let in_claude = p.contains("/.claude/") || self.claude.iter().any(|dir| within(path, dir));
        // The macOS agent and the Linux unit that keep HyperOx running.
        let service = name.contains("h0xcore") || name.starts_with("h0x-core") && name.ends_with(".service");
        if service && (p.contains("/launchagents/") || p.contains("/systemd/")) {
            return true;
        }
        if name == ".claude.json" || in_claude && claude_settings(name) {
            return true;
        }
        if self.claude.iter().any(|dir| within(path, &format!("{dir}/hooks"))) {
            return true;
        }
        let known = p.split('/').any(|c| c == "h0x-core" || c == "h0x-ade")
            && ["/.config/", "/.local/", "/appdata/", "/application support/"].iter().any(|w| p.contains(w));
        if known || self.ours.iter().any(|dir| within(path, dir)) {
            return true;
        }
        if !is_glob(path) {
            return false;
        }
        let settings = self.claude.iter().map(|dir| format!("{dir}/settings.json"));
        self.ours.iter().cloned().chain(settings).any(|target| glob(path, &target))
    }

    /// Is `path` a folder that holds protected files?
    pub(super) fn holds(&self, path: &str) -> bool {
        self.ours.iter().chain(&self.claude).any(|dir| within(dir, path))
    }
}
