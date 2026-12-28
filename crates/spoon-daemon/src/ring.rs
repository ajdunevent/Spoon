//! Others' calls: ringing for those meant for the user, until they're
//! answered, over, or have rung for long enough.
//!
//! Who starts a call says so in the room. In a direct chat that rings; in
//! other rooms there's only a notification.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use matrix_sdk::ruma::events::relation::Reference;
use matrix_sdk::ruma::events::rtc::decline::RtcDeclineEventContent;
use matrix_sdk::ruma::events::{AnySyncTimelineEvent, StateEventType};
use matrix_sdk::ruma::push::RuleKind;
use matrix_sdk::ruma::serde::Raw;
use matrix_sdk::ruma::{
    EventId, MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedRoomId, OwnedUserId, UserId,
};
use matrix_sdk::{Client, Room};
use serde_json::Value as Json;
use tokio::sync::{Notify, mpsc};
use zbus::zvariant::Value;

use crate::i18n::{fill, gettext};
use crate::notify::{self, Notifier};
use crate::rooms::RoomList;
use crate::{call, media, update};

/// What says that there's a call, now and as it's meant to be.
pub const STARTED: [&str; 2] = ["org.matrix.msc4075.rtc.notification", "m.rtc.notification"];
const DECLINED: [&str; 2] = ["org.matrix.msc4310.rtc.decline", "m.rtc.decline"];
/// Longer than this, nobody rings, whatever they say.
const LONGEST: Duration = Duration::from_secs(120);
/// How often to call attention to it again, where nothing rings by itself.
const AGAIN: Duration = Duration::from_secs(8);

/// A call that rings.
#[derive(Clone)]
pub struct Ringing {
    /// The event that says so.
    event: String,
    /// Who calls, by name.
    pub who: String,
    pub video: bool,
    stop: Arc<Notify>,
}

/// The calls that ring now, by room.
pub type Rings = Arc<Mutex<HashMap<OwnedRoomId, Ringing>>>;

/// Someone says that there's a call.
#[derive(Debug, PartialEq)]
struct Start {
    event: String,
    sender: OwnedUserId,
    ring: bool,
    video: bool,
    /// For how much longer, in milliseconds.
    left: u64,
    /// Whether it's for this user by name, or for the whole room.
    named: bool,
    everyone: bool,
}

fn read_start(event: &Json, me: &UserId, now: u64) -> Option<Start> {
    let kind = event.get("type")?.as_str()?;
    if !STARTED.contains(&kind) {
        return None;
    }
    let sender = UserId::parse(event.get("sender")?.as_str()?).ok()?;
    let content = event.get("content")?;
    let sent = event.get("origin_server_ts")?.as_u64()?;
    // The sender's clock may be wrong.
    let said = content.get("sender_ts").and_then(Json::as_u64);
    let from = said.filter(|s| s.abs_diff(sent) < 20_000).unwrap_or(sent);
    let lifetime = content.get("lifetime")?.as_u64()?;
    let left = (from + lifetime.min(LONGEST.as_millis() as u64)).checked_sub(now)?;
    let mentions = content.get("m.mentions");
    let mention = |key: &str| mentions.and_then(|m| m.get(key));
    let users = mention("user_ids").and_then(Json::as_array);
    Some(Start {
        event: event.get("event_id")?.as_str()?.to_owned(),
        ring: content.get("notification_type")?.as_str()? == "ring",
        video: content.get("m.call.intent").and_then(Json::as_str) != Some("audio"),
        named: users.is_some_and(|u| u.iter().any(|u| u.as_str() == Some(me.as_str()))),
        everyone: mention("room").and_then(Json::as_bool) == Some(true),
        sender,
        left,
    })
}

/// Who declines, and what.
pub fn read_decline(event: &Json) -> Option<(OwnedUserId, OwnedEventId)> {
    let kind = event.get("type")?.as_str()?;
    if !DECLINED.contains(&kind) {
        return None;
    }
    let sender = UserId::parse(event.get("sender")?.as_str()?).ok()?;
    let about = event["content"]["m.relates_to"]["event_id"].as_str()?;
    Some((sender, EventId::parse(about).ok()?))
}

/// Rings for calls as they come, until aborted.
pub async fn follow(client: Client, list: RoomList, notifier: Notifier) {
    let Some(me) = client.user_id().map(ToOwned::to_owned) else {
        return;
    };
    let (tx, mut events) = mpsc::unbounded_channel::<(Json, Room)>();
    let handler = client.add_event_handler(move |raw: Raw<AnySyncTimelineEvent>, room: Room| {
        let kind = raw.get_field::<String>("type").ok().flatten();
        let kind = kind.unwrap_or_default();
        if (STARTED.contains(&&*kind) || DECLINED.contains(&&*kind))
            && let Ok(event) = raw.deserialize_as_unchecked::<Json>()
        {
            let _ = tx.send((event, room));
        }
        std::future::ready(())
    });
    let _handler = client.event_handler_drop_guard(handler);
    // Opening a room brings its newest events once more.
    let mut known = HashSet::new();
    while let Some((event, room)) = events.recv().await {
        if let Some((sender, about)) = read_decline(&event) {
            // On another device of the user's.
            if sender == me {
                stop(&list, room.room_id(), Some(about.as_str()));
            }
            continue;
        }
        let now = MilliSecondsSinceUnixEpoch::now().get().into();
        let Some(start) = read_start(&event, &me, now) else {
            continue;
        };
        if !known.insert(start.event.clone()) {
            continue;
        }
        if start.sender == me || !wanted(&client, &room, &start).await {
            continue;
        }
        let (client, list, notifier) = (client.clone(), list.clone(), notifier.clone());
        let working = update::working();
        tokio::spawn(async move {
            let _working = working;
            ring(client, list, notifier, room, start).await;
        });
    }
}

/// Whether the user wants to know about it.
async fn wanted(client: &Client, room: &Room, start: &Start) -> bool {
    use matrix_sdk::notification_settings::RoomNotificationMode;
    if room.cached_user_defined_notification_mode() == Some(RoomNotificationMode::Mute) {
        return false;
    }
    let settings = client.notification_settings().await;
    let all_off = settings.is_push_rule_enabled(RuleKind::Override, ".m.rule.master");
    if all_off.await.unwrap_or(false) {
        return false;
    }
    let levels = room.power_levels().await.ok();
    // Those who may not join aren't asked to.
    if let (Some(levels), Some(me)) = (&levels, client.user_id())
        && !levels.user_can_send_state(me, StateEventType::CallMember)
    {
        return false;
    }
    if start.named {
        return true;
    }
    // Not everyone may call on a whole room.
    let everyone = start.everyone
        && levels.is_some_and(|l| l.user_can_trigger_room_notification(&start.sender));
    let direct = room.is_direct().await.unwrap_or(false);
    everyone || direct
}

/// Stops the ringing in a room, or only that for `event`.
pub fn stop(list: &RoomList, room: &matrix_sdk::ruma::RoomId, event: Option<&str>) {
    let rings = list.rings.lock().unwrap();
    if let Some(ringing) = rings.get(room)
        && event.is_none_or(|e| e == ringing.event)
    {
        ringing.stop.notify_one();
    }
}

/// Tells the caller, and the user's other devices, that they won't answer.
pub async fn decline(list: &RoomList, room: &Room) -> anyhow::Result<()> {
    let ringing = list.rings.lock().unwrap().get(room.room_id()).cloned();
    let Some(ringing) = ringing else {
        return Ok(());
    };
    ringing.stop.notify_one();
    let event = EventId::parse(&ringing.event)?;
    let mut content = RtcDeclineEventContent::new(event.clone());
    content.relates_to = Reference::new(event);
    room.send(content).await?;
    Ok(())
}

async fn ring(client: Client, list: RoomList, notifier: Notifier, room: Room, start: Start) {
    let id = room.room_id().to_owned();
    let Some(me) = client.user_id().map(ToOwned::to_owned) else {
        return;
    };
    // The call's own event can come after this one.
    let mut there = false;
    for _ in 0..20 {
        let members = call::members(&room).await;
        if members.iter().any(|m| m.user == me) {
            return;
        }
        if !members.is_empty() {
            there = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    if !there {
        return;
    }
    let caller = room.get_member_no_sync(&start.sender).await.ok().flatten();
    let who = caller.as_ref().map(|c| c.name().to_owned());
    let who = who.unwrap_or_else(|| start.sender.localpart().to_owned());
    let stop = Arc::new(Notify::new());
    if start.ring {
        let ringing = Ringing {
            event: start.event.clone(),
            who: who.clone(),
            video: start.video,
            stop: stop.clone(),
        };
        let before = list.rings.lock().unwrap().insert(id.clone(), ringing);
        if let Some(before) = before {
            before.stop.notify_one();
        }
        list.tell(&client, &notifier, &id).await;
    }

    let mut changes = room.subscribe_info();
    let alert = Alert::new(
        &notifier,
        &room,
        &who,
        caller.and_then(|c| c.avatar_url().map(ToString::to_string)),
        &start,
    );
    let alert = alert.await;
    alert.show().await;
    let sound = match start.ring {
        true => Sound::start(&notifier, &room).await,
        false => Sound::default(),
    };
    let until = tokio::time::sleep(Duration::from_millis(start.left));
    tokio::pin!(until);
    let mut again = tokio::time::interval(AGAIN);
    again.tick().await;
    loop {
        tokio::select! {
            () = &mut until => break,
            () = stop.notified() => break,
            Some(_) = changes.next() => {
                let members = call::members(&room).await;
                if members.is_empty() || members.iter().any(|m| m.user == me) {
                    break;
                }
            }
            _ = again.tick(), if start.ring && !sound.rings() => alert.show().await,
        }
    }
    sound.stop(&notifier).await;
    alert.withdraw().await;
    if start.ring {
        let gone = {
            let mut rings = list.rings.lock().unwrap();
            // Unless another call rings by now.
            let ours = rings.get(&id).is_some_and(|r| r.event == start.event);
            ours.then(|| rings.remove(&id)).is_some()
        };
        if gone {
            list.tell(&client, &notifier, &id).await;
        }
    }
}

/// The notification of a call.
struct Alert {
    bus: zbus::Connection,
    id: String,
    account: String,
    room: String,
    title: String,
    body: String,
    icon: Option<Vec<u8>>,
    ring: bool,
    video: bool,
    urgent: bool,
}

impl Alert {
    async fn new(
        notifier: &Notifier,
        room: &Room,
        who: &str,
        avatar: Option<String>,
        start: &Start,
    ) -> Self {
        let name = room.display_name().await.map(|n| n.to_string());
        let (title, body) = if start.ring {
            let body = match start.video {
                true => gettext("Video call"),
                false => gettext("Call"),
            };
            (who.to_owned(), body)
        } else {
            let body = fill(&gettext("{who} started a call"), &[("who", who)]);
            (name.unwrap_or_else(|_| who.to_owned()), body)
        };
        let picture = avatar.unwrap_or_default();
        let limit = Duration::from_secs(2);
        let icon = tokio::time::timeout(limit, media::fetch_icon(&notifier.client, &picture));
        Self {
            bus: notifier.bus.clone(),
            id: format!("call-{}", notifier.id(room.room_id().as_str())),
            account: notifier.account.clone(),
            room: room.room_id().to_string(),
            title,
            body: notify::for_account(body, &notifier.client),
            icon: icon.await.ok().flatten(),
            ring: start.ring,
            video: start.video,
            urgent: urgent(notifier, room),
        }
    }

    async fn show(&self) {
        let target = || Value::from((self.account.as_str(), self.room.as_str()));
        let button = |label: String, action: &'static str, purpose: Option<&'static str>| {
            let mut button: HashMap<&str, Value<'_>> = HashMap::from([
                ("label", label.into()),
                ("action", action.into()),
                ("target", target()),
            ]);
            if let Some(purpose) = purpose {
                button.insert("purpose", purpose.into());
            }
            button
        };
        let mut notification: HashMap<&str, Value<'_>> = HashMap::from([
            ("title", self.title.as_str().into()),
            ("body", self.body.as_str().into()),
            ("display-hint", vec!["show-as-new"].into()),
            ("default-action", "app.open-room".into()),
            ("default-action-target", target()),
        ]);
        if self.ring {
            notification.insert("category", "call.incoming".into());
            // GNOME shows urgent ones even during Do Not Disturb.
            let priority = if self.urgent { "urgent" } else { "high" };
            notification.insert("priority", priority.into());
            let mut buttons = vec![button(
                gettext("Decline"),
                "app.decline-call",
                Some("call.decline"),
            )];
            if self.video {
                // Without a purpose: they'd look the same.
                buttons.push(button(gettext("Voice"), "app.answer-unseen", None));
                buttons.push(button(gettext("Video"), "app.answer-call", None));
            } else {
                let purpose = Some("call.accept");
                buttons.push(button(gettext("Answer"), "app.answer-call", purpose));
            }
            notification.insert("buttons", buttons.into());
        } else {
            notification.insert("priority", "high".into());
            let buttons = vec![button(gettext("Join"), "app.answer-call", None)];
            notification.insert("buttons", buttons.into());
        }
        if let Some(icon) = &self.icon {
            notification.insert("icon", Value::from(("bytes", Value::from(icon.clone()))));
        }
        if let Err(e) = notify::add(&self.bus, &self.id, notification).await {
            tracing::warn!("the portal refused a call's notification: {e}");
        }
    }

    async fn withdraw(&self) {
        notify::remove(&self.bus, &self.id).await;
    }
}

/// Whether the user wants to hear of this room even when not to be disturbed.
fn urgent(notifier: &Notifier, room: &Room) -> bool {
    let me = notifier.client.user_id().map_or("", |u| u.as_str());
    let choices = notifier.settings.choices(me, room.room_id().as_str());
    choices.urgent
}

const FEEDBACK: &str = "org.sigxcpu.Feedback";

/// Ringing and shaking, where there is feedbackd: on phones.
#[derive(Default)]
struct Sound(Option<u32>);

impl Sound {
    async fn start(notifier: &Notifier, room: &Room) -> Self {
        let bus = &notifier.bus;
        let Ok(feedback) = zbus::Proxy::new(bus, FEEDBACK, "/org/sigxcpu/Feedback", FEEDBACK).await
        else {
            return Self(None);
        };
        let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
        if urgent(notifier, room) {
            hints.insert("important", true.into());
            hints.insert("profile", "full".into());
        }
        // Over and over, until it's stopped.
        let request = (spoon_dbus::APP_ID, "phone-incoming-call", hints, 0i32);
        let asked: zbus::Result<u32> = feedback.call("TriggerFeedback", &request).await;
        Self(asked.ok())
    }

    fn rings(&self) -> bool {
        self.0.is_some()
    }

    async fn stop(self, notifier: &Notifier) {
        let Some(id) = self.0 else { return };
        let path = "/org/sigxcpu/Feedback";
        if let Ok(feedback) = zbus::Proxy::new(&notifier.bus, FEEDBACK, path, FEEDBACK).await {
            let _: zbus::Result<()> = feedback.call("EndFeedback", &(id,)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn who_rings() {
        let me = <&UserId>::try_from("@me:example.org").unwrap();
        let mut event = json!({
            "type": STARTED[0],
            "event_id": "$a",
            "sender": "@ann:example.org",
            "origin_server_ts": 100_000,
            "content": {
                "notification_type": "ring",
                "sender_ts": 99_000,
                "lifetime": 30_000,
                "m.call.intent": "audio",
                "m.mentions": { "user_ids": [], "room": true },
            },
        });
        let start = read_start(&event, me, 109_000).unwrap();
        assert_eq!((start.ring, start.video, start.left), (true, false, 20_000));
        assert_eq!((start.named, start.everyone), (false, true));
        assert_eq!(read_start(&event, me, 130_000), None);
        // A clock that's far off.
        event["content"]["sender_ts"] = json!(5);
        assert_eq!(read_start(&event, me, 109_000).unwrap().left, 21_000);
        event["content"]["m.mentions"] = json!({ "user_ids": ["@me:example.org"] });
        assert!(read_start(&event, me, 109_000).unwrap().named);
        event["type"] = json!("m.room.message");
        assert_eq!(read_start(&event, me, 109_000), None);
    }
}
