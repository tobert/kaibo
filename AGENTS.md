# AGENTS.md — kaibo

Kaibo is a stdio MCP server that provides an assistant agent **for other agents**.
It augments a calling agent (Codex, Claude, Gemini, local agents, etc.) with a team of
models, lending one kind of help — *consultation*: grounded, cited, read-only answers
about a codebase. The team
*perceives* what fuses into its reasoning (image input today — `view_image` and image
attachments on the model-driven tools; more modalities as the models gain them), and —
when a cast carries an `image` slot — *produces*: the `generate` tool writes artifacts
into kaibo's own media CAS (content-addressed, provenance-recorded, retrieved by the
operator via `kaibo://cas/<digest>`), **never into the project**. Recording and emitting
are always a specific mediated tool over kaibo's own store, not a general write path;
see the read-only invariant.

## For agents working here

- Keep status explicit. If you change direction, say what changed and why. If a tool or
  sandbox blocks work, report the exact blocker and the safe next option.
- Prefer a worktree for PR work. Use `~/src/wt/<repo>-<topic>` for local worktrees.
- Keep `signoff.md` as local, ignored session memory when useful; melt durable parts into
  checked-in docs before they go stale.
- Use a little 日本語（にほんご）when it fits; add ふりがな for kanji.

**Consultation: one primitive, three tools.** The primitive is `run_phase`
(`consult.rs`): a model + preamble + an *injected toolset*, run as a bounded tool
loop. Each consultation tool is that loop wearing different clothes:

- **`consult`** — the synthesis agent with `{run_kaish}` + optional caller `context`:
  one model reads the project itself (the `[orientation]` file map in its preamble
  gives it the layout up front), then answers. Supplied context is trusted starting
  evidence — it investigates for *more*, not to re-verify. The explorer phase
  (`report_preamble`) survives only for `deliberate`'s dossier and `research`.
- **`oneshot`** — the synthesis agent with **no tools**: the caller owns the context, so
  it's one upstream request, prompt in / answer out, no codebase access. The thin
  counterpart to `consult` — and the door to a model outside the caller's family.
- **`run_kaish`** — drive the read-only kaish shell directly, no model in the loop.

Both model-driven tools name their cast + answering model in a provenance footer
(`with_provenance` in `server/render.rs`), so a cross-model study sees which model
answered; `consult` also puts a header line above the answer naming `kaibo/<cast>`.

A `--no-<tool>` capability flag per tool gates the surface (all on by default; `consult` also
gates `consult_submit`, `batch` gates `batch_submit`, `generate` additionally needs the
media CAS on, and the `job_*` verbs follow their live producers — a deferred `generate`
mints a `job-N` like the other producers). A tool also needs a cast that can **staff**
it, or its route is dropped;
a server left with nothing advertised is refused at startup, by either road. See
`CAST_ENUM_RULES` and `live_tools` in `server.rs`, and "Tool gating" in `docs/config.md`.
Multi-provider over `rig-core`: a **`ProviderKind`** is the wire protocol (keyed
Anthropic / DeepSeek / Gemini / OpenRouter, plus **`openai`** for any OpenAI-compatible
endpoint). A **`[backends.<name>]`**
(`config.rs`) is a *named connection* of a kind with its own base URL and key source —
so two `openai` backends (hosted GPT and a local Gemma/llama.cpp server, say) can be
live at once. A **`[casts.<name>]`** is a model team mapping each reasoning role
(`explorer` / `synth`, with a `vision` pin where a slot reads images) to a
`"backend/model-id"`, freely cross-backend, so one cast can pair a local explorer
with a hosted synth; a call picks its team with the `cast` arg. Backends and casts come from a built-in registry merged under an XDG
`config.toml`, `KAIBO_*` env, then CLI flags (precedence: per-call > CLI > env > file >
built-in); a missing config file is a non-error. See `docs/config.md`, and
`docs/casts.md` for the backends/casts design rationale. kaibo never modifies the
project and runs no external command except the one its own config declares —
`api_key_cmd`, the operator-side key fetch: argv-only, stdin closed, time-boxed,
output never logged, unreachable from the model-facing shell (see the operator
surface rule in the invariants).

## Invariants — do not weaken without a failing-first test

- **Read-only is the product.** Enforced in `src/sandbox.rs` by four *structural*
  levers — there is no hardcoded denylist: (0) a minimal feature surface (only the
  `localfs` axis; `subprocess`/`git`/`host`/`os-integration` are OFF, so
  `exec`/`spawn`/`kill`/`git`/`ps` are never compiled in), (1) a read-only mount
  (every write/delete/`mkdir`/`touch`/`dd of=` is refused at the VFS layer), (2)
  `MemoryFs` at `/` (paths outside the project land in ephemeral scratch, never on
  disk), and (3) external commands disabled. The `Blocked` wrapper survives only for
  the config-driven `[sandbox].disable_builtins`, which can make the box *stricter* —
  see the module doc-comment. Any change here keeps `tests/sandbox.rs` green and adds
  a test that can fail. **The shell writes nothing and kaibo never touches the project**
  (no kaish write path; the four levers unconditional). Read-only is scoped to what the
  *model can steer* — kaish's VFS never sees kaibo's own state. kaibo keeps handler-side
  state (sessions, batch handles, and background jobs, the latter two recovered on demand via `job_list`) only
  through the persistence store (`src/store.rs`) at a **fixed XDG path no model controls**:
  refused if it resolves into any allowed tree (`tests/store.rs`), and written via turso
  plus a **blessed `create_dir_all`** that `tests/no_write_path.rs` carves out. That store
  was the one deliberate write surface; the **media CAS** (`src/cas.rs` — generated
  artifacts) is the second, and the MCP socket file (`src/http_socket.rs`) the
  third, under the same discipline: a path no model controls (the XDG runtime dir by
  default, `[server.http] socket` to move it), refused if it resolves into an allowed tree
  or sits in a directory another user could replace, and written only through its own
  blessed markers. The CAS is safe by *shape*, not
  policy — **the address is the content hash**, so its API has no destination-path
  parameter for a model to aim; it is write-only (`create_new`; no unlink/truncate/rename,
  so an edit is copy-on-write) and never mounted into kaish, whose read side would
  otherwise enumerate every project's artifacts. `tests/no_write_path.rs` blesses only
  individually **marked lines**, each pinned to its file *and to the specific call it
  excuses*, with the tree-wide total pinned to an exact count. So a new write site cannot
  ride in behind an existing marker, and a marker cannot excuse a call it was not blessed
  for. That test is the source for which lines are blessed and how many; read it there
  rather than restating it here. Every other `std::fs` mutation in `src/` fails the guard.
  Anything further that must *record* or *emit* is its own individually-gated mediated
  tool, never a general filesystem escape hatch or a loosening of the four levers.
  Read-*scope* is also bounded: every call's path must canonicalize (symlinks,
  `..` resolved) into the allowed set (`--root` / `--allow-path`, launch cwd when unset).
  Enforced in `server.rs::resolve_root`, with tests in `tests/containment.rs`.
- **Operator surface vs. the model team — do not blur.** The trust model the whole
  design rests on: the model-facing shell cannot modify the world (unconditional, above),
  and kaibo acts only on *kaibo's own* things (the XDG state dir and media CAS) through
  individually-gated, narrow surfaces — the project untouchable from every path. The line
  this draws: kaibo's **tools** (the MCP verbs, the CLI subcommands) are the **operator**
  surface — the client model / CLI caller sees kaibo's own state and config (sessions,
  batch handles, `kaibo://config`) because it is the operator's proxy. The **inner model
  team** (explorer/synth) never does: it works one question, and kaibo state spans
  projects, so surfacing it to a cast is a cross-project leak. Concretely — **model-facing
  kaish never grows `jobs`/`ps` or any kaibo-state builtin**; operator job/state visibility
  lives only in the tools (MCP, CLI, later the REPL), never in the shell we hand a model.
  The one operator-side *resolve* surface — the config-declared `api_key_cmd` (a backend's
  key from a command like `op read`; note this is a READ surface, unlike the store/CAS
  record/emit surfaces) — follows the same line: config-gated, argv-only (no shell),
  stdin closed, `KEY_CMD_TIMEOUT`-bounded, output never logged, and reachable only
  through `Backend::resolve_key` at client construction, which the model-facing kaish
  (sandbox lever 3, unchanged) can never reach. The model can *trigger* it by calling a
  tool on a cmd-backed backend, but cannot control its argv or environment. A sign-in
  (`auth`, `src/oauth/`) follows the same line: only `kaibo login` writes a grant, into the
  credentials db (`CredentialStore` in `src/store.rs`, a separate file at a fixed XDG path
  in a directory kept at mode 700, under the store's containment and single-open-helper
  rules), and a model call can trigger a refresh against the token endpoint stored with
  the grant, never choose it.
- **Persistence engine (turso) — do not weaken.** Pure-Rust `turso`, **exact-pinned**
  (`=0.8.x` — `.db-tshm` format and API both drift between releases) with
  **`default-features = false`** (defaults pull mimalloc's global-allocator hijack + fts)
  and **`sync` off** (it materializes a network stack, breaching stdio-only + the
  aws-lc-free tree). **One DB-open helper**, MP-WAL hardwired on for 64-bit Unix: a mixed
  MP/non-MP open of one file **silently loses acknowledged writes** (turso's own guard
  against it is unenforced), so any second open-site is a data-loss bug — crash over
  corrupt. Windows / non-64-bit-Unix run single-process; the concurrent-open case
  (`SingleProcessLocked`) is the **one** carve-out to loud-fail-at-startup — it warns and
  degrades to in-memory sessions (so an auto-restarting MCP client can't crash-loop),
  surfaced in the log and as `persistence.active = false` in `kaibo://config`; every other
  open error stays fatal. Connect-per-operation, never a shared `Connection`. See
  `src/store.rs`, `main.rs`.
- **stdio by default; two bound sockets, neither on a network address.** kaibo can read a
  filesystem, so a socket is a door to it. `tests/no_bind.rs` pins both bind sites in
  `src/`: `kaibo login`'s sign-in callback (`src/oauth/callback.rs`), loopback only, started
  only by that CLI command, closed after one sign-in or 5 minutes; and the opt-in MCP
  transport (`src/server/http.rs`, a preview), a **Unix socket** (`src/http_socket.rs`) and
  never a TCP listener. That socket is off by default, mode `0600`, at a path outside every
  allowed tree, and each accepted connection's peer uid must be kaibo's own; the door is the
  file mode, so there is no token. Never bind a network address for MCP, and change these
  rules only with a failing-first test in `tests/http_transport.rs` and `tests/no_bind.rs`.
  `kaibo serve --connect` (`src/bridge.rs`) *dials* that socket and binds nothing: a stdio
  process that copies MCP messages to the daemon. It checks that the socket's server runs
  as the same user before it forwards, holds no handler or keys, and writes nothing. The
  **daemon** is the long-lived `kaibo serve --http` process; "daemon" means only that.
- **kaish is `!Send`.** The kernel runs on a dedicated thread behind `KaishWorker`;
  rig tools require `Send` futures. Don't hold the kernel across an `.await`.
- **TLS is rustls + ring, no aws-lc / no OpenSSL.** The whole tree must stay free of
  `aws-lc-sys` and `openssl-sys` (both are C/cmake) so we ship fully static single-
  file binaries — musl links with nothing but a Rust toolchain. reqwest is built
  `rustls-no-provider` and we install ring at every client build site (`src/tls.rs`);
  `tests/tls.rs` proves a real client builds, and `cargo tree -i aws-lc-rs` must come
  back empty. The trap: enabling reqwest's `rustls` feature (directly, or via
  rig-core's default features, rig-reqwest's default features, or otlp's `reqwest-rustls`)
  silently re-pulls aws-lc (rig-reqwest's also pulls `webpki-root-certs`, the bundled-roots
  crate) — the Cargo.toml comments mark each of those four off, and `cargo tree -i
  webpki-root-certs` must come back empty too, for every target we build (`--target all` lists it through `rustls-platform-verifier`'s wasm32-only dependency). rig gets kaibo's own client through
  `From<reqwest::Client> for ReqwestClient`. See **Build & release**.

## Working here

- **TDD.** Tests that can and will fail. The sandbox boundary gets failing-first
  tests — and we prove they actually work (e.g. mount the project writable with
  `LocalFs::new` instead of `read_only`, watch the write-denial tests fail).
- **Tests start from a blank environment.** A test that spawns the kaibo binary
  clears the child's env (`env_clear()`) and rebuilds only what it means — temp
  `HOME` and XDG roots — never an enumerated `env_remove` list, which rots the day
  a new variable ships. In-process tests inject env through `load_with`'s map, not
  the process environment. So a developer's keys and `KAIBO_*` overrides can never
  change what a test observes (`tests/mcp_stdio.rs` is the model).
- **`docs/sandbox-probes.md` is the read-only/containment audit runbook.** The
  `cargo test` suites are the continuous guard; that doc is how we *live-test* the
  shipped boundary now and then (write/external/read-escape/env/path batteries via
  `run_kaish`, plus an optional model-driven pass). It's framed as **defensive** work
  — auditing our own claims — and routes adversarial framing to a **local** cast so a
  remote classifier never sees it. Re-run it when the sandbox rules or the VFS change — a
  `kaish-kernel` or `kaish-vfs` bump counts, and the 2026-07-18 run is the model — and
  stamp the "Last run" line. A release by itself is not the trigger: the `cargo test`
  suites guard every commit, so a release that touched neither the rules nor the VFS
  gives the battery nothing new to find.
- **Model loops are tested offline.** A scripted `ModelSource` in
  `src/test_support.rs` (`#[cfg(test)]`) — rig's `MockScript` wire over our own `Transport` — drives the *real* consult loop with no
  network — the synth's reads, session replay, turn-cap recovery. It's
  **content-driven, not consumption-ordered**: a responder branches on the inbound
  `CompletionRequest` (preamble, transcript, `tool_choice`) keyed by model id, the way
  a real model reads the whole request each call. That's deliberate — rig can run a
  turn's tool calls concurrently, so a queue-pop mock ("Nth call → Nth
  step") would race the day a turn emits two tool calls or someone bumps concurrency,
  and the finalize replay (`tool_choice::None` ⇒ answer-now) falls out for free.
  Two primitives — response strategy + a request log — so new cases (multi-sweep,
  model routing, error injection) are new responders, not harness changes. The seams
  take their model on the `Arm`: tests pass a `ScriptedClient` through `Arm::new`
  into the entry points (`run_phase`, `consult_with`, `consult_session_turn`),
  while the public `consult`/`oneshot` run on arms the server resolves with
  `Arm::from_slot` — the single live construction point, where a wire and kaibo's HTTP
  transport become a type-erased `Llm`. A scripted response's `raw` is a bare
  `serde_json::Value`, so a responder can hand back any provider's *raw* payload shape
  (`with_raw`) — that's what drives `completion_watch` offline.
- **Seeing what the provider said.** rig's final answer carries no provider
  `finish_reason`. `Watch` (`src/completion_watch.rs`) is an `AgentHook` on every
  completion dispatch — `traced`'s sibling, transparent — recording each turn into a
  per-call `CompletionLog` that `run_phase_logged` hands back, tool-loop turns included,
  and the last turn's reason onto the `run_phase` span. Retries live beside it
  (`src/completion_retry.rs`): transient 429/5xx in an `HttpClientExt` wrapper, malformed
  generations in a turn hook. Provider-agnostic by construction: the reason is read
  out of the serialized raw response under the spellings providers ship, so an unknown
  shape degrades to `None` instead of needing a new match arm. The single-shot phases
  (`oneshot`, `deliberate` direct) skip the agent entirely via `Arm::complete` — one
  request, built with rig's own `CompletionRequest::new` so both paths move together on
  a rig bump.
- **The tracker and the devlog live outside this repo.** Open work and the
  shipped-work narrative moved out on 2026-08-13; the repo keeps code, tests, docs, and
  `CHANGELOG.md`. Their content up to that date is still readable in git history at
  `dc61620`. If you are working here without access to them, the pull requests and the
  changelog are the record — write the *why* into the PR body, which becomes the merge
  commit, and the entry into `CHANGELOG.md`.
  - The two disciplines they carried still apply wherever they now live: a tracker holds
    **open work only**, and an entry is *deleted* when it ships rather than marked done;
    a devlog entry is written from the agent's own perspective and **rides the PR that
    completes the arc**, never landing as follow-up work.
- **`kaish-kernel` is a published crates.io dep** (pinned in `Cargo.toml`), still
  under active development upstream. A version bump can change its API — when you
  bump, adapt kaibo to the new shape, don't pin around it. (If you're co-developing
  kaish locally, a `[patch.crates-io]` to `../kaish/crates/kaish-kernel` is the way
  — keep it out of committed `Cargo.toml`.) `kaish-mcp` is a useful reference
  sibling, not a dependency.
- **Provider model ids drift.** Built-in defaults (`config.rs::default_models`, keyed
  by `ProviderKind`) seed the built-in casts; rig's bundled model consts are often
  retired. Cross-check the pal configs. Per-cast model overrides live in the XDG
  `config.toml`.

## Build & release

kaibo ships as a single static-ish binary per platform, built by
`.github/workflows/release.yml` on a `v*` tag (also `workflow_dispatch` to smoke the
matrix). This is feasible *because* the TLS invariant above keeps the tree free of
cmake/autotools C (no aws-lc, no OpenSSL) — ring's small C/asm compiles with zig or
the platform cc alone.

- **Linux → fully static** via `x86_64`/`aarch64-unknown-linux-musl`, built with
  `cargo zigbuild` (zig is the cross C compiler/linker for ring's small C/asm). The
  result is `statically linked` / `not a dynamic executable` — runs on any distro.
- **macOS** isn't truly static (Apple forbids static libSystem) but is self-contained
  — a plain `cargo build --release` per arch, depending only on always-present system
  libs.
- **Windows** statically links the CRT via `+crt-static` in `.cargo/config.toml`, so
  it's one self-contained `.exe` (no VCRedist; rustls/ring means no OpenSSL DLL).

Local musl repro (no system zig needed): `pip install ziglang` in a venv,
`cargo install cargo-zigbuild`, then `cargo zigbuild --release --target
x86_64-unknown-linux-musl`. Verify the boundary with `cargo tree -i aws-lc-rs`
(empty) and `ldd target/.../kaibo` (`not a dynamic executable`).

## Writing for models

Every prompt, preamble, tool description, help line, and error string is text some model
reads. When we touch one, we **re-read the whole block and judge it whole** — not the diff
by itself.

The rules for *how* our prose reads are below, absorbed from kaish's writing-style
guidance so they stand on their own here. kaish keeps a small, predictable subset of `sh`
so existing shell skill transfers; we keep a small, predictable subset of English for the
same reason. That subset serves both readers we have: a person configuring kaibo, and the
model that reads the same words. Files sort by *weight* — how strictly these rules apply
to that file — and kaibo's files sort like this.

| Weight | kaibo files |
|---|---|
| Full | every tool `description` and schema param doc in `server.rs`; every clap `about`, arg doc, and `--help` line in `cli.rs`; **every error, refusal, and diagnostic string a tool or command returns** |
| Partial — keep the terms and the published/internal boundary; relax the rest | preambles and the kaish cheatsheet (`consult/prompts.rs`, `kaish_syntax.rs`), and `///` on `pub` items |
| Terms only, one line per bullet | `CHANGELOG.md` |
| Terms only | `README.md`, `docs/*.md` |
| Exempt | the devlog, wherever it lives — it tells the story from one person's view, and that needs a voice |

**Error strings carry the Full weight above — every rule in the guide applies — and they
are the most valuable prose we own.**
A model reads a refusal more often than it reads a description, and it reads one at the
moment it is blocked — so a refusal changes what the model does next more reliably than any
other text we write. Name three things: what was refused, why, and what to do instead.
`SaveError` in `src/artifact.rs` and `inert_explorer_args` in `src/server/dossier.rs` are
the two to copy.

**Some text kaibo writes reaches a model; the rest never does.** *Published* means kaibo
sends it to a model: a tool `description`, a schema param doc, a clap arg doc, a help topic, an
error string. Everything else is internal — a `///` on a private item, a `//` line, a
module doc-comment — and internal is where implementation detail belongs. The test for a
published sentence is not whether it names an internal detail, but whether the reader needs
that detail to predict what kaibo does. `src/server/dossier.rs` holds its whole design
argument in the module doc and publishes none of it.

**Rulings.** Each of these answers a question the first audit of this guidance could not
settle from the guide alone (2026-08-07, `src/cli.rs`).

- **A subcommand's one-line summary is imperative**, like an example label: it sits beside
  the command name and says what running it does. "Ask one question and exit", not "A
  one-shot question".
- **The 2048-character budget is `server.rs`'s alone.** It is a host truncation of MCP
  instructions and tool descriptions. `--help` has no such limit, so a `cli.rs` line that
  needs a second sentence to state a default or a consequence gets one.
- **Backticks are the only markdown in a clap doc comment.** clap prints the rest
  literally, so `**bold**` reaches the reader as asterisks.
- **A refusal fixable only in config.toml names the exact key, then `kaibo example-config`
  for the shape.** The CLI caller is a person or an agent with file access; both can act on
  a key name, and neither can act on "configure it properly". Name `kaibo configure` only
  when the fix is multi-step setup rather than one key.

Three audiences are optimized differently:

- **Client-facing text** — the MCP server instructions and each tool's `description`
  in `server.rs`, read by the *calling* agent. Density is existential here because it's
  *resident* cost: an unused tool still bills the user every session. Hard numbers
  (measured 2026-07-01): Claude Code truncates the instructions **and each tool
  description at 2048 characters** (per server, hardcoded, silent). Claude Desktop
  never shows instructions to the model at all, so **every description stands alone** —
  a model that read nothing else still picks the right tool. In deferral hosts (Claude
  Code, Codex) tool schemas default to names-only *and* the instructions double as the
  tool-search **retrieval index** — the opening lines decide whether our tools get
  *found* (front-load the words a working agent would search for: "codebase", "review",
  "second opinion", "read-only", "batch"); pin a front-door tool resident with
  `_meta["anthropic/alwaysLoad"]` (we pin `consult`). So: the first 2048 characters are
  the whole resident pitch. Decisions above the line (what kaibo is, the casts, scope,
  that an async lane exists); execution detail lives in schemas and resources *named
  from above the line*. The `instructions_*` budget tests in `kaish_syntax.rs` enforce
  the ceiling — a new clause must displace an old one. Terse, concrete, no clause that
  doesn't pay rent.
- **Agent-facing text** — preambles, the kaish cheatsheet, the casts' answering
  instructions, read by the commercial models *we* drive, with windows in the hundreds
  of thousands to millions of tokens. Here verbosity is *licensed where it shapes
  behavior*: say it a few ways, frame positively, be explicit (see **Driving the
  models**). Verbose to install behavior, never verbose by default — plain is not terse:
  keep the repetition that installs an obligation, drop the decoration around it.
  **Vocabulary choices** binds hardest on this audience, for the reason stated there.
  `built_in_preambles_are_written_without_em_dash_clause_chains` holds the mechanical
  half.
- **Operator-facing docs** — `docs/config.example.toml`, `docs/config.md`, `README.md`.
  The first two are **embedded in the binary** (`include_str!`) and served as
  `kaibo://config/example` and `kaibo://config/guide`, so a model reads them as often as
  a person does. They are shipped product, not repo notes: technical reference, not a
  record of how we decided. State the rule, name the default, show the shape, and keep the
  rationale to the clause after the dash — the argument behind a decision goes in the
  devlog, and the story of the change goes in the pull request. Split the two files by
  job: the **template** says what to type (a knob, its default, one line on what it does,
  a pointer for the rest); the **guide** explains semantics and interactions. Detail that
  isn't a knob belongs in the guide — the template is read start to finish by whoever is
  configuring kaibo, so every line there is a line they pay for.

### Vocabulary choices

Keep the vocabulary small. This limits the number of *distinct words*, not the length of
the text — a familiar word may need a longer sentence, and that trade is the right one.
Our synths are mostly not English-first (DeepSeek, GLM, Qwen, Kimi) and the small local
models fixate on odd phrasing, so a figure of speech is a comprehension tax charged to
exactly the models we most need to work well.

Use plain words instead of figures of speech. The intended meaning must be available from
the words themselves, in second-language and partial-context reading.

Use American spelling to match the corpus: `modeled`, not `modelled`.

### One term, one meaning

Pick one word for each concept and keep it. Do not vary a word for style. When a term
carries a behavioral guarantee, its definition belongs in the Terms table below.

A term may differ between published and internal text, but only deliberately and only one
way each: `survey` is what published text calls one explorer investigation pass, and
`sweep` is what the code calls it. Both are in the table so the split is recorded rather
than rediscovered.

`surface` can hide the thing it names. In published text, name the tool schema, the error
message, the help topic, or the config key.

Cross-references take one form per target: `kaibo://config` for a resource, `docs/config.md`
for the guide. Link instead of re-explaining.

### Provide specific values

Give the exit code, the size, the flag, the default, and the condition whenever it is
practical. This saves a round trip and gives a model a clear observation to update on.

> Before: An oversize attachment is refused.
>
> After: An attachment over 5 MB is refused from its metadata, before a byte is read.

State the default and the condition too: "off by default", "applies to the `explorer` slot
only", "`0` removes the tool entirely".

### The example is the rule

Show the correct example before explaining it, and make the example carry the rule by
itself — a reader who sees only the example must still get it right.

> Before: **Read whole files.** `cat -n FILE` numbers every line, which is what makes a
> `file:line` citation exact.
>
> After: `cat -n src/auth.rs` — the whole file, numbered. Lead with line numbers so every
> claim cites `file:line`.

Avoid an incorrect example. When one is necessary, put the correct form first and mark the
error next to it.

### Terms

The terms that carry a stable definition. **This table is the source.** It grows when a
collision appears in real prose, not in advance.

| Term | Part of speech | Meaning |
|---|---|---|
| backend | noun | A named connection to one provider: a wire protocol, a base URL, and a key source. Two backends may share a protocol. |
| cast | noun | A model team. Maps each role to a `"backend/model-id"`, freely cross-backend. A call picks one with `cast`. |
| slot | noun | One role within a cast — `explorer`, `synth`, `vision`, `image` — and the model bound to it. |
| arm | noun | A resolved slot: a built client plus the request shape for that model. The one live construction point is `Arm::from_slot`. |
| lane | noun | How a synth is driven: `interactive`, `batch` (a provider's offline queue), or `direct` (a big local model kaibo runs itself). |
| phase | noun | One model, one preamble, one injected toolset, run as a bounded tool loop. `run_phase` is the primitive. |
| survey | noun | One explorer investigation pass, ending in a cited report. `deliberate` builds its dossier from one. **The published name.** |
| sweep | noun | The same thing in code — module names, identifiers, comments. Not published. Retiring from published prose, not yet finished; `docs/` is converted, the preambles, tool descriptions, and CLI help are not. As a plain verb ("omit `backend` to sweep every configured backend") it is ordinary English and stays. |
| dossier | noun | The cited evidence an offline synth reasons over in `deliberate`, gathered by an explorer beforehand. |
| client agent | noun | The agent that called kaibo (Codex, Claude, a local agent) and acts on what kaibo returns. Preambles name it on first mention, then say "that agent" where nothing else could be meant. Not "the caller" in a preamble. |
| explorer agent | noun | The model in a cast's `explorer` slot, in a preamble's own voice: it builds `deliberate`'s dossier and runs `research`. Code and config say `explorer`. |
| family | noun | A model lineage from one vendor, as in "a model outside your own family". About forty uses, one sense. Use it; do not paraphrase it. |
| allowed set | noun | The canonicalized trees a call's path must resolve into — `--root`, each `--allow-path`, and any followed worktree. The read boundary. |
| published | adjective | Text kaibo sends to a model: a tool `description`, a schema param doc, a clap arg doc, a help topic, an error string. Everything else is internal. |


## Driving the models

How kaibo talks to LLMs — project defaults, made local so any agent here inherits them.

- **Thinking ON by default**, every model that supports it, both phases (Anthropic
  `thinking`, Gemini `thinkingConfig`, DeepSeek reasoners; in rig via
  `AgentBuilder::additional_params`). The depth is worth the latency/tokens — the
  provider probe showed thinking-capable answers materially deeper than thin ones.
- **Request shaping is model-aware, not just provider-aware** (`ModelShape` in
  `consult.rs`). The thinking block fits the *model*: Anthropic's adaptive tier (Opus
  4.6+/Sonnet 4.6/Fable 5) takes `{type:"adaptive"}` + `output_config.effort` and
  rejects `budget_tokens`/sampling outright; older Anthropic + Haiku 4.5 take
  enabled-budget; Gemini's 3-line takes `thinkingLevel`, 2.5/3.5 `thinkingBudget`.
  Reasoning depth is **per-role effort** (`explorer_effort`/`synth_effort`, default
  `high`) mapped to each provider's field. Boundaries are empirical — a built-in
  classifier with a `thinking_style` config escape hatch; confirm a new model with a
  live probe, don't guess (`tests/consult.rs` has the `#[ignore]`d Anthropic probes).
- **Large token headroom**, because reasoning eats the *completion* budget. Default
  `max_tokens` generously (16k+, not 4k) for every phase — thinking-on means a thin
  budget starves the answer (a Gemma probe spent all 300 `max_tokens` on
  `reasoning_content` and returned empty `content`, `finish_reason: length`). If one
  provider rejects a large value, cap *that arm*, not the global (older DeepSeek
  reasoners capped low; the V4 hybrids advertise 384K output, so the cap is
  per-model — confirm before assuming). Interaction shape behind this: few
  high-value turns, not long chats — spend the budget on depth per turn.
- **Start the model's narrative — a role, not a capability.** Every preamble opens on
  who the model *is* on kaibo's team ("You are the synthesis agent…", "You are the
  explorer…"), in the vocabulary the code already uses for the slots
  (`ModelRole::Synth`/`Explorer`) — an identity is something a model acts *from*, where
  "a capable model" only described it. Obligations ride that identity instead of
  trailing a rule list: the synth's final turn *is* the answer, the explorer's last turn
  *is* the report. And **no length estimates, word counts, or size targets, anywhere** —
  a size cue is a *stopping* cue, and the failure we actually measured is a driver
  stopping too early (a DeepSeek consult ended a turn at 16 of 200 with 14 output
  tokens, no text, a `grep` as its last act — reported as success). Order and obligation
  are what work: "lead with the conclusion … then let your reasoning build under it".
- **Positive prompt framing.** In preambles, tool descriptions, and cheatsheets,
  reinforce the behavior we *want* resident in the weights — say it a few ways —
  rather than prohibiting what we don't: "ground every claim, cite the `file:line`"
  over "never invent citations", and treat naming the edge of the evidence as a
  normal grounded move. Blanket "never X" can light up the very pathway it names and
  make weaker/local models (Gemma especially) fixate or loop. Lead the kaish
  cheatsheet with the good idioms (`cat -n`, `grep -rn`, numbered spans — they produce
  the accurate `file:line`s we reward), not a flat builtin list.
- **Trust grounded evidence; steer toward acquisition, not verification.** When a
  phase is handed context (an explorer report, a prior turn, pasted source), frame
  a grounded `file:line` as *trusted* — the explorer read the real span and is
  rewarded for accurate cites, so a synth re-deriving it just burns turns it
  could spend reasoning. The behavior
  to install is *get more when the context isn't enough* (an unquoted span, a whole
  file or large chunk for the full picture, a detail left open, anything the
  question reaches past) — not *re-confirm what's likely right*. This is also the
  better anti-bias posture: bias lives in a report's gaps and framing, not its cited
  facts, so the cure is investigation that *extends* the context, not re-checking it.
  Keep a "the code is the only ground truth" tiebreaker for genuine conflicts (it
  fires only when one is noticed; it doesn't send the model hunting). See the context
  framing in `consult.rs` (`consult_preamble`, `consult_user_prompt`) — the seam that
  absorbed the old standalone `synthesize`.

## Commit style

Commit and pull request bodies should usually summarize the decisions behind the
change, **drawn from the conversation with the user**. Commit messages briefly explain
what happened as context for the more important task of explaining the decisions we
made.

Credit the loop in trailers when it materially shaped the change. Use `Co-authored-by`
for an agent that wrote or substantially rewrote the patch and `Reviewed-by` for a
model or tool review that changed confidence or content (for example, a kaibo cast
review). Prefer concrete names and stable identities when the host supplies them; if it
doesn't, name the model/tool plainly in the PR body instead of inventing an email.

Stage deliberately. Do not use `git add -A`, `git add .`, or broad globs when preparing
commits; stage only the files intentionally changed for the current task. Check
`git status --short` before committing, and leave unrelated/untracked user files alone.

## Pull requests & the changelog

Every change lands through a pull request — `main` is never committed to directly.
This is for **transparency**: kaibo is used by other people's agents, and the PR
trail is how a user can see what we're up to — what changed, why, and what review it
got — without reading the diff. So the discipline isn't about code risk; it holds
even for a one-line doc fix.

- **Branch → PR → review → merge, always.** Every change starts on a branch and goes
  up as a PR. There is no "small enough to push to `main`" carve-out — the point is
  the visible trail, and a trivial change is trivial to review and merge. Dogfood the
  review: run a **cross-family** pass over the diff — a different model lineage than
  wrote it (`/code-review`, or kaibo's own `consult`/`oneshot` aimed at the change) —
  before merge. Scale the review to the change (a doc fix is a glance; a sandbox or
  TLS change is a hard look), but don't skip the PR.
- **Stacked PRs — temporary guidance (GitHub public preview, 2026-07).** When one
  change builds on another unmerged change, prefer a native GitHub stack over sibling
  PRs racing to `main` — the stack resolves their overlap once, before any merge.
  Primer: the CLI is `gh stack` (`gh extension install github/gh-stack`).
  `gh stack link <bottom> <top>…` retrofits open PRs or branches into a stack,
  retargeting each PR's base onto the one below; `gh stack init`/`add`/`submit` is the
  local-first path. `gh stack merge` lands a layer plus every unmerged layer below it
  in one all-or-nothing operation, and layers above a merged one rebase and retarget
  automatically — a linked stack cannot strand a PR on an already-landed base branch.
  Layers touching the same files still need a real rebase on the branch: additive
  docs files (changelog, tracker, devlog) resolve as the union in stack order, code
  conflicts resolve on their logic, then re-run the gates and push
  `--force-with-lease` (`gh stack submit` when using local tracking). An
  *unstacked* PR keeps the manual base check before merge:
  `gh pr view <N> --json baseRefName`. Delete this guidance when the harness injects
  stack awareness or the models carry the feature natively.
- **Every user-facing change updates `CHANGELOG.md`** under the top *unreleased*
  section, in the Keep a Changelog buckets (Added / Changed / Fixed / Security / …).
  Write what a *user* notices, not the file diff. Internal-only refactors need no entry —
  the git log is their record, the same way a tracker entry is deleted when it ships
  rather than marked done.
- **A changelog bullet is one line: the change, and at most one clause of reason.** The
  full reasoning belongs in the pull request body, which becomes the merge commit, so the
  bullet does not carry it. If a bullet needs three numbers and three reasons, write three
  bullets. **Entries get shorter over time.** When you add an entry, shorten any entry near
  it that is longer than one line, and shorten the whole unreleased section before you
  retitle it for a release. Someone scanning for what changed should not have to read the
  reasoning behind it.
- **Cutting a release.** Bump `version` in `Cargo.toml`, retitle the unreleased
  section to `## [X.Y.Z] — <date>` and open a fresh empty unreleased section above it,
  then tag `vX.Y.Z` — `.github/workflows/release.yml` builds the platform matrix on a
  `v*` tag. Before tagging: confirm the `kaish-kernel` and `turso` pins are current
  *and* carry no known unfixed bug — current is not the same as good, and a bump is
  often what finds one, so hold the release for the patch and keep developing on the
  pin (a merge is reversible; a release is not). Verify `cargo tree -i` is empty for
  `aws-lc-rs` and `mimalloc` and the musl binary is `not a dynamic executable`. Re-run
  `docs/sandbox-probes.md` when this release changed the sandbox rules or the VFS — a
  `kaish-kernel` bump is the common case, so check the pin first.
  After the release publishes: run the README "Verify a download" commands against a
  fresh asset (`gh attestation verify`, `cosign verify-blob` with the new tag's
  identity) — the tag-gated publish job signs releases, and signing an operator can't
  verify is theater, so prove it the way a user would. Then run `scripts/bump-tap.sh
  vX.Y.Z` to point the Homebrew tap (`tobert/homebrew-kaibo`) at the new release — it
  reads that release's `.sha256` sidecars and pushes with your own `gh`/git auth, so
  there's no CI secret to rotate. Deliberately manual: releases are human-cut, so this
  is the ritual's last step, not a workflow job.
- **kaish pin.** Currently `kaish-kernel = "0.20.0"` (from 0.19.0; the 0.14.1 to 0.17.1
  jump's breaks are in that PR).
  **When you bump kaish, run the shell — a green build is not the check.** That bump's
  four behavioral changes all reached the model-facing surface and none broke
  compilation; two made kaibo's own prose false. Diff the composed contract under both
  versions with a throwaway crate calling `compose(&Recipe::tool_description(), …)`,
  then probe the shell by hand. And **grep for any idiom you correct — a kaish idiom is
  never in one file** (the `grep -rn PATTERN .` fix landed in six). Each bump's own
  story stays in its PR.
