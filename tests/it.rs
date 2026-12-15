//! The merged integration test binary: one link instead of one per file, so a change under
//! `src/` relinks this and the few standalone targets, not every test. Each `mod` below is
//! a file in `tests/` kept in place (docs and comments cite those paths). Files that need
//! their own process, or that mutate process-global state, are standalone `[[test]]`
//! targets in `Cargo.toml`; see the comment there.
//!
//! A new file in `tests/` must be added here or as its own `[[test]]` (`autotests` is
//! off, so an unlisted file never runs). It belongs standalone if it changes the cwd or
//! an env var, writes a file and then execs it, opens a `CredentialStore` (the first
//! one a process opens is the one its signed-in arms read, as in `chatgpt_plan`), or installs a process-global
//! provider. Otherwise it belongs here.

mod attach;
mod attach_cli;
mod bfl_live;
mod bfl_transport;
mod cast_param;
mod config_guide_cli;
mod consult;
mod containment;
mod dashscope_live;
mod dashscope_transport;
mod decide_cli;
mod decide_live;
mod decide_transport;
mod effort_wire;
mod gating;
mod gemini_media_transport;
mod guards;
mod http_transport;
mod http_wire;
mod jobs_cli;
mod jobs_ledger;
mod list_models_tool;
mod llm_timeout;
mod login_cli;
mod mcp_bridge;
mod mcp_socket;
mod mcp_stdio;
mod media_inputs;
mod no_bind;
mod no_write_path;
mod openai_effort_wire;
mod openai_images_live;
mod openai_images_transport;
mod otel_filter;
mod rig_wire;
mod run_kaish_tool;
mod sandbox;
mod save_artifact;
mod span_fields;
mod stability_audio_transport;
mod stability_live;
mod telemetry_cli;
mod turn_limits;
mod vllm_reasoning;
mod web_live;
mod web_transport;
mod worker;
mod write_cas;

/// Every `tests/*.rs` file is either a `mod` above or a `[[test]]` path in `Cargo.toml`.
/// With `autotests` off, a file in neither place compiles into nothing and its tests
/// never run, with no warning.
#[test]
fn every_test_file_is_built() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let it = std::fs::read_to_string(root.join("tests/it.rs")).unwrap();
    let cargo = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
    let mut checked = 0;
    let mut missing = Vec::new();
    for entry in std::fs::read_dir(root.join("tests")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let stem = path.file_stem().unwrap().to_str().unwrap().to_string();
        checked += 1;
        if stem == "it" {
            continue;
        }
        let merged = it.lines().any(|l| l.trim() == format!("mod {stem};"));
        let standalone = cargo.contains(&format!("path = \"tests/{stem}.rs\""));
        if merged == standalone {
            missing.push(stem);
        }
    }
    assert!(checked > 50, "read only {checked} files from tests/");
    assert!(
        missing.is_empty(),
        "each of these tests/ files must be a `mod` in tests/it.rs or a `[[test]]` in \
         Cargo.toml, not neither and not both: {missing:?}"
    );
}
