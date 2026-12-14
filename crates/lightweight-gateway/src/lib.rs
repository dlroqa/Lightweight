//! The HTTP surface.
//!
//! One public endpoint, bound to loopback by default (spec sections 13 and
//! 23). Everything below it — the engine, its port, its private key — is an
//! implementation detail that no client can reach.
//!
//! The gateway owns what the engine must not: the model catalog, the context
//! policy, admission, auth, and the wire contract. In particular it **re-emits
//! its own chunks** rather than forwarding the engine's bytes, so an upstream
//! JSON change breaks a test in [`lightweight_api`] instead of breaking a client
//! mid-conversation.

#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod auth;
pub mod benchmark;
pub mod catalog;
pub mod completions;
pub mod control;
pub mod jobs;
pub mod limits;
pub mod logs;
pub mod manager;
pub mod metrics;
pub mod request_id;
pub mod routes;
pub mod scheduler;
pub mod state;
pub mod storage;
pub mod store_api;
pub mod stream;
pub mod system;
pub mod web;

pub use auth::AuthPolicy;
pub use catalog::{Catalog, ResidentModel};
pub use state::{GatewayConfig, GatewayState};

use std::sync::Arc;

use axum::Router;
use axum::extract::ConnectInfo;
use axum::http::{HeaderName, HeaderValue};
use axum::routing::{get, post};

/// The service `axum::serve` is handed, with the peer address attached.
///
/// Separate from [`app`] rather than folded into it because the router is
/// merged into and layered on before it is served - the mock gateway adds its
/// own test routes to it - and because this is the one line that decides
/// whether the scheduler can tell two clients apart. A server built without it
/// still works and still serves: every request then arrives with the same
/// scheduling key, and the queue is ordered exactly as it was before there were
/// clients in it. That degradation is silent, which is why the incantation
/// lives here instead of being retyped at every call site.
pub fn service(
    app: Router,
) -> axum::extract::connect_info::IntoMakeServiceWithConnectInfo<Router, std::net::SocketAddr> {
    app.into_make_service_with_connect_info::<std::net::SocketAddr>()
}

/// Build the router.
///
/// The OpenAI surface lives under `/v1`; `/health`, `/props`, `/version` and
/// `/metrics` are unprefixed because that is where clients and scrapers probe
/// for them. Our own UI control API lives under `/api/v1` and is deliberately
/// never mixed in with the OpenAI routes — a client enumerating `/v1` must find
/// only what OpenAI defines there.
/// The port the gateway binds when nothing says otherwise.
///
/// 11434 rather than a bespoke number so the desktop shell, the dev proxy and
/// the CLI all agree, and so a client that assumes the common local-LLM port
/// finds the gateway where it expects to. The collision with that ecosystem is
/// the reason the desktop supervisor probes `/health` before attaching to a
/// port it did not open.
pub const DEFAULT_PORT: u16 = 11434;

/// Whether this gateway trusts a fronting proxy's forwarded client IP.
///
/// Inserted as a request extension by [`app`] and read by the [`PeerKey`]
/// extractor. A newtype rather than a bare `bool` so it cannot be confused with
/// any other boolean an extractor might reach for, and `Copy` so the layer can
/// hand each request its own.
///
/// [`PeerKey`]: crate::scheduler::PeerKey
#[derive(Clone, Copy)]
pub struct TrustForwarded(pub bool);

/// Whether any request may be treated as coming from this machine.
///
/// Inserted beside [`TrustForwarded`] by [`app`]; `false` only for a gateway
/// started with `--no-local-trust`. A router assembled without it (a test's
/// `oneshot`) keeps local trust on, as before the setting existed.
#[derive(Clone, Copy)]
pub struct LocalTrust(pub bool);

/// What the outermost middleware needs to decide who a request is from.
#[derive(Clone)]
struct PeerGuard {
    rules: scheduler::PeerRules,
    state: Arc<GatewayState>,
}

pub fn app(state: Arc<GatewayState>) -> Router {
    // Read before `state` is moved into `with_state`: the extractor learns
    // whether to honour `CF-Connecting-IP` from this, and only a gateway started
    // behind a trusted proxy sets it.
    let trust_forwarded = TrustForwarded(state.config.trust_forwarded);
    let local_trust = LocalTrust(!state.config.no_local_trust);
    let guard = PeerGuard {
        rules: scheduler::PeerRules {
            trust_forwarded: trust_forwarded.0,
            local_trust: local_trust.0,
        },
        state: Arc::clone(&state),
    };
    Router::new()
        .route("/health", get(routes::health))
        .route("/metrics", get(routes::metrics))
        .route("/api/v1/metrics", get(routes::metrics_json))
        .route("/props", get(routes::props))
        .route("/version", get(routes::version))
        .route("/v1/capabilities", get(routes::capabilities))
        .route("/v1/models", get(routes::models))
        .route("/v1/chat/completions", post(routes::chat_completions))
        .route("/v1/completions", post(routes::completions))
        // Our own control surface. Everything the desktop shell drives lives
        // here, and nothing here is visible to a client walking `/v1`.
        .route("/api/v1/chat/completions", post(routes::chat_completions))
        .route("/api/v1/models", get(control::models))
        .route("/api/v1/models/import", post(control::import))
        .route("/api/v1/models/download", post(control::download))
        .route("/api/v1/models/unload", post(control::unload))
        .route("/api/v1/models/{id}/load", post(control::load))
        .route(
            "/api/v1/models/{id}",
            get(control::model_detail)
                .patch(control::update)
                .delete(control::remove),
        )
        .route("/api/v1/catalog", get(control::pinned))
        .route(
            "/api/v1/benchmarks",
            get(control::benchmarks).post(control::run_benchmark),
        )
        .route("/api/v1/benchmarks/{id}", get(control::benchmark))
        .route("/api/v1/jobs", get(control::jobs))
        .route("/api/v1/jobs/{id}", get(control::job))
        .route("/api/v1/jobs/{id}/events", get(control::job_events))
        .route("/api/v1/jobs/{id}/cancel", post(control::cancel_job))
        .route("/api/v1/system", get(system::system))
        .route("/api/v1/gateway", get(control::gateway))
        .route("/api/v1/events", get(control::events))
        .route("/api/v1/requests", get(control::requests))
        .route("/api/v1/logs", get(logs::logs))
        .route(
            "/api/v1/conversations",
            get(store_api::list).post(store_api::create),
        )
        .route(
            "/api/v1/conversations/{id}",
            get(store_api::get)
                .put(store_api::save)
                .delete(store_api::delete),
        )
        .route(
            "/api/v1/settings",
            get(store_api::settings).put(store_api::save_settings),
        )
        .route(
            "/api/v1/gateway/config",
            get(store_api::get_config).put(store_api::save_config),
        )
        .route(
            "/api/v1/gateway/storage",
            get(store_api::get_storage).put(store_api::save_storage),
        )
        .route(
            "/api/v1/gateway/keys",
            get(store_api::list_keys).post(store_api::create_key),
        )
        .route(
            "/api/v1/gateway/keys/{id}",
            axum::routing::delete(store_api::revoke_key),
        )
        .route(
            "/api/v1/gateway/keys/{id}/limit",
            axum::routing::put(store_api::set_key_limit),
        )
        .route(
            "/api/v1/gateway/keys/{id}/scope",
            axum::routing::put(store_api::set_key_scope),
        )
        // Last, so that every route above is matched first: the panel's files
        // can never shadow an endpoint, only fill in what no endpoint claimed.
        .fallback(web::serve)
        // Wrapped around every route rather than written into each handler:
        // there are a dozen of them, and a gauge that a new endpoint can forget
        // to join is a gauge that quietly stops being true.
        .layer(axum::middleware::from_fn(guard_control_writes))
        .layer(axum::middleware::from_fn_with_state(
            Arc::clone(&state),
            count_in_flight,
        ))
        // Carried on every request so the `PeerKey` extractor knows whether a
        // `CF-Connecting-IP` header may be trusted. Off unless the gateway was
        // started behind a trusted proxy.
        .layer(axum::Extension(trust_forwarded))
        .layer(axum::Extension(local_trust))
        .with_state(state)
        // This has to be the outermost layer. It removes a marker supplied by
        // a client before adding one only for an actual loopback peer, so a
        // remote caller cannot turn an unauthenticated request into panel
        // access by copying the header name. It is handed the proxy trust as
        // its own state because the `Extension` above sits *inside* it and is
        // not on the request yet when this runs.
        .layer(axum::middleware::from_fn_with_state(
            guard,
            mark_loopback_control,
        ))
}

/// Whether a request is bound for the panel's own control API under `/api/v1`.
///
/// The whole of `/api/v1` is the panel's surface, and none of it can carry the
/// key: the panel is served by this gateway, so putting the static key in the
/// bundle or an API response would disclose it to every page that can load the
/// panel, and its `EventSource` streams (`/api/v1/events`) cannot set an
/// `Authorization` header at all. So a configured key must not lock the panel
/// out of its own status and management surface. Every `/api/v1` route is
/// admitted for a same-machine peer; a remote caller never receives the
/// loopback marker (see [`mark_loopback_control`]) and so still needs the key.
/// State-changing routes carry the additional cross-origin guard in
/// [`guard_control_writes`], which a key could not replace anyway.
fn is_panel_management_path(path: &str) -> bool {
    path.starts_with("/api/v1/")
}

///
/// The browser cannot safely know a configured gateway key: putting it in the
/// panel bundle, local storage, or an API response would disclose it to every
/// page that can load the panel. A process on the gateway's loopback interface
/// is already inside the machine boundary, so it may use the control API
/// without a bearer token. Remote requests remain subject to normal auth.
///
/// Behind a trusted proxy (`--behind-proxy`) a loopback socket is no longer
/// proof of a local caller: the tunnel's connector runs on this machine, so
/// every request it relays arrives from `127.0.0.1`. The decision is therefore
/// the same one the machine-only controls make, [`PeerKey::from_request`], so
/// the two can never disagree about who "this machine" is: a request carrying
/// `CF-Connecting-IP` (once, twice, valid or not) or any other header a proxy
/// adds ([`scheduler::RELAY_HEADERS`]) is relayed, never marked, and the key the
/// gateway was started with applies to it. A process on this machine that talks
/// to the gateway directly sends none of those and keeps its key-free access to
/// the panel's surface; a local client that adds one only gives up its own
/// exemption. The proxy must set (or overwrite) `CF-Connecting-IP` on every
/// request it relays, as Cloudflare's edge does (it refuses a request whose
/// client sent its own copy): a proxy that adds no header at all
/// cannot be told from a local process, and is not supported. Without trust the
/// headers are not consulted, as before, though seeing them is logged once.
///
/// [`PeerKey::from_request`]: scheduler::PeerKey::from_request
async fn mark_loopback_control(
    axum::extract::State(guard): axum::extract::State<PeerGuard>,
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let is_panel_management = is_panel_management_path(request.uri().path());
    let socket = request
        .extensions()
        .get::<ConnectInfo<std::net::SocketAddr>>()
        .map(|ConnectInfo(peer)| *peer);
    let is_local =
        scheduler::PeerKey::from_request_with(socket, request.headers(), guard.rules).is_local();

    // A gateway with no key at all serves only this machine, by design: its
    // whole defence is that nothing else can reach it. A loopback request
    // that is not provably this machine — relayed by a proxy or tunnel, or
    // addressed to a foreign host name — is exactly what that design cannot
    // admit, so it is refused outright rather than served with the open
    // policy. A remote socket never reaches a keyless gateway (an exposed bind
    // refuses to start without a key), so only the loopback case is judged.
    let loopback_socket = socket.is_some_and(|peer| peer.ip().to_canonical().is_loopback());
    if loopback_socket && !is_local && !guard.state.auth_policy().is_enabled() {
        return refuse_unprovable_local(request.headers());
    }
    if !guard.rules.trust_forwarded && loopback_socket && scheduler::is_relayed(request.headers()) {
        warn_unconfigured_proxy();
    }

    let headers = request.headers_mut();
    headers.remove(routes::LOCAL_CONTROL_HEADER);
    if is_panel_management && is_local {
        headers.insert(
            HeaderName::from_static(routes::LOCAL_CONTROL_HEADER),
            HeaderValue::from_static("1"),
        );
    }

    next.run(request).await
}

/// The refusal a keyless gateway gives a loopback request it cannot prove came
/// from this machine.
///
/// Two codes, because the two have different fixes. `proxy_requires_key`: the
/// request carries a header a relaying proxy adds, and the fix is a key and
/// `--behind-proxy` (or, for a local program behind a local HTTP proxy,
/// excluding the gateway from that proxy). `host_not_allowed`: the request was
/// addressed to a foreign name, the shape of DNS rebinding, and the fix is to
/// use `localhost` or `127.0.0.1`. The header's *name* is said; no value is.
fn refuse_unprovable_local(headers: &axum::http::HeaderMap) -> axum::response::Response {
    let relayed_by = scheduler::RELAY_HEADERS
        .iter()
        .find(|name| headers.contains_key(**name));
    let (message, code) = if let Some(name) = relayed_by {
        warn_once_relayed_without_key();
        (
            format!(
                "This gateway has no API key, so it serves only programs on this machine that \
                 connect to it directly. This request was relayed by a proxy or tunnel (it \
                 carries a {name} header) and was refused. To publish the gateway through a \
                 tunnel or reverse proxy, create an API key (hermes key create) and restart it \
                 with --behind-proxy. If a program on this machine reached it through a local \
                 HTTP proxy, exclude the gateway from that proxy (for example \
                 NO_PROXY=localhost,127.0.0.1)."
            ),
            "proxy_requires_key",
        )
    } else {
        warn_once_foreign_host();
        (
            "This gateway has no API key, so it answers only requests addressed to localhost, \
             127.0.0.1, [::1] or this machine's single-label name. This request was addressed \
             to another host name — how a web page uses DNS rebinding to reach a local \
             server — and was refused. Open the gateway at http://127.0.0.1:<port>/ instead."
                .to_owned(),
            "host_not_allowed",
        )
    };
    routes::forbidden(message, code)
}

fn warn_once_relayed_without_key() {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        tracing::warn!(
            target: lightweight_observability::targets::API,
            "refused a request relayed by a proxy or tunnel: this gateway has no API key, so it \
             serves only this machine. To publish it, create a key (hermes key create) and \
             restart with --behind-proxy (or HERMES_BEHIND_PROXY=1). Further refusals are not \
             logged"
        );
    }
}

fn warn_once_foreign_host() {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        tracing::warn!(
            target: lightweight_observability::targets::API,
            "refused a loopback request addressed to a foreign host name (possible DNS \
             rebinding from a web page): a gateway without an API key answers only localhost, \
             127.0.0.1, [::1] and single-label names. Further refusals are not logged"
        );
    }
}

/// Say, once per process, that a loopback request arrived through a proxy the
/// gateway was not told about.
///
/// Such a request is never treated as this machine (see
/// [`scheduler::PeerKey::from_request_with`]): it needs a key like any remote
/// caller, and the machine-only controls refuse it. That is the safe outcome,
/// but the operator should still declare the proxy, so that the scheduler keys
/// each client by its own address rather than lumping them all together.
fn warn_unconfigured_proxy() {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        tracing::warn!(
            target: lightweight_observability::targets::API,
            "a loopback request carried proxy headers (such as CF-Connecting-IP or \
             X-Forwarded-For), but this gateway was not started with --behind-proxy. Such \
             requests are treated as coming from another machine: they need an API key, and \
             the machine-only controls refuse them. If a tunnel or reverse proxy publishes \
             this gateway, restart it with --behind-proxy (or HERMES_BEHIND_PROXY=1)"
        );
    }
}

/// Count a request as in flight until its response body has been delivered.
///
/// The guard is moved into the body rather than dropped when the handler
/// returns, and that is the whole point. A handler here returns as soon as the
/// response *head* is ready; on a streamed completion the body then runs for
/// as long as the generation does. A gauge that stopped counting at the head
/// would read zero throughout the two minutes this gateway is busiest, which
/// is precisely when someone is looking at it.
async fn count_in_flight(
    axum::extract::State(state): axum::extract::State<Arc<GatewayState>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use futures_util::StreamExt;

    // Watching must not change what is watched. The panel polls the status
    // surface every second and holds `/api/v1/events` open for as long as it is
    // running, so counting those would pin this gauge at one on a gateway doing
    // nothing and add one to every reading of it - including the reading being
    // taken by the request doing the asking.
    if is_monitoring(request.uri().path()) {
        return next.run(request).await;
    }

    let guard = state.metrics().enter_request();
    let (parts, body) = next.run(request).await.into_parts();

    // The guard rides along in the stream's state, so it is dropped when the
    // body ends *or* when the client goes away and hyper drops it - the same
    // mechanism `RequestGuard` already relies on for cancellation.
    let counted = futures_util::stream::unfold(
        (body.into_data_stream(), guard),
        |(mut stream, guard)| async move { Some((stream.next().await?, (stream, guard))) },
    );
    axum::response::Response::from_parts(parts, axum::body::Body::from_stream(counted))
}

/// Refuse a state-changing request to the control surface that a foreign page
/// forged. See [`routes::forbid_cross_origin`] for why this is separate from
/// authentication and why it cannot be.
///
/// Scoped to `/api/v1` and to the methods that change state: a `GET` is safe to
/// serve to anyone the auth layer admits, and the OpenAI surface under `/v1` is
/// the API's front door, guarded by its key rather than by the browser's
/// same-origin rule. Written as a layer, not a line in each handler, for the
/// same reason `count_in_flight` is: a guard a new endpoint can forget to join
/// is a guard that quietly stops being true.
async fn guard_control_writes(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::http::Method;

    let method = request.method();
    let is_write = matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    );
    let is_control = request.uri().path().starts_with("/api/v1/");

    if is_write
        && is_control
        && let Some(refusal) = routes::forbid_cross_origin(request.headers())
    {
        return refusal;
    }

    next.run(request).await
}

/// Whether a path is the gateway describing itself rather than doing work.
///
/// Listed explicitly rather than matched by prefix: `/api/v1/models/{id}/load`
/// shares a prefix with `/api/v1/models` and is a multi-second engine restart,
/// which is exactly the kind of work this gauge exists to show.
fn is_monitoring(path: &str) -> bool {
    matches!(
        path,
        "/health"
            | "/version"
            | "/props"
            | "/metrics"
            | "/api/v1/metrics"
            | "/api/v1/system"
            | "/api/v1/gateway"
            | "/api/v1/requests"
            | "/api/v1/logs"
            | "/api/v1/events"
    )
}
