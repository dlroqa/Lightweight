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

#[tokio::test]
async fn without_proxy_trust_a_forwarded_header_changes_nothing() {
    ensure_provider();
    // A gateway not started behind a proxy never reads the header, so a local
    // client that happens to send one is still this machine.
    let server = Server::start(IpAddr::V4(Ipv4Addr::LOCALHOST), false).await;
    let forwarded = [("cf-connecting-ip", TUNNELLED_CLIENT)];
    for path in ["/api/v1/system", "/api/v1/logs", "/api/v1/conversations"] {
        assert_ne!(server.get(path, &forwarded).await, 401, "GET {path}");
    }
    assert_ne!(
        server
            .send(
                reqwest::Method::POST,
                "/api/v1/chat/completions",
                &forwarded,
                Some(chat_body()),
            )
            .await,
        401
    );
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
    // Without proxy trust a local client that happens to send a forwarding
    // header is still this machine, exactly as before.
    let (server, _) = Server::start_with_store(IpAddr::V4(Ipv4Addr::LOCALHOST), false).await;
    let status = server
        .send(
            reqwest::Method::POST,
            "/api/v1/gateway/keys",
            &[
                ("cf-connecting-ip", TUNNELLED_CLIENT),
                ("x-forwarded-for", "192.0.2.1"),
            ],
            Some(json!({"name": "local"})),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "untrusted header changed a local mint: {status}"
    );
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
