//! Replies to the user's messages that don't mention them.
//!
//! A reply is to mention whoever it's for, and most apps do that by
//! themselves. Not all do, and Matrix has no rule for a reply by itself. So
//! these are counted here, beside what the SDK counts by the user's rules.

use std::collections::{BTreeSet, HashMap, HashSet};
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

/// One that isn't read yet.
struct Missed {
    id: OwnedEventId,
    /// The rules notify of it, without taking it for a mention.
    notified: bool,
    came: Instant,
    /// It was among the room's messages, or those unread.
    seen: bool,
}

/// Cheap to clone.
#[derive(Clone, Default)]
pub struct Replies {
    missed: Arc<Mutex<HashMap<OwnedRoomId, Vec<Missed>>>>,
    /// Rooms to look at again.
    changed: Arc<Mutex<BTreeSet<OwnedRoomId>>>,
    told: Arc<Notify>,
}

impl Replies {
    fn add(&self, room: &RoomId, id: OwnedEventId, notified: bool) {
        let mut missed = self.missed.lock().unwrap();
        missed.entry(room.to_owned()).or_default().push(Missed {
            id,
            notified,
            came: Instant::now(),
            seen: false,
        });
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
    pub async fn count(&self, room: &Room, messages: u64) -> (u64, u64) {
        if !self.missed.lock().unwrap().contains_key(room.room_id()) {
            return (0, 0);
        }
        let newest = since_read(room).await;
        self.unread(room.room_id(), messages, newest.as_ref())
    }

    /// `newest`: the messages after the last one that's read, if known.
    fn unread(
        &self,
        room: &RoomId,
        messages: u64,
        newest: Option<&HashSet<OwnedEventId>>,
    ) -> (u64, u64) {
        let mut all = self.missed.lock().unwrap();
        let Some(missed) = all.get_mut(room) else {
            return (0, 0);
        };
        missed.retain_mut(|reply| {
            let there = newest.is_some_and(|n| n.contains(&reply.id));
            // Neither the room's messages nor the SDK's count may have it yet.
            let settled = reply.seen || reply.came.elapsed() > LATE;
            reply.seen |= there || (newest.is_none() && messages > 0);
            // Read on its own, though there may be newer ones that aren't.
            there || !settled || (messages > 0 && newest.is_none())
        });
        let mentions = missed.len() as u64;
        let unread = missed.iter().filter(|r| !r.notified).count() as u64;
        if missed.is_empty() {
            all.remove(room);
        }
        (unread.min(messages), mentions.min(messages))
    }
}

/// The messages after the last one the user has read, or wrote, on any device.
/// Nothing if that one isn't among those at hand.
async fn since_read(room: &Room) -> Option<HashSet<OwnedEventId>> {
    let me = room.own_user_id();
    let read = crate::room::last_receipt(room, me).await;
    let client = room.client();
    let (cache, _drop) = client.event_cache()?.room(room.room_id()).await.ok()?;
    let mut newest = HashSet::new();
    for event in cache.events().await.ok()?.iter().rev() {
        let Some(id) = event.event_id() else { continue };
        if Some(id) == read.as_deref() || event.sender().as_deref() == Some(me) {
            return Some(newest);
        }
        newest.insert(id.to_owned());
    }
    None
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
                && let Some(id) = event["event_id"].as_str()
                && let Ok(id) = EventId::parse(id)
            {
                let notified = actions.iter().any(Action::should_notify);
                let _ = tx.send((room, id, to, notified));
            }
            std::future::ready(())
        },
    );
    let _guard = client.event_handler_drop_guard(handler);
    while let Some((room, id, to, notified)) = found.recv().await {
        let me = room.own_user_id();
        if !viewing(room.room_id())
            && sender(&room, &to).await.as_deref() == Some(me)
            && wanted(&client, &room).await
        {
            replies.add(room.room_id(), id, notified);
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
        let id = |id: &str| EventId::parse(id).unwrap();
        let set = |ids: &[&str]| ids.iter().map(|i| id(i)).collect::<HashSet<_>>();
        replies.add(room, id("$a"), false);
        replies.add(room, id("$b"), true);
        // Before the SDK has counted them.
        assert_eq!(replies.unread(room, 0, None), (0, 0));
        assert_eq!(replies.unread(room, 1, Some(&set(&["$x"]))), (1, 1));
        assert_eq!(
            replies.unread(room, 3, Some(&set(&["$a", "$b", "$c"]))),
            (1, 2)
        );
        // As long as it isn't known how far it's read.
        assert_eq!(replies.unread(room, 5, None), (1, 2));
        // The first one read, then both, but not what came after them.
        assert_eq!(replies.unread(room, 2, Some(&set(&["$b", "$c"]))), (0, 1));
        assert_eq!(replies.unread(room, 1, Some(&set(&["$c"]))), (0, 0));
        assert_eq!(replies.unread(room, 5, None), (0, 0));
        // All of it.
        replies.add(room, id("$d"), false);
        assert_eq!(replies.unread(room, 1, None), (1, 1));
        assert_eq!(replies.unread(room, 0, None), (0, 0));
        assert_eq!(replies.unread(room, 1, None), (0, 0));
    }
}
