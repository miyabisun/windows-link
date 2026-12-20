//! `GET /version` and `POST /update/check`.

use std::{sync::Arc, time::Duration};

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::json;
use tracing::info;

use super::{Outcome, Updater};

/// Time for the response to reach the caller before the process exits.
const RESTART_DELAY: Duration = Duration::from_millis(500);

pub fn router(updater: Arc<Updater>) -> Router {
    Router::new()
        .route("/version", get(version))
        .route("/update/check", post(check))
        .with_state(updater)
}

async fn version(State(updater): State<Arc<Updater>>) -> Json<serde_json::Value> {
    Json(json!({ "version": updater.current().to_string() }))
}

/// Check now instead of waiting for the hourly check. When a newer version is
/// installed, the response is sent first and the server then restarts into it.
async fn check(State(updater): State<Arc<Updater>>) -> Response {
    let worker = updater.clone();
    let current = updater.current().to_string();
    match tokio::task::spawn_blocking(move || worker.check()).await {
        Ok(Ok(Outcome::UpToDate { latest })) => Json(json!({
            "result": "up_to_date", "current": current, "latest": latest.to_string()
        }))
        .into_response(),
        Ok(Ok(Outcome::NoRelease)) => Json(json!({
            "result": "no_release", "current": current
        }))
        .into_response(),
        Ok(Ok(Outcome::Skipped { reason })) => Json(json!({
            "result": "skipped", "current": current, "reason": reason
        }))
        .into_response(),
        Ok(Ok(Outcome::Restarting { latest })) => {
            info!(%latest, "installed a new version");
            tokio::spawn(async move {
                tokio::time::sleep(RESTART_DELAY).await;
                updater.restart();
            });
            Json(json!({
                "result": "restarting", "current": current, "latest": latest.to_string()
            }))
            .into_response()
        }
        Ok(Err(message)) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": "update", "message": message })),
        )
            .into_response(),
        Err(join) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "internal", "message": join.to_string() })),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::Arc,
        thread,
    };

    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use super::router;
    use crate::update::{Updater, Version};

    fn serve_feed(response: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(response.as_bytes());
        });
        format!("http://{addr}/miyabisun/windows-link")
    }

    #[tokio::test]
    async fn update_check_returns_no_release_on_404_and_releases_redirect() {
        for response_text in [
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 302 Found\r\nLocation: /miyabisun/windows-link/releases\r\nContent-Length: 0\r\n\r\n",
        ] {
            let feed = serve_feed(response_text);
            let app = router(Arc::new(Updater::for_test(feed, Version(0, 1, 62))));
            let response = app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/update/check")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "unpublished release should not return 502"
            );
            let body = to_bytes(response.into_body(), 1 << 16).await.unwrap();
            let value: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                value,
                json!({ "result": "no_release", "current": "0.1.62" }),
                "API should report no_release"
            );
        }
    }
}
