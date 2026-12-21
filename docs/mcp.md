# MCP server

`fire cli mcp` starts a [Model Context Protocol](https://modelcontextprotocol.io) server over
stdio, exposing configured commands, managed long-running sessions, and version-matched Fire
documentation to agents.

It gives agents three things:

1. **The commands you already configured.** Every available `fire` command, with its exact
   invocation path and description, so the agent uses `run_command` instead of guessing or
   writing its own build/test/run commands. Commands marked `long_running: true` say so, so the
   agent knows to start them with `start_session`.
2. **Managed long-running processes.** Agents start dev servers, watchers, and similar processes
   as [detached sessions](./sessions.md), each with a short note explaining why. You and every
   other agent can then see them from that project (or explicitly list every project), read their
   output, send input or signals, and stop them, and you can attach with `fire cli fg <id>`.
3. **Version-matched Fire documentation.** The `get_docs` tool exposes its full topic index in the
   tool description and lets an agent read any embedded guide or the config schema, so it can
   author configuration without relying on documentation for a different release.

The server's instructions are a short decision guide, on one line with the critical rule first
(some clients only show the first line, or a truncated prefix):

1. Long-running commands always go through `start_session`, never the agent's own shell, and the
   agent never polls with sleep loops: the tools wait.
2. Find the command with `search_commands` before writing one. If the project has a fire config
   but no command fits the task (a deploy, a migration), the agent adds it to that config and runs
   it through fire, never through its shell's background mode. It gives the command a
   `description` and validates the config with `check_config`.
3. Check `list_sessions` and reuse what is already running.
4. Long-running (`long_running: true`, or it doesn't exit on its own): `start_session` with a
   note; it returns once the server is ready. Finite (build, test, lint): `run_command`, or for one
   that outlasts it (a deploy), `start_session` with `wait_exit: true`.
5. Wait on a session with `read_session_output` (`wait_for` a regex, or `wait_exit`; `fail_for`
   ends it early) and read only what is new with `since: next_offset`; a wait cut off by a closed
   connection loses nothing (call again with the same `since`); `send_input` returns the reply
   (`wait_for` a prompt).
6. After a code change, `restart_session` restarts a session and waits for it to be ready in one
   call. Also `signal_session`, `stop_session` and `forget_session`; never run `agents: false` commands;
   if the project has no config, use `init_project`, then use `get_docs` to edit it; change global
   directories only when the user asks.

Tool descriptions say what each tool does and when to use it. Hints meant for you stay here:
attach to any agent's session with `fire cli fg <id>` (list them with `fire cli ps`), and start
your own detached sessions with `fire --bg <command>`. Commands resolve against the same merged
config Fire uses (local `fire.yaml` / `*.fire.yaml` plus registered global directories; see
[Overview](./overview.md#file-discovery-and-merge-order)).

Pass your working directory as `cwd` to see and run that project's local commands when the MCP
server was started elsewhere.

## Usage
Register Fire at user scope so it is available in every project; Fire picks the project from the
directory the host starts it in:

```bash
fire cli mcp install <host>
```

Hosts are `claude`, `claude-desktop`, `cursor`, `vscode`, `codex`, `gemini`, and `windsurf`.
Omit `<host>` in a terminal to select from detected hosts. In a script or other non-interactive
input, specify the host explicitly. Use `--print` to inspect the command or file change without
applying it, and remove a registration with `fire cli mcp uninstall <host>`.

Fire uses the host's CLI for Claude Code, VS Code, and Codex when it is on `PATH`. File-based hosts,
and VS Code or Codex without their CLI, use the host's user configuration. Fire preserves unrelated
entries and writes the previous file to a neighboring `.bak` file; repeating a file-based
installation makes no change. If the Claude Code CLI is missing, Fire prints the command to run
after installing it. Every host gets an absolute path, because desktop apps start with a minimal
`PATH`: the `fire` on your `PATH` as written, without resolving symlinks (so
`/opt/homebrew/bin/fire` keeps working after an upgrade), or the running binary when `fire` isn't
on `PATH`.

The manual commands and file formats below are fallbacks for hosts that you do not want Fire to
configure.

**Claude Code**
```bash
claude mcp add --scope user fire -- fire cli mcp
```

**Codex**
```bash
codex mcp add fire -- fire cli mcp
```
Or in `~/.codex/config.toml`:
```toml
[mcp_servers.fire]
command = "fire"
args = ["cli", "mcp"]
```

**VS Code (Copilot agent mode)**
```bash
code --add-mcp '{"name":"fire","command":"fire","args":["cli","mcp"]}'
```
Or in a workspace `.vscode/mcp.json` (note the `servers` key):
```json
{
  "servers": {
    "fire": { "command": "fire", "args": ["cli", "mcp"] }
  }
}
```

**Cursor, Claude Desktop, Gemini CLI, Windsurf** and most other hosts use the same `mcpServers`
shape:
```json
{
  "mcpServers": {
    "fire": { "command": "fire", "args": ["cli", "mcp"] }
  }
}
```

| Host | File |
|---|---|
| Cursor | `~/.cursor/mcp.json` (or `.cursor/mcp.json` in a project) |
| Claude Desktop | macOS: `~/Library/Application Support/Claude/claude_desktop_config.json`; Linux: `~/.config/Claude/claude_desktop_config.json` |
| VS Code | macOS: `~/Library/Application Support/Code/User/mcp.json`; Linux: `~/.config/Code/User/mcp.json` |
| Gemini CLI | `~/.gemini/settings.json` (or `.gemini/settings.json` in a project) |
| Windsurf | `~/.codeium/windsurf/mcp_config.json` |

Tips:
- GUI apps on macOS may not inherit your shell's `PATH`. `fire cli mcp install` already writes an
  absolute path; for a manual setup, use the path from `which fire` as `command`.
- Hosts that aren't tied to a project directory (Claude Desktop, for example) only see the
  commands from your [registered global directories](./overview.md#file-discovery-and-merge-order).
- Check it works by asking the agent "what fire commands are available here?".

## Keeping commands away from agents
Some commands should stay human-only: production deploys, destructive database tasks, anything
that spends money. Mark them with `agents: false`:
```yaml
commands:
  deploy:
    description: Deploy to production
    agents: false
    commands:
      prod: ./scripts/deploy prod
  db:
    commands:
      migrate: ./scripts/migrate
      drop:
        agents: false
        exec: ./scripts/drop-db
```
- The command, and everything under it, is left out of `search_commands`. A
  subcommand can't opt back in under a group marked `agents: false`.
- `run_command` and `start_session` refuse to run it, with an error telling the agent not to run
  it any other way and to ask you instead.
- A command exposed to agents is also refused before it starts if any command in its `needs` graph
  has `agents: false`; dependencies cannot bypass the restriction.
- The server's instructions tell agents that these commands are off-limits, including from their
  own shell.
- `fire` help marks them as `[no agents]`, so you can see what's restricted without opening the
  YAML.

You can still run these commands yourself, including with `fire --bg`.

This steers well-behaved agents. It is not a sandbox: an agent with shell access can still read
your config or type `fire deploy prod`. To hard-block that, also add a deny rule to your agent's
own permissions (for example, in Claude Code: `"deny": ["Bash(fire deploy:*)"]`).

## Tools

### `init_project`
Creates a minimal config in the required `cwd`. Optional `file` is a base name that follows the
same naming convention as `fire cli init`; optional `namespace` and `group` values are preserved
exactly. The structured result includes `ok`, the absolute `path`, and an `error` on failure. It
never overwrites: if the target exists, the result names that path. After creation, call
`get_docs` for the format and schema, edit the file, then pass the same `cwd` to
`search_commands`; changes are discovered immediately. Global registration is separate and
should only happen when the user asks.

### `get_docs`
Omit `topic` to return the complete index of embedded documentation. Pass one of the topic ids
shown in the tool description and its `topic` enum to return that Markdown document; `schema`
returns `fire.schema.json`. The index, topic enum, completion, and CLI all come from the same
embedded files.

### `search_commands`
The single command-discovery tool. Omit `query` (or pass an empty string) to return every command,
or provide a case-insensitive substring to match against `path`, `description`, `exec`, or `eval`.
Pass `cwd` to discover local commands as if Fire were run from that directory; without it, Fire
uses the MCP server's directory. Relative paths resolve from the server's directory.
Each flat result puts `path` first: it is the exact canonical invocation to run, such as
`"fire ex backend logs"`. Results also include `description`, `runnable`, `source` (`local` or
`global`), a custom `placeholder` when configured, and `long_running: true` for commands that
must use `start_session`. A `needs` array names the commands that Fire runs first.

Underlying `exec` and `eval` templates are omitted by default. Pass `include_exec: true` only when
their implementation is useful as context; run the returned `path`, never a copied template.

### `check_config`
Validates the fire config files that apply in `cwd`, the same checks as `fire cli check`: unknown
or misplaced keys, wrong types, invalid `ready` / `fail` regexes, broken references. Returns `ok`
and `diagnostics`, each with `file`, `line`, `severity`, `message` and `hint`. Call it after editing
a config, before running the new command.

### `run_command`
Runs a finite configured command to completion. Pass `path` exactly as returned by
`search_commands` (including the leading `fire`) and optional `args` as an array; each argument is
appended as one unchanged token. Or pass `command`, the tokens without `fire`
(`["api", "migrate", "up"]`), the same form `start_session` takes; exactly one of the two. Pass the
same `cwd` used for discovery so the command resolves and runs in that project; without it, Fire
uses the MCP server's directory. The command is stopped after `timeout` seconds (default 60, max
110). Fire runs the command's complete `needs` graph under the same timeout. For anything longer
(a deploy, a long test run) use `start_session` with `wait_exit: true`, which returns the exit
code and output when it ends and keeps it running past a timeout; commands intended to keep
running must be marked `long_running: true` and started with `start_session`. `env` (an object of
names to values, e.g. `{"VERSION": "1.4.0"}`) sets extra environment variables for the command.

The structured result contains `exit_code`, separate `stdout` and `stderr`, `timed_out`, and
`stdout_truncated` / `stderr_truncated`. Each output stream is capped at 64 KiB. `exit_code` is
null when the command times out, cannot start, has no executable action, is unknown, is marked
`long_running: true`, or is unavailable because of `agents: false`. A long-running refusal points
the agent to `start_session`.

### `list_sessions`
Returns detached sessions started in the current Fire project by default, including sessions
started from another directory that resolves to the same project. Pass `cwd` to select another
project (relative paths resolve from the MCP server's directory), or `all: true` to return
sessions from every project; `all: true` ignores `cwd`. Sessions may have been started by any
agent or by you. Each result contains `id`, `command`, `note` (the short reason it was started),
`cwd`, `status` (`running`, `exited`, `stopped` when someone stopped it on purpose, `lost`),
`pid`, `exit_code`, and timestamps.

### Waiting and cursors
The session tools wait inside the call, so an agent never polls with sleep loops:

- `wait_for`: a regex that must appear in the output (`listening on|error`, a REPL prompt like
  `mydb=#`). Lines fire itself prints (`[fire] cmd ...`) never match.
- `wait_exit: true`: until the program exits.
- `fail_for`: a regex that means it failed (`rollback|failed`); the wait ends early with `waited:
  failed`. Defaults to the command's [`fail`](./sessions.md#failing-early-fail) pattern.
- `timeout`: most seconds to wait (default 50, max 110). Some clients cut a tool call off after
  about 120 seconds (Claude Code does), so a single call never waits longer: to wait for a deploy
  that takes 10 minutes, call `read_session_output` with `wait_exit: true` and `since:
  next_offset` again after each `timeout`. Nothing is lost between calls.
- Every result has `waited`, why it returned: `read` (nothing to wait for), `matched`, `failed`,
  `exited`, `idle`, `timeout` (it keeps running) or `lost`; plus `status`, `exit_code` and
  `next_offset`. While the session runs it also has `idle_seconds`, how long since it last wrote
  output (`list_sessions` and `fire cli ps --json` show it too, along with `ports`, the TCP addresses a
  session listens on). A long silence after a
  `[fire] <step> exited 0` line means the next `needs` step is working without printing, or waiting.
- `next_offset` is a cursor: pass it as `since` to `read_session_output` to get only what was
  written after it. On `timeout`, call again with `since: next_offset` to keep waiting without
  reading the same output twice. A session that was started again has a new log, so an old cursor
  starts over from its beginning.
- If the call itself is cut off (the client's connection closed, the MCP server restarted), the
  session is not affected: its supervisor doesn't depend on the MCP server. Call
  `read_session_output` again with the same `since` (or `0`) and the same wait.

Output is plain text, stdout and stderr merged (sessions run on a pty), escape sequences removed
and `\r` progress redraws collapsed. A result holds at most the last `lines` lines (default 100,
also with `since`) of the newest 256 KiB; `truncated: true` says earlier output was cut, so a
deploy's whole build log never floods the result. Pass a larger `lines` to see more.

### `read_session_output`
Takes an `id` and returns the session plus its `output`: by default the last `lines` (default 100)
right away; `lines` also caps what `since` returns. With `since`, only what was written after that offset. With `wait_for` and/or
`wait_exit` it waits first (see above); `wait_for` looks at the output after `since`, or at the
whole log without it, so a pattern already printed returns at once.

### `start_session`
Takes `command` (the fire path plus arguments as a token array, without `fire`, e.g.
`["api", "dev"]`) or `path` (+ `args`) as `search_commands` returns it, a required short `note`,
and an optional `cwd` (project directory, defaulting to the server's). Same as
`fire --bg -m "<note>" <command...>`, except that it refuses commands marked `agents: false`.
Returns the session id in `session_id` (and, for compatibility, `stdout`). One command in one `cwd`
is one session: if it is already running, the tool returns that id with `already_running: true`
and its last lines, and replaces its note; if it ended, it starts again under the same id. So a
restart is `stop_session` followed by `start_session`, and the session list doesn't fill up with
copies of the same server.

It waits before returning: until the command's [`ready`](./sessions.md#ready-when-the-output-says-so-ready)
pattern appears (or your own `wait_for`), or with `wait_exit: true` until the program exits, for a
finite command that can outlast `run_command` such as a deploy. A session that was already running
is not waited for unless you pass `wait_for` or `wait_exit`. The command's `fail` pattern (or
`fail_for`) ends the wait early with `waited: failed`, and `env` sets extra environment variables
for the program (a session reused while running keeps its own). The result carries the last
`lines` lines of output (default 100).

The result is MCP structured content (with an output schema), with the session's `status`,
`exit_code`, `waited`, its `output` since it started and `next_offset` (see
[Waiting and cursors](#waiting-and-cursors)). MCP also includes its JSON text form for clients that
do not read structured content:

```json
{
  "ok": true,
  "session_id": "api-dev-a1b2c3",
  "stdout": "api-dev-a1b2c3",
  "stderr": "[fire] started `fire api dev` as session api-dev-a1b2c3 ...",
  "status": "running",
  "waited": "matched",
  "output": "> vite\n  Local: http://localhost:5173/\n",
  "next_offset": 412
}
```

### `restart_session`
Takes `id`, an optional new `note` (omitted, the session keeps its note), `wait_for`, `fail_for`,
`lines` and `timeout`.
Stops the session if it is running (as `stop_session`), then starts the same command again from the
same directory under the same id (`fire cli restart`), and waits like `start_session`: for your
`wait_for` regex, or else the command's `ready` pattern. Works on running and ended sessions, so
"restart the backend after this change" is one call. Returns the same fields as `start_session`;
`output` is the new run's. Refuses commands marked `agents: false`.

### `send_input`
Takes `id` and `text`, and types the text followed by Enter into the session's terminal
(`fire cli send`). With `raw: true`, sends `text` as exact keys without Enter, interpreting `\r`,
`\n`, `\t`, `\e`, `\\` and `\xHH`: e.g. `q`, `\x03` (Ctrl+C) or `\e[A` (up arrow)
(`fire cli send --raw`).

It returns the reply: `output` holds what was written after the input (its echo included), once
`wait_for` matched (the reliable choice: a REPL's prompt such as `mydb=#`), or else once the output
stayed quiet for `idle_ms` (default 500), bounded by `timeout`. With `wait: false` it returns right
after typing. The result is `{ ok, error, status, waited, output, next_offset }`.

### `stop_session`
Takes `id` and stops that running session gracefully (`TERM`, then `KILL` after 5s if needed). Its
status becomes `stopped`, not a failure, and its record and output stay readable. It fails if the
session is unknown or not running. A restart is `stop_session` followed by `start_session`.

### `signal_session`
Takes `id` and a required `signal` (name like `INT`, `HUP`, `USR1`, or a number), which is sent to
the running session's foreground process group, as a keyboard signal would be. `INT`, `TERM`,
`QUIT` and `KILL` mark the session `stopped`, so its exit is not reported as a failure.

### `forget_session`
Takes `id` and removes the saved record of an exited, stopped, or lost session. It refuses to
remove a running session; stop it first with `stop_session` if that is the intent.

`stop_session`, `signal_session` and `forget_session` return `{ ok, stdout, stderr }` as MCP
structured content.

### Global directories
The MCP counterpart of [`fire cli global`](./overview.md#global-directories), with the same semantics.

- `list_global` (read-only): every registered directory with its absolute `path`, whether it
  still `exists`, and its `namespaces`. Each namespace (`null` for commands without one) lists the
  absolute paths of the config `files` that define it, so an agent can open the right file to edit
  a command, and whether it is `merged`. The top-level `merged` lists merged namespaces.
- `add_global` (`path`): register a directory.
- `remove_global` (exactly one of `namespace`, `path`, or `missing: true`): unregister a directory,
  or with `missing: true` every directory that no longer exists. Files are never touched.
- `set_global_merge` (`namespace`, `merged`): with `merged: true`, call a namespace's commands
  without the namespace word; with `merged: false`, require it again.

Paths must be absolute (a leading `~` means the home directory): a relative path would resolve
against the server's directory, so it is rejected instead of guessed. These tools change the
user's global setup; their descriptions tell agents to use them only when the user asks. They
return structured results: `ok`, `error`, the affected `path`, and per tool `registered` /
`already_registered` / `has_config`, `removed` / `pruned`, `merged` / `already_merged`. The CLI's
first-use registration prompt never appears through MCP.

## Testing manually
Use the [MCP inspector](https://github.com/modelcontextprotocol/inspector) to poke at the server
without wiring up a full agent host:
```bash
npx @modelcontextprotocol/inspector -- fire cli mcp
```
