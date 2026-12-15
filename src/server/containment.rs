//! kaibo's read-scope boundary — the containment checks that keep every reachable
//! path inside the allowed set.
//!
//! Each call's path must canonicalize (symlinks and `..` resolved) into an allowed
//! tree (`--root` / `--allow-path`, or a followed worktree of one) before kaish ever
//! mounts it. Attachments obey the same boundary and are read *through the read-only
//! kaish VFS*, so a symlink swapped in after the check can't escape the mount at read
//! time. These are a split inherent `impl` on [`super::Resolver`]; the shared
//! predicates they call (`containing_tree`, `containment_error`) live with the rest of
//! the resolver in `resolver.rs`.

use std::path::PathBuf;

use rmcp::ErrorData as McpError;

use crate::sandbox::KaishWorker;

/// The refusal for an omitted `path` with no default root. With no allowed tree at all
/// (kaibo launched from a directory that holds the home directory, nothing named), "pass a
/// `path` inside an allowed tree" would point at nothing, so that case names the setup fix
/// first.
pub(crate) fn no_default_root_text(allowed: &[PathBuf]) -> String {
    const SET_ROOT: &str = "Set a workspace such as ~/src with --root, KAIBO_ROOT, or \
        [server] root in config.toml, or ask the operator to. kaibo does not adopt a launch \
        directory that holds the home directory.";
    if allowed.is_empty() {
        format!(
            "no `path` given, and this kaibo has no allowed tree to read, so no `path` can \
             work yet. {SET_ROOT}"
        )
    } else {
        format!(
            "no `path` given, and this kaibo has no default root. Pass `path` naming a \
             project inside an allowed tree (`kaibo://config` lists them). If none fits: \
             {SET_ROOT}"
        )
    }
}

/// The directory a one-off worker mounts to read an operator-named file outside the
/// allowed set: the canonical file's parent. `canon` is already canonical and a regular
/// file, so it always has one; the error is for the impossible case, not a silent root.
pub(crate) fn operator_file_parent(canon: &std::path::Path) -> Result<PathBuf, McpError> {
    canon
        .parent()
        .map(std::path::Path::to_path_buf)
        .ok_or_else(|| {
            McpError::invalid_params(
                format!(
                    "attachment {} has no parent directory to read it from. Name a file \
                     inside a directory.",
                    canon.display()
                ),
                None,
            )
        })
}

impl super::Resolver {
    /// Resolve a call's project root with containment enforcement:
    ///
    /// 1. Select the raw path: the explicit `path` arg, else the effective default
    ///    root (an explicit `--root`, or the inferred launch cwd). An omitted `path`
    ///    with no default root is a parameter error — not a silent default — and its
    ///    text depends on whether any allowed tree exists to name a `path` in.
    /// 2. Canonicalize the selected path (resolves symlinks and `..`). A path that
    ///    doesn't exist is `invalid_params` with the canonicalize error.
    /// 3. Require the canonicalized path to be at-or-under one of the allowed trees.
    ///    A violation is `invalid_params` naming the allowed trees and the three
    ///    widening knobs (`--allow-path`, `KAIBO_ALLOW_PATHS`, `[server] allow_paths`).
    ///
    /// Returns the CANONICALIZED path so the kaish mount target is always resolved.
    pub(crate) fn resolve_root(&self, path: Option<String>) -> Result<PathBuf, McpError> {
        // Step 1: select the raw path. The default root is the explicit `--root` or
        // the inferred launch cwd (already canonicalized and dir-checked at startup,
        // and guaranteed inside the allowed set); the steps below re-validate it
        // uniformly with an explicit `path`, so there is no special-casing here.
        let raw = match path {
            Some(p) => PathBuf::from(p),
            None => (*self.default_root).clone().ok_or_else(|| {
                McpError::invalid_params(no_default_root_text(&self.allowed_set()), None)
            })?,
        };

        // Step 2: canonicalize — resolves symlinks and `..` so starts_with is sound.
        let canon = std::fs::canonicalize(&raw).map_err(|e| {
            McpError::invalid_params(
                format!("path {} could not be resolved: {e}", raw.display()),
                None,
            )
        })?;

        // Step 2b: require a directory, symmetric with the construction-time check on
        // --root and --allow-path entries. A file path passes canonicalization and
        // containment but makes a degenerate session (cwd is a file); reject it here
        // at the parameter boundary with a clear error rather than failing deep in kaish.
        if !canon.is_dir() {
            return Err(McpError::invalid_params(
                format!("path {} is not a directory", canon.display()),
                None,
            ));
        }

        // Step 3: containment check — must be at-or-under an allowed tree (or a
        // followed worktree of one). Shared with `resolve_attachments` so a file
        // attachment obeys the exact same boundary as a session root, not a parallel
        // check that could drift.
        if self.contained(&canon) {
            return Ok(canon);
        }
        Err(self.containment_error(&raw, &canon))
    }

    /// Is `canon` (already canonicalized) inside the allowed boundary? At-or-under a
    /// static allowed tree, or — when `follow_worktrees` is on — inside a linked git
    /// worktree that an already-allowed repo vouches for (a sibling branch checkout
    /// reachable without an --allow-path). Worktree membership is resolved by reading
    /// git's link files, never by running git (subprocess/git are compiled out — see
    /// sandbox.rs), and trust flows only outward from the allowed repo (we enumerate
    /// the worktrees its own common git dir names and never consult the candidate's
    /// `.git`), so a foreign dir can't forge its way in. The single containment
    /// predicate — `resolve_root` and `resolve_attachments` both defer to it.
    fn contained(&self, canon: &std::path::Path) -> bool {
        self.containing_tree(canon).is_some()
    }

    /// Read one caller-named file's bytes, contained.
    ///
    /// The single-file sibling of [`resolve_attachments`](Self::resolve_attachments),
    /// and it obeys exactly the same boundary for the same reasons: canonicalize
    /// (symlinks and `..` resolved), require a regular file, require a containing
    /// allowed tree, refuse an over-cap file from its metadata *before* reading it, then
    /// read **through the read-only kaish VFS** rooted at that tree rather than
    /// `std::fs::read`.
    ///
    /// That last step is the one worth not skipping. The canonicalize-and-check above is
    /// a friendly early error; the VFS re-resolves at read time and refuses to follow a
    /// symlink out of the mount, which closes the check-then-open window structurally
    /// instead of by racing a re-check. `tests/containment.rs`'s `mount_layer_symlink_*`
    /// battery is what proves it.
    ///
    /// The read is capped at `max_bytes`, and a file that grows past the cap between the
    /// stat and the read is refused by length rather than slurped — the same
    /// stat-then-read swap `resolve_attachments` guards against.
    pub(crate) async fn read_contained_file(
        &self,
        path: &str,
        max_bytes: u64,
    ) -> Result<Vec<u8>, McpError> {
        let raw = PathBuf::from(path);
        let canon = std::fs::canonicalize(&raw).map_err(|e| {
            McpError::invalid_params(
                format!(
                    "{} could not be resolved: {e}. Paths are relative to kaibo's launch \
                     directory unless absolute.",
                    raw.display()
                ),
                None,
            )
        })?;
        let meta = std::fs::metadata(&canon).map_err(|e| {
            McpError::invalid_params(format!("{} could not be read: {e}", canon.display()), None)
        })?;
        if !meta.is_file() {
            return Err(McpError::invalid_params(
                format!(
                    "{} is not a regular file. Name the image file itself.",
                    canon.display()
                ),
                None,
            ));
        }
        let tree = self
            .containing_tree(&canon)
            .ok_or_else(|| self.containment_error(&raw, &canon))?;
        // Refused from the file's metadata, before a single byte is read.
        if meta.len() > max_bytes {
            return Err(McpError::invalid_params(
                format!(
                    "{} is {} bytes, over the {max_bytes}-byte cap. Nothing was read.",
                    canon.display(),
                    meta.len()
                ),
                None,
            ));
        }
        let worker = KaishWorker::spawn_with(&tree, self.config.sandbox.clone()).map_err(|e| {
            McpError::internal_error(format!("file reader for {}: {e:#}", tree.display()), None)
        })?;
        // One byte past the cap, so a file raced larger between the stat and this read
        // comes back over-length and is refused below rather than read whole.
        let bytes = worker
            .read_file_capped(canon.clone(), max_bytes + 1)
            .await
            .map_err(|e| {
                McpError::invalid_params(format!("reading {}: {e:#}", canon.display()), None)
            })?;
        if bytes.len() as u64 > max_bytes {
            return Err(McpError::invalid_params(
                format!(
                    "{} is over the {max_bytes}-byte cap. Nothing was stored.",
                    canon.display()
                ),
                None,
            ));
        }
        Ok(bytes)
    }

    /// Resolve caller-named attachment paths into [`Attachment`](crate::attach::Attachment)s,
    /// read and encoded server-side so the bytes never transit the calling agent's
    /// context. Each path obeys the *same* boundary as a session root — canonicalize
    /// (symlinks + `..` resolved), require a regular file, then the shared
    /// [`containing_tree`](Self::containing_tree) check (allowed set + followed worktrees)
    /// — so attachments can't read outside the workspace any more than `run_kaish` can.
    ///
    /// Failures are loud and per-path: a missing file, a directory, an over-cap or
    /// non-text/non-image file is a clear `invalid_params`, never a silent skip — an
    /// attachment the caller named but we dropped would be a corrupt answer. An absolute
    /// per-file size ceiling is enforced *before* reading (via the file's metadata) so a
    /// giant file is refused without first slurping it into memory; a batch-level count cap
    /// and cumulative-byte budget ([`check_attachment_bounds`](crate::attach::check_attachment_bounds))
    /// bound the *whole call* the same way — a stray thousand-file glob, or many
    /// individually-legal files summing to an OOM, is refused before the offending read.
    ///
    /// **The read goes through the read-only kaish VFS, not `std::fs::read`** — the same
    /// mechanism `view_image` uses. The canonicalize + containment check above is the
    /// *friendly early error*; the read itself is mounted on a [`KaishWorker`] rooted at
    /// the attachment's containing tree, whose VFS re-resolves at read time and refuses to
    /// follow a symlink out of that tree (proved by `tests/containment.rs`'s
    /// `mount_layer_symlink_*` battery). That closes the check-then-open TOCTOU window the
    /// old `std::fs::read` left open — a path swapped for an out-of-tree symlink after the
    /// check is rejected at the mount layer regardless of timing, structurally rather than
    /// by racing a re-check. One worker is spawned per *distinct* containing tree and
    /// reused across attachments under it, so the common case (files under one project
    /// root) builds a single worker.
    ///
    /// `origin` is who named the paths. An [`AttachOrigin::Operator`] path (a CLI
    /// `--attach`) outside the allowed set is read through a one-off worker rooted at the
    /// canonical file's parent instead of being refused; every other check above still
    /// applies. An [`AttachOrigin::Caller`] path (an MCP tool's `attach`) keeps the
    /// allowed set.
    ///
    /// [`AttachOrigin::Operator`]: crate::attach::AttachOrigin::Operator
    /// [`AttachOrigin::Caller`]: crate::attach::AttachOrigin::Caller
    pub async fn resolve_attachments(
        &self,
        paths: &[String],
        origin: crate::attach::AttachOrigin,
    ) -> Result<Vec<crate::attach::Attachment>, McpError> {
        use crate::attach::{classify, DEFAULT_MAX_IMAGE_BYTES, DEFAULT_MAX_TEXT_BYTES};
        let files = self
            .read_contained(
                paths,
                DEFAULT_MAX_TEXT_BYTES.max(DEFAULT_MAX_IMAGE_BYTES),
                origin,
            )
            .await?;
        // Label each attachment with the caller's path (what they typed), not the
        // canonical one — it's their reference and it's what the model should see.
        files
            .into_iter()
            .map(|(p, bytes)| {
                classify(&p, &bytes, DEFAULT_MAX_TEXT_BYTES, DEFAULT_MAX_IMAGE_BYTES)
                    .map_err(|e| McpError::invalid_params(format!("{e:#}"), None))
            })
            .collect()
    }

    /// Read the named files through the read-only VFS and return each one's bytes beside
    /// the path the caller typed. Same checks as
    /// [`resolve_attachments`](Self::resolve_attachments); `max_file_bytes` is the
    /// per-file ceiling, checked from metadata and again on the bytes read. `origin`
    /// decides what happens to a path outside the allowed set, as there.
    pub(crate) async fn read_contained(
        &self,
        paths: &[String],
        max_file_bytes: usize,
        origin: crate::attach::AttachOrigin,
    ) -> Result<Vec<(String, Vec<u8>)>, McpError> {
        use crate::attach::{check_attachment_bounds, DEFAULT_MAX_ATTACHMENTS, DEFAULT_MAX_TOTAL_BYTES};
        let read_ceiling = max_file_bytes;
        // Check the count before canonicalizing the list.
        check_attachment_bounds(
            paths.len(),
            0,
            DEFAULT_MAX_ATTACHMENTS,
            DEFAULT_MAX_TOTAL_BYTES,
        )
        .map_err(|e| McpError::invalid_params(format!("{e:#}"), None))?;
        // One read-only worker per distinct containing tree, reused across attachments
        // under it (a worker owns a thread + kernel build, so we don't want one per file).
        let mut workers: std::collections::HashMap<PathBuf, KaishWorker> =
            std::collections::HashMap::new();
        let mut out = Vec::with_capacity(paths.len());
        let mut total_bytes: u64 = 0;
        for p in paths {
            let raw = std::path::PathBuf::from(p);
            let canon = std::fs::canonicalize(&raw).map_err(|e| {
                McpError::invalid_params(
                    format!(
                        "attachment {} could not be resolved: {e}. Paths are relative to \
                         kaibo's launch directory unless absolute; check the spelling.",
                        raw.display()
                    ),
                    None,
                )
            })?;
            // A regular file, not a directory — symmetric with resolve_root's dir
            // check, the mirror image (we inline a file's bytes, not mount a tree).
            let meta = std::fs::metadata(&canon).map_err(|e| {
                McpError::invalid_params(
                    format!("attachment {} could not be read: {e}", canon.display()),
                    None,
                )
            })?;
            if !meta.is_file() {
                return Err(McpError::invalid_params(
                    format!(
                        "attachment {} is not a regular file. Name the file itself.",
                        canon.display()
                    ),
                    None,
                ));
            }
            // Same boundary as a session root — and the tree to root the VFS read at.
            // An operator-named file outside it gets a worker rooted at its own parent
            // instead: the operator typed this one path, and no model steers it.
            let tree = match (self.containing_tree(&canon), origin) {
                (Some(tree), _) => tree,
                (None, crate::attach::AttachOrigin::Operator) => operator_file_parent(&canon)?,
                (None, crate::attach::AttachOrigin::Caller) => {
                    return Err(self.containment_error(&raw, &canon))
                }
            };
            // Bound the read by the absolute ceiling before slurping.
            if meta.len() > read_ceiling as u64 {
                return Err(McpError::invalid_params(
                    format!(
                        "attachment {} is {} bytes, over the {read_ceiling}-byte cap. Nothing \
                         was read. Attach a smaller file.",
                        canon.display(),
                        meta.len()
                    ),
                    None,
                ));
            }
            // Cumulative budget across the batch, checked *before* this file's read so a
            // batch of individually-legal files can't sum to an out-of-memory read. The
            // running total saturates so a crafted size can't wrap past the budget.
            total_bytes = total_bytes.saturating_add(meta.len());
            check_attachment_bounds(
                out.len() + 1,
                total_bytes,
                DEFAULT_MAX_ATTACHMENTS,
                DEFAULT_MAX_TOTAL_BYTES,
            )
            .map_err(|e| McpError::invalid_params(format!("{e:#}"), None))?;
            // Read *through the VFS* rooted at the containing tree — see the doc-comment.
            // A swapped escaping symlink is refused at the mount, not read through.
            if !workers.contains_key(&tree) {
                let worker =
                    KaishWorker::spawn_with(&tree, self.config.sandbox.clone()).map_err(|e| {
                        McpError::internal_error(
                            format!("attachment reader for {}: {e:#}", tree.display()),
                            None,
                        )
                    })?;
                workers.insert(tree.clone(), worker);
            }
            // Read one byte past `max_file_bytes`: a file swapped in after the stat
            // cannot fill memory, and an over-cap file is refused by length.
            let read_cap = max_file_bytes as u64 + 1;
            let bytes = workers[&tree]
                .read_file_capped(canon.clone(), read_cap)
                .await
                .map_err(|e| {
                    McpError::invalid_params(
                        format!("attachment {} could not be read: {e:#}", canon.display()),
                        None,
                    )
                })?;
            // Label the attachment with the caller's path (what they typed), not the
            // canonical one — it's their reference and it's what the model should see.
            if bytes.len() as u64 > max_file_bytes as u64 {
                return Err(McpError::invalid_params(
                    format!(
                        "attachment {} grew past the {max_file_bytes}-byte cap while it was \
                         being read. Nothing was kept. Attach a file that is not changing.",
                        canon.display()
                    ),
                    None,
                ));
            }
            out.push((p.clone(), bytes));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use crate::config::Config;
    use crate::server::Resolver;
    use crate::test_support::{capture_tracing, CapturedEvent};
    use std::sync::Arc;

    /// A resolver whose whole allowed set is one temp directory.
    fn resolver_rooted_at(root: &std::path::Path) -> Resolver {
        let mut config = Config::builtin();
        config.root = Some(root.to_path_buf());
        config.infer_cwd = false;
        Resolver::from_config(Arc::new(config)).expect("resolver builds")
    }

    /// The one event a containment refusal must emit, or a description of what was
    /// emitted instead — the assertion message is what a reader debugs from.
    fn refusal_event(events: &[CapturedEvent]) -> CapturedEvent {
        events
            .iter()
            .find(|e| e.has_field("outcome", "refused"))
            .cloned()
            .unwrap_or_else(|| {
                panic!(
                    "no `outcome = refused` event; captured {} event(s): {:?}",
                    events.len(),
                    events
                        .iter()
                        .map(|e| (e.level, &e.message, &e.fields))
                        .collect::<Vec<_>>()
                )
            })
    }

    /// The boundary firing is the most interesting thing kaibo does, and until now it
    /// left no trace at all: `resolve_root` returns the refusal to the caller and the
    /// server records nothing, so an operator watching a fleet cannot tell a boundary
    /// that never fired from one that fired a hundred times.
    ///
    /// The event carries `outcome = "refused"` as a field — that name is already on
    /// [`SAFE_ATTRIBUTES`](crate::otel_filter::SAFE_ATTRIBUTES), so the *record that a
    /// refusal happened* exports with no content policy change — and names the path in
    /// the message body, which follows kaibo's existing rule for a path: content, and
    /// so redacted from traces unless the operator opts in.
    #[test]
    fn a_refused_root_says_so() {
        let allowed = tempfile::tempdir().expect("temp allowed tree");
        let outside = tempfile::tempdir().expect("temp outside tree");
        let resolver = resolver_rooted_at(allowed.path());
        let asked = outside.path().display().to_string();

        let captured = capture_tracing(async {
            let refusal = resolver.resolve_root(Some(asked.clone()));
            assert!(
                refusal.is_err(),
                "guard: the path is outside the allowed set"
            );
        });

        let event = refusal_event(&captured.events());
        assert_eq!(
            event.level,
            tracing::Level::WARN,
            "a boundary refusal is a warning, not an info line: {event:?}"
        );
        assert!(
            event.message.contains(&asked),
            "the message names the path that was refused: {}",
            event.message
        );
        assert!(
            !event.fields.values().any(|v| v.contains(&asked)),
            "the path stays in the message body, out of the always-exported fields: {:?}",
            event.fields
        );
    }

    /// The same funnel, reached from the attachment surface. `resolve_attachments` and
    /// `resolve_root` share `containment_error` precisely so the two boundaries cannot
    /// drift; this pins that the telemetry cannot drift either.
    #[test]
    fn a_refused_attachment_says_so() {
        let allowed = tempfile::tempdir().expect("temp allowed tree");
        let outside = tempfile::tempdir().expect("temp outside tree");
        let file = outside.path().join("secret.txt");
        std::fs::write(&file, b"outside the boundary").expect("fixture file");
        let resolver = resolver_rooted_at(allowed.path());
        let asked = file.display().to_string();

        let captured = capture_tracing(async {
            let refusal = resolver
                .resolve_attachments(
                    std::slice::from_ref(&asked),
                    crate::attach::AttachOrigin::Caller,
                )
                .await;
            assert!(
                refusal.is_err(),
                "guard: the file is outside the allowed set"
            );
        });

        let event = refusal_event(&captured.events());
        assert!(
            event.message.contains(&asked),
            "the message names the attachment that was refused: {}",
            event.message
        );
    }

    /// And from the single-file surface `view_image` reads through.
    #[test]
    fn a_refused_file_read_says_so() {
        let allowed = tempfile::tempdir().expect("temp allowed tree");
        let outside = tempfile::tempdir().expect("temp outside tree");
        let file = outside.path().join("secret.png");
        std::fs::write(&file, b"outside the boundary").expect("fixture file");
        let resolver = resolver_rooted_at(allowed.path());
        let asked = file.display().to_string();

        let captured = capture_tracing(async {
            let refusal = resolver.read_contained_file(&asked, 1 << 20).await;
            assert!(
                refusal.is_err(),
                "guard: the file is outside the allowed set"
            );
        });

        let event = refusal_event(&captured.events());
        assert!(
            event.message.contains(&asked),
            "the message names the file that was refused: {}",
            event.message
        );
    }

    /// A path *inside* the boundary must stay quiet. The warn is a signal an operator
    /// can alert on, which it stops being the moment an ordinary call emits it.
    #[test]
    fn an_allowed_root_emits_no_refusal() {
        let allowed = tempfile::tempdir().expect("temp allowed tree");
        let resolver = resolver_rooted_at(allowed.path());
        let asked = allowed.path().display().to_string();

        let captured = capture_tracing(async {
            resolver
                .resolve_root(Some(asked))
                .expect("guard: the path is inside the allowed set");
        });

        assert!(
            !captured
                .events()
                .iter()
                .any(|e| e.has_field("outcome", "refused")),
            "an allowed path emits no refusal: {:?}",
            captured.events()
        );
    }
}
