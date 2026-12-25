//! The real control-plane wiring in the layout production uses: `[network]
//! mode = "direct"` with a static certificate and no `[network.tls]`. Shared by
//! `oauth_door` and `oauth_isolation`.

use std::net::SocketAddr;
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
path = "@DIR@/hls/index.m3u8"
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

/// A running control plane with a front door on a static certificate.
pub(crate) struct Run {
    front_door: Option<multiview_cli::frontdoor::FrontDoorRun>,
    pub(crate) door: SocketAddr,
    admin: SocketAddr,
    pub(crate) state: multiview_control::AppState,
    playlist: (std::path::PathBuf, String),
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Run {
    /// Start on fresh ports. A busy port (another process took it between the
    /// probe and the bind) is tried again.
    pub(crate) async fn start(dir: &Path, control_tls: bool) -> Self {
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
                "{BASE}\n[network]\nmode = \"direct\"\nbind = \"[::]\"\nhttps_port = {}\n\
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
            let text = text.replace("@DIR@", dir.to_str().unwrap());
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
        let mount = multiview_cli::control::hls_mounts(&config).remove(0);
        let playlist = (
            mount.dir.join("index.m3u8"),
            format!("{}/index.m3u8", mount.route),
        );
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
        let (admin, server, state) = Box::pin(multiview_cli::control::bind_and_serve_with_moq(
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
            state,
            playlist,
            shutdown: Some(shutdown),
            server,
        }
    }

    pub(crate) async fn stop(mut self) {
        let _ = self.shutdown.take().unwrap().send(());
        let _ = tokio::time::timeout(TIMEOUT, &mut self.server).await;
        if let Some(door) = self.front_door.take() {
            door.shutdown().await;
        }
    }

    /// Write the output's playlist, as the segmenter would; returns its path
    /// on the door.
    pub(crate) fn write_playlist(&self) -> String {
        std::fs::create_dir_all(self.playlist.0.parent().unwrap()).unwrap();
        std::fs::write(&self.playlist.0, "#EXTM3U\n").unwrap();
        self.playlist.1.clone()
    }

    pub(crate) fn door_url(&self) -> String {
        format!("https://[::1]:{}", self.door.port())
    }

    pub(crate) fn admin_url(&self, tls: bool) -> String {
        format!("http{}://{}", if tls { "s" } else { "" }, self.admin)
    }

    /// One HTTP/3 GET on the same front door.
    pub(crate) async fn h3_status(&self, path: &str) -> u16 {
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

/// An HTTPS client that keeps redirects, from `address` if given.
pub(crate) fn client_from(address: Option<std::net::IpAddr>) -> reqwest::Client {
    reqwest::Client::builder()
        .local_address(address)
        .danger_accept_invalid_certs(true)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(TIMEOUT)
        .build()
        .unwrap()
}

/// The status of one GET over TCP.
pub(crate) async fn status(base: &str, path: &str) -> u16 {
    let response = client_from(None).get(format!("{base}{path}")).send().await;
    response.unwrap().status().as_u16()
}
