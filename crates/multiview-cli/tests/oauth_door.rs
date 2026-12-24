//! Browser sign-in for MCP clients (#1072) through the real wiring, in the
//! layout production uses: `[network] mode = "direct"` with a static
//! `cert_file` / `key_file` and no `[network.tls]`.
//!
//! * the TCP door and the HTTP/3 door serve the front-door router: OAuth and
//!   the 401 challenge are there;
//! * the `[control]` listener, plain or with `[control.tls]`, serves the admin
//!   router: every OAuth path is 404 and the challenge is plain `Bearer`;
//! * every other route answers the same on both;
//! * connected apps are stored beside the configuration, and an unusable
//!   store turns off sign-in only.
#![cfg(all(feature = "tls", feature = "catalogue", unix))]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use multiview_config::{MultiviewConfig, StartMode};
use multiview_control::boot_model::BootModel;
use multiview_control::EngineStateSnapshot;
use multiview_engine::EnginePublisher;
use multiview_events::Event;

const TIMEOUT: Duration = Duration::from_secs(15);

const BASE: &str = r##"
schema_version = 1
[canvas]
width = 320
height = 180
fps = "25/1"
pixel_format = "nv12"
background = "#101014"
[canvas.color]
profile = "sdr-bt709-limited"
[layout]
kind = "grid"
columns = ["1fr"]
rows = ["1fr"]
areas = ["a"]
[[sources]]
id = "in_a"
kind = "bars"
[[cells]]
id = "cell_a"
area = "a"
[cells.source]
input_id = "in_a"
[[outputs]]
kind = "hls"
path = "/tmp/conspect-oauth-door-test/index.m3u8"
codec = "mpeg2video"
segment_ms = 1000
"##;

fn free_tcp() -> u16 {
    let listener = std::net::TcpListener::bind("[::1]:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn free_udp() -> u16 {
    let socket = std::net::UdpSocket::bind("[::1]:0").unwrap();
    socket.local_addr().unwrap().port()
}

struct Run {
    front_door: Option<multiview_cli::frontdoor::FrontDoorRun>,
    door: SocketAddr,
    admin: SocketAddr,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Run {
    /// Start on fresh ports. A busy port (another process took it between the
    /// probe and the bind) is tried again.
    async fn start(dir: &Path, control_tls: bool) -> Self {
        let pair = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
        std::fs::write(&cert, pair.cert.pem()).unwrap();
        std::fs::write(&key, pair.signing_key.serialize_pem()).unwrap();
        let files = format!(
            "cert_file = \"{}\"\nkey_file = \"{}\"\n",
            cert.display(),
            key.display()
        );
        for _ in 0..5 {
            let mut text = format!(
                "{BASE}\n[network]\nmode = \"direct\"\nbind = \"[::1]\"\nhttps_port = {}\n\
                 tcp_port = {}\nhttp_redirect_port = 0\npublic_host = \"door.example.org\"\n{files}",
                free_udp(),
                free_tcp()
            );
            if control_tls {
                text.push_str(
                    "[control]\nlisten = \"[::1]:0\"\n[control.tls]\nmode = \"static\"\n",
                );
                text.push_str(&files);
            }
            let config = MultiviewConfig::load_from_toml(&text).unwrap();
            config.validate().unwrap();
            if let Some(front_door) = multiview_cli::frontdoor::FrontDoorRun::start(&config) {
                if front_door.tcp_local_addr().is_some() {
                    return Self::serve(dir, config, front_door).await;
                }
                front_door.shutdown().await;
            }
        }
        panic!("no free ports for the front door");
    }

    async fn serve(
        dir: &Path,
        config: MultiviewConfig,
        front_door: multiview_cli::frontdoor::FrontDoorRun,
    ) -> Self {
        let door = front_door.tcp_local_addr().unwrap();
        let boot = Arc::new(BootModel::new(
            dir.join("multiview.toml"),
            config.clone(),
            config.clone(),
            StartMode::Boot,
            false,
            None,
        ));
        let (commands, _commands) = multiview_control::command_bus(8);
        let (shutdown, stopped) = tokio::sync::oneshot::channel::<()>();
        let (admin, server, _state) = Box::pin(multiview_cli::control::bind_and_serve_with_moq(
            "[::1]:0",
            &config,
            Arc::new(EnginePublisher::<EngineStateSnapshot, Event>::new(64)),
            commands,
            multiview_control::no_preview(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            multiview_control::LiveApplyCaps::default(),
            multiview_control::LiveSourceCapability::synthetic_only(),
            Some(boot),
            None,
            None,
            #[cfg(feature = "ffmpeg")]
            None,
            #[cfg(feature = "moq-output")]
            None,
            #[cfg(feature = "moq-output")]
            None,
            Some(&front_door),
            async move {
                let _ = stopped.await;
            },
        ))
        .await
        .expect("bind + serve");
        Self {
            front_door: Some(front_door),
            door,
            admin,
            shutdown: Some(shutdown),
            server,
        }
    }

    async fn stop(mut self) {
        let _ = self.shutdown.take().unwrap().send(());
        let _ = tokio::time::timeout(TIMEOUT, &mut self.server).await;
        if let Some(door) = self.front_door.take() {
            door.shutdown().await;
        }
    }

    fn door_url(&self) -> String {
        format!("https://{}", self.door)
    }

    fn admin_url(&self, tls: bool) -> String {
        format!("http{}://{}", if tls { "s" } else { "" }, self.admin)
    }

    /// One HTTP/3 GET on the same front door.
    async fn h3_status(&self, path: &str) -> u16 {
        let run = self.front_door.as_ref().unwrap();
        let started = std::time::Instant::now();
        while !run.h3_running() {
            assert!(started.elapsed() < TIMEOUT, "the h3 endpoint never came up");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let mut client = multiview_h3::client::Client::connect(
            "[::1]:0".parse().unwrap(),
            SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, run.local_addr().port())),
            "localhost",
            multiview_h3::client::insecure_client_config(
                Arc::new(rustls::crypto::aws_lc_rs::default_provider()),
                b"h3",
            )
            .unwrap(),
            TIMEOUT,
        )
        .await
        .unwrap();
        let request = multiview_h3::client::request(http::Method::GET, "localhost", path).unwrap();
        let (response, _) = client.fetch(request, &[], TIMEOUT).await.unwrap();
        response.status().as_u16()
    }
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(TIMEOUT)
        .build()
        .unwrap()
}

async fn status(base: &str, path: &str) -> u16 {
    let response = http_client().get(format!("{base}{path}")).send().await;
    response.unwrap().status().as_u16()
}

/// The 401 challenge of an anonymous MCP call.
async fn challenge(base: &str) -> String {
    let response = http_client()
        .post(format!("{base}/mcp"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 401);
    let header = response.headers().get("www-authenticate").unwrap();
    header.to_str().unwrap().to_owned()
}

/// Paths of browser sign-in, with the front door's answer to a bare GET.
const SIGN_IN: [(&str, u16); 6] = [
    ("/.well-known/oauth-protected-resource", 200),
    ("/.well-known/oauth-protected-resource/mcp", 200),
    ("/.well-known/oauth-authorization-server", 200),
    ("/oauth/authorize", 400),
    ("/oauth/token", 405),
    ("/oauth/revoke", 405),
];

const SHARED: [&str; 14] = [
    "/",
    "/docs",
    "/asyncapi.json",
    "/api/v1/openapi.json",
    "/api/v1/auth/status",
    "/api/v1/health",
    "/api/v1/sources",
    "/api/v1/connected-apps",
    "/api/v1/tls/status",
    "/tls-setup",
    "/mcp/server-card",
    "/.well-known/api-catalog",
    "/x-nmos/node/v1.3/self",
    "/hls/none/index.m3u8",
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_front_door_serves_sign_in() {
    for control_tls in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let run = Run::start(dir.path(), control_tls).await;
        let (door, admin) = (run.door_url(), run.admin_url(control_tls));
        for (path, expected) in SIGN_IN {
            assert_eq!(status(&door, path).await, expected, "door {path}");
            assert_eq!(run.h3_status(path).await, expected, "h3 {path}");
            assert_eq!(status(&admin, path).await, 404, "admin {path}");
        }
        for path in SHARED {
            let expected = status(&admin, path).await;
            assert_eq!(status(&door, path).await, expected, "door {path}");
            assert_eq!(run.h3_status(path).await, expected, "h3 {path}");
        }
        assert!(challenge(&door).await.contains("resource_metadata="));
        assert_eq!(challenge(&admin).await, "Bearer");
        run.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_store_sits_beside_the_configuration_and_fails_closed_alone() {
    let dir = tempfile::tempdir().unwrap();
    let run = Run::start(dir.path(), false).await;
    let store = dir.path().join(".multiview/oauth");
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&store), 0o700);
    assert_eq!(mode(&store.join("grants.json")), 0o600);
    run.stop().await;

    std::fs::write(store.join("grants.json"), "corrupt").unwrap();
    let run = Run::start(dir.path(), false).await;
    let door = run.door_url();
    for (path, _) in SIGN_IN {
        assert_eq!(status(&door, path).await, 404, "{path}");
    }
    assert_eq!(challenge(&door).await, "Bearer");
    assert_eq!(status(&door, "/api/v1/auth/status").await, 200);
    run.stop().await;
    let kept = std::fs::read_to_string(store.join("grants.json")).unwrap();
    assert_eq!(kept, "corrupt", "the file is left for the operator");
}
