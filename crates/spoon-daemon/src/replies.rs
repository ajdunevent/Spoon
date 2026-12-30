//! Replies to the user's messages that don't mention them.
//!
//! A reply is to mention whoever it's for, and most apps do that by
//! themselves. Not all do, and Matrix has no rule for a reply by itself. So
//! these are counted here, beside what the SDK counts by the user's rules.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use matrix_sdk::notification_settings::RoomNotificationMode;
use matrix_sdk::ruma::events::AnySyncTimelineEvent;
use matrix_sdk::ruma::push::{Action, PredefinedOverrideRuleId, RuleKind};
use matrix_sdk::ruma::serde::Raw;
use matrix_sdk::ruma::{EventId, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId};
use matrix_sdk::{Client, Room};
use serde_json::Value;
use tokio::sync::{Notify, mpsc};

/// How long a reply may take to be among the room's unread messages.
const LATE: Duration = Duration::from_secs(30);

/// Those in a room that aren't read yet.
struct Missed {
    /// That the rules don't notify of at all, and that they don't take for a
    /// mention.
    unread: u64,
    mentions: u64,
    last: Instant,
    /// The room had unread messages since.
    counted: bool,
}

/// Cheap to clone.
#[derive(Clone, Default)]
pub struct Replies {
    missed: Arc<Mutex<HashMap<OwnedRoomId, Missed>>>,
    /// Rooms to look at again.
    changed: Arc<Mutex<BTreeSet<OwnedRoomId>>>,
    told: Arc<Notify>,
}

impl Replies {
    fn add(&self, room: &RoomId, notified: bool) {
        let mut missed = self.missed.lock().unwrap();
        let missed = missed.entry(room.to_owned()).or_insert(Missed {
            unread: 0,
            mentions: 0,
            last: Instant::now(),
            counted: false,
        });
        missed.unread += u64::from(!notified);
        missed.mentions += 1;
        missed.last = Instant::now();
        missed.counted = false;
        self.changed.lock().unwrap().insert(room.to_owned());
        self.told.notify_one();
    }

    /// Rooms that have one more, once there are any.
    pub async fn next(&self) -> BTreeSet<OwnedRoomId> {
        self.told.notified().await;
        std::mem::take(&mut *self.changed.lock().unwrap())
    }

    /// How many notifications and mentions to add to a room's, of which
    /// `messages` are unread.
    pub fn count(&self, room: &RoomId, messages: u64) -> (u64, u64) {
        let mut all = self.missed.lock().unwrap();
        let Some(missed) = all.get_mut(room) else {
            return (0, 0);
        };
        if messages > 0 {
            missed.counted = true;
            return (missed.unread.min(messages), missed.mentions.min(messages));
        }
        // Read, or not counted by the SDK yet.
        if missed.counted || missed.last.elapsed() > LATE {
            all.remove(room);
        }
        (0, 0)
    }
}

/// What a message is a reply to. Nothing if it isn't one.
fn answers(event: &Value) -> Option<OwnedEventId> {
    let content = &event["content"];
    // What bots say doesn't notify by the rules either.
    if content["msgtype"] == "m.notice" {
        return None;
    }
    let relates = &content["m.relates_to"];
    // In a thread, it names the newest message for apps without threads.
    if relates["is_falling_back"] == true || relates["rel_type"] == "m.replace" {
        return None;
    }
    let to = relates["m.in_reply_to"]["event_id"].as_str()?;
    EventId::parse(to).ok()
}

/// Who wrote a message.
pub async fn sender(room: &Room, id: &EventId) -> Option<OwnedUserId> {
    let event = room.load_or_fetch_event(id, None).await.ok()?;
    event.raw().get_field::<OwnedUserId>("sender").ok()?
}

/// Whether mentions notify in a room.
async fn wanted(client: &Client, room: &Room) -> bool {
    if room.notification_mode().await == Some(RoomNotificationMode::Mute) {
        return false;
    }
    let settings = client.notification_settings().await;
    let on = async |rule| {
        let on = settings.is_push_rule_enabled(RuleKind::Override, rule);
        on.await.ok()
    };
    // The first one turns all of them off.
    on(PredefinedOverrideRuleId::Master).await != Some(true)
        && on(PredefinedOverrideRuleId::IsUserMention).await != Some(false)
}

/// Counts them as they come. `viewing`: whether the user is looking at a room.
pub async fn follow(client: Client, replies: Replies, viewing: impl Fn(&RoomId) -> bool) {
    let (tx, mut found) = mpsc::unbounded_channel();
    let handler = client.add_event_handler(
        move |raw: Raw<AnySyncTimelineEvent>, room: Room, actions: Vec<Action>| {
            // Those that mention the user notify already.
            if !actions.iter().any(Action::is_highlight)
                && let Ok(event) = raw.deserialize_as_unchecked::<Value>()
                && event["sender"] != room.own_user_id().as_str()
                && let Some(to) = answers(&event)
            {
                let notified = actions.iter().any(Action::should_notify);
                let _ = tx.send((room, to, notified));
            }
            std::future::ready(())
        },
    );
    let _guard = client.event_handler_drop_guard(handler);
    while let Some((room, to, notified)) = found.recv().await {
        let me = room.own_user_id();
        if !viewing(room.room_id())
            && sender(&room, &to).await.as_deref() == Some(me)
            && wanted(&client, &room).await
        {
            replies.add(room.room_id(), notified);
        }
    }
}

#[cfg(test)]
mod tests {
    use matrix_sdk::ruma::room_id;
    use serde_json::json;

    use super::*;

    #[test]
    fn what_is_a_reply() {
        let of = |relates: Value| {
            answers(&json!({ "content": { "msgtype": "m.text", "m.relates_to": relates } }))
        };
        let to = json!({ "event_id": "$a" });
        assert!(of(json!({ "m.in_reply_to": to })).is_some());
        assert!(of(json!({ "rel_type": "m.thread", "m.in_reply_to": to })).is_some());
        let falling =
            json!({ "rel_type": "m.thread", "is_falling_back": true, "m.in_reply_to": to });
        assert!(of(falling).is_none());
        assert!(of(json!({ "rel_type": "m.annotation", "event_id": "$a" })).is_none());
        assert!(of(Value::Null).is_none());
    }

    #[test]
    fn until_read() {
        let (replies, room) = (Replies::default(), room_id!("!a:localhost"));
        replies.add(room, false);
        replies.add(room, true);
        // Before the SDK has counted them.
        assert_eq!(replies.count(room, 0), (0, 0));
        assert_eq!(replies.count(room, 5), (1, 2));
        assert_eq!(replies.count(room, 1), (1, 1));
        // Read, and then something else.
        assert_eq!(replies.count(room, 0), (0, 0));
        assert_eq!(replies.count(room, 1), (0, 0));
    }
}
