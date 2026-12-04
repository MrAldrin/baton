//! `baton` command line. See `README.md`.

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Result, anyhow};
use clap::error::ErrorKind;
use clap::{Parser, Subcommand};

use baton::agent::Agent;
use baton::commands::{self, Ctx, Output, RunArgs};
use baton::launch;
use baton::pane::PaneId;
use baton::state::State;
use baton::store::Store;
use baton::zellij::{self, Zellij};

/// Exit code for errors (bad arguments, missing pane, refused action).
const ERROR_EXIT: u8 = 3;

/// Run and drive programs in terminal multiplexer panes.
#[derive(Debug, Parser)]
#[command(version, about)]
struct Cli {
    /// Session to act on. Default: $`ZELLIJ_SESSION_NAME`.
    #[arg(long, global = true)]
    session: Option<String>,
    #[command(subcommand)]
    verb: Verb,
}

#[derive(Debug, Subcommand)]
enum Verb {
    /// Start a program in a new pane without focus, and record ownership.
    Run {
        /// Pane name.
        #[arg(long)]
        name: String,
        /// Working folder.
        #[arg(long)]
        cwd: PathBuf,
        /// Tab for the floating pane. Default: the caller's own tab.
        #[arg(long, conflicts_with = "new_tab")]
        tab_id: Option<u64>,
        /// Open a new tab with this name. Its pane runs the command directly
        /// (no shell), or the default shell when there is no command.
        #[arg(long)]
        new_tab: Option<String>,
        /// Agent: sets a session id so the pane can be resumed later.
        #[arg(long, value_enum)]
        agent: Option<Agent>,
        /// The command (after --). Optional with --agent. With no command
        /// and no --agent: the user's default shell.
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Type text and submit it.
    Send {
        pane: PaneId,
        text: String,
        /// Do not press Enter.
        #[arg(long)]
        no_enter: bool,
        /// Send to a busy pane, or to a pane baton did not start.
        #[arg(long)]
        force: bool,
    },
    /// Send keys: enter, esc, tab, up, down, ctrl-c, or digits.
    Keys {
        pane: PaneId,
        #[arg(required = true)]
        keys: Vec<String>,
        /// Send to a pane baton did not start.
        #[arg(long)]
        force: bool,
    },
    /// Print the pane's text.
    Read {
        pane: PaneId,
        /// Include the scrollback.
        #[arg(long)]
        full: bool,
        /// Only the last N lines.
        #[arg(long)]
        lines: Option<usize>,
        /// Print JSON instead of plain text.
        #[arg(long)]
        json: bool,
    },
    /// Print the pane's state.
    Status { pane: PaneId },
    /// Block until the pane reaches a state after the last send.
    Wait {
        pane: PaneId,
        /// States to stop on.
        #[arg(
            long,
            value_enum,
            value_delimiter = ',',
            default_value = "done,blocked,error,exited"
        )]
        until: Vec<State>,
        /// Give up after this many seconds (exit 124).
        #[arg(long)]
        timeout: Option<f64>,
    },
    /// List terminal panes.
    List {
        /// Only panes baton started.
        #[arg(long)]
        owned: bool,
    },
    /// List the Zellij sessions (name, current, exited, clients). Needs no
    /// session.
    Sessions,
    /// Close a pane baton started, and remove its record. A tab that
    /// `run --new-tab` opened is removed when no terminal pane is left.
    Close {
        pane: PaneId,
        /// Close a pane baton did not start.
        #[arg(long)]
        force: bool,
    },
    /// Start a program without the Claude Code host variables, and exit
    /// with its exit code. `run` uses this inside the pane on Windows.
    #[command(hide = true)]
    Exec {
        /// `KEY=VALUE` to set for the program when `KEY` is not set yet.
        #[arg(long = "default-env")]
        default_env: Vec<String>,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) if matches!(e.kind(), ErrorKind::DisplayHelp | ErrorKind::DisplayVersion) => {
            let _ = e.print();
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            print_error(&e.to_string());
            return ExitCode::from(ERROR_EXIT);
        }
    };
    match execute(cli) {
        Ok(out) => {
            let mut stdout = std::io::stdout().lock();
            let _ = match out.output {
                Output::Json(v) => writeln!(stdout, "{v}"),
                Output::Text(t) => write!(stdout, "{t}"),
            };
            ExitCode::from(u8::try_from(out.code).unwrap_or(ERROR_EXIT))
        }
        Err(e) => {
            print_error(&format!("{e:#}"));
            ExitCode::from(ERROR_EXIT)
        }
    }
}

fn print_error(message: &str) {
    let v = serde_json::json!({ "error": { "message": message.trim() } });
    println!("{v}");
}

fn execute(cli: Cli) -> Result<commands::Outcome> {
    // `exec` runs inside a pane and needs no session.
    if let Verb::Exec {
        command,
        default_env,
    } = &cli.verb
    {
        let code = launch::exec(command, default_env)?;
        std::process::exit(code);
    }
    // `sessions` lists all sessions and needs none.
    if matches!(cli.verb, Verb::Sessions) {
        return Ok(commands::sessions(&zellij::list_sessions_with_clients()?));
    }
    let env_session = std::env::var("ZELLIJ_SESSION_NAME")
        .ok()
        .filter(|s| !s.is_empty());
    let session = cli
        .session
        .or_else(|| env_session.clone())
        .ok_or_else(|| anyhow!("no session: give --session or run inside Zellij"))?;
    // $ZELLIJ_PANE_ID names a pane of $ZELLIJ_SESSION_NAME only.
    let caller_pane = if env_session.as_deref() == Some(session.as_str()) {
        std::env::var("ZELLIJ_PANE_ID")
            .ok()
            .and_then(|p| p.parse().ok())
    } else {
        None
    };
    let host = Zellij::connect(&session)?;
    let store = Store::default_location()?;
    let ctx = Ctx {
        host: &host,
        store: &store,
        caller_pane,
    };
    match cli.verb {
        Verb::Run {
            name,
            cwd,
            tab_id,
            new_tab,
            agent,
            command,
        } => commands::run(
            &ctx,
            RunArgs {
                name,
                cwd,
                tab_id,
                new_tab,
                agent,
                command,
            },
        ),
        Verb::Send {
            pane,
            text,
            no_enter,
            force,
        } => commands::send(&ctx, pane, &text, !no_enter, force),
        Verb::Keys { pane, keys, force } => commands::keys(&ctx, pane, &keys, force),
        Verb::Read {
            pane,
            full,
            lines,
            json,
        } => commands::read(&ctx, pane, full, lines, json),
        Verb::Status { pane } => commands::status(&ctx, pane),
        Verb::Wait {
            pane,
            until,
            timeout,
        } => {
            let timeout = timeout
                .map(Duration::try_from_secs_f64)
                .transpose()
                .map_err(|e| anyhow!("bad --timeout: {e}"))?;
            commands::wait(&ctx, pane, &until, timeout, Duration::from_millis(500))
        }
        Verb::List { owned } => commands::list(&ctx, owned),
        Verb::Close { pane, force } => commands::close(&ctx, pane, force, Duration::from_secs(1)),
        Verb::Exec { .. } | Verb::Sessions => unreachable!("handled above"),
    }
}
