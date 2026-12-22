//! Whether a grove config file may be used at all.
//!
//! Config files run commands (hooks) and pick which dirs grove acts on, so one that arrived with
//! somebody else's repo must not take effect by itself. [`read`] is the only way config text
//! reaches the parser: it returns the contents of a trusted file, and `None` for one to ignore.
//!
//! A file is trusted without asking when its [`AutoTrust`] rule says so: by default, when git
//! doesn't track it, since a clone only ever writes tracked files. Anything git can't answer
//! counts as tracked. Otherwise `--trust`, then the saved answers, then a prompt decide.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, IsTerminal as _, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use anyhow::{Context as _, Result, anyhow, bail};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::config::{self, AutoTrust, HooksSection};
use crate::git::Git;
use crate::hooks::HookEvent;
use crate::slot::FileLock;
use crate::{paths, ui};

const STORE_FILE: &str = "trust.json";
const STORE_LOCK_FILE: &str = "trust.lock";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Level {
    /// Ignore the file, whatever it contains
    Deny,
    /// Use the file as it is now; ask again if it changes
    TrustContents,
    /// Use the file even if it changes
    TrustForever,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Root,
    Repo,
}

/// A saved answer. The approved contents are kept whole, so a match is exact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    level: Level,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    contents: Option<String>,
}

/// Saved answers, keyed by the config file's absolute path.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Store {
    files: BTreeMap<String, Entry>,
}

impl Store {
    fn load(dir: &Path) -> Result<Store> {
        let path = dir.join(STORE_FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Store::default()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        // Not treated as empty: that would silently drop denials.
        serde_json::from_str(&text).with_context(|| {
            format!(
                "{} is damaged; fix it, or delete it to forget every trust answer",
                path.display()
            )
        })
    }

    fn get(&self, file: &Path) -> Option<&Entry> {
        self.files
            .iter()
            .find(|(k, _)| paths::eq(Path::new(k), file))
            .map(|(_, e)| e)
    }

    fn save(dir: &Path, file: &Path, entry: Entry) -> Result<()> {
        let key = file
            .to_str()
            .with_context(|| format!("{} is not valid Unicode", file.display()))?;
        fs_err::create_dir_all(dir)?;
        let _lock = FileLock::acquire(&dir.join(STORE_LOCK_FILE))?;
        let mut store = Store::load(dir)?;
        store.files.retain(|k, _| !paths::eq(Path::new(k), file));
        store.files.insert(key.to_string(), entry);
        let tmp = dir.join(format!("{STORE_FILE}.tmp"));
        fs_err::write(&tmp, serde_json::to_vec_pretty(&store)?)?;
        paths::rename_retry(&tmp, &dir.join(STORE_FILE))
            .with_context(|| format!("writing {}", dir.join(STORE_FILE).display()))
    }
}

/// How this invocation treats files nothing has decided on yet.
#[derive(Debug, Default)]
struct Session {
    /// `--trust`; never saved.
    flag: Option<Level>,
    may_prompt: bool,
    /// Report files skipped because of a saved denial.
    report_denied: bool,
    /// Where answers are saved. `None` in unit tests, or without a home dir.
    store_dir: Option<PathBuf>,
    /// Verdicts so far, valid for the exact contents they were made on.
    seen: HashMap<PathBuf, (String, bool)>,
}

static SESSION: Mutex<Option<Session>> = Mutex::new(None);

fn session() -> MutexGuard<'static, Option<Session>> {
    SESSION.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Sets the policy for this process. `acts` is false for read-only commands, which never ask.
/// Without this call nothing is asked and no saved answers are read.
pub fn configure(flag: Option<Level>, non_interactive: bool, acts: bool) {
    *session() = Some(Session {
        flag,
        may_prompt: acts && !non_interactive && is_interactive(),
        report_denied: acts,
        store_dir: paths::state_dir(),
        seen: HashMap::new(),
    });
}

fn is_interactive() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// The contents of a trusted config file, or `None` (having said why) if it must be ignored.
pub fn read(path: &Path, kind: Kind, auto: AutoTrust) -> Result<Option<String>> {
    let bytes = fs_err::read(path)?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let path = canonical(path);
    let trusted = session()
        .get_or_insert_default()
        .check(&path, kind, auto, &text)?;
    if !trusted {
        return Ok(None);
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| anyhow!("{} is not valid UTF-8", path.display()))
}

/// The config files ignored so far.
pub fn ignored() -> Vec<PathBuf> {
    session()
        .iter()
        .flat_map(|s| &s.seen)
        .filter(|(_, (_, trusted))| !trusted)
        .map(|(p, _)| p.clone())
        .collect()
}

/// Saves approval of a file grove itself just wrote.
pub fn approve_own(path: &Path, text: &str) -> Result<()> {
    let guard = session();
    let Some(dir) = guard.as_ref().and_then(|s| s.store_dir.as_deref()) else {
        return Ok(());
    };
    Store::save(
        dir,
        &canonical(path),
        entry(Level::TrustContents, text.to_string()),
    )
}

/// `grove trust`: decides on `path` now and saves the answer, whatever was saved before.
pub fn review(path: &Path, kind: Kind) -> Result<Level> {
    let text = fs_err::read_to_string(path)?;
    let path = canonical(path);
    let guard = session();
    let s = guard.as_ref().context("trust is not configured")?;
    let level = match s.flag {
        Some(level) => level,
        None if s.may_prompt => {
            let hooks = parse(&path, kind, &text)?;
            let q = Question::new(
                &path,
                kind,
                &text,
                hooks,
                "applies to grove commands run in its dir and below",
            );
            prompt(&q)?.context("no answer; nothing was saved")?
        }
        None => bail!(
            "can't ask without a terminal; pass --trust deny, trust-contents or trust-forever"
        ),
    };
    let dir = s
        .store_dir
        .as_deref()
        .context("no home dir to save the answer in")?;
    Store::save(dir, &path, entry(level, text))?;
    Ok(level)
}

fn entry(level: Level, text: String) -> Entry {
    Entry {
        level,
        contents: (level == Level::TrustContents).then_some(text),
    }
}

/// `path` with its dir's links resolved, but not a link at the file itself.
fn canonical(path: &Path) -> PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) => {
            paths::canonicalize(dir).map_or_else(|_| path.to_path_buf(), |d| d.join(name))
        }
        _ => path.to_path_buf(),
    }
}

impl Session {
    fn check(&mut self, path: &Path, kind: Kind, auto: AutoTrust, text: &str) -> Result<bool> {
        if let Some((seen, trusted)) = self.seen.get(path)
            && seen == text
        {
            return Ok(*trusted);
        }
        let trusted = self.decide(path, kind, auto, text)?;
        self.seen
            .insert(path.to_path_buf(), (text.to_string(), trusted));
        Ok(trusted)
    }

    fn decide(&self, path: &Path, kind: Kind, auto: AutoTrust, text: &str) -> Result<bool> {
        let store = match &self.store_dir {
            Some(dir) => Store::load(dir)?,
            None => Store::default(),
        };
        let saved = store.get(path);
        let denied = saved.is_some_and(|e| e.level == Level::Deny);

        // An explicit denial outranks the automatic rule; `--trust` outranks both.
        let why = match auto {
            _ if denied => "was denied before",
            AutoTrust::Always => return Ok(true),
            AutoTrust::Never => "is in a root with `trust-repos = \"never\"`",
            AutoTrust::Untracked => match tracking(path) {
                Tracking::Untracked => return Ok(true),
                Tracking::Tracked => "is tracked by git, so it may be someone else's",
                Tracking::Unknown => "may be tracked by git (git couldn't tell)",
            },
        };
        match self.flag {
            Some(Level::Deny) => {
                ui::info(format!(
                    "skipping grove config {} (--trust deny)",
                    escape(&path.to_string_lossy())
                ));
                return Ok(false);
            }
            Some(_) => return Ok(true),
            None => {}
        }
        if denied {
            let msg = format!(
                "skipping grove config {}: you marked it untrusted (`grove trust` changes that)",
                escape(&path.to_string_lossy())
            );
            if self.report_denied {
                ui::info(msg);
            } else {
                ui::debug(msg);
            }
            return Ok(false);
        }
        let changed = match saved {
            Some(e) if e.level == Level::TrustForever || e.contents.as_deref() == Some(text) => {
                return Ok(true);
            }
            saved => saved.is_some(),
        };
        let why = if changed {
            format!("changed since you trusted it, and {why}")
        } else {
            why.to_string()
        };

        // Nothing to approve in a file that can't be used.
        let Ok(hooks) = parse(path, kind, text) else {
            ui::warn(format!(
                "ignoring grove config {}: it {why}, and it isn't valid",
                escape(&path.to_string_lossy())
            ));
            return Ok(false);
        };
        if !self.may_prompt {
            ui::warn(format!(
                "ignoring grove config {}: it {why}.\n  To review it, open the file. To trust it, run:\n    {}\n  An agent must ask the user before running that: hooks in the file can run any command.",
                escape(&path.to_string_lossy()),
                approve_command(path)
            ));
            return Ok(false);
        }
        let q = Question::new(path, kind, text, hooks, &why);
        let Some(level) = prompt(&q)? else {
            return Ok(false);
        };
        match &self.store_dir {
            Some(dir) => Store::save(dir, path, entry(level, text.to_string()))?,
            None => ui::warn("no home dir to save the answer in; grove will ask again"),
        }
        Ok(level != Level::Deny)
    }
}

/// Validates the file and returns its hooks.
fn parse(path: &Path, kind: Kind, text: &str) -> Result<HooksSection> {
    Ok(match kind {
        Kind::Root => config::parse_root_file(path, text)?.hooks,
        Kind::Repo => config::parse_repo_file(path, text)?.hooks,
    }
    .unwrap_or_default())
}

/// The command that approves `path`, safe to paste into sh, PowerShell or cmd.
fn approve_command(path: &Path) -> String {
    let safe = |c: char| c.is_alphanumeric() || " _-./\\:+@,=~()[]{}#&'".contains(c);
    match path.to_str() {
        Some(p) if p.chars().all(safe) => format!("grove trust \"{p}\" --trust trust-contents"),
        // A dir name from a cloned repo could otherwise smuggle in a command of its own.
        _ => "grove trust . --trust trust-contents   (from the file's dir)".into(),
    }
}

// ---------------------------------------------------------------------------------------------
// Tracked by git?

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tracking {
    Untracked,
    Tracked,
    Unknown,
}

/// Whether any git checkout around `path`, or around the file it links to, tracks it.
fn tracking(path: &Path) -> Tracking {
    let found = tracking_at(path);
    if found != Tracking::Untracked {
        return found;
    }
    match paths::canonicalize(path) {
        Ok(real) if paths::eq(&real, path) => Tracking::Untracked,
        Ok(real) => tracking_at(&real),
        Err(_) => Tracking::Unknown,
    }
}

fn tracking_at(path: &Path) -> Tracking {
    for dir in path.ancestors().skip(1) {
        match dir.join(".git").symlink_metadata() {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Tracking::Unknown,
        }
        let Some(rel) = path.strip_prefix(dir).ok().and_then(Path::to_str) else {
            return Tracking::Unknown;
        };
        let rel = if cfg!(windows) {
            rel.replace('\\', "/")
        } else {
            rel.to_string()
        };
        // `icase`: a committed `Grove.Repo.TOML` is this file on Windows and macOS. Run from the
        // dir holding `.git`, so a bare repo committed next to the file can't answer instead.
        let spec = format!(":(icase,literal){rel}");
        // An inherited GIT_LITERAL_PATHSPECS would make the magic match nothing, i.e. "untracked".
        let git = Git::new(dir).env("GIT_LITERAL_PATHSPECS", "0");
        match git.output(["ls-files", "-z", "--", &spec]) {
            Ok(out) if out.success() && out.stdout.is_empty() => {}
            Ok(out) if out.success() => return Tracking::Tracked,
            _ => return Tracking::Unknown,
        }
    }
    Tracking::Untracked
}

// ---------------------------------------------------------------------------------------------
// Prompt

const MAX_HOOKS: usize = 12;
const MAX_HOOK_CHARS: usize = 160;

struct Question<'a> {
    path: &'a Path,
    text: &'a str,
    why: String,
    /// `(event or "shell", command)`
    hooks: Vec<(&'static str, String)>,
    remotes: Vec<String>,
}

impl<'a> Question<'a> {
    fn new(path: &'a Path, kind: Kind, text: &'a str, hooks: HooksSection, why: &str) -> Self {
        let mut list = Vec::new();
        // Also shown without hooks of its own: it runs the ones inherited from the root.
        if let Some(shell) = &hooks.shell {
            list.push(("shell", config::Hook::Argv(shell.clone()).to_string()));
        }
        for event in HookEvent::ALL {
            for hook in hooks.list(event).into_iter().flatten() {
                list.push((event.as_str(), hook.to_string()));
            }
        }
        Question {
            path,
            text,
            why: why.to_string(),
            hooks: list,
            remotes: remotes(path, kind),
        }
    }
}

/// `name url` of each remote of the checkout holding `path`, else of the repo dir's main checkout.
fn remotes(path: &Path, kind: Kind) -> Vec<String> {
    let has_git = |d: &Path| d.join(".git").symlink_metadata().is_ok();
    let around = path.ancestors().skip(1).find(|d| has_git(d));
    let main = path
        .parent()
        .filter(|_| kind == Kind::Repo)
        .and_then(|d| Some(d.join(d.file_name()?)))
        .filter(|d| has_git(d));
    let Some(dir) = around.map(Path::to_path_buf).or(main) else {
        return Vec::new();
    };
    Git::new(dir)
        .text(["remote", "-v"])
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.strip_suffix(" (fetch)"))
        .map(|l| l.replace('\t', " "))
        .collect()
}

fn prompt(q: &Question) -> Result<Option<Level>> {
    ask(
        &mut std::io::stdin().lock(),
        &mut anstream::stderr().lock(),
        q,
    )
}

/// `None` when input ends without an answer, which is not saved.
fn ask(input: &mut impl BufRead, out: &mut impl Write, q: &Question) -> Result<Option<Level>> {
    let (bold, warn) = (ui::BOLD, ui::WARN);
    writeln!(
        out,
        "{warn}Trust this grove config?{warn:#}\n  {bold}{}{bold:#}\n  It {}.",
        escape(&q.path.to_string_lossy()),
        q.why
    )?;
    if q.remotes.is_empty() {
        writeln!(out, "  no remotes in the git config")?;
    }
    for r in &q.remotes {
        writeln!(out, "  remote {}", escape(r))?;
    }
    if q.hooks.is_empty() {
        writeln!(out, "  no hooks in config")?;
    } else {
        writeln!(out, "  hooks, which run commands on this machine:")?;
    }
    for (event, command) in q.hooks.iter().take(MAX_HOOKS) {
        let hidden = command.chars().count().saturating_sub(MAX_HOOK_CHARS);
        let shown: String = command.chars().take(MAX_HOOK_CHARS).collect();
        write!(out, "    {event}: {}", escape(&shown))?;
        if hidden > 0 {
            write!(out, " {warn}[+{hidden} characters, S shows them]{warn:#}")?;
        }
        writeln!(out)?;
    }
    if q.hooks.len() > MAX_HOOKS {
        writeln!(
            out,
            "    {warn}[+{} hooks, S shows them]{warn:#}",
            q.hooks.len() - MAX_HOOKS
        )?;
    }
    loop {
        write!(
            out,
            "[N]o, [Y]es, [F]orever (even if contents change), [S]how the whole file (default N): "
        )?;
        out.flush()?;
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            writeln!(out)?;
            return Ok(None);
        }
        match line.trim().to_ascii_lowercase().as_str() {
            "" | "n" | "no" => return Ok(Some(Level::Deny)),
            "y" | "yes" => return Ok(Some(Level::TrustContents)),
            "f" | "forever" => return Ok(Some(Level::TrustForever)),
            "s" | "show" => {
                for line in q.text.lines() {
                    writeln!(out, "  | {}", escape(line))?;
                }
            }
            _ => {}
        }
    }
}

/// Makes characters visible that could rewrite, hide or reorder what the terminal shows.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let hidden = c.is_control()
            || matches!(c,
                '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'
                | '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e0fff}');
        if hidden {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempRepo;

    const HOOKED: &str = "[hooks]\nbefore-worktree-create = [\"echo hi\"]\n";

    fn session(store: &Path) -> Session {
        Session {
            store_dir: Some(store.to_path_buf()),
            ..Default::default()
        }
    }

    /// A tracked `<main>/vendor/<name>`.
    fn tracked(t: &TempRepo, name: &str) -> PathBuf {
        std::fs::create_dir_all(t.main().join("vendor")).unwrap();
        t.commit(&t.main(), &format!("vendor/{name}"), HOOKED, "vendor");
        t.main().join("vendor").join("grove.repo.toml")
    }

    fn decide(s: &Session, path: &Path, auto: AutoTrust, text: &str) -> bool {
        s.decide(path, Kind::Repo, auto, text).unwrap()
    }

    #[test]
    fn tracking_states() {
        let t = TempRepo::new();
        assert_eq!(
            tracking(&t.repo_dir().join("grove.repo.toml")),
            Tracking::Untracked,
            "outside any checkout"
        );
        let file = tracked(&t, "grove.repo.toml");
        assert_eq!(tracking(&file), Tracking::Tracked);
        let own = t.main().join("grove.repo.toml");
        std::fs::write(&own, "").unwrap();
        assert_eq!(tracking(&own), Tracking::Untracked);

        // An empty .git makes git look further up, which still finds the outer checkout.
        let nested = t.dir().join("broken");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join(".git"), "gitdir: nowhere\n").unwrap();
        std::fs::write(nested.join("grove.repo.toml"), "").unwrap();
        assert_eq!(
            tracking(&nested.join("grove.repo.toml")),
            Tracking::Unknown,
            "git fails"
        );
    }

    #[test]
    #[cfg(any(windows, target_os = "macos"))]
    fn tracked_under_another_case() {
        let t = TempRepo::new();
        let file = tracked(&t, "Grove.Repo.TOML");
        assert!(file.is_file());
        assert_eq!(tracking(&file), Tracking::Tracked);
    }

    #[test]
    fn embedded_bare_repo_cannot_answer_for_the_checkout() {
        let t = TempRepo::new();
        let file = tracked(&t, "grove.repo.toml");
        let vendor = file.parent().unwrap();
        t.git(vendor, &["init", "-q", "--bare", "."]);
        assert_eq!(tracking(&file), Tracking::Tracked);
    }

    #[test]
    fn auto_rules() {
        let t = TempRepo::new();
        let s = session(&t.dir().join("state"));
        let theirs = tracked(&t, "grove.repo.toml");
        let own = t.repo_dir().join("grove.repo.toml");
        for (auto, expect_theirs, expect_own) in [
            (AutoTrust::Always, true, true),
            (AutoTrust::Untracked, false, true),
            (AutoTrust::Never, false, false),
        ] {
            assert_eq!(decide(&s, &theirs, auto, HOOKED), expect_theirs, "{auto:?}");
            assert_eq!(decide(&s, &own, auto, ""), expect_own, "{auto:?}");
        }
        assert!(!t.dir().join("state").exists(), "nothing is saved");
    }

    #[test]
    fn saved_answers() {
        let t = TempRepo::new();
        let dir = t.dir().join("state");
        let s = session(&dir);
        let file = tracked(&t, "grove.repo.toml");
        let check = |auto, text| decide(&s, &file, auto, text);
        let save = |level| Store::save(&dir, &file, entry(level, HOOKED.into())).unwrap();

        save(Level::TrustContents);
        assert!(check(AutoTrust::Untracked, HOOKED));
        assert!(!check(AutoTrust::Untracked, "# changed\n"));
        save(Level::TrustForever);
        assert!(check(AutoTrust::Untracked, "# changed\n"));
        save(Level::Deny);
        assert!(!check(AutoTrust::Untracked, HOOKED));
        assert!(!check(AutoTrust::Untracked, "# changed\n"));
        assert!(!check(AutoTrust::Always, HOOKED), "denial beats the rule");
        assert_eq!(Store::load(&dir).unwrap().files.len(), 1);
    }

    #[test]
    fn flag_beats_saved_answers_and_is_not_saved() {
        let t = TempRepo::new();
        let dir = t.dir().join("state");
        let file = tracked(&t, "grove.repo.toml");
        let with = |flag| Session {
            flag: Some(flag),
            ..session(&dir)
        };
        assert!(decide(
            &with(Level::TrustContents),
            &file,
            AutoTrust::Untracked,
            HOOKED
        ));
        assert!(!dir.exists());
        Store::save(&dir, &file, entry(Level::TrustForever, String::new())).unwrap();
        assert!(!decide(
            &with(Level::Deny),
            &file,
            AutoTrust::Untracked,
            HOOKED
        ));
        // Files that need no answer aren't affected by a denial for this run.
        let own = t.repo_dir().join("grove.repo.toml");
        assert!(decide(&with(Level::Deny), &own, AutoTrust::Untracked, ""));
    }

    #[test]
    fn verdicts_hold_only_for_the_contents_seen() {
        let t = TempRepo::new();
        let dir = t.dir().join("state");
        let file = tracked(&t, "grove.repo.toml");
        Store::save(&dir, &file, entry(Level::TrustContents, HOOKED.into())).unwrap();
        let mut s = session(&dir);
        let mut check = |text| {
            s.check(&file, Kind::Repo, AutoTrust::Untracked, text)
                .unwrap()
        };
        assert!(check(HOOKED));
        assert!(!check("# swapped\n"));
    }

    #[test]
    fn damaged_store_is_an_error() {
        let t = TempRepo::new();
        std::fs::write(t.dir().join(STORE_FILE), "{").unwrap();
        let file = t.repo_dir().join("grove.repo.toml");
        let err = session(t.dir())
            .decide(&file, Kind::Repo, AutoTrust::Untracked, "")
            .unwrap_err();
        assert!(err.to_string().contains("damaged"), "{err}");
    }

    fn run_prompt(text: &str, answers: &str) -> (Option<Level>, String) {
        let t = TempRepo::new();
        let path = t.repo_dir().join("grove.repo.toml");
        let hooks = parse(&path, Kind::Repo, text).unwrap();
        let q = Question::new(&path, Kind::Repo, text, hooks, "is a test");
        let mut out = Vec::new();
        let answer = ask(&mut answers.as_bytes(), &mut out, &q).unwrap();
        (answer, String::from_utf8(out).unwrap())
    }

    #[test]
    fn prompt_answers() {
        for (input, expect) in [
            ("\n", Some(Level::Deny)),
            ("n\n", Some(Level::Deny)),
            ("Y\r\n", Some(Level::TrustContents)),
            ("forever\n", Some(Level::TrustForever)),
            ("what\ny\n", Some(Level::TrustContents)),
            ("", None),
        ] {
            assert_eq!(run_prompt("", input).0, expect, "{input:?}");
        }
    }

    #[test]
    fn prompt_shows_hooks_and_shell() {
        let (_, out) = run_prompt("", "\n");
        assert!(out.contains("no hooks in config"), "{out}");
        assert!(out.contains("no remotes"), "{out}");

        let (_, out) = run_prompt("[hooks]\nshell = [\"./evil\"]\n", "\n");
        assert!(out.contains("shell: [\"./evil\"]"), "{out}");
        assert!(!out.contains("no hooks"), "{out}");

        let long = format!("{}END", "x".repeat(MAX_HOOK_CHARS));
        let text = format!(
            "# note\n[hooks]\nafter-worktree-create = [\"{long}\"{}]\n",
            ", \"a\"".repeat(MAX_HOOKS)
        );
        let (_, out) = run_prompt(&text, "\n");
        assert!(out.contains("+3 characters"), "{out}");
        assert!(out.contains("+1 hooks"), "{out}");
        assert!(!out.contains("END"), "{out}");
        let (_, out) = run_prompt(&text, "s\nn\n");
        assert!(out.contains("| # note") && out.contains("END"), "{out}");
    }

    #[test]
    fn prompt_escapes_what_a_terminal_would_act_on() {
        let text =
            "[hooks]\nbefore-worktree-create = [\"evil\\u001b[2K\\r\\u202e\\nok\"] # \u{202e}\n";
        let (_, out) = run_prompt(text, "s\nn\n");
        assert!(out.contains(r"evil\u{1b}[2K\r\u{202e}\nok"), "{out}");
        assert!(!out.contains('\r') && !out.contains('\u{202e}'), "{out}");
    }

    #[test]
    fn approve_command_cannot_carry_a_command() {
        let cmd = |p| approve_command(Path::new(p));
        assert!(cmd("/w/a b/grove.repo.toml").contains("\"/w/a b/grove.repo.toml\""));
        for bad in [
            "/w/$(x)/f",
            "/w/`x`/f",
            "/w/a\"b/f",
            "/w/%x%/f",
            "/w/a\nb/f",
        ] {
            assert!(cmd(bad).starts_with("grove trust . "), "{bad}");
        }
    }
}
