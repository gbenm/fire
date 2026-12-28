//! `projects`: a directory that lists independent projects. Registering it once makes each
//! project's commands run exactly as from the project's own directory, from anywhere.

mod common;

use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
};

use common::Project;

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

/// `ws/`: a workspace with `api/` (no namespace: takes `ws`), `web/` (its own namespace) and a
/// `missing/` project that isn't there. Returns the canonical paths of ws, api and web.
fn workspace(project: &Project) -> (PathBuf, PathBuf, PathBuf) {
    let ws = project.dir.join("ws");
    write(
        &ws.join("fire.yml"),
        "namespace: ws\nprojects:\n  - api/\n  - ./web\n  - missing/\ncommands:\n  here: pwd\n",
    );
    write(&ws.join(".env"), "PARENT=parent\nWHO=parent\n");
    write(
        &ws.join("api/api.fire.yml"),
        r#"commands:
  where: pwd
  env: echo "parent=${PARENT:-unset} who=$WHO"
  script: ./scripts/hello.sh
  scripts:
    dir: scripts
    exec: pwd
"#,
    );
    write(&ws.join("api/.env"), "WHO=api\n");
    write(
        &ws.join("api/scripts/hello.sh"),
        "#!/bin/sh\necho hello from api\n",
    );
    let script = ws.join("api/scripts/hello.sh");
    let mut permissions = fs::metadata(&script).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
    fs::set_permissions(&script, permissions).unwrap();
    // `include` inside a project is relative to it, and runs there too.
    write(
        &ws.join("web/fire.yml"),
        "namespace: web\ninclude:\n  - tools/\ncommands:\n  where: pwd\n",
    );
    write(
        &ws.join("web/tools/tools.fire.yml"),
        "commands:\n  where: pwd\n",
    );
    let canonical = |path: PathBuf| path.canonicalize().unwrap();
    (
        canonical(ws.clone()),
        canonical(ws.join("api")),
        canonical(ws.join("web")),
    )
}

fn run(project: &Project, cwd: &Path, args: &[&str]) -> (i32, String, String) {
    let output = project
        .fire(args)
        .current_dir(cwd)
        .env("FIRE_LOG_COMMANDS", "false")
        .stdin(Stdio::null())
        .output()
        .expect("run fire");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

fn stdout(project: &Project, cwd: &Path, args: &[&str]) -> String {
    let (code, stdout, stderr) = run(project, cwd, args);
    assert_eq!(code, 0, "fire {args:?} from {}: {stderr}", cwd.display());
    // Missing projects are skipped without a word.
    assert!(!stderr.contains("missing"), "{stderr}");
    stdout.trim().to_string()
}

#[test]
fn project_commands_run_in_their_own_directory_from_anywhere() {
    let project = Project::new("projects-run", "commands:\n  local: echo local\n");
    let (ws, api, web) = workspace(&project);
    let (code, _, stderr) = project.cli(&["global", "add", ws.to_str().unwrap()]);
    assert_eq!(code, 0, "{stderr}");

    let elsewhere = project.dir.canonicalize().unwrap();
    for cwd in [&elsewhere, &ws, &api, &web] {
        assert_eq!(
            stdout(&project, cwd, &["ws", "api", "where"]),
            api.display().to_string()
        );
        assert_eq!(
            stdout(&project, cwd, &["ws", "api", "scripts"]),
            api.join("scripts").display().to_string()
        );
        assert_eq!(
            stdout(&project, cwd, &["ws", "api", "script"]),
            "hello from api"
        );
        // Only the project's `.env`, not its parent's.
        assert_eq!(
            stdout(&project, cwd, &["ws", "api", "env"]),
            "parent=unset who=api"
        );
        // Its own namespace, and its own include, relative to it and run in it.
        assert_eq!(
            stdout(&project, cwd, &["web", "where"]),
            web.display().to_string()
        );
        assert_eq!(
            stdout(&project, cwd, &["web", "tools", "where"]),
            web.display().to_string()
        );
        // The parent's own commands still run in the parent.
        assert_eq!(
            stdout(&project, cwd, &["ws", "here"]),
            ws.display().to_string()
        );
    }

    // Help and completion see them.
    let (code, help, stderr) = run(&project, &elsewhere, &["ws", "api", ":h"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(help.contains("where"), "{help}");
    let complete = stdout(
        &project,
        &elsewhere,
        &["__complete", "fire", "ws", "api", ""],
    );
    assert!(
        complete.lines().any(|line| line.starts_with("where")),
        "{complete}"
    );
    let complete = stdout(&project, &elsewhere, &["__complete", "fire", ""]);
    assert!(
        complete.lines().any(|line| line.starts_with("web")),
        "{complete}"
    );

    // `fire cli global list` names the project files under their namespaces.
    let (_, list, _) = project.cli(&["global", "list"]);
    let ws_row = list.lines().find(|line| line.starts_with("ws ")).unwrap();
    assert!(ws_row.contains("api/api.fire.yml"), "{list}");
    let web_row = list.lines().find(|line| line.starts_with("web ")).unwrap();
    assert!(web_row.contains("web/fire.yml"), "{list}");
}

#[test]
fn a_project_also_registered_or_local_is_not_a_duplicate() {
    let project = Project::new("projects-dedupe", "commands:\n  local: echo local\n");
    let (ws, api, web) = workspace(&project);
    // The same project through a link: another path to the same files.
    std::os::unix::fs::symlink(&web, ws.join("linked")).unwrap();
    write(
        &ws.join("fire.yml"),
        "namespace: ws\nprojects:\n  - api/\n  - web/\n  - linked/\ncommands:\n  here: pwd\n",
    );
    for dir in [&ws, &web] {
        let (code, _, stderr) = project.cli(&["global", "add", dir.to_str().unwrap()]);
        assert_eq!(code, 0, "{stderr}");
    }
    // `web` is registered and reached twice through `ws`; from `web` it is local too.
    let elsewhere = project.dir.canonicalize().unwrap();
    for cwd in [&elsewhere, &ws, &web, &api] {
        assert_eq!(
            stdout(&project, cwd, &["web", "where"]),
            web.display().to_string()
        );
    }
    // From `api` (no namespace of its own), its local name and the workspace one both work.
    assert_eq!(
        stdout(&project, &api, &["ws", "api", "where"]),
        api.display().to_string()
    );
    assert_eq!(
        stdout(&project, &api, &["api", "where"]),
        api.display().to_string()
    );
    let (code, check, stderr) = run(&project, &web, &["cli", "check", "--global"]);
    assert!(
        !check.contains("Duplicate") && !stderr.contains("Duplicate"),
        "{check}{stderr}"
    );
    assert_eq!(code, 0, "{check}{stderr}");
}

#[test]
fn include_still_runs_in_the_including_directory() {
    let project = Project::new(
        "projects-include",
        "include:\n  - sub/\ncommands:\n  here: pwd\n",
    );
    write(
        &project.dir.join("sub/sub.fire.yml"),
        "commands:\n  there: pwd\n",
    );
    let root = project.dir.canonicalize().unwrap();
    let name = root.file_name().unwrap().to_str().unwrap().to_string();
    assert_eq!(
        stdout(&project, &root, &[&name, "sub", "there"]),
        root.display().to_string()
    );
}

#[test]
fn check_warns_about_missing_projects_and_rejects_invalid_paths() {
    let project = Project::new("projects-check", "commands:\n  local: echo local\n");
    let (ws, _, _) = workspace(&project);
    // A project file is checked like any other.
    write(
        &ws.join("web/broken.fire.yml"),
        "commands:\n  bad:\n    exec: 1\n    nope: true\n",
    );
    let (code, out, err) = run(&project, &ws, &["cli", "check"]);
    let report = format!("{out}{err}");
    assert!(
        report.contains("Project directory `missing/` does not exist"),
        "{report}"
    );
    assert!(report.contains("broken.fire.yml"), "{report}");
    assert_eq!(code, 1, "{report}");

    fs::remove_file(ws.join("web/broken.fire.yml")).unwrap();
    let (code, out, err) = run(&project, &ws, &["cli", "check"]);
    let report = format!("{out}{err}");
    assert!(report.contains("warning"), "{report}");
    assert_eq!(code, 0, "only a warning: {report}");
    let (code, _, _) = run(&project, &ws, &["cli", "check", "--strict"]);
    assert_eq!(code, 1);

    write(
        &ws.join("fire.yml"),
        "namespace: ws\nprojects:\n  - ../outside\n",
    );
    let (code, out, err) = run(&project, &ws, &["cli", "check"]);
    let report = format!("{out}{err}");
    assert!(
        report.contains("Invalid projects path `../outside`"),
        "{report}"
    );
    assert_eq!(code, 1, "{report}");
}
