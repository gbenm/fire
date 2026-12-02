//! End-to-end test for `.env` loading: the real binary reads a `.env` written with Compose
//! syntax (quotes, escapes, inline comments, `$VAR` references, literal single quotes,
//! multi-line values) and the command sees the parsed values.

#![cfg(unix)]

mod common;

use common::*;
use std::{fs, process::Stdio};

#[test]
fn dotenv_follows_compose_syntax() {
    let project = Project::new(
        "env-file",
        "commands:\n  show: printf '%s|' \"$DOMAIN\" \"$LITERAL\" \"$INLINE\" \"$MULTI\" \"$ESCAPED\"\n",
    );
    fs::write(
        project.dir.join(".env"),
        "HOST=example.com\n\
         DOMAIN=$HOST/app\n\
         LITERAL='$HOST stays'\n\
         INLINE=value # comment\n\
         MULTI=\"a\nb\"\n\
         ESCAPED=\"\\$HOST\"\n",
    )
    .unwrap();

    let output = project
        .fire(&["show"])
        .env_remove("HOST")
        .stdin(Stdio::null())
        .output()
        .expect("run fire");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(stdout, "example.com/app|$HOST stays|value|a\nb|$HOST|");
}
