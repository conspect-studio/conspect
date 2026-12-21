//! `POST /api/v1/commands/restart` against the REAL `multiview run` binary:
//! the process stops gracefully, persists its Running state, and exits with
//! the restart status (75) a supervisor restarts on. The next start resumes
//! that Running state once. Non-admin callers are refused.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

struct Run(std::process::Child);

impl Drop for Run {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("[::1]:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn config(port: u16, dir: &std::path::Path) -> String {
    format!(
        r##"schema_version = 1
[canvas]
width = 64
height = 64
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
[control]
listen = "[::1]:{port}"
[[sources]]
id = "in_a"
kind = "solid"
color = "#101418"
[[cells]]
id = "cell_a"
area = "a"
[cells.source]
input_id = "in_a"
[[outputs]]
kind = "hls"
path = '{}/out.m3u8'
codec = "mpeg2video"
segment_ms = 1000
"##,
        dir.display()
    )
}

/// One raw HTTP/1.0 request; `None` while the server is not up.
fn request(port: u16, method: &str, path: &str, token: &str) -> Option<String> {
    let mut s = TcpStream::connect(("::1", port)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let req = format!(
        "{method} {path} HTTP/1.0\r\nHost: [::1]:{port}\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    s.write_all(req.as_bytes()).ok()?;
    let mut buf = String::new();
    s.read_to_string(&mut buf).ok()?;
    Some(buf)
}

fn wait_up(port: u16, child: &mut std::process::Child) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("multiview exited before serving: {status}");
        }
        if request(port, "GET", "/api/v1/auth/status", "x").is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("control plane never came up on port {port}");
}

#[test]
fn the_restart_command_exits_with_the_restart_status_and_resumes_once() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let boot = dir.path().join("multiview.toml");
    std::fs::write(&boot, config(port, dir.path())).unwrap();

    let child = Command::new(env!("CARGO_BIN_EXE_multiview"))
        .args(["run", "--software"])
        .arg(&boot)
        .env("MULTIVIEW_SUPERVISED_RESTART", "1")
        .env("MULTIVIEW_CONTROL_TOKEN", "restart-secret")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn multiview");
    let mut run = Run(child);
    let child = &mut run.0;
    wait_up(port, child);

    // A wrong credential is refused and the engine keeps running.
    let denied = request(port, "POST", "/api/v1/commands/restart", "admin.wrong").unwrap();
    assert!(
        denied.starts_with("HTTP/1.0 401") || denied.starts_with("HTTP/1.1 401"),
        "{denied}"
    );
    assert!(
        child.try_wait().unwrap().is_none(),
        "a refused restart must not stop the engine"
    );

    let accepted = request(
        port,
        "POST",
        "/api/v1/commands/restart",
        "admin.restart-secret",
    )
    .unwrap();
    assert!(accepted.contains(" 202 "), "restart accepted: {accepted}");

    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "multiview did not exit after the restart request"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(
        status.code(),
        Some(75),
        "exit status a supervisor restarts on"
    );
    let state_dir = dir.path().join(".multiview");
    assert!(
        state_dir.join("active.toml").exists(),
        "Running state persisted on the way out"
    );
    assert!(
        state_dir.join("restart-resume-v1").exists(),
        "one-shot resume marker left"
    );

    // The next start (start = "boot" by default) resumes once, and consumes the marker.
    let again = Command::new(env!("CARGO_BIN_EXE_multiview"))
        .args(["run", "--software"])
        .arg(&boot)
        .env_remove("MULTIVIEW_SUPERVISED_RESTART")
        .env("MULTIVIEW_CONTROL_TOKEN", "restart-secret")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn multiview again");
    let mut resumed = Run(again);
    wait_up(port, &mut resumed.0);
    let model = request(
        port,
        "GET",
        "/api/v1/config/boot-model",
        "admin.restart-secret",
    )
    .unwrap();
    assert!(
        model.contains("\"resumed\":true"),
        "the restarted run resumed: {model}"
    );
    assert!(
        !state_dir.join("restart-resume-v1").exists(),
        "marker consumed"
    );
    let unavailable = request(
        port,
        "POST",
        "/api/v1/commands/restart",
        "admin.restart-secret",
    )
    .unwrap();
    assert!(unavailable.contains(" 503 "), "{unavailable}");
    assert!(resumed.0.try_wait().unwrap().is_none());
}
