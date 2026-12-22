//! Router, auth and Lavalink's error body.

pub mod guard;
pub mod model;
mod rest;
mod ws;

use std::{
    sync::Arc,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    Json, Router,
    extract::{ConnectInfo, Request, State},
    http::{
        HeaderValue, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, patch, post},
};
use guard::Login;
use subtle::ConstantTimeEq;

use crate::{
    config::Config,
    metrics::Metrics,
    session::Sessions,
    source::{Sources, applemusic::AppleMusic},
};

/// Wavelink refuses to talk to anything that isn't 4.x
pub const LAVALINK_VERSION: &str = "4.2.2";

pub struct AppState {
    pub config: Config,
    pub started: Instant,
    pub sessions: Sessions,
    pub sources: Arc<Sources>,
    /// Also one of `sources`, but it answers for covers too.
    pub apple: Arc<AppleMusic>,
    pub metrics: Metrics,
}

impl AppState {
    pub fn with_sources(config: Config, sources: Sources, apple: Arc<AppleMusic>) -> AppState {
        AppState {
            config,
            started: Instant::now(),
            sessions: Sessions::new(),
            sources: Arc::new(sources),
            apple,
            metrics: Metrics::default(),
        }
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// Lavalink's error body.
pub fn error(status: StatusCode, message: &str, path: &str) -> Response {
    let body = model::ErrorBody {
        timestamp: now_ms(),
        status: status.as_u16(),
        error: status.canonical_reason().unwrap_or_default().to_string(),
        message: message.to_string(),
        path: path.to_string(),
    };
    (status, Json(body)).into_response()
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        // Lavalink sends this exact content type
        .route("/version", get(|| async { ([(CONTENT_TYPE, "text/plain;charset=ISO-8859-1")], LAVALINK_VERSION) }))
        .route("/v4/info", get(rest::info))
        .route("/v4/stats", get(rest::stats))
        .route("/v4/loadtracks", get(rest::load_tracks))
        .route("/v4/decodetrack", get(rest::decode_track))
        .route("/v4/decodetracks", post(rest::decode_tracks))
        .route("/v4/lyrics", get(rest::lyrics))
        .route("/v4/motion", get(rest::motion))
        .route("/v4/sessions/{session}/players/{guild}/track/lyrics", get(rest::player_lyrics))
        .route("/v4/websocket", get(ws::websocket))
        .route("/v4/sessions/{session}", patch(rest::update_session))
        .route("/v4/sessions/{session}/players", get(rest::players))
        .route(
            "/v4/sessions/{session}/players/{guild}",
            get(rest::player).patch(rest::update_player).delete(rest::destroy_player),
        )
        .fallback(rest::not_found)
        .layer(middleware::from_fn_with_state(state.clone(), auth))
        .layer(middleware::from_fn(access))
        .with_state(state)
}

/// Logs every request at `debug`.
async fn access(request: Request, next: Next) -> Response {
    let (method, path, started) = (request.method().clone(), request.uri().path().to_string(), Instant::now());
    let response = next.run(request).await;
    let ms = started.elapsed().as_millis() as u64;
    tracing::debug!(%method, path, status = response.status().as_u16(), ms, "request");
    response
}

async fn auth(State(state): State<Arc<AppState>>, request: Request, next: Next) -> Response {
    let login = request.extensions().get::<ConnectInfo<Login>>().cloned();
    let given = request.headers().get(AUTHORIZATION).map(|v| v.as_bytes().to_vec());
    let mut response = match given {
        Some(given) if bool::from(given.ct_eq(state.config.password.as_bytes())) => {
            if let Some(ConnectInfo(login)) = login {
                login.done();
            }
            next.run(request).await
        }
        // Same as Lavalink: 403 for a wrong password, 401 for a missing one
        Some(_) => StatusCode::FORBIDDEN.into_response(),
        None => StatusCode::UNAUTHORIZED.into_response(),
    };
    response.headers_mut().insert("Lavalink-Api-Version", HeaderValue::from_static("4"));
    response
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::source::youtube::YouTube;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    pub fn state() -> Arc<AppState> {
        let config = Config::from_env(|k| (k == "JADE_PASSWORD").then(|| "pw".to_string())).unwrap();
        Arc::new(AppState::with_sources(config, Sources::new(vec![Arc::new(YouTube::new())]), apple()))
    }

    /// Nothing listens there.
    pub fn apple() -> Arc<AppleMusic> {
        Arc::new(AppleMusic::with_endpoints("http://127.0.0.1:1".into(), "http://127.0.0.1:1/".into()))
    }

    pub async fn call(request: Request<Body>) -> (StatusCode, String) {
        call_on(router(state()), request).await
    }

    /// Like `call`, but on a router the test already holds.
    pub async fn call_on(router: Router, request: Request<Body>) -> (StatusCode, String) {
        let response = router.oneshot(request).await.unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    pub fn get(path: &str, auth: Option<&str>) -> Request<Body> {
        let mut request = Request::get(path);
        if let Some(auth) = auth {
            request = request.header("Authorization", auth);
        }
        request.body(Body::empty()).unwrap()
    }

    pub fn post(path: &str, auth: Option<&str>, json: serde_json::Value) -> Request<Body> {
        let mut request = Request::post(path).header("Content-Type", "application/json");
        if let Some(auth) = auth {
            request = request.header("Authorization", auth);
        }
        request.body(Body::from(json.to_string())).unwrap()
    }

    #[tokio::test]
    async fn version_with_the_password() {
        assert_eq!(call(get("/version", Some("pw"))).await, (StatusCode::OK, "4.2.2".to_string()));
        let response = router(state()).oneshot(get("/version", Some("pw"))).await.unwrap();
        assert_eq!(response.headers()["content-type"], "text/plain;charset=ISO-8859-1");
    }

    #[tokio::test]
    async fn no_password_is_401_with_no_body() {
        assert_eq!(call(get("/version", None)).await, (StatusCode::UNAUTHORIZED, String::new()));
    }

    #[tokio::test]
    async fn wrong_password_is_403_with_no_body() {
        assert_eq!(call(get("/version", Some("pw2"))).await, (StatusCode::FORBIDDEN, String::new()));
        assert_eq!(call(get("/version", Some("p"))).await, (StatusCode::FORBIDDEN, String::new()));
    }

    #[tokio::test]
    async fn every_answer_names_the_api_version() {
        for (path, auth) in
            [("/version", Some("pw")), ("/version", None), ("/version", Some("no")), ("/v4/nope", Some("pw"))]
        {
            let response = router(state()).oneshot(get(path, auth)).await.unwrap();
            assert_eq!(response.headers().get("lavalink-api-version").unwrap(), "4", "{path} {auth:?}");
        }
    }
}
