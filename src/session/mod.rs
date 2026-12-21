//! Detached sessions: run a fire command on a pseudo-terminal under a small supervisor so that
//! users and agents (from any terminal or project) can list it, read its output, attach to it,
//! send it input or signals, or kill it.
//!
//! Layout per session (`<data dir>/fire/sessions/<id>/`):
//! - `session.json` — metadata (command, note, cwd, pids, exit code)
//! - `output.log` — raw pty output (stdout and stderr merged, as a terminal shows them)
//! - `ctl.sock` — control socket of the supervisor while the program runs
//!
//! Sessions from older fire versions used pipes instead: `stdout.log`, `stderr.log` and a `stdin` FIFO.
//! Those are still listed, readable and can be signalled until they are cleaned up, and count as
//! already running, but can't be attached.
//!
//! Sessions outlive upgrades (the supervisor keeps the binary that started it), so every fire
//! must keep managing the sessions of older ones: `session.json` records the session format and
//! protocol version (`protocol`, see [`proto::VERSION`]) and the fire version that started it.

mod admin;
mod attach;
mod clean;
mod follow;
mod ports;
mod proto;
mod pty;
mod supervisor;
pub(crate) mod wait;

use std::{
    collections::HashMap,
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{self, IsTerminal, Read, Seek, SeekFrom, Write},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt, net::UnixStream},
    path::{Path, PathBuf},
    process::{self, Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::resolve::ResolvedCommand;

const EXITED_RETENTION_SECS: u64 = 24 * 60 * 60;
const OUTPUT_LOG: &str = "output.log";
const SOCKET: &str = "ctl.sock";
/// `sun_path` holds 104 (macOS) to 108 (Linux) bytes including the trailing NUL.
const MAX_SOCKET_PATH: usize = 100;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Session {
    pub(crate) id: String,
    /// Arguments passed to `fire`, e.g. `["api", "dev"]`.
    pub(crate) command: Vec<String>,
    /// Short context about why this was started.
    pub(crate) note: Option<String>,
    pub(crate) cwd: String,
    pub(crate) started_at: u64,
    #[serde(default)]
    pub(crate) supervisor_pid: u32,
    pub(crate) pid: Option<u32>,
    pub(crate) exit_code: Option<i32>,
    pub(crate) ended_at: Option<u64>,
    /// Started implicitly by `fire <command>` in a terminal: removed when the program exits
    /// while someone is attached.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) auto: bool,
    /// Stopped on purpose (`fire cli kill`, MCP `stop_session`) rather than ending on its own.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) stopped: bool,
    /// Session format and protocol version of the fire that started it ([`proto::VERSION`]).
    /// Missing in records from before it was recorded: see [`Session::protocol`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) protocol: Option<u32>,
    /// Version of the fire that started it (and still runs its supervisor). Missing in records
    /// from before it was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) fire_version: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct SessionInfo {
    #[serde(flatten)]
    pub(crate) session: Session,
    /// `running`, `exited`, `stopped` (ended after a user or agent stopped it) or `lost`
    /// (supervisor died without recording an exit).
    pub(crate) status: &'static str,
    /// Seconds since the running program last wrote output (or since it started, if it hasn't).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) idle_seconds: Option<u64>,
    /// TCP addresses its program listens on (`127.0.0.1:8000`). Only filled in by [`infos`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) ports: Vec<String>,
}

/// [`Session::info`] of each one, with the ports they listen on.
pub(crate) fn infos(sessions: Vec<Session>) -> Vec<SessionInfo> {
    let mut ports = ports::by_session(&sessions);
    sessions
        .into_iter()
        .map(|session| {
            let ports = ports.remove(&session.id).unwrap_or_default();
            SessionInfo {
                ports,
                ..session.info()
            }
        })
        .collect()
}

impl Session {
    /// Seconds since the running program last wrote output; `None` once it ended.
    pub(crate) fn idle_seconds(&self) -> Option<u64> {
        if !self.is_running() {
            return None;
        }
        let modified = fs::metadata(wait::log_path(self))
            .and_then(|metadata| metadata.modified())
            .ok()?;
        Some(
            SystemTime::now()
                .duration_since(modified)
                .map_or(0, |idle| idle.as_secs()),
        )
    }

    pub(crate) fn status(&self) -> &'static str {
        if self.ended_at.is_some() {
            if self.stopped {
                "stopped"
            } else {
                "exited"
            }
        } else if self.supervisor_pid == 0 || pid_alive(self.supervisor_pid) {
            "running"
        } else {
            "lost"
        }
    }

    fn is_running(&self) -> bool {
        self.status() == "running"
    }

    /// The session format and protocol version ([`proto::VERSION`]). Records without one predate
    /// versioning: version 1 if the session has a pty log (`output.log`), else the pipe layout, 0.
    pub(crate) fn protocol(&self) -> u32 {
        self.protocol.unwrap_or_else(|| {
            if session_dir(&self.id).join(OUTPUT_LOG).exists() {
                1
            } else {
                0
            }
        })
    }

    /// Whether a viewer can attach to it (its supervisor speaks the control protocol).
    pub(crate) fn can_attach(&self) -> bool {
        self.protocol() >= proto::ATTACH_SINCE
    }

    /// Ended with an error on its own (not stopped by someone), or its supervisor died.
    fn is_failed(&self) -> bool {
        match self.status() {
            "exited" => self.exit_code != Some(0),
            "lost" => true,
            _ => false,
        }
    }

    /// Can be started again under the same id: it ended and nothing of it is left running.
    fn is_restartable(&self) -> bool {
        match self.status() {
            "exited" | "stopped" => true,
            "lost" => !self.pid.is_some_and(pid_alive),
            _ => false,
        }
    }

    pub(crate) fn info(self) -> SessionInfo {
        let status = self.status();
        let idle_seconds = self.idle_seconds();
        SessionInfo {
            session: self,
            status,
            idle_seconds,
            ports: Vec::new(),
        }
    }

    /// A symbol and a color (SGR code) that tell its state at a glance.
    fn mark(&self) -> (&'static str, &'static str) {
        if self.is_running() {
            ("●", "32")
        } else if self.is_failed() {
            ("✗", "31")
        } else {
            ("○", "2")
        }
    }
}

pub(crate) fn handle(args: &[String]) {
    let rest = &args[1..];
    match rest.first().map(String::as_str) {
        Some("bg") => start(&rest[1..]),
        Some("ps") => print_sessions(&rest[1..]),
        Some("logs") => {
            let (flags, rest) = wait::parse_flags(&rest[1..]);
            if flags.pattern.is_some() || flags.idle.is_some() || flags.timeout.is_some() {
                fail("logs only takes --since; to wait use: fire cli wait")
            }
            let follow = rest.iter().any(|arg| arg == "-f" || arg == "--follow");
            let args: Vec<&String> = rest
                .iter()
                .filter(|arg| *arg != "-f" && *arg != "--follow")
                .collect();
            let (id, lines) = match args[..] {
                [id] => (id, 50),
                [id, lines] => (
                    id,
                    lines
                        .parse()
                        .unwrap_or_else(|_| fail("lines must be a number")),
                ),
                _ => fail("Usage: fire cli logs [-f|--follow] [--since OFFSET] <id> [lines]"),
            };
            if let Some(since) = flags.since {
                if follow {
                    fail("--since and --follow don't go together")
                }
                let read = wait::wait(id, since, &wait::Until::default(), Duration::ZERO)
                    .unwrap_or_else(|err| fail(&err));
                print!("{}", read.output);
                wait::report(id, &read, false);
                return;
            }
            if follow {
                follow::follow(id, follow::Start::Tail(lines), true);
            }
            print_logs(id, lines)
        }
        Some("fg") => match &rest[1..] {
            [id] => attach_existing(id),
            _ => fail("Usage: fire cli fg <id>"),
        },
        // `fire cli ps -i` attaches in a child process: Ctrl+Z ends it, back to the list.
        Some("__view") => match &rest[1..] {
            [id] => attach::attach(
                id,
                attach::Options {
                    quiet: false,
                    remove_on_exit: false,
                    exit_on_detach: true,
                },
            ),
            _ => process::exit(2),
        },
        Some("prune") => match &rest[1..] {
            [] => {
                let removed = prune();
                for id in &removed {
                    println!("{id}");
                }
                eprintln!("[fire] removed {} ended sessions", removed.len());
            }
            _ => fail("Usage: fire cli prune"),
        },
        Some("kill") => match &rest[1..] {
            [id] => kill(id),
            [id, signal] => send_signal(id, signal),
            _ => fail("Usage: fire cli kill <id> [SIGNAL]"),
        },
        Some("send") => send_cli(&rest[1..]),
        Some("wait") => wait::wait_cli(&rest[1..]),
        Some("restart") => restart(&rest[1..]),
        Some("__supervise") => match &rest[1..] {
            [id] => supervisor::supervise(id, pty::DEFAULT_ROWS, pty::DEFAULT_COLS),
            [id, rows, cols] => supervisor::supervise(
                id,
                rows.parse().unwrap_or(pty::DEFAULT_ROWS),
                cols.parse().unwrap_or(pty::DEFAULT_COLS),
            ),
            _ => process::exit(2),
        },
        _ => fail("Unknown session command"),
    }
}

// ---------------------------------------------------------------- start

extern "C" fn ignore_signal(_: libc::c_int) {}

/// Inside a session, signals are delivered to the whole process group. Let the real command
/// decide what to do with them; this `fire` process just waits and mirrors its exit code.
/// A no-op handler (unlike SIG_IGN) is reset on exec, so children keep default behavior.
pub(crate) fn defer_signals_when_supervised() {
    if std::env::var_os("FIRE_SESSION").is_none() {
        return;
    }
    for signal in [
        libc::SIGHUP,
        libc::SIGINT,
        libc::SIGQUIT,
        libc::SIGTERM,
        libc::SIGUSR1,
        libc::SIGUSR2,
    ] {
        unsafe {
            libc::signal(signal, ignore_signal as *const () as libc::sighandler_t);
        }
    }
}

/// `fire cli bg`, deprecated in favor of `fire --bg`.
fn start(args: &[String]) {
    let mut note = None;
    let mut from_agent = false;
    let mut force_new = false;
    let mut index = 0;
    while let Some(flag) = args.get(index).map(String::as_str) {
        if flag == "--agent" || flag == "--new" {
            from_agent |= flag == "--agent";
            force_new |= flag == "--new";
            index += 1;
            continue;
        }
        if flag != "-m" && flag != "--note" {
            break;
        }
        note = Some(
            args.get(index + 1)
                .unwrap_or_else(|| fail("-m requires a short note"))
                .clone(),
        );
        index += 2;
    }
    let command = &args[index..];
    if !from_agent {
        eprintln!(
            "[fire] `fire cli bg` is deprecated and will be removed; use: fire --bg [-m \"note\"] [--new] <command>"
        );
    }
    if command.is_empty() {
        fail("Usage: fire --bg [-m \"short context\"] [--new] <command> [args...]");
    }
    start_detached(command, note, force_new, from_agent, false);
}

const RESTART_USAGE: &str = "Usage: fire cli restart [-m \"note\"] <id>";

/// `fire cli restart <id>`: stops the session if it runs, then starts its command again from its
/// directory under the same id (keeping its note unless `-m` gives a new one), waiting for its
/// `ready` pattern like `fire --bg`.
fn restart(args: &[String]) {
    let mut note = None;
    let mut from_agent = false;
    let mut id = None;
    let mut words = args.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--agent" => from_agent = true,
            "-m" | "--note" => {
                note = Some(
                    words
                        .next()
                        .unwrap_or_else(|| fail("-m requires a short note"))
                        .clone(),
                )
            }
            _ if id.is_none() => id = Some(word.clone()),
            _ => fail(RESTART_USAGE),
        }
    }
    let Some(id) = id else { fail(RESTART_USAGE) };
    let Some(session) = load(&id) else {
        fail(&format!("No session `{id}`. See: fire cli ps -a"))
    };
    if session.is_running() {
        if from_agent {
            // Same refusal as starting it: an agent can't restart what it couldn't start.
            let config = crate::config::load_config_from(Path::new(&session.cwd));
            if let Some(resolved) = crate::resolve::resolve_command(&config, &session.command) {
                refuse_if_not_for_agents(&session.command, &resolved);
            }
        }
        if let Err(err) = stop_session(&id) {
            fail(&err)
        }
        // `fire --bg` reuses a session only once its record says it ended.
        let deadline = Instant::now() + Duration::from_secs(5);
        while load(&id).is_some_and(|current| current.is_running()) {
            if Instant::now() >= deadline {
                fail(&format!("{id} did not stop; see: fire cli ps"))
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    if let Err(err) = std::env::set_current_dir(&session.cwd) {
        fail(&format!("Can't restart {id} from {}: {err}", session.cwd))
    }
    start_detached(&session.command, note, false, from_agent, false);
}

/// Refuses commands the user reserved for humans (`agents: false` on it or an ancestor).
pub(crate) fn refuse_if_not_for_agents(command: &[String], resolved: &ResolvedCommand<'_>) {
    if !resolved
        .command_chain
        .iter()
        .all(|entry| entry.allows_agents())
    {
        fail(&format!(
            "fire {} is not available to agents (the user set `agents: false`); do not run it any other way either, ask the user to run it",
            command[..resolved.consumed].join(" ")
        ))
    }
}

/// `fire --bg <command>`: starts `command` in a detached session, or reports the one already
/// running for it in this directory (unless `force_new`). Prints the session id, or with
/// `follow` (`fire --bg -f`) follows its output instead, until it exits or Ctrl+C.
pub(crate) fn start_detached(
    command: &[String],
    note: Option<String>,
    force_new: bool,
    from_agent: bool,
    follow: bool,
) {
    let config = crate::config::load_config();
    match crate::resolve::resolve_command(&config, command) {
        Some(resolved) if resolved.command.is_runnable() => {
            if from_agent {
                refuse_if_not_for_agents(command, &resolved);
            }
            let existing = if force_new {
                None
            } else {
                same_session(command)
            };
            if let Some(existing) = existing.as_ref().filter(|session| session.is_running()) {
                let id = existing.id.clone();
                let updated = update_note(existing.clone(), note);
                if !follow {
                    println!("{id}");
                }
                eprintln!(
                    "[fire] `fire {}` is already running here as session {id}{}",
                    command.join(" "),
                    if updated { "; note updated" } else { "" }
                );
                if follow {
                    follow::follow(&id, follow::Start::Tail(50), false);
                }
                eprintln!(
                    "[fire] logs: fire cli logs {id} (-f follows) | wait: fire cli wait [--for REGEX] {id} | attach: fire cli fg {id} | stop: fire cli kill {id}"
                );
                return;
            }
            let restarted = existing
                .as_ref()
                .is_some_and(|session| session.is_restartable());
            let id = spawn_session(command, resolved.consumed, note, false, existing)
                .unwrap_or_else(|err| fail(&err));
            if follow {
                eprintln!(
                    "[fire] {} `fire {}` as session {id}",
                    if restarted { "restarted" } else { "started" },
                    command.join(" ")
                );
                follow::follow(&id, follow::Start::Beginning, false);
            }
            print_started(&id, command, restarted);
            exit_unless_ready(&id, &resolved);
        }
        _ => fail(&format!(
            "Unknown or non-runnable command: fire {}",
            command.join(" ")
        )),
    }
}

fn print_started(id: &str, command: &[String], restarted: bool) {
    println!("{id}");
    eprintln!(
        "[fire] {} `fire {}` as session {id}",
        if restarted { "restarted" } else { "started" },
        command.join(" ")
    );
    eprintln!(
        "[fire] logs: fire cli logs {id} (-f follows) | wait: fire cli wait [--for REGEX] {id} | attach: fire cli fg {id} | stop: fire cli kill {id}"
    );
}

/// The most recent session of `command` started from the current directory: one command in one
/// directory is treated as the same session, so restarting it doesn't pile up new ids.
fn same_session(command: &[String]) -> Option<Session> {
    let cwd = std::env::current_dir().ok()?.display().to_string();
    list_sessions()
        .into_iter()
        .find(|session| session.command == command && session.cwd == cwd)
}

/// Replaces a session's note when a new, non-empty one is given. Returns whether it changed.
fn update_note(mut session: Session, note: Option<String>) -> bool {
    match note.filter(|value| !value.is_empty()) {
        Some(note) if session.note.as_deref() != Some(note.as_str()) => {
            session.note = Some(note);
            save(&session);
            true
        }
        _ => false,
    }
}

/// Whether a session that ended can take a new run: its old supervisor must be gone first, or
/// it could remove the new run's control socket while shutting down.
fn wait_for_supervisor_exit(session: &Session) -> bool {
    let deadline = Instant::now() + Duration::from_secs(3);
    while session.supervisor_pid != 0 && pid_alive(session.supervisor_pid) {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
    true
}

/// Creates the session record and starts its supervisor. `consumed` is how many leading tokens
/// of `command` are the command path (used for the id). A `reuse` session that ended is started
/// again under its id, keeping the previous run's output in `output.prev.log`; otherwise a new
/// session is created.
fn spawn_session(
    command: &[String],
    consumed: usize,
    note: Option<String>,
    auto: bool,
    reuse: Option<Session>,
) -> Result<String, String> {
    let reuse =
        reuse.filter(|session| session.is_restartable() && wait_for_supervisor_exit(session));
    let note = note.filter(|value| !value.is_empty());
    let (id, note) = match reuse {
        Some(previous) => {
            let dir = session_dir(&previous.id);
            let _ = fs::rename(dir.join(OUTPUT_LOG), dir.join("output.prev.log"));
            for legacy in ["stdout.log", "stderr.log", "stdin", SOCKET] {
                let _ = fs::remove_file(dir.join(legacy));
            }
            (previous.id, note.or(previous.note))
        }
        None => (
            new_id(&command[..consumed.clamp(1, command.len())].join("-")),
            note,
        ),
    };
    let dir = session_dir(&id);
    fs::create_dir_all(&dir).map_err(|err| {
        format!(
            "Failed to create session directory {}: {err}",
            dir.display()
        )
    })?;

    let session = Session {
        id: id.clone(),
        command: command.to_vec(),
        note,
        cwd: std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .display()
            .to_string(),
        started_at: now(),
        supervisor_pid: 0,
        pid: None,
        exit_code: None,
        ended_at: None,
        auto,
        stopped: false,
        protocol: Some(proto::VERSION),
        fire_version: Some(crate::FIRE_VERSION.to_string()),
    };
    save(&session);

    let (rows, cols) = pty::terminal_size().unwrap_or((pty::DEFAULT_ROWS, pty::DEFAULT_COLS));
    let mut supervisor = Command::new(current_exe());
    supervisor
        .args([
            "cli",
            "__supervise",
            &id,
            &rows.to_string(),
            &cols.to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Detach from the terminal so closing it doesn't take the process down.
    unsafe {
        use std::os::unix::process::CommandExt;
        supervisor.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    if let Err(err) = supervisor.spawn() {
        let _ = fs::remove_dir_all(&dir);
        return Err(format!("Failed to start session: {err}"));
    }
    Ok(id)
}

// ---------------------------------------------------------------- `fire <command>` in a session

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Launch {
    /// Run in this process, as fire always did.
    Direct,
    /// Start a session and attach this terminal to it right away.
    Attach,
    /// Start a detached session, print its id and return.
    Detach,
}

#[derive(Debug, Clone, Copy, Default)]
struct LaunchContext {
    inside_session: bool,
    disabled: bool,
    session_setting: Option<bool>,
    long_running: bool,
    terminal: bool,
}

fn choose_launch(context: LaunchContext) -> Launch {
    if context.inside_session || context.disabled || context.session_setting == Some(false) {
        Launch::Direct
    } else if context.terminal {
        Launch::Attach
    } else if context.long_running {
        Launch::Detach
    } else {
        Launch::Direct
    }
}

/// With a terminal, every `fire <command>` runs in a session the user can detach (Ctrl+Z) and
/// pick up again anywhere. Without one (agents, scripts), only `long_running` commands use a
/// session, detached, so they don't block the caller. Returns when the command should run
/// directly in this process.
pub(crate) fn run_in_session_if_enabled(
    command_args: &[String],
    resolved: &ResolvedCommand<'_>,
    force_new: bool,
) {
    let setting = |pick: fn(&crate::config::CommandSpec) -> Option<bool>| {
        resolved
            .command_chain
            .iter()
            .rev()
            .find_map(|entry| entry.spec().and_then(pick))
    };
    let terminal = io::stdin().is_terminal() && io::stdout().is_terminal();
    let context = LaunchContext {
        inside_session: std::env::var_os("FIRE_SESSION").is_some(),
        disabled: crate::flags::env_bool("FIRE_SESSIONS") == Some(false)
            || crate::flags::env_bool("FIRE_DRY_RUN") == Some(true),
        session_setting: setting(|spec| spec.session),
        long_running: setting(|spec| spec.long_running) == Some(true),
        // Started with `&`: keep today's behavior rather than stopping on the terminal.
        terminal: terminal && pty::is_foreground(0),
    };

    match choose_launch(context) {
        Launch::Direct => {}
        Launch::Attach => {
            let note = std::env::var("FIRE_SESSION_NOTE").ok().or_else(|| {
                resolved
                    .command
                    .description()
                    .and_then(|text| text.lines().next())
                    .map(|line| line.trim().to_string())
            });
            let previous = (!force_new).then(|| same_session(command_args)).flatten();
            // One command in one directory is one session: attach to the running one instead
            // of starting a duplicate (a session that can't be attached is reported instead).
            if let Some(existing) = previous.as_ref().filter(|session| session.is_running()) {
                eprintln!(
                    "[fire] `fire {}` is already running here as session {}; attaching (--new starts another)",
                    command_args.join(" "),
                    existing.id
                );
                attach::attach(
                    &existing.id,
                    attach::Options {
                        quiet: true,
                        remove_on_exit: existing.auto,
                        exit_on_detach: false,
                    },
                );
            }
            // If the supervisor can't start, fall back to running directly.
            if let Ok(id) = spawn_session(command_args, resolved.consumed, note, true, previous) {
                attach::attach(
                    &id,
                    attach::Options {
                        quiet: true,
                        remove_on_exit: true,
                        exit_on_detach: false,
                    },
                );
            }
        }
        Launch::Detach => {
            let note = std::env::var("FIRE_SESSION_NOTE").ok();
            let previous = (!force_new).then(|| same_session(command_args)).flatten();
            if let Some(existing) = previous.as_ref().filter(|session| session.is_running()) {
                update_note(existing.clone(), note);
                println!("{}", existing.id);
                eprintln!(
                    "[fire] `fire {}` is already running here as session {}",
                    command_args.join(" "),
                    existing.id
                );
                print_detached_hints(&existing.id);
                process::exit(0);
            }
            match spawn_session(command_args, resolved.consumed, note, false, previous) {
                Ok(id) => {
                    println!("{id}");
                    eprintln!(
                        "[fire] `fire {}` is long-running; started it detached as session {id}",
                        command_args.join(" ")
                    );
                    print_detached_hints(&id);
                    exit_unless_ready(&id, resolved);
                    process::exit(0);
                }
                Err(err) => eprintln!("[fire] {err}; running it directly"),
            }
        }
    }
}

fn print_detached_hints(id: &str) {
    eprintln!(
        "[fire] output: fire cli logs {id} (MCP: read_session_output) | attach: fire cli fg {id} | stop: fire cli kill {id}"
    );
    eprintln!(
        "[fire] wait for it (no sleep loops): fire cli wait [--for REGEX] {id} | or block until it exits: fire --fg <command>"
    );
}

/// The `ready` pattern of a command (the nearest one up its chain).
pub(crate) fn ready_pattern(resolved: &ResolvedCommand<'_>) -> Option<String> {
    nearest(resolved, |spec| spec.ready.clone())
}

/// The command's `fail` pattern (output that means it failed), nearest in its chain.
pub(crate) fn fail_pattern(resolved: &ResolvedCommand<'_>) -> Option<String> {
    nearest(resolved, |spec| spec.fail.clone())
}

fn nearest(
    resolved: &ResolvedCommand<'_>,
    field: impl Fn(&crate::config::CommandSpec) -> Option<String>,
) -> Option<String> {
    resolved
        .command_chain
        .iter()
        .rev()
        .find_map(|entry| entry.spec().and_then(&field))
        .filter(|pattern| !pattern.is_empty())
}

const DEFAULT_READY_TIMEOUT_SECS: f64 = 60.0;

/// How long a detached start waits for `ready`: `FIRE_READY_TIMEOUT` seconds (`0` doesn't wait).
pub(crate) fn ready_timeout() -> Duration {
    std::env::var("FIRE_READY_TIMEOUT")
        .ok()
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map(Duration::from_secs_f64)
        .unwrap_or(Duration::from_secs_f64(DEFAULT_READY_TIMEOUT_SECS))
}

/// After starting session `id` detached: when its command has a `ready` pattern, waits until it
/// appears, so the caller gets control back once the server is up. Exits with the program's code
/// if it ends first (showing its last lines), or 124 if it isn't ready in time (it keeps running).
fn exit_unless_ready(id: &str, resolved: &ResolvedCommand<'_>) {
    let Some(pattern) = ready_pattern(resolved) else {
        return;
    };
    let timeout = ready_timeout();
    if timeout.is_zero() {
        return;
    }
    let regex = match wait::parse_pattern(&pattern) {
        Ok(regex) => regex,
        Err(err) => {
            eprintln!("[fire] not waiting for it to be ready: `ready` has an {err}");
            return;
        }
    };
    eprintln!("[fire] waiting until {id} is ready (/{pattern}/)...");
    let until = wait::Until {
        pattern: Some(regex),
        fail: fail_pattern(resolved).and_then(|fail| wait::parse_pattern(&fail).ok()),
        ..wait::Until::default()
    };
    let waited = wait::wait(id, 0, &until, timeout).unwrap_or_else(|err| fail(&err));
    match waited.reason {
        wait::Reason::Matched => eprintln!("[fire] {id} is ready"),
        wait::Reason::Failed => {
            eprint!("{}", wait::last_lines(&waited.output, 20));
            eprintln!(
                "[fire] {id} printed its `fail` pattern before it was ready (status: {})",
                waited.session.status()
            );
            process::exit(1);
        }
        wait::Reason::Timeout => {
            eprintln!(
                "[fire] {id} is not ready after {}s; it keeps running. Wait longer: fire cli wait --for '{pattern}' {id}",
                timeout.as_secs_f64()
            );
            process::exit(wait::TIMEOUT_EXIT);
        }
        _ => {
            eprint!("{}", wait::last_lines(&waited.output, 20));
            let code = waited
                .session
                .exit_code
                .filter(|code| *code != 0)
                .unwrap_or(1);
            eprintln!("[fire] {id} ended before it was ready (exit code {code})");
            process::exit(code);
        }
    }
}

// ---------------------------------------------------------------- list / logs

pub(crate) fn list_sessions() -> Vec<Session> {
    let Ok(entries) = fs::read_dir(sessions_root()) else {
        return Vec::new();
    };
    let mut sessions: Vec<Session> = entries
        .flatten()
        .filter_map(|entry| load(&entry.file_name().to_string_lossy()))
        .filter(|session| {
            let stale = !session.is_running()
                && now().saturating_sub(session.ended_at.unwrap_or(session.started_at))
                    > EXITED_RETENTION_SECS;
            if stale {
                remove_session(&session.id);
            }
            !stale
        })
        .collect();
    sessions.sort_by_key(|session| std::cmp::Reverse(session.started_at));
    sessions
}

// ---------------------------------------------------------------- upgrades

/// After `fire cli upgrade`: running sessions are never stopped, and each keeps running on the
/// fire that started it until it is restarted. Prints those not started by the `installed`
/// version (all running ones when it is unknown).
pub(crate) fn report_sessions_on_old_version(installed: Option<&str>) {
    for line in old_version_notice(&list_sessions(), installed) {
        eprintln!("{line}");
    }
}

fn old_version_notice(sessions: &[Session], installed: Option<&str>) -> Vec<String> {
    let old: Vec<&Session> = sessions
        .iter()
        .filter(|session| session.is_running())
        .filter(|session| installed.is_none() || session.fire_version.as_deref() != installed)
        .collect();
    if old.is_empty() {
        return Vec::new();
    }
    let rows: Vec<[String; 3]> = old
        .iter()
        .map(|session| {
            [
                session.id.clone(),
                match &session.fire_version {
                    Some(version) => format!("fire {version}"),
                    None => "an older fire".to_string(),
                },
                format!("fire {}", session.command.join(" ")),
            ]
        })
        .collect();
    let widths = [0, 1].map(|column| {
        rows.iter()
            .map(|row| row[column].chars().count())
            .max()
            .unwrap_or(0)
    });
    let mut lines = vec![
        "[fire] sessions are not stopped by an upgrade; these keep running on the old version until restarted:".to_string(),
    ];
    lines.extend(rows.iter().map(|[id, version, command]| {
        format!(
            "  {id:<id_width$}  {version:<version_width$}  {command}",
            id_width = widths[0],
            version_width = widths[1]
        )
    }));
    lines.push(format!(
        "[fire] to move one to {}: fire cli kill <id>, then start it again",
        installed.map_or("the new version".to_string(), |version| format!(
            "fire {version}"
        ))
    ));
    lines
}

// ---------------------------------------------------------------- completion

/// Signal names `parse_signal` accepts, described for `fire cli kill <id> <TAB>`.
pub(crate) const SIGNALS: [(&str, &str); 11] = [
    ("INT", "Interrupt, like Ctrl+C"),
    ("TERM", "Ask to stop"),
    ("HUP", "Hang up (many servers reload their config)"),
    ("QUIT", "Quit, like Ctrl+\\"),
    ("KILL", "Force stop, can't be caught"),
    ("USR1", "User-defined signal 1"),
    ("USR2", "User-defined signal 2"),
    ("TSTP", "Pause, like Ctrl+Z"),
    ("STOP", "Pause, can't be caught"),
    ("CONT", "Resume a paused program"),
    ("WINCH", "Terminal resized"),
];

/// Session ids for completion, each with a description (status, command, note, age). Running
/// sessions come first, then (unless `running_only`) ended ones, most recent first; within each,
/// sessions started in the current directory lead. Read-only and infallible: a missing sessions
/// dir or an unreadable record just means fewer suggestions.
pub(crate) fn completion_candidates(running_only: bool) -> Vec<(String, String)> {
    let sessions = fs::read_dir(sessions_root())
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| load(&entry.file_name().to_string_lossy()))
                .collect()
        })
        .unwrap_or_default();
    let cwd = std::env::current_dir()
        .ok()
        .map(|path| path.display().to_string());
    order_for_completion(sessions, running_only, cwd.as_deref(), now())
}

/// Whether `id` names a running session (`fire cli kill <id> <SIGNAL>` needs one).
pub(crate) fn is_running_id(id: &str) -> bool {
    load(id).is_some_and(|session| session.is_running())
}

fn order_for_completion(
    sessions: Vec<Session>,
    running_only: bool,
    cwd: Option<&str>,
    now: u64,
) -> Vec<(String, String)> {
    let (mut running, mut ended): (Vec<Session>, Vec<Session>) = sessions
        .into_iter()
        .filter(|session| {
            session.is_running()
                || now.saturating_sub(session.ended_at.unwrap_or(session.started_at))
                    <= EXITED_RETENTION_SECS
        })
        .partition(|session| session.is_running());
    let elsewhere = |session: &Session| cwd != Some(session.cwd.as_str());
    running.sort_by_key(|session| (elsewhere(session), std::cmp::Reverse(session.started_at)));
    ended.sort_by_key(|session| {
        (
            elsewhere(session),
            std::cmp::Reverse(session.ended_at.unwrap_or(session.started_at)),
        )
    });
    if running_only {
        ended.clear();
    }
    running
        .into_iter()
        .chain(ended)
        .map(|session| {
            let description = completion_description(&session, now);
            (session.id, description)
        })
        .collect()
}

/// `● running · fire api dev · "why" · 12m`
fn completion_description(session: &Session, now: u64) -> String {
    let status = match (session.status(), session.exit_code) {
        ("exited", Some(code)) => format!("exited {code}"),
        (status, _) => status.to_string(),
    };
    let status = format!("{} {status}", session.mark().0);
    let mut parts = vec![status, format!("fire {}", session.command.join(" "))];
    if let Some(note) = session.note.as_deref().filter(|note| !note.is_empty()) {
        parts.push(format!("\"{note}\""));
    }
    parts.push(format_age(now.saturating_sub(session.started_at)));
    parts.join(" · ")
}

const INTERACTIVE_DESCRIPTION: &str =
    "Move through the sessions full screen: see output, attach, restart, stop, remove";

/// Which sessions `fire cli ps` shows. With no flags, only running ones.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct PsFilter {
    running: bool,
    exited: bool,
    failed: bool,
    stopped: bool,
}

pub(crate) const PS_FLAGS: [(&str, &str); 8] = [
    ("--interactive", INTERACTIVE_DESCRIPTION),
    ("-i", INTERACTIVE_DESCRIPTION),
    ("--all", "Show every session, running or ended"),
    ("-a", "Show every session, running or ended"),
    ("--exited", "Show sessions that ended, whatever the reason"),
    (
        "--failed",
        "Show sessions that failed or whose supervisor died",
    ),
    ("--stopped", "Show sessions stopped with fire cli kill"),
    (
        "--json",
        "Print the sessions as JSON (the fields of MCP list_sessions)",
    ),
];

impl PsFilter {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut filter = PsFilter::default();
        for arg in args {
            match arg.as_str() {
                "-a" | "--all" => {
                    filter = PsFilter {
                        running: true,
                        exited: true,
                        failed: true,
                        stopped: true,
                    }
                }
                "--exited" => filter.exited = true,
                "--failed" => filter.failed = true,
                "--stopped" => filter.stopped = true,
                other => return Err(format!("Unknown flag `{other}` for fire cli ps")),
            }
        }
        if filter == PsFilter::default() {
            filter.running = true;
        }
        Ok(filter)
    }

    fn matches(&self, session: &Session) -> bool {
        (self.running && session.is_running())
            || (self.exited && session.ended_at.is_some())
            || (self.failed && session.is_failed())
            || (self.stopped && session.status() == "stopped")
    }
}

/// How `fire cli ps` marks the state of sessions. Pipes get plain columns, as scripts expect.
struct Look {
    terminal: bool,
    color: bool,
}

impl Look {
    fn for_terminal() -> Look {
        let terminal = io::stdout().is_terminal();
        Look {
            terminal,
            color: terminal && std::env::var_os("NO_COLOR").is_none(),
        }
    }

    fn paint(&self, color: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{color}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }
}

/// Running ones on top, each part still newest first.
fn running_first(sessions: &mut [Session]) {
    sessions.sort_by_key(|session| !session.is_running());
}

/// The header and one row per session, with the width of each column.
fn table(
    sessions: &[Session],
    ports: &HashMap<String, Vec<String>>,
) -> (Vec<[String; 7]>, [usize; 7]) {
    let home = dirs::home_dir().map(|path| path.display().to_string());
    let header = ["ID", "STATUS", "AGE", "PORTS", "DIR", "COMMAND", "NOTE"].map(str::to_string);
    let rows: Vec<[String; 7]> = std::iter::once(header)
        .chain(sessions.iter().map(|session| {
            let status = match (session.status(), session.exit_code) {
                ("exited", Some(code)) => format!("exited({code})"),
                (status, _) => status.to_string(),
            };
            let cwd = match &home {
                Some(home) if session.cwd.starts_with(home.as_str()) => {
                    format!("~{}", &session.cwd[home.len()..])
                }
                _ => session.cwd.clone(),
            };
            [
                session.id.clone(),
                status,
                format_age(now().saturating_sub(session.started_at)),
                ports
                    .get(&session.id)
                    .map_or("-".to_string(), |ports| ports.join(",")),
                cwd,
                format!("fire {}", session.command.join(" ")),
                session.note.clone().unwrap_or_default(),
            ]
        }))
        .collect();
    let mut widths = [0usize; 7];
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    (rows, widths)
}

fn print_sessions(args: &[String]) {
    if args.iter().any(|arg| arg == "-i" || arg == "--interactive") {
        if args.len() > 1 {
            fail("-i shows every session and takes no other flags")
        }
        return admin::run();
    }
    let json = args.iter().any(|arg| arg == "--json");
    let args: Vec<String> = args
        .iter()
        .filter(|arg| *arg != "--json")
        .cloned()
        .collect();
    let args = &args[..];
    let filter = PsFilter::parse(args).unwrap_or_else(|err| {
        fail(&format!(
            "{err}. Usage: fire cli ps [-a|--all] [--exited] [--failed] [--stopped] [--json] | -i"
        ))
    });
    let (mut sessions, hidden): (Vec<Session>, Vec<Session>) = list_sessions()
        .into_iter()
        .partition(|session| filter.matches(session));
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&infos(sessions)).expect("sessions serialize")
        );
        return;
    }
    let hint = || {
        if !hidden.is_empty() {
            let failed = hidden.iter().filter(|session| session.is_failed()).count();
            let failed = if failed > 0 {
                format!(", {failed} failed")
            } else {
                String::new()
            };
            eprintln!(
                "[fire] {} hidden{failed}: fire cli ps --all | --exited | --failed | --stopped",
                hidden.len()
            );
        }
    };
    if sessions.is_empty() {
        if hidden.is_empty() {
            println!("No sessions. Start one with: fire --bg -m \"why\" <command>");
        } else {
            println!(
                "{}",
                if args.is_empty() {
                    "No running sessions."
                } else {
                    "No matching sessions."
                }
            );
            hint();
        }
        return;
    }

    running_first(&mut sessions);
    let (rows, widths) = table(&sessions, &ports::by_session(&sessions));
    let look = Look::for_terminal();
    for (index, row) in rows.iter().enumerate() {
        let cells: Vec<String> = row
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect();
        let (state, rest) = (cells[..2].join("  "), cells[2..].join("  "));
        let line = if !look.terminal {
            format!("{state}  {rest}")
        } else if index == 0 {
            format!("  {state}  {rest}")
        } else {
            let (mark, color) = sessions[index - 1].mark();
            format!("{}  {rest}", look.paint(color, &format!("{mark} {state}")))
        };
        println!("{}", line.trim_end());
    }
    hint();
}

/// Last `lines` lines of a session's output as plain text (escape sequences stripped, progress
/// rewrites collapsed).
pub(crate) fn read_output(id: &str, lines: usize) -> Option<(Session, String)> {
    let session = load(id)?;
    let dir = session_dir(id);
    let output = if dir.join(OUTPUT_LOG).exists() {
        tail(&dir.join(OUTPUT_LOG), lines)
    } else {
        let stdout = tail(&dir.join("stdout.log"), lines);
        let stderr = tail(&dir.join("stderr.log"), lines);
        if stderr.is_empty() {
            stdout
        } else {
            format!("{stdout}--- stderr ---\n{stderr}")
        }
    };
    Some((session, output))
}

fn print_logs(id: &str, lines: usize) {
    let Some((session, output)) = read_output(id, lines) else {
        fail(&format!("No session `{id}`. See: fire cli ps"))
    };
    eprintln!(
        "[fire] {} — fire {} ({})",
        session.id,
        session.command.join(" "),
        session.status()
    );
    print!("{output}");
}

fn tail(path: &Path, lines: usize) -> String {
    tail_until(path, u64::MAX, lines)
}

/// Like [`tail`], over the first `end` bytes of the file only.
fn tail_until(path: &Path, end: u64, lines: usize) -> String {
    const MAX_BYTES: u64 = 256 * 1024;
    let Ok(mut file) = File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map(|meta| meta.len()).unwrap_or(0).min(end);
    let _ = file.seek(SeekFrom::Start(len.saturating_sub(MAX_BYTES)));
    let mut buffer = Vec::new();
    let _ = file.take(MAX_BYTES.min(len)).read_to_end(&mut buffer);
    let text = clean::clean(&String::from_utf8_lossy(&buffer));
    let all: Vec<&str> = text.lines().collect();
    let mut out = all[all.len().saturating_sub(lines)..].join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

// ---------------------------------------------------------------- fg / kill / send

fn attach_existing(id: &str) {
    let Some(session) = load(id) else {
        fail(&format!("No session `{id}`. See: fire cli ps"))
    };
    if !session.is_running() {
        print_logs(id, 20);
        return;
    }
    attach::attach(
        id,
        attach::Options {
            quiet: false,
            remove_on_exit: session.auto,
            exit_on_detach: false,
        },
    );
}

fn kill(id: &str) {
    let Some(session) = load(id) else {
        fail(&format!("No session `{id}`. See: fire cli ps"))
    };
    finish_session_action(if session.is_running() {
        stop_session(id)
    } else {
        forget_session(id)
    });
}

pub(crate) fn stop_session(id: &str) -> Result<String, String> {
    let Some(session) = load(id) else {
        return Err(format!("No session `{id}`. See: fire cli ps"));
    };
    if !session.is_running() {
        return Err(format!("Session `{id}` is not running"));
    }

    mark_stopped(id);
    signal_group(&session, libc::SIGTERM);
    for _ in 0..50 {
        if load(id).is_none_or(|current| !current.is_running()) {
            return Ok(format!("[fire] {id} stopped"));
        }
        thread::sleep(Duration::from_millis(100));
    }
    signal_group(&session, libc::SIGKILL);
    Ok(format!("[fire] {id} killed"))
}

pub(crate) fn forget_session(id: &str) -> Result<String, String> {
    let Some(session) = load(id) else {
        return Err(format!("No session `{id}`. See: fire cli ps"));
    };
    if session.is_running() {
        return Err(format!(
            "Session `{id}` is still running; stop it before forgetting it"
        ));
    }
    remove_session(id);
    Ok(format!("[fire] {id} was not running; removed"))
}

/// Removes every ended session and returns their ids. One whose supervisor died while its
/// program keeps running is kept: its record is the only way left to find that program.
fn prune() -> Vec<String> {
    let mut ids: Vec<String> = list_sessions()
        .into_iter()
        .filter(Session::is_restartable)
        .map(|session| session.id)
        .collect();
    ids.retain(|id| forget_session(id).is_ok());
    ids
}

fn send_signal(id: &str, name: &str) {
    finish_session_action(signal_session(id, name));
}

pub(crate) fn signal_session(id: &str, name: &str) -> Result<String, String> {
    let Some(signal) = parse_signal(name) else {
        return Err(format!(
            "Unknown signal `{name}`. Use a name (INT, TERM, HUP, USR1...) or number"
        ));
    };
    let Some(session) = load(id) else {
        return Err(format!("No session `{id}`. See: fire cli ps"));
    };
    if !session.is_running() {
        return Err(format!("Session `{id}` is not running"));
    }
    if [libc::SIGINT, libc::SIGTERM, libc::SIGQUIT, libc::SIGKILL].contains(&signal) {
        mark_stopped(id);
    }
    signal_group(&session, signal);
    Ok(format!("[fire] sent {name} to {id}"))
}

fn finish_session_action(result: Result<String, String>) {
    match result {
        Ok(message) => println!("{message}"),
        Err(message) => fail(&message),
    }
}

/// Records that the session is being stopped on purpose, so its exit isn't reported as a failure.
/// The supervisor re-reads the record before writing the exit, so this survives.
fn mark_stopped(id: &str) {
    if let Some(mut session) = load(id) {
        session.stopped = true;
        save(&session);
    }
}

fn send_input(id: &str, bytes: Vec<u8>) {
    running(id);
    let result = match connect(id) {
        Some(mut stream) => proto::send(&mut stream, proto::INPUT, &bytes),
        // Pre-pty session: line-based FIFO.
        None => OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(session_dir(id).join("stdin"))
            .and_then(|mut fifo| {
                let mut line = bytes;
                if line.last() == Some(&b'\r') {
                    line.pop();
                    line.push(b'\n');
                }
                fifo.write_all(&line)
            }),
    };
    if let Err(err) = result {
        fail(&format!("Failed to write to {id}: {err}"));
    }
}

const SEND_USAGE: &str = "Usage: fire cli send [--raw] [--wait | --wait-for REGEX] [--idle MS] [--timeout SECS] <id> <text...>";

/// `fire cli send`: types into a session. With `--wait` (output quiet for `--idle`, 500 ms by
/// default) or `--wait-for REGEX`, prints what the program answered.
fn send_cli(args: &[String]) {
    let (flags, rest) = wait::parse_flags(args);
    let mut raw = false;
    let mut wait_reply = flags.pattern.is_some();
    let mut words = rest.iter().peekable();
    while let Some(flag) = words.peek().map(|word| word.as_str()) {
        match flag {
            "--raw" => raw = true,
            "--wait" => wait_reply = true,
            _ => break,
        }
        words.next();
    }
    let (Some(id), text) = (words.next(), words.cloned().collect::<Vec<_>>()) else {
        fail(SEND_USAGE)
    };
    if text.is_empty() {
        fail(SEND_USAGE)
    }
    let bytes = if raw {
        unescape(&text.join(" "))
    } else {
        // Enter on a terminal is CR; the line discipline turns it into a newline for programs
        // reading lines.
        let mut bytes = text.join(" ").into_bytes();
        bytes.push(b'\r');
        bytes
    };
    let since = wait::log_end(id);
    send_input(id, bytes);
    if !wait_reply {
        return;
    }
    let until = wait::Until {
        idle: flags.idle.or_else(|| {
            flags
                .pattern
                .is_none()
                .then_some(Duration::from_millis(DEFAULT_REPLY_IDLE_MS))
        }),
        pattern: flags.pattern,
        fail: flags.fail,
        exit: false,
    };
    let reply = wait::wait(
        id,
        since.unwrap_or(0),
        &until,
        flags.timeout.unwrap_or(Duration::from_secs(30)),
    )
    .unwrap_or_else(|err| fail(&err));
    print!("{}", reply.output);
    let code = wait::report(id, &reply, until.pattern.is_some());
    if code != 0 {
        process::exit(code);
    }
}

/// How long the output must stay quiet for a reply to count as complete, by default.
pub(crate) const DEFAULT_REPLY_IDLE_MS: u64 = 500;

/// Escapes for `send --raw`: `\r` (Enter), `\n`, `\t`, `\e` (Esc), `\\`, and `\xHH` for any
/// byte, e.g. `\x03` for Ctrl+C.
fn unescape(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte != b'\\' || index + 1 == bytes.len() {
            out.push(byte);
            index += 1;
            continue;
        }
        let escaped = match bytes[index + 1] {
            b'r' => Some(b'\r'),
            b'n' => Some(b'\n'),
            b't' => Some(b'\t'),
            b'e' => Some(0x1b),
            b'\\' => Some(b'\\'),
            b'x' => {
                let value =
                    std::str::from_utf8(bytes.get(index + 2..index + 4).unwrap_or_default())
                        .ok()
                        .and_then(|hex| u8::from_str_radix(hex, 16).ok());
                if value.is_some() {
                    index += 2;
                }
                value
            }
            _ => None,
        };
        match escaped {
            Some(value) => {
                out.push(value);
                index += 2;
            }
            None => {
                out.push(byte);
                index += 1;
            }
        }
    }
    out
}

fn running(id: &str) -> Session {
    match load(id) {
        Some(session) if session.is_running() => session,
        Some(_) => fail(&format!("Session `{id}` is not running")),
        None => fail(&format!("No session `{id}`. See: fire cli ps")),
    }
}

pub(crate) fn parse_signal(value: &str) -> Option<libc::c_int> {
    if let Ok(number) = value.parse::<libc::c_int>() {
        return (number > 0).then_some(number);
    }
    let upper = value.to_ascii_uppercase();
    let name = upper.strip_prefix("SIG").unwrap_or(&upper);
    Some(match name {
        "HUP" => libc::SIGHUP,
        "INT" => libc::SIGINT,
        "QUIT" => libc::SIGQUIT,
        "KILL" => libc::SIGKILL,
        "USR1" => libc::SIGUSR1,
        "USR2" => libc::SIGUSR2,
        "TERM" => libc::SIGTERM,
        "CONT" => libc::SIGCONT,
        "STOP" => libc::SIGSTOP,
        "TSTP" => libc::SIGTSTP,
        "WINCH" => libc::SIGWINCH,
        _ => return None,
    })
}

/// The supervisor knows the pty's foreground process group, so ask it first; fall back to the
/// program's own group (pre-pty sessions, or a supervisor that stopped answering).
fn signal_group(session: &Session, signal: libc::c_int) {
    if let Some(mut stream) = connect(&session.id) {
        if proto::send(&mut stream, proto::SIGNAL, &signal.to_be_bytes()).is_ok() {
            return;
        }
    }
    // Re-read: the pid is recorded by the supervisor after spawning.
    let pid = load(&session.id).and_then(|current| current.pid);
    if let Some(pid) = pid {
        unsafe {
            libc::kill(-(pid as libc::pid_t), signal);
        }
    }
}

// ---------------------------------------------------------------- storage helpers

fn sessions_root() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("fire")
        .join("sessions")
}

fn session_dir(id: &str) -> PathBuf {
    sessions_root().join(id)
}

fn remove_session(id: &str) {
    let _ = fs::remove_dir_all(session_dir(id));
}

/// Connects to a running session's supervisor, waiting briefly while a fresh one starts up.
fn connect(id: &str) -> Option<UnixStream> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Ok(stream) = connect_once(&session_dir(id).join(SOCKET)) {
            return Some(stream);
        }
        let starting = load(id).is_some_and(|session| {
            session.ended_at.is_none() && session.pid.is_none() && session.is_running()
        });
        if !starting || Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(2));
    }
}

fn connect_once(path: &Path) -> io::Result<UnixStream> {
    if path.as_os_str().len() < MAX_SOCKET_PATH {
        return UnixStream::connect(path);
    }
    // Too long for `sun_path`: connect through a relative path. Callers are single-threaded at
    // this point (CLI commands), so changing the cwd briefly is safe.
    let previous = std::env::current_dir()?;
    std::env::set_current_dir(path.parent().unwrap_or(Path::new(".")))?;
    let result = UnixStream::connect(path.file_name().unwrap_or(OsStr::from_bytes(b"")));
    let _ = std::env::set_current_dir(previous);
    result
}

fn load(id: &str) -> Option<Session> {
    if id.is_empty() || id.contains('/') || id.starts_with('.') {
        return None;
    }
    let text = fs::read_to_string(session_dir(id).join("session.json")).ok()?;
    serde_json::from_str(&text).ok()
}

fn save(session: &Session) {
    let dir = session_dir(&session.id);
    let tmp = dir.join(format!("session.json.{}", process::id()));
    let Ok(text) = serde_json::to_string_pretty(session) else {
        return;
    };
    if fs::write(&tmp, text).is_ok() {
        let _ = fs::rename(&tmp, dir.join("session.json"));
    }
}

fn new_id(name: &str) -> String {
    let slug: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .take(32)
        .collect();
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.subsec_nanos())
        .unwrap_or(0)
        ^ process::id().rotate_left(16);
    format!("{}-{:04x}", slug.trim_matches('-'), seed & 0xffff)
}

fn pid_alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

fn current_exe() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("fire"))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn format_age(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        3600..86400 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86400),
    }
}

fn fail(message: &str) -> ! {
    eprintln!("[fire] {message}");
    process::exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_is_slugged_with_suffix() {
        let id = new_id("web-start");
        assert!(id.starts_with("web-start-"), "{id}");
        let id = new_id("API_Dev");
        assert!(id.starts_with("api-dev-"), "{id}");
        assert_eq!(id.len(), "api-dev-".len() + 4);
        assert!(new_id(&"x".repeat(80)).len() <= 32 + 5);
    }

    #[test]
    fn tail_returns_last_clean_lines() {
        let dir = std::env::temp_dir().join(format!("fire-tail-{}", process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out.log");
        fs::write(&path, "a\r\n\x1b[31mb\x1b[0m\r\n10%\r100%\r\n").unwrap();
        assert_eq!(tail(&path, 2), "b\n100%\n");
        assert_eq!(tail(&dir.join("missing"), 2), "");
        assert_eq!(tail_until(&path, 3, 5), "a\n");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn parses_signal_names_and_numbers() {
        assert_eq!(parse_signal("INT"), Some(libc::SIGINT));
        assert_eq!(parse_signal("sigterm"), Some(libc::SIGTERM));
        assert_eq!(parse_signal("9"), Some(9));
        assert_eq!(parse_signal("NOPE"), None);
        assert_eq!(parse_signal("0"), None);
    }

    #[test]
    fn lifecycle_operations_report_missing_sessions_without_exiting() {
        let id = "definitely-not-a-session";
        let missing = format!("No session `{id}`. See: fire cli ps");
        assert_eq!(stop_session(id), Err(missing.clone()));
        assert_eq!(forget_session(id), Err(missing.clone()));
        assert_eq!(signal_session(id, "CONT"), Err(missing));
        assert_eq!(
            signal_session(id, "NOT_A_SIGNAL"),
            Err(
                "Unknown signal `NOT_A_SIGNAL`. Use a name (INT, TERM, HUP, USR1...) or number"
                    .to_string()
            )
        );
    }

    #[test]
    fn completion_signals_all_parse() {
        for (name, _) in SIGNALS {
            assert!(parse_signal(name).is_some(), "{name}");
        }
    }

    #[test]
    fn completion_lists_running_first_then_recent_ended() {
        let session = |id: &str, cwd: &str, started_at: u64, ended_at: Option<u64>| Session {
            id: id.into(),
            cwd: cwd.into(),
            started_at,
            ended_at,
            exit_code: ended_at.map(|_| 1),
            note: (id == "api").then(|| "auth tests".into()),
            command: vec![id.into(), "dev".into()],
            ..running_session()
        };
        let now = 200_000;
        let sessions = vec![
            session("old", "/p", 100_000, Some(120_000)),
            session("api", "/other", now - 720, None),
            session("web", "/other", now - 60, None),
            session("here", "/p", now - 7200, None),
            session("recent", "/other", 150_000, Some(190_000)),
            session("stale", "/p", 0, Some(1)),
        ];

        let all = order_for_completion(sessions.clone(), false, Some("/p"), now);
        let ids: Vec<&str> = all.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["here", "web", "api", "old", "recent"]);
        assert_eq!(all[2].1, "● running · fire api dev · \"auth tests\" · 12m");
        assert_eq!(all[4].1, "✗ exited 1 · fire recent dev · 13h");

        let running = order_for_completion(sessions, true, None, now);
        let ids: Vec<&str> = running.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["web", "api", "here"]);
    }

    #[test]
    fn unescapes_raw_keys() {
        assert_eq!(unescape(r"q"), b"q");
        assert_eq!(unescape(r"\x03"), vec![3]);
        assert_eq!(unescape(r"yes\r"), b"yes\r");
        assert_eq!(unescape(r"\e[A\t\\"), b"\x1b[A\t\\");
        assert_eq!(unescape(r"\xZZ\q\"), br"\xZZ\q\");
    }

    #[test]
    fn launch_follows_terminal_and_settings() {
        let tty = LaunchContext {
            terminal: true,
            ..LaunchContext::default()
        };
        assert_eq!(choose_launch(tty), Launch::Attach);
        assert_eq!(
            choose_launch(LaunchContext {
                session_setting: Some(false),
                ..tty
            }),
            Launch::Direct
        );
        assert_eq!(
            choose_launch(LaunchContext {
                inside_session: true,
                ..tty
            }),
            Launch::Direct
        );
        assert_eq!(
            choose_launch(LaunchContext {
                disabled: true,
                ..tty
            }),
            Launch::Direct
        );

        let piped = LaunchContext::default();
        assert_eq!(choose_launch(piped), Launch::Direct);
        assert_eq!(
            choose_launch(LaunchContext {
                long_running: true,
                ..piped
            }),
            Launch::Detach
        );
        assert_eq!(
            choose_launch(LaunchContext {
                long_running: true,
                session_setting: Some(false),
                ..piped
            }),
            Launch::Direct
        );
    }

    #[test]
    fn exited_session_reports_exited() {
        let session = Session {
            id: "x-0000".into(),
            command: vec!["x".into()],
            note: None,
            cwd: ".".into(),
            started_at: 0,
            supervisor_pid: 1,
            pid: Some(2),
            exit_code: Some(0),
            ended_at: Some(1),
            auto: false,
            stopped: false,
            protocol: None,
            fire_version: None,
        };
        assert_eq!(session.status(), "exited");
        assert!(!session.is_failed());
        assert!(session.is_restartable());
    }

    fn ended(exit_code: i32, stopped: bool) -> Session {
        Session {
            id: "x-0000".into(),
            command: vec!["x".into()],
            note: None,
            cwd: ".".into(),
            started_at: 0,
            supervisor_pid: 0,
            pid: None,
            exit_code: Some(exit_code),
            ended_at: Some(1),
            auto: false,
            stopped,
            protocol: None,
            fire_version: None,
        }
    }

    fn running_session() -> Session {
        Session {
            exit_code: None,
            ended_at: None,
            ..ended(0, false)
        }
    }

    #[test]
    fn upgrade_lists_running_sessions_not_started_by_the_installed_version() {
        let session = |id: &str, version: Option<&str>| Session {
            id: id.into(),
            command: vec!["api".into(), "dev".into()],
            fire_version: version.map(str::to_string),
            ..running_session()
        };
        let sessions = vec![
            session("api-old", Some("3.2.0")),
            session("api-legacy", None),
            session("api-new", Some("3.3.0")),
            Session {
                id: "api-ended".into(),
                ..ended(0, false)
            },
        ];
        assert_eq!(
            old_version_notice(&sessions, Some("3.3.0")),
            [
                "[fire] sessions are not stopped by an upgrade; these keep running on the old version until restarted:",
                "  api-old     fire 3.2.0     fire api dev",
                "  api-legacy  an older fire  fire api dev",
                "[fire] to move one to fire 3.3.0: fire cli kill <id>, then start it again",
            ]
        );
        assert_eq!(old_version_notice(&sessions, None).len(), 5);
        assert!(old_version_notice(&sessions[2..], Some("3.3.0")).is_empty());
    }

    #[test]
    fn stopped_session_is_not_a_failure() {
        let session = ended(143, true);
        assert_eq!(session.status(), "stopped");
        assert!(!session.is_failed());
        assert!(ended(1, false).is_failed());
    }

    #[test]
    fn ps_shows_running_by_default_and_filters_combine() {
        let args = |list: &[&str]| list.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        let (live, ok, failed, stopped) = (
            running_session(),
            ended(0, false),
            ended(1, false),
            ended(143, true),
        );

        let default = PsFilter::parse(&[]).unwrap();
        assert!(default.matches(&live));
        assert!(![&ok, &failed, &stopped].iter().any(|s| default.matches(s)));

        let filter = PsFilter::parse(&args(&["--failed", "--stopped"])).unwrap();
        assert!(!filter.matches(&live) && !filter.matches(&ok));
        assert!(filter.matches(&failed) && filter.matches(&stopped));

        let exited = PsFilter::parse(&args(&["--exited"])).unwrap();
        assert!(!exited.matches(&live));
        assert!([&ok, &failed, &stopped].iter().all(|s| exited.matches(s)));

        let all = PsFilter::parse(&args(&["-a"])).unwrap();
        assert!([&live, &ok, &failed, &stopped]
            .iter()
            .all(|s| all.matches(s)));

        assert!(PsFilter::parse(&args(&["--nope"])).is_err());
    }
}
