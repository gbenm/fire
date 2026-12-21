//! TCP ports the programs of running sessions listen on, asked from the system's own tools:
//! `ss` on Linux, `lsof` on macOS (and on Linux without `ss`).

use std::{
    collections::HashMap,
    process::{Command, Stdio},
};

use super::Session;

/// Listening addresses (`127.0.0.1:8000`, `0.0.0.0:7998`, `[::]:3000`) by session id, sorted by
/// port. Best effort: without the tools, or for ports a container engine publishes (they belong
/// to its own daemon), there is just no entry.
pub(crate) fn by_session(sessions: &[Session]) -> HashMap<String, Vec<String>> {
    let programs: HashMap<u32, &str> = sessions
        .iter()
        .filter(|session| session.is_running())
        .filter_map(|session| Some((session.pid?, session.id.as_str())))
        .collect();
    if programs.is_empty() {
        return HashMap::new();
    }
    let listening = listening();
    if listening.is_empty() {
        return HashMap::new();
    }
    let parents = parse_parents(&run("ps", &["-axo", "pid=,ppid="]).unwrap_or_default());
    let mut ports: HashMap<String, Vec<String>> = HashMap::new();
    for (pid, address) in listening {
        if let Some(id) = owner(pid, &programs, &parents, process_session) {
            let addresses = ports.entry(id.to_string()).or_default();
            if !addresses.contains(&address) {
                addresses.push(address);
            }
        }
    }
    for addresses in ports.values_mut() {
        addresses.sort_by_key(|address| {
            let port = address
                .rsplit(':')
                .next()
                .and_then(|port| port.parse().ok());
            (port.unwrap_or(0u16), address.clone())
        });
    }
    ports
}

/// The session a process belongs to: its nearest ancestor that is a session's program, or else
/// the program leading its process session (for children whose parent already exited).
fn owner<'a>(
    pid: u32,
    programs: &HashMap<u32, &'a str>,
    parents: &HashMap<u32, u32>,
    process_session: impl Fn(u32) -> Option<u32>,
) -> Option<&'a str> {
    let mut current = pid;
    // Bounded: the snapshot isn't atomic, so reused pids could form a cycle.
    for _ in 0..64 {
        if let Some(id) = programs.get(&current) {
            return Some(id);
        }
        match parents.get(&current) {
            Some(parent) => current = *parent,
            None => break,
        }
    }
    programs.get(&process_session(pid)?).copied()
}

fn process_session(pid: u32) -> Option<u32> {
    u32::try_from(unsafe { libc::getsid(pid as libc::pid_t) }).ok()
}

fn listening() -> Vec<(u32, String)> {
    if cfg!(target_os = "linux") {
        if let Some(output) = run("ss", &["-H", "-ltnp"]) {
            return parse_ss(&output);
        }
    }
    run("lsof", &["-nP", "-iTCP", "-sTCP:LISTEN", "-Fptn"])
        .map(|output| parse_lsof(&output))
        .unwrap_or_default()
}

/// Its stdout whatever the exit code: `lsof` also fails when nothing listens.
fn run(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn parse_parents(output: &str) -> HashMap<u32, u32> {
    output
        .lines()
        .filter_map(|line| {
            let mut columns = line.split_whitespace();
            Some((columns.next()?.parse().ok()?, columns.next()?.parse().ok()?))
        })
        .collect()
}

/// `lsof -F` prints one field per line: `p<pid>`, then for each file `t<IPv4|IPv6>` and `n<address>`.
fn parse_lsof(output: &str) -> Vec<(u32, String)> {
    let mut found = Vec::new();
    let mut pid = None;
    let mut any = "0.0.0.0";
    for line in output.lines() {
        if let Some(value) = line.strip_prefix('p') {
            pid = value.parse().ok();
        } else if let Some(kind) = line.strip_prefix('t') {
            any = if kind == "IPv6" { "[::]" } else { "0.0.0.0" };
        } else if let (Some(address), Some(pid)) = (line.strip_prefix('n'), pid) {
            found.push((pid, explicit(address, any)));
        }
    }
    found
}

/// `LISTEN 0 128 127.0.0.1:8000 0.0.0.0:* users:(("node",pid=12,fd=3),("node",pid=13,fd=3))`
fn parse_ss(output: &str) -> Vec<(u32, String)> {
    let mut found = Vec::new();
    for line in output.lines() {
        let Some(address) = line.split_whitespace().nth(3) else {
            continue;
        };
        // `ss` writes `*` for an IPv6 socket that takes IPv4 too.
        let address = explicit(address, "[::]");
        for rest in line.split("pid=").skip(1) {
            let digits = rest.split(|ch: char| !ch.is_ascii_digit()).next();
            if let Some(pid) = digits.and_then(|digits| digits.parse().ok()) {
                found.push((pid, address.clone()));
            }
        }
    }
    found
}

fn explicit(address: &str, any: &str) -> String {
    match address.strip_prefix("*:") {
        Some(port) => format!("{any}:{port}"),
        None => address.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lsof_wildcards_say_their_ip_version() {
        let output = "p12\nf3\ntIPv4\nn127.0.0.1:8000\nf4\ntIPv4\nn*:7998\np13\nf5\ntIPv6\nn*:3000\nf6\ntIPv6\nn[::1]:3001\n";
        let expected = [
            (12, "127.0.0.1:8000"),
            (12, "0.0.0.0:7998"),
            (13, "[::]:3000"),
            (13, "[::1]:3001"),
        ];
        assert_eq!(
            parse_lsof(output),
            expected.map(|(pid, address)| (pid, address.to_string()))
        );
    }

    #[test]
    fn ss_lists_every_process_and_skips_unknown_ones() {
        let output = "LISTEN 0 128 127.0.0.1:8000 0.0.0.0:* users:((\"node\",pid=12,fd=3),(\"node\",pid=13,fd=3))\n\
                      LISTEN 0 128 *:3000 *:* users:((\"api\",pid=14,fd=3))\n\
                      LISTEN 0 128 0.0.0.0:22 0.0.0.0:*\n";
        let expected = [
            (12, "127.0.0.1:8000"),
            (13, "127.0.0.1:8000"),
            (14, "[::]:3000"),
        ];
        assert_eq!(
            parse_ss(output),
            expected.map(|(pid, address)| (pid, address.to_string()))
        );
    }

    #[test]
    fn owner_is_the_nearest_program_up_the_tree_or_the_session_leader() {
        let programs = HashMap::from([(10, "outer"), (20, "inner")]);
        let parents = HashMap::from([(30, 20), (20, 10), (40, 1), (50, 51), (51, 50)]);
        let session = |pid| Some(if pid == 40 { 10 } else { 1 });
        assert_eq!(owner(30, &programs, &parents, session), Some("inner"));
        assert_eq!(owner(10, &programs, &parents, session), Some("outer"));
        assert_eq!(owner(40, &programs, &parents, session), Some("outer"));
        assert_eq!(owner(50, &programs, &parents, session), None);
    }
}
