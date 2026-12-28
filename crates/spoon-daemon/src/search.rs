//! Looks for words in the messages kept on this device.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use anyhow::Context;
use matrix_sdk::deserialized_responses::TimelineEvent;
use matrix_sdk::ruma::api::client::search::search_events;
use matrix_sdk::ruma::api::client::search::search_events::v3::{
    Categories, Criteria, OrderBy, SearchKeys,
};
use matrix_sdk::ruma::events::room::message::{MessageType, Relation};
use matrix_sdk::ruma::events::{
    AnySyncMessageLikeEvent, AnySyncTimelineEvent, SyncMessageLikeEvent,
};
use matrix_sdk::ruma::profile::DisplayName;
use matrix_sdk::ruma::{OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, uint};
use matrix_sdk::{Client, EncryptionState, Room};
use spoon_dbus::Dict;

use crate::items::put;
use crate::markup;

/// How many to show of a search in every room.
const AT_MOST: usize = 100;

#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub id: OwnedEventId,
    pub sender: OwnedUserId,
    pub time: u64,
    pub body: String,
    /// Of a file: `image`, `video`, `audio` or `file`, and its name.
    pub file: Option<(&'static str, String)>,
    /// The same without what its sender covered up, if they did.
    covered: Option<String>,
}

impl Hit {
    /// What to show of it.
    pub fn shown(self) -> String {
        self.covered.unwrap_or(self.body)
    }
}

/// The messages that have all the words, newest first, as they read now.
pub fn find(events: &[TimelineEvent], words: &str) -> Vec<Hit> {
    let words: Vec<String> = words.split_whitespace().map(str::to_lowercase).collect();
    if words.is_empty() {
        return Vec::new();
    }
    let mut hits = all(events);
    hits.retain(|m| {
        let body = m.body.to_lowercase();
        words.iter().all(|w| body.contains(w.as_str()))
    });
    hits
}

/// Every message, newest first, as they read now.
pub fn all(events: &[TimelineEvent]) -> Vec<Hit> {
    let mut messages: HashMap<OwnedEventId, Hit> = HashMap::new();
    // What a message was changed to last, by whom and when.
    let mut edits: HashMap<OwnedEventId, (u64, OwnedUserId, String, Option<String>)> =
        HashMap::new();
    for event in events {
        let Ok(AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomMessage(
            SyncMessageLikeEvent::Original(message),
        ))) = event.raw().deserialize()
        else {
            continue;
        };
        let time = u64::from(message.origin_server_ts.0);
        if let Some(Relation::Replacement(edit)) = &message.content.relates_to {
            let body = text(&edit.new_content.msgtype);
            let covered = covered(&edit.new_content.msgtype);
            let known = edits.get(&edit.event_id);
            if known.is_none_or(|(at, ..)| *at < time) {
                edits.insert(edit.event_id.clone(), (time, message.sender, body, covered));
            }
            continue;
        }
        let hit = Hit {
            id: message.event_id.clone(),
            sender: message.sender,
            time,
            body: text(&message.content.msgtype),
            file: file(&message.content.msgtype),
            covered: covered(&message.content.msgtype),
        };
        messages.insert(message.event_id, hit);
    }
    for (id, (_, by, body, covered)) in edits {
        if let Some(message) = messages.get_mut(&id)
            && message.sender == by
        {
            message.body = body;
            message.covered = covered;
        }
    }
    let mut hits: Vec<Hit> = messages.into_values().collect();
    hits.sort_by(|a, b| b.time.cmp(&a.time).then_with(|| b.id.cmp(&a.id)));
    hits
}

/// The messages of a room that are on this device.
pub async fn stored(client: &Client, room: &RoomId) -> anyhow::Result<Vec<TimelineEvent>> {
    let store = client.event_cache_store().lock().await?;
    let store = store.as_clean().context("try again")?;
    let mut events = Vec::new();
    // Encrypted ones are kept under the type they had on the way.
    for kind in ["m.room.message", "m.room.encrypted"] {
        let some = store.get_room_events(room, Some(kind), None).await?;
        events.extend(some.into_iter().map(Into::into));
    }
    Ok(events)
}

/// Looks in every joined room, on this device and, with `server`, in what the
/// server can read. The newest first.
pub async fn everywhere(
    client: &Client,
    words: &str,
    server: bool,
) -> anyhow::Result<Vec<(Room, Hit)>> {
    let mut found: HashMap<OwnedEventId, (Room, Hit)> = HashMap::new();
    let rooms = client.joined_rooms();
    for room in &rooms {
        let events = stored(client, room.room_id()).await?;
        for hit in find(&events, words).into_iter().take(AT_MOST) {
            found.insert(hit.id.clone(), (room.clone(), hit));
        }
    }
    if server && !words.trim().is_empty() {
        for (room, hit) in on_server(client, &rooms, words).await? {
            // What's here is as it reads now.
            found.entry(hit.id.clone()).or_insert((room, hit));
        }
    }
    let mut found: Vec<_> = found.into_values().collect();
    found.sort_by(|(_, a), (_, b)| b.time.cmp(&a.time).then_with(|| b.id.cmp(&a.id)));
    found.truncate(AT_MOST);
    Ok(found)
}

/// A server can't read encrypted rooms, so it isn't asked about those.
async fn on_server(
    client: &Client,
    rooms: &[Room],
    words: &str,
) -> anyhow::Result<Vec<(Room, Hit)>> {
    let open: HashMap<OwnedRoomId, &Room> = rooms
        .iter()
        .filter(|r| matches!(r.encryption_state(), EncryptionState::NotEncrypted))
        .map(|r| (r.room_id().to_owned(), r))
        .collect();
    if open.is_empty() {
        return Ok(Vec::new());
    }
    let mut criteria = Criteria::new(words.to_owned());
    criteria.keys = Some(vec![SearchKeys::ContentBody]);
    criteria.order_by = Some(OrderBy::Recent);
    criteria.filter.rooms = Some(open.keys().cloned().collect());
    criteria.filter.limit = Some(uint!(50));
    let mut categories = Categories::new();
    categories.room_events = Some(criteria);
    let answer = client
        .send(search_events::v3::Request::new(categories))
        .await?;
    let mut hits = Vec::new();
    for result in answer.search_categories.room_events.results {
        let Some(event) = result.result else { continue };
        let Ok(Some(id)) = event.get_field::<OwnedRoomId>("room_id") else {
            continue;
        };
        let Some(room) = open.get(&id) else { continue };
        let event = TimelineEvent::from_plaintext(event.cast_unchecked());
        hits.extend(all(&[event]).into_iter().map(|hit| ((*room).clone(), hit)));
    }
    Ok(hits)
}

/// The names of those senders whom the rooms' lists of members lack so far.
pub async fn strangers(client: &Client, found: &[(Room, Hit)]) -> HashMap<OwnedUserId, String> {
    let mut asking = tokio::task::JoinSet::new();
    let mut seen = HashSet::new();
    for (room, hit) in found {
        if seen.len() >= 20 {
            break;
        }
        let known = room.get_member_no_sync(&hit.sender).await;
        if known.is_ok_and(|m| m.is_some()) || !seen.insert(hit.sender.clone()) {
            continue;
        }
        let (client, user) = (client.clone(), hit.sender.clone());
        asking.spawn(async move {
            let asked = async { client.account().fetch_user_profile_of(&user).await };
            let profile = tokio::time::timeout(Duration::from_secs(5), asked).await;
            let name = profile.ok()?.ok()?.get_static::<DisplayName>().ok()??;
            Some((user, name))
        });
    }
    asking.join_all().await.into_iter().flatten().collect()
}

/// What was found, for the window.
pub async fn describe(room: &Room, found: Vec<Hit>) -> Vec<Dict> {
    let mut dicts = Vec::new();
    for hit in found {
        dicts.push(describe_one(room, hit).await);
    }
    dicts
}

pub async fn describe_one(room: &Room, hit: Hit) -> Dict {
    let member = room.get_member_no_sync(&hit.sender).await.ok().flatten();
    let name = member.as_ref().map_or_else(
        || hit.sender.localpart().to_owned(),
        |m| m.name().to_owned(),
    );
    let avatar = member
        .and_then(|m| m.avatar_url().map(ToString::to_string))
        .unwrap_or_default();
    let mut dict = Dict::new();
    put(&mut dict, "id", hit.id.as_str());
    put(&mut dict, "sender", hit.sender.as_str());
    put(&mut dict, "sender-name", name);
    put(&mut dict, "sender-avatar", avatar);
    put(&mut dict, "time", hit.time);
    if let Some((kind, name)) = &hit.file {
        put(&mut dict, "type", *kind);
        put(&mut dict, "filename", name.as_str());
    }
    put(&mut dict, "body", hit.shown());
    dict
}

fn covered(message: &MessageType) -> Option<String> {
    let html = match message {
        MessageType::Text(m) => m.formatted.as_ref(),
        MessageType::Notice(m) => m.formatted.as_ref(),
        MessageType::Emote(m) => m.formatted.as_ref(),
        _ => None,
    }?;
    if !html.body.contains("data-mx-spoiler") {
        return None;
    }
    markup::covered(&html.body)
}

fn file(message: &MessageType) -> Option<(&'static str, String)> {
    Some(match message {
        MessageType::Image(m) => ("image", m.filename().to_owned()),
        MessageType::Video(m) => ("video", m.filename().to_owned()),
        MessageType::Audio(m) => ("audio", m.filename().to_owned()),
        MessageType::File(m) => ("file", m.filename().to_owned()),
        _ => return None,
    })
}

fn text(message: &MessageType) -> String {
    match message {
        // The caption, or else the name.
        MessageType::Image(m) => m.body.clone(),
        MessageType::Video(m) => m.body.clone(),
        MessageType::Audio(m) => m.body.clone(),
        MessageType::File(m) => m.body.clone(),
        MessageType::VerificationRequest(_) => String::new(),
        other => other.body().to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use matrix_sdk::ruma::serde::Raw;
    use serde_json::json;

    use super::*;

    fn event(id: &str, by: &str, time: u64, body: &str, edits: Option<&str>) -> TimelineEvent {
        let mut content = json!({"msgtype": "m.text", "body": body});
        if let Some(edits) = edits {
            content["m.new_content"] = json!({"msgtype": "m.text", "body": body});
            content["m.relates_to"] = json!({"rel_type": "m.replace", "event_id": edits});
        }
        let raw = json!({
            "type": "m.room.message", "event_id": id, "sender": by,
            "origin_server_ts": time, "content": content,
        });
        TimelineEvent::from_plaintext(Raw::new(&raw).unwrap().cast_unchecked())
    }

    #[test]
    fn finds_what_messages_say_now() {
        let events = [
            event("$1", "@a:b.c", 1, "Soup spoons", None),
            event("$2", "@a:b.c", 2, "Tea SPOONS and soup", None),
            event("$3", "@a:b.c", 3, "Forks", None),
            event("$4", "@a:b.c", 4, "Soup forks, spoons too", Some("$3")),
            event("$5", "@a:b.c", 5, "No longer", Some("$1")),
            // Not theirs to change.
            event("$6", "@x:b.c", 6, "Nothing", Some("$2")),
        ];
        let ids = |words| -> Vec<String> {
            let hits = find(&events, words);
            hits.iter().map(|h| h.id.to_string()).collect()
        };
        assert_eq!(ids("spoons SOUP"), ["$3", "$2"]);
        assert_eq!(ids("nothing"), [""; 0]);
        assert_eq!(ids("  "), [""; 0]);
    }
}
