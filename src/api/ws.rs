//! `GET /v4/websocket`.

use std::{sync::Arc, time::Duration};

use axum::{
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, HeaderValue, StatusCode, Uri},
    response::Response,
};
use tokio::time::{Instant, interval_at};

use super::{AppState, error, rest::stats_json};
use crate::session::{Outgoing, Session};

const STATS_EVERY: Duration = Duration::from_secs(60);

pub async fn websocket(
    State(state): State<Arc<AppState>>,
    uri: Uri,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let Some(user_id) = header("User-Id").and_then(|id| id.parse::<u64>().ok()) else {
        return error(StatusCode::BAD_REQUEST, "the User-Id header must be the bot's id", uri.path());
    };

    // only resume a session that asked for it and has lost its socket
    let resumed =
        header("Session-Id").and_then(|id| state.sessions.get(id)).filter(|s| s.resumable() && s.user_id() == user_id);
    let (session, was_resumed) = match resumed {
        Some(session) => (session, true),
        None => (state.sessions.create(user_id), false),
    };
    // Attach before the upgrade finishes so nobody else can grab the session
    let socket_id = session.attach();
    tracing::info!(
        session = session.id(),
        user_id,
        resumed = was_resumed,
        client = header("Client-Name"),
        "client connected"
    );

    let failed = session.clone();
    let mut response = upgrade
        // the handshake never finished, let go of the session
        .on_failed_upgrade(move |_| failed.detach(socket_id))
        .on_upgrade(move |socket| serve(socket, state, session, socket_id, was_resumed));
    let headers = response.headers_mut();
    headers.insert("Session-Resumed", HeaderValue::from_static(if was_resumed { "true" } else { "false" }));
    response
}

async fn serve(mut socket: WebSocket, state: Arc<AppState>, session: Arc<Session>, socket_id: u64, resumed: bool) {
    let mut stats = interval_at(Instant::now() + STATS_EVERY, STATS_EVERY);
    // `ready` has to go out before anything queued while the client was away
    let mut next = Some(Outgoing::Ready { resumed, session_id: session.id().to_string() });
    loop {
        if let Some(message) = next.take() {
            if socket.send(Message::Text(message.frame().to_string().into())).await.is_err() {
                break;
            }
            continue;
        }
        tokio::select! {
            message = session.recv(socket_id) => match message {
                Some(message) => next = Some(message),
                None => break,
            },
            _ = stats.tick() => next = Some(Outgoing::Stats(stats_json(&state))),
            incoming = socket.recv() => match incoming {
                // clients only send pings, and axum answers those
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
        }
    }
    tracing::info!(session = session.id(), "client disconnected");
    session.detach(socket_id);
}

#[cfg(test)]
mod tests {
    use std::{net::SocketAddr, sync::Arc, time::Duration};

    use axum::http::StatusCode;
    use futures_util::StreamExt;
    use serde_json::{Value, json};
    use tokio_tungstenite::{
        connect_async,
        tungstenite::{self, client::IntoClientRequest},
    };
    use tower::ServiceExt;

    use crate::{
        api::{AppState, router, tests::state},
        session::Outgoing,
    };

    type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

    async fn serve() -> (SocketAddr, Arc<AppState>) {
        let state = state();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(axum::serve(listener, router(state.clone())).into_future());
        (address, state)
    }

    async fn connect(address: SocketAddr, headers: &[(&'static str, &str)]) -> Result<Socket, tungstenite::Error> {
        let mut request = format!("ws://{address}/v4/websocket").into_client_request().unwrap();
        for (name, value) in headers {
            request.headers_mut().insert(*name, value.parse().unwrap());
        }
        connect_async(request).await.map(|(socket, _)| socket)
    }

    async fn frame(socket: &mut Socket) -> Value {
        let message = tokio::time::timeout(Duration::from_secs(2), socket.next()).await.unwrap().unwrap().unwrap();
        serde_json::from_str(message.to_text().unwrap()).unwrap()
    }

    fn status(result: Result<Socket, tungstenite::Error>) -> StatusCode {
        match result {
            Err(tungstenite::Error::Http(response)) => response.status(),
            other => panic!("expected an HTTP error, got {:?}", other.map(|_| "a socket")),
        }
    }

    /// Wait up to a second for `check` to hold.
    async fn eventually(check: impl Fn() -> bool) {
        for _ in 0..100 {
            if check() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never happened");
    }

    const BASE: [(&str, &str); 3] = [("Authorization", "pw"), ("User-Id", "1"), ("Client-Name", "test")];

    #[tokio::test]
    async fn ready_then_resume_replays_what_was_missed() {
        let (address, state) = serve().await;
        let mut socket = connect(address, &BASE).await.unwrap();
        let ready = frame(&mut socket).await;
        assert_eq!((&ready["op"], &ready["resumed"]), (&json!("ready"), &json!(false)));
        let id = ready["sessionId"].as_str().unwrap().to_string();

        let patch = axum::http::Request::patch(format!("/v4/sessions/{id}"))
            .header("Authorization", "pw")
            .header("Content-Type", "application/json")
            .body(axum::body::Body::from(json!({"resuming": true, "timeout": 60}).to_string()))
            .unwrap();
        let (code, body) = crate::api::tests::call_on(router(state.clone()), patch).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), json!({"resuming": true, "timeout": 60}));

        drop(socket);
        let session = state.sessions.get(&id).unwrap();
        eventually(|| session.resumable()).await;
        session.send(Outgoing::Event(json!({"type": "TrackEndEvent", "guildId": "5"})));

        let mut headers = BASE.to_vec();
        headers.push(("Session-Id", &id));
        let mut socket = connect(address, &headers).await.unwrap();
        let ready = frame(&mut socket).await;
        assert_eq!((&ready["resumed"], ready["sessionId"].as_str()), (&json!(true), Some(id.as_str())));
        let missed = frame(&mut socket).await;
        assert_eq!((&missed["op"], &missed["type"]), (&json!("event"), &json!("TrackEndEvent")));
    }

    #[tokio::test]
    async fn closing_without_resuming_ends_the_session() {
        let (address, state) = serve().await;
        let mut socket = connect(address, &BASE).await.unwrap();
        let id = frame(&mut socket).await["sessionId"].as_str().unwrap().to_string();
        assert!(state.sessions.get(&id).is_some());
        drop(socket);
        eventually(|| state.sessions.get(&id).is_none()).await;
    }

    #[tokio::test]
    async fn an_unknown_session_id_starts_a_new_session() {
        let (address, _) = serve().await;
        let mut headers = BASE.to_vec();
        headers.push(("Session-Id", "doesnotexist00000"));
        let ready = frame(&mut connect(address, &headers).await.unwrap()).await;
        assert_eq!(ready["resumed"], false);
        assert_ne!(ready["sessionId"], "doesnotexist00000");
    }

    #[tokio::test]
    async fn user_id_is_required_and_must_be_a_number() {
        let (address, _) = serve().await;
        assert_eq!(status(connect(address, &[("Authorization", "pw")]).await), StatusCode::BAD_REQUEST);
        let bad = [("Authorization", "pw"), ("User-Id", "me")];
        assert_eq!(status(connect(address, &bad).await), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn the_password_is_required() {
        let (address, _) = serve().await;
        assert_eq!(status(connect(address, &[("User-Id", "1")]).await), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn patching_an_unknown_session_is_404() {
        let patch = axum::http::Request::patch("/v4/sessions/nope")
            .header("Authorization", "pw")
            .body(axum::body::Body::from("{}"))
            .unwrap();
        let (code, body) = crate::api::tests::call(patch).await;
        assert_eq!(code, StatusCode::NOT_FOUND);
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["path"], "/v4/sessions/nope");
    }

    #[tokio::test]
    async fn patching_a_session_changes_only_what_is_sent() {
        let state = state();
        let session = state.sessions.create(1);
        session.set_resuming(true, Duration::from_secs(120));
        let patch = axum::http::Request::patch(format!("/v4/sessions/{}", session.id()))
            .header("Authorization", "pw")
            .body(axum::body::Body::from(json!({"timeout": 30}).to_string()))
            .unwrap();
        let (_, body) = crate::api::tests::call_on(router(state.clone()), patch).await;
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), json!({"resuming": true, "timeout": 30}));
        let _ = router(state).oneshot(crate::api::tests::get("/version", Some("pw"))).await;
    }
}
