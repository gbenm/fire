//! Waiting on a session and reading only what is new: shared by `fire cli wait`, `fire cli logs
//! --since`, `fire cli send --wait`, `fire --bg` (the `ready` pattern) and the MCP tools, so no
//! caller has to poll with sleep loops.
//!
//! Positions are byte offsets into the session's log (`next_offset`): pass one back as `since`
//! to get only the output written after it. A session that was started again has a new, shorter
//! log, so an offset past its end starts over from the beginning.

use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::PathBuf,
    process, thread,
    time::{Duration, Instant},
};

use regex::Regex;
use serde::Serialize;

use super::{clean, fail, load, session_dir, Session, OUTPUT_LOG};

const POLL: Duration = Duration::from_millis(50);
/// Most new output one read returns; the newest part is kept.
const MAX_BYTES: u64 = 256 * 1024;
/// Exit code for "still running when the timeout ran out", as `timeout(1)` uses.
pub(crate) const TIMEOUT_EXIT: i32 = 124;

/// What to wait for. Nothing set: read what is there and return right away. The wait also ends
/// when the session ends (or its supervisor dies), whatever was asked.
#[derive(Debug, Default)]
pub(crate) struct Until {
    /// A regex that must appear in the output read (from `since` on).
    pub(crate) pattern: Option<Regex>,
    /// A regex that means it failed (e.g. `rollback|failed`): ends the wait early, as `failed`.
    pub(crate) fail: Option<Regex>,
    /// Until the program exits.
    pub(crate) exit: bool,
    /// Until no new output arrived for this long.
    pub(crate) idle: Option<Duration>,
}

impl Until {
    fn waits(&self) -> bool {
        self.pattern.is_some() || self.exit || self.idle.is_some()
    }
}

/// Why a read returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, rmcp::schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(rename_all = "snake_case")]
pub(crate) enum Reason {
    /// Nothing to wait for: the output as it is.
    Read,
    /// The pattern appeared.
    Matched,
    /// The failure pattern appeared (the program may still be running).
    Failed,
    /// The program ended (on its own or stopped).
    Exited,
    /// No new output for the idle time.
    Idle,
    /// Still running when the timeout ran out.
    Timeout,
    /// Its supervisor died without recording an exit.
    Lost,
}

#[derive(Debug)]
pub(crate) struct Waited {
    pub(crate) session: Session,
    /// Output from `since` to `next_offset` as plain text (escape sequences stripped).
    pub(crate) output: String,
    /// More than [`MAX_BYTES`] were new: `output` holds the newest part.
    pub(crate) truncated: bool,
    pub(crate) next_offset: u64,
    pub(crate) reason: Reason,
}

pub(crate) fn parse_pattern(pattern: &str) -> Result<Regex, String> {
    Regex::new(pattern).map_err(|err| format!("invalid regex `{pattern}`: {err}"))
}

/// The log new output is appended to (stdout only, for sessions in the old pipe layout).
pub(crate) fn log_path(session: &Session) -> PathBuf {
    let dir = session_dir(&session.id);
    if session.protocol() == 0 {
        dir.join("stdout.log")
    } else {
        dir.join(OUTPUT_LOG)
    }
}

fn file_len(path: &PathBuf) -> u64 {
    std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

/// Current end of the session's log: where "from now on" starts.
pub(crate) fn log_end(id: &str) -> Option<u64> {
    load(id).map(|session| file_len(&log_path(&session)))
}

fn read_clean(path: &PathBuf, since: u64, end: u64) -> (String, bool) {
    let start = since.max(end.saturating_sub(MAX_BYTES));
    let Ok(mut file) = File::open(path) else {
        return (String::new(), false);
    };
    let mut bytes = Vec::new();
    if file.seek(SeekFrom::Start(start)).is_ok() {
        let _ = file.take(end - start).read_to_end(&mut bytes);
    }
    (
        clean::clean(&String::from_utf8_lossy(&bytes)),
        start > since,
    )
}

/// Reads session `id` from `since` until `until` is met, the session ends, or `timeout` runs out.
pub(crate) fn wait(
    id: &str,
    since: u64,
    until: &Until,
    timeout: Duration,
) -> Result<Waited, String> {
    let started = Instant::now();
    let mut last_end = None;
    let mut last_change = started;
    let mut text = (String::new(), false);
    loop {
        // Read the record before the log: whatever the program wrote before it was marked as
        // ended is in the log by then.
        let session = load(id).ok_or_else(|| format!("No session `{id}`. See: fire cli ps"))?;
        let path = log_path(&session);
        let end = file_len(&path);
        let since = if since > end { 0 } else { since };
        if last_end != Some(end) {
            if last_end.is_some() {
                last_change = Instant::now();
            }
            last_end = Some(end);
            text = read_clean(&path, since, end);
        }
        let reason = if until
            .fail
            .as_ref()
            .is_some_and(|fail| matches_program_output(fail, &text.0))
        {
            Reason::Failed
        } else if until
            .pattern
            .as_ref()
            .is_some_and(|pattern| matches_program_output(pattern, &text.0))
        {
            Reason::Matched
        } else if session.ended_at.is_some() {
            Reason::Exited
        } else if session.status() == "lost" {
            Reason::Lost
        } else if !until.waits() {
            Reason::Read
        } else if until.idle.is_some_and(|idle| last_change.elapsed() >= idle) {
            Reason::Idle
        } else if started.elapsed() >= timeout {
            Reason::Timeout
        } else {
            thread::sleep(POLL);
            continue;
        };
        let (output, truncated) = text;
        return Ok(Waited {
            session,
            output,
            truncated,
            next_offset: end,
            reason,
        });
    }
}

/// Whether `pattern` appears in what the program printed: fire's own lines (`[fire] cmd ...`,
/// which repeat the command and so its expected output) don't count.
fn matches_program_output(pattern: &Regex, text: &str) -> bool {
    text.lines()
        .filter(|line| !line.starts_with("[fire] "))
        .any(|line| pattern.is_match(line))
}

/// The last `lines` lines of `text`.
pub(crate) fn last_lines(text: &str, lines: usize) -> String {
    let all: Vec<&str> = text.lines().collect();
    let mut out = all[all.len().saturating_sub(lines)..].join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

// ---------------------------------------------------------------- CLI

/// Flags shared by `fire cli wait` and `fire cli send`.
#[derive(Debug, Default)]
pub(crate) struct WaitFlags {
    pub(crate) pattern: Option<Regex>,
    pub(crate) fail: Option<Regex>,
    pub(crate) idle: Option<Duration>,
    pub(crate) timeout: Option<Duration>,
    pub(crate) since: Option<u64>,
}

fn seconds(value: Option<&String>, flag: &str) -> Duration {
    value
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map(Duration::from_secs_f64)
        .unwrap_or_else(|| fail(&format!("{flag} takes a number of seconds")))
}

/// Takes the wait flags out of `args`; returns the flags and the remaining words.
pub(crate) fn parse_flags(args: &[String]) -> (WaitFlags, Vec<String>) {
    let mut flags = WaitFlags::default();
    let mut rest = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let value = args.get(index + 1);
        match arg.as_str() {
            "--for" | "--wait-for" => {
                let pattern = value.unwrap_or_else(|| fail(&format!("{arg} takes a regex")));
                flags.pattern = Some(parse_pattern(pattern).unwrap_or_else(|err| fail(&err)));
            }
            "--fail" => {
                let pattern = value.unwrap_or_else(|| fail("--fail takes a regex"));
                flags.fail = Some(parse_pattern(pattern).unwrap_or_else(|err| fail(&err)));
            }
            "--idle" => {
                let ms = value
                    .and_then(|value| value.parse::<u64>().ok())
                    .unwrap_or_else(|| fail("--idle takes milliseconds"));
                flags.idle = Some(Duration::from_millis(ms));
            }
            "--timeout" => flags.timeout = Some(seconds(value, "--timeout")),
            "--since" => {
                flags.since = Some(
                    value
                        .and_then(|value| value.parse().ok())
                        .unwrap_or_else(|| fail("--since takes an offset (from `next: --since`)")),
                )
            }
            _ => {
                rest.push(arg.clone());
                index += 1;
                continue;
            }
        }
        index += 2;
    }
    (flags, rest)
}

const WAIT_USAGE: &str =
    "Usage: fire cli wait [--for REGEX] [--fail REGEX] [--idle MS] [--timeout SECS] [--since OFFSET] <id> [lines]";

/// `fire cli wait`: blocks until the program exits, or with `--for` until the regex appears in
/// its output (checked from `--since`, else from the start of its log). Prints the output (only
/// what is new with `--since`, else the last `lines` lines) and exits 0 on a match, 1 when the
/// `--fail` regex appears, with the program's code when it ended, or 124 when the timeout ran out
/// (it keeps running).
pub(crate) fn wait_cli(args: &[String]) -> ! {
    let (flags, rest) = parse_flags(args);
    let (id, lines) = match &rest[..] {
        [id] => (id, 100),
        [id, lines] => (
            id,
            lines
                .parse()
                .unwrap_or_else(|_| fail("lines must be a number")),
        ),
        _ => fail(WAIT_USAGE),
    };
    let until = Until {
        exit: flags.pattern.is_none() && flags.idle.is_none(),
        pattern: flags.pattern,
        fail: flags.fail,
        idle: flags.idle,
    };
    let waited = wait(
        id,
        flags.since.unwrap_or(0),
        &until,
        flags.timeout.unwrap_or(Duration::MAX),
    )
    .unwrap_or_else(|err| fail(&err));
    print!(
        "{}",
        if flags.since.is_some() {
            waited.output.clone()
        } else {
            last_lines(&waited.output, lines)
        }
    );
    process::exit(report(id, &waited, until.pattern.is_some()))
}

/// Prints how a wait ended, and where to continue from; returns the exit code for it.
pub(crate) fn report(id: &str, waited: &Waited, had_pattern: bool) -> i32 {
    let code = match waited.reason {
        Reason::Matched => {
            eprintln!("[fire] {id}: pattern found");
            0
        }
        Reason::Failed => {
            eprintln!("[fire] {id}: failure pattern found");
            1
        }
        Reason::Read | Reason::Idle => 0,
        Reason::Exited => {
            let code = waited.session.exit_code.unwrap_or(1);
            if had_pattern {
                eprintln!("[fire] {id} exited with code {code} before the pattern appeared");
                if code == 0 {
                    1
                } else {
                    code
                }
            } else {
                eprintln!("[fire] {id} exited with code {code}");
                code
            }
        }
        Reason::Timeout => {
            eprintln!("[fire] {id} is still running (timeout); it keeps running");
            TIMEOUT_EXIT
        }
        Reason::Lost => {
            eprintln!("[fire] lost track of {id}: its supervisor died");
            1
        }
    };
    if waited.truncated {
        eprintln!(
            "[fire] output truncated to its last {} KiB",
            MAX_BYTES / 1024
        );
    }
    eprintln!("[fire] next: --since {}", waited.next_offset);
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fire_lines_never_match() {
        let pattern = parse_pattern("listening on").unwrap();
        assert!(!matches_program_output(
            &pattern,
            "[fire] cmd      sh -c 'echo listening on'\nbooting\n"
        ));
        assert!(matches_program_output(
            &pattern,
            "booting\nlistening on 80\n"
        ));
    }

    #[test]
    fn last_lines_keeps_the_end() {
        assert_eq!(last_lines("a\nb\nc\n", 2), "b\nc\n");
        assert_eq!(last_lines("", 2), "");
    }

    #[test]
    fn flags_are_taken_out_and_words_kept() {
        let args: Vec<String> = [
            "--for",
            "ready|up",
            "abc",
            "--timeout",
            "1.5",
            "--since",
            "7",
        ]
        .map(String::from)
        .to_vec();
        let (flags, rest) = parse_flags(&args);
        assert!(flags.pattern.unwrap().is_match("is up"));
        assert_eq!(flags.timeout, Some(Duration::from_millis(1500)));
        assert_eq!(flags.since, Some(7));
        assert_eq!(rest, ["abc"]);
    }
}
