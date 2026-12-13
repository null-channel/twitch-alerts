use crate::frontend::types;
use crate::frontend::FrontendState;
use crate::local::{TestEventError, EVENT_TYPES};
use axum::{
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
};
use maud::{html, Markup};

use askama::Template;
use askama_web::WebTemplate;

#[derive(Template, WebTemplate)]
#[template(path = "index.html")]
pub struct IndexTemplate {
    pub hostname: String,
    pub port: u16,
}

#[derive(Template, WebTemplate)]
#[template(path = "admin.html")]
pub struct AdminTemplate {
    pub enabled: bool,
    pub hostname: String,
    pub port: u16,
    /// Event types offered as test events; empty outside local mode.
    pub test_events: Vec<&'static str>,
}

pub async fn index(State(sw_state): State<FrontendState>) -> IndexTemplate {
    IndexTemplate {
        hostname: sw_state.host_info.websocket_host,
        port: sw_state.host_info.ws_port,
    }
}

pub async fn admin(State(sw_state): State<FrontendState>) -> AdminTemplate {
    AdminTemplate {
        enabled: types::EVENT_QUEUE_ACTIVE.load(std::sync::atomic::Ordering::SeqCst),
        hostname: sw_state.host_info.websocket_host,
        port: sw_state.host_info.ws_port,
        test_events: match sw_state.test_events {
            Some(_) => EVENT_TYPES.to_vec(),
            None => Vec::new(),
        },
    }
}

/// Have the emulated Twitch send the server a sample event of the type in the path. An
/// optional JSON object in the body replaces fields of the sample.
pub async fn send_test_event(
    State(state): State<FrontendState>,
    Path(event_type): Path<String>,
    body: Bytes,
) -> (StatusCode, String) {
    let Some(twitch) = state.test_events else {
        return (StatusCode::NOT_FOUND, String::new());
    };
    let changes = if body.is_empty() {
        serde_json::Map::new()
    } else {
        match serde_json::from_slice(&body) {
            Ok(changes) => changes,
            Err(error) => {
                let message = format!("the body must be a JSON object of event fields: {error}");
                return (StatusCode::BAD_REQUEST, message);
            }
        }
    };
    match twitch.send_test_event(&event_type, changes.into()) {
        Ok(event) => (StatusCode::ACCEPTED, event.to_string()),
        Err(error @ TestEventError::UnknownType) => (StatusCode::NOT_FOUND, error.to_string()),
        Err(error @ TestEventError::NotSubscribed) => (StatusCode::CONFLICT, error.to_string()),
    }
}

pub async fn get_latest_unpublished_events(
    State(state): State<FrontendState>,
) -> Result<Markup, (StatusCode, String)> {
    let queues = state.event_queues.lock().unwrap();
    let range = if queues.unpublished_events.len() < 10 {
        0..queues.unpublished_events.len()
    } else {
        0..10
    };
    let events = queues.unpublished_events.range(range);

    let class = if types::EVENT_QUEUE_ACTIVE.load(std::sync::atomic::Ordering::SeqCst) {
        "running"
    } else {
        "paused"
    };
    Ok(html! {
        ul class=(class) {
            @for event in events {
                li { (event.message) }
            }
        }
    })
}

pub async fn get_latest_events(
    State(state): State<FrontendState>,
) -> Result<Markup, (StatusCode, String)> {
    let queues = state.event_queues.lock().unwrap();
    let events = queues.latest_events.clone();

    Ok(html! {
        ul class="running" {
            @for event in events {
                li { (event.message) }
            }
        }
    })
}

pub async fn pause_events() -> Result<Markup, (StatusCode, String)> {
    types::EVENT_QUEUE_ACTIVE.store(false, std::sync::atomic::Ordering::SeqCst);
    Ok(html! {
        button id="event-queue-toggle" hx-get="/events/start" hx-swap="outerHTML" hx-target="#event-queue-toggle" { "Start" }
    })
}

pub async fn resume_events() -> Result<Markup, (StatusCode, String)> {
    types::EVENT_QUEUE_ACTIVE.store(true, std::sync::atomic::Ordering::SeqCst);
    Ok(html! {
        button id="event-queue-toggle" hx-get="/events/pause" hx-swap="outerHTML" hx-target="#event-queue-toggle" { "Pause" }
    })
}

pub async fn get_all_events_in_queue(
    State(state): State<FrontendState>,
) -> Result<Markup, (StatusCode, String)> {
    let queues = state.event_queues.lock().unwrap();
    let events = queues.unpublished_events.clone();
    Ok(html! {
        ul {
            @for event in events {
                li { (event.message) }
            }
        }
    })
}
