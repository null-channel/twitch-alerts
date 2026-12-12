//! A built-in stand-in for Twitch, used by `server --local`.
//!
//! It serves the parts of Twitch the alerts server talks to, on loopback ports inside this
//! process: OAuth token validation and renewal, the Helix calls the server makes, and the
//! EventSub WebSocket. Local mode only points the server at these URLs and saves tokens for
//! it, standing in for `authorize`. From there the server validates its token, subscribes,
//! and receives notifications through the same code as in production, so a test event takes
//! the path a real one does.

mod events;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::Context;
use axum::{
    extract::{Form, State},
    http::{header::AUTHORIZATION, HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::mpsc,
    task::JoinSet,
};
use tokio_tungstenite::tungstenite::Message;
use twitch_api::twitch_oauth2::Scope;

use crate::opts::ServerArgs;
use events::Channel;
pub use events::EVENT_TYPES;

const CLIENT_ID: &str = "local-twitch-client";
const CLIENT_SECRET: &str = "local-twitch-secret";
/// Twitch user access tokens last about four hours.
const TOKEN_LIFETIME: Duration = Duration::from_secs(4 * 60 * 60);
/// Twitch sends a keepalive when a session has had nothing else to send for this long.
const KEEPALIVE: Duration = Duration::from_secs(10);

type Reply = (StatusCode, Json<Value>);

/// Why a test event was not sent.
#[derive(Debug, PartialEq, Eq)]
pub enum TestEventError {
    /// There is no sample event for the requested type.
    UnknownType,
    /// The server holds no subscription for the type, so Twitch would not send it either.
    NotSubscribed,
}

impl std::fmt::Display for TestEventError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownType => write!(
                f,
                "unknown event type; use one of: {}",
                EVENT_TYPES.join(", ")
            ),
            Self::NotSubscribed => f.write_str(
                "the alerts server is not subscribed to this event type (or is still connecting), so Twitch would not send it",
            ),
        }
    }
}

/// A handle to the emulated Twitch.
#[derive(Clone)]
pub struct LocalTwitch(Arc<Inner>);

struct Inner {
    channel: Channel,
    state: Mutex<TwitchState>,
}

#[derive(Default)]
struct TwitchState {
    /// Counter behind every ID and token this Twitch hands out.
    issued: u64,
    test_events: u64,
    /// Valid access tokens and when they expire.
    access_tokens: HashMap<String, Instant>,
    refresh_token: String,
    /// Connected EventSub sessions by session ID.
    sessions: HashMap<String, Session>,
}

struct Session {
    /// Frames waiting to be written to the session's WebSocket.
    frames: mpsc::UnboundedSender<String>,
    subscriptions: Vec<Value>,
}

fn next_id(issued: &mut u64, kind: &str) -> String {
    *issued += 1;
    format!("local-{kind}-{issued}")
}

impl TwitchState {
    /// Issue a new access token and replace the refresh token, as Twitch does on renewal.
    fn issue_tokens(&mut self) -> (String, String) {
        let now = Instant::now();
        self.access_tokens.retain(|_, expires| *expires > now);
        let access_token = next_id(&mut self.issued, "access");
        self.access_tokens
            .insert(access_token.clone(), now + TOKEN_LIFETIME);
        self.refresh_token = next_id(&mut self.issued, "refresh");
        (access_token, self.refresh_token.clone())
    }
}

impl LocalTwitch {
    fn new(channel: Channel) -> Self {
        Self(Arc::new(Inner {
            channel,
            state: Mutex::default(),
        }))
    }

    fn state(&self) -> MutexGuard<'_, TwitchState> {
        self.0.state.lock().expect("local Twitch lock poisoned")
    }

    /// How long the request's access token remains valid, or `None` if Twitch would reject it.
    fn token_lifetime(&self, headers: &HeaderMap) -> Option<Duration> {
        let (_scheme, token) = headers.get(AUTHORIZATION)?.to_str().ok()?.split_once(' ')?;
        self.state()
            .access_tokens
            .get(token)?
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
    }

    /// Send a sample `event_type` event to the server as an EventSub notification, on every
    /// subscription the server holds for that type. `changes` replaces fields of the sample.
    /// Returns the event that was sent.
    pub fn send_test_event(
        &self,
        event_type: &str,
        changes: Value,
    ) -> Result<Value, TestEventError> {
        let mut state = self.state();
        let viewer = state.test_events + 1;
        let mut event = events::sample(event_type, &self.0.channel, viewer, &timestamp())
            .ok_or(TestEventError::UnknownType)?;
        events::merge(&mut event, changes);
        state.test_events = viewer;

        let TwitchState {
            issued, sessions, ..
        } = &mut *state;
        let mut sent = false;
        for session in sessions.values() {
            for subscription in &session.subscriptions {
                if subscription["type"] != event_type {
                    continue;
                }
                let mut notification = frame(
                    next_id(issued, "message"),
                    "notification",
                    json!({ "subscription": subscription, "event": event }),
                );
                notification["metadata"]["subscription_type"] = subscription["type"].clone();
                notification["metadata"]["subscription_version"] = subscription["version"].clone();
                sent |= session.frames.send(notification.to_string()).is_ok();
            }
        }
        if sent {
            Ok(event)
        } else {
            Err(TestEventError::NotSubscribed)
        }
    }

    /// Register an EventSub session. Its first queued frame is Twitch's welcome message.
    fn open_session(&self) -> (String, mpsc::UnboundedReceiver<String>) {
        let (frames, receiver) = mpsc::unbounded_channel();
        let mut state = self.state();
        let id = next_id(&mut state.issued, "session");
        let welcome = frame(
            next_id(&mut state.issued, "message"),
            "session_welcome",
            json!({ "session": {
                "id": id,
                "status": "connected",
                "keepalive_timeout_seconds": KEEPALIVE.as_secs(),
                "reconnect_url": null,
                "connected_at": timestamp(),
            }}),
        );
        let _ = frames.send(welcome.to_string());
        state.sessions.insert(
            id.clone(),
            Session {
                frames,
                subscriptions: Vec::new(),
            },
        );
        (id, receiver)
    }

    /// Serve one EventSub WebSocket connection until the server disconnects.
    async fn session(self, stream: TcpStream) {
        let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        let (id, mut frames) = self.open_session();
        let mut keepalive = tokio::time::interval(KEEPALIVE);
        keepalive.reset();
        loop {
            let frame = tokio::select! {
                Some(frame) = frames.recv() => frame,
                _ = keepalive.tick() => {
                    let id = next_id(&mut self.state().issued, "message");
                    frame(id, "session_keepalive", json!({})).to_string()
                }
                incoming = socket.next() => match incoming {
                    Some(Ok(message)) if !message.is_close() => continue,
                    _ => break,
                },
            };
            if socket.send(Message::Text(frame)).await.is_err() {
                break;
            }
            keepalive.reset();
        }
        // Like Twitch, forget the session's subscriptions once it disconnects.
        self.state().sessions.remove(&id);
    }

    async fn accept_sessions(self, listener: TcpListener) -> anyhow::Result<()> {
        // Dropping the set closes the open sessions when the server stops.
        let mut sessions = JoinSet::new();
        loop {
            tokio::select! {
                connection = listener.accept() => {
                    let (stream, _) = connection.context("accept local EventSub connection")?;
                    sessions.spawn(self.clone().session(stream));
                }
                Some(_) = sessions.join_next(), if !sessions.is_empty() => {}
            }
        }
    }

    fn router(&self) -> Router {
        Router::new()
            .route("/oauth2/validate", get(validate_token))
            .route("/oauth2/token", post(renew_token))
            .route("/helix/users", get(users))
            .route("/helix/eventsub/subscriptions", post(subscribe))
            .route("/v1/chat/completions", post(tell_story))
            .with_state(self.clone())
    }
}

/// The emulated Twitch, bound to its ports but not yet serving.
pub struct LocalTwitchServer {
    twitch: LocalTwitch,
    http: std::net::TcpListener,
    websocket: std::net::TcpListener,
}

impl LocalTwitchServer {
    /// Bind the emulated Twitch and configure the server to use it instead of twitch.tv.
    ///
    /// Call this before any other thread starts. The Twitch client library reads its endpoint
    /// URLs from the environment once, and the environment can only be changed safely while
    /// the process is single-threaded.
    pub fn prepare(opts: &mut ServerArgs) -> anyhow::Result<Self> {
        let http = bind()?;
        let websocket = bind()?;
        let http_url = format!("http://{}", http.local_addr()?);
        // An endpoint-specific variable would take precedence over the base OAuth URL.
        for endpoint in ["AUTH", "TOKEN", "DEVICE", "VALIDATE", "REVOKE"] {
            std::env::remove_var(format!("TWITCH_OAUTH2_{endpoint}_URL"));
        }
        std::env::set_var("TWITCH_OAUTH2_URL", format!("{http_url}/oauth2/"));
        std::env::set_var("TWITCH_HELIX_URL", format!("{http_url}/helix/"));
        std::env::set_var(
            "TWITCH_EVENTSUB_WEBSOCKET_URL",
            format!("ws://{}/", websocket.local_addr()?),
        );

        let twitch = LocalTwitch::new(Channel {
            id: opts.twitch.channel_id.clone().unwrap_or_else(|| "1".into()),
            login: opts
                .twitch
                .channel_login
                .clone()
                .unwrap_or_else(|| "local_broadcaster".into()),
        });

        // Stand in for `authorize`: save tokens issued by this Twitch where no real
        // credentials live. The server loads, validates, and renews them as in production.
        // The saved access token has already expired, as it usually has when a production
        // server restarts, so every local start also renews and saves the tokens.
        opts.twitch.access_token = None;
        opts.twitch.oauth2_service_url = None;
        let oauth = &mut opts.twitch.oauth;
        oauth.twitch_client_id = Some(CLIENT_ID.into());
        oauth.twitch_client_secret = Some(CLIENT_SECRET.parse()?);
        // One file per HTTP port, so servers running side by side do not share tokens.
        oauth.token_file = std::env::temp_dir()
            .join("twitch-alerts-local")
            .join(format!("twitch-tokens-{}.json", opts.http.port));
        let (access_token, refresh_token) = {
            let mut state = twitch.state();
            let tokens = state.issue_tokens();
            state.access_tokens.clear();
            tokens
        };
        let channel = &twitch.0.channel;
        crate::auth::save_local_tokens(
            oauth,
            access_token,
            refresh_token,
            &channel.login,
            &channel.id,
            scopes(),
        )?;

        // With no AI configured, stories come from this process too.
        let openai = &mut opts.llm.openai;
        if openai.openai_url.is_none() && openai.openai_key.as_deref().is_none_or(str::is_empty) {
            openai.openai_url = Some(format!("{http_url}/v1/chat/completions").parse()?);
        }

        Ok(Self {
            twitch,
            http,
            websocket,
        })
    }

    pub fn handle(&self) -> LocalTwitch {
        self.twitch.clone()
    }

    /// Serve until the process stops; only returns on failure.
    pub async fn run(self) -> anyhow::Result<()> {
        let http = TcpListener::from_std(self.http)?;
        let websocket = TcpListener::from_std(self.websocket)?;
        let router = self.twitch.router();
        tokio::try_join!(
            async {
                axum::serve(http, router)
                    .await
                    .context("serve local Twitch API")
            },
            self.twitch.accept_sessions(websocket),
        )?;
        Ok(())
    }
}

fn bind() -> anyhow::Result<std::net::TcpListener> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").context("bind local Twitch")?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// The emulated broadcaster grants every scope the alerts can use.
fn scopes() -> Vec<Scope> {
    vec![
        Scope::ModeratorReadFollowers,
        Scope::ChannelReadSubscriptions,
        Scope::BitsRead,
    ]
}

/// An EventSub WebSocket message, framed as Twitch frames it.
fn frame(message_id: String, message_type: &str, payload: Value) -> Value {
    json!({
        "metadata": {
            "message_id": message_id,
            "message_type": message_type,
            "message_timestamp": timestamp(),
        },
        "payload": payload,
    })
}

fn timestamp() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    rfc3339(now.as_secs())
}

/// Format seconds since the Unix epoch as the UTC RFC 3339 timestamp Twitch uses.
fn rfc3339(seconds: u64) -> String {
    let (days, seconds) = (seconds / 86_400, seconds % 86_400);
    // Civil date from a day count: https://howardhinnant.github.io/date_algorithms.html
    let days = days + 719_468;
    let (era, day_of_era) = (days / 146_097, days % 146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        seconds / 3_600,
        seconds / 60 % 60,
        seconds % 60
    )
}

fn error(status: StatusCode, message: &str) -> Reply {
    let body = json!({
        "error": status.canonical_reason().unwrap_or_default(),
        "status": status.as_u16(),
        "message": message,
    });
    (status, Json(body))
}

async fn validate_token(State(twitch): State<LocalTwitch>, headers: HeaderMap) -> Reply {
    let Some(expires_in) = twitch.token_lifetime(&headers) else {
        return error(StatusCode::UNAUTHORIZED, "invalid access token");
    };
    let body = json!({
        "client_id": CLIENT_ID,
        "login": twitch.0.channel.login,
        "user_id": twitch.0.channel.id,
        "scopes": scopes(),
        "expires_in": expires_in.as_secs(),
    });
    (StatusCode::OK, Json(body))
}

async fn renew_token(
    State(twitch): State<LocalTwitch>,
    Form(form): Form<HashMap<String, String>>,
) -> Reply {
    let mut state = twitch.state();
    let field = |name| form.get(name).map(String::as_str);
    if field("grant_type") != Some("refresh_token")
        || field("client_id") != Some(CLIENT_ID)
        || field("client_secret") != Some(CLIENT_SECRET)
        || field("refresh_token") != Some(state.refresh_token.as_str())
    {
        return error(StatusCode::BAD_REQUEST, "Invalid refresh token");
    }
    let (access_token, refresh_token) = state.issue_tokens();
    let body = json!({
        "access_token": access_token,
        "refresh_token": refresh_token,
        "expires_in": TOKEN_LIFETIME.as_secs(),
        "scope": scopes(),
        "token_type": "bearer",
    });
    (StatusCode::OK, Json(body))
}

/// Helix "Get Users": whatever is asked for, the answer is the emulated broadcaster.
async fn users(State(twitch): State<LocalTwitch>, headers: HeaderMap) -> Reply {
    if twitch.token_lifetime(&headers).is_none() {
        return error(StatusCode::UNAUTHORIZED, "Invalid OAuth token");
    }
    let channel = &twitch.0.channel;
    let body = json!({ "data": [{
        "id": channel.id,
        "login": channel.login,
        "display_name": channel.login,
        "type": "",
        "broadcaster_type": "",
        "description": "",
        "profile_image_url": "",
        "offline_image_url": "",
        "view_count": 0,
        "created_at": timestamp(),
    }]});
    (StatusCode::OK, Json(body))
}

/// Helix "Create EventSub Subscription" for the WebSocket transport.
async fn subscribe(
    State(twitch): State<LocalTwitch>,
    headers: HeaderMap,
    Json(mut subscription): Json<Value>,
) -> Reply {
    if twitch.token_lifetime(&headers).is_none() {
        return error(StatusCode::UNAUTHORIZED, "Invalid OAuth token");
    }
    let mut state = twitch.state();
    let id = next_id(&mut state.issued, "subscription");
    let session = subscription["transport"]["session_id"]
        .as_str()
        .and_then(|session_id| state.sessions.get_mut(session_id));
    let Some(session) = session else {
        return error(
            StatusCode::BAD_REQUEST,
            "websocket transport session does not exist or has already disconnected",
        );
    };
    let duplicate = session.subscriptions.iter().any(|existing| {
        ["type", "version", "condition"]
            .iter()
            .all(|field| existing[field] == subscription[field])
    });
    if duplicate {
        return error(StatusCode::CONFLICT, "subscription already exists");
    }
    subscription["id"] = json!(id);
    subscription["status"] = json!("enabled");
    subscription["cost"] = json!(0);
    subscription["created_at"] = json!(timestamp());
    session.subscriptions.push(subscription.clone());
    let total = session.subscriptions.len();
    let body = json!({
        "data": [subscription],
        "total": total,
        "total_cost": 0,
        "max_total_cost": 10_000,
    });
    (StatusCode::ACCEPTED, Json(body))
}

/// An OpenAI-compatible Chat Completions endpoint for when no AI is configured.
async fn tell_story(Json(request): Json<Value>) -> Json<Value> {
    let prompt = request["messages"]
        .as_array()
        .and_then(|messages| messages.last())
        .and_then(|message| message["content"].as_str())
        .unwrap_or_default();
    let story =
        format!("No AI is configured, so the local storyteller repeats its prompt: {prompt}");
    Json(json!({ "choices": [{
        "message": { "role": "assistant", "content": story },
        "finish_reason": "stop",
    }]}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use twitch_api::eventsub::{
        channel::{
            ChannelCheerV1, ChannelFollowV2, ChannelRaidV1, ChannelSubscribeV1,
            ChannelSubscriptionGiftV1, ChannelSubscriptionMessageV1,
        },
        event::websocket::EventsubWebsocketData,
        Event, EventSubscription, Transport,
    };
    use twitch_api::helix::{eventsub::CreateEventSubSubscriptionBody, HelixRequestBody};

    fn local_twitch() -> (LocalTwitch, HeaderMap) {
        let twitch = LocalTwitch::new(Channel {
            id: "1".into(),
            login: "local_broadcaster".into(),
        });
        let (access_token, _) = twitch.state().issue_tokens();
        (twitch, authorization(&format!("Bearer {access_token}")))
    }

    fn authorization(credentials: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, credentials.parse().unwrap());
        headers
    }

    /// Subscribe with the request body the real Twitch client sends.
    async fn subscribe_as_client<E: EventSubscription>(
        twitch: &LocalTwitch,
        headers: &HeaderMap,
        session: &str,
        subscription: E,
    ) -> StatusCode {
        let body = CreateEventSubSubscriptionBody::new(subscription, Transport::websocket(session))
            .try_to_body()
            .unwrap();
        let request = serde_json::from_slice(&body).unwrap();
        let (status, _) = subscribe(State(twitch.clone()), headers.clone(), Json(request)).await;
        status
    }

    #[tokio::test]
    async fn sample_events_are_notifications_the_twitch_client_understands() {
        let (twitch, headers) = local_twitch();
        let (session, mut frames) = twitch.open_session();
        let welcome = frames.try_recv().unwrap();
        assert!(matches!(
            Event::parse_websocket(&welcome).unwrap(),
            EventsubWebsocketData::Welcome { .. }
        ));
        for status in [
            subscribe_as_client(&twitch, &headers, &session, ChannelFollowV2::new("1", "1")).await,
            subscribe_as_client(
                &twitch,
                &headers,
                &session,
                ChannelSubscribeV1::broadcaster_user_id("1"),
            )
            .await,
            subscribe_as_client(
                &twitch,
                &headers,
                &session,
                ChannelSubscriptionMessageV1::broadcaster_user_id("1"),
            )
            .await,
            subscribe_as_client(
                &twitch,
                &headers,
                &session,
                ChannelSubscriptionGiftV1::broadcaster_user_id("1"),
            )
            .await,
            subscribe_as_client(
                &twitch,
                &headers,
                &session,
                ChannelRaidV1::to_broadcaster_user_id("1"),
            )
            .await,
            subscribe_as_client(
                &twitch,
                &headers,
                &session,
                ChannelCheerV1::broadcaster_user_id("1"),
            )
            .await,
        ] {
            assert_eq!(status, StatusCode::ACCEPTED);
        }

        for event_type in EVENT_TYPES {
            twitch.send_test_event(event_type, json!({})).unwrap();
            let frame = frames.try_recv().unwrap();
            let EventsubWebsocketData::Notification { metadata, payload } =
                Event::parse_websocket(&frame).unwrap()
            else {
                panic!("{} was not sent as a notification", event_type);
            };
            assert_eq!(metadata.subscription_type.to_string(), event_type);
            assert!(matches!(
                (event_type, payload),
                ("channel.follow", Event::ChannelFollowV2(_))
                    | ("channel.subscribe", Event::ChannelSubscribeV1(_))
                    | (
                        "channel.subscription.message",
                        Event::ChannelSubscriptionMessageV1(_)
                    )
                    | (
                        "channel.subscription.gift",
                        Event::ChannelSubscriptionGiftV1(_)
                    )
                    | ("channel.raid", Event::ChannelRaidV1(_))
                    | ("channel.cheer", Event::ChannelCheerV1(_))
            ));
        }
    }

    #[tokio::test]
    async fn events_are_only_sent_on_subscriptions_the_server_holds() {
        let (twitch, headers) = local_twitch();
        assert_eq!(
            twitch.send_test_event("channel.follow", json!({})),
            Err(TestEventError::NotSubscribed)
        );
        let (session, mut frames) = twitch.open_session();
        frames.try_recv().unwrap();
        let follow = || ChannelFollowV2::new("1", "1");
        assert_eq!(
            subscribe_as_client(&twitch, &headers, &session, follow()).await,
            StatusCode::ACCEPTED
        );
        assert_eq!(
            subscribe_as_client(&twitch, &headers, &session, follow()).await,
            StatusCode::CONFLICT
        );
        assert_eq!(
            subscribe_as_client(&twitch, &headers, "closed-session", follow()).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            subscribe_as_client(&twitch, &HeaderMap::new(), &session, follow()).await,
            StatusCode::UNAUTHORIZED
        );

        let sent = twitch
            .send_test_event(
                "channel.follow",
                json!({ "user_name": "Ferris", "user_id": "7" }),
            )
            .unwrap();
        assert_eq!(sent["user_name"], "Ferris");
        assert_eq!(sent["broadcaster_user_login"], "local_broadcaster");
        let frame: Value = serde_json::from_str(&frames.try_recv().unwrap()).unwrap();
        assert_eq!(frame["payload"]["event"], sent);
        assert!(frames.try_recv().is_err());

        assert_eq!(
            twitch.send_test_event("channel.raid", json!({})),
            Err(TestEventError::NotSubscribed)
        );
        assert_eq!(
            twitch.send_test_event("channel.unknown", json!({})),
            Err(TestEventError::UnknownType)
        );
        // A disconnected session takes its subscriptions with it.
        twitch.state().sessions.remove(&session);
        assert_eq!(
            twitch.send_test_event("channel.follow", json!({})),
            Err(TestEventError::NotSubscribed)
        );
    }

    #[tokio::test]
    async fn tokens_are_validated_and_renewed_like_twitch_tokens() {
        let (twitch, headers) = local_twitch();
        let (status, Json(validated)) = validate_token(State(twitch.clone()), headers).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(validated["client_id"], CLIENT_ID);
        assert_eq!(validated["user_id"], "1");
        assert!(validated["expires_in"].as_u64().unwrap() > 14_000);

        let unknown = authorization("OAuth unknown");
        let (status, _) = validate_token(State(twitch.clone()), unknown).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let renewal = |refresh_token: String| {
            Form(HashMap::from([
                ("grant_type".to_owned(), "refresh_token".to_owned()),
                ("client_id".to_owned(), CLIENT_ID.to_owned()),
                ("client_secret".to_owned(), CLIENT_SECRET.to_owned()),
                ("refresh_token".to_owned(), refresh_token),
            ]))
        };
        let refresh_token = twitch.state().refresh_token.clone();
        let (status, Json(renewed)) =
            renew_token(State(twitch.clone()), renewal(refresh_token.clone())).await;
        assert_eq!(status, StatusCode::OK);
        let renewed_token = format!("OAuth {}", renewed["access_token"].as_str().unwrap());
        let (status, _) =
            validate_token(State(twitch.clone()), authorization(&renewed_token)).await;
        assert_eq!(status, StatusCode::OK);
        // The refresh token was replaced, so the old one no longer works.
        let (status, _) = renew_token(State(twitch), renewal(refresh_token)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn timestamps_are_rfc3339() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(951_827_696), "2000-02-29T12:34:56Z");
        assert_eq!(rfc3339(1_796_947_199), "2026-12-10T23:59:59Z");
    }
}
