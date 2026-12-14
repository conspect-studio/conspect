//! No inference or metadata access before per-input authorization.
mod support;
use axum::http::StatusCode;
use serde_json::json;
use support::{harness, post_json, send, OPERATOR_TOKEN, SCOPED_TOKEN, VIEWER_TOKEN};

#[tokio::test]
async fn vision_fails_closed_before_sampling_or_retrieval() {
    let h = harness();
    let path = "/api/v1/vision/cam-a";
    for request in [
        json!({"op":"inspect"}),
        json!({"op":"search"}),
        json!({"op":"get","id":1}),
        json!({"op":"clear"}),
        json!({"op":"save","token":"fake"}),
    ] {
        assert_eq!(
            send(&h.router, post_json(path, SCOPED_TOKEN, &request))
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    for op in ["inspect", "clear", "save"] {
        assert_eq!(
            send(&h.router, post_json(path, VIEWER_TOKEN, &json!({"op":op})))
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        send(
            &h.router,
            post_json(path, OPERATOR_TOKEN, &json!({"op":"search"}))
        )
        .await
        .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        send(
            &h.router,
            post_json(
                path,
                OPERATOR_TOKEN,
                &json!({"op":"search","query":"a".repeat(513)})
            )
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
}

#[cfg(unix)]
#[tokio::test]
#[allow(clippy::unwrap_used)]
async fn disconnected_client_does_not_release_a_native_job_or_lose_its_audit() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("worker.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let mut audit = None;
    let h = support::harness_with(|s| {
        audit = Some(std::sync::Arc::clone(&s.audit));
        s.with_vision_socket(path)
    });
    let route = "/api/v1/vision/cam-a";
    let router = h.router.clone();
    let client = tokio::spawn(async move {
        send(
            &router,
            post_json(
                route,
                OPERATOR_TOKEN,
                &json!({"op":"save","token":"pending"}),
            ),
        )
        .await
    });
    let (mut socket, _) =
        tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
    let n = socket.read_u32().await.unwrap();
    assert_eq!(socket.read_u32().await.unwrap(), 0);
    let mut buf = vec![0; usize::try_from(n).unwrap()];
    socket.read_exact(&mut buf).await.unwrap();
    let payload: serde_json::Value = serde_json::from_slice(&buf).unwrap();
    assert_eq!(payload.get("source"), Some(&json!("cam-a")));
    client.abort();
    let _ = client.await;
    assert_eq!(
        send(
            &h.router,
            post_json(route, OPERATOR_TOKEN, &json!({"op":"search"}))
        )
        .await
        .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    let reply = br#"{"source":"cam-a","id":1}"#;
    socket
        .write_u32(u32::try_from(reply.len()).unwrap())
        .await
        .unwrap();
    socket.write_all(reply).await.unwrap();
    let audit = audit.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while audit.list(Some("cam-a")).unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}
