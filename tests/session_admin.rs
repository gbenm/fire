//! `fire cli ps` ports and marks, `fire cli prune` and the full-screen `fire cli ps -i`.

mod common;

use std::{fs, io::Write, process::Stdio, thread, time::Duration};

use common::{eventually, spawn_in_pty, wait_for_exit, wait_for_output, Project};

const CONFIG: &str = r#"
commands:
  echoer:
    exec: echo ready; while read line; do echo "got $line"; done
  web:
    exec: |
      perl -MIO::Socket::INET -e '$|=1; $s=IO::Socket::INET->new(Listen=>1, LocalAddr=>"127.0.0.1", LocalPort=>0); print "http://127.0.0.1:", $s->sockport, "\n"; sleep 30'
  ok:
    exec: echo fine
  broken:
    exec: echo oops; exit 3
"#;

/// Kills every session of the project on drop, so a failing test leaves nothing running.
struct Cleanup<'a>(&'a Project);

impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        for (id, _) in statuses(self.0) {
            let _ = self.0.cli(&["kill", &id, "KILL"]);
        }
    }
}

fn sessions(project: &Project) -> Vec<serde_json::Value> {
    serde_json::from_str(&project.cli(&["ps", "-a", "--json"]).1).expect("ps --json")
}

fn statuses(project: &Project) -> Vec<(String, String)> {
    let text = |value: &serde_json::Value| value.as_str().unwrap().to_string();
    sessions(project)
        .iter()
        .map(|session| (text(&session["id"]), text(&session["status"])))
        .collect()
}

fn wait_for_status(project: &Project, id: &str, status: &str) {
    let expected = (id.to_string(), status.to_string());
    eventually(
        || statuses(project).contains(&expected),
        || format!("{:?}", statuses(project)),
    );
}

fn start(project: &Project, command: &str) -> String {
    let output = project
        .fire(&["--bg", command])
        .stdin(Stdio::null())
        .output()
        .expect("run fire --bg");
    assert!(output.status.success(), "{output:?}");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[test]
fn ps_shows_the_address_a_session_listens_on() {
    let project = Project::new("ps-ports", CONFIG);
    let _cleanup = Cleanup(&project);
    let id = start(&project, "web");
    let logs = || project.cli(&["logs", &id]).1;
    // Not the command line fire logs, which has the address without a port.
    let printed = || {
        let logs = logs();
        let line = logs.lines().find(|line| line.starts_with("http://"));
        line.map(str::to_string)
    };
    eventually(|| printed().is_some(), logs);
    let line = printed().unwrap();
    let address = line.trim_start_matches("http://");
    let address = address.split('/').next().unwrap();

    let ps = project.cli(&["ps"]).1;
    assert!(ps.lines().next().unwrap().contains("PORTS"), "{ps}");
    assert!(ps.contains(&format!("  {address}  ")), "{ps}");
    let listed = sessions(&project);
    assert_eq!(listed[0]["ports"], serde_json::json!([address]));
}

#[test]
fn ps_marks_states_on_a_terminal_only() {
    let project = Project::new("ps-marks", CONFIG);
    let _cleanup = Cleanup(&project);
    let running = start(&project, "echoer");
    let ok = start(&project, "ok");
    let broken = start(&project, "broken");
    wait_for_status(&project, &ok, "exited");
    wait_for_status(&project, &broken, "exited");

    let mut colored = project.fire(&["cli", "ps", "-a"]);
    colored.env_remove("NO_COLOR");
    let (mut child, _master, terminal) = spawn_in_pty(colored);
    assert_eq!(wait_for_exit(&mut child), 0);
    wait_for_output(&terminal, &format!("\x1b[32m● {running}"));
    wait_for_output(&terminal, &format!("\x1b[2m○ {ok}"));
    wait_for_output(&terminal, &format!("\x1b[31m✗ {broken}"));

    let (mut child, _master, terminal) = spawn_in_pty(project.fire(&["cli", "ps", "-a"]));
    assert_eq!(wait_for_exit(&mut child), 0);
    wait_for_output(&terminal, &format!("● {running}"));
    assert!(!terminal.lock().unwrap().contains('\x1b'));

    // Scripts get plain columns; running ones come first although they are the oldest.
    let piped = project.cli(&["ps", "-a"]).1;
    assert!(
        piped.lines().nth(1).unwrap().starts_with(&running),
        "{piped}"
    );
    assert!(!piped.contains(['●', '\x1b']), "{piped}");
}

#[test]
fn prune_removes_only_ended_sessions() {
    let project = Project::new("prune", CONFIG);
    let _cleanup = Cleanup(&project);
    let running = start(&project, "echoer");
    let ok = start(&project, "ok");
    let broken = start(&project, "broken");
    wait_for_status(&project, &ok, "exited");
    wait_for_status(&project, &broken, "exited");
    // The supervisor of this one died but its program (this test) is alive: kept.
    let lost = common::sessions_root(&project).join("lost-1");
    fs::create_dir_all(&lost).unwrap();
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
    let record = serde_json::json!({
        "id": "lost-1", "command": ["lost"], "note": null, "cwd": "/", "started_at": now,
        "supervisor_pid": 999_999_999, "pid": std::process::id(), "exit_code": null, "ended_at": null,
    });
    fs::write(lost.join("session.json"), record.to_string()).unwrap();

    let (code, stdout, stderr) = project.cli(&["prune"]);
    assert_eq!(code, 0, "{stderr}");
    let mut removed: Vec<&str> = stdout.lines().collect();
    removed.sort();
    assert_eq!(removed, [broken.as_str(), ok.as_str()]);
    let mut left = statuses(&project);
    left.sort();
    assert_eq!(
        left,
        [
            (running, "running".to_string()),
            ("lost-1".to_string(), "lost".to_string())
        ]
    );
    fs::remove_dir_all(lost).unwrap();
}

#[test]
fn interactive_needs_a_terminal() {
    let project = Project::new("admin-no-tty", CONFIG);
    let (code, _, stderr) = project.cli(&["ps", "-i"]);
    assert_eq!(code, 1);
    assert!(stderr.contains("needs a terminal"), "{stderr}");
}

#[test]
fn interactive_moves_attaches_restarts_stops_and_prunes() {
    let project = Project::new("admin", CONFIG);
    let _cleanup = Cleanup(&project);
    let broken = start(&project, "broken");
    wait_for_status(&project, &broken, "exited");
    let echoer = start(&project, "echoer");

    let (mut child, mut master, terminal) = spawn_in_pty(project.fire(&["cli", "ps", "-i"]));
    let mut press = |keys: &[u8]| {
        terminal.lock().unwrap().clear();
        master.write_all(keys).unwrap();
    };
    // Starts on the running one, showing its output; the arrow moves to the next one.
    wait_for_output(&terminal, &format!("› ● {echoer}"));
    wait_for_output(&terminal, "ready");
    press(b"\x1b[B");
    wait_for_output(&terminal, &format!("› ✗ {broken}"));
    wait_for_output(&terminal, "oops");
    // Its output full screen, and back.
    press(b"\r");
    wait_for_output(&terminal, "q back");
    press(b"q");
    wait_for_output(&terminal, &format!("› ✗ {broken}"));

    // Attach, type to the program, and Ctrl+Z comes back to the list.
    press(b"\x1b[A");
    wait_for_output(&terminal, &format!("› ● {echoer}"));
    press(b"a");
    wait_for_output(&terminal, "Ctrl+Z goes back");
    wait_for_output(&terminal, "ready");
    press(b"ping\r");
    wait_for_output(&terminal, "got ping");
    press(b"\x1a");
    wait_for_output(&terminal, &format!("› ● {echoer}"));
    wait_for_status(&project, &echoer, "running");
    // Ctrl+Z in the list itself does nothing.
    press(b"\x1a");
    wait_for_output(&terminal, &format!("› ● {echoer}"));

    let pid = |id: &str| {
        let sessions = sessions(&project);
        let session = sessions.iter().find(|session| session["id"] == id);
        session.unwrap()["pid"].clone()
    };
    let before = pid(&echoer);
    press(b"r");
    wait_for_output(&terminal, &format!("Restart {echoer}? y/n"));
    press(b"y");
    wait_for_output(&terminal, &format!("{echoer} restarted"));
    wait_for_status(&project, &echoer, "running");
    eventually(
        || pid(&echoer).is_u64() && pid(&echoer) != before,
        || format!("{:?}", pid(&echoer)),
    );

    // Anything but `y` cancels.
    press(b"s");
    wait_for_output(&terminal, &format!("Stop {echoer}? y/n"));
    press(b"n");
    wait_for_output(&terminal, "cancelled");
    thread::sleep(Duration::from_millis(200));
    wait_for_status(&project, &echoer, "running");
    press(b"s");
    wait_for_output(&terminal, "y/n");
    press(b"y");
    wait_for_output(&terminal, &format!("{echoer} stopped"));
    wait_for_status(&project, &echoer, "stopped");

    press(b"p");
    wait_for_output(&terminal, "Remove 2 ended sessions? y/n");
    press(b"y");
    wait_for_output(&terminal, "No sessions.");
    assert!(statuses(&project).is_empty());

    press(b"q");
    assert_eq!(wait_for_exit(&mut child), 0);
    wait_for_output(&terminal, "\x1b[?1049l");
}
