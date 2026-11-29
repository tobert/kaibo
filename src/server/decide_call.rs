//! `decide` preparation shared by the MCP tool and `kaibo decide`: pick the cast and its
//! `decision` slot, validate the questions, read and classify any attached files through
//! the contained VFS, resolve the key, and build the client. Both front doors then send
//! one request and render the answer with the functions below, so they cannot drift.

use rmcp::ErrorData as McpError;

use crate::config::ModelRole;
use crate::decide::{
    DecideError, DecisionClient, DecisionRequest, DecisionResponse, ImageResolution, Question,
};

use super::Resolver;

/// What a front door hands over: the state, the questions, and optional files.
pub struct DecideCall {
    pub state: serde_json::Value,
    pub questions: std::collections::BTreeMap<String, Question>,
    pub attach: Vec<String>,
    pub image_resolution: Option<ImageResolution>,
    pub cast: Option<String>,
}

/// Why a call was refused before any request left, tagged by who can fix it: `usage` is
/// the caller's request (a bad cast, question, or file kind), `setup` is the environment
/// or boundary (a path outside the allowed set, a missing key). The CLI maps them to exit
/// 2 and 3; the MCP tool carries the same message either way.
pub struct PrepareError {
    pub setup: bool,
    pub error: McpError,
}

impl PrepareError {
    fn usage(error: McpError) -> Self {
        Self { setup: false, error }
    }
    fn setup(error: McpError) -> Self {
        Self { setup: true, error }
    }
    pub fn into_mcp(self) -> McpError {
        self.error
    }
}

/// A request that passed every check, ready to send.
pub struct PreparedDecide {
    pub cast: String,
    pub model: String,
    pub request: DecisionRequest,
    pub client: DecisionClient,
}

impl Resolver {
    /// Validate a `decide` call and build the request and client for it. `url_override`
    /// replaces the provider endpoint (tests point it at a local listener).
    pub async fn prepare_decide(
        &self,
        call: DecideCall,
        url_override: Option<String>,
    ) -> Result<PreparedDecide, PrepareError> {
        let cast_arg = call.cast.clone();
        let mut cast = self
            .resolve_cast(cast_arg.clone())
            .map_err(PrepareError::usage)?;
        // An omitted `cast` on a server whose default cannot decide uses the one cast that
        // can; with two or more, the refusal below names them rather than picking.
        let deciders: Vec<&String> = self
            .config
            .casts
            .keys()
            .filter(|name| self.config.cast_can_decide(name))
            .collect();
        if cast_arg.is_none() && cast.slot(ModelRole::Decision).is_none() {
            if let [only] = deciders.as_slice() {
                cast = self
                    .resolve_cast(Some((*only).clone()))
                    .map_err(PrepareError::usage)?;
            }
        }
        let Some(slot) = cast.slot(ModelRole::Decision) else {
            let named = if deciders.is_empty() {
                String::new()
            } else {
                format!(
                    " Casts with a `decision` slot: {}.",
                    deciders
                        .iter()
                        .map(|n| format!("`{n}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            return Err(PrepareError::usage(McpError::invalid_params(
                format!(
                    "cast `{}` has no `decision` slot, so it cannot decide. Pass `cast` \
                     naming one whose `decision` slot points at an `openrouter` or `gemini` \
                     backend; \
                     when `cast` is omitted the default applies, set by `[server] cast` in \
                     config.toml.{named} kaibo://config lists the configured casts and \
                     their slots.",
                    cast.name,
                ),
                None,
            )));
        };
        let backend = self
            .config
            .resolve_backend(&slot.backend)
            .map_err(|e| PrepareError::setup(McpError::internal_error(format!("{e:#}"), None)))?;
        let Some(wire) = crate::decide::DecisionsWire::for_kind(backend.kind) else {
            return Err(PrepareError::setup(McpError::internal_error(
                format!(
                    "backend `{}` (kind `{}`) has no Decisions route; config load \
                     should have refused this cast",
                    backend.name,
                    backend.kind.canonical_name(),
                ),
                None,
            )));
        };
        let url = match &url_override {
            Some(url) => url.clone(),
            None => wire.url(backend.base_url.as_deref()),
        };
        // Validate before resolving the key: the key may come from an operator command.
        let mut request = crate::decide::DecisionRequest::new_for(
            wire,
            slot.id.clone(),
            call.state,
            call.questions,
        )
        .map_err(|e| PrepareError::usage(McpError::invalid_params(e.to_string(), None)))?;
        // Files ride the same containment and size checks as `oneshot`'s attachments. A
        // wire that reads text only refuses them here, before any file is read.
        if !call.attach.is_empty() {
            if !request.accepts_media() {
                return Err(PrepareError::usage(McpError::invalid_params(
                    crate::decide::DecideError::MediaUnsupported.to_string(),
                    None,
                )));
            }
            // The per-file ceiling is the whole call's budget, so a single file up to it
            // reaches `classify_media`, whose refusals name the image or audio cap.
            let files = self
                .read_contained(&call.attach, crate::decide::MAX_MEDIA_TOTAL_BYTES)
                .await
                .map_err(PrepareError::setup)?;
            let mut media = Vec::with_capacity(files.len());
            let mut total = 0usize;
            for (path, bytes) in files {
                total = total.saturating_add(bytes.len());
                if total > crate::decide::MAX_MEDIA_TOTAL_BYTES {
                    return Err(PrepareError::usage(McpError::invalid_params(
                        format!(
                            "the attached files reach {total} bytes at `{path}`, over the {} \
                             bytes one `decide` call sends. Attach fewer or smaller files.",
                            crate::decide::MAX_MEDIA_TOTAL_BYTES
                        ),
                        None,
                    )));
                }
                media.push(
                    crate::decide::classify_media(&path, &bytes, call.image_resolution)
                        .map_err(|e| PrepareError::usage(McpError::invalid_params(e, None)))?,
                );
            }
            request = request
                .with_media(media)
                .map_err(|e| PrepareError::usage(McpError::invalid_params(e.to_string(), None)))?;
        }
        // The backend's `data_collection` pin rides this request too, as it does every
        // OpenRouter completion.
        if backend.data_collection == crate::config::DataCollection::Deny {
            request = request.deny_data_collection();
        }
        let key = backend.resolve_key().map_err(|e| {
            PrepareError::setup(McpError::invalid_params(
                format!("cast `{}` decision slot: {e:#}", cast.name),
                None,
            ))
        })?;
        let client = crate::decide::DecisionClient::new(url, key, backend.request_timeout)
            .map_err(|e| PrepareError::setup(McpError::internal_error(format!("{e:#}"), None)))?;
        Ok(PreparedDecide {
            cast: cast.name.clone(),
            model: slot.id.clone(),
            request,
            client,
        })
    }
}

/// The answer text a front door prints: the answers as JSON, then the provenance footer.
pub fn render_decision(cast: &str, resp: &DecisionResponse) -> Result<String, serde_json::Error> {
    let body = serde_json::to_string_pretty(&resp.answers)?;
    Ok(format!(
        "{body}\n\n———\nkaibo · cast `{cast}` · model `{}`{}",
        resp.model,
        resp.usage
            .footer()
            .map(|line| format!("\n{line}"))
            .unwrap_or_default(),
    ))
}

/// The failure text a front door prints when the provider refused or the call failed.
pub fn decision_failure(cast: &str, model: &str, e: &DecideError) -> String {
    format!(
        "decide failed on cast `{cast}` (model `{model}`): {e}. {}",
        e.next_step()
    )
}
