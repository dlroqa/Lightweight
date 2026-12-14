//! Who counts as "this machine" when a proxy fronts the gateway.
//!
//! The panel's control surface under `/api/v1` is served without a key to a
//! same-machine caller, because the panel cannot safely carry one. Behind a
//! Cloudflare Tunnel (`--behind-proxy`) the connector runs on this machine, so
//! every request it relays arrives from a loopback socket - and a loopback
//! socket alone must therefore not be enough. These tests run the real router
//! on a real socket and decide, per connection, which peer address the router
//! sees, so a tunnelled request, a direct local one and a remote one can all be
//! told apart exactly as they would be in production.
//!
//! Addresses are RFC 5737 documentation addresses.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use axum::serve::ListenerExt;
use lightweight_backend_mock::MockBackend;
use lightweight_gateway::{AuthPolicy, GatewayConfig, GatewayState};
use serde_json::json;

const KEY: &str = "proxy-auth-secret";
/// The client address a tunnel reports for a remote caller.
const TUNNELLED_CLIENT: &str = "203.0.113.7";
/// A caller reaching the gateway directly from another machine.
const REMOTE_PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10));
/// The marker the router adds for a same-machine control request. A client
/// must never be able to supply it.
const LOCAL_CONTROL_HEADER: &str = "x-lightweight-local-control";

fn ensure_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// A TCP listener that reports a chosen peer address for every connection.
///
/// The test client always connects over loopback; what differs is the address
/// the router is told the connection came from, which is the only thing the
/// gateway's local/remote decision reads from the socket.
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

struct Server {
    base: String,
    client: reqwest::Client,
    _task: tokio::task::JoinHandle<()>,
}

impl Server {
    /// A gateway that sees every connection as coming from `peer`.
    async fn start(peer: IpAddr, trust_forwarded: bool) -> Self {
        Self::serve(
            peer,
            GatewayConfig {
                auth: AuthPolicy::with_static_key(KEY.into()),
                trust_forwarded,
                manages_keys: true,
                ..GatewayConfig::default()
            },
        )
        .await
    }

    /// A gateway with a real data root holding one ordinary named key, the
    /// kind `hermes key create` or the panel hands to a remote agent. Returns
    /// the server and that key's `Authorization` value.
    async fn start_with_store(peer: IpAddr, trust_forwarded: bool) -> (Self, String) {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "lw-proxy-auth-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let paths = lightweight_system_info::DataPaths::rooted_at(&root);
        paths.create_all().expect("create data dirs");
        let (record, ordinary) = lightweight_store::ApiKeyStore::new(paths.api_keys_file())
            // Administrative, so these tests keep exercising what they were
            // written for — the machine-only line and the proxy's notion of
            // "local" — rather than stopping at the scope check in front of it.
            .create(
                "remote-agent",
                lightweight_store::RateLimit::default(),
                lightweight_store::KeyScope::Admin,
            )
            .expect("create an ordinary key");
        let server = Self::serve(
            peer,
            GatewayConfig {
                auth: AuthPolicy::Required {
                    static_key: Some(KEY.into()),
                    named: vec![record],
                },
                trust_forwarded,
                manages_keys: true,
                paths: Some(paths),
                ..GatewayConfig::default()
            },
        )
        .await;
        (server, format!("Bearer {ordinary}"))
    }

    async fn serve(peer: IpAddr, config: GatewayConfig) -> Self {
        let state = Arc::new(GatewayState::new(
            Arc::new(MockBackend::default()),
            lightweight_gateway::catalog::shared(None),
            config,
        ));
        let app = lightweight_gateway::app(state);
        let inner = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = inner.local_addr().expect("addr").port();
        // `tap_io` is what lets a custom listener carry `ConnectInfo`: axum
        // implements `Connected` for the address of any tapped listener.
        let listener = PeerAs {
            inner,
            peer: SocketAddr::new(peer, 40000),
        }
        .tap_io(|_| {});
        Self {
            base: format!("http://127.0.0.1:{port}"),
            client: reqwest::Client::new(),
            _task: tokio::spawn(async move {
                let _ = axum::serve(listener, lightweight_gateway::service(app)).await;
            }),
        }
    }

    /// Send a request and return its status.
    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<serde_json::Value>,
    ) -> u16 {
        let mut builder = self.client.request(method, format!("{}{path}", self.base));
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        if let Some(body) = body {
            builder = builder.json(&body);
        }
        builder.send().await.expect("request").status().as_u16()
    }

    async fn get(&self, path: &str, headers: &[(&str, &str)]) -> u16 {
        self.send(reqwest::Method::GET, path, headers, None).await
    }
}

fn bearer() -> String {
    format!("Bearer {KEY}")
}

fn chat_body() -> serde_json::Value {
    json!({"model": "mock", "messages": [{"role": "user", "content": "hi"}]})
}

/// Panel reads that must never be served to an anonymous internet caller.
const CONTROL_READS: &[&str] = &[
    "/api/v1/system",
    "/api/v1/logs",
    "/api/v1/conversations",
    "/api/v1/gateway/keys",
    "/api/v1/gateway/config",
    "/api/v1/gateway/storage",
    "/api/v1/gateway",
    "/api/v1/models",
    "/api/v1/settings",
    "/api/v1/jobs",
    "/api/v1/requests",
    "/api/v1/metrics",
];

#[tokio::test]
async fn a_tunnelled_request_without_a_key_is_refused_on_the_control_surface() {
    ensure_provider();
    let server = Server::start(IpAddr::V4(Ipv4Addr::LOCALHOST), true).await;
    let tunnelled = [("cf-connecting-ip", TUNNELLED_CLIENT)];

    for path in CONTROL_READS {
        assert_eq!(
            server.get(path, &tunnelled).await,
            401,
            "GET {path} through the tunnel must need the key"
        );
    }
    // Inference, without a key and so without any per-key rate limit.
    assert_eq!(
        server
            .send(
                reqwest::Method::POST,
                "/api/v1/chat/completions",
                &tunnelled,
                Some(chat_body()),
            )
            .await,
        401,
        "inference through the tunnel must need the key"
    );
    // A sample of the writes: none may run without the key.
    assert_eq!(
        server
            .send(
                reqwest::Method::POST,
                "/api/v1/models/import",
                &tunnelled,
                Some(json!({"path": "/etc/hostname"})),
            )
            .await,
        401
    );
    assert_eq!(
        server
            .send(
                reqwest::Method::PUT,
                "/api/v1/settings",
                &tunnelled,
                Some(json!({})),
            )
            .await,
        401
    );
    assert_eq!(
        server
            .send(
                reqwest::Method::POST,
                "/api/v1/models/unload",
                &tunnelled,
                None,
            )
            .await,
        401
    );
}

#[tokio::test]
async fn a_tunnelled_request_with_the_key_is_admitted() {
    ensure_provider();
    let server = Server::start(IpAddr::V4(Ipv4Addr::LOCALHOST), true).await;
    let auth = bearer();
    let keyed = [
        ("cf-connecting-ip", TUNNELLED_CLIENT),
        ("authorization", auth.as_str()),
    ];

    for path in ["/api/v1/system", "/api/v1/logs", "/api/v1/conversations"] {
        assert_ne!(server.get(path, &keyed).await, 401, "GET {path} with key");
    }
    assert_ne!(
        server
            .send(
                reqwest::Method::POST,
                "/api/v1/chat/completions",
                &keyed,
                Some(chat_body()),
            )
            .await,
        401
    );
    // The key gets a remote caller in, but never into the machine-only
    // controls: the forwarded address still reads as remote.
    assert_eq!(
        server
            .send(
                reqwest::Method::POST,
                "/api/v1/gateway/keys",
                &keyed,
                Some(json!({"name": "x"})),
            )
            .await,
        403
    );
    assert_eq!(
        server
            .send(
                reqwest::Method::PUT,
                "/api/v1/gateway/config",
                &keyed,
                Some(json!({})),
            )
            .await,
        403
    );
}

#[tokio::test]
async fn a_direct_local_caller_behind_a_proxy_keeps_key_free_panel_access() {
    ensure_provider();
    // The desktop window, or a script on this machine, talking to a gateway
    // that a tunnel also fronts: it connects over loopback and sends no
    // forwarded address, so it is this machine and needs no key.
    let server = Server::start(IpAddr::V4(Ipv4Addr::LOCALHOST), true).await;
    for path in ["/api/v1/system", "/api/v1/logs", "/api/v1/gateway/keys"] {
        assert_ne!(server.get(path, &[]).await, 401, "local GET {path}");
    }
    assert_ne!(
        server
            .send(
                reqwest::Method::POST,
                "/api/v1/chat/completions",
                &[],
                Some(chat_body()),
            )
            .await,
        401
    );
    // The OpenAI surface was never exempt and still is not.
    assert_eq!(server.get("/v1/models", &[]).await, 401);
}

/// Until PR #87 this test was `without_proxy_trust_a_forwarded_header_changes_nothing`
/// and asserted that a loopback request carrying `CF-Connecting-IP` kept
/// key-free panel access on a gateway not started with `--behind-proxy`. That
/// was the hole: a tunnel pointed at such a gateway relays every internet
/// caller over loopback, so all of them were "this machine". The header is
/// still not *read* without trust, but a relayed request is now another
/// machine: it needs the key like any remote caller.
#[tokio::test]
async fn without_proxy_trust_a_relayed_request_is_another_machine() {
    ensure_provider();
    let server = Server::start(IpAddr::V4(Ipv4Addr::LOCALHOST), false).await;
    for shape in relayed_shapes() {
        for path in ["/api/v1/system", "/api/v1/logs", "/api/v1/conversations"] {
            assert_eq!(server.get(path, &shape).await, 401, "GET {path} {shape:?}");
        }
        assert_eq!(
            server
                .send(
                    reqwest::Method::POST,
                    "/api/v1/chat/completions",
                    &shape,
                    Some(chat_body()),
                )
                .await,
            401,
            "{shape:?}"
        );
        // With the key it is served, as any remote caller with the key is.
        let mut keyed = shape.clone();
        let auth = bearer();
        keyed.push(("authorization", auth.as_str()));
        assert_eq!(server.get("/api/v1/system", &keyed).await, 200, "{shape:?}");
    }
    // A direct local caller, sending none of those headers, is unchanged.
    assert_ne!(server.get("/api/v1/system", &[]).await, 401);
}

#[tokio::test]
async fn a_remote_peer_with_the_key_reads_but_cannot_change_machine_only_settings() {
    ensure_provider();
    let server = Server::start(REMOTE_PEER, true).await;
    let auth = bearer();
    let keyed = [("authorization", auth.as_str())];

    assert_eq!(server.get("/api/v1/system", &[]).await, 401);
    for path in ["/api/v1/system", "/api/v1/logs", "/api/v1/gateway/keys"] {
        assert_ne!(server.get(path, &keyed).await, 401, "remote GET {path}");
    }
    assert_eq!(
        server
            .send(
                reqwest::Method::POST,
                "/api/v1/gateway/keys",
                &keyed,
                Some(json!({"name": "x"})),
            )
            .await,
        403
    );
    assert_eq!(
        server
            .send(
                reqwest::Method::PUT,
                "/api/v1/gateway/config",
                &keyed,
                Some(json!({})),
            )
            .await,
        403
    );
}

#[tokio::test]
async fn a_spoofed_local_marker_is_stripped() {
    ensure_provider();
    let tunnel = Server::start(IpAddr::V4(Ipv4Addr::LOCALHOST), true).await;
    let spoofed = [
        ("cf-connecting-ip", TUNNELLED_CLIENT),
        (LOCAL_CONTROL_HEADER, "1"),
    ];
    assert_eq!(tunnel.get("/api/v1/system", &spoofed).await, 401);
    assert_eq!(
        tunnel
            .send(
                reqwest::Method::POST,
                "/api/v1/chat/completions",
                &spoofed,
                Some(chat_body()),
            )
            .await,
        401
    );

    let remote = Server::start(REMOTE_PEER, true).await;
    assert_eq!(
        remote
            .get("/api/v1/system", &[(LOCAL_CONTROL_HEADER, "1")])
            .await,
        401
    );
}

#[tokio::test]
async fn a_tunnelled_request_with_an_unusable_forwarded_address_still_needs_the_key() {
    ensure_provider();
    // The header's presence is what says "relayed by the proxy". A value that
    // does not parse, or one that claims loopback, is still a proxied request
    // and never this machine.
    let server = Server::start(IpAddr::V4(Ipv4Addr::LOCALHOST), true).await;
    for value in ["not-an-ip", "", "127.0.0.1", "::1"] {
        let headers = [("cf-connecting-ip", value)];
        assert_eq!(
            server.get("/api/v1/system", &headers).await,
            401,
            "CF-Connecting-IP {value:?} must not read as local"
        );
    }
}

/// Every machine-only control: minting, revoking and re-limiting keys, and
/// rewriting the bind list. Method, path, body.
fn machine_only_writes() -> Vec<(reqwest::Method, &'static str, Option<serde_json::Value>)> {
    vec![
        (
            reqwest::Method::POST,
            "/api/v1/gateway/keys",
            Some(json!({"name": "minted"})),
        ),
        (
            reqwest::Method::DELETE,
            "/api/v1/gateway/keys/some-id",
            None,
        ),
        (
            reqwest::Method::PUT,
            "/api/v1/gateway/keys/some-id/limit",
            Some(json!({"per_minute": null, "per_day": null})),
        ),
        (
            reqwest::Method::PUT,
            "/api/v1/gateway/config",
            Some(json!({"hosts": ["0.0.0.0"]})),
        ),
        // Where future downloads are written: a directory on this machine.
        (
            reqwest::Method::PUT,
            "/api/v1/gateway/storage",
            Some(json!({"path": "/mnt/model-storage"})),
        ),
    ]
}

/// The shapes a relayed request can take in front of a `--behind-proxy`
/// gateway: what a proxy that overwrites, appends, passes a client's header on,
/// or forgets `CF-Connecting-IP` but adds another forwarding header would send.
fn relayed_shapes() -> Vec<Vec<(&'static str, &'static str)>> {
    let mut shapes: Vec<Vec<(&str, &str)>> = vec![
        vec![("cf-connecting-ip", TUNNELLED_CLIENT)],
        // Duplicated, in both orders: an appending proxy after a client's copy.
        vec![
            ("cf-connecting-ip", "127.0.0.1"),
            ("cf-connecting-ip", TUNNELLED_CLIENT),
        ],
        vec![
            ("cf-connecting-ip", TUNNELLED_CLIENT),
            ("cf-connecting-ip", "127.0.0.1"),
        ],
        // No CF-Connecting-IP, but another header a proxy adds.
        vec![("x-forwarded-for", "127.0.0.1")],
        vec![("forwarded", "for=127.0.0.1")],
        vec![("x-real-ip", "127.0.0.1")],
        vec![("via", "1.1 proxy")],
        vec![("cf-ray", "8f00000000000000-LAX")],
        // A client's copy of the local marker rides along.
        vec![
            ("cf-connecting-ip", "127.0.0.1"),
            (LOCAL_CONTROL_HEADER, "1"),
        ],
    ];
    // A spoofed or unusable client address, passed on by a proxy that does not
    // overwrite the header.
    for value in [
        "127.0.0.1",
        "127.0.0.2",
        "::1",
        "::ffff:127.0.0.1",
        "0.0.0.0",
        "::",
        "not-an-ip",
        "",
        "203.0.113.7, 127.0.0.1",
    ] {
        shapes.push(vec![("cf-connecting-ip", value)]);
    }
    shapes
}

#[tokio::test]
async fn an_ordinary_key_never_reaches_machine_only_controls_through_a_proxy() {
    ensure_provider();
    // The reported edge. Before the fix, any relayed request whose
    // CF-Connecting-IP was missing, duplicated, loopback or unparseable fell
    // back to the loopback socket, read as "this machine", and a valid ordinary
    // key then passed the machine-only check: mint a key, revoke one, lift a
    // limit, or widen the bind list from the internet.
    let (server, ordinary) = Server::start_with_store(IpAddr::V4(Ipv4Addr::LOCALHOST), true).await;
    let static_key = bearer();
    for credential in [ordinary.as_str(), static_key.as_str()] {
        for shape in relayed_shapes() {
            let mut headers = shape.clone();
            headers.push(("authorization", credential));
            for (method, path, body) in machine_only_writes() {
                assert_eq!(
                    server.send(method.clone(), path, &headers, body).await,
                    403,
                    "{method} {path} with {shape:?} must stay machine-only"
                );
            }
        }
    }
}

#[tokio::test]
async fn no_relayed_shape_reaches_the_control_surface_without_a_key() {
    ensure_provider();
    let server = Server::start(IpAddr::V4(Ipv4Addr::LOCALHOST), true).await;
    for shape in relayed_shapes() {
        for path in CONTROL_READS {
            assert_eq!(
                server.get(path, &shape).await,
                401,
                "GET {path} with {shape:?}"
            );
        }
        assert_eq!(
            server
                .send(
                    reqwest::Method::POST,
                    "/api/v1/chat/completions",
                    &shape,
                    Some(chat_body())
                )
                .await,
            401,
            "inference with {shape:?}"
        );
        for (method, path, body) in machine_only_writes() {
            assert_eq!(
                server.send(method.clone(), path, &shape, body).await,
                401,
                "{method} {path} with {shape:?}"
            );
        }
    }
}

/// Deleting a model, and its downloaded file, is a keyed control like loading
/// one. Through a proxy, no shape of relayed request may do it without a key:
/// the refusal must come before the catalog is even consulted.
#[tokio::test]
async fn no_relayed_shape_deletes_a_model_without_a_key() {
    ensure_provider();
    let server = Server::start(IpAddr::V4(Ipv4Addr::LOCALHOST), true).await;
    for shape in relayed_shapes() {
        for path in [
            "/api/v1/models/some-model?delete_file=true",
            "/api/v1/models/some-model",
        ] {
            assert_eq!(
                server
                    .send(reqwest::Method::DELETE, path, &shape, None)
                    .await,
                401,
                "DELETE {path} with {shape:?}"
            );
        }
    }
}

#[tokio::test]
async fn a_direct_local_caller_keeps_machine_only_controls() {
    ensure_provider();
    // The legitimate local case, behind a proxy and not: the panel in a
    // browser on this machine, the desktop shell's gateway (never started with
    // --behind-proxy), or a local script. Over loopback with no relay header it
    // is this machine and may mint a key, with or without presenting one.
    for trust in [true, false] {
        let (server, ordinary) =
            Server::start_with_store(IpAddr::V4(Ipv4Addr::LOCALHOST), trust).await;
        for headers in [vec![], vec![("authorization", ordinary.as_str())]] {
            let status = server
                .send(
                    reqwest::Method::POST,
                    "/api/v1/gateway/keys",
                    &headers,
                    Some(json!({"name": "local"})),
                )
                .await;
            assert!(
                (200..300).contains(&status),
                "trust={trust} local mint with {headers:?} returned {status}"
            );
        }
    }
    // Without proxy trust a request carrying a forwarding header was relayed,
    // so it is another machine: no mint without a key, and `local_only` with
    // an administrative one. (Until PR #87 this asserted the mint succeeded —
    // the hole an undeclared tunnel opened.)
    let (server, ordinary) = Server::start_with_store(IpAddr::V4(Ipv4Addr::LOCALHOST), false).await;
    let relayed = [
        ("cf-connecting-ip", TUNNELLED_CLIENT),
        ("x-forwarded-for", "192.0.2.1"),
    ];
    let mint = |headers: Vec<(&'static str, String)>| {
        let mut builder = server
            .client
            .post(format!("{}/api/v1/gateway/keys", server.base))
            .json(&json!({"name": "relayed"}));
        for (name, value) in headers {
            builder = builder.header(name, value);
        }
        builder.send()
    };
    let headers = |with_key: bool| {
        let mut list: Vec<(&'static str, String)> = relayed
            .iter()
            .map(|(name, value)| (*name, (*value).to_owned()))
            .collect();
        if with_key {
            list.push(("authorization", ordinary.clone()));
        }
        list
    };
    let anonymous = mint(headers(false)).await.expect("request");
    assert_eq!(anonymous.status().as_u16(), 401);
    let keyed = mint(headers(true)).await.expect("request");
    assert_eq!(keyed.status().as_u16(), 403);
    let body: serde_json::Value = keyed.json().await.expect("json");
    assert_eq!(body["error"]["code"], "local_only");
}

#[tokio::test]
async fn a_remote_peer_cannot_borrow_a_loopback_forwarded_address() {
    ensure_provider();
    // Off-machine callers never have their forwarding headers read at all.
    let (server, ordinary) = Server::start_with_store(REMOTE_PEER, true).await;
    for shape in relayed_shapes() {
        let mut headers = shape.clone();
        headers.push(("authorization", ordinary.as_str()));
        for (method, path, body) in machine_only_writes() {
            assert_eq!(
                server.send(method.clone(), path, &headers, body).await,
                403,
                "remote {method} {path} with {shape:?}"
            );
        }
        assert_eq!(server.get("/api/v1/system", &shape).await, 401);
    }
}

#[tokio::test]
async fn a_dual_stack_listener_treats_its_connector_as_the_proxy() {
    ensure_provider();
    // A `[::]` listener reports an IPv4 tunnel connector as ::ffff:127.0.0.1.
    // Before the fix that address was not recognised as loopback for trust, so
    // the forwarded client was ignored and the request keyed as local.
    let mapped = IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped());
    let (server, ordinary) = Server::start_with_store(mapped, true).await;
    let keyed = [
        ("cf-connecting-ip", TUNNELLED_CLIENT),
        ("authorization", ordinary.as_str()),
    ];
    for (method, path, body) in machine_only_writes() {
        assert_eq!(
            server.send(method.clone(), path, &keyed, body).await,
            403,
            "{method} {path}"
        );
    }
    assert_eq!(
        server
            .get("/api/v1/system", &[("cf-connecting-ip", TUNNELLED_CLIENT)])
            .await,
        401
    );
}

/// The storage report says who may change the location, by the same decision
/// that enforces it: a relayed caller with a valid key is told it cannot, and a
/// direct local caller is told it can and does.
#[tokio::test]
async fn the_storage_location_is_changed_only_from_this_machine() {
    ensure_provider();
    let (server, ordinary) = Server::start_with_store(IpAddr::V4(Ipv4Addr::LOCALHOST), true).await;
    let storage = |headers: Vec<(&'static str, String)>| {
        let mut builder = server
            .client
            .get(format!("{}/api/v1/gateway/storage", server.base));
        for (name, value) in headers {
            builder = builder.header(name, value);
        }
        async move {
            let response = builder.send().await.expect("request");
            assert_eq!(response.status().as_u16(), 200);
            response.json::<serde_json::Value>().await.expect("json")
        }
    };

    for shape in relayed_shapes() {
        let mut headers: Vec<(&'static str, String)> =
            shape.iter().map(|(n, v)| (*n, (*v).to_owned())).collect();
        headers.push(("authorization", ordinary.clone()));
        let report = storage(headers).await;
        assert_eq!(
            report["can_change"], false,
            "a relayed caller is told it cannot change the location ({shape:?})"
        );
    }

    let local = storage(vec![]).await;
    assert_eq!(local["can_change"], true, "a direct local caller can");
    let dir = std::env::temp_dir().join(format!("lw-proxy-storage-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create the chosen directory");
    let status = server
        .send(
            reqwest::Method::PUT,
            "/api/v1/gateway/storage",
            &[],
            Some(json!({"path": dir.to_string_lossy()})),
        )
        .await;
    assert_eq!(status, 200, "a direct local caller saves the location");
    let _ = std::fs::remove_dir_all(&dir);
}

// --- A gateway with no key, DNS rebinding, and --no-local-trust -------------

/// Send a request exactly as written, with a chosen `Host`, and return the
/// status and the body. `reqwest` derives `Host` from the URL; a rebinding
/// browser's `Host` is its own name.
async fn raw(
    base: &str,
    method: &str,
    path: &str,
    host: &str,
    headers: &[(&str, &str)],
) -> (u16, serde_json::Value) {
    use std::fmt::Write as _;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let address = base.trim_start_matches("http://");
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Length: 0\r\n"
    );
    for (name, value) in headers {
        let _ = write!(request, "{name}: {value}\r\n");
    }
    request.push_str("\r\n");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write the request");
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response).await;
    let text = String::from_utf8_lossy(&response);
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|status| status.parse().ok())
        .expect("a status line");
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    // A handler's response passes through the in-flight counter, which wraps
    // its body, so it is sent chunked; a middleware refusal is not.
    let chunked = head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked");
    let body = if chunked {
        dechunk(body)
    } else {
        body.to_owned()
    };
    let body = serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
    (status, body)
}

/// The payload of an HTTP/1.1 chunked body.
fn dechunk(mut rest: &str) -> String {
    let mut payload = String::new();
    while let Some((size, after)) = rest.split_once("\r\n") {
        let size =
            usize::from_str_radix(size.split(';').next().unwrap_or("").trim(), 16).unwrap_or(0);
        if size == 0 || after.len() < size {
            break;
        }
        payload.push_str(&after[..size]);
        rest = after[size..].trim_start_matches("\r\n");
    }
    payload
}

/// A loopback gateway with no key at all: the desktop's default.
async fn keyless(trust_forwarded: bool) -> Server {
    Server::serve(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        GatewayConfig {
            trust_forwarded,
            ..GatewayConfig::default()
        },
    )
    .await
}

const EVERY_KIND_OF_PATH: &[&str] = &[
    "/health",
    "/version",
    "/props",
    "/v1/models",
    "/api/v1/system",
    "/api/v1/gateway/keys",
    "/",
];

#[tokio::test]
async fn a_keyless_gateway_refuses_anything_a_proxy_relayed() {
    ensure_provider();
    // `cloudflared tunnel --url http://127.0.0.1:11434` in front of a gateway
    // with no key: before PR #87 every internet caller was this machine and
    // needed nothing. Now every relayed request is refused, whatever it asks
    // for, and the refusal names the fix.
    let server = keyless(false).await;
    let host = server.base.trim_start_matches("http://").to_owned();
    for shape in relayed_shapes() {
        for path in EVERY_KIND_OF_PATH {
            let (status, body) = raw(&server.base, "GET", path, &host, &shape).await;
            assert_eq!(status, 403, "GET {path} {shape:?}");
            assert_eq!(
                body["error"]["code"], "proxy_requires_key",
                "{path} {shape:?}"
            );
            assert!(
                body["error"]["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("--behind-proxy")),
                "{body}"
            );
        }
    }
    // The same gateway still serves this machine, key-free, as it always has.
    for path in ["/health", "/v1/models", "/api/v1/system"] {
        let (status, _) = raw(&server.base, "GET", path, &host, &[]).await;
        assert_eq!(status, 200, "direct GET {path}");
    }
}

#[tokio::test]
async fn a_keyless_gateway_refuses_a_rebinding_page() {
    ensure_provider();
    let server = keyless(false).await;
    let port = server.base.rsplit(':').next().expect("a port").to_owned();
    let foreign = format!("attacker.example:{port}");
    let origin = format!("http://{foreign}");
    for path in EVERY_KIND_OF_PATH {
        let (status, body) = raw(&server.base, "GET", path, &foreign, &[]).await;
        assert_eq!(status, 403, "GET {path}");
        assert_eq!(body["error"]["code"], "host_not_allowed", "{path}");
    }
    // The write a rebinding page would actually make: same-origin by its own
    // reckoning, so the cross-origin guard alone would have let it through.
    let (status, body) = raw(
        &server.base,
        "POST",
        "/api/v1/gateway/keys",
        &foreign,
        &[("origin", origin.as_str())],
    )
    .await;
    assert_eq!(status, 403);
    assert_eq!(body["error"]["code"], "host_not_allowed");
    // Every name a local client really uses is still served.
    for name in [
        format!("127.0.0.1:{port}"),
        format!("localhost:{port}"),
        format!("[::1]:{port}"),
        format!("app.localhost:{port}"),
        format!("mybox:{port}"),
    ] {
        let (status, _) = raw(&server.base, "GET", "/api/v1/system", &name, &[]).await;
        assert_eq!(status, 200, "Host {name}");
    }
}

#[tokio::test]
async fn a_rebinding_page_is_another_machine_on_a_gateway_with_a_key() {
    ensure_provider();
    for trust in [false, true] {
        let (server, ordinary) =
            Server::start_with_store(IpAddr::V4(Ipv4Addr::LOCALHOST), trust).await;
        let port = server.base.rsplit(':').next().expect("a port").to_owned();
        let foreign = format!("attacker.example:{port}");
        let origin = format!("http://{foreign}");
        let (status, _) = raw(&server.base, "GET", "/api/v1/system", &foreign, &[]).await;
        assert_eq!(status, 401, "trust={trust}: panel read without a key");
        let (status, _) = raw(
            &server.base,
            "POST",
            "/api/v1/gateway/keys",
            &foreign,
            &[("origin", origin.as_str())],
        )
        .await;
        assert_eq!(status, 401, "trust={trust}: mint without a key");
        let (status, body) = raw(
            &server.base,
            "POST",
            "/api/v1/gateway/keys",
            &foreign,
            &[
                ("origin", origin.as_str()),
                ("authorization", ordinary.as_str()),
            ],
        )
        .await;
        assert_eq!(status, 403, "trust={trust}: mint with an admin key");
        assert_eq!(body["error"]["code"], "local_only");
    }
}

#[tokio::test]
async fn without_local_trust_a_loopback_caller_is_another_machine() {
    ensure_provider();
    // `--no-local-trust`: for a host reached by SSH port forwarding, a
    // TCP-mode tunnel or a VPN client, none of which add a header.
    let server = Server::serve(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        GatewayConfig {
            auth: AuthPolicy::with_static_key(KEY.into()),
            no_local_trust: true,
            manages_keys: true,
            ..GatewayConfig::default()
        },
    )
    .await;
    for path in ["/api/v1/system", "/api/v1/gateway/keys", "/v1/models"] {
        assert_eq!(server.get(path, &[]).await, 401, "GET {path} without a key");
    }
    let auth = bearer();
    let keyed = [("authorization", auth.as_str())];
    assert_eq!(server.get("/api/v1/system", &keyed).await, 200);
    for (method, path, body) in machine_only_writes() {
        assert_eq!(
            server.send(method.clone(), path, &keyed, body).await,
            403,
            "{method} {path} with the key"
        );
    }
}
