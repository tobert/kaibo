//! Attachments: a tool-less call may name workspace files to inline as context, read
//! and containment-checked server-side so the bytes never transit the calling agent's
//! context. The boundary is the *same* allowed-set check every path obeys — these tests
//! are the teeth proving an attachment can't read outside the workspace, plus the vision
//! gate that refuses an image to a blind synth model.
//!
//! Written first (TDD): they exercise the real `resolve_attachments` containment path
//! and the real `batch_submit` vision gate, both offline (no provider key needed — the
//! gate fires before any network client is built).

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use kaibo::attach::{AttachOrigin, Attachment};
use kaibo::config::{Cast, Config, Lane, ModelRole, ModelSlot};
use kaibo::consult::ConsultAttachment;
use kaibo::server::{BatchSubmitInput, KaiboHandler, Resolver};
use rmcp::handler::server::wrapper::Parameters;
use tempfile::tempdir;

/// A handler whose allowed set is just `root` (the default-root path, which also enters
/// the allowed set) — the single-workspace shape attachments are scoped to.
fn handler_rooted_at(root: &Path) -> KaiboHandler {
    let mut config = Config::builtin();
    config.root = Some(root.to_path_buf());
    config.allow_paths = vec![];
    KaiboHandler::new(config).expect("handler builds")
}

/// A minimal blob with a real PNG signature — enough to exercise sniff + base64 without
/// decoding a real image.
fn fake_png() -> Vec<u8> {
    let mut v = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    v.extend(std::iter::repeat_n(0xAB, 32));
    v
}

// --- happy paths: a workspace file inlines ----------------------------------

/// A UTF-8 file inside the workspace resolves to a Text attachment carrying its body.
#[tokio::test]
async fn workspace_text_file_inlines_as_text() {
    let root = tempdir().unwrap();
    let file = root.path().join("README.md");
    fs::write(&file, "# kaibo\nhello\n").unwrap();
    let handler = handler_rooted_at(root.path());

    let atts = handler
        .resolve_attachments(&[file.to_string_lossy().to_string()])
        .await
        .expect("an in-workspace text file must inline");
    assert_eq!(atts.len(), 1);
    match &atts[0] {
        Attachment::Text { body, .. } => assert!(body.contains("hello"), "body carried: {body}"),
        other => panic!("expected Text, got {other:?}"),
    }
}

/// A workspace image resolves to an Image attachment with the sniffed mime.
#[tokio::test]
async fn workspace_image_file_inlines_as_image() {
    let root = tempdir().unwrap();
    let file = root.path().join("logo.png");
    fs::write(&file, fake_png()).unwrap();
    let handler = handler_rooted_at(root.path());

    let atts = handler
        .resolve_attachments(&[file.to_string_lossy().to_string()])
        .await
        .expect("an in-workspace image must inline");
    match &atts[0] {
        Attachment::Image { mime, .. } => assert_eq!(*mime, "image/png"),
        other => panic!("expected Image, got {other:?}"),
    }
}

// --- teeth: the boundary holds ----------------------------------------------

/// An attachment whose path resolves *outside* the allowed set is refused, naming the
/// boundary and a widening knob — the same rejection a session root gets.
#[tokio::test]
async fn attachment_outside_allowed_set_is_rejected() {
    let allowed = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let secret = outside.path().join("secret.txt");
    fs::write(&secret, "sensitive\n").unwrap();
    let handler = handler_rooted_at(allowed.path());

    let err = handler
        .resolve_attachments(&[secret.to_string_lossy().to_string()])
        .await
        .expect_err("a file outside the workspace must be refused");
    let msg = format!("{err:?}");
    assert!(
        msg.to_lowercase().contains("allowed") || msg.contains("--allow-path"),
        "rejection must name the boundary, got: {msg}"
    );
}

/// A symlink *inside* the workspace whose target is outside is refused: `canonicalize`
/// resolves the link, so the containment check sees the real outside path. This proves
/// the boundary is canonicalize-based, not string-prefix-based — the read-escape teeth.
#[tokio::test]
async fn attachment_symlink_escaping_workspace_is_rejected() {
    let allowed = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let secret = outside.path().join("secret.txt");
    fs::write(&secret, "outside\n").unwrap();
    let link = allowed.path().join("link.txt");
    std::os::unix::fs::symlink(&secret, &link).unwrap();
    let handler = handler_rooted_at(allowed.path());

    let err = handler
        .resolve_attachments(&[link.to_string_lossy().to_string()])
        .await
        .expect_err("a symlink whose target is outside must be refused");
    let msg = format!("{err:?}");
    assert!(
        msg.to_lowercase().contains("allowed") || msg.contains("--allow-path"),
        "rejection must name the boundary, got: {msg}"
    );
}

/// A directory is not a regular file — refused, since attachments inline a file's bytes
/// rather than mount a tree (the mirror image of `resolve_root`'s dir requirement).
#[tokio::test]
async fn attachment_directory_is_rejected() {
    let root = tempdir().unwrap();
    let sub = root.path().join("sub");
    fs::create_dir(&sub).unwrap();
    let handler = handler_rooted_at(root.path());

    let err = handler
        .resolve_attachments(&[sub.to_string_lossy().to_string()])
        .await
        .expect_err("a directory must be refused");
    assert!(
        format!("{err:?}").contains("not a regular file"),
        "rejection must explain the file requirement, got: {err:?}"
    );
}

/// A binary file that is neither valid UTF-8 nor a recognized image is refused rather
/// than inlined as mojibake — crash over corruption, even from inside the workspace.
#[tokio::test]
async fn attachment_binary_inside_workspace_is_refused() {
    let root = tempdir().unwrap();
    let file = root.path().join("mystery.bin");
    fs::write(&file, [0x00, 0xFF, 0xFE, 0xFD]).unwrap();
    let handler = handler_rooted_at(root.path());

    let err = handler
        .resolve_attachments(&[file.to_string_lossy().to_string()])
        .await
        .expect_err("non-text non-image binary must be refused");
    assert!(
        format!("{err:?}").contains("neither valid UTF-8"),
        "rejection must explain the encoding gap, got: {err:?}"
    );
}

// --- the VFS read path: per-tree worker rooting --------------------------------

/// An attachment in a *second* allowed tree (not the default root) reads correctly. This
/// exercises the new read path's tree selection: `resolve_attachments` reads through a
/// kaish worker rooted at the attachment's *containing* allowed tree, so picking the right
/// one is load-bearing — a worker rooted at the wrong tree would fail the VFS read
/// (the file sits outside its mount). Proves the read goes through the VFS, mounted right.
#[tokio::test]
async fn attachment_in_a_second_allowed_tree_reads_through_its_own_worker() {
    let root = tempdir().unwrap();
    let other = tempdir().unwrap();
    let file = other.path().join("notes.md");
    fs::write(&file, "# notes\nsecond-tree-body\n").unwrap();

    // Two allowed trees: the default root and a second --allow-path.
    let mut config = Config::builtin();
    config.root = Some(root.path().to_path_buf());
    config.allow_paths = vec![other.path().to_path_buf()];
    let handler = KaiboHandler::new(config).expect("handler builds");

    let atts = handler
        .resolve_attachments(&[file.to_string_lossy().to_string()])
        .await
        .expect("a file in a second allowed tree must inline");
    match &atts[0] {
        Attachment::Text { body, .. } => assert!(
            body.contains("second-tree-body"),
            "body read through the second tree's worker: {body}"
        ),
        other => panic!("expected Text, got {other:?}"),
    }
}

/// Too many attachments in one call is refused up front — the batch-level count cap,
/// checked before any filesystem work (a stray glob shouldn't canonicalize thousands of
/// paths). The cap is `DEFAULT_MAX_ATTACHMENTS` (64); 65 dummy paths trip it before any
/// of them is even resolved, so they needn't exist.
#[tokio::test]
async fn too_many_attachments_is_refused() {
    let handler = handler_rooted_at(tempdir().unwrap().path());
    let many: Vec<String> = (0..65).map(|i| format!("/nonexistent/f{i}.txt")).collect();
    let err = handler
        .resolve_attachments(&many)
        .await
        .expect_err("more than the count cap must be refused");
    assert!(
        format!("{err:?}").contains("too many attachments"),
        "refusal names the count cap, got: {err:?}"
    );
}

// --- operator attachments: a CLI `--attach` outside the allowed set -------------

/// The inline budget `consult` resolves against in these tests: small, so a fixture can
/// sit just past it without a 256 KiB file.
const BUDGET: usize = 64;

/// The CLI tags `--attach` as [`AttachOrigin::Operator`]: a file outside the allowed set
/// is read anyway, through a one-off worker rooted at the file's parent. The read going
/// through the VFS is what proves the worker's root: a worker rooted at the allowed tree
/// could not see the file, so the body comes back only if the parent was mounted.
#[tokio::test]
async fn operator_attachment_outside_allowed_set_reads_through_its_parent() {
    let allowed = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let diff = outside.path().join("change.diff");
    fs::write(&diff, "--- a\n+++ b\n+operator-named-body\n").unwrap();
    let handler = handler_rooted_at(allowed.path());

    let atts = handler
        .resolver()
        .resolve_attachments(
            &[diff.to_string_lossy().to_string()],
            AttachOrigin::Operator,
        )
        .await
        .expect("an operator-named file outside the allowed set must read");
    match &atts[0] {
        Attachment::Text { path, body } => {
            assert!(body.contains("operator-named-body"), "body read: {body}");
            assert_eq!(path, &diff.to_string_lossy(), "labeled with the typed path");
        }
        other => panic!("expected Text, got {other:?}"),
    }
}

/// The same file named by an MCP caller is still refused: only the operator tag reads
/// outside the allowed set, and the MCP shim always passes `Caller`.
#[tokio::test]
async fn caller_attachment_outside_allowed_set_is_still_refused() {
    let allowed = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let diff = outside.path().join("change.diff");
    fs::write(&diff, "+body\n").unwrap();
    let handler = handler_rooted_at(allowed.path());
    let named = [diff.to_string_lossy().to_string()];

    for err in [
        handler
            .resolve_attachments(&named)
            .await
            .expect_err("the MCP shim keeps the allowed set"),
        handler
            .resolver()
            .resolve_attachments(&named, AttachOrigin::Caller)
            .await
            .expect_err("a Caller-tagged path keeps the allowed set"),
    ] {
        assert!(
            format!("{err:?}").contains("outside the allowed set"),
            "refusal names the boundary, got: {err:?}"
        );
    }
}

/// The operator tag skips only the containment check. A directory, a missing path and a
/// binary outside the allowed set are refused exactly as inside it.
#[tokio::test]
async fn operator_attachment_keeps_the_file_checks() {
    let allowed = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let dir = outside.path().join("sub");
    fs::create_dir(&dir).unwrap();
    let bin = outside.path().join("mystery.bin");
    fs::write(&bin, [0x00, 0xFF, 0xFE, 0xFD]).unwrap();
    let handler = handler_rooted_at(allowed.path());
    let resolver = handler.resolver();

    for (path, expect) in [
        (dir.clone(), "not a regular file"),
        (outside.path().join("missing.diff"), "could not be resolved"),
        (bin.clone(), "neither valid UTF-8"),
    ] {
        let err = resolver
            .resolve_attachments(
                &[path.to_string_lossy().to_string()],
                AttachOrigin::Operator,
            )
            .await
            .expect_err("the file checks still apply to an operator path");
        assert!(
            format!("{err:?}").contains(expect),
            "{}: expected {expect:?}, got: {err:?}",
            path.display()
        );
    }
}

/// `consult` resolution for an operator file outside the project root that fits the
/// inline budget: inlined as text, labeled with the typed path.
#[tokio::test]
async fn consult_operator_attachment_outside_root_inlines_within_budget() {
    let root = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let diff = outside.path().join("change.diff");
    fs::write(&diff, "+fits\n").unwrap();
    let typed = diff.to_string_lossy().to_string();

    let atts = Resolver::resolve_consult_attachments(
        root.path(),
        std::slice::from_ref(&typed),
        BUDGET,
        &Config::builtin().sandbox,
        AttachOrigin::Operator,
    )
    .await
    .expect("an operator file within budget must inline");
    match atts.as_slice() {
        [ConsultAttachment::Text { path, body }] => {
            assert_eq!(path, &typed, "labeled with the typed path");
            assert_eq!(body, "+fits\n");
        }
        other => panic!("expected one Text, got {other:?}"),
    }
}

/// An operator file outside the root one byte over the budget is refused loudly, never
/// demoted to a read-it-whole directive: the model's shell mounts only the root. The
/// refusal names the size, the budget, both knobs, and moving the file under the root.
#[tokio::test]
async fn consult_operator_attachment_outside_root_just_over_budget_is_refused() {
    let root = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let diff = outside.path().join("change.diff");
    fs::write(&diff, "x".repeat(BUDGET + 1)).unwrap();

    let err = Resolver::resolve_consult_attachments(
        root.path(),
        &[diff.to_string_lossy().to_string()],
        BUDGET,
        &Config::builtin().sandbox,
        AttachOrigin::Operator,
    )
    .await
    .expect_err("an operator file over the budget must be refused, not demoted");
    let msg = format!("{err:?}");
    for needle in [
        format!("{} bytes", BUDGET + 1),
        format!("{BUDGET} bytes"),
        "inline_attach_budget".to_string(),
        "KAIBO_INLINE_ATTACH_BUDGET".to_string(),
        "move the file under".to_string(),
    ] {
        assert!(msg.contains(&needle), "{needle:?} missing from: {msg}");
    }
}

/// The budget is cumulative across a call's attachments, and the out-of-root check runs
/// after the in-root files are counted, whatever order they were named in. Here the
/// out-of-root file fits the budget alone but not beside the in-root one, so it is
/// refused even though it was named first.
#[tokio::test]
async fn consult_operator_budget_check_runs_after_in_root_files_are_counted() {
    let root = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let inside = root.path().join("notes.md");
    fs::write(&inside, "i".repeat(40)).unwrap();
    let diff = outside.path().join("change.diff");
    fs::write(&diff, "o".repeat(40)).unwrap();
    let sandbox = Config::builtin().sandbox;
    let named = [
        diff.to_string_lossy().to_string(),
        inside.to_string_lossy().to_string(),
    ];

    let err = Resolver::resolve_consult_attachments(
        root.path(),
        &named,
        BUDGET,
        &sandbox,
        AttachOrigin::Operator,
    )
    .await
    .expect_err("40 + 40 bytes is over a 64-byte budget");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("already use 40 bytes") && msg.contains("leaving 24"),
        "the refusal counts the in-root file: {msg}"
    );

    // With room for both, both inline, and the caller's order is kept.
    let atts = Resolver::resolve_consult_attachments(
        root.path(),
        &named,
        80,
        &sandbox,
        AttachOrigin::Operator,
    )
    .await
    .expect("80 bytes holds both");
    let paths: Vec<&str> = atts.iter().map(|a| a.path()).collect();
    assert_eq!(paths, vec![named[0].as_str(), "notes.md"]);
    assert!(atts
        .iter()
        .all(|a| matches!(a, ConsultAttachment::Text { .. })));
}

/// An operator image outside the root is refused: consult never inlines an image, and
/// `view_image` reads only inside the root.
#[tokio::test]
async fn consult_operator_image_outside_root_is_refused() {
    let root = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let png = outside.path().join("shot.png");
    fs::write(&png, fake_png()).unwrap();

    let err = Resolver::resolve_consult_attachments(
        root.path(),
        &[png.to_string_lossy().to_string()],
        BUDGET,
        &Config::builtin().sandbox,
        AttachOrigin::Operator,
    )
    .await
    .expect_err("an image outside the root has no way to the model");
    assert!(
        format!("{err:?}").contains("is an image outside the project root"),
        "got: {err:?}"
    );
}

/// An MCP caller's consult attachment outside the root keeps today's refusal, even one
/// small enough to inline.
#[tokio::test]
async fn consult_caller_attachment_outside_root_is_still_refused() {
    let root = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let diff = outside.path().join("change.diff");
    fs::write(&diff, "+fits\n").unwrap();

    let err = Resolver::resolve_consult_attachments(
        root.path(),
        &[diff.to_string_lossy().to_string()],
        BUDGET,
        &Config::builtin().sandbox,
        AttachOrigin::Caller,
    )
    .await
    .expect_err("a caller file outside the root must be refused");
    assert!(
        format!("{err:?}").contains("resolves outside the project root"),
        "got: {err:?}"
    );
}

// --- vision gate: an image to a blind synth is refused offline ----------------

/// `batch_submit` with an image attachment on a synth model pinned vision-blind is
/// refused before any provider client is built — so the misconfig is reported with no
/// key and no network. Proves images are gated on the model's actual vision capability.
#[tokio::test]
async fn image_attachment_to_blind_synth_is_refused() {
    let root = tempdir().unwrap();
    let png = root.path().join("shot.png");
    fs::write(&png, fake_png()).unwrap();

    // A cast whose synth slot is pinned vision-blind on a (batch-capable) anthropic
    // backend. The vision pin forces the gate regardless of the model's real caps.
    let mut config = Config::builtin();
    config.root = Some(root.path().to_path_buf());
    let mut slot = ModelSlot::bare("anthropic", "claude-sonnet-4-6");
    slot.vision = Some(false);
    // `lane = Some(Batch)`: this exercises `batch_submit`, which now refuses a
    // non-batch cast before the vision gate. Anthropic is batch-capable, so the cast
    // is valid; the vision pin is what we're actually testing here.
    slot.lane = Some(Lane::Batch);
    let mut slots = BTreeMap::new();
    slots.insert(ModelRole::Synth, slot);
    config.casts.insert(
        "blindcast".to_string(),
        Cast {
            name: "blindcast".to_string(),
            slots,
        },
    );
    let handler = KaiboHandler::new(config).expect("handler builds");

    let err = handler
        .batch_submit(Parameters(BatchSubmitInput {
            prompts: vec!["describe this".to_string()],
            attach: vec![png.to_string_lossy().to_string()],
            cast: Some("blindcast".to_string()),
            model: None,
            backend: None,
        }))
        .await
        .expect_err("an image to a vision-blind synth must be refused");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("image") && msg.to_lowercase().contains("vision"),
        "refusal must name the image/vision mismatch, got: {msg}"
    );
}

// --- the shared vision gate (batch + oneshot use it identically) -------------

/// `gate_image_attachments` — the one gate both `batch` and `oneshot` call — refuses an
/// image to a vision-blind model, passes text-only and the no-attachment case, and lets
/// an image through to a vision-capable model. This pins the shared rule directly (the
/// `oneshot` handler needs a `Peer` to drive end-to-end, so the gate is tested here).
#[test]
fn shared_vision_gate_refuses_image_to_blind_model_only() {
    let handler = handler_rooted_at(tempdir().unwrap().path());
    let text = Attachment::Text {
        path: "a.txt".into(),
        body: "x".into(),
    };
    let image = Attachment::Image {
        path: "a.png".into(),
        mime: "image/png",
        data_b64: "QUJD".into(),
    };

    // Blind model + image → refused, naming the model, the cast, and the mismatch.
    let err = handler
        .gate_image_attachments(
            false,
            std::slice::from_ref(&image),
            "some-model",
            "blindcast",
        )
        .expect_err("an image to a blind model must be refused");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("some-model") && msg.contains("blindcast"),
        "names model + cast: {msg}"
    );
    assert!(
        msg.contains("image") && msg.to_lowercase().contains("vision"),
        "names the mismatch: {msg}"
    );

    // Blind model + text-only → allowed (text needs no vision).
    handler
        .gate_image_attachments(false, std::slice::from_ref(&text), "some-model", "c")
        .expect("text-only attachments need no vision");
    // Blind model + nothing → allowed.
    handler
        .gate_image_attachments(false, &[], "some-model", "c")
        .expect("no attachments, no gate");
    // Vision model + image → allowed.
    handler
        .gate_image_attachments(true, &[image], "vlm", "c")
        .expect("a vision model accepts an image");
}
