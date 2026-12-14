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
