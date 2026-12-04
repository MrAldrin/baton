//! The verbs. Each takes a [`Host`] and a [`Store`] and returns an
//! [`Outcome`]; `main` prints it.

use std::path::PathBuf;
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Value, json};

use crate::agent::{self, Agent};
use crate::host::{Host, PaneInfo, SessionInfo, Spawn};
use crate::keys::key_bytes;
use crate::launch;
use crate::now_ms;
use crate::pane::PaneId;
use crate::state::{State, WAITABLE, wait_exit_code};
use crate::store::{Record, Store};

/// What a verb prints, and its exit code.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub output: Output,
    pub code: i32,
}

/// Printed on stdout.
#[derive(Debug, Clone, PartialEq)]
pub enum Output {
    Json(Value),
    Text(String),
}

impl Outcome {
    fn json(v: Value) -> Self {
        Self {
            output: Output::Json(v),
            code: 0,
        }
    }
}

/// Shared inputs of all verbs.
pub struct Ctx<'a> {
    pub host: &'a dyn Host,
    pub store: &'a Store,
    /// The pane `baton` runs in, when it runs in the target session.
    pub caller_pane: Option<PaneId>,
}

impl Ctx<'_> {
    fn session(&self) -> &str {
        self.host.session()
    }

    fn record(&self, pane: PaneId) -> Result<Option<Record>> {
        self.store.load(self.session(), pane)
    }

    /// Refuse a pane `baton` did not start, unless `force`.
    fn check_owned(&self, pane: PaneId, force: bool) -> Result<()> {
        let owned = self.record(pane)?.is_some_and(|r| r.owned);
        if !owned && !force {
            bail!("pane {pane} was not started by baton; use --force to act on it anyway");
        }
        Ok(())
    }

    /// Store the send time for `wait`. A pane without a record (a forced
    /// send) gets a minimal record with `owned: false`.
    fn record_send(&self, info: &PaneInfo) -> Result<u64> {
        let now = now_ms();
        let mut rec = self.record(info.pane)?.unwrap_or_else(|| Record {
            owned: false,
            session: self.session().to_owned(),
            pane: info.pane,
            name: info.name.clone(),
            cwd: info.cwd.clone().unwrap_or_default().into(),
            command: Vec::new(),
            agent: None,
            session_id: None,
            tab_id: info.tab_id.unwrap_or_default(),
            new_tab: false,
            started_ms: now,
            last_send_ms: None,
        });
        rec.last_send_ms = Some(now);
        self.store.save(&rec)?;
        Ok(now)
    }
}

/// Variables that a Claude Code host (the desktop app, or a Claude Code
/// session) sets for its own children. A pane that inherits them runs
/// Claude Code as a child session: for example
/// `CLAUDE_CODE_DISABLE_TERMINAL_TITLE` turns off its OSC 7501 state
/// reports. `run` unsets them for the program it starts. Auth and account
/// variables are kept.
pub const CLAUDE_HOST_VARS: [&str; 9] = [
    "CLAUDE_CODE_DISABLE_TERMINAL_TITLE",
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_HOST_SESSION_ID",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_PID",
];

/// Prefix a command with `env -u VAR …` for [`CLAUDE_HOST_VARS`]. This is
/// the Unix launcher; see [`crate::launch`] for Windows.
///
/// ```
/// let cmd = baton::commands::without_host_vars(vec!["pi".into()]);
/// assert_eq!(cmd[..3], ["env", "-u", "CLAUDE_CODE_DISABLE_TERMINAL_TITLE"]);
/// assert_eq!(cmd.last().unwrap(), "pi");
/// ```
#[must_use]
pub fn without_host_vars(command: Vec<String>) -> Vec<String> {
    let mut out = vec!["env".to_owned()];
    for var in CLAUDE_HOST_VARS {
        out.push("-u".to_owned());
        out.push(var.to_owned());
    }
    out.extend(command);
    out
}

/// Arguments of `run`.
#[derive(Debug, Clone)]
pub struct RunArgs {
    pub name: String,
    pub cwd: PathBuf,
    pub tab_id: Option<u64>,
    pub new_tab: Option<String>,
    pub agent: Option<Agent>,
    pub command: Vec<String>,
}

/// `baton run`: start a program without focus and record ownership. With no
/// command and no agent, the pane runs the user's default shell.
///
/// # Errors
/// Bad arguments, or the host fails.
pub fn run(ctx: &Ctx<'_>, args: RunArgs) -> Result<Outcome> {
    let cwd = std::fs::canonicalize(&args.cwd)
        .map(|p| launch::plain_path(&p))
        .with_context(|| format!("cannot use --cwd {}", args.cwd.display()))?;
    ensure!(cwd.is_dir(), "--cwd {} is not a folder", cwd.display());
    let (command, session_id) = match args.agent {
        Some(a) => agent::with_session_id(a, args.command, agent::new_uuid),
        None => (args.command, None),
    };
    // Both paths (floating pane and new tab) start the program through the
    // OS launcher, without the Claude host variables. A shell (no command)
    // is started by the multiplexer itself, with no launcher.
    let command = if command.is_empty() {
        command
    } else {
        launch::clean_command(command, args.agent)?
    };

    let (pane, tab_id) = if let Some(tab_name) = &args.new_tab {
        // Zellij returns a tab id but opens no tab in a session without a
        // client, so check first.
        ensure!(
            ctx.host.client_count()? > 0,
            "session {s} has no attached client, so it cannot open a tab: \
             attach one (zellij attach {s}) or use --tab-id",
            s = ctx.session()
        );
        // The tab's pane runs the command itself, so no shell (Nushell,
        // PowerShell, cmd.exe, …) has to parse a typed command line.
        let tab = ctx.host.new_tab(tab_name, &cwd, &command)?;
        let pane = wait_for_pane(ctx.host, tab, Duration::from_secs(10))?.pane;
        (pane, tab)
    } else {
        let tab = if let Some(t) = args.tab_id {
            t
        } else {
            let caller = ctx.caller_pane.ok_or_else(|| {
                anyhow!("give --tab-id or --new-tab (not inside this Zellij session)")
            })?;
            ctx.host
                .find_pane(caller)?
                .tab_id
                .ok_or_else(|| anyhow!("cannot find the tab of pane {caller}"))?
        };
        let pane = ctx.host.spawn_floating(&Spawn {
            name: &args.name,
            cwd: &cwd,
            tab_id: tab,
            command: &command,
        })?;
        (pane, tab)
    };

    ctx.store.save(&Record {
        owned: true,
        session: ctx.session().to_owned(),
        pane,
        name: args.name,
        cwd,
        command,
        agent: args.agent,
        session_id: session_id.clone(),
        tab_id,
        new_tab: args.new_tab.is_some(),
        started_ms: now_ms(),
        last_send_ms: None,
    })?;
    let mut out = json!({ "pane": pane, "tab_id": tab_id });
    if let Some(id) = session_id {
        out["session_id"] = id.into();
    }
    Ok(Outcome::json(out))
}

/// Wait until the new tab has its terminal pane.
fn wait_for_pane(host: &dyn Host, tab: u64, limit: Duration) -> Result<PaneInfo> {
    let start = Instant::now();
    loop {
        let found = host
            .list_panes()?
            .into_iter()
            .find(|p| p.tab_id == Some(tab));
        if let Some(p) = found {
            return Ok(p);
        }
        if start.elapsed() > limit {
            bail!("tab {tab} has no pane after {}s", limit.as_secs());
        }
        sleep(Duration::from_millis(200));
    }
}

/// Join words for a POSIX shell, quoting where needed.
///
/// ```
/// use baton::commands::shell_join;
/// assert_eq!(shell_join(&["pi".into(), "it's ok".into()]), r#"pi 'it'\''s ok'"#);
/// ```
#[must_use]
pub fn shell_join(words: &[String]) -> String {
    words
        .iter()
        .map(|w| {
            let plain = !w.is_empty()
                && w.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_./=:,+@%".contains(&b));
            if plain {
                w.clone()
            } else {
                format!("'{}'", w.replace('\'', r"'\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Pause between the text and Enter in `send`.
const ENTER_DELAY: Duration = Duration::from_millis(200);

/// `baton send`: type text and submit it.
///
/// # Errors
/// The pane is not owned or is busy (without `force`), or the host fails.
pub fn send(ctx: &Ctx<'_>, pane: PaneId, text: &str, enter: bool, force: bool) -> Result<Outcome> {
    let info = ctx.host.find_pane(pane)?;
    ctx.check_owned(pane, force)?;
    if !force && matches!(info.status.state, State::Working | State::Blocked) {
        bail!(
            "pane {pane} is {}; use --force to send anyway",
            state_name(info.status.state)
        );
    }
    let sent = ctx.record_send(&info)?;
    ctx.host.write_text(pane, text)?;
    if enter {
        // Claude Code can take text and an Enter that arrive together as
        // one paste and drop the Enter (about 1 in 5 live tries). A short
        // pause makes the Enter a separate key press.
        sleep(ENTER_DELAY);
        ctx.host.write_bytes(pane, b"\r")?;
    }
    Ok(Outcome::json(json!({ "pane": pane, "sent_ms": sent })))
}

/// `baton keys`: send named keys.
///
/// # Errors
/// An unknown key, a pane that is not owned (without `force`), or the host
/// fails.
pub fn keys(ctx: &Ctx<'_>, pane: PaneId, names: &[String], force: bool) -> Result<Outcome> {
    let bytes = names
        .iter()
        .map(|k| key_bytes(k))
        .collect::<Result<Vec<_>>>()?;
    let info = ctx.host.find_pane(pane)?;
    ctx.check_owned(pane, force)?;
    // Keys can start a turn (Enter, or an answer to a prompt): record the
    // time like `send`, so `wait` ignores the old state.
    ctx.record_send(&info)?;
    for b in bytes {
        ctx.host.write_bytes(pane, b)?;
    }
    Ok(Outcome::json(json!({ "pane": pane, "keys": names })))
}

/// `baton read`: the pane's text.
///
/// # Errors
/// The host fails.
pub fn read(
    ctx: &Ctx<'_>,
    pane: PaneId,
    full: bool,
    lines: Option<usize>,
    as_json: bool,
) -> Result<Outcome> {
    ctx.host.find_pane(pane)?;
    let raw = ctx.host.dump_screen(pane, full)?;
    let text = last_lines(&raw, lines);
    Ok(if as_json {
        Outcome::json(json!({ "pane": pane, "text": text }))
    } else {
        Outcome {
            output: Output::Text(text),
            code: 0,
        }
    })
}

/// Drop trailing blank lines, then keep the last `n` lines.
fn last_lines(raw: &str, n: Option<usize>) -> String {
    let mut lines: Vec<&str> = raw.lines().map(str::trim_end).collect();
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    let skip = n.map_or(0, |n| lines.len().saturating_sub(n));
    let mut out = lines[skip..].join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

/// `baton status`.
///
/// # Errors
/// The pane does not exist, or the host fails.
pub fn status(ctx: &Ctx<'_>, pane: PaneId) -> Result<Outcome> {
    let info = ctx.host.find_pane(pane)?;
    Ok(Outcome::json(serde_json::to_value(info.status)?))
}

/// `baton wait`: poll until a state in `until` is reached after the last
/// send. Exit codes: 0 done or idle, 1 error or exited, 2 blocked, 124
/// timeout.
///
/// # Errors
/// A state in `until` that `wait` does not accept, or the host fails.
pub fn wait(
    ctx: &Ctx<'_>,
    pane: PaneId,
    until: &[State],
    timeout: Option<Duration>,
    poll: Duration,
) -> Result<Outcome> {
    ensure!(!until.is_empty(), "--until needs at least one state");
    if let Some(bad) = until.iter().find(|s| !WAITABLE.contains(s)) {
        bail!(
            "cannot wait for {}: use done, idle, blocked, error or exited",
            state_name(*bad)
        );
    }
    let sent = ctx.record(pane)?.and_then(|r| r.last_send_ms);
    let start = Instant::now();
    loop {
        let status = ctx.host.find_pane(pane)?.status;
        if status.satisfies(until, sent) {
            let code = wait_exit_code(status.state);
            return Ok(Outcome {
                output: Output::Json(serde_json::to_value(status)?),
                code,
            });
        }
        if timeout.is_some_and(|t| start.elapsed() >= t) {
            let mut v = serde_json::to_value(status)?;
            v["timed_out"] = true.into();
            return Ok(Outcome {
                output: Output::Json(v),
                code: 124,
            });
        }
        sleep(poll);
    }
}

/// `baton list`: terminal panes with name, command, cwd and state.
///
/// # Errors
/// The host fails or a record cannot be read.
pub fn list(ctx: &Ctx<'_>, owned_only: bool) -> Result<Outcome> {
    let mut rows = Vec::new();
    for p in ctx.host.list_panes()? {
        let rec = ctx.record(p.pane)?;
        if owned_only && !rec.as_ref().is_some_and(|r| r.owned) {
            continue;
        }
        rows.push(list_row(&p, rec.as_ref()));
    }
    Ok(Outcome::json(json!({ "panes": rows })))
}

/// `name` is the `run --name` of a pane `baton` owns: agents (Pi) change
/// the live pane title, which is kept in `title`.
fn list_row(p: &PaneInfo, rec: Option<&Record>) -> Value {
    let name = rec.filter(|r| r.owned).map_or(&p.name, |r| &r.name);
    json!({
        "pane": p.pane,
        "name": name,
        "title": p.name,
        "command": p.command,
        "cwd": p.cwd,
        "tab_id": p.tab_id,
        "state": p.status.state,
        "owned": rec.is_some_and(|r| r.owned),
        "agent": rec.and_then(|r| r.agent),
        "session_id": rec.and_then(|r| r.session_id.clone()),
    })
}

/// `baton sessions`: the multiplexer's sessions. Needs no session.
#[must_use]
pub fn sessions(list: &[SessionInfo]) -> Outcome {
    Outcome::json(json!({ "sessions": list }))
}

/// `baton close`: close a pane `baton` started (others with `force`) and
/// remove its record. When `run --new-tab` opened the pane's tab, also
/// remove that tab if it stays with no terminal panes; the output then
/// has `tab_removed`.
///
/// Zellij closes a tab when its last tiled pane closes, with every floating
/// pane in it. So `close` refuses (unless `force`) when that would close
/// other panes too.
///
/// # Errors
/// The pane does not exist, is not owned, or would take other panes with it
/// (each without `force`), or the host fails.
pub fn close(ctx: &Ctx<'_>, pane: PaneId, force: bool, settle: Duration) -> Result<Outcome> {
    let panes = ctx.host.list_panes()?;
    let Some(info) = panes.iter().find(|p| p.pane == pane) else {
        // The pane is gone: drop a stale record, then report.
        ctx.store.remove(ctx.session(), pane)?;
        bail!("pane {pane} not found in session {}", ctx.session());
    };
    ctx.check_owned(pane, force)?;
    if !force {
        let others = closed_with(&panes, info);
        if !others.is_empty() {
            let list = others
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            bail!(
                "closing pane {pane} also closes its tab with pane(s) {list}; \
                 close those first, or use --force"
            );
        }
    }
    let opened_tab = ctx
        .record(pane)?
        .filter(|r| r.owned && r.new_tab)
        .map(|r| r.tab_id);
    ctx.host.close_pane(pane)?;
    ctx.store.remove(ctx.session(), pane)?;
    let mut out = json!({ "pane": pane, "closed": true });
    if let Some(tab) = opened_tab {
        out["tab_removed"] = remove_empty_tab(ctx.host, tab, pane, settle)?.into();
    }
    Ok(Outcome::json(out))
}

/// The other panes that Zellij closes with `pane`: when `pane` is the last
/// tiled pane of its tab, the tab and all its floating panes go too.
fn closed_with(panes: &[PaneInfo], pane: &PaneInfo) -> Vec<PaneId> {
    if pane.floating || pane.tab_id.is_none() {
        return Vec::new();
    }
    let others: Vec<&PaneInfo> = panes
        .iter()
        .filter(|p| p.tab_id == pane.tab_id && p.pane != pane.pane)
        .collect();
    if others.iter().any(|p| !p.floating) {
        return Vec::new();
    }
    others.iter().map(|p| p.pane).collect()
}

/// After the last pane of a tab closes, Zellij normally removes the tab
/// itself. Wait up to `settle` for that. A tab that still has another
/// terminal pane is kept. A tab that stays with no terminal pane is closed.
/// Returns whether the tab is gone.
fn remove_empty_tab(host: &dyn Host, tab: u64, closed: PaneId, settle: Duration) -> Result<bool> {
    let start = Instant::now();
    loop {
        if !host.list_tabs()?.contains(&tab) {
            return Ok(true);
        }
        let in_use = host
            .list_panes()?
            .iter()
            .any(|p| p.tab_id == Some(tab) && p.pane != closed);
        if in_use {
            return Ok(false);
        }
        if start.elapsed() >= settle {
            host.close_tab(tab)?;
            return Ok(true);
        }
        sleep(Duration::from_millis(100));
    }
}

fn state_name(s: State) -> String {
    serde_json::to_value(s)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::path::Path;

    use super::*;
    use crate::state::{Source, Status};

    /// A host that returns a scripted status per `list_panes` call and
    /// records writes.
    struct FakeHost {
        statuses: RefCell<Vec<Status>>,
        writes: RefCell<Vec<Vec<u8>>>,
        tab_command: RefCell<Vec<String>>,
        /// Tabs that exist; `close_tab` removes one.
        tabs: RefCell<Vec<u64>>,
        closed_tabs: RefCell<Vec<u64>>,
        /// Panes listed after pane 1.
        others: RefCell<Vec<PaneInfo>>,
        clients: Cell<usize>,
        /// Whether pane 1 is floating (else tiled).
        first_floating: Cell<bool>,
    }

    impl FakeHost {
        fn new(statuses: Vec<Status>) -> Self {
            Self {
                statuses: RefCell::new(statuses),
                writes: RefCell::new(Vec::new()),
                tab_command: RefCell::new(Vec::new()),
                tabs: RefCell::new(Vec::new()),
                closed_tabs: RefCell::new(Vec::new()),
                others: RefCell::new(Vec::new()),
                clients: Cell::new(1),
                first_floating: Cell::new(true),
            }
        }
    }

    impl Host for FakeHost {
        fn session(&self) -> &'static str {
            "fake"
        }
        fn list_panes(&self) -> Result<Vec<PaneInfo>> {
            let mut s = self.statuses.borrow_mut();
            let status = if s.len() > 1 {
                s.remove(0)
            } else {
                s[0].clone()
            };
            let mut panes = vec![PaneInfo {
                pane: PaneId(1),
                name: "a".into(),
                command: Some("sh".into()),
                cwd: None,
                tab_id: Some(0),
                floating: self.first_floating.get(),
                status,
            }];
            panes.extend(self.others.borrow().iter().cloned());
            Ok(panes)
        }
        fn spawn_floating(&self, _: &Spawn<'_>) -> Result<PaneId> {
            Ok(PaneId(1))
        }
        fn new_tab(&self, _: &str, _: &Path, command: &[String]) -> Result<u64> {
            *self.tab_command.borrow_mut() = command.to_vec();
            Ok(0)
        }
        fn write_text(&self, _: PaneId, text: &str) -> Result<()> {
            self.writes.borrow_mut().push(text.as_bytes().to_vec());
            Ok(())
        }
        fn write_bytes(&self, _: PaneId, bytes: &[u8]) -> Result<()> {
            self.writes.borrow_mut().push(bytes.to_vec());
            Ok(())
        }
        fn dump_screen(&self, _: PaneId, _: bool) -> Result<String> {
            Ok("a\nb\nc\n\n\n".into())
        }
        fn close_pane(&self, _: PaneId) -> Result<()> {
            Ok(())
        }
        fn client_count(&self) -> Result<usize> {
            Ok(self.clients.get())
        }
        fn list_tabs(&self) -> Result<Vec<u64>> {
            Ok(self.tabs.borrow().clone())
        }
        fn close_tab(&self, tab: u64) -> Result<()> {
            self.tabs.borrow_mut().retain(|&t| t != tab);
            self.closed_tabs.borrow_mut().push(tab);
            Ok(())
        }
    }

    fn st(state: State, ms: u64) -> Status {
        Status {
            state,
            source: Source::Program,
            updated_ms: Some(ms),
            ..Status::unknown()
        }
    }

    fn owned(store: &Store, last_send_ms: Option<u64>) {
        store
            .save(&Record {
                owned: true,
                session: "fake".into(),
                pane: PaneId(1),
                name: "a".into(),
                cwd: "/".into(),
                command: vec!["sh".into()],
                agent: None,
                session_id: None,
                tab_id: 0,
                new_tab: false,
                started_ms: 0,
                last_send_ms,
            })
            .unwrap();
    }

    const UNTIL: [State; 4] = [State::Done, State::Blocked, State::Error, State::Exited];
    const POLL: Duration = Duration::from_millis(1);

    #[test]
    fn new_tab_runs_command_without_typing_into_a_shell() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().join("s"));
        let host = FakeHost::new(vec![Status::unknown()]);
        let ctx = Ctx {
            host: &host,
            store: &store,
            caller_pane: None,
        };
        let args = RunArgs {
            name: "a".into(),
            cwd: tmp.path().to_path_buf(),
            tab_id: None,
            new_tab: Some("t".into()),
            agent: None,
            command: vec!["pi".into(), "it's".into()],
        };
        run(&ctx, args).unwrap();
        assert!(host.writes.borrow().is_empty(), "nothing typed");
        let cmd = host.tab_command.borrow();
        assert_eq!(cmd[cmd.len() - 2..], ["pi", "it's"]);
    }

    #[test]
    fn new_tab_needs_an_attached_client() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().join("s"));
        let host = FakeHost::new(vec![Status::unknown()]);
        host.clients.set(0);
        *host.tab_command.borrow_mut() = vec!["not called".into()];
        let ctx = Ctx {
            host: &host,
            store: &store,
            caller_pane: None,
        };
        let args = RunArgs {
            name: "job".into(),
            cwd: tmp.path().to_path_buf(),
            tab_id: None,
            new_tab: Some("proj-job".into()),
            agent: None,
            command: vec!["sleep".into()],
        };
        let err = run(&ctx, args).unwrap_err();
        assert!(err.to_string().contains("no attached client"), "{err}");
        assert_eq!(*host.tab_command.borrow(), ["not called"]);
        assert!(store.load("fake", PaneId(1)).unwrap().is_none());
    }

    #[test]
    fn no_command_opens_the_default_shell() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().join("s"));
        let host = FakeHost::new(vec![Status::unknown()]);
        *host.tab_command.borrow_mut() = vec!["not called".into()];
        let ctx = Ctx {
            host: &host,
            store: &store,
            caller_pane: None,
        };
        let args = RunArgs {
            name: "shell".into(),
            cwd: tmp.path().to_path_buf(),
            tab_id: None,
            new_tab: Some("proj-review".into()),
            agent: None,
            command: Vec::new(),
        };
        run(&ctx, args).unwrap();
        assert!(
            host.tab_command.borrow().is_empty(),
            "no launcher, no command"
        );
        let rec = store.load("fake", PaneId(1)).unwrap().unwrap();
        assert!(rec.owned);
        assert_eq!(rec.command, Vec::<String>::new());
    }

    /// Save an owned record for pane 1 in tab 0, opened with or without
    /// `--new-tab`, then close it.
    fn close_owned(host: &FakeHost, new_tab: bool) -> Value {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().into());
        store
            .save(&Record {
                owned: true,
                session: "fake".into(),
                pane: PaneId(1),
                name: "a".into(),
                cwd: "/".into(),
                command: vec!["sh".into()],
                agent: None,
                session_id: None,
                tab_id: 0,
                new_tab,
                started_ms: 0,
                last_send_ms: None,
            })
            .unwrap();
        let ctx = Ctx {
            host,
            store: &store,
            caller_pane: None,
        };
        let out = close(&ctx, PaneId(1), false, Duration::from_millis(20)).unwrap();
        assert!(store.load("fake", PaneId(1)).unwrap().is_none());
        let Output::Json(v) = out.output else {
            panic!("close prints JSON")
        };
        v
    }

    #[test]
    fn close_floating_pane_never_touches_the_tab() {
        let host = FakeHost::new(vec![Status::unknown()]);
        *host.tabs.borrow_mut() = vec![0];
        let v = close_owned(&host, false);
        assert_eq!(v["closed"], true);
        assert!(v.get("tab_removed").is_none());
        assert!(host.closed_tabs.borrow().is_empty());
    }

    #[test]
    fn close_leaves_removal_to_zellij_when_the_tab_is_gone() {
        let host = FakeHost::new(vec![Status::unknown()]);
        let v = close_owned(&host, true);
        assert_eq!(v["tab_removed"], true);
        assert!(host.closed_tabs.borrow().is_empty());
    }

    #[test]
    fn close_keeps_a_tab_with_other_panes() {
        let host = FakeHost::new(vec![Status::unknown()]);
        *host.tabs.borrow_mut() = vec![0];
        let mut other = host.list_panes().unwrap().remove(0);
        other.pane = PaneId(2);
        host.others.borrow_mut().push(other);
        let v = close_owned(&host, true);
        assert_eq!(v["tab_removed"], false);
        assert!(host.closed_tabs.borrow().is_empty());
    }

    /// Pane 1 is tiled in tab 0, with pane 2 (floating or tiled) beside it.
    fn tiled_with_neighbour(floating: bool) -> FakeHost {
        let host = FakeHost::new(vec![Status::unknown()]);
        host.first_floating.set(false);
        *host.tabs.borrow_mut() = vec![0];
        let mut other = host.list_panes().unwrap().remove(0);
        other.pane = PaneId(2);
        other.floating = floating;
        host.others.borrow_mut().push(other);
        host
    }

    #[test]
    fn close_refuses_to_take_floating_panes_with_the_tab() {
        let host = tiled_with_neighbour(true);
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().into());
        owned(&store, None);
        let ctx = Ctx {
            host: &host,
            store: &store,
            caller_pane: None,
        };
        let settle = Duration::from_millis(20);
        let err = close(&ctx, PaneId(1), false, settle).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("also closes its tab"), "{msg}");
        assert!(msg.contains("terminal_2"), "{msg}");
        assert!(store.load("fake", PaneId(1)).unwrap().is_some(), "kept");
        // --force closes it anyway.
        close(&ctx, PaneId(1), true, settle).unwrap();
        assert!(store.load("fake", PaneId(1)).unwrap().is_none());
    }

    #[test]
    fn close_allows_a_tiled_pane_with_a_tiled_neighbour() {
        let host = tiled_with_neighbour(false);
        let v = close_owned(&host, true);
        assert_eq!(v["closed"], true);
        assert_eq!(v["tab_removed"], false);
    }

    #[test]
    fn close_removes_an_empty_tab_it_opened() {
        let host = FakeHost::new(vec![Status::unknown()]);
        *host.tabs.borrow_mut() = vec![0, 5];
        let v = close_owned(&host, true);
        assert_eq!(v["tab_removed"], true);
        assert_eq!(*host.closed_tabs.borrow(), [0]);
        assert_eq!(*host.tabs.borrow(), [5]);
    }

    #[test]
    fn list_shows_run_name_not_live_title() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().join("s"));
        let host = FakeHost::new(vec![Status::unknown()]);
        let ctx = Ctx {
            host: &host,
            store: &store,
            caller_pane: None,
        };
        let row = |owned_only| {
            let Output::Json(v) = list(&ctx, owned_only).unwrap().output else {
                panic!("list prints JSON");
            };
            v["panes"][0].clone()
        };
        // Not owned: the live title is the name.
        let first = row(false);
        assert_eq!(first["name"], "a");
        // Owned, run as "wt-1"; the agent has since set the title to "a".
        let mut rec = Record {
            owned: true,
            session: "fake".into(),
            pane: PaneId(1),
            name: "wt-1".into(),
            cwd: "/".into(),
            command: vec!["pi".into()],
            agent: None,
            session_id: None,
            tab_id: 0,
            new_tab: false,
            started_ms: 0,
            last_send_ms: None,
        };
        store.save(&rec).unwrap();
        let owned = row(true);
        assert_eq!(owned["name"], "wt-1");
        assert_eq!(owned["title"], "a");
        rec.owned = false;
        store.save(&rec).unwrap();
        assert_eq!(row(false)["name"], "a");
    }

    #[test]
    fn wait_skips_stale_done() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().into());
        owned(&store, Some(1000));
        let host = FakeHost::new(vec![
            st(State::Done, 900),
            st(State::Working, 1001),
            st(State::Done, 1002),
        ]);
        let ctx = Ctx {
            host: &host,
            store: &store,
            caller_pane: None,
        };
        let out = wait(&ctx, PaneId(1), &UNTIL, None, POLL).unwrap();
        assert_eq!(out.code, 0);
        let Output::Json(v) = out.output else {
            panic!()
        };
        assert_eq!(v["updated_ms"], 1002);
        assert_eq!(host.statuses.borrow().len(), 1);
    }

    #[test]
    fn wait_times_out_on_stale_done() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().into());
        owned(&store, Some(1000));
        let host = FakeHost::new(vec![st(State::Done, 900)]);
        let ctx = Ctx {
            host: &host,
            store: &store,
            caller_pane: None,
        };
        let out = wait(
            &ctx,
            PaneId(1),
            &UNTIL,
            Some(Duration::from_millis(20)),
            POLL,
        )
        .unwrap();
        assert_eq!(out.code, 124);
        let Output::Json(v) = out.output else {
            panic!()
        };
        assert_eq!(v["timed_out"], true);
        assert_eq!(v["state"], "done");
    }

    #[test]
    fn wait_blocked_is_2_and_rejects_working() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().into());
        let host = FakeHost::new(vec![st(State::Blocked, 5)]);
        let ctx = Ctx {
            host: &host,
            store: &store,
            caller_pane: None,
        };
        assert_eq!(wait(&ctx, PaneId(1), &UNTIL, None, POLL).unwrap().code, 2);
        assert!(wait(&ctx, PaneId(1), &[State::Working], None, POLL).is_err());
    }

    #[test]
    fn send_refuses_busy_and_foreign_panes() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().into());
        let host = FakeHost::new(vec![st(State::Done, 5)]);
        let ctx = Ctx {
            host: &host,
            store: &store,
            caller_pane: None,
        };
        let err = send(&ctx, PaneId(1), "hi", true, false).unwrap_err();
        assert!(err.to_string().contains("not started by baton"), "{err}");
        owned(&store, None);
        *host.statuses.borrow_mut() = vec![st(State::Blocked, 5)];
        let err = send(&ctx, PaneId(1), "hi", true, false).unwrap_err();
        assert!(err.to_string().contains("is blocked"), "{err}");
        assert!(host.writes.borrow().is_empty());
        send(&ctx, PaneId(1), "hi", true, true).unwrap();
        assert_eq!(*host.writes.borrow(), [b"hi".to_vec(), b"\r".to_vec()]);
        assert!(
            store
                .load("fake", PaneId(1))
                .unwrap()
                .unwrap()
                .last_send_ms
                .is_some()
        );
    }

    #[test]
    fn forced_send_keeps_send_time_without_ownership() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().into());
        let host = FakeHost::new(vec![st(State::Done, 5)]);
        let ctx = Ctx {
            host: &host,
            store: &store,
            caller_pane: None,
        };
        send(&ctx, PaneId(1), "hi", true, true).unwrap();
        let rec = store.load("fake", PaneId(1)).unwrap().unwrap();
        assert!(!rec.owned);
        assert!(rec.last_send_ms.is_some());
        // Still not owned: no plain send, no --owned listing.
        assert!(send(&ctx, PaneId(1), "hi", true, false).is_err());
        let Output::Json(v) = list(&ctx, true).unwrap().output else {
            panic!()
        };
        assert_eq!(v["panes"], json!([]));
        // The old Done (updated_ms 5) is stale now.
        let out = wait(
            &ctx,
            PaneId(1),
            &UNTIL,
            Some(Duration::from_millis(20)),
            POLL,
        )
        .unwrap();
        assert_eq!(out.code, 124);
    }

    #[test]
    fn read_trims_and_limits_lines() {
        assert_eq!(last_lines("a\nb\nc\n\n\n", Some(2)), "b\nc\n");
        assert_eq!(last_lines("a  \nb\n", None), "a\nb\n");
        assert_eq!(last_lines("\n\n", Some(3)), "");
    }

    #[test]
    fn shell_join_quotes() {
        let w = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            shell_join(&w(&["pi", "--session-id", "a-1"])),
            "pi --session-id a-1"
        );
        assert_eq!(shell_join(&w(&["echo", "", "a b"])), "echo '' 'a b'");
    }
}
