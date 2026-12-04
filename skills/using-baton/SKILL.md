---
name: using-baton
description: >
  Use when an agent opens, drives or closes anything in Zellij: a job or long-running program (dev server, watcher), a shell tab, or another agent (Pi, Claude Code). Use the baton CLI, never `zellij action`, to create, write to or close panes and tabs.
---

# Using baton

`baton` starts and drives programs in Zellij 0.46.1 panes, never with focus: jobs, shell tabs and agents. Use it for every pane and tab you create, write to or close. Do not do that with `zellij action`: `new-tab` and `new-pane` take focus unless you remember `--no-focus`, and baton adds it every time. Read-only `zellij` checks (for example `zellij --version`) are allowed. The spec is the authority: [`docs/design.md`](../../docs/design.md).

## Before you start

- On Windows, Zellij must be 0.46.1 or later; with 0.46.0 Claude Code stays `unknown` and `wait` cannot work.
- baton needs a session: `--session S`, or `$ZELLIJ_SESSION_NAME` (set inside Zellij). With neither, it stops with an error.
- A pane is `terminal_N` or `N`. Use the pane ID that `run` returns. Never find a pane from focus.
- Output is one JSON object on stdout. `read` prints plain text unless `--json`. Errors print `{"error": {"message": …}}` and exit `3`.
- Shell tabs (`run` with no command), `sessions` and tab removal by `close` need baton 0.1.5 or later. `clients` in `sessions` and the `close` check for other panes in the tab need 0.2.0 or later. Check `baton --version`.
- Do not nest multiplexers, and do not use WezTerm or other terminal tabs as a substitute for a Zellij pane.
- If baton cannot target a pane or tab, or cannot avoid a focus change, stop and report. Do not fall back to raw `zellij action` or to typing into a focused pane.

## Choose the session

- Inside Zellij (`ZELLIJ_PANE_ID` is set), baton uses your session, and `run` opens a floating pane in your own tab. Never put a pane in the person's focused tab.
- Outside Zellij (for example the Claude desktop app or a plain terminal), you have no own tab. Use the session the person names. If they name none, run `baton sessions` and ask which session to use. Do not guess, and do not start a session.
- Outside Zellij, pass `--session S` on every call and give each job or agent its own tab with `--new-tab`.
- A new tab needs a client (a terminal window) attached to the session. `baton sessions` shows `clients`; `run --new-tab` refuses a session with `0`. Ask the person to attach one (`zellij attach S`). Do not start a background session for them.
- Tell the person the session and the tab name, so they can open it.

## Verbs

| Verb | Example |
|---|---|
| `run` | `baton run --name worker --cwd ~/proj --agent claude` |
| `send` | `baton send terminal_3 "Fix the failing test"` |
| `keys` | `baton keys terminal_3 down enter` |
| `wait` | `baton wait terminal_3 --timeout 600` |
| `read` | `baton read terminal_3 --lines 40` |
| `status` | `baton status terminal_3` |
| `list` | `baton list --owned` (find a pane by `.name`, the `run --name`; `.title` is the live title) |
| `sessions` | `baton sessions` (name, current, exited, clients; needs no `--session`) |
| `close` | `baton close terminal_3` |

- `run` opens a floating pane without focus. Default: in the caller's own tab. Outside Zellij, give `--tab-id T`. `--new-tab NAME` opens a new tab that runs the command directly (any default shell works).
- If Claude Code stops at its first-run theme picker, the CLI was never set up on that machine. Ask the user to run `claude` once by hand; do not pick options for them.
- `run` prints `{pane, tab_id, session_id?}`. Record the pane and the session ID.
- `run --agent pi|claude` with no command starts that agent. With a command after `--`, it adds a session ID to that command.
- `send --no-enter` types the text and does not submit it.
- `keys` accepts `enter`, `esc`, `tab`, `up`, `down`, `ctrl-c` and digits.
- `read --full` includes the scrollback.
- `status` prints `{state, source, app, message, updated_ms, exit_code}`. States: `idle`, `working`, `blocked`, `done`, `error`, `exited`, `unknown`.
- `wait --until` sets the states to stop on. Default: `done,blocked,error,exited`.

## Jobs and shell tabs

Run a job or long-running program (dev server, watcher, long build) in a visible pane, never as a hidden background process. Short commands with a timeout stay in your normal tools.

```bash
# Inside Zellij: a floating pane in your own tab
baton run --name docs --cwd ~/proj/site -- npm run dev
# Outside Zellij, or in a tab of its own
baton --session S run --name docs --cwd ~/proj/site --new-tab proj-docs -- npm run dev
# A shell tab, only when the person asks for one: no command
baton --session S run --name shell --cwd ~/proj --new-tab proj-review
```

- Give the command as separate words after `--`. No shell parses it. For pipes or `&&`, start a shell yourself, for example `-- bash -lc "npm ci && npm run dev"`.
- On Windows, a bare `bash` can start WSL's `bash.exe` (in `System32`), which cannot read Windows paths. For a Bash script, give the Git Bash path: `-- "C:\Program Files\Git\bin\bash.exe" script.sh`.
- A shell tab runs with no launcher, so it keeps the variables of the Zellij server. If that server was started from Claude Code, a `claude` typed in the shell reports no state. Use `run --agent claude` for Claude Code.
- Name a tab `<project>-<task>`, at most 25 characters. If it is longer, shorten the project to its initials, then shorten the task.
- A new pane does not prove that the job started. Check it with `baton read <pane> --lines 20` and `baton status <pane>`. A job that stopped shows `exited` with its `exit_code`.
- Tell the person the session, tab and pane.
- Close the pane with `baton close <pane>` when the job is done. Ask first before you close a shell tab that the person uses. `close` also removes a tab that `run --new-tab` opened, when no terminal pane is left in it.
- Zellij closes a tab with all its floating panes when the tab's last tiled pane closes. `close` refuses that case; close the floating panes first. Do not add `--force` unless the person agrees to close them all.

## Agents and session IDs

- Use `--agent pi` or `--agent claude` for every agent. baton then sets a session ID, so the pane can be resumed later: `pi --session <id>` or `claude --resume <id>`.
- Pi and Claude Code report their state themselves. baton removes the Claude Code host variables, so a started Claude Code reports its state.
- On Windows, `--agent pi` also sets `PI_PROGRAM_STATUS=1`, so Pi reports its state even on Zellij 0.46.0.
- In a new, untrusted folder, Claude Code first asks for trust. That prompt shows as `unknown`, not `blocked`. Read the pane to see it.

## Send, then wait

A state stays until the agent reports again. An old `done` or `blocked` is still there after you send.

- Always `send` (or `keys`), then `wait`. `wait` ignores a `done`, `idle`, `error` or `blocked` state from before the last `send` or `keys`.
- Do not use `status` to find out if a new turn is finished. Use `wait`.
- After `wait`, use `read` to get the reply.

Exit codes of `wait`:

| Code | Meaning | Do |
|---|---|---|
| `0` | `done` or `idle` | Read the reply. |
| `1` | `error` or `exited` | Read the pane; report. |
| `2` | `blocked`: the agent waits for a person | Read the prompt. Ask before you answer it. |
| `124` | Timeout | Check `status` and `read`; wait again or report. |
| `3` | Other error | Read the JSON error. |

## Safety rules

- Never send to a `blocked` pane without asking the person first. `send` refuses `working` and `blocked` panes; do not add `--force` to get past that.
- `keys` never picks an "always" or "don't ask again" option. That choice stays with a person.
- Never write to or close a pane that baton did not start. `--force` is only for a pane the person tells you to use.
- Never focus a pane. Never create, write to or close a pane or tab with `zellij action`.
- Close the panes you started when their work is done.

## What baton does not do

baton holds mechanics only. It does not:

- create or clean up jj workspaces,
- read or update Beads,
- decide what to start, send or do next. The calling agent or the person decides.
