# Sessions

Fire runs commands inside **sessions**: the program runs on a pseudo-terminal (pty) under a small
supervisor, so it behaves exactly as in your terminal (colors, progress bars, prompts, password
input, full-screen TUIs), but it doesn't belong to your terminal. You can detach from it, close the
terminal, and pick it up again from any other terminal, project or agent.

Anyone on the machine under the same user (you, or an agent in another project) can see a session,
read its output, type into it, send it signals, attach to it, or stop it. Before restarting a dev
server, an agent can check what is already running, why it was started, and what it is printing.

## Every `fire <command>` in a terminal
When stdin and stdout are a terminal, `fire api dev` starts a session and attaches to it right
away. It looks like running the command directly: same output, Ctrl+C stops it, prompts work, and
fire exits with the command's exit code. The difference is that your shell's job control now
detaches it instead of freezing it:

- **Ctrl+Z** detaches. Your shell shows the job as suspended (`[1]+ Stopped fire api dev`), but
  only the viewer stopped: the program keeps running.
- **`fg`** reattaches: you see what it printed in the meantime, and full-screen programs redraw.
- **`bg`** does nothing useful (the viewer has nothing to do in the background) and the viewer stops
  again; the program is unaffected either way.
- **Closing the terminal** (even with the job suspended) only ends the viewer; the program survives.
- **From anywhere else:** `fire cli fg <id>` attaches to the same session (`fire cli ps` lists ids).

When the command finishes while you're attached, its session is removed right away, so
`fire cli ps` only shows what is still running or what finished while detached.

If the same command (same arguments) is already running from the same directory, `fire <command>`
attaches to that session instead of starting a second copy (pass `--new` to start another). A
session started by an older fire that can't be attached (see [Upgrading fire](#upgrading-fire)):
fire prints its id, its recent output and how to stop it (`fire cli kill <id>`), and exits 1
without starting anything.

Trade-off: the program itself can't receive Ctrl+Z from the keyboard anymore (e.g. to suspend vim
inside a session). Send it explicitly with `fire cli kill <id> TSTP` and resume with `CONT`.

Sessions are skipped, and the command runs directly as before, when:
- stdin or stdout isn't a terminal (`fire x | grep`, scripts, CI, agents' shells), unless the
  command is marked `long_running` (see below);
- the command or its file sets `session: false`;
- you pass `--fg` (`fire --fg x`) or set `FIRE_SESSIONS=off`, or it is a dry run (`--dry-run`,
  `FIRE_DRY_RUN=true`);
- fire is already running inside a session (`FIRE_SESSION` is set), so commands never nest;
- the command was started in the background with `&`.

The session's note defaults to the command's description; pass `-m "note"` (`fire -m "why" x`)
or set `FIRE_SESSION_NOTE` to override it, and `--new` to start a separate session instead of
reusing an ended one.

```yaml
commands:
  repl:
    session: false          # misbehaves under the supervisor? run it directly
    exec: ./scripts/repl.sh
```

## Long-running commands without a terminal
Agents' shells usually aren't terminals. Without a marker, an agent that runs `fire web start` in
its shell blocks until it times out. Mark servers, watchers and workers with `long_running: true`:

```yaml
commands:
  web:
    long_running: true
    exec: npm run dev
```

Without a terminal, `fire web` then starts a **detached** session, prints its id on stdout plus how
to read its output, and exits 0 right away. If a running session with the same command and
directory already exists, it reports that one instead of starting a duplicate (and updates its note
when `-m` or `FIRE_SESSION_NOTE` is given). With a terminal the
flag changes nothing (sessions are already on); it also tells agents, through the MCP server's
command list, to use `start_session`. Scripts that need to block until the command exits run it
with `fire --fg <command>` (or set `FIRE_SESSIONS=off` once for the whole script or CI job).

Both `session` and `long_running` can be set at the file level, as defaults for every command in
the file, and on a command group, for everything below it. The closest setting wins.

### Ready when the output says so (`ready`)
A server that was started is not a server that is up. Give the command a `ready` pattern, a regular
expression that appears in its output once it is up, and starting it detached waits for it:

```yaml
commands:
  web:
    long_running: true
    ready: "Local:.*http|ready in"
    exec: npm run dev
```

`fire --bg web`, `fire web` without a terminal (it is `long_running`) and the MCP `start_session`
then return only once the pattern appeared, so the next step (a test, a request) can run right
away:

- If the program ends before it was ready, its last lines are shown and fire exits with its exit
  code (1 if it exited 0).
- If it isn't ready after 60 seconds, fire says so and exits 124; the session keeps running. Set
  `FIRE_READY_TIMEOUT` to change the seconds, or to `0` to never wait.
- A session that is already running is reused without waiting.
- Lines fire itself prints (`[fire] cmd ...`, which repeat the command and so often the expected
  text) never match.

`ready` is inherited by subcommands, `fire help <command>` shows it, and `fire cli check` rejects an
invalid regex.

### Failing early (`fail`)
`ready` says when a command is up; `fail` says when it went wrong. Give it a regular expression
that only appears on failure, and every wait on the command ends as soon as it shows up instead of
running until the timeout or the exit:

```yaml
commands:
  deploy:
    ready: "stack deployed"
    fail: "rollback|failed to"
    exec: ./scripts/deploy.sh
```

- Starting it detached (waiting for `ready`) prints its last lines and exits 1.
- `fire cli wait --fail REGEX` does the same for any wait (exit 1); without `--fail` it doesn't
  use the configured pattern.
- The MCP `start_session`, `restart_session` and `read_session_output` (when waiting) return
  `waited: failed`; `fail_for` overrides the configured pattern.
- The program may keep running: fire only stops waiting. Stop it if it should not go on.

Like `ready`, it is inherited by subcommands, `fire help` shows it, fire's own `[fire] ...` lines
never match, and `fire cli check` rejects an invalid regex.

## Managing sessions
```bash
fire --bg -m "api for auth e2e tests" api dev     # start detached, prints the session id
fire cli ps                                        # list running sessions (all projects)
fire cli ps --failed --stopped                     # ...or ended ones (-a/--all, --exited, --failed, --stopped)
fire cli logs api-dev-3f2a [lines]                 # last lines of output as text (default 50)
fire cli logs -f api-dev-3f2a [lines]              # ...then follow new output (Ctrl+C stops following)
fire --bg -f api dev                               # start (or reuse) detached and follow it right away
fire cli fg api-dev-3f2a                           # attach in your terminal
fire cli send api-dev-3f2a rs                      # type a line (followed by Enter)
fire cli send --raw api-dev-3f2a 'q'               # type exact keys, no Enter
fire cli send --raw api-dev-3f2a '\x03'            # Ctrl+C as a key
fire cli send --wait-for 'mydb=#' db-1 'select 1;' # type a line and print the reply, up to the prompt
fire cli wait api-dev-3f2a                         # block until it exits, with its exit code
fire cli wait --for 'listening' api-dev-3f2a       # ...or until its output matches a regex
fire cli logs --since 4096 api-dev-3f2a            # only the output after an offset
fire cli kill api-dev-3f2a HUP                     # send a signal (INT, HUP, USR1, 9, ...)
fire cli kill api-dev-3f2a                         # stop it: TERM, then KILL after 5s
fire cli restart api-dev-3f2a                      # stop it if it runs and start it again (same id), waiting for `ready`
fire cli ps --json                                 # sessions as JSON, for scripts
fire cli ps -i                                     # move through them full screen (see below)
fire cli prune                                     # remove every ended session
```

- `-m` / `--note` is a **very short context** about why the command was started. It shows up in
  `fire cli ps` and in the MCP `list_sessions` tool, so other agents know what is going on. Agents
  should always pass it.
- `--bg`, `-f`, `-m` and `--new` are [global flags](commands-and-args.md#global-flags): they go before
  the command (`fire api dev --bg` passes `--bg` to the command) and combine with `--dry-run` and
  `--no-log`. `--bg --dry-run` prints what would run and starts nothing.
- Everything after the flags is a normal fire command path plus its arguments, resolved from the
  current directory (the session keeps that directory as its `cwd`).
- **One command in one directory is one session.** If the same command (same arguments) is already
  running from that directory, `--bg` prints its id and replaces its note instead of starting a
  duplicate. If it ended (crashed, finished or was stopped), it starts again under the **same id**,
  with the new note, and the previous run's output moves to `output.prev.log`. Restarting a server
  is `fire cli kill <id>` and the same `fire --bg` again. Running it in a terminal attaches to the
  running session, and running it in a terminal or detached by `long_running` reuses an ended
  session the same way. Pass `--new` to force a separate session.
- `fire --bg` starts the pty with your terminal's size, or 120x40 without one. Whoever attaches
  or resizes last sets the size.
- `fire cli bg [-m "note"] [--new] <command>` still works as a deprecated alias of `fire --bg` and
  prints a hint; it will be removed in a future release.
- `send --raw` understands `\r` (Enter), `\n`, `\t`, `\e` (Esc), `\\` and `\xHH` for any byte, e.g.
  `\e[A` for the up arrow.
- Signals go to the pty's foreground process group, like a keyboard signal would. `TERM`, `KILL`
  and `HUP` also reach the command's own process group. The intermediate `fire` process doesn't
  react to them; it waits for the command and mirrors its exit code.
- Inside a session the environment variable `FIRE_SESSION` holds the session id, and `TERM`
  defaults to `xterm-256color` when the starting environment had none.

### Full screen (`ps -i`)
`fire cli ps -i` (or `--interactive`) shows every session, running ones first, with the output of
the selected one below. It refreshes on its own:

| Key | Does |
| --- | --- |
| `↑` `↓` (or `k` `j`), `PgUp` `PgDn`, `g` `G` | Move through the list, or scroll the output |
| `Enter` (or `l`) | Output full screen; `q` or `Esc` goes back |
| `a` | Attach, as `fire cli fg` does; `Ctrl+Z` comes back to the list |
| `r` | Restart (or start again an ended one) |
| `s` | Stop: TERM, then KILL after 5s |
| `d` | Remove an ended session and its output |
| `p` | Remove every ended session |
| `q`, `Ctrl+C` | Quit; the sessions keep running |

Whatever stops a program or removes output asks first (`y`).

### Following the output
`fire cli logs -f <id> [lines]` (or `--follow`) prints the last lines, like `fire cli logs`, then
streams new output as the program writes it, like `docker logs -f`. It is read-only: no keys,
resizes or signals reach the program, so **Ctrl+C only closes the viewer** and the program keeps
running (the viewer exits 130). When the program exits, the follow ends by itself, prints
`[fire] <id> exited with code <code>` and exits with that code. Several viewers can follow the
same session, alongside attached ones.

`fire --bg -f <command>` (or `--follow`) starts the session detached, or reuses the one already
running that command in this directory, and follows it right away: a new session from its first
line, a running one from its last lines. Ctrl+C leaves it running. Agents (MCP) never follow.

Following reads the session's log file, not the control socket, so it works with sessions of every
fire version: sessions in the old pipe layout are followed from `stdout.log` (to stdout) and
`stderr.log` (to stderr). New output is streamed as the program wrote it (colors included); the
first lines are clean text, as `fire cli logs` prints them.

### Waiting instead of polling
Never write `sleep` loops around `fire cli ps` or `fire cli logs`: fire waits for you, and remembers
where you left off.

- `fire cli wait [--for REGEX] [--idle MS] [--timeout SECS] [--since OFFSET] <id> [lines]` blocks
  until the program exits, or with `--for` until the regex appears in its output, or with `--idle`
  until its output has been quiet that long. It prints the output (the last `lines`, default 100,
  or everything after `--since`) and exits:
  - `0` when the pattern appeared (or the output went idle),
  - the program's exit code when it ended (with `--for`, a program that ended without printing it
    exits with its code, or 1),
  - `124` when `--timeout` ran out: the session keeps running.

  Without `--timeout` it waits as long as it takes, which suits an agent's background commands: the
  agent is notified when it returns, instead of polling.
- Every read ends with `[fire] next: --since <offset>` on stderr: a byte offset into the session's
  output. `fire cli logs --since <offset> <id>` prints only what came after it, and so does `fire
  cli wait --since <offset>`. With `--since`, `--for` looks only at that new output; without it, at
  the whole log, so a pattern printed before you started waiting returns right away. A session that
  was started again has a new log, so an old offset starts over from its beginning.
- `fire cli send --wait <id> <text>` types the line and prints the reply: the output until it stays
  quiet for `--idle` milliseconds (default 500). `--wait-for REGEX` waits for a pattern instead,
  such as a REPL's prompt, which is the reliable choice for slow answers (`--timeout`, default 30
  seconds). Exit codes are those of `fire cli wait`.
- Lines fire itself writes into the output (`[fire] ...`) never match a pattern.

### Attaching (`fg`)
`fire cli fg <id>` replays the recent output and then follows it live, in raw mode: every key goes
to the program, including Ctrl+C and Ctrl+\\. Ctrl+Z, `fg` and `bg` work as described above. When
the process exits, `fg` exits with the same code. Several terminals can be attached to the same
session at once.

A session started by an agent is the same as one you started: attach to it, type into it, or stop it.

## Output and lifecycle
- On a pty, stdout and stderr are one stream, as a terminal shows them. The raw bytes are kept for
  replay on attach; `fire cli logs` and the MCP `read_session_output` tool return clean text: colors
  and other escape sequences removed, and `\r` progress redraws collapsed to their final state.
- `fire cli ps` shows only `running` sessions, and says how many ended ones are hidden. Show those
  with flags, which combine: `-a`/`--all` (everything), `--exited` (every ended session),
  `--failed` (ended with a non-zero code on its own, or `lost`: the supervisor itself was killed)
  and `--stopped` (stopped on purpose with `fire cli kill` / MCP `stop_session`, so it isn't
  counted as a failure even though the exit code is non-zero). The flags complete in your shell.
- Statuses: `running`, `exited(<code>)`, `stopped` or `lost`. In a terminal, `fire cli ps` marks each
  session `●` running, `✗` failed or `○` ended, in color unless `NO_COLOR` is set. Piped output has
  neither.
- `PORTS` lists the TCP addresses the program and its children listen on, such as `127.0.0.1:8000`
  (this machine only), `0.0.0.0:8000` (every IPv4 interface) or `[::]:8000` (every IPv6 one, and
  usually IPv4 too); `-` when there are none. It comes from `lsof` (macOS) or `ss` (Linux; `lsof`
  without it). Ports a container publishes belong to the container engine, so they don't show.
- Exited sessions are removed automatically after 24 hours, or right away with `fire cli kill <id>`;
  `fire cli prune` removes them all, in every project. It keeps a `lost` session whose program is
  still running.

Session data lives in your local data directory (`~/Library/Application Support/fire/sessions` on
macOS, `~/.local/share/fire/sessions` on Linux): `session.json`, `output.log` and, while the
program runs, the supervisor's control socket `ctl.sock`. Sessions started by older fire versions
(`stdout.log`, `stderr.log` and a `stdin` FIFO) can still be listed, read, followed, written to and
stopped; attaching to them isn't supported.

Sessions are Unix-only (macOS and Linux).

## Upgrading fire
Upgrading (`fire cli upgrade`, `brew upgrade`, `cargo install`, `install.sh`) never stops running
sessions: each one keeps running on the fire that started it, whose supervisor stays in memory,
until it ends or is restarted. The new fire keeps managing them: they are listed, their output is
readable, they can be signalled and stopped, and running the same command again in the same
directory picks up the running session instead of starting a duplicate.

`session.json` records the session format and protocol version (`protocol`) and the fire version
(`fire_version`) that started it. A record without `protocol` predates versioning: with
`output.log` it is version 1 (pty and control socket, attachable), without it the pipe layout,
version 0, which can't be attached. Newer protocol versions only add messages, so any fire can
attach to a session whose version supports attaching.

After upgrading, `fire cli upgrade` lists the running sessions still on the old version. To move one
to the new version, stop it and start it again:

```bash
fire cli kill <id>
fire <command>     # or: fire --bg <command>
```

## Agents
The [MCP server](./mcp.md) exposes all of this: `list_sessions`, `read_session_output`,
`start_session`, `restart_session`, `send_input`, `stop_session`, `signal_session` and `forget_session`, with the same
waits (`wait_for`, `wait_exit`, `since`/`next_offset`, `ready`) built into the tools. Its
instructions tell agents to launch long-running processes this way, check existing sessions first
and never poll. Without MCP, agents can use the same `fire cli` commands from a shell: commands
marked `long_running` detach by themselves (and wait for `ready`), and `fire cli wait`, `send
--wait` and `logs --since` replace sleep loops.
