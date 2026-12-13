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
        let state = Arc::new(GatewayState::new(
            Arc::new(MockBackend::default()),
            lightweight_gateway::catalog::shared(None),
            GatewayConfig {
                auth: AuthPolicy::with_static_key(KEY.into()),
                trust_forwarded,
                manages_keys: true,
                ..GatewayConfig::default()
            },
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
