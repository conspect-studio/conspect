//! Source scope, opt-in and a detached worker over a real private socket.
mod support;
use axum::http::StatusCode;
use serde_json::json;
use support::{post_json, send, OPERATOR_TOKEN, SCOPED_TOKEN, VIEWER_TOKEN};
const ROUTE: &str = "/api/v1/speech/cam-a";

#[tokio::test]
async fn deny_unscoped_speech_and_non_admin_enrollment_before_worker_lookup() {
    let h = support::harness();
    for op in ["start", "stop", "status", "list", "enroll", "forget"] {
        for token in [SCOPED_TOKEN, VIEWER_TOKEN] {
            assert_eq!(
                send(&h.router, post_json(ROUTE, token, &json!({"op":op})))
                    .await
                    .status(),
                StatusCode::FORBIDDEN
            );
        }
    }
    for op in ["enroll", "forget"] {
        assert_eq!(
            send(
                &h.router,
                post_json(ROUTE, OPERATOR_TOKEN, &json!({"op":op}))
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        send(
            &h.router,
            post_json(ROUTE, OPERATOR_TOKEN, &json!({"op":"start"}))
        )
        .await
        .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[cfg(unix)]
#[tokio::test]
#[allow(clippy::unwrap_used, clippy::too_many_lines)]
async fn real_framing_dedup_source_fence_and_stop_clear_transcript() {
    use multiview_control::speech::{SpeechAudio, SpeechChunk};
    use std::{
        sync::{
            atomic::{AtomicU64, Ordering},
            Arc,
        },
        time::Duration,
    };
    use support::{body_json, ADMIN_TOKEN};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    struct Audio(AtomicU64);
    impl SpeechAudio for Audio {
        fn latest(&self, id: &str) -> Option<SpeechChunk> {
            assert_eq!(id, "cam-a");
            let n = self.0.fetch_add(1, Ordering::Relaxed).min(1);
            Some(SpeechChunk {
                pcm: vec![if n == 0 { 7 } else { 123 }; 48_000],
                end_ns: (1 + n) * 3_000_000_000,
            })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("speech.sock");
    let server = tokio::net::UnixListener::bind(&socket).unwrap();
    let audio = Arc::new(Audio(AtomicU64::new(0)));
    let h = support::harness_with(|s| {
        s.sources
            .create(
                "cam-a",
                multiview_control::resource_store::ResourceInput {
                    name: "camera".into(),
                    body: json!({}),
                },
            )
            .unwrap();
        s.with_speech_worker(audio.clone(), socket)
    });
    for body in [
        json!({"op":"enroll","name":"Test","pcm":"AA=="}),
        json!({"op":"enroll","consent":true,"name":"Test","pcm":"AA=="}),
        json!({"op":"start","pcm":"AAAA"}),
        json!({"op":"forget","name":""}),
    ] {
        assert_eq!(
            send(&h.router, post_json(ROUTE, ADMIN_TOKEN, &body))
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    let req = |op: &str| post_json(ROUTE, OPERATOR_TOKEN, &json!({"op":op}));
    assert_eq!(
        body_json(send(&h.router, req("status")).await).await["active"],
        false
    );
    assert_eq!(audio.0.load(Ordering::Relaxed), 0);
    assert_eq!(
        body_json(send(&h.router, req("start")).await).await["active"],
        true
    );
    let (mut conn, _) = tokio::time::timeout(Duration::from_secs(4), server.accept())
        .await
        .unwrap()
        .unwrap();
    let mut meta = vec![0; usize::try_from(conn.read_u32().await.unwrap()).unwrap()];
    conn.read_exact(&mut meta).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&meta).unwrap(),
        json!({"source":"cam-a","op":"transcribe"})
    );
    assert_eq!(conn.read_u32().await.unwrap(), 96_000);
    let mut pcm = vec![0; 96_000];
    conn.read_exact(&mut pcm).await.unwrap();
    assert!(pcm.chunks_exact(2).all(|x| x == [123, 0]));
    let reply=serde_json::to_vec(&json!({"text":"hello","speaker":"Morgan","identified":true,"score":0.89,"names":["Morgan"],"model":"test","ms":18.4,"provider":"CUDAExecutionProvider"})).unwrap();
    conn.write_u32(u32::try_from(reply.len()).unwrap())
        .await
        .unwrap();
    conn.write_all(&reply).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(650), server.accept())
            .await
            .is_err()
    );
    let status = send(&h.router, req("status")).await;
    assert_eq!(status.headers()["cache-control"], "no-store");
    let result = body_json(status).await;
    assert_eq!(result["segments"][0]["speaker"], "Morgan");
    assert_eq!(result["segments"][0]["end_ns"], "6000000000");
    assert_eq!(
        body_json(send(&h.router, req("stop")).await).await["active"],
        false
    );
    assert_eq!(
        body_json(send(&h.router, req("status")).await).await["segments"],
        json!([])
    );
}
