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
    for invalid in [
        json!({"op":"inspect", "skip_ocr":true, "save":true}),
        json!({"op":"inspect", "skip_ocr":true, "fields":true}),
        json!({"op":"search", "skip_ocr":true}),
    ] {
        assert_eq!(
            send(&h.router, post_json(path, OPERATOR_TOKEN, &invalid))
                .await
                .status(),
            StatusCode::BAD_REQUEST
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

#[cfg(unix)]
mod progressive {
    use super::*;
    use axum::http::header::ACCEPT;
    use base64::Engine as _;
    use http_body_util::BodyExt;
    use multiview_control::preview::PreviewProvider;
    use std::{sync::Arc, time::Duration};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const FORMAT: &str = "application/vnd.conspect.inspection.v1";
    const JPEG: &[u8] = b"\xff\xd8exact picture\xff\xd9";
    const ROUTE: &str = "/api/v1/vision/cam-a";
    struct Picture;
    impl PreviewProvider for Picture {
        fn program_jpeg(&self, _: u8) -> Option<Vec<u8>> {
            None
        }
        fn input_jpeg(&self, _: &str, _: u8) -> Option<Vec<u8>> {
            None
        }
        fn input_ids(&self) -> Vec<String> {
            vec!["cam-a".into()]
        }
        fn vision_picture(&self, _: &str) -> Option<(Vec<u8>, i64, Option<u64>)> {
            Some((JPEG.to_vec(), 123, Some(7)))
        }
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn exact_frame_precedes_worker_reply_and_legacy_json_still_works() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let h =
            support::harness_with(|s| s.with_vision_socket(path).with_preview(Arc::new(Picture)));
        for (progressive, fail) in [(true, false), (true, true), (false, false)] {
            let mut req = post_json(ROUTE, OPERATOR_TOKEN, &json!({"op":"inspect"}));
            if progressive {
                req.headers_mut().insert(ACCEPT, FORMAT.parse().unwrap());
            }
            let router = h.router.clone();
            let client = tokio::spawn(async move { send(&router, req).await });
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut metadata = vec![0; usize::try_from(socket.read_u32().await.unwrap()).unwrap()];
            let mut jpeg = vec![0; usize::try_from(socket.read_u32().await.unwrap()).unwrap()];
            socket.read_exact(&mut metadata).await.unwrap();
            socket.read_exact(&mut jpeg).await.unwrap();
            assert_eq!(jpeg, JPEG);
            let reply: &[u8] = if fail {
                br#"{"error":"busy"}"#
            } else {
                br#"{"source":"cam-a","pts_ns":"123"}"#
            };
            let mut client = Some(client);
            let mut body = None;
            if progressive {
                let res = tokio::time::timeout(Duration::from_secs(2), client.take().unwrap())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(res.headers()["content-type"], FORMAT);
                assert_eq!(res.headers()["cache-control"], "no-store");
                let mut stream = res.into_body();
                let mut prefix = Vec::new();
                while prefix.len() < JPEG.len() + 4 {
                    let frame = tokio::time::timeout(Duration::from_secs(2), stream.frame())
                        .await
                        .unwrap()
                        .unwrap()
                        .unwrap();
                    prefix.extend_from_slice(frame.data_ref().unwrap());
                }
                assert_eq!(
                    prefix,
                    [&u32::try_from(JPEG.len()).unwrap().to_be_bytes()[..], JPEG].concat()
                );
                assert_eq!(
                    send(
                        &h.router,
                        post_json(ROUTE, OPERATOR_TOKEN, &json!({"op":"inspect"}))
                    )
                    .await
                    .status(),
                    StatusCode::TOO_MANY_REQUESTS
                );
                body = Some(stream);
            }
            socket
                .write_u32(u32::try_from(reply.len()).unwrap())
                .await
                .unwrap();
            socket.write_all(reply).await.unwrap();
            if let Some(stream) = body {
                let rest = stream.collect().await.unwrap().to_bytes();
                assert_eq!(
                    usize::try_from(u32::from_be_bytes(rest[..4].try_into().unwrap())).unwrap(),
                    rest.len() - 4
                );
                let value: serde_json::Value = serde_json::from_slice(&rest[4..]).unwrap();
                assert_eq!(
                    value,
                    if fail {
                        json!({"status":429})
                    } else {
                        json!({"source":"cam-a","pts_ns":"123"})
                    }
                );
            } else {
                let res = client.unwrap().await.unwrap();
                let value: serde_json::Value =
                    serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes())
                        .unwrap();
                assert_eq!(
                    value["jpeg"],
                    base64::engine::general_purpose::STANDARD.encode(JPEG)
                );
            }
        }
    }
}
