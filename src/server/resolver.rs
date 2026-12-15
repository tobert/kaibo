//! The shared **resolution glue** both front doors run: the MCP handler
//! ([`super::KaiboHandler`]) and the CLI (`crate::cli`). A [`Resolver`] holds the
//! resolved [`Config`] plus the canonicalized containment state (allowed trees +
//! the inferred default root), and turns a call's raw inputs into the concrete
//! pieces a consultation needs: a contained project root, a cast, per-call model
//! overrides, live [`Arm`]s, the operator's house rules / orientation / prompts,
//! and classified attachments (with the vision gate).
//!
//! The two front doors differ only in transport (MCP notifications vs. stderr
//! lines) and lifecycle (a long-lived server vs. a one-shot process); the
//! *resolution* is identical, so it lives here once. [`Resolver::from_config`] is
//! the single construction point — it computes the allowed set and the default
//! root exactly as the server always has, so a CLI invocation's cwd joins the
//! boundary the same way a launched stdio server's cwd does.
//!
//! The containment methods (`resolve_root`, `resolve_attachments`, and the private
//! `contained`/`containing_tree`) live in the sibling `containment.rs` as a split
//! `impl Resolver`, next to the boundary doc-comment they belong with.
//!
//! Not pure lookup glue: most methods here are cheap config/registry reads, but the
//! attachment resolvers (`resolve_consult_attachments`, `resolve_attachments`) are the
//! **heavyweight exception** — they spawn a read-only [`KaishWorker`](crate::sandbox::KaishWorker)
//! and read file bytes through its VFS (which is *why* a `Resolver` carries the
//! sandbox config, and why those two are `async`). Don't refactor on the assumption
//! that resolution is side-effect-free I/O-free lookup; attachment resolution mounts a
//! kernel and does real (read-only) filesystem work.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use rmcp::ErrorData as McpError;

use crate::config::{Cast, Config, Lane, ModelRole, ModelSlot};
use crate::consult::{Arm, PromptOverrides};
use crate::web::{WebApi, WebClient, WebSession};

/// The resolution state shared by the MCP handler and the CLI: the resolved
/// config plus the canonicalized containment boundary. Cheap to `Clone` (every
/// field is an `Arc` or `Copy`), so the per-request handler clones share one.
#[derive(Clone)]
pub struct Resolver {
    /// The resolved configuration: backend + cast registries, defaults, default
    /// root and cast. `Arc` because it's immutable after startup and shared with
    /// the handler (which keeps its own clone of the same `Arc`).
    pub(crate) config: Arc<Config>,
    /// The canonicalized allowed path trees. A per-call path must canonicalize to
    /// at-or-under one of these. Computed once from config.root/allow_paths, plus the
    /// canonicalized cwd unless `--root` named a project or `--no-cwd` opted out.
    allowed_set: Arc<Vec<PathBuf>>,
    /// The effective default root a call uses when it omits `path` — the explicit
    /// `--root`/config value, else the inferred invocation cwd. Canonicalized. `None`
    /// when no root was configured and either the cwd inference was turned off
    /// (`--no-cwd`) or the cwd holds the home directory and no named tree contains it. `pub(super)` so the split containment `impl` in `containment.rs`
    /// reads it.
    pub(super) default_root: Arc<Option<PathBuf>>,
    /// True when [`default_root`](Self::default_root) was inferred from the cwd
    /// rather than configured explicitly. Surfaced in the scope section and
    /// `kaibo://config` so the boundary stays legible.
    default_root_inferred: bool,
}

/// The canonicalized home directory: `$HOME`, else `%USERPROFILE%` (Windows shells do not
/// set `HOME`, and Git Bash sets a POSIX-shaped one that does not canonicalize). `None`
/// when neither resolves; [`holds_home`] still catches a filesystem or drive root then, so
/// the guard is best-effort past that.
fn home_dir() -> Option<PathBuf> {
    ["HOME", "USERPROFILE"].iter().find_map(|var| {
        std::env::var_os(var)
            .filter(|h| !h.is_empty())
            .and_then(|h| std::fs::canonicalize(h).ok())
    })
}

/// Whether `tree` holds the home directory: the home directory itself, an ancestor of it,
/// or `/`. Such a tree puts every private file the user owns (mail, keys, documents) in
/// reach of a configured model. Both paths are canonical.
pub(crate) fn holds_home(tree: &Path, home: Option<&Path>) -> bool {
    tree.parent().is_none() || home.is_some_and(|home| home.starts_with(tree))
}

/// Warn once at startup when an operator-named tree holds the home directory. Naming it is
/// the operator's choice, so this does not refuse; it makes sure the choice was seen.
fn warn_if_holds_home(tree: &Path, flag: &str) {
    if holds_home(tree, home_dir().as_deref()) {
        tracing::warn!(
            tree = %tree.display(),
            "{flag} {} holds the home directory, so every file under it may reach a \
             configured model, including private files. If that was not the intent, narrow \
             it to a workspace such as ~/src.",
            tree.display()
        );
    }
}

impl Resolver {
    /// Build the resolver from a resolved [`Config`], computing the canonicalized
    /// allowed set and the default root — the containment setup both front doors
    /// share. A nonexistent or non-directory entry in root / allow_paths is a loud
    /// construction error (a path that can't be canonicalized can't bound anything).
    ///
    /// Without an explicit `--root`, the process cwd does double duty: it is both an
    /// allowed tree *and* the inferred default root, so a call may omit `path` in the
    /// common single-workspace case. That holds regardless of `--allow-path`, which is
    /// purely additive — see the rationale at the resolution site below. `--no-cwd`
    /// opts out, leaving the allowed set exactly what was named. A cwd that holds the
    /// home directory is not adopted unless a named tree contains it.
    pub fn from_config(config: Arc<Config>) -> Result<Self> {
        // Build the canonicalized allowed set. Each entry is canonicalized now so
        // the `starts_with` containment check is sound (symlinks resolved, `..`
        // collapsed). A nonexistent path can't bound anything — loud error.
        let mut allowed: Vec<PathBuf> = Vec::new();
        // The explicit default root, if `--root` was configured — canonicalized so it
        // doubles as both an allowed tree and the call's default root.
        let mut explicit_root: Option<PathBuf> = None;
        if let Some(root) = &config.root {
            let canon = std::fs::canonicalize(root)
                .with_context(|| format!("canonicalizing --root {}", root.display()))?;
            if !canon.is_dir() {
                anyhow::bail!("--root {} is not a directory", canon.display());
            }
            warn_if_holds_home(&canon, "the root (--root, KAIBO_ROOT, or [server] root)");
            allowed.push(canon.clone());
            explicit_root = Some(canon);
        }
        for p in &config.allow_paths {
            let canon = std::fs::canonicalize(p)
                .with_context(|| format!("canonicalizing --allow-path {}", p.display()))?;
            if !canon.is_dir() {
                anyhow::bail!("--allow-path {} is not a directory", canon.display());
            }
            warn_if_holds_home(
                &canon,
                "an allowed tree (--allow-path, KAIBO_ALLOW_PATHS, or [server] allow_paths)",
            );
            allowed.push(canon);
        }

        // Resolve the default root and the cwd's place in the allowed set together.
        //
        // With an explicit `--root`, that is the default root and no cwd is consulted:
        // naming a root is the operator choosing the project, so we don't quietly widen
        // the boundary to wherever their shell happened to be.
        //
        // Without one, the invocation cwd is *additive* — an allowed tree in its own
        // right and the natural default root. It is deliberately NOT conditional on
        // `allowed` being empty: `--allow-path` says "also allow this", so reaching one
        // more tree must never cost the caller the workspace they launched in (which is
        // the workspace an MCP client sets as cwd, and the one their question is about).
        // `--no-cwd` / `KAIBO_NO_CWD` / `[server] infer_cwd = false` opts out, leaving
        // the allowed set exactly what was named and every call obliged to pass `path`.
        //
        // The old rule — cwd only when nothing else was allowed — meant a single
        // `--allow-path` silently evicted the project from scope, turning every
        // path-less call into a parameter error. See `tests/containment.rs`.
        //
        // One exception: a launch directory that holds the home directory (`$HOME`, an
        // ancestor of it, or `/`) is not adopted unless a tree the operator named already
        // contains it. A host that starts kaibo from `~` did not choose to share every
        // private file under it; inference is not consent. Naming the tree is consent:
        // it enters the allowed set (with a startup warning), and a cwd inside it is the
        // default root again.
        let (default_root, default_root_inferred): (Option<PathBuf>, bool) = match explicit_root {
            Some(root) => (Some(root), false),
            None if !config.infer_cwd => (None, false),
            None => {
                let cwd = std::env::current_dir()
                    .context("could not determine current directory for the default root")?;
                let cwd_canon = std::fs::canonicalize(&cwd)
                    .with_context(|| format!("canonicalizing cwd {}", cwd.display()))?;
                let named = allowed.iter().any(|tree| cwd_canon.starts_with(tree));
                if !named && holds_home(&cwd_canon, home_dir().as_deref()) {
                    tracing::warn!(
                        cwd = %cwd_canon.display(),
                        "kaibo did not adopt its launch directory {} as an allowed tree or \
                         default root: it holds the home directory, and every file in scope \
                         may reach a configured model. Set a workspace such as ~/src with \
                         --root, KAIBO_ROOT, or [server] root in config.toml. Until then, \
                         every call must pass `path` inside an allowed tree.",
                        cwd_canon.display()
                    );
                    (None, false)
                } else {
                    // Push before the containment check so the cwd is judged against a set
                    // that includes itself — it is an allowed tree, not a guest of one.
                    if !named {
                        allowed.push(cwd_canon.clone());
                    }
                    (Some(cwd_canon), true)
                }
            }
        };

        // Say it out loud, once, where both front doors pass: an `effort` the operator
        // WROTE that doesn't ship as written. Not fatal, deliberately — the inherited
        // default lands on a toggle-less wire in every ordinary local cast, and the
        // *rule* (`Config::effort_diagnostics`) is what keeps this to the cases someone
        // chose. The rule is shared with the `kaibo://config` render rather than
        // restated, so the two can never tell an operator different stories.
        //
        // Grouped by (fate, source, value): one `[defaults]` line lands on every cast at
        // once, and ten near-identical warnings for one mistyped setting reads as noise —
        // which is how a warning gets tuned out. One line per thing the operator wrote,
        // and the fate decides what the line says, since "dropped entirely" and "raised
        // to the batch floor" want different fixes.
        let mut grouped: std::collections::BTreeMap<
            (crate::config::EffortFate, &'static str, String),
            Vec<String>,
        > = std::collections::BTreeMap::new();
        for d in config.effort_diagnostics() {
            grouped
                .entry((
                    d.disposition.fate,
                    d.disposition.source.as_str(),
                    d.disposition.configured,
                ))
                .or_default()
                .push(format!("{}/{} ({})", d.cast, d.role, d.model));
        }
        for ((fate, source, effort), slots) in grouped {
            let detail = match fate {
                crate::config::EffortFate::NoSink => {
                    "these models' wires carry no reasoning parameter, so it is dropped \
                     before the request is built and the setting does nothing. Set it on \
                     a slot whose provider takes one, or drop it."
                }
                _ => {
                    "the batch lane floors reasoning depth, so this shallower value is \
                     raised to kaibo's batch floor and never runs as written. Batch is \
                     the lane that spends; use `effort = \"none\"` to turn reasoning off \
                     there instead."
                }
            };
            tracing::warn!(
                effort = %effort,
                source = %source,
                slots = %slots.join(", "),
                "configured effort does not reach the provider as written: {detail} \
                 See kaibo://config (inert_tunables)."
            );
        }

        // The media half of the same policy, from the same shared rule
        // (`Config::media_tunable_diagnostics`, which the `kaibo://config` render also
        // reads): reasoning tunables the operator WROTE on a slot that runs no
        // reasoning phase. One line per slot, knobs named, so the fix needs no hunt.
        // Inherited `[defaults]` values stay quiet, exactly like the effort scan above.
        for d in config.media_tunable_diagnostics() {
            tracing::warn!(
                cast = %d.cast,
                slot = %d.role,
                model = %d.model,
                tunables = %d.tunables.join(", "),
                "reasoning tunables on the {} slot do nothing: this slot sends one \
                 request with no reasoning phase (a generation for `image` and `audio`, a \
                 decisions request for `decision`), so these knobs are dropped before \
                 any request is built. Move them to a reasoning slot \
                 (explorer/synth) or remove them. See kaibo://config (inert_tunables).",
                d.role
            );
        }

        // A signed-in backend reads its credential from the state db at request time.
        // A CLI command opens that db only for `--session` or a batch, so record how to
        // open it here, where every front door passes; it is opened on first use (the
        // MCP server has usually opened it already, and then it is reused).
        // A ChatGPT sign-in aimed anywhere but OpenAI sends the plan's token there.
        // Allowed (a test server, a faithful proxy), but never silently.
        for b in config.backends.values() {
            let base = b
                .base_url
                .as_deref()
                .unwrap_or_default()
                .trim_end_matches('/');
            if b.auth == Some(crate::oauth::AuthProfile::Chatgpt)
                && base != crate::credentials::HOSTED_OPENAI_BASE_URL
            {
                tracing::warn!(
                    backend = %b.name,
                    base_url = %base,
                    "backend {:?} signs in to ChatGPT but sets base_url {base:?}, so its ChatGPT \
                     access token is sent to that host on every request. Remove base_url from \
                     [backends.{}] to use OpenAI's endpoint",
                    b.name,
                    b.name
                );
            }
        }
        if config.backends.values().any(|b| b.auth.is_some()) {
            if let Some(path) = &config.persistence.credentials {
                crate::oauth::grant::register_credentials_spec(
                    crate::oauth::grant::CredentialsSpec {
                        path: path.clone(),
                        allowed: allowed.clone(),
                    },
                );
            }
        }

        Ok(Self {
            config,
            allowed_set: Arc::new(allowed),
            default_root: Arc::new(default_root),
            default_root_inferred,
        })
    }

    /// The canonicalized allowed path trees (owned clone) — for startup logging,
    /// the `kaibo://config` resource, and tests.
    pub(crate) fn allowed_set(&self) -> Vec<PathBuf> {
        (*self.allowed_set).clone()
    }

    /// The canonicalized allowed path trees as a borrowed slice — the cheap read
    /// path for renderers that only need to iterate.
    pub(crate) fn allowed_trees(&self) -> &[PathBuf] {
        &self.allowed_set
    }

    /// The effective default root a call resolves to when it omits `path`.
    pub(crate) fn default_root(&self) -> Option<PathBuf> {
        (*self.default_root).clone()
    }

    /// The effective default root, borrowed.
    pub(crate) fn default_root_ref(&self) -> Option<&Path> {
        (*self.default_root).as_deref()
    }

    /// Whether [`default_root`](Self::default_root) was inferred from the cwd.
    pub(crate) fn default_root_inferred(&self) -> bool {
        self.default_root_inferred
    }

    /// The allowed tree (or followed-worktree root) that contains `canon`, or `None`
    /// when it's outside the boundary — the *which-tree* sibling of `contained` (which
    /// is just `is_some()` on this). A static `allow_path` wins over a followed
    /// worktree. The returned root is what an attachment read mounts a read-only kaish
    /// worker at, so the VFS refuses a symlink escaping *that* tree.
    pub(super) fn containing_tree(&self, canon: &Path) -> Option<PathBuf> {
        if let Some(tree) = self.allowed_set.iter().find(|tree| canon.starts_with(tree)) {
            return Some(tree.clone());
        }
        if self.config.follow_worktrees {
            for tree in self.allowed_set.iter() {
                if let Some(wt) = crate::worktree::worktrees_reachable_from(tree)
                    .into_iter()
                    .find(|wt| canon.starts_with(wt))
                {
                    return Some(wt);
                }
            }
        }
        None
    }

    /// The shared "outside the allowed set" rejection, naming the boundary and the
    /// three widening knobs — and the one place kaibo logs that its boundary fired.
    ///
    /// Read-only containment is the product, so the boundary refusing a path is the
    /// most interesting thing kaibo does, and an operator watching a fleet needs to
    /// tell a boundary that never fired from one that fired a hundred times. Every
    /// refusal funnels here — `resolve_root`, `resolve_attachments`, and
    /// `read_contained_file` all call it — so one `warn` covers the whole class, from
    /// the MCP tools and the CLI subcommands alike, and a fourth surface added later
    /// is reported the moment it uses the shared check.
    ///
    /// *This* boundary, precisely: the allowed set. A consult attachment refused for
    /// resolving outside the **session root** ([`resolve_consult_attachments`](Self::resolve_consult_attachments)) is a different
    /// class — the file is inside the allowed set, and the refusal is about which
    /// project this call mounts — so it stays quiet here. An operator alerting on this
    /// warn is asking "did the read boundary fire", not "did a caller name the wrong
    /// project".
    ///
    /// The split between the field and the message is kaibo's existing export policy,
    /// not a new one. `outcome` is on
    /// [`SAFE_ATTRIBUTES`](crate::otel_filter::SAFE_ATTRIBUTES), so *that a refusal
    /// happened* always exports; the paths live in the message body, which
    /// [`CONTENT_ATTRIBUTES`](crate::otel_filter::CONTENT_ATTRIBUTES) holds back from
    /// traces unless the operator opts in. A caller-named path is content by the same
    /// rule that keeps `gen_ai.tool.arguments` off the safe list. The logs signal
    /// carries the line whole, which is what it is for: what kaibo says about itself.
    pub(super) fn containment_error(&self, raw: &Path, canon: &Path) -> McpError {
        let trees: Vec<String> = self
            .allowed_set
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        // Name the resolution only when it changed something. A caller usually passes
        // an already-canonical path, and "refused /etc: it resolves to /etc" reads as
        // noise in the line an operator sees most often; a `..` or a symlink that
        // landed somewhere else is exactly what they need spelled out.
        let resolution = if raw == canon {
            String::new()
        } else {
            format!(", which resolves to {}", canon.display())
        };
        // Refine the enclosing call's span too, for a handler built to receive it —
        // `run_kaish` declares an `outcome` field and opens its span before this check.
        // `Span::record` is a no-op for a field the current span never declared, so
        // this reaches exactly those spans and no others, and it costs nothing when
        // there is no span at all (the four handlers that resolve before they have one).
        tracing::Span::current().record("outcome", "refused");
        tracing::warn!(
            outcome = "refused",
            "read boundary refused {}{resolution} — outside the allowed set [{}]",
            raw.display(),
            trees.join(", "),
        );
        McpError::invalid_params(
            format!(
                "path {} resolves to {}, which is outside the allowed set [{}]. \
                 To widen the boundary: pass --allow-path DIR on the command line, \
                 set KAIBO_ALLOW_PATHS=DIR (colon-separated), or add \
                 `[server] allow_paths = [\"DIR\"]` in config.toml. The config and env \
                 forms expand `$VAR` / `${{VAR}}` and a leading `~`, so a scratch dir \
                 reads portably as `\"$TMPDIR\"` / `\"$XDG_RUNTIME_DIR/...\"`.",
                raw.display(),
                canon.display(),
                trees.join(", "),
            ),
            None,
        )
    }

    /// The worktrees the follow feature currently admits *beyond* the static allowed
    /// set — for the `kaibo://config` runtime section, so the live boundary stays
    /// legible. Recomputed on each read (it reflects worktrees that exist now).
    /// Empty when the feature is off or nothing extra is reachable. Deduplicated and
    /// sorted for a stable resource.
    pub(crate) fn followed_worktrees(&self) -> Vec<PathBuf> {
        if !self.config.follow_worktrees {
            return Vec::new();
        }
        let mut found: std::collections::BTreeSet<PathBuf> = std::collections::BTreeSet::new();
        for tree in self.allowed_set.iter() {
            for wt in crate::worktree::worktrees_reachable_from(tree) {
                if !self.allowed_set.iter().any(|t| wt.starts_with(t)) {
                    found.insert(wt);
                }
            }
        }
        found.into_iter().collect()
    }

    /// Resolve a call's cast: the explicit name (looked up in the registry, by name
    /// or alias), else the server's default cast. An unknown name is a parameter error
    /// naming the available casts. Returns an owned clone so the caller can layer
    /// per-call model overrides onto it.
    pub(crate) fn resolve_cast(&self, cast: Option<String>) -> Result<Cast, McpError> {
        let name = cast.unwrap_or_else(|| self.config.default_cast.clone());
        self.config
            .resolve_cast(&name)
            .cloned()
            .map_err(|e| McpError::invalid_params(e.to_string(), None))
    }

    /// Refuse an interactive tool (`consult`/`consult_submit`/`oneshot`) on a cast with
    /// no synth slot, or on a cast whose synth runs on an offline lane. A cast with no
    /// synth (image-only, explorer-only) has no model to write the answer, so the call
    /// could only fail later, at the arm resolve, with a bare "has no synth slot"; the
    /// refusal here names what the cast *is* for instead. A `Batch` synth is a big, slow, expensive
    /// model tuned for free offline batch latency; a `Direct` synth is a big local
    /// model kaibo runs itself — either way, driving it through an interactive tool
    /// loop is the wrong-and-costly mistake this gate stops. Points the caller at the
    /// lane that fits.
    pub(crate) fn require_interactive_cast(&self, cast: &Cast, tool: &str) -> Result<(), McpError> {
        if cast.slot(ModelRole::Synth).is_none() {
            return Err(McpError::invalid_params(
                synthless_cast_refusal(cast, tool),
                None,
            ));
        }
        match cast.synth_lane() {
            Some(Lane::Batch) => Err(McpError::invalid_params(
                format!(
                    "cast `{}`'s synth runs on the `batch` lane — submit it with \
                     `batch_submit`, not `{tool}`. It's a big, slow model tuned for free \
                     offline batch latency; running it interactively would be slow and \
                     expensive. Pick an interactive cast for `{tool}`.",
                    cast.name
                ),
                None,
            )),
            Some(Lane::Direct) => Err(McpError::invalid_params(
                format!(
                    "cast `{}`'s synth runs offline (`lane = \"direct\"`) — interactive \
                     tools need an interactive synth. Pick an interactive cast for `{tool}`.",
                    cast.name
                ),
                None,
            )),
            None => Ok(()),
        }
    }

    /// Refuse `batch_submit` (`kaibo batch submit`) on a cast whose synth isn't on the
    /// `batch` lane specifically — the other half of the lane split. A batch cast must
    /// positively declare `lane = "batch"` on its synth slot, so an ordinary interactive
    /// cast is never silently batched (an accidental Opus/Pro batch is just as costly the
    /// other way), and a `direct` cast — offline, but not batch — gets its own honest
    /// message rather than the generic "not a batch cast" one. Points the caller at the
    /// built-in batch casts.
    pub(crate) fn require_batch_cast(&self, cast: &Cast) -> Result<(), McpError> {
        match cast.synth_lane() {
            Some(Lane::Batch) => Ok(()),
            Some(Lane::Direct) => Err(McpError::invalid_params(
                format!(
                    "cast `{}`'s synth runs on the `direct` lane, not `batch` — \
                     `batch_submit` needs a synth slot with `lane = \"batch\"`.",
                    cast.name
                ),
                None,
            )),
            None => Err(McpError::invalid_params(
                format!(
                    "cast `{}` is not a batch cast — `batch_submit` needs a cast whose synth \
                     slot declares `lane = \"batch\"` (the built-ins `gemini-batch`, \
                     `anthropic-batch`, or your own in config.toml). For an interactive \
                     answer, use `consult`/`oneshot`.",
                    cast.name
                ),
                None,
            )),
        }
    }

    /// Apply a per-call model override to one of `cast`'s slots.
    ///
    /// The model id rides *verbatim* — an id containing `/` (HuggingFace-style
    /// `org/model`) is still one id, never parsed for a backend. Retargeting is the
    /// explicit `backend` arg's job: when set, it resolves (aliases included) and the
    /// slot is replaced wholesale, which also works on a role the cast doesn't carry.
    /// Either way the configured slot's pins/tunables are dropped — they described the
    /// *configured* model; the new id classifies fresh.
    pub(crate) fn override_model(
        &self,
        cast: &mut Cast,
        role: ModelRole,
        model: &str,
        backend: Option<&str>,
    ) -> Result<(), McpError> {
        let model = model.trim();
        if model.is_empty() {
            return Err(McpError::invalid_params(
                format!("the {} model id is empty", role.key()),
                None,
            ));
        }
        let backend = match backend {
            Some(name) => self
                .config
                .resolve_backend(name)
                .map_err(|e| McpError::invalid_params(e.to_string(), None))?
                .name
                .clone(),
            None => cast.slot(role).map(|s| s.backend.clone()).ok_or_else(|| {
                McpError::invalid_params(
                    format!(
                        "cast `{name}` has no `{role}` slot for this model override to replace. \
                         Pass `{role}_backend` (CLI: `--{role}-backend`) with it to add \
                         the slot on that backend, or pick a cast that carries the \
                         `{role}` slot.",
                        name = cast.name,
                        role = role.key()
                    ),
                    None,
                )
            })?,
        };
        cast.slots.insert(role, ModelSlot::bare(backend, model));
        Ok(())
    }

    /// The tool-input face of [`override_model`](Self::override_model): folds one
    /// tool's `(model, backend)` override args onto `cast`'s `role` slot. A backend
    /// arg without its model arg is a loud parameter error naming both spellings.
    pub(crate) fn apply_model_override(
        &self,
        cast: &mut Cast,
        role: ModelRole,
        model: Option<&str>,
        backend: Option<&str>,
        model_arg: &str,
        backend_arg: &str,
    ) -> Result<(), McpError> {
        match (model, backend) {
            (Some(model), backend) => self.override_model(cast, role, model, backend),
            (None, Some(_)) => Err(McpError::invalid_params(
                format!(
                    "{backend_arg} was sent without {model_arg} — a backend override \
                     needs the model id to run there"
                ),
                None,
            )),
            (None, None) => Ok(()),
        }
    }

    /// Resolve one of `cast`'s slots into a live [`Arm`] for `role`. A missing slot is
    /// the loud call-time gap ("cast `x` has no synth slot"); a backend that fails to
    /// build (key resolution, client init) is an internal error.
    pub(crate) fn arm(&self, cast: &Cast, role: ModelRole) -> Result<Arm, McpError> {
        let slot = cast
            .require_slot(role)
            .map_err(|e| McpError::invalid_params(e.to_string(), None))?;
        let backend = self
            .config
            .resolve_backend(&slot.backend)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        // Name the cast on the way out: `from_slot` knows the backend, the role and the
        // model, but not which team pulled them together — and "which cast do I edit?" is
        // the first thing an operator needs from a shaping refusal.
        Arm::from_slot(backend, slot, role, &self.config.defaults)
            .map_err(|e| McpError::internal_error(format!("cast {:?}: {e:#}", cast.name), None))
    }

    /// Open this call's web session: the `[web]` backend's key, the per-call caps, and a
    /// fresh record. `tool` names the asking tool and `instead` the caller's next step in
    /// the refusal, which differs between `research` (the web is the whole tool) and a
    /// tool where `web` is an option.
    ///
    /// `all_native` says every phase of the call that gets the web runs on an arm with
    /// native web tools. Then the `[web]` backend's key is optional: with `[web] native`
    /// on, those phases never call kaibo's search API, so a missing key is not a reason
    /// to refuse.
    pub(crate) fn web_session(
        &self,
        tool: &str,
        instead: &str,
        all_native: bool,
    ) -> Result<Arc<WebSession>, McpError> {
        let refuse = |why: String| {
            McpError::invalid_params(
                format!("`{tool}` was asked to use the web, but {why}. {instead}"),
                None,
            )
        };
        let web = &self.config.web;
        if !web.enabled {
            return Err(refuse(
                "this kaibo has web access turned off (`[web] enabled = false` in \
                 config.toml; `kaibo example-config` shows the `[web]` stanza)"
                    .to_string(),
            ));
        }
        let backend = self
            .config
            .web_backend()
            .map_err(|e| refuse(format!("the `[web] backend` is not usable ({e:#})")))?;
        let native_only = all_native && web.native;
        let timeout = backend.request_timeout.min(crate::web::WEB_REQUEST_TIMEOUT);
        let api = match backend.resolve_key() {
            Ok(key) => Some(
                if backend.kind == crate::credentials::ProviderKind::Exa {
                    let base = backend
                        .base_url
                        .as_deref()
                        .unwrap_or(crate::web::exa::EXA_API_BASE);
                    WebClient::exa(key, base, timeout).map(WebApi::Exa)
                } else {
                    WebClient::deepseek(key, timeout).map(WebApi::DeepSeek)
                }
                .map_err(|e| McpError::internal_error(format!("web client: {e:#}"), None))?,
            ),
            Err(_) if native_only => None,
            Err(e) => {
                return Err(refuse(format!(
                    "the `[web] backend` `{}` has no usable API key ({e:#})",
                    backend.name
                )))
            }
        };
        Ok(WebSession::with(
            api,
            web.native,
            backend.name.clone(),
            web.max_searches,
            web.max_fetches,
        ))
    }

    /// The optional web session for a tool where `web` is a per-call choice.
    pub(crate) fn web_if_asked(
        &self,
        asked: bool,
        tool: &str,
        all_native: bool,
    ) -> Result<Option<Arc<WebSession>>, McpError> {
        asked
            .then(|| {
                self.web_session(
                    tool,
                    "Re-run without `web` to answer from the project alone.",
                    all_native,
                )
            })
            .transpose()
    }

    /// Assemble the operator's house rules for this call against the resolved `root`:
    /// the `[context]` files read here, in trusted server-side Rust, and folded into
    /// the phase preamble. A missing *declared* user file is a loud `internal_error`,
    /// never a silent skip. `None` when nothing's configured/present.
    pub(crate) fn house_rules(&self, root: &Path) -> Result<Option<Arc<str>>, McpError> {
        self.config
            .context
            .assemble(root)
            .map(|opt| opt.map(Arc::from))
            .map_err(|e| McpError::internal_error(format!("{e:#}"), None))
    }

    /// Assemble the static repo-orientation map for this call against the resolved
    /// `root` — the `[orientation]` block injected into the exploring preamble. Runs
    /// the kernel's own `glob` server-side (no model turn). Errors here are real
    /// failures (kernel spawn, unparseable enumeration), not size.
    pub(crate) async fn orientation(&self, root: &Path) -> Result<Option<Arc<str>>, McpError> {
        self.config
            .orientation
            .assemble(root, self.config.sandbox.clone())
            .await
            .map(|opt| opt.map(Arc::from))
            .map_err(|e| McpError::internal_error(format!("{e:#}"), None))
    }

    /// Resolve this call's per-phase system prompts for `cast` — the per-slot
    /// `preamble` over the global `[prompts]` table. `cast` is the post-override clone,
    /// so a per-call model override (a bare slot) correctly carries no preamble.
    pub(crate) fn resolved_prompts(&self, cast: &Cast) -> PromptOverrides {
        cast.resolved_prompts(&self.config.prompts)
    }

    /// Resolve caller-named `consult` attachments: attach means *the model
    /// sees the bytes*. A text file within `budget` (cumulative, caller order) is read
    /// server-side and inlined into the driver prompt; a text file past it is demoted
    /// to a named path the prompt directs the model to read WHOLE through its shell.
    /// An image is routed to `view_image`. Each path must canonicalize to a regular
    /// file *under `root`* (returned root-relative). Static — the sandbox rides in as a
    /// param so the caller's config drives the read-only VFS the bytes are read through.
    ///
    /// `origin` widens one case. An [`AttachOrigin::Operator`] file (a CLI `--attach`)
    /// outside `root` is inlined when it fits what is left of the budget and refused
    /// when it does not. It is never demoted to a shell read or routed to `view_image`,
    /// because the model's shell mounts only `root`, and mounting the file's parent would
    /// widen what the model can read. Its budget check runs after every in-root file is
    /// counted, and its read goes through a one-off worker rooted at the canonical
    /// file's parent. An [`AttachOrigin::Caller`] file outside `root` is refused, as
    /// before.
    ///
    /// [`AttachOrigin::Operator`]: crate::attach::AttachOrigin::Operator
    /// [`AttachOrigin::Caller`]: crate::attach::AttachOrigin::Caller
    pub async fn resolve_consult_attachments(
        root: &Path,
        attach: &[String],
        budget: usize,
        sandbox: &crate::sandbox::SandboxConfig,
        origin: crate::attach::AttachOrigin,
    ) -> Result<Vec<crate::consult::ConsultAttachment>, McpError> {
        use crate::attach::{check_attachment_bounds, AttachOrigin, DEFAULT_MAX_ATTACHMENTS};
        use crate::consult::ConsultAttachment;
        check_attachment_bounds(
            attach.len(),
            0,
            DEFAULT_MAX_ATTACHMENTS,
            crate::attach::DEFAULT_MAX_TOTAL_BYTES,
        )
        .map_err(|e| McpError::invalid_params(format!("{e:#}"), None))?;
        let mut worker: Option<crate::sandbox::KaishWorker> = None;
        let mut remaining = budget as u64;
        // One slot per attachment, in caller order. An operator file outside the root
        // leaves its slot empty in the first pass and is filled in the second.
        let mut out: Vec<Option<ConsultAttachment>> = Vec::with_capacity(attach.len());
        // (slot, the path the operator typed, canonical path, size from metadata)
        let mut outside_root: Vec<(usize, &String, PathBuf, u64)> = Vec::new();
        for p in attach {
            let raw = PathBuf::from(p);
            // A relative path reads from the project root (where the model's shell starts).
            let joined = if raw.is_absolute() {
                raw.clone()
            } else {
                root.join(&raw)
            };
            let canon = std::fs::canonicalize(&joined).map_err(|e| {
                McpError::invalid_params(
                    format!("attached file {} could not be resolved: {e}", raw.display()),
                    None,
                )
            })?;
            let meta = std::fs::metadata(&canon).map_err(|e| {
                McpError::invalid_params(
                    format!("attached file {} could not be read: {e}", canon.display()),
                    None,
                )
            })?;
            if !meta.is_file() {
                return Err(McpError::invalid_params(
                    format!("attached file {} is not a regular file", canon.display()),
                    None,
                ));
            }
            let display_path = if let Ok(rel) = canon.strip_prefix(root) {
                rel.display().to_string()
            } else if origin == AttachOrigin::Operator {
                outside_root.push((out.len(), p, canon, meta.len()));
                out.push(None);
                continue;
            } else {
                return Err(McpError::invalid_params(
                    format!(
                        "attached file {} resolves outside the project root {} — consult reads \
                         attachments through its shell, which only mounts that. Move the file \
                         under the project root, paste it into `context`, or name it with `--attach` \
                         on the command line (`kaibo consult` or `kaibo oneshot`), which reads a \
                         file from any directory.",
                        raw.display(),
                        root.display(),
                    ),
                    None,
                ));
            };
            // Sniff the file's type by content, not extension. This prefix is read with
            // `std::fs`, NOT through the kaish VFS — a bounded exception that only routes
            // (the 16 bytes feed `sniff_mime` to a bool and are dropped). Anything INLINED
            // below is read through the VFS and re-sniffed from full bytes.
            if prefix_is_image(&canon) {
                out.push(Some(ConsultAttachment::Image { path: display_path }));
                continue;
            }
            // Text past the remaining inline budget is demoted, not refused: this model
            // CAN read the file itself, and the prompt orders it to — whole, paged.
            if meta.len() > remaining {
                out.push(Some(ConsultAttachment::TextOversize {
                    path: display_path,
                    size: meta.len(),
                }));
                continue;
            }
            // Within budget: inline. The read is VFS-mounted — these bytes enter context.
            if worker.is_none() {
                worker = Some(
                    crate::sandbox::KaishWorker::spawn_with(root, sandbox.clone()).map_err(
                        |e| {
                            McpError::internal_error(
                                format!("attachment reader for {}: {e:#}", root.display()),
                                None,
                            )
                        },
                    )?,
                );
            }
            // Read at most one byte past `remaining` — bounds the stat-then-read TOCTOU
            // window: a raced-huge file comes back as `remaining + 1` bytes, which the
            // length check below demotes to `TextOversize`, never an OOM.
            let bytes = worker
                .as_ref()
                .expect("worker was just spawned")
                .read_file_capped(canon.clone(), remaining + 1)
                .await
                .map_err(|e| {
                    McpError::invalid_params(
                        format!("attached file {} could not be read: {e:#}", canon.display()),
                        None,
                    )
                })?;
            // Re-sniff from the (capped) bytes — authoritative for anything inlined.
            if crate::view_image::sniff_mime(&bytes).is_some() {
                out.push(Some(ConsultAttachment::Image { path: display_path }));
                continue;
            }
            if bytes.len() as u64 > remaining {
                out.push(Some(ConsultAttachment::TextOversize {
                    path: display_path,
                    size: bytes.len() as u64,
                }));
                continue;
            }
            let text = consult_attachment_text(&bytes, &display_path)?;
            remaining -= bytes.len() as u64;
            out.push(Some(ConsultAttachment::Text {
                path: display_path,
                body: text,
            }));
        }
        // Second pass: operator files outside the root, checked against what the in-root
        // files left of the budget. Inline or refuse; there is no shell path to fall to.
        for (slot, typed, canon, size) in outside_root {
            if prefix_is_image(&canon) {
                return Err(McpError::invalid_params(
                    operator_image_outside_root_text(typed, root),
                    None,
                ));
            }
            if size > remaining {
                return Err(McpError::invalid_params(
                    operator_over_budget_text(typed, size, budget, remaining, root),
                    None,
                ));
            }
            let parent = super::containment::operator_file_parent(&canon)?;
            // A one-off worker for this file alone, dropped when the read returns.
            let one_off = crate::sandbox::KaishWorker::spawn_with(&parent, sandbox.clone())
                .map_err(|e| {
                    McpError::internal_error(
                        format!("attachment reader for {}: {e:#}", parent.display()),
                        None,
                    )
                })?;
            // One byte past `remaining`, so a file that grew after the stat is refused by
            // length below instead of read whole.
            let bytes = one_off
                .read_file_capped(canon.clone(), remaining + 1)
                .await
                .map_err(|e| {
                    McpError::invalid_params(
                        format!("attached file {} could not be read: {e:#}", canon.display()),
                        None,
                    )
                })?;
            if crate::view_image::sniff_mime(&bytes).is_some() {
                return Err(McpError::invalid_params(
                    operator_image_outside_root_text(typed, root),
                    None,
                ));
            }
            if bytes.len() as u64 > remaining {
                return Err(McpError::invalid_params(
                    operator_over_budget_text(typed, bytes.len() as u64, budget, remaining, root),
                    None,
                ));
            }
            let text = consult_attachment_text(&bytes, typed)?;
            remaining -= bytes.len() as u64;
            // Labeled with the path the operator typed: the model cites it but cannot
            // open it, and the canonical path would only name a directory it cannot see.
            out[slot] = Some(ConsultAttachment::Text {
                path: typed.clone(),
                body: text,
            });
        }
        Ok(out
            .into_iter()
            .map(|a| a.expect("every slot is filled by one of the two passes"))
            .collect())
    }

    /// Resolve attachments for `deliberate`'s dossier survey: read-WHOLE directives, never inlined bytes — budget 0, so no file is read
    /// here at all. Images are refused up front: the sweep toolset carries no `view_image`,
    /// so naming one would send the explorer down a dead end (`cat` refuses binary).
    /// Uses the resolver's own sandbox config for the read-only VFS.
    pub(crate) async fn resolve_sweep_attachments(
        &self,
        root: &Path,
        attach: &[String],
    ) -> Result<Vec<crate::consult::ConsultAttachment>, McpError> {
        // `deliberate` reads every attachment through the explorer's shell (budget 0), so
        // a file outside the root has no way in: CLI and MCP alike keep the boundary.
        let attachments = Self::resolve_consult_attachments(
            root,
            attach,
            0,
            &self.config.sandbox,
            crate::attach::AttachOrigin::Caller,
        )
        .await?;
        if let Some(img) = attachments.iter().find(|a| a.is_image()) {
            return Err(McpError::invalid_params(
                format!(
                    "attached file {} is an image, and `deliberate` refuses image \
                     attachments: its survey reads files through the shell, which has no image tool, \
                     whatever the cast's models can see. Attach the image to `consult` or \
                     `oneshot` with a cast whose synth reads images (`kaibo://config` shows \
                     `vision = true` on the slot)",
                    img.path()
                ),
                None,
            ));
        }
        Ok(attachments)
    }

    /// Refuse an image attachment to a vision-blind consult synth. consult never
    /// inlines an image's bytes; the model opens an attached image with the
    /// `view_image` tool, only wired in when the synth is vision-capable. So an image
    /// attached to a blind synth could never be seen — refuse honestly up front,
    /// naming the cast. Text attachments (and the no-attachment case) always pass.
    pub(crate) fn gate_consult_image_attachments(
        attachments: &[crate::consult::ConsultAttachment],
        vision: bool,
        model: &str,
        cast: &str,
    ) -> Result<(), McpError> {
        if !vision && attachments.iter().any(|a| a.is_image()) {
            return Err(McpError::invalid_params(
                format!(
                    "an image was attached, but the consult synth `{model}` on cast `{cast}` \
                     can't see images — consult opens an attached image with its `view_image` \
                     tool, which only a vision-capable synth carries. Use a vision-capable \
                     cast, or attach only text files. `kaibo://config` lists each slot's \
                     `vision`."
                ),
                None,
            ));
        }
        Ok(())
    }

    /// Refuse image attachments to a vision-blind model, naming the cast so the caller
    /// can pick a vision-capable one. Shared by the tool-less attach surfaces (`batch`
    /// and `oneshot`). Text-only attachments (and the no-attachment case) always pass.
    pub(crate) fn gate_image_attachments(
        &self,
        vision: bool,
        attachments: &[crate::attach::Attachment],
        model: &str,
        cast: &str,
    ) -> Result<(), McpError> {
        if !vision
            && attachments
                .iter()
                .any(|a| matches!(a, crate::attach::Attachment::Image { .. }))
        {
            return Err(McpError::invalid_params(
                format!(
                    "an image attachment was given, but the model `{model}` on cast `{cast}` \
                     doesn't accept image input. Use a vision-capable cast/model, or attach \
                     only text files. `kaibo://config` lists each slot's `vision`."
                ),
                None,
            ));
        }
        Ok(())
    }
}

/// The refusal for a text tool named on a cast with no synth slot: what was refused
/// (the tool on this cast), why (no synth, so no model writes the answer; the slots it
/// does have), and what to do instead (the tools those slots staff, or a cast with a
/// synth). Kept apart from [`Resolver::require_interactive_cast`] so the slot-to-tool
/// mapping reads in one place.
fn synthless_cast_refusal(cast: &Cast, tool: &str) -> String {
    let slots: Vec<String> = cast
        .slots
        .keys()
        .map(|role| format!("`{}`", role.key()))
        .collect();
    let has = if slots.is_empty() {
        "it has no slots".to_string()
    } else {
        format!("its slots are {}", slots.join(", "))
    };
    // The tools a synth-less cast can still staff, by the slot each one runs.
    let mut fits: Vec<&str> = [
        (ModelRole::Explorer, "`research`"),
        (ModelRole::Image, "`generate`"),
        (ModelRole::Audio, "`generate`"),
        (ModelRole::Decision, "`decide`"),
    ]
    .into_iter()
    .filter(|(role, _)| cast.slot(*role).is_some())
    .map(|(_, t)| t)
    .collect();
    // Both media slots serve the same tool; name it once.
    fits.dedup();
    let use_it = if fits.is_empty() {
        String::new()
    } else {
        format!(" Use `{}` with {}.", cast.name, fits.join(" or "))
    };
    format!(
        "cast `{name}` has no `synth` slot, so `{tool}` has no model to write the answer \
         ({has}).{use_it} For `{tool}`, pick a cast that has a `synth` slot; \
         `kaibo://config` (on the command line, `kaibo config`) lists every cast with \
         its slots.",
        name = cast.name,
    )
}

/// Whether a file's first 16 bytes sniff as an image. Read with `std::fs`, not the kaish
/// VFS: a bounded exception that only routes (the bytes feed `sniff_mime` to a bool and
/// are dropped). Anything inlined is read through the VFS and re-sniffed from its bytes.
fn prefix_is_image(canon: &Path) -> bool {
    use std::io::Read;
    let mut buf = [0u8; 16];
    let n = std::fs::File::open(canon)
        .and_then(|mut f| f.read(&mut buf))
        .unwrap_or(0);
    crate::view_image::sniff_mime(&buf[..n]).is_some()
}

/// A consult attachment's bytes as UTF-8, or the refusal for a binary that is not an
/// image.
fn consult_attachment_text(bytes: &[u8], display_path: &str) -> Result<String, McpError> {
    std::str::from_utf8(bytes).map(str::to_string).map_err(|_| {
        McpError::invalid_params(
            format!(
                "attached file {display_path} is neither valid UTF-8 text nor a \
                     recognized image (png/jpeg/gif/webp) — kaibo won't inline binary, \
                     and the model's shell can't read it either. Convert it first, or \
                     paste the relevant text into `context`."
            ),
            None,
        )
    })
}

/// The refusal for an operator-named consult file outside the root that does not fit
/// what is left of the inline budget. Names the size, the budget, and the two fixes.
fn operator_over_budget_text(
    typed: &str,
    size: u64,
    budget: usize,
    remaining: u64,
    root: &Path,
) -> String {
    let used = budget as u64 - remaining;
    let counted = if used > 0 {
        format!(
            ", and the attachments inside the project root already use {used} bytes of it, \
             leaving {remaining}"
        )
    } else {
        String::new()
    };
    format!(
        "attached file {typed} is {size} bytes, and it is outside the project root {root}. \
         consult inlines a file outside the root only when it fits the inline budget, which \
         is {budget} bytes for the whole call{counted}. It cannot be read through the \
         model's shell instead, because that shell mounts only the project root. Raise \
         `[defaults] inline_attach_budget` in config.toml (or KAIBO_INLINE_ATTACH_BUDGET) to \
         at least {need} bytes, or move the file under {root}.",
        root = root.display(),
        need = used.saturating_add(size),
    )
}

/// The refusal for an operator-named consult image outside the root: consult opens
/// images with `view_image` through the model's shell, which mounts only the root.
fn operator_image_outside_root_text(typed: &str, root: &Path) -> String {
    format!(
        "attached file {typed} is an image outside the project root {root}. consult never \
         inlines an image; the model opens it with `view_image`, which reads only inside the \
         project root. Move the image under {root}, or attach it to `kaibo oneshot`, which \
         sends an image from any directory.",
        root = root.display(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ModelRole;

    /// A per-call `model=` override deliberately drops the configured slot's `effort`
    /// along with its other tunables — `override_model` builds a **bare** slot, because
    /// the override names a *different* model and a depth pinned for the old one has no
    /// claim on the new one. The effective effort then falls back to `[defaults]`.
    ///
    /// Behavior is unchanged and intentional (see this method's doc); it just wasn't
    /// pinned anywhere, and it interacts with the effort-provenance work — a dropped
    /// `effort = "xhigh"` must not leave an explicit-provenance ghost that then reports
    /// itself inert against a model nobody wrote it for. Now a future change here has to
    /// be deliberate.
    #[test]
    fn a_per_call_model_override_drops_the_configured_slot_effort() {
        let config = std::sync::Arc::new(
            crate::config::Config::from_toml_str(
                r#"
                [casts.pinned]
                synth = { backend = "anthropic", id = "claude-opus-4-8", effort = "xhigh", max_tokens = 99 }
                "#,
            )
            .expect("fixture config loads"),
        );
        let resolver = Resolver::from_config(config.clone()).expect("resolver builds");
        let mut cast = config.resolve_cast("pinned").expect("cast exists").clone();
        assert_eq!(
            cast.require_slot(ModelRole::Synth)
                .unwrap()
                .effort
                .as_deref(),
            Some("xhigh"),
            "fixture pins an effort on the configured slot"
        );

        resolver
            .override_model(&mut cast, ModelRole::Synth, "claude-sonnet-4-6", None)
            .expect("a per-call model override applies");

        let slot = cast.require_slot(ModelRole::Synth).unwrap();
        assert_eq!(slot.id, "claude-sonnet-4-6");
        assert_eq!(
            slot.effort, None,
            "the configured model's effort does not ride along to a different model"
        );
        assert_eq!(slot.max_tokens, None, "nor its other tunables");

        let t = slot.tunables(ModelRole::Synth, &config.defaults);
        assert_eq!(
            t.effort,
            crate::consult::DEFAULT_EFFORT,
            "the override falls back to [defaults]"
        );
        assert!(
            !t.effort_explicit,
            "and inherits [defaults]' provenance, not the discarded slot's — nobody wrote \
             an effort for THIS model, so nothing should be reported about it"
        );

        // The other half of the same fallback: a `[defaults]` effort DOES apply to an
        // overridden model, provenance included, because it was written for every cast
        // rather than for the id that got replaced.
        let mut defaults = config.defaults.clone();
        defaults.synth_effort = "low".into();
        defaults.synth_effort_explicit = true;
        let t = slot.tunables(ModelRole::Synth, &defaults);
        assert_eq!(t.effort, "low");
        assert!(t.effort_explicit);
    }

    /// A tree holds the home directory when it is home, an ancestor of home, or `/`. A
    /// workspace beneath home, or a sibling with a shared name prefix, does not.
    #[test]
    fn holds_home_matches_home_its_ancestors_and_root_only() {
        let home = Path::new("/home/ada");
        for tree in ["/home/ada", "/home", "/"] {
            assert!(super::holds_home(Path::new(tree), Some(home)), "{tree}");
        }
        for tree in ["/home/ada/src", "/home/adam", "/srv/data"] {
            assert!(!super::holds_home(Path::new(tree), Some(home)), "{tree}");
        }
        // With no home known, `/` still counts and an ordinary tree does not.
        assert!(super::holds_home(Path::new("/"), None));
        assert!(!super::holds_home(Path::new("/home/ada"), None));
    }

    /// On Windows a drive root has no parent, so it holds home like `/` does, in both the
    /// plain and the verbatim (`\\?\`) form `canonicalize` returns.
    #[cfg(windows)]
    #[test]
    fn holds_home_matches_a_windows_drive_root() {
        let home = Path::new(r"\\?\C:\Users\ada");
        for tree in [r"C:\", r"\\?\C:\", r"\\?\C:\Users"] {
            assert!(super::holds_home(Path::new(tree), Some(home)), "{tree}");
        }
        assert!(!super::holds_home(
            Path::new(r"\\?\C:\Users\ada\src"),
            Some(home)
        ));
    }
}
