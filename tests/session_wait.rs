//! Waiting on sessions without sleep loops (`fire cli wait`, `logs --since`, `send --wait`) and
//! the `ready` pattern that makes a detached start return once the program is up.

mod common;

use std::{
    process::Stdio,
    time::{Duration, Instant},
};

use common::Project;

const CONFIG: &str = r#"
commands:
  srv:
    long_running: true
    ready: "listening on \\d+"
    exec: sh -c 'echo booting; sleep 1; echo "listening on 3000"; while read l; do echo "got:$l"; echo "db=#"; done'
  crash:
    long_running: true
    ready: "listening on"
    exec: sh -c 'echo boom; exit 4'
  deploy:
    exec: sh -c 'echo step1; sleep 1; echo step2; exit 3'
  rollout:
    long_running: true
    ready: "stack deployed"
    fail: "rollback"
    exec: sh -c 'echo "v=$VERSION"; echo "rollback started"; sleep 30'
  bad:
    exec: sleep 1
    ready: "unclosed("
    fail: "nope("
"#;

/// Runs `fire <args>` without a terminal; returns (exit code, stdout, stderr).
fn run(project: &Project, args: &[&str]) -> (i32, String, String) {
    let output = project
        .fire(args)
        .stdin(Stdio::null())
        .output()
        .expect("run fire");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).replace('\r', ""),
        String::from_utf8_lossy(&output.stderr).replace('\r', ""),
    )
}

fn next_offset(stderr: &str) -> String {
    stderr
        .lines()
        .find_map(|line| line.strip_prefix("[fire] next: --since "))
        .unwrap_or_else(|| panic!("no next offset in {stderr}"))
        .to_string()
}

#[test]
fn detached_start_returns_once_ready_and_wait_and_send_read_only_what_is_new() {
    let mut project = Project::new("session-wait-ready", CONFIG);

    // Long-running without a terminal: detached, and it only returns once `ready` matched,
    // never on fire's own `[fire] cmd ...` line (which repeats the expected text).
    let started = Instant::now();
    let (code, stdout, stderr) = run(&project, &["srv"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(started.elapsed() >= Duration::from_millis(900), "{stderr}");
    assert!(stderr.contains("is ready"), "{stderr}");
    let id = stdout.trim().to_string();
    project.session = Some(id.clone());
    let (_, logs, _) = project.cli(&["logs", &id]);
    assert!(logs.contains("listening on 3000"), "{logs}");

    // The pattern is already in the output: returns right away.
    let (code, out, err) = project.cli(&["wait", "--for", "listening", "--timeout", "5", &id]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("listening on 3000"), "{out}");
    let offset = next_offset(&err);

    // Nothing new since then.
    let (_, out, _) = project.cli(&["logs", "--since", &offset, &id]);
    assert!(out.is_empty(), "{out:?}");

    // A REPL-like exchange: the reply up to the prompt.
    let (code, out, err) = project.cli(&["send", "--wait-for", "db=#", &id, "select 1"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("got:select 1"), "{out}");
    assert!(!out.contains("booting"), "only the reply: {out}");

    // Without a pattern, the reply ends once the output is quiet.
    let (code, out, _) = project.cli(&["send", "--wait", &id, "hola"]);
    assert_eq!(code, 0);
    assert!(out.contains("got:hola"), "{out}");

    // Still running when the timeout runs out: 124, and it keeps running.
    let (code, _, err) = project.cli(&["wait", "--timeout", "0.3", &id]);
    assert_eq!(code, 124, "{err}");
    let (_, ps, _) = project.cli(&["ps"]);
    assert!(ps.contains(&id), "{ps}");

    // Already running: reused, not waited for again.
    let started = Instant::now();
    let (code, stdout, _) = run(&project, &["srv"]);
    assert_eq!(code, 0);
    assert_eq!(stdout.trim(), id);
    assert!(started.elapsed() < Duration::from_millis(900));
}

#[test]
fn a_program_that_ends_before_it_is_ready_reports_its_exit_code() {
    let project = Project::new("session-wait-crash", CONFIG);
    let (code, _, stderr) = run(&project, &["--bg", "crash"]);
    assert_eq!(code, 4, "{stderr}");
    assert!(stderr.contains("boom"), "{stderr}");
    assert!(stderr.contains("ended before it was ready"), "{stderr}");
}

#[test]
fn ready_timeout_can_be_disabled() {
    let mut project = Project::new("session-wait-no-ready", CONFIG);
    let started = Instant::now();
    let output = project
        .fire(&["srv"])
        .env("FIRE_READY_TIMEOUT", "0")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(started.elapsed() < Duration::from_millis(900));
    project.session = Some(String::from_utf8_lossy(&output.stdout).trim().to_string());
}

#[test]
fn wait_blocks_until_a_finite_session_exits_with_its_code() {
    let project = Project::new("session-wait-exit", CONFIG);
    let (code, stdout, stderr) = run(&project, &["--bg", "deploy"]);
    assert_eq!(code, 0, "{stderr}");
    let id = stdout.trim().to_string();

    let (code, out, err) = project.cli(&["wait", &id]);
    assert_eq!(code, 3, "{err}");
    assert!(out.contains("step1") && out.contains("step2"), "{out}");
    assert!(err.contains("exited with code 3"), "{err}");

    // Waiting for a pattern that never came: the program's failure, not a match.
    let (code, _, err) = project.cli(&["wait", "--for", "never", &id]);
    assert_eq!(code, 3, "{err}");
    assert!(err.contains("before the pattern appeared"), "{err}");
}

#[test]
fn check_rejects_an_invalid_ready_pattern() {
    let project = Project::new("session-wait-check", CONFIG);
    let (code, out, err) = project.cli(&["check"]);
    assert_ne!(code, 0);
    let all = format!("{out}{err}");
    assert!(all.contains("invalid `ready` pattern"), "{all}");
    assert!(all.contains("invalid `fail` pattern"), "{all}");
    assert!(!all.contains("Unknown configuration key `ready`"), "{all}");
}

#[test]
fn restart_reuses_the_id_and_waits_for_ready_again() {
    let mut project = Project::new("session-restart", CONFIG);
    let (code, stdout, stderr) = run(&project, &["--bg", "-m", "first", "srv"]);
    assert_eq!(code, 0, "{stderr}");
    let id = stdout.trim().to_string();
    project.session = Some(id.clone());
    project.cli(&["send", "--wait-for", "db=#", &id, "before"]);

    // Running: stopped, started again under the same id, and returns once ready.
    let started = Instant::now();
    let (code, out, err) = project.cli(&["restart", "-m", "second", &id]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out.trim(), id);
    assert!(err.contains("is ready"), "{err}");
    assert!(started.elapsed() >= Duration::from_millis(900), "{err}");
    let (_, logs, _) = project.cli(&["logs", &id]);
    assert!(!logs.contains("got:before"), "a new run: {logs}");

    // ps --json: the same fields as MCP list_sessions, note replaced.
    let (code, json, _) = project.cli(&["ps", "--json"]);
    assert_eq!(code, 0);
    let sessions: serde_json::Value = serde_json::from_str(&json).expect("ps --json is JSON");
    let session = sessions
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == id.as_str())
        .unwrap_or_else(|| panic!("{json}"));
    assert_eq!(session["status"], "running");
    assert_eq!(session["note"], "second");
    assert_eq!(session["command"], serde_json::json!(["srv"]));

    // Stopped: started again, keeping its note.
    project.cli(&["kill", &id]);
    let (code, out, err) = project.cli(&["restart", &id]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out.trim(), id);
    let (_, json, _) = project.cli(&["ps", "--json"]);
    assert!(json.contains("\"second\""), "{json}");

    let (code, _, err) = project.cli(&["restart", "nope-1234"]);
    assert_ne!(code, 0);
    assert!(err.contains("No session"), "{err}");
}

#[test]
fn the_fail_pattern_ends_waits_early_with_a_failure() {
    let mut project = Project::new("session-wait-fail", CONFIG);
    let started = Instant::now();
    let output = project
        .fire(&["--bg", "rollout"])
        .env("VERSION", "9.9")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).replace('\r', "");
    let id = String::from_utf8_lossy(&output.stdout).trim().to_string();
    project.session = Some(id.clone());
    // Not the 30 s it keeps running for, nor the 60 s `ready` timeout.
    assert!(started.elapsed() < Duration::from_secs(10), "{stderr}");
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("rollback started"), "{stderr}");
    assert!(stderr.contains("`fail` pattern"), "{stderr}");
    // The environment reaches the detached program.
    let (_, logs, _) = project.cli(&["logs", &id]);
    assert!(logs.contains("v=9.9"), "{logs}");

    let (code, _, err) = project.cli(&[
        "wait",
        "--for",
        "never",
        "--fail",
        "rollback",
        "--timeout",
        "5",
        &id,
    ]);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("failure pattern found"), "{err}");
}
