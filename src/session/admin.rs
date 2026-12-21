//! `fire cli ps -i`: a full-screen list of the sessions to move through with the arrow keys, see
//! their output, attach, restart, stop and remove them.
//!
//! One thread draws and reads keys; whatever may take seconds (stopping, restarting, asking for
//! ports) runs in other threads that report back over a channel.

use std::{
    collections::HashMap,
    io::{self, IsTerminal, Read, Write},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use super::{
    current_exe, fail, forget_session, ignore_signal, list_sessions, ports, prune, pty,
    read_output, running_first, stop_session, table, Look, Session,
};

/// How often the sessions and the output on screen are read again.
const REFRESH: Duration = Duration::from_millis(400);
const PORTS_REFRESH: Duration = Duration::from_secs(2);
/// Lines of output the log view can scroll through (at most the last 256 KB).
const LOG_LINES: usize = 5000;

const LIST_HELP: &str = "↑↓ move  ⏎ logs  a attach  r restart  s stop  d remove  p prune  q quit";
const LOG_HELP: &str = "↑↓ PgUp PgDn scroll  g top  G follow  a attach  r restart  s stop  q back";

static TERMINATED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_terminate(_: libc::c_int) {
    TERMINATED.store(true, Ordering::Relaxed);
}

/// The terminal in full-screen raw mode, given back on drop.
struct Screen(libc::termios);

impl Screen {
    fn enter() -> io::Result<Screen> {
        unsafe {
            let mut original: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut original) != 0 {
                return Err(io::Error::last_os_error());
            }
            let mut raw = original;
            libc::cfmakeraw(&mut raw);
            if libc::tcsetattr(0, libc::TCSANOW, &raw) != 0 {
                return Err(io::Error::last_os_error());
            }
            // Leave the modes a program we were attached to may have set (application keys, mouse,
            // bracketed paste); then alternate screen, no cursor, cut long lines.
            write_out("\x1b[?1l\x1b>\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?2004l\x1b[0m\x1b[?1049h\x1b[?25l\x1b[?7l");
            Ok(Screen(original))
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        write_out("\x1b[?7h\x1b[?25h\x1b[?1049l");
        pty::restore(0, &self.0);
    }
}

/// Unlike `print!`, doesn't panic when the terminal is gone.
fn write_out(text: &str) {
    let mut stdout = io::stdout();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Key {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Enter,
    Back,
    Quit,
    Char(char),
}

fn parse_keys(mut bytes: &[u8]) -> Vec<Key> {
    let sequences: [(&[u8], Key); 12] = [
        (b"\x1b[A", Key::Up),
        (b"\x1bOA", Key::Up),
        (b"\x1b[B", Key::Down),
        (b"\x1bOB", Key::Down),
        (b"\x1b[5~", Key::PageUp),
        (b"\x1b[6~", Key::PageDown),
        (b"\x1b[H", Key::Home),
        (b"\x1b[1~", Key::Home),
        (b"\x1b[F", Key::End),
        (b"\x1b[4~", Key::End),
        (b"\x1b[C", Key::Enter),
        (b"\x1b[D", Key::Back),
    ];
    let mut keys = Vec::new();
    while let Some(&first) = bytes.first() {
        if let Some((sequence, key)) = sequences.iter().find(|(seq, _)| bytes.starts_with(seq)) {
            keys.push(*key);
            bytes = &bytes[sequence.len()..];
            continue;
        }
        match first {
            0x1b if bytes.len() == 1 => keys.push(Key::Back),
            // Some other sequence: drop it whole, its letters are not commands.
            0x1b => break,
            b'\r' | b'\n' => keys.push(Key::Enter),
            0x7f | 0x08 => keys.push(Key::Back),
            0x03 => keys.push(Key::Quit),
            b'k' => keys.push(Key::Up),
            b'j' => keys.push(Key::Down),
            b'g' => keys.push(Key::Home),
            b'G' => keys.push(Key::End),
            b' '..=b'~' => keys.push(Key::Char(first as char)),
            _ => {}
        }
        bytes = &bytes[1..];
    }
    keys
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Action {
    Stop(String),
    Restart(String),
    Remove(String),
    Prune,
}

enum Event {
    Ports(HashMap<String, Vec<String>>),
    /// A stop or restart of this session ended, with what to tell the user.
    Done(String, String),
}

struct Admin {
    sessions: Vec<Session>,
    ports: HashMap<String, Vec<String>>,
    /// By id, so it stays on the same session when the list changes under it.
    selected: Option<String>,
    /// Lines scrolled up from the end of the output, while the log view is open.
    log: Option<usize>,
    confirm: Option<(String, Action)>,
    message: String,
    /// Sessions being stopped or restarted.
    busy: Vec<String>,
    events: mpsc::Sender<Event>,
}

pub(crate) fn run() {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        fail("fire cli ps -i needs a terminal; without one use: fire cli ps [--json]")
    }
    unsafe {
        // The attached viewer shares our terminal: its Ctrl+Z must not suspend us too.
        for signal in [libc::SIGTSTP, libc::SIGINT] {
            libc::signal(signal, ignore_signal as *const () as libc::sighandler_t);
        }
        for signal in [libc::SIGTERM, libc::SIGHUP] {
            libc::signal(signal, on_terminate as *const () as libc::sighandler_t);
        }
    }
    let (events, inbox) = mpsc::channel();
    let ports_events = events.clone();
    thread::spawn(move || {
        while ports_events
            .send(Event::Ports(ports::by_session(&list_sessions())))
            .is_ok()
        {
            thread::sleep(PORTS_REFRESH);
        }
    });

    let mut admin = Admin {
        sessions: Vec::new(),
        ports: HashMap::new(),
        selected: None,
        log: None,
        confirm: None,
        message: String::new(),
        busy: Vec::new(),
        events,
    };
    let mut screen = Some(
        Screen::enter().unwrap_or_else(|err| fail(&format!("can't take over the terminal: {err}"))),
    );
    'screen: while !TERMINATED.load(Ordering::Relaxed) {
        while let Ok(event) = inbox.try_recv() {
            admin.receive(event);
        }
        admin.refresh();
        let (rows, cols) = pty::terminal_size().unwrap_or((pty::DEFAULT_ROWS, pty::DEFAULT_COLS));
        write_out(&admin.draw(rows as usize, cols as usize));

        let Some(keys) = read_keys() else { break };
        for key in keys {
            match admin.press(key, rows as usize) {
                Next::Stay => {}
                Next::Quit => break 'screen,
                Next::Attach(id) => {
                    drop(screen.take());
                    let status = Command::new(current_exe())
                        .args(["cli", "__view", &id])
                        .status();
                    if let Err(err) = status {
                        admin.message = format!("can't attach to {id}: {err}");
                    }
                    match Screen::enter() {
                        Ok(entered) => screen = Some(entered),
                        Err(_) => break 'screen,
                    }
                    // The rest of the keys were typed before attaching.
                    break;
                }
            }
        }
    }
    drop(screen);
    // Leaving now would cut a stop before its KILL, or a restart between its two halves.
    while !admin.busy.is_empty() {
        let _ = writeln!(io::stderr(), "[fire] finishing: {}", admin.busy.join(", "));
        let Ok(event) = inbox.recv() else { break };
        let done = matches!(event, Event::Done(..));
        admin.receive(event);
        if done {
            let _ = writeln!(io::stderr(), "[fire] {}", admin.message);
        }
    }
}

/// Keys typed within [`REFRESH`] (none is fine); `None` once the terminal is gone.
fn read_keys() -> Option<Vec<Key>> {
    let mut fd = libc::pollfd {
        fd: 0,
        events: libc::POLLIN,
        revents: 0,
    };
    if unsafe { libc::poll(&mut fd, 1, REFRESH.as_millis() as libc::c_int) } <= 0 {
        return Some(Vec::new());
    }
    // As big as std's own stdin buffer, so nothing stays there where `poll` can't see it.
    let mut buffer = [0u8; 16 * 1024];
    match io::stdin().read(&mut buffer) {
        Ok(0) => None,
        Ok(read) => Some(parse_keys(&buffer[..read])),
        Err(err) if err.kind() == io::ErrorKind::Interrupted => Some(Vec::new()),
        Err(_) => None,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Next {
    Stay,
    Quit,
    Attach(String),
}

impl Admin {
    fn receive(&mut self, event: Event) {
        match event {
            Event::Ports(ports) => self.ports = ports,
            Event::Done(id, message) => {
                self.busy.retain(|busy| *busy != id);
                self.message = message;
            }
        }
    }

    fn refresh(&mut self) {
        let previous = self.position();
        self.sessions = list_sessions();
        running_first(&mut self.sessions);
        if self.current().is_none() {
            // The selected one is gone: stay at the same place of the list.
            let position = previous.min(self.sessions.len().saturating_sub(1));
            self.selected = self
                .sessions
                .get(position)
                .map(|session| session.id.clone());
            self.log = None;
        }
    }

    fn position(&self) -> usize {
        self.sessions
            .iter()
            .position(|session| Some(&session.id) == self.selected.as_ref())
            .unwrap_or(0)
    }

    fn current(&self) -> Option<&Session> {
        self.sessions
            .iter()
            .find(|session| Some(&session.id) == self.selected.as_ref())
    }

    fn press(&mut self, key: Key, rows: usize) -> Next {
        if let Some((_, action)) = self.confirm.take() {
            if key == Key::Char('y') {
                self.perform(action);
            } else {
                self.message = "cancelled".to_string();
            }
            return Next::Stay;
        }
        self.message.clear();
        if key == Key::Quit {
            return Next::Quit;
        }
        let page = rows.saturating_sub(3).max(1);
        if let Some(scroll) = self.log.as_mut() {
            match key {
                Key::Up => *scroll += 1,
                Key::Down => *scroll = scroll.saturating_sub(1),
                Key::PageUp => *scroll += page,
                Key::PageDown => *scroll = scroll.saturating_sub(page),
                Key::Home => *scroll = usize::MAX / 2,
                Key::End => *scroll = 0,
                Key::Back | Key::Char('q') => self.log = None,
                Key::Char(command) => return self.command(command),
                Key::Enter | Key::Quit => {}
            }
            return Next::Stay;
        }
        let last = self.sessions.len().saturating_sub(1);
        let position = self.position();
        let target = match key {
            Key::Up => position.saturating_sub(1),
            Key::Down => position + 1,
            Key::PageUp => position.saturating_sub(page),
            Key::PageDown => position + page,
            Key::Home => 0,
            Key::End => last,
            Key::Enter | Key::Char('l') => {
                self.log = self.current().map(|_| 0);
                return Next::Stay;
            }
            Key::Char('q') => return Next::Quit,
            Key::Char(command) => return self.command(command),
            Key::Back | Key::Quit => return Next::Stay,
        };
        self.selected = self
            .sessions
            .get(target.min(last))
            .map(|session| session.id.clone());
        Next::Stay
    }

    fn command(&mut self, command: char) -> Next {
        if command == 'p' {
            let ended = self.sessions.iter().filter(|it| !it.is_running()).count();
            if ended == 0 {
                self.message = "no ended sessions to remove".to_string();
            } else {
                self.confirm = Some((format!("Remove {ended} ended sessions?"), Action::Prune));
            }
            return Next::Stay;
        }
        let Some(session) = self.current().cloned() else {
            return Next::Stay;
        };
        let id = session.id.clone();
        if self.busy.contains(&id) {
            self.message = format!("{id} is still stopping or restarting");
            return Next::Stay;
        }
        let running = session.is_running();
        match command {
            'a' if !running => self.message = format!("{id} is not running; r starts it again"),
            'a' if !session.can_attach() => {
                self.message = format!("{id} was started by an older fire; it can't be attached")
            }
            'a' => return Next::Attach(id),
            // Starting an ended one again interrupts nothing.
            'r' if !running => self.perform(Action::Restart(id)),
            'r' => self.confirm = Some((format!("Restart {id}?"), Action::Restart(id))),
            's' if !running => self.message = format!("{id} is not running; d removes it"),
            's' => self.confirm = Some((format!("Stop {id}?"), Action::Stop(id))),
            'd' if running => self.message = format!("{id} is running; stop it first (s)"),
            'd' => {
                self.confirm = Some((format!("Remove {id} and its output?"), Action::Remove(id)))
            }
            _ => {}
        }
        Next::Stay
    }

    fn perform(&mut self, action: Action) {
        let (id, verb, job): (String, &str, fn(&str) -> String) = match action {
            Action::Remove(id) => {
                self.message = plain(forget_session(&id));
                return;
            }
            Action::Prune => {
                self.message = format!("removed {} ended sessions", prune().len());
                return;
            }
            Action::Stop(id) => (id, "stopping", |id| plain(stop_session(id))),
            Action::Restart(id) => (id, "restarting", restart),
        };
        self.message = format!("{verb} {id}...");
        self.busy.push(id.clone());
        let events = self.events.clone();
        thread::spawn(move || {
            let message = job(&id);
            let _ = events.send(Event::Done(id, message));
        });
    }

    /// The whole screen, `rows` lines of at most `cols` characters.
    fn draw(&mut self, rows: usize, cols: usize) -> String {
        let look = Look::for_terminal();
        let running = self.sessions.iter().filter(|it| it.is_running()).count();
        let title = format!(
            " fire  {running} running, {} ended",
            self.sessions.len() - running
        );
        let mut lines = vec![look.paint("1", &fit(&title, cols))];
        let body = rows.saturating_sub(2);

        match (self.log, self.current()) {
            (Some(scroll), Some(session)) => {
                lines.push(self.log_title(session, &look, cols));
                let (shown, scroll) = log_lines(&session.id, body.saturating_sub(1), cols, scroll);
                lines.extend(shown);
                self.log = Some(scroll);
            }
            _ => self.draw_list(&mut lines, &look, body, cols),
        }

        lines.truncate(rows.saturating_sub(1));
        lines.resize(rows.saturating_sub(1), String::new());
        lines.push(match &self.confirm {
            Some((question, _)) => look.paint("1;33", &fit(&format!(" {question} y/n"), cols)),
            None if !self.message.is_empty() => fit(&format!(" {}", self.message), cols),
            None => {
                let help = if self.log.is_some() {
                    LOG_HELP
                } else {
                    LIST_HELP
                };
                look.paint("2", &fit(&format!(" {help}"), cols))
            }
        });
        let mut screen = String::from("\x1b[H");
        screen.push_str(
            &lines
                .iter()
                .map(|line| format!("{line}\x1b[K"))
                .collect::<Vec<_>>()
                .join("\r\n"),
        );
        screen
    }

    fn draw_list(&self, lines: &mut Vec<String>, look: &Look, body: usize, cols: usize) {
        if self.sessions.is_empty() {
            lines.push(fit(
                " No sessions. Start one with: fire --bg <command>",
                cols,
            ));
            return;
        }
        // Directory last: it is also in the title of the output below.
        const COLUMNS: [usize; 7] = [0, 1, 2, 3, 5, 6, 4];
        let (table, widths) = table(&self.sessions, &self.ports);
        let text = |row: &[String; 7]| {
            COLUMNS
                .map(|column| format!("{:<width$}", row[column], width = widths[column]))
                .join("  ")
        };
        lines.push(look.paint("2", &fit(&format!("    {}", text(&table[0])), cols)));

        // The list takes what it needs up to half of the screen; the output, the rest.
        let height = self.sessions.len().min((body / 2).max(1));
        let position = self.position();
        let first = (position + 1).saturating_sub(height);
        for (session, row) in self
            .sessions
            .iter()
            .zip(&table[1..])
            .skip(first)
            .take(height)
        {
            let selected = Some(&session.id) == self.selected.as_ref();
            let (mark, color) = session.mark();
            let line = fit(
                &format!("{} {mark} {}", if selected { "›" } else { " " }, text(row)),
                cols,
            );
            lines.push(if selected {
                let color = if look.color { color } else { "39" };
                format!("\x1b[7;{color}m{line}\x1b[0m")
            } else {
                look.paint(color, &line)
            });
        }
        if let Some(session) = self.current() {
            lines.push(self.log_title(session, look, cols));
            let left = (body + 1).saturating_sub(lines.len());
            lines.extend(log_lines(&session.id, left, cols, 0).0);
        }
    }

    fn log_title(&self, session: &Session, look: &Look, cols: usize) -> String {
        let (mark, color) = session.mark();
        let title = format!(
            "── {mark} {} · {} · {} ",
            session.id,
            session.status(),
            session.cwd
        );
        let width = title.chars().count();
        look.paint(
            color,
            &fit(
                &format!("{title}{}", "─".repeat(cols.saturating_sub(width))),
                cols,
            ),
        )
    }
}

/// Runs in a process of its own: starting a command loads its config from its directory.
fn restart(id: &str) -> String {
    let output = Command::new(current_exe())
        .args(["cli", "restart", id])
        // Its output is on screen; waiting for `ready` would only delay the message.
        .env("FIRE_READY_TIMEOUT", "0")
        .stdin(Stdio::null())
        .output();
    match output {
        Ok(output) if output.status.success() => format!("{id} restarted"),
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            plain(Err(stderr
                .lines()
                .last()
                .unwrap_or("restart failed")
                .to_string()))
        }
        Err(err) => format!("can't restart {id}: {err}"),
    }
}

fn plain(result: Result<String, String>) -> String {
    let (Ok(message) | Err(message)) = result;
    message.trim_start_matches("[fire] ").to_string()
}

/// `height` lines of a session's output, wrapped to `cols`, ending `scroll` lines above its end;
/// and `scroll` itself, limited to where the output starts.
fn log_lines(id: &str, height: usize, cols: usize, scroll: usize) -> (Vec<String>, usize) {
    let lines = if scroll == 0 { height } else { LOG_LINES };
    let text = read_output(id, lines).map_or(String::new(), |(_, output)| output);
    window(&text, height, cols, scroll)
}

fn window(text: &str, height: usize, cols: usize, scroll: usize) -> (Vec<String>, usize) {
    let wrapped: Vec<String> = text
        .lines()
        .flat_map(|line| {
            // shortcut: counts characters, so lines of wide ones (CJK, emoji) are cut at the
            // edge; wrap by display width if someone needs to read those.
            let chars: Vec<char> = line.replace('\t', "    ").chars().collect();
            if chars.is_empty() {
                return vec![String::new()];
            }
            chars
                .chunks(cols.max(1))
                .map(|chunk| chunk.iter().collect())
                .collect()
        })
        .collect();
    let scroll = scroll.min(wrapped.len().saturating_sub(height));
    let end = wrapped.len() - scroll;
    (wrapped[end.saturating_sub(height)..end].to_vec(), scroll)
}

/// At most `cols` characters, with nothing that could move the cursor.
fn fit(text: &str, cols: usize) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(cols)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_from_terminal_bytes() {
        assert_eq!(
            parse_keys(b"\x1b[A\x1bOBj\rs\x1b"),
            [
                Key::Up,
                Key::Down,
                Key::Down,
                Key::Enter,
                Key::Char('s'),
                Key::Back
            ]
        );
        // Unknown sequences must not leak letters that are commands.
        assert!(parse_keys(b"\x1b[200~").is_empty());
        assert_eq!(parse_keys(b"\x03"), [Key::Quit]);
    }

    #[test]
    fn window_wraps_scrolls_and_stops_at_the_top() {
        let text = "one\nabcdef\nlast\n";
        let check = |height, cols, scroll, lines: &[&str], limited| {
            let (shown, scroll) = window(text, height, cols, scroll);
            assert_eq!(
                (shown.iter().map(String::as_str).collect::<Vec<_>>(), scroll),
                (lines.to_vec(), limited)
            );
        };
        check(2, 4, 0, &["ef", "last"], 0);
        check(2, 4, 1, &["abcd", "ef"], 1);
        // Limited, so the next step down from the top moves right away.
        check(2, 4, usize::MAX / 2, &["one", "abcd"], 2);
        check(10, 80, 3, &["one", "abcdef", "last"], 0);
    }
}
