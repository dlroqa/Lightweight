//! What each kind of key may reach, on every route, from every origin.
//!
//! Before key scopes, any valid key could do anything the key-protected
//! surface offers: a key handed to a chat app could download gigabytes onto
//! the machine, unload the model every other caller was using, or delete a
//! model file from disk. Scopes split that in two — `inference` (chat,
//! completions, listing models) and `admin` (everything else a key can
//! reach) — and this suite is the proof that the split holds.
//!
//! It is written as a table on purpose. Every route the gateway declares is
//! listed below with its classification, and
//! [`every_declared_route_is_classified`] reads the router's own source and
//! fails if a route exists that the table does not name. A route added later
//! therefore cannot ship unclassified: whoever adds it has to decide, here,
//! what it is — and the default the code enforces for anything under
//! `/api/v1` is administrative, so forgetting is the safe mistake.
//!
//! Each request is sent over a real socket through the real router, from a
//! peer address chosen per listener exactly as `proxy_auth.rs` does it, so a
//! same-machine request, a request from another machine and a request relayed
//! by a tunnel are told apart the way they are in production.
//!
//! Addresses are RFC 5737 documentation addresses.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use axum::serve::ListenerExt;
use lightweight_backend_mock::MockBackend;
use lightweight_catalog::CatalogStore;
use lightweight_catalog::install::Installer;
use lightweight_gateway::manager::{ModelManager, RuntimeDefaults};
use lightweight_gateway::{AuthPolicy, GatewayConfig, GatewayState};
use lightweight_gguf::fixture::{GgufBuilder, TempDir};
use lightweight_store::{ApiKeyStore, KeyScope, RateLimit};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The operator's out-of-band key (`--api-key`).
const STATIC_KEY: &str = "key-scopes-static-secret";
/// A well-formed key that no store has ever minted.
const NEVER_ISSUED: &str = "sk-lw-000000000000000000000000000000000000000000000000";
/// The client address a tunnel reports for a remote caller.
const TUNNELLED_CLIENT: &str = "203.0.113.7";
/// A caller reaching the gateway directly from another machine.
const REMOTE_PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10));
/// The marker the router adds for a same-machine control request.
const LOCAL_CONTROL_HEADER: &str = "x-lightweight-local-control";

fn ensure_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

// --- The classification table -----------------------------------------------

/// What a route requires.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    /// No key at all: health and discovery probes. What they *say* may narrow
    /// without a key, but they never refuse.
    Public,
    /// Any valid key, inference included.
    Inference,
    /// An administrative key (admin, legacy or static), or a same-machine
    /// request to `/api/v1`.
    Admin,
    /// An administrative key **and** a request from this machine. Remote, even
    /// an administrative key is refused (`local_only`).
    LocalOnlyAdmin,
}

/// One method on one declared route.
struct Route {
    method: &'static str,
    /// The path exactly as `app()` declares it.
    template: &'static str,
    /// A concrete path to send. Ids name nothing that exists, so an admitted
    /// request is answered by the handler's own "not found" rather than
    /// changing anything.
    path: &'static str,
    /// A body, for the methods that take one. Chosen to fail the handler's own
    /// validation once admitted, so the matrix never starts a download, a load
    /// or a benchmark.
    body: Option<&'static str>,
    class: Class,
}

const fn route(
    method: &'static str,
    template: &'static str,
    path: &'static str,
    body: Option<&'static str>,
    class: Class,
) -> Route {
    Route {
        method,
        template,
        path,
        body,
        class,
    }
}

/// Not a JSON object, so every handler that parses a body refuses it.
const NOT_AN_OBJECT: Option<&str> = Some("\"not an object\"");
/// Generation bodies are refused by the handler's own parser once admitted:
/// whether a request is *admitted* is the question, not whether it generates.
const CHAT: Option<&str> = NOT_AN_OBJECT;
const COMPLETION: Option<&str> = NOT_AN_OBJECT;

/// Every route `app()` declares, with what it requires. The single source of
/// truth for `docs/KEY_SCOPES.md`'s table.
const ROUTES: &[Route] = &[
    // Probes and discovery.
    route("GET", "/health", "/health", None, Class::Public),
    route("GET", "/props", "/props", None, Class::Public),
    route("GET", "/version", "/version", None, Class::Public),
    // The OpenAI surface an inference key exists for.
    route("GET", "/v1/models", "/v1/models", None, Class::Inference),
    route(
        "GET",
        "/v1/capabilities",
        "/v1/capabilities",
        None,
        Class::Inference,
    ),
    route(
        "POST",
        "/v1/chat/completions",
        "/v1/chat/completions",
        CHAT,
        Class::Inference,
    ),
    route(
        "POST",
        "/v1/completions",
        "/v1/completions",
        COMPLETION,
        Class::Inference,
    ),
    route(
        "POST",
        "/api/v1/chat/completions",
        "/api/v1/chat/completions",
        CHAT,
        Class::Inference,
    ),
    // Metrics: the whole machine's traffic, an operator's view.
    route("GET", "/metrics", "/metrics", None, Class::Admin),
    route(
        "GET",
        "/api/v1/metrics",
        "/api/v1/metrics",
        None,
        Class::Admin,
    ),
    // Model management.
    route(
        "GET",
        "/api/v1/models",
        "/api/v1/models",
        None,
        Class::Admin,
    ),
    route(
        "POST",
        "/api/v1/models/import",
        "/api/v1/models/import",
        NOT_AN_OBJECT,
        Class::Admin,
    ),
    route(
        "POST",
        "/api/v1/models/download",
        "/api/v1/models/download",
        Some("{}"),
        Class::Admin,
    ),
    route(
        "POST",
        "/api/v1/models/unload",
        "/api/v1/models/unload",
        None,
        Class::Admin,
    ),
    route(
        "POST",
        "/api/v1/models/{id}/load",
        "/api/v1/models/no-such-model/load",
        None,
        Class::Admin,
    ),
    route(
        "GET",
        "/api/v1/models/{id}",
        "/api/v1/models/no-such-model",
        None,
        Class::Admin,
    ),
    route(
        "PATCH",
        "/api/v1/models/{id}",
        "/api/v1/models/no-such-model",
        NOT_AN_OBJECT,
        Class::Admin,
    ),
    route(
        "DELETE",
        "/api/v1/models/{id}",
        "/api/v1/models/no-such-model?delete_file=true",
        None,
        Class::Admin,
    ),
    route(
        "GET",
        "/api/v1/catalog",
        "/api/v1/catalog",
        None,
        Class::Admin,
    ),
    route(
        "GET",
        "/api/v1/benchmarks",
        "/api/v1/benchmarks",
        None,
        Class::Admin,
    ),
    route(
        "POST",
        "/api/v1/benchmarks",
        "/api/v1/benchmarks",
        NOT_AN_OBJECT,
        Class::Admin,
    ),
    route(
        "GET",
        "/api/v1/benchmarks/{id}",
        "/api/v1/benchmarks/no-such-benchmark",
        None,
        Class::Admin,
    ),
    // Jobs and the gateway's own state.
    route("GET", "/api/v1/jobs", "/api/v1/jobs", None, Class::Admin),
    route(
        "GET",
        "/api/v1/jobs/{id}",
        "/api/v1/jobs/999999",
        None,
        Class::Admin,
    ),
    route(
        "GET",
        "/api/v1/jobs/{id}/events",
        "/api/v1/jobs/999999/events",
        None,
        Class::Admin,
    ),
    route(
        "POST",
        "/api/v1/jobs/{id}/cancel",
        "/api/v1/jobs/999999/cancel",
        None,
        Class::Admin,
    ),
    route(
        "GET",
        "/api/v1/system",
        "/api/v1/system",
        None,
        Class::Admin,
    ),
    route(
        "GET",
        "/api/v1/gateway",
        "/api/v1/gateway",
        None,
        Class::Admin,
    ),
    route(
        "GET",
        "/api/v1/events",
        "/api/v1/events",
        None,
        Class::Admin,
    ),
    route(
        "GET",
        "/api/v1/requests",
        "/api/v1/requests",
        None,
        Class::Admin,
    ),
    route("GET", "/api/v1/logs", "/api/v1/logs", None, Class::Admin),
    // The panel's stored data.
    route(
        "GET",
        "/api/v1/conversations",
        "/api/v1/conversations",
        None,
        Class::Admin,
    ),
    route(
        "POST",
        "/api/v1/conversations",
        "/api/v1/conversations",
        None,
        Class::Admin,
    ),
    route(
        "GET",
        "/api/v1/conversations/{id}",
        "/api/v1/conversations/no-such-conversation",
        None,
        Class::Admin,
    ),
    route(
        "PUT",
        "/api/v1/conversations/{id}",
        "/api/v1/conversations/no-such-conversation",
        NOT_AN_OBJECT,
        Class::Admin,
    ),
    route(
        "DELETE",
        "/api/v1/conversations/{id}",
        "/api/v1/conversations/no-such-conversation",
        None,
        Class::Admin,
    ),
    route(
        "GET",
        "/api/v1/settings",
        "/api/v1/settings",
        None,
        Class::Admin,
    ),
    route(
        "PUT",
        "/api/v1/settings",
        "/api/v1/settings",
        NOT_AN_OBJECT,
        Class::Admin,
    ),
    // Gateway configuration: readable with an admin key, changed only here.
    route(
        "GET",
        "/api/v1/gateway/config",
        "/api/v1/gateway/config",
        None,
        Class::Admin,
    ),
    route(
        "PUT",
        "/api/v1/gateway/config",
        "/api/v1/gateway/config",
        NOT_AN_OBJECT,
        Class::LocalOnlyAdmin,
    ),
    route(
        "GET",
        "/api/v1/gateway/storage",
        "/api/v1/gateway/storage",
        None,
        Class::Admin,
    ),
    route(
        "PUT",
        "/api/v1/gateway/storage",
        "/api/v1/gateway/storage",
        NOT_AN_OBJECT,
        Class::LocalOnlyAdmin,
    ),
    route(
        "GET",
        "/api/v1/gateway/keys",
        "/api/v1/gateway/keys",
        None,
        Class::Admin,
    ),
    route(
        "POST",
        "/api/v1/gateway/keys",
        "/api/v1/gateway/keys",
        NOT_AN_OBJECT,
        Class::LocalOnlyAdmin,
    ),
    route(
        "DELETE",
        "/api/v1/gateway/keys/{id}",
        "/api/v1/gateway/keys/no-such-key",
        None,
        Class::LocalOnlyAdmin,
    ),
    route(
        "PUT",
        "/api/v1/gateway/keys/{id}/limit",
        "/api/v1/gateway/keys/no-such-key/limit",
        NOT_AN_OBJECT,
        Class::LocalOnlyAdmin,
    ),
    route(
        "PUT",
        "/api/v1/gateway/keys/{id}/scope",
        "/api/v1/gateway/keys/no-such-key/scope",
        NOT_AN_OBJECT,
        Class::LocalOnlyAdmin,
    ),
];

/// Every `(METHOD, path)` the router's source declares, read from the source.
///
/// Deliberately crude — a scan, not a parser — because it only has to be
/// right about the one file it reads, and a test that fails loudly when that
/// file changes shape is the point. Comment lines are dropped first so prose
/// about routes is never mistaken for one.
fn declared_routes() -> Vec<(String, String)> {
    let source = include_str!("../src/lib.rs");
    let code: String = source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut found = Vec::new();
    let mut rest = code.as_str();
    while let Some(start) = rest.find(".route(") {
        rest = &rest[start + ".route(".len()..];
        let open = rest.find('"').expect("a route path literal");
        let after = &rest[open + 1..];
        let close = after.find('"').expect("the end of the path literal");
        let path = &after[..close];
        let end = after
            .find(".route(")
            .or_else(|| after.find(".fallback("))
            .unwrap_or(after.len());
        let handlers = &after[close..end];
        let before = found.len();
        for method in ["get", "post", "put", "patch", "delete"] {
            let needle = format!("{method}(");
            let mut search = handlers;
            while let Some(at) = search.find(&needle) {
                let preceded = search[..at].chars().last();
                if !preceded.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                    found.push((method.to_uppercase(), path.to_owned()));
                }
                search = &search[at + needle.len()..];
            }
        }
        assert!(
            found.len() > before,
            "could not read the methods of {path}; teach declared_routes the new shape"
        );
        rest = after;
    }
    found
}

#[test]
fn every_declared_route_is_classified() {
    let declared = declared_routes();
    assert!(
        declared.len() >= 40,
        "only {} routes were read from lib.rs; the scan is broken",
        declared.len()
    );
    let table: Vec<(String, String)> = ROUTES
        .iter()
        .map(|route| (route.method.to_owned(), route.template.to_owned()))
        .collect();

    let unclassified: Vec<_> = declared
        .iter()
        .filter(|entry| !table.contains(entry))
        .collect();
    assert!(
        unclassified.is_empty(),
        "these routes are declared in lib.rs but not classified in tests/key_scopes.rs \
         (decide whether each is public, inference, admin or local-only admin, add it to \
         ROUTES, and to docs/KEY_SCOPES.md): {unclassified:?}"
    );
    let stale: Vec<_> = table
        .iter()
        .filter(|entry| !declared.contains(entry))
        .collect();
    assert!(
        stale.is_empty(),
        "these classified routes are no longer declared: {stale:?}"
    );
}

#[test]
fn nothing_under_the_control_api_is_open_to_an_inference_key_except_chat() {
    // The control surface is administrative by default. The single exception
    // is the panel's own chat endpoint, which is the same operation as
    // `/v1/chat/completions` under the panel's prefix.
    for route in ROUTES {
        if route.template.starts_with("/api/v1/") && route.template != "/api/v1/chat/completions" {
            assert!(
                matches!(route.class, Class::Admin | Class::LocalOnlyAdmin),
                "{} {} is reachable below admin",
                route.method,
                route.template
            );
        }
    }
}

// --- Credentials and origins -------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Credential {
    /// No `Authorization` header.
    Absent,
    /// A well-formed key nobody issued.
    Invalid,
    /// A key that was valid until it was revoked through the API, while the
    /// gateway was running.
    Revoked,
    Inference,
    Admin,
    /// A key from before scopes: no `scope` in the file.
    Legacy,
    /// The `--api-key` the gateway was started with.
    Static,
}

const CREDENTIALS: [Credential; 7] = [
    Credential::Absent,
    Credential::Invalid,
    Credential::Revoked,
    Credential::Inference,
    Credential::Admin,
    Credential::Legacy,
    Credential::Static,
];

impl Credential {
    const fn valid(self) -> bool {
        matches!(
            self,
            Self::Inference | Self::Admin | Self::Legacy | Self::Static
        )
    }

    const fn administrative(self) -> bool {
        matches!(self, Self::Admin | Self::Legacy | Self::Static)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Origin {
    /// A process on this machine talking to the gateway directly.
    Local,
    /// Another machine.
    Remote,
    /// A remote client relayed by a tunnel on this machine, to a gateway
    /// started with `--behind-proxy`.
    Proxied,
    /// A remote client relayed over loopback by a proxy that says so
    /// (`X-Forwarded-For`), to a gateway *not* started with `--behind-proxy`.
    /// Until PR #87 this was indistinguishable from [`Origin::Local`].
    RelayedUntrusted,
    /// A web page in a browser on this machine that reached the gateway over
    /// loopback by DNS rebinding: its `Host` (and `Origin`) are its own name.
    Rebound,
}

impl Origin {
    /// Whether the gateway may treat this origin as the machine itself.
    const fn is_this_machine(self) -> bool {
        matches!(self, Self::Local)
    }
}

/// The name a DNS-rebinding page addresses the gateway by.
const REBOUND_HOST: &str = "attacker.example";

/// How a request was answered, as far as access is concerned.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Outcome {
    /// The handler ran: anything but an access refusal.
    Admitted,
    /// 401.
    Unauthenticated,
    /// 403 `insufficient_scope`.
    InsufficientScope,
    /// 403 `local_only`.
    LocalOnly,
    /// A 403 with some other code — never expected here.
    Forbidden(String),
}

fn expected(route: &Route, origin: Origin, credential: Credential) -> Outcome {
    // A same-machine request to the control API carries the loopback marker
    // and needs no key at all — unchanged by scopes. Only `/api/v1` is marked.
    if origin.is_this_machine() && route.template.starts_with("/api/v1/") {
        return Outcome::Admitted;
    }
    match route.class {
        Class::Public => Outcome::Admitted,
        Class::Inference if credential.valid() => Outcome::Admitted,
        Class::Admin if credential.administrative() => Outcome::Admitted,
        Class::LocalOnlyAdmin if credential.administrative() => Outcome::LocalOnly,
        _ if !credential.valid() => Outcome::Unauthenticated,
        _ => Outcome::InsufficientScope,
    }
}

// --- The gateway under test --------------------------------------------------

/// A TCP listener that reports a chosen peer address for every connection.
struct PeerAs {
    inner: tokio::net::TcpListener,
    peer: SocketAddr,
}

impl axum::serve::Listener for PeerAs {
    type Io = tokio::net::TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            if let Ok((stream, _)) = self.inner.accept().await {
                return (stream, self.peer);
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

struct Endpoint {
    port: u16,
    _task: tokio::task::JoinHandle<()>,
}

impl Endpoint {
    async fn serve(state: Arc<GatewayState>, peer: IpAddr) -> Self {
        let app = lightweight_gateway::app(state);
        let inner = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = inner.local_addr().expect("addr").port();
        let listener = PeerAs {
            inner,
            peer: SocketAddr::new(peer, 40000),
        }
        .tap_io(|_| {});
        Self {
            port,
            _task: tokio::spawn(async move {
                let _ = axum::serve(listener, lightweight_gateway::service(app)).await;
            }),
        }
    }
}

/// The plaintext of each kind of key, and the ids the tests act on.
struct Keys {
    inference: String,
    admin: String,
    legacy: String,
    legacy_id: String,
    revoked: String,
}

struct Gateway {
    dir: TempDir,
    model_id: String,
    model_path: PathBuf,
    keys: Keys,
    /// Seen as a loopback peer.
    local: Endpoint,
    /// Seen as [`REMOTE_PEER`].
    remote: Endpoint,
    client: reqwest::Client,
}

impl Gateway {
    /// A gateway holding one installed model and one key of every kind, keys
    /// required, with or without trust in a fronting proxy.
    async fn start(tag: &str, trust_forwarded: bool) -> Self {
        let dir = TempDir::new(tag);
        let model_path = dir.write("fixture.gguf", &GgufBuilder::small_model("llama").build());
        let manager = Arc::new(ModelManager::new(
            CatalogStore::open(dir.path().join("catalog.json")).expect("catalog"),
            Installer::new(dir.path().join("models"), dir.path().join("downloads"))
                .expect("installer"),
            RuntimeDefaults::default(),
        ));
        let installed = manager
            .register_at_startup(model_path.clone())
            .await
            .expect("register the fixture");

        let paths = lightweight_system_info::DataPaths::rooted_at(dir.path().join("data"));
        paths.create_all().expect("create data dirs");
        let store = ApiKeyStore::new(paths.api_keys_file());
        let mint = |name: &str, scope: KeyScope| {
            store
                .create(name, RateLimit::default(), scope)
                .expect("create a key")
        };
        let (_, inference) = mint("chat-app", KeyScope::Inference);
        let (_, admin) = mint("router", KeyScope::Admin);
        let (legacy_record, legacy) = mint("old-script", KeyScope::Admin);
        let (revoked_record, revoked) = mint("leaked", KeyScope::Admin);
        forget_scope(&store, &legacy_record.id);
        let named = store.list().expect("list keys");
        assert!(
            named
                .iter()
                .any(|record| record.id == legacy_record.id && record.is_legacy()),
            "the legacy fixture must read as legacy"
        );

        let state = Arc::new(
            GatewayState::new(
                Arc::new(MockBackend::default()),
                lightweight_gateway::catalog::shared(None),
                GatewayConfig {
                    auth: AuthPolicy::Required {
                        static_key: Some(STATIC_KEY.into()),
                        named,
                    },
                    trust_forwarded,
                    manages_keys: true,
                    paths: Some(paths),
                    ..GatewayConfig::default()
                },
            )
            .with_manager(manager),
        );
        let local = Endpoint::serve(Arc::clone(&state), IpAddr::V4(Ipv4Addr::LOCALHOST)).await;
        let remote = Endpoint::serve(state, REMOTE_PEER).await;
        let gateway = Self {
            dir,
            model_id: installed.id.clone(),
            model_path,
            keys: Keys {
                inference,
                admin,
                legacy,
                legacy_id: legacy_record.id,
                revoked,
            },
            local,
            remote,
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .expect("client"),
        };

        // Revoked through the API, from this machine, while running: the key
        // must stop working at once, not at the next restart.
        let response = gateway
            .send(
                Origin::Local,
                "DELETE",
                &format!("/api/v1/gateway/keys/{}", revoked_record.id),
                None,
                None,
                &[],
            )
            .await;
        assert_eq!(response.status().as_u16(), 200, "revoking the fixture key");
        gateway
    }

    fn bearer(&self, credential: Credential) -> Option<String> {
        let key = match credential {
            Credential::Absent => return None,
            Credential::Invalid => NEVER_ISSUED,
            Credential::Revoked => &self.keys.revoked,
            Credential::Inference => &self.keys.inference,
            Credential::Admin => &self.keys.admin,
            Credential::Legacy => &self.keys.legacy,
            Credential::Static => STATIC_KEY,
        };
        Some(format!("Bearer {key}"))
    }

    fn base(&self, origin: Origin) -> String {
        let port = match origin {
            Origin::Local | Origin::Proxied | Origin::RelayedUntrusted | Origin::Rebound => {
                self.local.port
            }
            Origin::Remote => self.remote.port,
        };
        format!("http://127.0.0.1:{port}")
    }

    async fn send(
        &self,
        origin: Origin,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        body: Option<&str>,
        extra: &[(&str, &str)],
    ) -> reqwest::Response {
        let method = reqwest::Method::from_bytes(method.as_bytes()).expect("a method");
        let mut builder = self
            .client
            .request(method, format!("{}{path}", self.base(origin)));
        match origin {
            Origin::Proxied => builder = builder.header("cf-connecting-ip", TUNNELLED_CLIENT),
            Origin::RelayedUntrusted => {
                builder = builder.header("x-forwarded-for", TUNNELLED_CLIENT);
            }
            Origin::Rebound => {
                // Exactly what the browser sends: its own name in `Host`, and
                // the same name in `Origin`, so the same-origin check passes.
                let authority = format!("{REBOUND_HOST}:{}", self.local.port);
                builder = builder
                    .header("host", authority.as_str())
                    .header("origin", format!("http://{authority}"));
            }
            Origin::Local | Origin::Remote => {}
        }
        if let Some(bearer) = bearer {
            builder = builder.header("authorization", bearer);
        }
        for (name, value) in extra {
            builder = builder.header(*name, *value);
        }
        if let Some(body) = body {
            builder = builder
                .header("content-type", "application/json")
                .body(body.to_owned());
        }
        builder.send().await.expect("request")
    }

    async fn outcome(
        &self,
        origin: Origin,
        method: &str,
        path: &str,
        credential: Credential,
        body: Option<&str>,
        extra: &[(&str, &str)],
    ) -> Outcome {
        let bearer = self.bearer(credential);
        let response = self
            .send(origin, method, path, bearer.as_deref(), body, extra)
            .await;
        classify(response).await
    }

    /// Ask with an administrative key whether the fixture model is still
    /// installed, and check its file is still on disk.
    async fn model_is_intact(&self) -> bool {
        let admin = format!("Bearer {}", self.keys.admin);
        let response = self
            .send(
                Origin::Remote,
                "GET",
                &format!("/api/v1/models/{}", self.model_id),
                Some(&admin),
                None,
                &[],
            )
            .await;
        let catalog = std::fs::read_to_string(self.dir.path().join("catalog.json"))
            .expect("read the catalog");
        response.status().as_u16() == 200
            && self.model_path.is_file()
            && catalog.contains(&self.model_id)
    }
}

/// Remove the `scope` field from one key in the file, and its entry in the
/// top-level scope mirror, so it reads as a key written by 0.9.0 or earlier.
/// (Removing only the record's field is what a downgrade's rewrite does, and
/// the mirror deliberately undoes that; a key from before scopes has neither.)
fn forget_scope(store: &ApiKeyStore, id: &str) {
    let mut file: Value =
        serde_json::from_slice(&std::fs::read(store.path()).expect("read keys")).expect("json");
    for key in file["keys"].as_array_mut().expect("a key list") {
        if key["id"] == id {
            key.as_object_mut().expect("a record").remove("scope");
        }
    }
    if let Some(mirror) = file.get_mut("scopes").and_then(Value::as_object_mut) {
        mirror.remove(id);
    }
    std::fs::write(
        store.path(),
        serde_json::to_vec_pretty(&file).expect("encode"),
    )
    .expect("write keys");
}

/// Read only what access control decides. The body is read for a refusal,
/// which is small JSON; an admitted response is not read at all, because some
/// of them (`/api/v1/events`) are streams that never end.
async fn classify(response: reqwest::Response) -> Outcome {
    match response.status().as_u16() {
        401 => Outcome::Unauthenticated,
        403 => {
            let body: Value = response.json().await.unwrap_or(Value::Null);
            match body["error"]["code"].as_str() {
                Some("insufficient_scope") => Outcome::InsufficientScope,
                Some("local_only") => Outcome::LocalOnly,
                other => Outcome::Forbidden(other.unwrap_or("none").to_owned()),
            }
        }
        _ => Outcome::Admitted,
    }
}

/// Send a request exactly as written, bypassing the client's URL
/// normalisation, and return the status. `reqwest` resolves `..` and other
/// path quirks before sending; an attacker's socket does not.
async fn raw_status(port: u16, method: &str, target: &str, headers: &[(&str, &str)]) -> u16 {
    use std::fmt::Write as _;
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect");
    let mut request = format!(
        "{method} {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Length: 0\r\n"
    );
    for (name, value) in headers {
        let _ = write!(request, "{name}: {value}\r\n");
    }
    request.push_str("\r\n");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write the request");
    let mut head = Vec::new();
    let mut buffer = [0_u8; 512];
    while !head.windows(2).any(|pair| pair == b"\r\n") {
        let read = stream.read(&mut buffer).await.expect("read the response");
        if read == 0 {
            break;
        }
        head.extend_from_slice(&buffer[..read]);
    }
    String::from_utf8_lossy(&head)
        .split_whitespace()
        .nth(1)
        .and_then(|status| status.parse().ok())
        .expect("a status line")
}

// --- The matrix ----------------------------------------------------------------

async fn check_matrix(trust_forwarded: bool, origins: &[Origin]) {
    let gateway = Gateway::start(
        &format!("key-scopes-matrix-{trust_forwarded}"),
        trust_forwarded,
    )
    .await;
    let mut mismatches = Vec::new();
    for route in ROUTES {
        for &origin in origins {
            for credential in CREDENTIALS {
                let got = gateway
                    .outcome(
                        origin,
                        route.method,
                        route.path,
                        credential,
                        route.body,
                        &[],
                    )
                    .await;
                let want = expected(route, origin, credential);
                if got != want {
                    mismatches.push(format!(
                        "{} {} ({:?}) from {origin:?} with {credential:?}: expected {want:?}, got {got:?}",
                        route.method, route.path, route.class
                    ));
                }
            }
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} mismatches:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
    assert!(
        gateway.model_is_intact().await,
        "the matrix must not have changed the installed model"
    );
}

#[tokio::test]
async fn every_route_answers_every_key_from_this_machine_and_another_by_its_class() {
    ensure_provider();
    check_matrix(false, &[Origin::Local, Origin::Remote]).await;
}

#[tokio::test]
async fn every_route_answers_every_key_behind_a_trusted_proxy_by_its_class() {
    ensure_provider();
    check_matrix(true, &[Origin::Local, Origin::Remote, Origin::Proxied]).await;
}

/// A tunnel or reverse proxy the operator did not declare with
/// `--behind-proxy`, and a DNS-rebinding page, both reach the gateway over
/// loopback. Every route must answer them exactly as it answers another
/// machine: no key-free panel access, and `local_only` for the machine-only
/// controls even with an administrative key.
#[tokio::test]
async fn every_route_answers_an_undeclared_proxy_and_a_rebinding_page_as_another_machine() {
    ensure_provider();
    check_matrix(false, &[Origin::RelayedUntrusted, Origin::Rebound]).await;
}

#[tokio::test]
async fn every_route_answers_a_rebinding_page_behind_a_trusted_proxy_as_another_machine() {
    ensure_provider();
    check_matrix(true, &[Origin::Rebound]).await;
}

// --- Deleting a model ----------------------------------------------------------

#[tokio::test]
async fn an_inference_key_cannot_delete_a_model_or_its_file() {
    ensure_provider();
    let gateway = Gateway::start("key-scopes-delete", true).await;
    let path = format!(
        "/api/v1/models/{}?delete_file=true&confirm_imported_file=true",
        gateway.model_id
    );
    for origin in [Origin::Remote, Origin::Proxied] {
        let response = gateway
            .send(
                origin,
                "DELETE",
                &path,
                gateway.bearer(Credential::Inference).as_deref(),
                None,
                &[],
            )
            .await;
        assert_eq!(response.status().as_u16(), 403, "from {origin:?}");
        let body: Value = response.json().await.expect("json");
        assert_eq!(body["error"]["code"], "insufficient_scope", "{body}");
        assert_eq!(body["error"]["type"], "permission_error", "{body}");
        let message = body["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains("inference-only"), "{message}");
        assert!(message.contains("administrative key"), "{message}");
        assert!(
            gateway.model_is_intact().await,
            "an inference key from {origin:?} changed the model"
        );
    }
}

/// Every credential that may manage models.
const ADMINISTRATIVE: [Credential; 3] = [Credential::Admin, Credential::Legacy, Credential::Static];

#[tokio::test]
async fn an_imported_original_is_deleted_only_from_this_machine() {
    ensure_provider();
    // The fixture was imported: its file is the user's own original. A key
    // proves who is asking, not where they are, so no key of any kind — from
    // another machine, through the tunnel, or with headers claiming loopback —
    // deletes it; the person deleting it has to be at this machine.
    let gateway = Gateway::start("key-scopes-imported-origin", true).await;
    let id = gateway.model_id.clone();
    let forged: &[(&str, &str)] = &[
        ("cf-connecting-ip", "127.0.0.1"),
        ("x-forwarded-for", "127.0.0.1"),
        (LOCAL_CONTROL_HEADER, "1"),
    ];
    for origin in [Origin::Remote, Origin::Proxied] {
        for credential in ADMINISTRATIVE {
            for flags in [
                "delete_file=true",
                "delete_file=true&confirm_imported_file=true",
            ] {
                for headers in [&[][..], forged] {
                    let response = gateway
                        .send(
                            origin,
                            "DELETE",
                            &format!("/api/v1/models/{id}?{flags}"),
                            gateway.bearer(credential).as_deref(),
                            None,
                            headers,
                        )
                        .await;
                    let context = format!("{origin:?} {credential:?} {flags} {headers:?}");
                    assert_eq!(response.status().as_u16(), 403, "{context}");
                    let body: Value = response.json().await.expect("json");
                    assert_eq!(
                        body["error"]["code"], "imported_file_local_only",
                        "{context}: {body}"
                    );
                    let message = body["error"]["message"].as_str().unwrap_or_default();
                    assert!(
                        message.contains("machine running the gateway"),
                        "{context}: the refusal must say where it can be done: {message}"
                    );
                    assert!(
                        message.contains("remove it from the list"),
                        "{context}: the refusal must say what can be done instead: {message}"
                    );
                    assert!(
                        gateway.model_is_intact().await,
                        "{context}: the imported original was touched"
                    );
                }
            }
        }
    }

    // From this machine the confirmation is still its own step...
    let unconfirmed = gateway
        .send(
            Origin::Local,
            "DELETE",
            &format!("/api/v1/models/{id}?delete_file=true"),
            None,
            None,
            &[],
        )
        .await;
    assert_eq!(unconfirmed.status().as_u16(), 400);
    let body: Value = unconfirmed.json().await.expect("json");
    assert_eq!(
        body["error"]["code"], "imported_file_confirmation_required",
        "{body}"
    );
    assert!(gateway.model_is_intact().await);

    // ...and with it, the original is deleted.
    let confirmed = gateway
        .send(
            Origin::Local,
            "DELETE",
            &format!("/api/v1/models/{id}?delete_file=true&confirm_imported_file=true"),
            None,
            None,
            &[],
        )
        .await;
    assert_eq!(confirmed.status().as_u16(), 200);
    let report: Value = confirmed.json().await.expect("json");
    assert_eq!(report["file"], "deleted", "{report}");
    assert_eq!(report["imported"], true, "{report}");
    assert!(
        !gateway.model_path.exists(),
        "the original is still on disk"
    );
}

#[tokio::test]
async fn an_admin_key_from_another_machine_can_still_remove_an_imported_model_from_the_list() {
    ensure_provider();
    // The restriction is on destroying the user's file, not on managing the
    // catalog: removing the entry, which keeps the file, works from anywhere an
    // administrative key does.
    let gateway = Gateway::start("key-scopes-imported-list-only", true).await;
    let response = gateway
        .send(
            Origin::Remote,
            "DELETE",
            &format!("/api/v1/models/{}", gateway.model_id),
            gateway.bearer(Credential::Admin).as_deref(),
            None,
            &[],
        )
        .await;
    assert_eq!(response.status().as_u16(), 200);
    let report: Value = response.json().await.expect("json");
    assert_eq!(report["file"], "kept", "{report}");
    assert_eq!(report["operation"], "catalog_only", "{report}");
    assert!(
        gateway.model_path.is_file(),
        "a list-only removal touched the file"
    );
}

// --- Bypass attempts -----------------------------------------------------------

/// Administrative reads an inference key must never reach, whatever it adds.
const ADMIN_PROBES: &[&str] = &["/api/v1/models", "/api/v1/system", "/metrics"];

#[tokio::test]
async fn a_client_supplied_local_marker_grants_nothing() {
    ensure_provider();
    let gateway = Gateway::start("key-scopes-marker", false).await;
    let spoofed = [(LOCAL_CONTROL_HEADER, "1")];
    for path in ADMIN_PROBES {
        assert_eq!(
            gateway
                .outcome(
                    Origin::Remote,
                    "GET",
                    path,
                    Credential::Inference,
                    None,
                    &spoofed
                )
                .await,
            Outcome::InsufficientScope,
            "{path}"
        );
        assert_eq!(
            gateway
                .outcome(
                    Origin::Remote,
                    "GET",
                    path,
                    Credential::Absent,
                    None,
                    &spoofed
                )
                .await,
            Outcome::Unauthenticated,
            "{path}"
        );
    }
}

#[tokio::test]
async fn a_forged_forwarding_header_does_not_make_a_remote_caller_local() {
    ensure_provider();
    let forged: [&[(&str, &str)]; 4] = [
        &[("cf-connecting-ip", "127.0.0.1")],
        &[("x-forwarded-for", "127.0.0.1")],
        &[("forwarded", "for=127.0.0.1")],
        &[("x-real-ip", "127.0.0.1")],
    ];
    for trust in [false, true] {
        let gateway = Gateway::start(&format!("key-scopes-forged-{trust}"), trust).await;
        for headers in forged {
            for path in ADMIN_PROBES {
                assert_eq!(
                    gateway
                        .outcome(
                            Origin::Remote,
                            "GET",
                            path,
                            Credential::Inference,
                            None,
                            headers
                        )
                        .await,
                    Outcome::InsufficientScope,
                    "trust={trust} {path} with {headers:?}"
                );
            }
        }
    }
    // Behind a trusted proxy, a relayed request claiming to be loopback is
    // still relayed: the tunnel's connector is not the client.
    let gateway = Gateway::start("key-scopes-forged-relayed", true).await;
    let bearer = format!("Bearer {}", gateway.keys.inference);
    for value in ["127.0.0.1", "::1", "not-an-ip"] {
        let status = raw_status(
            gateway.local.port,
            "GET",
            "/api/v1/models",
            &[
                ("cf-connecting-ip", value),
                ("authorization", bearer.as_str()),
            ],
        )
        .await;
        assert_eq!(status, 403, "relayed cf-connecting-ip: {value}");
    }
}

#[tokio::test]
async fn no_path_spelling_reaches_a_management_handler_with_an_inference_key() {
    ensure_provider();
    let gateway = Gateway::start("key-scopes-paths", false).await;
    let bearer = format!("Bearer {}", gateway.keys.inference);
    let id = gateway.model_id.clone();
    let reads = [
        "/api/v1/models/".to_owned(),
        "//api/v1/models".to_owned(),
        "/api//v1/models".to_owned(),
        "/api/v1/%6Dodels".to_owned(),
        "/api%2Fv1/models".to_owned(),
        "/v1/../api/v1/models".to_owned(),
        "/v1/%2E%2E/api/v1/models".to_owned(),
        "/./api/v1/models".to_owned(),
        "/API/V1/MODELS".to_owned(),
        "/api/v1/models?x=/v1/models".to_owned(),
    ];
    let deletes = [
        format!("/api/v1/models/{id}/?delete_file=true"),
        format!("//api/v1/models/{id}?delete_file=true"),
        format!("/api/v1/models/{id}%3Fdelete_file=true"),
        format!("/v1/../api/v1/models/{id}?delete_file=true"),
        format!("/api/v1/%6Dodels/{id}?delete_file=true"),
    ];
    let port = gateway.remote.port;
    for target in &reads {
        let status = raw_status(port, "GET", target, &[("authorization", bearer.as_str())]).await;
        assert!(
            !(200..300).contains(&status),
            "GET {target} with an inference key answered {status}"
        );
    }
    for target in &deletes {
        let status = raw_status(
            port,
            "DELETE",
            target,
            &[("authorization", bearer.as_str())],
        )
        .await;
        assert!(
            !(200..300).contains(&status),
            "DELETE {target} with an inference key answered {status}"
        );
    }
    assert!(
        gateway.model_is_intact().await,
        "a path spelling deleted the model"
    );
}

#[tokio::test]
async fn head_and_options_on_an_admin_route_do_not_slip_past_the_scope() {
    ensure_provider();
    let gateway = Gateway::start("key-scopes-methods", false).await;
    for path in ADMIN_PROBES {
        // A HEAD answer has no body to carry the code, so the status is the
        // whole assertion: the GET handler ran its scope check and refused.
        let head = gateway
            .send(
                Origin::Remote,
                "HEAD",
                path,
                gateway.bearer(Credential::Inference).as_deref(),
                None,
                &[],
            )
            .await;
        assert_eq!(head.status().as_u16(), 403, "HEAD {path}");
        let response = gateway
            .send(
                Origin::Remote,
                "OPTIONS",
                path,
                gateway.bearer(Credential::Inference).as_deref(),
                None,
                &[],
            )
            .await;
        assert!(
            !response.status().is_success(),
            "OPTIONS {path} answered {}",
            response.status()
        );
    }
}

#[tokio::test]
async fn an_administrative_key_smuggled_beside_an_inference_bearer_is_ignored() {
    ensure_provider();
    let gateway = Gateway::start("key-scopes-smuggle", false).await;
    let admin = gateway.keys.admin.clone();
    for param in ["api_key", "key", "access_token", "token"] {
        let path = format!("/api/v1/models?{param}={admin}");
        assert_eq!(
            gateway
                .outcome(
                    Origin::Remote,
                    "GET",
                    &path,
                    Credential::Inference,
                    None,
                    &[]
                )
                .await,
            Outcome::InsufficientScope,
            "?{param}="
        );
    }
    for header in ["x-api-key", "api-key", "proxy-authorization"] {
        let value = format!("Bearer {admin}");
        assert_eq!(
            gateway
                .outcome(
                    Origin::Remote,
                    "GET",
                    "/api/v1/models",
                    Credential::Inference,
                    None,
                    &[(header, value.as_str())]
                )
                .await,
            Outcome::InsufficientScope,
            "{header}"
        );
    }
    // A query parameter is never a credential at all.
    assert_eq!(
        gateway
            .outcome(
                Origin::Remote,
                "GET",
                &format!("/api/v1/models?api_key={admin}"),
                Credential::Absent,
                None,
                &[]
            )
            .await,
        Outcome::Unauthenticated
    );
}

// --- Managing scopes through the control API ---------------------------------

#[tokio::test]
async fn a_new_key_defaults_to_inference_and_an_unknown_scope_is_refused() {
    ensure_provider();
    let gateway = Gateway::start("key-scopes-create", false).await;
    let create = |body: Value| {
        let request = gateway
            .client
            .post(format!(
                "{}/api/v1/gateway/keys",
                gateway.base(Origin::Local)
            ))
            .json(&body)
            .send();
        async move {
            let response = request.await.expect("request");
            let status = response.status().as_u16();
            (
                status,
                response.json::<Value>().await.unwrap_or(Value::Null),
            )
        }
    };

    let (status, plain) = create(json!({"name": "default"})).await;
    assert_eq!(status, 201, "{plain}");
    assert_eq!(plain["scope"], "inference");
    assert_eq!(plain["legacy"], false);

    let (status, admin) = create(json!({"name": "ops", "scope": "admin"})).await;
    assert_eq!(status, 201, "{admin}");
    assert_eq!(admin["scope"], "admin");

    for unknown in [json!("superuser"), json!("Admin"), json!(1)] {
        let (status, body) = create(json!({"name": "typo", "scope": unknown.clone()})).await;
        assert_eq!(status, 400, "scope {unknown} was accepted: {body}");
    }

    // The key minted without a scope is inference-only from its first request.
    let key = plain["key"].as_str().expect("a key").to_owned();
    let bearer = format!("Bearer {key}");
    let models = gateway
        .send(
            Origin::Remote,
            "GET",
            "/v1/models",
            Some(&bearer),
            None,
            &[],
        )
        .await;
    assert_eq!(models.status().as_u16(), 200);
    let manage = gateway
        .send(
            Origin::Remote,
            "GET",
            "/api/v1/models",
            Some(&bearer),
            None,
            &[],
        )
        .await;
    assert_eq!(classify(manage).await, Outcome::InsufficientScope);
}

#[tokio::test]
async fn the_key_list_says_which_keys_are_legacy() {
    ensure_provider();
    let gateway = Gateway::start("key-scopes-list", false).await;
    let response = gateway
        .send(
            Origin::Local,
            "GET",
            "/api/v1/gateway/keys",
            None,
            None,
            &[],
        )
        .await;
    let list: Value = response.json().await.expect("json");
    let rows = list["data"].as_array().expect("rows");
    let by_name = |name: &str| {
        rows.iter()
            .find(|row| row["name"] == name)
            .unwrap_or_else(|| panic!("no key named {name}: {list}"))
            .clone()
    };
    assert_eq!(by_name("chat-app")["scope"], "inference");
    assert_eq!(by_name("chat-app")["legacy"], false);
    assert_eq!(by_name("router")["scope"], "admin");
    assert_eq!(by_name("router")["legacy"], false);
    assert_eq!(by_name("old-script")["scope"], "admin");
    assert_eq!(by_name("old-script")["legacy"], true);
    assert!(
        rows.iter().all(|row| row["name"] != "leaked"),
        "the revoked key is still listed"
    );
}

#[tokio::test]
async fn narrowing_a_legacy_key_takes_effect_on_its_next_request() {
    ensure_provider();
    let gateway = Gateway::start("key-scopes-narrow", false).await;
    let scope_path = format!("/api/v1/gateway/keys/{}/scope", gateway.keys.legacy_id);
    let legacy = Credential::Legacy;

    // Before: a legacy key keeps the access it had.
    assert_eq!(
        gateway
            .outcome(Origin::Remote, "GET", "/api/v1/models", legacy, None, &[])
            .await,
        Outcome::Admitted
    );

    // Neither a remote administrative key nor an inference key may change it.
    for credential in [Credential::Admin, Credential::Static] {
        assert_eq!(
            gateway
                .outcome(
                    Origin::Remote,
                    "PUT",
                    &scope_path,
                    credential,
                    Some(r#"{"scope":"admin"}"#),
                    &[]
                )
                .await,
            Outcome::LocalOnly,
            "{credential:?}"
        );
    }
    assert_eq!(
        gateway
            .outcome(
                Origin::Remote,
                "PUT",
                &scope_path,
                Credential::Inference,
                Some(r#"{"scope":"admin"}"#),
                &[]
            )
            .await,
        Outcome::InsufficientScope
    );

    // From this machine: an unknown scope or id is refused, a real one applies.
    let local = |body: &'static str, path: String| {
        let request = gateway
            .client
            .put(format!("{}{path}", gateway.base(Origin::Local)))
            .header("content-type", "application/json")
            .body(body)
            .send();
        async move {
            let response = request.await.expect("request");
            let status = response.status().as_u16();
            (
                status,
                response.json::<Value>().await.unwrap_or(Value::Null),
            )
        }
    };
    let (status, _) = local(r#"{"scope":"root"}"#, scope_path.clone()).await;
    assert_eq!(status, 400);
    let (status, _) = local(r#"{}"#, scope_path.clone()).await;
    assert_eq!(status, 400);
    let (status, _) = local(
        r#"{"scope":"admin"}"#,
        "/api/v1/gateway/keys/no-such-key/scope".to_owned(),
    )
    .await;
    assert_eq!(status, 404);

    let (status, body) = local(r#"{"scope":"inference"}"#, scope_path.clone()).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["scope"], "inference");
    assert_eq!(body["legacy"], false);

    assert_eq!(
        gateway
            .outcome(Origin::Remote, "GET", "/api/v1/models", legacy, None, &[])
            .await,
        Outcome::InsufficientScope,
        "the narrowed key still reached model management"
    );
    assert_eq!(
        gateway
            .outcome(Origin::Remote, "GET", "/v1/models", legacy, None, &[])
            .await,
        Outcome::Admitted
    );

    // And widening it again is a deliberate choice that also applies at once.
    let (status, _) = local(r#"{"scope":"admin"}"#, scope_path).await;
    assert_eq!(status, 200);
    assert_eq!(
        gateway
            .outcome(Origin::Remote, "GET", "/api/v1/models", legacy, None, &[])
            .await,
        Outcome::Admitted
    );
}
