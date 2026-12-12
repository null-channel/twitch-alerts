//! Sample EventSub events, shaped like the ones Twitch documents at
//! <https://dev.twitch.tv/docs/eventsub/eventsub-subscription-types/>.
use serde_json::{json, Value};

/// EventSub subscription types a test event can be sent for.
pub const EVENT_TYPES: [&str; 6] = [
    "channel.follow",
    "channel.subscribe",
    "channel.subscription.message",
    "channel.subscription.gift",
    "channel.raid",
    "channel.cheer",
];

/// The broadcaster whose channel the emulated Twitch serves.
pub struct Channel {
    pub id: String,
    pub login: String,
}

/// The `event` object of a notification for `event_type`, caused by test viewer number `viewer`.
/// Returns `None` for a type without a sample.
pub fn sample(event_type: &str, channel: &Channel, viewer: u64, now: &str) -> Option<Value> {
    // Twitch user IDs are numeric strings.
    let id = (1000 + viewer).to_string();
    let login = format!("test_viewer_{viewer}");
    let name = format!("TestViewer{viewer}");
    let mut event = match event_type {
        "channel.follow" => json!({ "followed_at": now }),
        "channel.subscribe" => json!({ "tier": "1000", "is_gift": false }),
        "channel.subscription.message" => json!({
            "tier": "1000",
            "message": { "text": "Still here for the adventure!", "emotes": [] },
            "cumulative_months": 14,
            "streak_months": 3,
            "duration_months": 1,
        }),
        "channel.subscription.gift" => json!({
            "total": 5,
            "tier": "1000",
            "cumulative_total": 25,
            "is_anonymous": false,
        }),
        "channel.cheer" => json!({
            "is_anonymous": false,
            "message": "Cheer100 for the party!",
            "bits": 100,
        }),
        "channel.raid" => {
            return Some(json!({
                "from_broadcaster_user_id": id,
                "from_broadcaster_user_login": login,
                "from_broadcaster_user_name": name,
                "to_broadcaster_user_id": channel.id,
                "to_broadcaster_user_login": channel.login,
                "to_broadcaster_user_name": channel.login,
                "viewers": 42,
            }))
        }
        _ => return None,
    };
    merge(
        &mut event,
        json!({
            "user_id": id,
            "user_login": login,
            "user_name": name,
            "broadcaster_user_id": channel.id,
            "broadcaster_user_login": channel.login,
            "broadcaster_user_name": channel.login,
        }),
    );
    Some(event)
}

/// Apply `changes` on top of `target`: objects merge key by key, any other value replaces.
pub fn merge(target: &mut Value, changes: Value) {
    match (target, changes) {
        (Value::Object(target), Value::Object(changes)) => {
            for (key, value) in changes {
                merge(target.entry(key).or_insert(Value::Null), value);
            }
        }
        (target, changes) => *target = changes,
    }
}
