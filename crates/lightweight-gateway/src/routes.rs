//! The handlers.
//!
//! Request handling follows one order, and each step exists to turn a failure
//! the client cannot diagnose into one it can:
//!
//! 1. **Auth**, which is permissive on loopback and never 401s there.
//! 2. **Parse**, tolerantly — unknown fields are logged, never rejected.
//! 3. **Resolve the model**, tolerating our own context suffix drifting.
//! 4. **Count the prompt** against the loaded context, so an overlong
//!    conversation becomes a parsable 400 instead of an empty stream the
//!    client retries blindly.
//! 5. **Clamp `max_tokens`** rather than rejecting it: the client defaults it
//!    to 65536, which exceeds every context we can load.
//! 6. **Take a slot**, and hold it in a guard that releases on `Drop`.
//! 7. **Stream or aggregate.**

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use lightweight_api::capabilities::{CapabilitiesBody, CapabilityModel};
use lightweight_api::chat::{
    ChatCompletionRequest, ChatCompletionResponse, Choice, RequestError, ResponseFunction,
    ResponseMessage, ResponseToolCall, UsageBody,
};
use lightweight_api::completions::{CompletionChunkBuilder, CompletionRequest};
use lightweight_api::error::ErrorEnvelope;
use lightweight_api::models::ModelList;
use lightweight_api::props::PropsBody;
use lightweight_api::stream::ChunkBuilder;
use lightweight_core::Actionable;
use lightweight_inference::BackendError;
use lightweight_inference::generation::{FinishReason, GenerationEvent};
use lightweight_observability::targets;
use lightweight_store::KeyScope;
use serde_json::json;

use crate::auth::AuthFailure;
use crate::catalog::ResidentModel;
use crate::completions::{self as completions_run, PendingCompletion};
use crate::metrics::{Endpoint, Outcome};
use crate::request_id;
use crate::scheduler::{Band, PeerKey};
use crate::state::GatewayState;
use crate::stream::{self as sse_stream, RequestGuard, StartGeneration};

/// Set only by the router for a control request that arrived over loopback.
/// It is deliberately not a browser credential: [`crate::mark_loopback_control`]
/// strips a client-supplied copy before considering the peer address.
pub(crate) const LOCAL_CONTROL_HEADER: &str = "x-lightweight-local-control";

/// An error on its way to the client.
///
/// The envelope is boxed because this type is the `Err` of the request path's
/// `Result`, and every successful response would otherwise carry the error
/// body's footprint around with it.
struct ApiError {
    status: StatusCode,
    envelope: Box<ErrorEnvelope>,
}

impl ApiError {
    fn new(status: StatusCode, envelope: ErrorEnvelope) -> Self {
        Self {
            status,
            envelope: Box::new(envelope),
        }
    }

    /// The response, after one log line saying the request was refused and
    /// why — status and code, never the request — under the caller's id.
    fn logged(self, request_id: Option<&str>) -> Response {
        tracing::info!(
            target: targets::API,
            request_id,
            status = self.status.as_u16(),
            code = self.envelope.error.code.as_str(),
            "request refused"
        );
        self.into_response()
    }

    /// Build from any workspace error, taking its own idea of the status.
    fn from_backend(err: &BackendError) -> Self {
        let status =
            StatusCode::from_u16(err.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        Self::new(status, ErrorEnvelope::from_error(err))
    }
}

/// A `403` in the gateway's usual error envelope, for refusals decided before
/// any handler runs (the outermost middleware in `lib.rs`).
pub(crate) fn forbidden(message: impl Into<String>, code: &'static str) -> Response {
    ApiError::new(
        StatusCode::FORBIDDEN,
        ErrorEnvelope::invalid_request(message, code),
    )
    .into_response()
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = serde_json::to_vec(&*self.envelope).unwrap_or_else(|_| {
            br#"{"error":{"message":"internal error","type":"server_error","code":"internal"}}"#
                .to_vec()
        });
        (
            self.status,
            [(header::CONTENT_TYPE, "application/json")],
            body,
        )
            .into_response()
    }
}

/// `GET /health`.
///
/// Shaped like llama.cpp's, because clients probe for exactly that, with what
/// we additionally know appended.
///
/// Never refused, even when a key is configured: this is what a health check
/// calls, and those rarely carry credentials. What it *says* narrows instead —
/// an unauthenticated caller on a bind that requires a key is told whether the
/// gateway is serving, and nothing about what.
pub async fn health(State(state): State<Arc<GatewayState>>, headers: HeaderMap) -> Response {
    let resident = state.catalog.resident().await;
    let mut body = json!({
        "status": if resident.is_some() { "ok" } else { "no model loaded" },
        "backend": state.backend.id().to_string(),
    });

    if is_authorized(&state, &headers)
        && let Some(object) = body.as_object_mut()
    {
        object.insert("engine".into(), json!(state.backend.health().await));
        object.insert(
            "model".into(),
            json!(resident.as_ref().map(|model| model.id.to_string())),
        );
    }
    (StatusCode::OK, axum::Json(body)).into_response()
}

/// `GET /version`.
pub async fn version() -> Response {
    axum::Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "build": concat!("hermes-gateway-", env!("CARGO_PKG_VERSION")),
    }))
    .into_response()
}

/// `GET /props`.
///
/// llama.cpp's endpoint, answered with *our* numbers. A client that probes it
/// must be told the same context `/v1/models` advertises; two endpoints
/// disagreeing about the window is worse than one of them being absent.
///
/// | Caller | `n_ctx`, `total_slots`, `build_info` | `model_path`, `hermes.engine` |
/// |---|---|---|
/// | no key, or a wrong one, on a bind that needs one | yes | no |
/// | inference-only key | yes | no |
/// | administrative key, or a gateway that needs no key | yes | yes |
pub async fn props(State(state): State<Arc<GatewayState>>, headers: HeaderMap) -> Response {
    let Some(model) = state.catalog.resident().await else {
        return ApiError::from_backend(&BackendError::NoModelLoaded).into_response();
    };
    let body = PropsBody::new(
        model.n_ctx,
        model.model_path.clone(),
        state.config.max_concurrent_requests,
    );
    // Redacted rather than refused: a client resolving a model's context
    // probes this endpoint, and a 401 would degrade that into a guess. The
    // context and the slot count are what it came for; the filesystem path is
    // not.
    //
    // The path, and the engine's own answer that also carries it, go only to
    // administrative access (an admin key, or no key on a gateway that needs
    // none). An inference-only key is handed to an app that chats; where the
    // weights sit on this machine's disk is an operator's fact, so that key
    // gets exactly what an unauthenticated probe gets. Inference clients lose
    // nothing: they read `default_generation_settings.n_ctx`, which every
    // caller is given.
    let body = if authorize(&state, &headers).is_none() {
        // The engine's own answer, for whoever is diagnosing a disagreement
        // between what was asked for and what is being served. Administrative
        // callers only, and not because it is secret: it carries the engine's
        // model path, which is the one thing `redacted` exists to remove.
        match state.backend.engine_props().await {
            Some(props) => body.with_engine_props(props),
            None => body,
        }
    } else {
        body.redacted()
    };
    axum::Json(body).into_response()
}

/// `GET /v1/models`.
///
/// Open to an inference-only key: a client has to be able to learn which model
/// to name before it can chat, and the list reveals nothing a completion would
/// not.
pub async fn models(State(state): State<Arc<GatewayState>>, headers: HeaderMap) -> Response {
    if let Some(refusal) = authorize_inference(&state, &headers) {
        return refusal;
    }
    axum::Json(ModelList::new(state.catalog.rows().await)).into_response()
}

/// `GET /v1/capabilities`.
///
/// This is the versioned public inference contract. It shares `/v1/models`'
/// authentication rules, but reports readiness even with no resident model so
/// a client can distinguish "no model" from an unreachable provider without
/// consulting the private `/api/v1` control plane.
///
/// Open to an inference-only key for the same reason: it is what the federated
/// Router probes a node with, and routing needs nothing more than inference.
pub async fn capabilities(State(state): State<Arc<GatewayState>>, headers: HeaderMap) -> Response {
    if let Some(refusal) = authorize_inference(&state, &headers) {
        return refusal;
    }
    let model = state.catalog.resident().await.map(|model| CapabilityModel {
        // The same name `/v1/models` lists, so a client reading either finds
        // one model under one id.
        id: model.public_id(),
        context_length: model.n_ctx,
    });
    axum::Json(CapabilitiesBody::new(
        env!("CARGO_PKG_VERSION"),
        model,
        // The scheduler's live slot count, not the one we started with: a load
        // resizes it, and a router balancing on this number must see the
        // engine that is actually running.
        state.scheduler().capacity(),
    ))
    .into_response()
}

/// `GET /metrics`.
///
/// Prometheus text exposition, because that is what a scrape expects to find
/// at that path and inventing a private format would mean every operator
/// writing an exporter.
///
/// Behind the same key as `/v1/models` when one is configured: request rates,
/// token counts and queue depth describe what this machine is doing, and on an
/// exposed bind that is not public information. It carries no prompt text, no
/// completion text and no filesystem path — see [`crate::metrics`].
///
/// Administrative, not inference: a scrape is an operator's view of the whole
/// machine — every key's traffic, not the caller's own — and an inference key
/// handed to one app has no reason to watch what every other consumer is
/// doing. A Prometheus scraper is given an administrative key, or scrapes from
/// the machine itself.
pub async fn metrics(State(state): State<Arc<GatewayState>>, headers: HeaderMap) -> Response {
    if let Some(refusal) = authorize(&state, &headers) {
        return refusal;
    }
    let body = state.metrics_snapshot().await.to_prometheus();
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
        .into_response()
}

/// `GET /api/v1/metrics`.
///
/// The same snapshot as JSON, for our own UI. Under `/api/v1` rather than
/// `/v1`, because `/v1` is the OpenAI surface and a client walking it must
/// never find one of our own endpoints there.
pub async fn metrics_json(State(state): State<Arc<GatewayState>>, headers: HeaderMap) -> Response {
    if let Some(refusal) = authorize(&state, &headers) {
        return refusal;
    }
    axum::Json(state.metrics_snapshot().await).into_response()
}

/// `POST /v1/chat/completions` and the panel's `/api/v1/chat/completions`.
pub async fn chat_completions(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    // Before the body, because a body extractor consumes the request and must
    // come last. Cannot fail: see `PeerKey`.
    peer: PeerKey,
    body: Bytes,
) -> Response {
    // The caller's id, when it sent one — a router always does — on every log
    // line about this request and echoed on its response. Never invented
    // here: see `crate::request_id`.
    let request_id = request_id::from_headers(&headers);
    let request_id = request_id.as_deref();
    if let Some(refusal) = admit_request(&state, &headers) {
        return request_id::echo(refusal, request_id);
    }

    let request: ChatCompletionRequest = match parse_body(&body) {
        Ok(request) => request,
        Err(err) => return request_id::echo(err.logged(request_id), request_id),
    };

    // Logged once per request at debug, never at a level that would fill a
    // log: a client relying on a parameter we ignore is otherwise impossible
    // to discover.
    let ignored = request.ignored_keys();
    if !ignored.is_empty() {
        tracing::debug!(
            target: targets::API,
            request_id,
            fields = ignored.join(","),
            "accepted request fields that this gateway does not act on"
        );
    }

    let metrics = Arc::clone(&state);
    let response = match serve_chat(state, request, peer, request_id).await {
        Ok(response) => response,
        Err(err) => err.logged(request_id),
    };
    metrics
        .metrics()
        .record_request(Endpoint::ChatCompletions, outcome_of(response.status()));
    request_id::echo(response, request_id)
}

/// `POST /v1/completions`.
///
/// The older endpoint, and a genuinely different one: raw text continued with
/// no chat template. See [`crate::completions`] for why one request here can be
/// several generations.
pub async fn completions(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    peer: PeerKey,
    body: Bytes,
) -> Response {
    let request_id = request_id::from_headers(&headers);
    let request_id = request_id.as_deref();
    if let Some(refusal) = admit_request(&state, &headers) {
        return request_id::echo(refusal, request_id);
    }

    let request: CompletionRequest = match parse_body(&body) {
        Ok(request) => request,
        Err(err) => return request_id::echo(err.logged(request_id), request_id),
    };

    let ignored = request.ignored_keys();
    if !ignored.is_empty() {
        tracing::debug!(
            target: targets::API,
            request_id,
            fields = ignored.join(","),
            "accepted request fields that this gateway does not act on"
        );
    }

    let metrics = Arc::clone(&state);
    let response = match serve_completions(state, request, peer, request_id).await {
        Ok(response) => response,
        Err(err) => err.logged(request_id),
    };
    metrics
        .metrics()
        .record_request(Endpoint::Completions, outcome_of(response.status()));
    request_id::echo(response, request_id)
}

/// How a status code counts.
///
/// `Busy` is pulled out of the 5xx range on purpose: it is the only one that
/// says the gateway could not keep up rather than that something broke, and
/// folding it in with genuine failures hides the single number that says the
/// queue needs attention.
fn outcome_of(status: StatusCode) -> Outcome {
    match status {
        StatusCode::SERVICE_UNAVAILABLE => Outcome::Busy,
        status if status.is_success() => Outcome::Ok,
        status if status.is_client_error() => Outcome::ClientError,
        _ => Outcome::ServerError,
    }
}

/// The completion path, once the request has parsed.
async fn serve_completions(
    state: Arc<GatewayState>,
    request: CompletionRequest,
    peer: PeerKey,
    request_id: Option<&str>,
) -> Result<Response, ApiError> {
    let model = state
        .catalog
        .resident()
        .await
        .ok_or_else(|| ApiError::from_backend(&BackendError::NoModelLoaded))?;
    require_matching_model(&model, request.model.as_deref())?;

    let prompts = request.expand().map_err(|err| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            ErrorEnvelope::invalid_request(err.to_string(), err.code()).with_param(err.param()),
        )
    })?;

    // Every prompt is counted and clamped before any of them is generated. A
    // request whose third prompt overflows the window must fail as a 400, not
    // after two completions have already been streamed to the client.
    let mut queue = VecDeque::with_capacity(prompts.len());
    let mut largest_prompt = 0;
    for (index, prompt) in prompts.iter().enumerate() {
        let mut generation = request.to_generation_request(prompt);
        let prompt_tokens = state
            .backend
            .count_prompt_tokens(model.instance, &generation)
            .await
            .map_err(|err| ApiError::from_backend(&err))?;
        if prompt_tokens >= model.n_ctx {
            return Err(ApiError::from_backend(&BackendError::ContextOverflow {
                prompt_tokens,
                n_ctx: model.n_ctx,
            })
            .with_param("prompt"));
        }
        largest_prompt = largest_prompt.max(prompt_tokens);
        generation.max_tokens = Some(clamp_max_tokens(
            request.max_tokens,
            model.n_ctx,
            prompt_tokens,
        ));
        queue.push_back(PendingCompletion {
            index: u32::try_from(index).unwrap_or(u32::MAX),
            request: generation,
            echo: request.echoes_the_prompt().then(|| prompt.clone()),
        });
    }

    // One permit for the whole request, held across every generation in it, so
    // a multi-prompt request cannot be interleaved with another client's.
    //
    // The band is taken from the *largest* prompt in the request, and one
    // request here can carry many: a request is as long as its longest part,
    // and classifying by the first prompt alone would let a short opener carry
    // a dozen long continuations into the fast band. The output budget is
    // shared, so it counts once.
    let band = Band::classify(
        largest_prompt,
        request.max_tokens,
        // Live rather than configured: a model swap re-derives these from the
        // context the new model is actually loaded with.
        state.scheduler().band_limits(),
    );
    let cancel = state.job_token();
    let waiting_since = std::time::Instant::now();
    let permit = state.acquire_slot(band, peer).await.ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorEnvelope::invalid_request(
                "the gateway is busy with another request; try again shortly",
                "server_busy",
            ),
        )
    })?;
    // The builder is made first so the guard can be told what it is accounting
    // for. Naming it costs nothing and has no side effects.
    // Responses name the model as `/v1/models` does: by its alias when it has
    // one. The guard below keeps the canonical id, because what it feeds is
    // the operator's view of the engine, not a client's.
    let builder = CompletionChunkBuilder::new(completion_id(), model.public_id());
    let mut guard = RequestGuard::new(cancel, Some(permit))
        .reporting_to(Arc::clone(state.metrics()))
        .correlating(request_id)
        .describing(builder.id(), model.id.to_string())
        .in_band(band)
        .counting(largest_prompt);
    guard.waited(waiting_since.elapsed());

    tracing::info!(
        target: targets::INFERENCE,
        request_id,
        id = builder.id(),
        model = %model.id,
        completions = queue.len(),
        stream = request.stream,
        "generating text completions"
    );

    let run = completions_run::Run {
        state: Arc::clone(&state),
        instance: model.instance,
        queue,
        builder,
        guard,
        model_id: model.public_id(),
        include_usage: request.wants_usage(),
    };

    if request.stream {
        Ok(streamed_response(completions_run::encode(run)))
    } else {
        match completions_run::aggregate(run).await {
            Ok(response) => Ok((StatusCode::OK, axum::Json(response)).into_response()),
            Err(err) => Err(ApiError::from_backend(&err)),
        }
    }
}

/// Parse a request body, telling malformed JSON apart from the wrong shape.
///
/// They are different mistakes and deserve different sentences. A body that is
/// valid JSON with `tools` as a string is not "not valid JSON", and telling a
/// client it is sends them hunting for a syntax error that is not there.
fn parse_body<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, ApiError> {
    let value: serde_json::Value = serde_json::from_slice(body).map_err(|err| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            ErrorEnvelope::invalid_request(
                format!("the request body is not valid JSON: {err}"),
                "invalid_json",
            ),
        )
    })?;
    serde_json::from_value(value).map_err(|err| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            ErrorEnvelope::invalid_request(
                format!("the request body has a field this endpoint cannot read: {err}"),
                "invalid_request_body",
            ),
        )
    })
}

/// Refuse a request naming a model this gateway is not serving.
fn require_matching_model(model: &ResidentModel, requested: Option<&str>) -> Result<(), ApiError> {
    let requested = requested.unwrap_or_default();
    if model.matches(requested) {
        return Ok(());
    }
    Err(ApiError::new(
        StatusCode::NOT_FOUND,
        ErrorEnvelope::invalid_request(
            format!(
                "the model {requested:?} is not loaded; this gateway is serving {:?}",
                model.public_id()
            ),
            "model_not_found",
        )
        .with_param("model"),
    ))
}

/// The chat completion path, once the request has parsed.
async fn serve_chat(
    state: Arc<GatewayState>,
    request: ChatCompletionRequest,
    peer: PeerKey,
    request_id: Option<&str>,
) -> Result<Response, ApiError> {
    let model = state
        .catalog
        .resident()
        .await
        .ok_or_else(|| ApiError::from_backend(&BackendError::NoModelLoaded))?;

    require_matching_model(&model, request.model.as_deref())?;

    // Every request-level refusal carries its own field, code and sentence, so
    // adding one cannot accidentally produce a 400 that says nothing useful.
    let mut generation = request.to_generation_request().map_err(bad_request)?;

    // Pre-flight. This is what turns "the conversation outgrew the window"
    // into a 400 the client can parse a number out of and act on, instead of
    // an empty stream it retries verbatim.
    let prompt_tokens = state
        .backend
        .count_prompt_tokens(model.instance, &generation)
        .await
        .map_err(|err| ApiError::from_backend(&err))?;

    if prompt_tokens >= model.n_ctx {
        return Err(ApiError::from_backend(&BackendError::ContextOverflow {
            prompt_tokens,
            n_ctx: model.n_ctx,
        })
        .with_param("messages"));
    }

    generation.max_tokens = Some(clamp_max_tokens(
        request.requested_max_tokens(),
        model.n_ctx,
        prompt_tokens,
    ));

    // Which queue this request joins, decided from what has just been
    // measured rather than from anything the client claimed about itself.
    let band = Band::classify(
        prompt_tokens,
        request.requested_max_tokens(),
        // Live rather than configured: a model swap re-derives these from the
        // context the new model is actually loaded with.
        state.scheduler().band_limits(),
    );
    let cancel = state.job_token();
    // Named as `/v1/models` names it — the alias when there is one — on every
    // chunk, queued or not. See `serve_completions`.
    let builder = ChunkBuilder::new(completion_id(), model.public_id());
    tracing::info!(
        target: targets::INFERENCE,
        request_id,
        id = builder.id(),
        model = %model.id,
        prompt_tokens,
        band = band.as_str(),
        stream = request.stream,
        "generating"
    );

    // A slot, or a place in the queue, decided under one lock. Asking twice —
    // "is one free?" and then "put me in the queue" — leaves a gap in which a
    // slot released between the two questions finds an empty queue, goes idle,
    // and leaves the request that was on its way in waiting for the *next*
    // release. At capacity one that is a client waiting out the whole queue
    // timeout in front of a gateway doing nothing.
    let ticket = match state.admit_or_enqueue(band, peer) {
        // The uncontended path, unchanged: take the slot, start the
        // generation, and report any failure to start as an HTTP status,
        // because nothing has been written to the client yet.
        Ok(permit) => {
            let mut guard = RequestGuard::new(cancel.clone(), Some(permit))
                .reporting_to(Arc::clone(state.metrics()))
                .correlating(request_id)
                .describing(builder.id(), model.id.to_string())
                .in_band(band)
                .counting(prompt_tokens);
            let events = state
                .backend
                .generate(model.instance, generation, cancel)
                .await
                .map_err(|err| {
                    guard.failed();
                    ApiError::from_backend(&err)
                })?;
            return Ok(if request.stream {
                streamed_response(sse_stream::encode(
                    events,
                    builder,
                    guard,
                    request.wants_usage(),
                ))
            } else {
                aggregate(events, builder, guard, &model).await
            });
        }
        Err(ticket) => ticket,
    };

    // Contended. A streamed request is answered *now* and waits inside its own
    // response, so the client can see that it is queued and where; anything
    // else waits here and is told 503 if the wait runs out.
    tracing::info!(
        target: targets::SCHEDULER,
        request_id,
        id = builder.id(),
        band = band.as_str(),
        waiting = state.scheduler().snapshot().waiting,
        "queued behind another request"
    );

    if request.stream {
        let deadline = tokio::time::Instant::now() + state.config.queue_timeout;
        let guard = RequestGuard::new(cancel.clone(), None)
            .reporting_to(Arc::clone(state.metrics()))
            .correlating(request_id)
            .describing(builder.id(), model.id.to_string())
            .in_band(band)
            .counting(prompt_tokens);
        let backend = Arc::clone(&state.backend);
        let instance = model.instance;
        let start: StartGeneration = Box::new(move || {
            Box::pin(async move { backend.generate(instance, generation, cancel).await })
        });
        return Ok(streamed_response(sse_stream::encode_queued(
            ticket,
            start,
            deadline,
            state.config.queue_notice_interval,
            builder,
            guard,
            request.wants_usage(),
        )));
    }

    let waiting_since = std::time::Instant::now();
    // The place already taken above, waited on rather than joined again: a
    // second enqueue would go to the back of a queue this request is already
    // in.
    let permit = state.wait_for_slot(ticket).await.ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorEnvelope::invalid_request(
                "the gateway is busy with another request; try again shortly",
                "server_busy",
            ),
        )
    })?;
    let mut guard = RequestGuard::new(cancel.clone(), Some(permit))
        .reporting_to(Arc::clone(state.metrics()))
        .correlating(request_id)
        .describing(builder.id(), model.id.to_string())
        .in_band(band)
        .counting(prompt_tokens);
    guard.waited(waiting_since.elapsed());

    let events = state
        .backend
        .generate(model.instance, generation, cancel)
        .await
        .map_err(|err| {
            guard.failed();
            ApiError::from_backend(&err)
        })?;

    Ok(aggregate(events, builder, guard, &model).await)
}

/// Turn a request-level refusal into the 400 that names the field at fault.
fn bad_request(err: RequestError) -> ApiError {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        ErrorEnvelope::invalid_request(err.to_string(), err.code()).with_param(err.param()),
    )
}

/// The output budget for one request.
///
/// Clamped, never rejected. Hermes defaults `max_tokens` to 65536
/// (`agent/run_agent.py:1673`), which exceeds any context this gateway can
/// load, and refusing it would break every request it makes. One token is
/// reserved so that generation cannot end by filling the window exactly.
fn clamp_max_tokens(requested: Option<u32>, n_ctx: u32, prompt_tokens: u32) -> u32 {
    let available = n_ctx.saturating_sub(prompt_tokens).saturating_sub(1).max(1);
    requested.map_or(available, |requested| requested.clamp(1, available))
}

/// Wrap an SSE frame stream in a response with the headers streaming needs.
fn streamed_response(
    frames: impl futures_util::Stream<Item = Result<String, std::convert::Infallible>> + Send + 'static,
) -> Response {
    let body = Body::from_stream(frames.map(|frame| frame.map(Bytes::from)));
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
        // Without these, a chunk can sit in a buffer somewhere until the next
        // one pushes it out - which on a slow CPU means tokens arriving in
        // bursts, or a keep-alive that never reaches the client it exists for.
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONNECTION, "keep-alive")
        .header("x-accel-buffering", "no")
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Collect a whole generation into one response.
///
/// The non-streaming path is the streaming one with an accumulator on the end,
/// which is the right way round: a stream can always be collected, while a
/// completed response cannot be given back its timing.
async fn aggregate(
    mut events: lightweight_inference::GenerationStream,
    builder: ChunkBuilder,
    guard: RequestGuard,
    model: &ResidentModel,
) -> Response {
    // Held for the whole aggregation: the slot is released, the work
    // cancelled, and what it cost recorded, when this returns by any path.
    let mut guard = guard;

    let mut content = String::new();
    let mut reasoning = String::new();
    let mut tool_calls: BTreeMap<u32, PartialToolCall> = BTreeMap::new();
    let mut usage = UsageBody::default();
    let mut finish_reason = FinishReason::Length;
    let mut timings = None;

    while let Some(event) = events.next().await {
        match event {
            Ok(GenerationEvent::ContentDelta { text }) => {
                guard.first_token();
                content.push_str(&text);
            }
            Ok(GenerationEvent::ReasoningDelta { text }) => {
                guard.first_token();
                reasoning.push_str(&text);
            }
            Ok(GenerationEvent::ToolCallDelta {
                index,
                id,
                name,
                arguments,
            }) => {
                guard.first_token();
                let call = tool_calls.entry(index).or_default();
                // Assigned, not appended - the same discipline the streamed
                // form follows, so both produce the same call.
                if let Some(id) = id {
                    call.id = id;
                }
                if let Some(name) = name {
                    call.name = name;
                }
                if let Some(arguments) = arguments {
                    call.arguments.push_str(&arguments);
                }
            }
            Ok(GenerationEvent::Timings(measured)) => {
                let record = guard.record_mut();
                record.prefill = Some(std::time::Duration::from_secs_f64(
                    measured.prompt_ms / 1000.0,
                ));
                record.decode = Some(std::time::Duration::from_secs_f64(
                    measured.predicted_ms / 1000.0,
                ));
                record.cached_tokens = measured.cached_n;
                timings = serde_json::to_value(measured).ok();
            }
            Ok(GenerationEvent::Finished {
                finish_reason: reason,
                usage: measured,
            }) => {
                finish_reason = reason;
                let record = guard.record_mut();
                record.finish_reason = Some(reason);
                record.prompt_tokens = measured.prompt_tokens;
                record.completion_tokens = measured.completion_tokens;
                if measured.cached_tokens > 0 {
                    record.cached_tokens = measured.cached_tokens;
                }
                usage = UsageBody::from(measured);
            }
            Ok(GenerationEvent::Started { .. }) => {}
            Err(err) => {
                // Nothing has been sent yet, so this can still be an honest
                // HTTP status rather than a half-written body.
                guard.failed();
                guard.record_mut().finish_reason = Some(FinishReason::Error);
                return ApiError::from_backend(&err).into_response();
            }
        }
    }

    if content.is_empty() && tool_calls.is_empty() {
        tracing::warn!(
            target: targets::INFERENCE,
            request_id = guard.request_id(),
            id = builder.id(),
            "the model produced no content and no tool calls"
        );
    }
    guard.completed();

    let mut response = ChatCompletionResponse::new(
        builder.id().to_owned(),
        model.public_id(),
        Choice {
            index: 0,
            message: ResponseMessage {
                role: "assistant".to_owned(),
                content,
                reasoning_content: (!reasoning.is_empty()).then_some(reasoning),
                tool_calls: tool_calls
                    .into_values()
                    .map(|call| ResponseToolCall {
                        id: call.id,
                        r#type: "function".to_owned(),
                        function: ResponseFunction {
                            name: call.name,
                            arguments: call.arguments,
                        },
                    })
                    .collect(),
            },
            finish_reason: finish_reason.as_str().to_owned(),
        },
        usage,
    );
    response.timings = timings;

    (StatusCode::OK, axum::Json(response)).into_response()
}

/// A tool call being assembled from deltas.
#[derive(Debug, Default)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
}

/// Whether this request carries credentials the policy accepts.
///
/// Distinct from [`authorize`], which produces the refusal: some endpoints
/// answer either way and only vary in how much they say.
fn is_authorized(state: &GatewayState, headers: &HeaderMap) -> bool {
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    state.auth_policy().check(presented).is_ok()
}

/// Check the request's credentials, and that they are administrative.
///
/// Returns the refusal to send, or `None` when the request may proceed.
///
/// **Administrative is the default, on purpose.** Every `/api/v1` handler — and
/// every one added later — calls this, so the safe outcome of forgetting to
/// think about scopes is "an inference key cannot reach it". The handful of
/// endpoints an inference key needs opt *down* explicitly, through
/// [`authorize_inference`] or [`admit_request`]; nothing has to opt up. The
/// alternative, a permissive default with an admin check sprinkled on the
/// dangerous handlers, is how a new endpoint that deletes things ships open.
///
/// A same-machine control request (the loopback marker) is admitted with no
/// key, exactly as before scopes: the panel and the CLI on this machine are
/// inside the boundary a key protects. A missing or invalid key is still a
/// 401; a valid key with too little scope is a 403 (`insufficient_scope`), so a
/// client can tell "wrong key" from "right key, wrong kind".
pub(crate) fn authorize(state: &GatewayState, headers: &HeaderMap) -> Option<Response> {
    require_scope(state, headers, KeyScope::Admin)
}

/// Check the request's credentials for an inference-level endpoint.
///
/// For the read-only parts of the public OpenAI surface a client needs before
/// it can chat — `/v1/models` and `/v1/capabilities`. Any valid key passes;
/// the generation endpoints themselves go through [`admit_request`], which
/// additionally meters.
pub(crate) fn authorize_inference(state: &GatewayState, headers: &HeaderMap) -> Option<Response> {
    require_scope(state, headers, KeyScope::Inference)
}

/// The one implementation behind [`authorize`] and [`authorize_inference`].
fn require_scope(
    state: &GatewayState,
    headers: &HeaderMap,
    required: KeyScope,
) -> Option<Response> {
    // The panel is served by this gateway and cannot safely carry the static
    // key. The router marks only same-machine `/api/v1` requests; see the
    // middleware for the spoofing guard.
    if headers.contains_key(LOCAL_CONTROL_HEADER) {
        return None;
    }
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    match state.auth_policy().grant(presented) {
        Err(failure) => Some(unauthorized(failure)),
        Ok(grant) if grant.allows(required) => None,
        Ok(_) => Some(insufficient_scope()),
    }
}

/// Refuse a state-changing control request that a foreign page forged.
///
/// The control surface under `/api/v1` is the panel's own, and on a loopback
/// gateway [`authorize`] is a no-op there — which means any page a browser has
/// open can `fetch` these endpoints. A `text/plain` POST is not preflighted, so
/// nothing but this stops a page on another origin from rewriting the bind list
/// or minting a key while the user is merely looking at it.
///
/// The check is the standard one: a browser attaches an `Origin` to every
/// cross-site state-changing request and a page cannot spoof it, so an `Origin`
/// whose authority is not this gateway's own is a forgery. A request with no
/// `Origin` is not from a browser at all — curl, a harness, the CLI — and is
/// left to [`authorize`], which is the only guard those callers can satisfy.
///
/// The OpenAI surface under `/v1` is deliberately *not* guarded: a remote
/// harness calls it from another origin as a matter of course, and its guard is
/// the API key, not the browser's same-origin rule.
pub(crate) fn forbid_cross_origin(headers: &HeaderMap) -> Option<Response> {
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())?;

    // The request's own notion of where it was sent. `Host` is the authority a
    // same-origin fetch echoes back in `Origin`, so the two agree exactly when
    // the request came from a page this gateway served.
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok());

    if origin_authority(origin) == host {
        return None;
    }

    Some(
        ApiError::new(
            StatusCode::FORBIDDEN,
            ErrorEnvelope::invalid_request(
                "This request came from another origin and was refused. Change                  the gateway's configuration from the machine running it, or                  from the panel it serves.",
                "cross_origin_refused",
            ),
        )
        .into_response(),
    )
}

/// Authorize a generation request and meter it against its key's limit.
///
/// One call rather than an `authorize` followed by a separate meter, so the
/// header is parsed once and the matched key flows straight into the limiter.
/// Returns the refusal to send, or `None` to proceed.
///
/// Only a named key is metered. A loopback anonymous caller (the panel, the
/// desktop shell, a local script) and a static-key caller carry no per-key
/// budget and are never throttled — the limit exists to cap one *remote*
/// consumer, not the machine's own use of its own engine.
pub(crate) fn admit_request(state: &GatewayState, headers: &HeaderMap) -> Option<Response> {
    // The router strips client-supplied markers and marks only loopback
    // control requests. Public `/v1` and remote requests still require auth.
    if headers.contains_key(LOCAL_CONTROL_HEADER) {
        return None;
    }
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());

    // Any valid key may generate: inference is the lowest scope, so there is no
    // scope to refuse here, only a credential to check and a key to meter.
    let grant = match state.auth_policy().grant(presented) {
        Ok(grant) => grant,
        Err(failure) => return Some(unauthorized(failure)),
    };

    let record = grant.key?;
    if record.limit.is_unlimited() {
        return None;
    }

    match state.limiter().admit(&record.id, record.limit) {
        Ok(()) => None,
        Err(throttled) => Some(too_many_requests(throttled)),
    }
}

/// The 403 a valid key without enough scope becomes.
///
/// Distinct from the 401 on purpose. The key *is* valid — retrying with the
/// same one, or prompting the user to re-enter it, will not help — and the
/// message names the fix: an administrative key. `permission_error` is the
/// type OpenAI's own API uses for an authenticated caller that may not do the
/// thing, so OpenAI clients already surface it sensibly.
fn insufficient_scope() -> Response {
    ApiError::new(
        StatusCode::FORBIDDEN,
        ErrorEnvelope {
            error: lightweight_api::error::ErrorBody {
                message: "this API key is inference-only: it can chat, complete and list models, \
                          but model management and other administrative operations need an \
                          administrative key"
                    .to_owned(),
                r#type: "permission_error".to_owned(),
                param: None,
                code: "insufficient_scope".to_owned(),
                hermes: None,
            },
        },
    )
    .into_response()
}

/// The 401 an auth failure becomes, shared by [`authorize`] and
/// [`admit_request`] so the body is identical whichever path rejected.
fn unauthorized(failure: AuthFailure) -> Response {
    let code = match failure {
        AuthFailure::Missing => "missing_api_key",
        AuthFailure::Invalid => "invalid_api_key",
    };
    ApiError::new(
        StatusCode::UNAUTHORIZED,
        ErrorEnvelope {
            error: lightweight_api::error::ErrorBody {
                message: failure.message().to_owned(),
                r#type: "authentication_error".to_owned(),
                param: None,
                code: code.to_owned(),
                hermes: None,
            },
        },
    )
    .into_response()
}

/// The 429 a throttled request becomes, carrying `Retry-After`.
fn too_many_requests(throttled: crate::limits::Throttled) -> Response {
    let which = match throttled.which {
        crate::limits::Ceiling::PerMinute => "per-minute",
        crate::limits::Ceiling::PerDay => "per-day",
    };
    let message = format!(
        "this key has reached its {which} request limit; retry in {} seconds",
        throttled.retry_after
    );
    let mut response = ApiError::new(
        StatusCode::TOO_MANY_REQUESTS,
        ErrorEnvelope::invalid_request(message, "rate_limited"),
    )
    .into_response();
    if let Ok(value) = header::HeaderValue::from_str(&throttled.retry_after.to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

/// The `host:port` an `Origin` header names, or `None` for the opaque `null`.
///
/// `Origin` is a serialized URL (`http://127.0.0.1:11434`); `Host` is a bare
/// authority (`127.0.0.1:11434`). Comparing them means stripping the scheme.
fn origin_authority(origin: &str) -> Option<&str> {
    origin.split_once("://").map(|(_, authority)| authority)
}

impl ApiError {
    fn with_param(mut self, param: &str) -> Self {
        self.envelope = Box::new((*self.envelope).with_param(param));
        self
    }
}

/// A completion id in OpenAI's shape.
///
/// Random rather than sequential: it appears on every chunk and in the client's
/// logs, and two runs of the gateway producing the same ids would make those
/// logs ambiguous.
fn completion_id() -> String {
    let mut bytes = [0_u8; 12];
    if getrandom::fill(&mut bytes).is_err() {
        // Entropy is not available. An id is decoration on a response, so fall
        // back to the clock rather than failing a request over it.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.subsec_nanos())
            .unwrap_or_default();
        bytes[..4].copy_from_slice(&nanos.to_le_bytes());
    }
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("chatcmpl-{hex}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                value.parse().unwrap(),
            );
        }
        map
    }

    #[test]
    fn a_request_without_an_origin_is_left_to_the_auth_layer() {
        // curl, a harness, the CLI: no Origin means not a browser, and the only
        // guard those callers can satisfy is the key.
        assert!(forbid_cross_origin(&headers(&[("host", "127.0.0.1:11434")])).is_none());
        assert!(forbid_cross_origin(&HeaderMap::new()).is_none());
    }

    #[test]
    fn a_same_origin_request_is_allowed() {
        let map = headers(&[
            ("host", "127.0.0.1:11434"),
            ("origin", "http://127.0.0.1:11434"),
        ]);
        assert!(forbid_cross_origin(&map).is_none());
    }

    #[test]
    fn a_foreign_origin_is_refused() {
        let map = headers(&[
            ("host", "127.0.0.1:11434"),
            ("origin", "http://example.test"),
        ]);
        let refusal = forbid_cross_origin(&map).expect("a foreign origin is refused");
        assert_eq!(refusal.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn an_opaque_origin_is_refused() {
        // A sandboxed iframe or a file:// page sends `Origin: null`, which names
        // no authority and so cannot be this gateway's own.
        let map = headers(&[("host", "127.0.0.1:11434"), ("origin", "null")]);
        assert!(forbid_cross_origin(&map).is_some());
    }

    #[test]
    fn an_oversized_max_tokens_is_clamped_rather_than_refused() {
        // The client's default is 65536. Refusing it would break every request
        // it makes; clamping gives it the largest answer that fits.
        assert_eq!(clamp_max_tokens(Some(65_536), 8192, 1000), 7191);
        assert_eq!(clamp_max_tokens(None, 8192, 1000), 7191);
        assert_eq!(clamp_max_tokens(Some(100), 8192, 1000), 100);
    }

    #[test]
    fn the_clamp_never_reaches_zero() {
        // A budget of zero produces an empty completion, which is exactly the
        // empty stream the client retries blindly.
        assert_eq!(clamp_max_tokens(Some(0), 4096, 10), 1);
        assert_eq!(clamp_max_tokens(Some(500), 4096, 4095), 1);
        assert_eq!(clamp_max_tokens(None, 4096, 5000), 1);
    }

    /// Every failure spec section 27 enumerates, with the status it must carry.
    ///
    /// The table is written out rather than derived so that a variant whose
    /// class changes fails here, in a diff a reviewer reads, instead of
    /// silently turning a 400 a client can act on into a 500 it cannot.
    fn section_27_taxonomy() -> Vec<(BackendError, StatusCode, &'static str)> {
        vec![
            // Runtime acquisition: our problem, not the caller's, except when
            // the machine is out of room.
            (
                BackendError::UnsupportedPlatform {
                    os: "plan9",
                    arch: "x86_64",
                },
                StatusCode::INTERNAL_SERVER_ERROR,
                "unsupported_platform",
            ),
            (
                BackendError::RuntimeDownloadFailed {
                    reason: "offline".into(),
                },
                StatusCode::INTERNAL_SERVER_ERROR,
                "runtime_download_failed",
            ),
            (
                BackendError::RuntimeCorrupt {
                    expected: "a".into(),
                    actual: "b".into(),
                },
                StatusCode::INTERNAL_SERVER_ERROR,
                "runtime_corrupt",
            ),
            (
                BackendError::RuntimeMissing { path: "/x".into() },
                StatusCode::INTERNAL_SERVER_ERROR,
                "runtime_missing",
            ),
            (
                BackendError::LowDisk {
                    needed: 100,
                    available: 1,
                },
                StatusCode::INSUFFICIENT_STORAGE,
                "low_disk",
            ),
            // Model admission: things the caller chose, so 400 or 404.
            (
                BackendError::ModelNotFound {
                    path: "/x.gguf".into(),
                },
                StatusCode::NOT_FOUND,
                "model_not_found",
            ),
            (
                BackendError::UnsupportedArchitecture {
                    found: "xyz".into(),
                    supported: vec!["llama".into()],
                },
                StatusCode::BAD_REQUEST,
                "unsupported_architecture",
            ),
            (
                BackendError::InvalidContextLength {
                    requested: 99_999,
                    max: 8192,
                },
                StatusCode::BAD_REQUEST,
                "invalid_context_length",
            ),
            (
                BackendError::ContextOverflow {
                    prompt_tokens: 41_022,
                    n_ctx: 32_768,
                },
                StatusCode::BAD_REQUEST,
                "context_length_exceeded",
            ),
            (
                BackendError::UnsupportedKvCacheType {
                    requested: "q6_K".into(),
                    supported: vec!["f16".into()],
                },
                StatusCode::BAD_REQUEST,
                "unsupported_kv_cache_type",
            ),
            (
                BackendError::InsufficientMemory {
                    model: "m".into(),
                    required: "8 GiB".into(),
                    available: "2 GiB".into(),
                },
                StatusCode::INSUFFICIENT_STORAGE,
                "insufficient_memory",
            ),
            // Process lifecycle: the engine is not able to serve right now.
            (
                BackendError::StartTimeout { seconds: 300 },
                StatusCode::SERVICE_UNAVAILABLE,
                "engine_start_timeout",
            ),
            (
                BackendError::EngineCrashed {
                    detail: "signal 11".into(),
                    exit_code: None,
                    signal: Some(11),
                    tail: vec![],
                },
                StatusCode::SERVICE_UNAVAILABLE,
                "engine_crashed",
            ),
            (
                BackendError::EngineOom { tail: vec![] },
                StatusCode::INSUFFICIENT_STORAGE,
                "engine_out_of_memory",
            ),
            (
                BackendError::UnsupportedCpuInstruction {
                    detected: "SSE4.2".into(),
                },
                StatusCode::INTERNAL_SERVER_ERROR,
                "unsupported_cpu_instruction",
            ),
            (
                BackendError::EngineUnavailable,
                StatusCode::SERVICE_UNAVAILABLE,
                "engine_unavailable",
            ),
            (
                BackendError::GenerationFailed {
                    detail: "slot lost".into(),
                },
                StatusCode::INTERNAL_SERVER_ERROR,
                "generation_failed",
            ),
            (
                BackendError::NoModelLoaded,
                StatusCode::SERVICE_UNAVAILABLE,
                "no_model_loaded",
            ),
            (
                BackendError::Cancelled,
                StatusCode::from_u16(499).unwrap_or(StatusCode::BAD_REQUEST),
                "cancelled",
            ),
            (
                BackendError::io("reading", std::io::Error::other("boom")),
                StatusCode::INTERNAL_SERVER_ERROR,
                "io_error",
            ),
        ]
    }

    #[test]
    fn every_section_27_failure_becomes_the_right_status_and_body() {
        // The gateway's half of the promise. `lightweight_api` proves the body is
        // well formed; this proves the status a client branches on before it
        // ever reads the body, and that the two agree.
        for (err, expected_status, expected_code) in section_27_taxonomy() {
            let api_error = ApiError::from_backend(&err);
            assert_eq!(
                api_error.status, expected_status,
                "{expected_code} carried the wrong status"
            );

            let json = serde_json::to_value(&*api_error.envelope).expect("serialize");
            assert_eq!(json["error"]["code"], expected_code);
            assert!(
                json["error"]["message"]
                    .as_str()
                    .is_some_and(|message| !message.is_empty()),
                "{expected_code} has an empty message"
            );
            assert!(
                json["error"]["type"]
                    .as_str()
                    .is_some_and(|kind| kind.ends_with("error")),
                "{expected_code} has a non-OpenAI type: {json}"
            );
            // The status the error itself claims and the one the response
            // carries must never diverge - a client reading one and logging the
            // other would be told two different things about one failure.
            assert_eq!(u16::from(api_error.status), err.http_status());
        }
    }

    #[test]
    fn the_taxonomy_covers_every_variant_the_backend_can_produce() {
        // A guard on the table above: a new `BackendError` variant that nobody
        // adds here would otherwise be untested, and would reach a client with
        // whatever status its class happened to default to.
        let covered: std::collections::BTreeSet<&str> = section_27_taxonomy()
            .iter()
            .map(|(err, _, _)| err.code())
            .collect();
        assert_eq!(
            covered.len(),
            section_27_taxonomy().len(),
            "two entries share a code, so one of them is not being checked"
        );
        // Every code the api crate's own error-path gate exercises must appear
        // here too; the two lists are the same taxonomy seen from either side.
        for code in [
            "unsupported_platform",
            "runtime_download_failed",
            "runtime_corrupt",
            "runtime_missing",
            "low_disk",
            "model_not_found",
            "unsupported_architecture",
            "invalid_context_length",
            "context_length_exceeded",
            "unsupported_kv_cache_type",
            "insufficient_memory",
            "engine_start_timeout",
            "engine_crashed",
            "engine_out_of_memory",
            "unsupported_cpu_instruction",
            "engine_unavailable",
            "generation_failed",
            "no_model_loaded",
            "cancelled",
            "io_error",
        ] {
            assert!(covered.contains(code), "{code} is not in the status table");
        }
    }

    #[test]
    fn a_request_level_refusal_names_its_field_and_code() {
        // Each variant of `RequestError` must arrive as a 400 that says which
        // field to look at; a 400 with no `param` sends the client guessing.
        for err in [
            RequestError::NoMessages,
            RequestError::ToolWithoutName { index: 2 },
            RequestError::UnknownToolChoice {
                value: "banana".into(),
            },
            RequestError::ToolChoiceNotDeclared {
                name: "missing".into(),
            },
            RequestError::ToolChoiceWithoutTools,
        ] {
            let api_error = bad_request(err.clone());
            assert_eq!(api_error.status, StatusCode::BAD_REQUEST);
            let json = serde_json::to_value(&*api_error.envelope).expect("serialize");
            assert_eq!(json["error"]["param"], err.param());
            assert_eq!(json["error"]["code"], err.code());
            assert_eq!(json["error"]["type"], "invalid_request_error");
            assert!(
                json["error"]["message"]
                    .as_str()
                    .is_some_and(|message| !message.is_empty())
            );
        }
    }

    #[test]
    fn completion_ids_look_like_openai_ids_and_do_not_repeat() {
        let id = completion_id();
        assert!(id.starts_with("chatcmpl-"), "{id}");
        assert_ne!(id, completion_id());
    }
}
