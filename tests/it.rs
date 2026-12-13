//! The merged integration test binary: one link instead of one per file, so a change under
//! `src/` relinks this and the few standalone targets, not every test. Each `mod` below is
//! a file in `tests/` kept in place (docs and comments cite those paths). Files that need
//! their own process, or that mutate process-global state, are standalone `[[test]]`
//! targets in `Cargo.toml`; see the comment there.

mod attach;
mod bfl_live;
mod bfl_transport;
mod cast_param;
mod chatgpt_plan;
mod config;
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
