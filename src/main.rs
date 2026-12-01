//! kaibo — read-only codebase consultation, as a stdio MCP server and a CLI.
//!
//! Bare `kaibo` (and `kaibo serve`) is the MCP server: ask `consult` a question about
//! a codebase; kaibo explores it read-only through kaish and returns a cited answer.
//! stdio by default. kaibo can read a filesystem, so a socket is a door to it: the one
//! MCP socket is the opt-in Unix socket (`kaibo serve --http`, see `kaibo::server::http`),
//! owner-only, with no network address. Logs go to stderr; on stdio, stdout carries the
//! MCP transport.
//!
//! `kaibo consult "…"` and `kaibo config` are the CLI front door (see `kaibo::cli`),
//! for CLI-first agents, scripts, and humans without an MCP client. Every existing
//! MCP client config keeps working unchanged: a bare invocation is still the server.
//!
//! Configuration layers, highest wins: CLI flags > `KAIBO_*` env > the XDG
//! `config.toml` > built-in defaults. See `docs/config.md`.

use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;
use rmcp::service::ServiceExt;
use rmcp::transport::io::stdio;
use tracing_subscriber::{fmt, prelude::*, EnvFilter};

use kaibo::cli::{Cli, Command, CommonArgs, ServeGates};
use kaibo::config::Config;
use kaibo::mcp_log::{self, McpBridgeLayer};
use kaibo::server::KaiboHandler;

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    // The shared flags live on `cli.common` (globals, usable before or after the
    // subcommand); each arm consumes them alongside its own payload.
    match cli.command {
        // Bare `kaibo` and explicit `kaibo serve` both run the MCP server on the same
        // flags — the compatibility contract for existing client configs. `serve()`
        // stands up its own OTLP guard and flushes it before returning (no
        // `process::exit` on this path, so a plain `Drop` would already be safe here —
        // it does the flush explicitly anyway, to keep both paths' shutdown visible
        // and symmetric).
        None => serve(cli.common, cli.gates).await,
        Some(Command::Serve(gates)) => serve(cli.common, gates).await,
        // Every other subcommand is a CLI front door: it owns its exit code (0 answer
        // / 2 usage / 3 setup / 4 consultation failure; kaish passes through its own
        // code) and always leaves through `std::process::exit`, which runs no
        // destructors. So telemetry is stood up here, BEFORE the subcommand runs, and
        // flushed here, AFTER it returns but BEFORE `exit` — a guard merely dropped
        // at the end of this block would never run (`exit` skips it) and every
        // buffered span from the run would be lost silently. `init_cli_telemetry`
        // returns `None` (the common case: telemetry unconfigured) without installing
        // anything, so a default CLI run is unchanged.
        // Recovery guidance must work even when config or telemetry is broken.
        Some(Command::ConfigGuide) => {
            std::process::exit(kaibo::cli::run_config_guide());
        }
        Some(Command::HttpGuide) => {
            std::process::exit(kaibo::cli::run_http_guide());
        }
        Some(Command::HostGuide(args)) => {
            std::process::exit(kaibo::cli::run_host_guide(&args));
        }
        Some(command) => {
            let otel_guard = kaibo::cli::init_cli_telemetry(&cli.common).await?;
            let code = run_command(cli.common, command).await;
            if let Some(guard) = otel_guard {
                guard.shutdown();
            }
            std::process::exit(code);
        }
    }
}

/// Dispatch a non-`serve` subcommand to its CLI front door and return its exit code.
/// Split out of `main` so telemetry setup/flush (see [`main`]) wraps every arm in one
/// place instead of being repeated per-arm.
async fn run_command(common: CommonArgs, command: Command) -> i32 {
    match command {
        Command::Serve(_) => unreachable!("serve is dispatched directly in main, before this fn"),
        Command::Consult(args) => kaibo::cli::run_consult(common, args).await,
        Command::Oneshot(args) => kaibo::cli::run_oneshot(common, args).await,
        Command::Decide(args) => kaibo::cli::run_decide(common, args).await,
        Command::Research(args) => kaibo::cli::run_research(common, args).await,
        Command::Deliberate(args) => kaibo::cli::run_deliberate(common, args).await,
        Command::Kaish(args) => kaibo::cli::run_kaish(common, args).await,
        Command::Batch(args) => kaibo::cli::run_batch(common, args).await,
        Command::Jobs(args) => kaibo::cli::jobs::run_jobs(common, args).await,
        Command::Generate(args) => kaibo::cli::run_generate(common, args).await,
        Command::Cas(args) => kaibo::cli::run_cas(common, args).await,
        Command::Models(args) => kaibo::cli::run_models(common, args).await,
        Command::Login(args) => kaibo::cli::run_login(common, args).await,
        Command::Logout(args) => kaibo::cli::run_logout(common, args).await,
        Command::Config => kaibo::cli::run_config(common),
        Command::Configure(args) => kaibo::cli::run_configure(args.goal),
        Command::ExampleConfig => kaibo::cli::run_example_config(),
        Command::ConfigGuide => kaibo::cli::run_config_guide(),
        Command::HttpGuide => kaibo::cli::run_http_guide(),
        Command::HostGuide(args) => kaibo::cli::run_host_guide(&args),
    }
}

/// The Unix-socket front door (preview). Refuses to start with nothing to read, and
/// refuses a socket path inside an allowed tree.
#[cfg(unix)]
async fn serve_http(handler: kaibo::server::KaiboHandler, socket: Option<PathBuf>) -> Result<()> {
    let allowed = handler.allowed_set();
    anyhow::ensure!(
        !allowed.is_empty(),
        "the socket server has no allowed tree to read. A server started by a service manager \
         has no meaningful launch directory, and kaibo does not adopt one that holds the home \
         directory. Set a workspace with --root, KAIBO_ROOT, or [server] root in config.toml, \
         for example root = \"~/src\"."
    );
    let path = match socket {
        Some(p) => p,
        None => kaibo::http_socket::default_socket_path()?,
    };
    let allowed_refs: Vec<&std::path::Path> = allowed.iter().map(PathBuf::as_path).collect();
    kaibo::http_socket::check_containment(&path, &allowed_refs)?;
    kaibo::server::http::serve(handler, path).await
}

#[cfg(not(unix))]
async fn serve_http(_handler: kaibo::server::KaiboHandler, _socket: Option<PathBuf>) -> Result<()> {
    anyhow::bail!(
        "the HTTP transport is served on a Unix socket, which this platform does not offer. \
         Run kaibo on stdio (omit --http and unset KAIBO_HTTP)."
    )
}

/// Forward stdio to the daemon on the socket when one answers (`--connect`). `None` means
/// serve in-process: no daemon answered and the mode is `auto`. With `required` and no
/// daemon, the process exits 3 and says how to start one.
#[cfg(unix)]
async fn forward_to_daemon(config: &Config) -> Option<Result<()>> {
    let required = config.http.connect == kaibo::config::ConnectMode::Required;
    let path = match config.http.socket.clone() {
        Some(p) => p,
        None => match kaibo::http_socket::default_socket_path() {
            Ok(p) => p,
            Err(e) => {
                // Starting a daemon would fail for the same reason, so name the real fix.
                let why = format!("no socket path could be chosen ({e})");
                let fix = "Give the path with `--socket PATH` or `[server.http] socket`, or set \
                           XDG_RUNTIME_DIR or HOME.";
                return give_up(required, &why, fix);
            }
        },
    };
    if let Err(e) = kaibo::bridge::probe(&path).await {
        let why = format!("no kaibo daemon answers on {} ({e})", path.display());
        let fix = "Start one with `kaibo serve --http` (`kaibo http-guide` has a systemd unit).";
        return give_up(required, &why, fix);
    }
    eprintln!(
        "kaibo: forwarding to the daemon on {}; the daemon's root, allowed trees, and tool \
         gates apply, and this process's are ignored",
        path.display()
    );
    Some(kaibo::bridge::run(&path).await.map_err(|e| {
        anyhow::anyhow!(
            "the daemon on {} ended the session ({e}). The host restarts this process; \
             under `--connect=auto` the restart serves in-process while no daemon runs.",
            path.display()
        )
    }))
}

/// `auto`: say what happened and serve in-process (with this process's own root). `required`:
/// refuse, with the fix.
#[cfg(unix)]
fn give_up(required: bool, why: &str, fix: &str) -> Option<Result<()>> {
    if required {
        eprintln!(
            "kaibo: --connect=required, but {why}. {fix} Or use `--connect=auto` to serve \
             in-process when none runs."
        );
        std::process::exit(3);
    }
    eprintln!(
        "kaibo: {why}; serving in-process with this process's own root and allowed trees. \
         Set `[server.http] connect = \"off\"` to stop looking for a daemon."
    );
    None
}

#[cfg(not(unix))]
async fn forward_to_daemon(config: &Config) -> Option<Result<()>> {
    match config.http.connect {
        kaibo::config::ConnectMode::Required => {
            eprintln!(
                "kaibo: --connect=required needs a Unix socket, which this platform does not \
                 offer. Run kaibo in-process (omit --connect)."
            );
            std::process::exit(3);
        }
        _ => {
            eprintln!(
                "kaibo: --connect needs a Unix socket, which this platform does not offer; \
                 serving in-process."
            );
            None
        }
    }
}

/// Run the MCP server on stdio. The body of a bare `kaibo` / `kaibo serve` — behavior
/// is byte-for-byte what it was before the CLI restructure. `common` carries the shared
/// flags; `gates` the serve-only `--no-<tool>` toggles.
async fn serve(common: CommonArgs, gates: ServeGates) -> Result<()> {
    // The server's lifecycle belongs to whatever MCP client holds the stdio pipe, not to
    // the terminal that client happens to be running in. Left in the launching terminal's
    // process group, a stray job-control stop (Ctrl-Z, a backgrounded tab) freezes this
    // process too — and if that catches turso mid-checkpoint, a live sibling can end up
    // writing against a WAL the frozen one left half-rewritten. That is how a "short read
    // on WAL frame" corruption showed up in the wild (2026-08-14): two kaibo processes sat
    // stopped for most of a day after their parent `claude` session was suspended and
    // abandoned in its terminal tab. `setsid` moves us into our own session so the
    // launching terminal's job control can no longer reach us; shutdown then depends only
    // on the peer closing stdio (or an explicit kill), which is already the intended MCP
    // lifecycle. A failure here just means we're already a session/group leader — nothing
    // to detach from, not worth failing startup over.
    #[cfg(unix)]
    let _ = unsafe { libc::setsid() };

    // Load config before logging so `server.log` can set the filter. A config error
    // is fatal and must be visible even though tracing isn't up yet — go to stderr.
    let config_path = common
        .config
        .clone()
        .or_else(|| std::env::var_os("KAIBO_CONFIG").map(PathBuf::from));
    let mut config = match Config::load(config_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("kaibo: config error: {e:#}");
            std::process::exit(2);
        }
    };

    // CLI is the top layer: overlay it over the loaded config. A non-empty `allow_path`
    // list replaces the env/file layer.
    config.apply_cli(
        common.root.clone(),
        common.cast.clone(),
        gates.tool_disables(),
        common.allow_path.clone(),
        common.no_follow_worktrees,
        common.no_cwd,
        common.project_context_file.clone(),
        common.user_context_file.clone(),
        common.no_persistence,
        common.state_db.clone(),
        common.cas_dir.clone(),
        common.cas_max_bytes,
        gates.allow_save_artifact,
        common.max_attachments,
    );
    if let Err(e) = config.apply_http_cli(gates.http, gates.no_http, gates.socket.as_deref()) {
        eprintln!("kaibo: config error: {e:#}");
        std::process::exit(2);
    }
    if let Err(e) = config.apply_connect_cli(gates.connect.as_deref(), gates.no_connect) {
        eprintln!("kaibo: config error: {e:#}");
        std::process::exit(2);
    }

    // A stdio server may forward to a daemon instead of running one. Decided before
    // logging, telemetry, or the handler exist: a forwarding process needs none of them.
    // A server that serves the socket never connects to one.
    if !config.http.enabled && config.http.connect != kaibo::config::ConnectMode::Off {
        if let Some(result) = forward_to_daemon(&config).await {
            // Leave at once on a failure. Returning would drop the runtime first, and the
            // runtime waits for the blocking read of stdin, which ends only when the host
            // closes it: a bridge whose daemon died would then hang with its error unprinted.
            if let Err(e) = &result {
                eprintln!("Error: {e:?}");
                std::process::exit(1);
            }
            return result;
        }
    }

    // Logs MUST go to stderr; stdout carries the MCP protocol. RUST_LOG wins, else
    // the config's `server.log`. The bridge layer additionally mirrors kaibo-target
    // events to the MCP `notifications/message` channel via this channel; the drain
    // task (spawned after `serve`, once the peer exists) forwards them. Records logged
    // before then — startup — buffer here and flush when draining begins, so the
    // client sees them too.
    let (log_tx, log_rx) = tokio::sync::mpsc::unbounded_channel();
    // The pull-side ring: the bridge layer tees kaibo-target records here so the `job_wait`
    // tool can drain them on demand (the same records it streams to the client). Created
    // before the subscriber so the layer and the handler share one ring. Bounded — old
    // records age out; it's a convenience, not the authoritative job state.
    let notifications = mcp_log::NotificationBuffer::new(512);
    // Per-layer filters, not one global EnvFilter. The OTLP layer must see rig's
    // `rig::*` spans — the GenAI trace tree is the whole point — while stderr and
    // the MCP bridge stay scoped to the `kaibo` target. A single global filter would
    // gate all three to one directive, so each carries its own. RUST_LOG still wins
    // over config.log (unchanged), rebuilt fresh per layer.
    let kaibo_filter =
        || EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(config.log.clone()));
    // Stand up the OTLP exporters first, so the boxed layers' subscriber type is the
    // bare `Registry`. `None` (zero overhead) unless [telemetry] opted in; the guard
    // flushes both signals' batches on exit. A build error here is fatal — a
    // misconfigured exporter (including a logs endpoint kaibo cannot derive) is an
    // operator mistake, surfaced loudly, not silently swallowed.
    let (otel_layers, otel_guard) =
        match kaibo::telemetry::init::<tracing_subscriber::Registry>(&config.telemetry)? {
            Some((layers, guard)) => (Some(layers), Some(guard)),
            None => (None, None),
        };
    tracing_subscriber::registry()
        .with(otel_layers)
        .with(
            fmt::layer()
                .with_writer(std::io::stderr)
                .with_filter(kaibo_filter()),
        )
        .with(
            McpBridgeLayer::new(log_tx)
                .with_buffer(notifications.clone())
                .with_filter(kaibo_filter()),
        )
        .init();

    // A zero-tool server is a misconfiguration, not a mode: refuse it loudly here,
    // before serve(), with a non-zero exit so a supervisor catches it. We prefer
    // crashing over a silently useless server.
    anyhow::ensure!(
        !config.tools.all_disabled(),
        "every tool is disabled — a zero-tool server does nothing. \
         Enable at least one (drop a --no-<tool> flag or a KAIBO_NO_<TOOL> env / \
         [server.tools] entry)."
    );

    // The resolved default cast must name a real cast — fail fast rather than
    // surface a missing cast mid-call.
    config
        .resolve_cast(&config.default_cast)
        .map_err(|e| anyhow::anyhow!("default cast: {e}"))?;

    // Any [sandbox].disable_builtins must name a builtin that actually exists in this
    // build — a typo must crash here, not silently leave the builtin enabled.
    config.validate_against_builtins(&kaibo::sandbox::builtin_names()?)?;

    tracing::info!(
        cast = %config.default_cast,
        root = ?config.root.as_ref().map(|p| p.display().to_string()),
        allow_paths = ?config.allow_paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
        backends = ?config.backends.keys().collect::<Vec<_>>(),
        casts = ?config.casts.keys().collect::<Vec<_>>(),
        gating = ?config.tools,
        transport = if config.http.enabled { "unix-socket" } else { "stdio" },
        "starting kaibo MCP server"
    );
    // A fresh install (no key, no config) starts fine but can't reach a model — say so
    // loudly here so an operator watching stderr sees it, not just the client model in
    // the handshake instructions. run_kaish still works; the model-backed tools don't.
    if matches!(
        config.default_cast_usability(|k| std::env::var(k).ok()),
        kaibo::config::CastUsability::Unconfigured
    ) {
        tracing::warn!(
            cast = %config.default_cast,
            "no API key for the default cast — consult/oneshot will fail until \
             you set a provider key (env var or key file) and reconnect; run_kaish works now. \
             See the kaibo://config/example resource."
        );
    }

    // Capture the persistence and socket settings before `config` moves into the handler.
    let persistence = config.persistence.clone();
    let http = config.http.clone();
    let session_capacity = config.defaults.session_capacity;
    let handler = KaiboHandler::new(config)?.with_notifications(notifications);

    // The other road to a zero-tool server. `all_disabled()` above catches the operator
    // switching everything off, but it runs before the handler exists and reads only the
    // `--no-<tool>` flags — so it cannot see the second way the surface empties out: every
    // cast-taking tool left ON but unstaffable, with `run_kaish` and `list_models` (the two
    // tools no cast can affect) disabled. That server starts, advertises nothing, and is
    // exactly as useless as the state we already refuse, so refuse it the same way and for
    // the same reason: crashing beats running silently useless. The per-tool warnings above
    // have already named what each tool wanted; this says the surface came out empty.
    //
    // "Empty" means empty of tools that DO something — see `FOLLOWER_TOOL_NAMES`. A
    // surface of nothing but `read_cas` and the job verbs can fetch what earlier runs
    // produced and nothing else, and `read_cas` rides the media CAS, which is on by
    // default: counting it would leave this guard unable to fire on any stock install.
    anyhow::ensure!(
        handler.has_substantive_tools(),
        "no tools left to advertise — every tool is either disabled by a --no-<tool> flag \
         or has no configured cast that can staff it (the warnings above name what each one \
         needs). Fix by configuring a cast with a working provider key, or by re-enabling a \
         tool that needs no cast at all (`run_kaish`, `list_models`). `kaibo config` shows \
         the resolved casts and the per-tool verdict."
    );

    // Stand up the durable session/batch store when persistence is enabled. Opening it is
    // fallible (a bad path, a locked db, a network mount). A failure is a LOUD startup error
    // naming the escape hatch — never a silent fallback to memory (crash over silent
    // fallback) — with ONE narrow, deliberate carve-out below. The store is fed the handler's
    // resolved allowed set so its containment guard refuses a state db inside any project
    // tree. When persistence is off, the handler keeps its in-memory sessions unchanged.
    let (handler, persistence_active) = if persistence.enabled {
        let path = persistence
            .path
            .expect("an enabled persistence store has a resolved path (validated at load)");
        let allowed = handler.allowed_set();
        let allowed_refs: Vec<&std::path::Path> = allowed.iter().map(PathBuf::as_path).collect();
        match kaibo::store::SessionStore::open(&path, session_capacity, &allowed_refs).await {
            Ok(store) => {
                tracing::info!(
                    state_db = %path.display(),
                    "persistence enabled — sessions and batch handles are durable across restarts"
                );
                (handler.with_session_store(store), true)
            }
            // THE ONE CARVE-OUT (Windows / single-process platforms only): another kaibo
            // already holds the db. `store::build_database` returns `SingleProcessLocked`
            // only where MP-WAL is off (not 64-bit Unix), so this is a Windows
            // second-editor-window case; on 64-bit Unix a lock error falls to the fatal arm.
            // Crashing there would crash-LOOP under MCP clients that auto-restart servers, so
            // we WARN loudly and serve with in-memory sessions instead. Not silent: the
            // startup log says so, and `kaibo://config` shows `persistence.active = false`
            // with `enabled = true`, which the calling model can read. Every OTHER open error
            // (below) stays fatal-and-loud.
            Err(e @ kaibo::store::StoreError::SingleProcessLocked(_)) => {
                tracing::warn!(
                    state_db = %path.display(),
                    "{e} — continuing with IN-MEMORY sessions (this run will NOT persist; \
                     kaibo://config shows persistence.active=false). Close the other kaibo, \
                     point --state-db elsewhere, or set --no-persistence to silence this."
                );
                (handler, false)
            }
            // A special-cased arm, like `SingleProcessLocked` above: the generic message
            // below never mentions --root/--allow-path, which is actually the most natural
            // fix for THIS error — an allowed tree collides with the state db's default XDG
            // path only when a named tree holds the home directory (an inferred cwd that
            // does is never adopted), so narrowing the mount is usually the right move, not
            // relocating the db or giving up persistence. Still a hard, loud `Err` — no
            // silent fallback here, unlike the one carve-out above.
            Err(e @ kaibo::store::StoreError::PathInAllowedTree(_)) => {
                return Err(anyhow::anyhow!(
                    "failed to open the persistence state db at {}: {e}\n{}",
                    path.display(),
                    kaibo::store::path_in_allowed_tree_hint(&path)
                ));
            }
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "failed to open the persistence state db at {}: {e}\n\
                     kaibo never deletes this file: it holds your session history, which is \
                     model output you paid for. Fix the path or permissions if that is the \
                     problem, or run without persistence to get going right now without \
                     touching it (--no-persistence, KAIBO_NO_PERSISTENCE, or [persistence] \
                     enabled = false in config.toml). If the db really is corrupt, back it \
                     up and move it aside by hand — kaibo creates a fresh one on the next \
                     start.",
                    path.display()
                ));
            }
        }
    } else {
        tracing::info!(
            "persistence disabled — sessions are in-memory (lost on restart), \
             batch handles held nowhere"
        );
        (handler, false)
    };
    // Settle the media CAS now that persistence's runtime truth is known: disk while
    // persistence is active, in-memory (with a SEVERE warning) while it is not, off
    // when the operator said `[cas] enabled = false`. A disk-open failure is fatal —
    // crash over a silent fallback to memory, same posture as the store above.
    let handler = handler.finalize_media_store(persistence_active)?;
    // Log the resolved (canonicalized) allowed set so the operator can verify the
    // containment boundary without inspecting config files.
    tracing::info!(
        allowed_set = ?handler.allowed_set().iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
        "containment boundary"
    );
    if http.enabled {
        // Nothing forwards MCP log notifications over HTTP yet, so close the channel: the
        // bridge's sends then fail and drop, instead of piling up in an unbounded queue
        // for the life of the server. `job_wait`'s ring is separate and still fills.
        drop(log_rx);
        let result = serve_http(handler, http.socket).await;
        if let Some(guard) = otel_guard {
            guard.shutdown();
        }
        return result;
    }
    // Grab the shared log floor before `serve` consumes the handler; the drain task
    // reads it so a client `setLevel` retunes verbosity live.
    let log_level = handler.mcp_log_level();
    let service = handler.serve(stdio()).await?;
    // The peer exists now (after `initialize`, or the first request of a `2026-07-28`
    // session, which has no handshake): start forwarding buffered + live logs.
    tokio::spawn(mcp_log::drain(log_rx, log_level, service.peer().clone()));
    service.waiting().await?;

    // Flush and stop the OTLP exporter before exit (no-op when telemetry was off):
    // the batch processor buffers spans off-thread, so without this the last spans
    // are lost. The guard's shutdown caps its own time, so a wedged collector can't
    // hang us here past the server loop.
    if let Some(guard) = otel_guard {
        guard.shutdown();
    }
    tracing::info!("kaibo shutting down");
    Ok(())
}
