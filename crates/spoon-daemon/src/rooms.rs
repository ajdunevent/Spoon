//! `net.dunevent.Spoon.Rooms`: the account's room list.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context;
use futures_util::StreamExt;
use matrix_sdk::deserialized_responses::{SyncOrStrippedState, TimelineEvent};
use matrix_sdk::latest_events::LatestEventValue as LatestEvent;
use matrix_sdk::notification_settings::RoomNotificationMode;
use matrix_sdk::ruma::ServerName;
use matrix_sdk::ruma::api::client::directory::get_public_rooms_filtered::v3::Request as PublicRooms;
use matrix_sdk::ruma::api::client::receipt::create_receipt::v3::ReceiptType;
use matrix_sdk::ruma::api::client::room::Visibility;
use matrix_sdk::ruma::api::client::room::create_room::v3::{
    CreationContent, Request as CreateRoomRequest, RoomPreset,
};
use matrix_sdk::ruma::events::InitialStateEvent;
use matrix_sdk::ruma::events::StateEventType;
use matrix_sdk::ruma::events::SyncStateEvent;
use matrix_sdk::ruma::events::ignored_user_list::IgnoredUserListEventContent;
use matrix_sdk::ruma::events::room::encryption::RoomEncryptionEventContent;
use matrix_sdk::ruma::events::room::join_rules::{
    AllowRule, JoinRule, Restricted, RoomJoinRulesEventContent,
};
use matrix_sdk::ruma::events::room::member::MembershipState;
use matrix_sdk::ruma::events::room::tombstone::RoomTombstoneEventContent;
use matrix_sdk::ruma::events::space::child::{SpaceChildEventContent, SyncSpaceChildEvent};
use matrix_sdk::ruma::events::space::parent::SpaceParentEventContent;
use matrix_sdk::ruma::events::typing::SyncTypingEvent;
use matrix_sdk::ruma::matrix_uri::MatrixId;
use matrix_sdk::ruma::room::RoomType;
use matrix_sdk::ruma::serde::Raw;
use matrix_sdk::ruma::{
    EventId, MatrixToUri, MatrixUri, OwnedEventId, OwnedRoomId, OwnedRoomOrAliasId,
    OwnedServerName, OwnedUserId, RoomId, UserId,
};
use matrix_sdk::sync::RoomUpdates;
use matrix_sdk::{
    BaseRoom, Client, ComposerDraft, ComposerDraftType, EncryptionState, Room, RoomState,
};
use matrix_sdk_ui::room_list_service::RoomListService;
use matrix_sdk_ui::spaces::SpaceService;
use matrix_sdk_ui::spaces::room_list::{SpaceRoomList, SpaceRoomListPaginationState};
use matrix_sdk_ui::timeline::{LatestEventValue, RoomExt};
use serde::{Deserialize, Serialize};
use spoon_dbus::{Dict, Pack, ROOMS_API_VERSION};
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::RecvError;
use zbus::message::Header;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedObjectPath};

use crate::access;
use crate::call::{self, Calls};
use crate::i18n::gettext;
use crate::items::{preview, profile_avatar, profile_name, put};
use crate::notify::Notifier;
use crate::problem::failed;
use crate::replies::Replies;
use crate::ring::{self, Rings};
use crate::room::{OpenRoom, RoomInterface};
use crate::secrets::hex;
use crate::settings::Settings;
use crate::{attached, media, own, packs, photo, search, used};

/// One sync touches many rooms many times: collect what changed for this long
/// before telling the window.
const SETTLE: Duration = Duration::from_millis(100);

/// A room as the window's list shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct Summary {
    pub name: String,
    topic: String,
    pub avatar: String,
    pub membership: &'static str,
    direct: bool,
    person: String,
    space: bool,
    /// Whether the user may put rooms in a space.
    can_fill: bool,
    /// The rooms in a space, by ID.
    children: Vec<String>,
    encryption: &'static str,
    members: u64,
    pub messages: u64,
    pub unread: u64,
    mentions: u64,
    marked_unread: bool,
    favourite: bool,
    /// Anyone can join.
    public: bool,
    low_priority: bool,
    /// Pinned messages, by ID.
    pinned: Vec<String>,
    recency: u64,
    notify: &'static str,
    pub preview: String,
    pub preview_sender: String,
    preview_from: String,
    /// The picture of who wrote it.
    pub sender_avatar: String,
    time: u64,
    successor: String,
    /// The user is in the room that replaced this one.
    replaced: bool,
    predecessor: String,
    draft: Draft,
    /// How many files are to go with it.
    attached: u32,
    /// Who is in the room's call: their IDs, first come first.
    call: Vec<String>,
    call_video: bool,
    /// Who calls now, by name, and whether with a camera.
    ringing: Option<(String, bool)>,
    /// Who sent an invitation: ID, name and picture.
    inviter: (String, String, String),
}

/// What the user was writing in a room.
#[derive(Clone, Debug, Default, PartialEq)]
struct Draft {
    text: String,
    /// The message it answers, and what to show of that.
    reply: (String, String),
    mentions: Vec<(String, String)>,
}

/// What the SDK has no place for in a draft. It goes where formatted text
/// would, which Spoon has none of.
#[derive(Default, Serialize, Deserialize)]
struct DraftExtras {
    about: String,
    mentions: Vec<(String, String)>,
}

impl Draft {
    fn to_kept(&self) -> anyhow::Result<ComposerDraft> {
        let extras = DraftExtras {
            about: self.reply.1.clone(),
            mentions: self.mentions.clone(),
        };
        Ok(ComposerDraft {
            plain_text: self.text.clone(),
            html_text: Some(serde_json::to_string(&extras)?),
            draft_type: if self.reply.0.is_empty() {
                ComposerDraftType::NewMessage
            } else {
                ComposerDraftType::Reply {
                    event_id: EventId::parse(&self.reply.0)?,
                }
            },
            attachments: Vec::new(),
        })
    }

    fn from_kept(kept: ComposerDraft) -> Self {
        let extras: DraftExtras = kept
            .html_text
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default();
        let to = match kept.draft_type {
            ComposerDraftType::Reply { event_id } => event_id.to_string(),
            _ => String::new(),
        };
        Self {
            text: kept.plain_text,
            reply: (to, extras.about),
            mentions: extras.mentions,
        }
    }
}

/// Whether the user may put rooms in a space, and take them out.
async fn can_fill(space: &Room) -> bool {
    if !space.is_space() || space.state() != RoomState::Joined {
        return false;
    }
    let levels = space.power_levels().await;
    levels.is_ok_and(|l| l.user_can_send_state(space.own_user_id(), StateEventType::SpaceChild))
}

async fn children(space: &Room) -> Vec<String> {
    if !space.is_space() {
        return Vec::new();
    }
    let events = space.get_state_events_static::<SpaceChildEventContent>();
    let mut children: Vec<String> = events
        .await
        .unwrap_or_default()
        .iter()
        .filter_map(|raw| match raw.deserialize().ok()? {
            SyncOrStrippedState::Sync(SyncStateEvent::Original(e)) => {
                // Without a server, it has been taken out.
                (!e.content.via.is_empty()).then(|| e.state_key.to_string())
            }
            _ => None,
        })
        .collect();
    children.sort();
    children
}

impl Summary {
    /// None for a room that isn't in the list (left, or banned from).
    async fn of(room: &Room) -> Option<Self> {
        let membership = match room.state() {
            RoomState::Joined => "joined",
            RoomState::Invited => "invited",
            RoomState::Knocked => "knocked",
            RoomState::Left | RoomState::Banned => return None,
        };
        let name = match room.display_name().await {
            Ok(name) => name.to_string(),
            Err(e) => {
                tracing::warn!(room = %room.room_id(), "no name: {e}");
                room.room_id().to_string()
            }
        };
        let direct = room.is_direct().await.unwrap_or(false);
        let (preview, preview_sender, time, sender_avatar, preview_from) =
            newest(room, direct).await;
        let successor = room.successor_room().map(|s| s.room_id);
        let call = match membership {
            "joined" => call::members(room).await,
            _ => Vec::new(),
        };
        Some(Self {
            attached: 0,
            name,
            topic: room.topic().unwrap_or_default(),
            avatar: avatar(room, direct).await,
            membership,
            direct,
            person: if direct {
                other(room).await
            } else {
                String::new()
            },
            space: room.is_space(),
            children: children(room).await,
            can_fill: can_fill(room).await,
            encryption: match room.encryption_state() {
                EncryptionState::Encrypted => "encrypted",
                EncryptionState::NotEncrypted => "none",
                EncryptionState::Unknown => "unknown",
            },
            members: room.joined_members_count(),
            messages: room.num_unread_messages(),
            unread: room.num_unread_notifications(),
            mentions: room.num_unread_mentions(),
            marked_unread: room.is_marked_unread(),
            favourite: room.is_favourite(),
            low_priority: room.is_low_priority(),
            public: room.is_public().unwrap_or(false),
            pinned: room
                .pinned_event_ids()
                .unwrap_or_default()
                .iter()
                .map(ToString::to_string)
                .collect(),
            recency: room.recency_stamp().map_or(0, u64::from),
            notify: match room.cached_user_defined_notification_mode() {
                Some(RoomNotificationMode::AllMessages) => "all",
                Some(RoomNotificationMode::MentionsAndKeywordsOnly) => "mentions",
                Some(RoomNotificationMode::Mute) => "mute",
                None => "default",
            },
            preview,
            preview_sender,
            preview_from,
            sender_avatar,
            time,
            replaced: successor
                .as_ref()
                .and_then(|id| room.client().get_room(id))
                .is_some_and(|r| r.state() == RoomState::Joined),
            successor: successor.map_or_else(String::new, |id| id.to_string()),
            predecessor: room
                .predecessor_room()
                .map_or_else(String::new, |p| p.room_id.to_string()),
            draft: Draft::default(),
            ringing: None,
            call_video: call.iter().any(|m| m.video),
            call: {
                let mut users: Vec<String> = Vec::new();
                for member in &call {
                    if !users.iter().any(|u| *u == member.user) {
                        users.push(member.user.to_string());
                    }
                }
                users
            },
            inviter: inviter(room).await,
        })
    }

    fn to_dict(&self, id: &RoomId) -> Dict {
        let mut dict = Dict::new();
        put(&mut dict, "id", id.as_str());
        put(&mut dict, "name", self.name.as_str());
        put(&mut dict, "topic", self.topic.as_str());
        put(&mut dict, "avatar", self.avatar.as_str());
        put(&mut dict, "membership", self.membership);
        put(&mut dict, "direct", self.direct);
        put(&mut dict, "person", self.person.as_str());
        put(&mut dict, "space", self.space);
        if self.space {
            put(&mut dict, "children", self.children.clone());
            put(&mut dict, "can-fill", self.can_fill);
        }
        put(&mut dict, "encryption", self.encryption);
        put(&mut dict, "members", self.members);
        put(&mut dict, "messages", self.messages);
        put(&mut dict, "unread", self.unread);
        put(&mut dict, "mentions", self.mentions);
        put(&mut dict, "marked-unread", self.marked_unread);
        put(&mut dict, "notify", self.notify);
        put(&mut dict, "favourite", self.favourite);
        put(&mut dict, "low-priority", self.low_priority);
        put(&mut dict, "public", self.public);
        put(&mut dict, "pinned", self.pinned.clone());
        put(&mut dict, "recency", self.recency);
        put(&mut dict, "preview", self.preview.as_str());
        put(&mut dict, "preview-sender", self.preview_sender.as_str());
        put(&mut dict, "preview-from", self.preview_from.as_str());
        put(&mut dict, "time", self.time);
        put(&mut dict, "successor", self.successor.as_str());
        put(&mut dict, "replaced", self.replaced);
        put(&mut dict, "predecessor", self.predecessor.as_str());
        if !self.call.is_empty() {
            put(&mut dict, "call", self.call.clone());
            put(&mut dict, "call-video", self.call_video);
        }
        if let Some((who, video)) = &self.ringing {
            put(&mut dict, "ringing", who.as_str());
            put(&mut dict, "ringing-video", *video);
        }
        put(&mut dict, "inviter", self.inviter.0.as_str());
        put(&mut dict, "inviter-name", self.inviter.1.as_str());
        put(&mut dict, "inviter-avatar", self.inviter.2.as_str());
        if self.attached > 0 {
            put(&mut dict, "draft-files", self.attached);
        }
        if self.draft != Draft::default() {
            let Draft {
                text,
                reply: (reply, about),
                mentions,
            } = self.draft.clone();
            put(&mut dict, "draft", text);
            put(&mut dict, "draft-reply", reply);
            put(&mut dict, "draft-about", about);
            put(&mut dict, "draft-mentions", mentions);
        }
        dict
    }
}

async fn inviter(room: &Room) -> (String, String, String) {
    if room.state() != RoomState::Invited {
        return Default::default();
    }
    let Ok(invite) = room.invite_details().await else {
        return Default::default();
    };
    let (name, avatar) = match &invite.inviter {
        Some(member) => (
            member.name().to_owned(),
            member.avatar_url().map(ToString::to_string),
        ),
        None => (invite.inviter_id.localpart().to_owned(), None),
    };
    (
        invite.inviter_id.to_string(),
        name,
        avatar.unwrap_or_default(),
    )
}

/// The other person in a direct chat, unless there are several.
async fn other(room: &Room) -> String {
    let targets = room.direct_targets();
    let mut users = targets.iter().filter_map(|t| t.as_user_id());
    if let Some(user) = users.next() {
        return match users.next() {
            None => user.to_string(),
            Some(_) => String::new(),
        };
    }
    match room.heroes().await.as_slice() {
        [hero] => hero.user_id.to_string(),
        _ => String::new(),
    }
}

/// The room's picture. Direct chats seldom have one: the other person's.
async fn avatar(room: &Room, direct: bool) -> String {
    if let Some(uri) = room.avatar_url() {
        return uri.to_string();
    }
    if !direct {
        return String::new();
    }
    // What the server says about the others in the room, if it does.
    let heroes = room.heroes().await;
    if let Some(uri) = heroes.into_iter().find_map(|h| h.avatar_url) {
        return uri.to_string();
    }
    for target in room.direct_targets() {
        let Some(user) = target.as_user_id() else {
            continue;
        };
        if let Ok(Some(member)) = room.get_member_no_sync(user).await
            && let Some(uri) = member.avatar_url()
        {
            return uri.to_string();
        }
    }
    String::new()
}

/// The newest message: what it says, who said it, when, their picture, and
/// their ID.
type Newest = (String, String, u64, String, String);

async fn newest(room: &Room, direct: bool) -> Newest {
    let (time, sender, own, profile, content) = match RoomExt::latest_event(room).await {
        LatestEventValue::Remote {
            timestamp,
            sender,
            is_own,
            profile,
            content,
        } => (timestamp, sender, is_own, profile, content),
        LatestEventValue::Local {
            timestamp,
            sender,
            profile,
            content,
            ..
        } => (timestamp, sender, true, profile, content),
        LatestEventValue::RemoteInvite { .. } | LatestEventValue::None => {
            return Default::default();
        }
    };
    let name = profile_name(&sender, &profile);
    let text = preview(&name, &content);
    // What isn't a message says who did it already.
    let named = if content.as_msglike().is_none() {
        String::new()
    } else if own {
        gettext("You")
    } else if direct {
        String::new()
    } else {
        name
    };
    let picture = profile_avatar(&profile);
    (text, named, u64::from(time.0), picture, sender.to_string())
}

/// The list as last told to the window. Cheap to clone.
#[derive(Clone, Default)]
pub struct RoomList {
    list: Arc<Mutex<HashMap<OwnedRoomId, Summary>>>,
    /// Notification settings just chosen. The server's answers to earlier
    /// choices may still be on their way, and would undo them for a while.
    chosen: Arc<Mutex<HashMap<OwnedRoomId, (&'static str, Instant)>>>,
    /// What the user was writing, as it is in the account's database.
    drafts: Arc<Mutex<HashMap<OwnedRoomId, Draft>>>,
    /// How many files are to go with it.
    attached: Arc<Mutex<HashMap<OwnedRoomId, u32>>>,
    pub rings: Rings,
    pub replies: Replies,
}

/// How long a choice stands against what the server says.
const CHOSEN: Duration = Duration::from_secs(10);

impl RoomList {
    /// Looks at `ids` again. Returns what is new or different, and what left.
    async fn refresh(
        &self,
        client: &Client,
        ids: impl IntoIterator<Item = OwnedRoomId>,
        notifier: Option<&Notifier>,
    ) -> (Vec<Dict>, Vec<String>) {
        let (mut changed, mut removed) = (Vec::new(), Vec::new());
        let mut ids: BTreeSet<OwnedRoomId> = ids.into_iter().collect();
        // Being in a room or not matters to the one it replaced.
        let replaced = ids
            .iter()
            .filter_map(|id| Some(client.get_room(id)?.predecessor_room()?.room_id));
        ids.extend(replaced.collect::<Vec<_>>());
        for id in ids {
            let mut now = match client.get_room(&id) {
                Some(room) => Summary::of(&room).await,
                None => None,
            };
            if let Some(now) = &mut now {
                let attached = self.attached.lock().unwrap().get(&id).copied();
                now.attached = attached.unwrap_or(0);
                now.draft = self
                    .drafts
                    .lock()
                    .unwrap()
                    .get(&id)
                    .cloned()
                    .unwrap_or_default();
                let (unread, mentions) = match client.get_room(&id) {
                    Some(room) => self.replies.count(&room, now.messages).await,
                    None => (0, 0),
                };
                now.unread += unread;
                now.mentions += mentions;
                let rings = self.rings.lock().unwrap();
                now.ringing = rings.get(&id).map(|r| (r.who.clone(), r.video));
            }
            if let (Some(now), Some((mode, when))) =
                (&mut now, self.chosen.lock().unwrap().get(&id))
                && when.elapsed() < CHOSEN
            {
                now.notify = mode;
            }
            let mut list = self.list.lock().unwrap();
            match now {
                Some(now) if list.get(&id) != Some(&now) => {
                    changed.push(now.to_dict(&id));
                    if let Some(notifier) = notifier {
                        notifier.changed(self, id.as_str(), list.get(&id), &now);
                    }
                    list.insert(id, now);
                }
                Some(_) => {}
                None if list.remove(&id).is_some() => {
                    if let Some(notifier) = notifier {
                        notifier.withdraw(id.as_str());
                    }
                    removed.push(id.to_string());
                }
                None => {}
            }
        }
        (changed, removed)
    }

    /// Every room worth looking at: those the client knows and those listed.
    fn all(&self, client: &Client) -> BTreeSet<OwnedRoomId> {
        let mut ids: BTreeSet<_> = self.list.lock().unwrap().keys().cloned().collect();
        ids.extend(client.rooms().iter().map(|r| r.room_id().to_owned()));
        ids
    }

    pub fn get(&self, room: &str) -> Option<Summary> {
        let id = RoomId::parse(room).ok()?;
        self.list.lock().unwrap().get(&id).cloned()
    }

    pub fn unread(&self) -> u64 {
        let list = self.list.lock().unwrap();
        let shown = list.values().filter(|r| !r.replaced);
        shown.map(|r| r.unread).sum()
    }

    /// Reads the list from the local database, before the first sync.
    pub async fn fill(&self, client: &Client) {
        for room in client.joined_rooms() {
            if let Ok(Some(kept)) = room.load_composer_draft(None).await {
                let mut drafts = self.drafts.lock().unwrap();
                drafts.insert(room.room_id().to_owned(), Draft::from_kept(kept));
            }
            self.count_attached(&room).await;
        }
        self.refresh(client, self.all(client), None).await;
    }

    async fn count_attached(&self, room: &Room) {
        let count = u32::try_from(attached::list(room).await.len()).unwrap_or(u32::MAX);
        let id = room.room_id().to_owned();
        self.attached.lock().unwrap().insert(id, count);
    }

    /// Looks at one room again, and tells the window.
    pub async fn tell(&self, client: &Client, notifier: &Notifier, room: &RoomId) {
        let (changed, removed) = self.refresh(client, [room.to_owned()], None).await;
        if changed.is_empty() && removed.is_empty() {
            return;
        }
        if let Ok(emitter) = SignalEmitter::new(&notifier.bus, notifier.account.as_str()) {
            let _ = Rooms::rooms_changed(&emitter, changed, removed).await;
        }
    }

    /// Every room in it.
    pub fn ids(&self) -> Vec<String> {
        let list = self.list.lock().unwrap();
        list.keys().map(ToString::to_string).collect()
    }

    /// Keeps the list current and tells the window, until aborted.
    ///
    /// `quiet_until`: an account that was just added brings its unread
    /// messages with it, which are nothing new.
    pub async fn follow(
        self,
        client: Client,
        path: ObjectPath<'static>,
        notifier: Notifier,
        quiet_until: Instant,
    ) {
        let bus = notifier.bus.clone();
        // Notification settings, changed here or on another device.
        let settings = client.notification_settings().await;
        let mut rules = settings.subscribe_to_changes();
        let mut updates = client.room_info_notable_update_receiver();
        let watched = client.observe_events::<SyncSpaceChildEvent, Room>();
        let mut spaces = watched.subscribe();
        // Whatever changed between fill() and subscribing just now.
        let mut dirty = self.all(&client);
        loop {
            let settle = tokio::time::sleep(SETTLE);
            tokio::pin!(settle);
            let mut closed = false;
            loop {
                tokio::select! {
                    update = updates.recv() => match update {
                        Ok(update) => { dirty.insert(update.room_id); }
                        // Too many at once to say which.
                        Err(RecvError::Lagged(_)) => dirty.extend(self.all(&client)),
                        Err(RecvError::Closed) => { closed = true; break; }
                    },
                    replied = self.replies.next() => dirty.extend(replied),
                    Some((_, space)) = spaces.next() => {
                        dirty.insert(space.room_id().to_owned());
                    }
                    change = rules.recv() => match change {
                        Ok(()) | Err(RecvError::Lagged(_)) => dirty.extend(self.all(&client)),
                        Err(RecvError::Closed) => { closed = true; break; }
                    },
                    () = &mut settle, if !dirty.is_empty() => break,
                }
            }
            let notifier = (Instant::now() >= quiet_until).then_some(&notifier);
            let (changed, removed) = self
                .refresh(&client, std::mem::take(&mut dirty), notifier)
                .await;
            if !changed.is_empty() || !removed.is_empty() {
                let sent = match SignalEmitter::new(&bus, &path) {
                    Ok(emitter) => Rooms::rooms_changed(&emitter, changed, removed).await,
                    Err(e) => Err(e),
                };
                if let Err(e) = sent {
                    tracing::warn!("could not announce changed rooms: {e}");
                }
            }
            if closed {
                return;
            }
        }
    }
}

/// Tells the window who is writing, in any room.
pub async fn follow_typing(client: Client, bus: zbus::Connection, path: ObjectPath<'static>) {
    let (tx, mut changes) = tokio::sync::mpsc::unbounded_channel();
    let handler = client.add_event_handler(move |event: SyncTypingEvent, room: Room| {
        let _ = tx.send((room, event.content.user_ids));
        std::future::ready(())
    });
    let _guard = client.event_handler_drop_guard(handler);
    let mut writing: HashMap<OwnedRoomId, Vec<String>> = HashMap::new();
    while let Some((room, users)) = changes.recv().await {
        let others = users.iter().filter(|u| *u != room.own_user_id());
        let users: Vec<String> = others.map(ToString::to_string).collect();
        let id = room.room_id();
        if writing.get(id).map_or(&[][..], Vec::as_slice) == users {
            continue;
        }
        if users.is_empty() {
            writing.remove(id);
        } else {
            writing.insert(id.to_owned(), users.clone());
        }
        if let Ok(emitter) = SignalEmitter::new(&bus, &path) {
            let _ = Rooms::typing_changed(&emitter, id.as_str(), users).await;
        }
    }
}

/// When someone is ignored, or no longer, the SDK forgets every message it has,
/// theirs among them. Loads the newest again, for the list's previews and for
/// what's open.
pub async fn refill(client: Client) {
    let mut ignored = client.subscribe_to_ignore_user_list_changes();
    while ignored.next().await.is_some() {
        // It forgets on the same signal.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let mut rooms = client.joined_rooms();
        rooms.sort_by_key(|r| std::cmp::Reverse(r.recency_stamp().map_or(0, u64::from)));
        for room in rooms.into_iter().take(REFILL) {
            let Some(caches) = client.event_cache() else {
                return;
            };
            let Ok((cache, _drop)) = caches.room(room.room_id()).await else {
                continue;
            };
            if let Err(e) = cache.pagination().run_backwards_once(30).await {
                tracing::debug!("could not load a room again: {e}");
            }
        }
    }
}

/// Held while loading older messages of a room. Asking while someone else does
/// gets nothing.
pub type Page = Arc<tokio::sync::Mutex<()>>;

#[derive(Clone, Default)]
pub struct Pages(Arc<Mutex<HashMap<OwnedRoomId, Page>>>);

impl Pages {
    fn of(&self, room: &RoomId) -> Page {
        let mut pages = self.0.lock().unwrap();
        pages.entry(room.to_owned()).or_default().clone()
    }
}

/// The newest message known of each room, or one shortly before it.
pub type Known = HashMap<OwnedRoomId, OwnedEventId>;

pub async fn known(client: &Client) -> Known {
    let mut all = Known::new();
    for room in client.joined_rooms() {
        // As it's kept, not the timeline's own by the same name.
        let base: &BaseRoom = &room;
        if let LatestEvent::Remote(event) = base.latest_event()
            && let Some(id) = event.event_id()
        {
            all.insert(room.room_id().to_owned(), id.to_owned());
        }
    }
    all
}

/// After a while away, the server sends only the newest messages of a room;
/// for one that isn't open, only the very last. Loads the others back to those
/// that were here before, so that all of them are counted.
///
/// `had`: the newest that were here before the first sync.
pub async fn fill_gaps(
    client: Client,
    pages: Pages,
    mut updates: Receiver<RoomUpdates>,
    mut had: Known,
) {
    let few = Arc::new(tokio::sync::Semaphore::new(3));
    // Rooms where that went wrong: the gap is still there.
    let gaps = Arc::new(Mutex::new(BTreeSet::new()));
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        let update = match updates.recv().await {
            Ok(update) => update,
            Err(RecvError::Lagged(_)) => continue,
            Err(RecvError::Closed) => return,
        };
        while tasks.try_join_next().is_some() {}
        for (id, room) in update.joined {
            let last = room.timeline.events.iter().rev().find_map(|e| e.event_id());
            let before = match last {
                Some(last) => had.insert(id.clone(), last.to_owned()),
                None => had.get(&id).cloned(),
            };
            if !room.timeline.limited {
                continue;
            }
            let before = before.filter(|_| !gaps.lock().unwrap().remove(&id));
            let (client, few, page) = (client.clone(), few.clone(), pages.of(&id));
            let gaps = gaps.clone();
            tasks.spawn(async move {
                let _turn = few.acquire().await;
                if let Err(e) = fill_gap(&client, &id, &page, before.as_deref()).await {
                    tracing::info!(room = %id, "could not load what came meanwhile: {e:#}");
                    gaps.lock().unwrap().insert(id);
                }
            });
        }
    }
}

/// How often to ask for more messages, at most.
const GAP_PAGES: usize = 10;
/// How many, at first and at most. Mostly there are only a few.
const GAP_PAGE: (u16, u16) = (10, 100);
/// And how far to look for something to show in the list.
const PREVIEW_PAGES: usize = 3;

/// Whether the list can say something about it.
fn has_preview(event: &TimelineEvent) -> bool {
    let kind = event.raw().get_field::<String>("type").ok().flatten();
    matches!(
        kind.as_deref(),
        Some(
            "m.room.message"
                | "m.room.encrypted"
                | "m.sticker"
                | "org.matrix.msc3381.poll.start"
                | "m.poll.start"
        )
    )
}

/// `before`: the newest one that was here before.
async fn fill_gap(
    client: &Client,
    id: &RoomId,
    page: &Page,
    before: Option<&EventId>,
) -> anyhow::Result<()> {
    let room = client.get_room(id).context("there is no such room")?;
    let me = client.user_id().context("not signed in")?;
    let caches = client.event_cache().context("no messages are kept")?;
    let (cache, _drop) = caches.room(id).await?;
    // In a room that's new here, only votes, reactions or the like may have
    // come: back to something to show in the list, if it's near.
    let mut shows = before.is_some() || cache.events().await?.iter().any(has_preview);
    for _ in 0..PREVIEW_PAGES {
        if shows {
            break;
        }
        let _page = page.lock().await;
        let got = cache.pagination().run_backwards_once(30).await?;
        shows = got.reached_start || got.events.iter().any(has_preview);
    }
    // Back to the last one the user has read. With none, there is nothing to
    // count from.
    let Some(read) = crate::room::last_receipt(&room, me).await else {
        return Ok(());
    };
    // Someone far behind in a busy room doesn't get there. Then it's as far as
    // it went the first time, which is kept here: going on from there would
    // download older and older messages whenever a few new ones come.
    let key = format!("net.dunevent.Spoon.oldest.{id}").into_bytes();
    let store = client.state_store();
    let oldest = store.get_custom_value(&key).await?;
    let oldest = oldest.and_then(|id| EventId::parse(String::from_utf8(id).ok()?).ok());
    let oldest = match oldest {
        Some(id) if cache.find_event(&id).await?.is_some() => Some(id),
        _ => None,
    };
    let is = |event: &TimelineEvent, id: Option<&EventId>| id.is_some() && event.event_id() == id;
    let ends = |e: &TimelineEvent| is(e, Some(&read)) || is(e, oldest.as_deref());
    let events = cache.events().await?;
    let mut there = events.iter().any(ends);
    // Whether the rest is here already.
    let mut met = oldest.is_some() && events.iter().any(|e| is(e, before));
    let (mut count, mut asked) = (GAP_PAGE.0, 0);
    while !there && (met || asked < GAP_PAGES) {
        let _page = page.lock().await;
        let got = cache.pagination().run_backwards_once(count).await?;
        there = got.reached_start || got.events.iter().any(ends);
        met |= oldest.is_some() && got.events.iter().any(|e| is(e, before));
        asked += 1;
        // The second one often only finds that there is no gap any more.
        if asked > 1 {
            count = count.saturating_mul(3).min(GAP_PAGE.1);
        }
    }
    if !there
        && let Some(first) = cache
            .events()
            .await?
            .iter()
            .find_map(TimelineEvent::event_id)
    {
        let first = first.as_str().as_bytes().to_vec();
        store.set_custom_value_no_read(&key, first).await?;
    }
    Ok(())
}

/// How many rooms get their messages back at once; the others do when opened.
const REFILL: usize = 100;

/// How much of a large space to list, a hundred rooms or so each.
const SPACE_PAGES: usize = 10;

pub struct Rooms {
    pub list: RoomList,
    pub client: Client,
    pub settings: Arc<Settings>,
    pub bus: zbus::Connection,
    pub path: ObjectPath<'static>,
    pub service: Arc<RoomListService>,
    pub open: OpenRooms,
    pub calls: Calls,
    pub pages: Pages,
    /// Direct chats just made, which the server hasn't told us about yet.
    pub new_chats: tokio::sync::Mutex<HashMap<OwnedUserId, OwnedRoomId>>,
    /// Where files are kept that aren't sent yet.
    pub files: PathBuf,
}

/// The rooms that are on the bus.
pub type OpenRooms = Arc<tokio::sync::Mutex<HashMap<OwnedRoomId, OpenRoom>>>;

/// Takes every open room off the bus: the window is gone.
pub async fn close_all(bus: &zbus::Connection, open: &OpenRooms) {
    for (_, room) in open.lock().await.drain() {
        let _ = bus
            .object_server()
            .remove::<RoomInterface, _>(&room.path)
            .await;
    }
}

/// `tea`, of `#tea:example.org`.
fn local_part(address: &str) -> &str {
    let address = address.trim().trim_start_matches('#');
    address.split(':').next().unwrap_or_default()
}

/// A join rule, as far as someone outside is concerned.
fn rule_name(rule: &str) -> &'static str {
    match rule {
        "public" => "public",
        "knock" | "knock_restricted" => "knock",
        "invite" | "private" => "invite",
        _ => "",
    }
}

/// A room's address, or a link to one, and the servers to ask for it.
fn address(text: &str) -> Option<(OwnedRoomOrAliasId, Vec<OwnedServerName>)> {
    let from_link = |id: &MatrixId, via: &[OwnedServerName]| {
        let id = match id {
            MatrixId::Room(id) => id.clone().into(),
            MatrixId::RoomAlias(alias) => alias.clone().into(),
            MatrixId::Event(room, _) => room.clone(),
            _ => return None,
        };
        Some((id, via.to_vec()))
    };
    let (id, mut via) = if let Ok(link) = MatrixToUri::parse(text) {
        from_link(link.id(), link.via())?
    } else if let Ok(link) = MatrixUri::parse(text) {
        from_link(link.id(), link.via())?
    } else {
        (OwnedRoomOrAliasId::try_from(text).ok()?, Vec::new())
    };
    // Older rooms' IDs name the server that made them.
    if let Some(server) = id.server_name()
        && !via.iter().any(|v| v == server)
    {
        via.push(server.to_owned());
    }
    Some((id, via))
}

impl Rooms {
    fn joined(&self, id: &RoomId) -> bool {
        let room = self.client.get_room(id);
        room.is_some_and(|r| r.state() == RoomState::Joined)
    }

    /// The list says how many files are to be sent.
    async fn attached_changed(
        &self,
        emitter: &SignalEmitter<'_>,
        room: &Room,
    ) -> zbus::fdo::Result<()> {
        self.list.count_attached(room).await;
        let ids = [room.room_id().to_owned()];
        let (changed, removed) = self.list.refresh(&self.client, ids, None).await;
        if !changed.is_empty() {
            Self::rooms_changed(emitter, changed, removed).await?;
        }
        Ok(())
    }

    fn room(&self, id: &str) -> zbus::fdo::Result<Room> {
        let id = RoomId::parse(id).map_err(|e| zbus::fdo::Error::InvalidArgs(e.to_string()))?;
        self.client
            .get_room(&id)
            .ok_or_else(|| failed("there is no such room"))
    }
}

#[zbus::interface(name = "net.dunevent.Spoon.Rooms")]
impl Rooms {
    /// The rooms in a space, whether joined or not, as its server tells.
    async fn get_space_rooms(
        &self,
        #[zbus(header)] header: Header<'_>,
        space: &str,
    ) -> zbus::fdo::Result<Vec<Dict>> {
        let _working = access::check(&header)?;
        let id = self.room(space)?.room_id().to_owned();
        let list = SpaceRoomList::new(self.client.clone(), id).await;
        for _ in 0..SPACE_PAGES {
            list.paginate().await.map_err(failed)?;
            let end = SpaceRoomListPaginationState::Idle { end_reached: true };
            if list.pagination_state() == end {
                break;
            }
        }
        let rooms = list.rooms().await.into_iter().map(|room| {
            let mut dict = Dict::new();
            put(&mut dict, "id", room.room_id.as_str());
            put(&mut dict, "name", room.display_name.as_str());
            put(&mut dict, "topic", room.topic.unwrap_or_default());
            let address = room.canonical_alias.map(|a| a.to_string());
            put(&mut dict, "address", address.unwrap_or_default());
            let avatar = room.avatar_url.map(|u| u.to_string());
            put(&mut dict, "avatar", avatar.unwrap_or_default());
            put(&mut dict, "members", room.num_joined_members);
            put(&mut dict, "joined", self.joined(&room.room_id));
            let space = room.room_type == Some(RoomType::Space);
            put(&mut dict, "space", space);
            let rule = room.join_rule.as_ref().map(|r| rule_name(r.as_str()));
            put(&mut dict, "join", rule.unwrap_or("invite"));
            let way = room.room_id.matrix_to_uri_via(room.via);
            put(&mut dict, "link", way.to_string());
            dict
        });
        Ok(rooms.collect())
    }

    /// Looks for words in every room's messages: those on this device and,
    /// with `server`, in unencrypted rooms also those on the server.
    async fn search_messages(
        &self,
        #[zbus(header)] header: Header<'_>,
        words: &str,
        server: bool,
    ) -> zbus::fdo::Result<Vec<Dict>> {
        let _working = access::check(&header)?;
        let found = search::everywhere(&self.client, words, server)
            .await
            .map_err(failed)?;
        // Rooms tell of their members only when needed.
        let strangers = match server {
            true => search::strangers(&self.client, &found).await,
            false => HashMap::new(),
        };
        let mut dicts = Vec::new();
        for (room, hit) in found {
            let name = strangers.get(&hit.sender).cloned();
            let mut dict = search::describe_one(&room, hit).await;
            if let Some(name) = name {
                put(&mut dict, "sender-name", name);
            }
            put(&mut dict, "room", room.room_id().as_str());
            dicts.push(dict);
        }
        Ok(dicts)
    }

    /// Every room the user is in, invited to or knocking on, most recent
    /// first. The keys are described in spoon-dbus.
    async fn list_rooms(&self, #[zbus(header)] header: Header<'_>) -> zbus::fdo::Result<Vec<Dict>> {
        let _working = access::check(&header)?;
        let list = self.list.list.lock().unwrap();
        let mut rooms: Vec<_> = list.iter().collect();
        rooms
            .sort_by(|(a_id, a), (b_id, b)| b.recency.cmp(&a.recency).then_with(|| a_id.cmp(b_id)));
        Ok(rooms
            .into_iter()
            .map(|(id, room)| room.to_dict(id))
            .collect())
    }

    /// Puts a room on the bus, with its messages.
    async fn open_room(
        &self,
        #[zbus(header)] header: Header<'_>,
        room: &str,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let _working = access::check(&header)?;
        let room = self.room(room)?;
        let mut open = self.open.lock().await;
        if let Some(open) = open.get(room.room_id()) {
            return Ok(open.path.clone().into());
        }
        let id = room.room_id().to_owned();
        let path = format!("{}/room/{}", self.path, hex(id.as_bytes()));
        let path = ObjectPath::try_from(path).map_err(failed)?;
        let opened = crate::room::open(
            &self.bus,
            &self.client,
            &self.settings,
            self.pages.of(&id),
            room,
            path.clone(),
        )
        .await
        .map_err(failed)?;
        open.insert(id, opened);
        // The server sends more about these than about the others.
        let ids: Vec<&RoomId> = open.keys().map(|id| &**id).collect();
        self.service.set_room_subscriptions(&ids).await;
        Ok(path.into())
    }

    async fn close_room(
        &self,
        #[zbus(header)] header: Header<'_>,
        room: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let id = RoomId::parse(room).map_err(failed)?;
        if let Some(room) = self.open.lock().await.remove(&id) {
            self.service.remove_room_subscriptions(&[&id]);
            self.bus
                .object_server()
                .remove::<RoomInterface, _>(&room.path)
                .await
                .map_err(failed)?;
        }
        Ok(())
    }

    /// Joins the room's call, or starts one. Returns where it is on the bus.
    /// The user is in one call at a time.
    async fn join_call(
        &self,
        #[zbus(header)] header: Header<'_>,
        room: &str,
        video: bool,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let _working = access::check(&header)?;
        let room = self.room(room)?;
        // Answered, if it was ringing.
        ring::stop(&self.list, room.room_id(), None);
        call::leave_all(&self.calls).await;
        let id = room.room_id().to_string();
        let path = format!("{}/call/{}", self.path, hex(id.as_bytes()));
        let path = ObjectPath::try_from(path).map_err(failed)?;
        let call = call::join(&self.bus, &self.client, room, path, video)
            .await
            .map_err(call::problem)?;
        let path = call.path.clone();
        self.calls.lock().await.insert(id, call);
        Ok(path.into())
    }

    /// Stops the ringing on all of the user's devices, and tells the caller.
    async fn decline_call(
        &self,
        #[zbus(header)] header: Header<'_>,
        room: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let room = self.room(room)?;
        ring::decline(&self.list, &room).await.map_err(failed)
    }

    async fn find_people(
        &self,
        #[zbus(header)] header: Header<'_>,
        words: &str,
    ) -> zbus::fdo::Result<Vec<Dict>> {
        let _working = access::check(&header)?;
        let found = self.client.search_users(words.trim(), 20).await;
        let people = found.map_err(failed)?.results.into_iter();
        Ok(people
            .map(|p| {
                let name = p.display_name.filter(|n| !n.trim().is_empty());
                let mut dict = Dict::new();
                put(&mut dict, "id", p.user_id.as_str());
                put(
                    &mut dict,
                    "name",
                    name.unwrap_or_else(|| p.user_id.localpart().to_owned()),
                );
                let avatar = p.avatar_url.map(|u| u.to_string());
                put(&mut dict, "avatar", avatar.unwrap_or_default());
                dict
            })
            .collect())
    }

    async fn find_rooms(
        &self,
        #[zbus(header)] header: Header<'_>,
        words: &str,
        server: &str,
        next: &str,
    ) -> zbus::fdo::Result<(Vec<Dict>, String)> {
        let _working = access::check(&header)?;
        let mut request = PublicRooms::new();
        request.limit = Some(30u32.into());
        request.filter.generic_search_term =
            Some(words.trim().to_owned()).filter(|w| !w.is_empty());
        request.since = Some(next.to_owned()).filter(|n| !n.is_empty());
        if !server.trim().is_empty() {
            let server = ServerName::parse(server.trim());
            request.server = Some(server.map_err(|_| failed(gettext("Not a server’s name")))?);
        }
        let found = self.client.public_rooms_filtered(request).await;
        let found = found.map_err(failed)?;
        let rooms = found
            .chunk
            .into_iter()
            .map(|room| {
                let address = room.canonical_alias.map(|a| a.to_string());
                let mut dict = Dict::new();
                put(&mut dict, "id", room.room_id.as_str());
                put(&mut dict, "joined", self.joined(&room.room_id));
                put(
                    &mut dict,
                    "name",
                    room.name
                        .or_else(|| address.clone())
                        .unwrap_or_else(|| room.room_id.to_string()),
                );
                put(&mut dict, "address", address.unwrap_or_default());
                put(&mut dict, "topic", room.topic.unwrap_or_default());
                let avatar = room.avatar_url.map(|u| u.to_string());
                put(&mut dict, "avatar", avatar.unwrap_or_default());
                put(&mut dict, "members", u64::from(room.num_joined_members));
                put(&mut dict, "join", rule_name(room.join_rule.as_str()));
                dict
            })
            .collect();
        Ok((rooms, found.next_batch.unwrap_or_default()))
    }

    async fn look_at_room(
        &self,
        #[zbus(header)] header: Header<'_>,
        room: &str,
    ) -> zbus::fdo::Result<Dict> {
        let _working = access::check(&header)?;
        let (id, via) = address(room.trim())
            .ok_or_else(|| failed(gettext("Not a room address, like #room:example.org")))?;
        let room = self.client.get_room_preview(&id, via).await;
        let room = room.map_err(failed)?;
        let address = room.canonical_alias.map(|a| a.to_string());
        let mut dict = Dict::new();
        put(&mut dict, "id", room.room_id.as_str());
        put(&mut dict, "joined", self.joined(&room.room_id));
        put(
            &mut dict,
            "name",
            room.name
                .or_else(|| address.clone())
                .unwrap_or_else(|| id.to_string()),
        );
        put(&mut dict, "address", address.unwrap_or_default());
        put(&mut dict, "topic", room.topic.unwrap_or_default());
        let avatar = room.avatar_url.map(|u| u.to_string());
        put(&mut dict, "avatar", avatar.unwrap_or_default());
        put(&mut dict, "members", room.num_joined_members);
        let rule = room.join_rule.map(|r| r.kind().to_string());
        put(&mut dict, "join", rule_name(&rule.unwrap_or_default()));
        Ok(dict)
    }

    async fn knock(
        &self,
        #[zbus(header)] header: Header<'_>,
        room: &str,
        reason: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let (id, via) = address(room.trim())
            .ok_or_else(|| failed(gettext("Not a room address, like #room:example.org")))?;
        let reason = Some(reason.trim().to_owned()).filter(|r| !r.is_empty());
        self.client.knock(id, reason, via).await.map_err(failed)?;
        Ok(())
    }

    /// Joins by ID or alias, or accepts an invitation. Returns the room's ID.
    async fn join_room(
        &self,
        #[zbus(header)] header: Header<'_>,
        room: &str,
    ) -> zbus::fdo::Result<String> {
        let _working = access::check(&header)?;
        let (id, via) = address(room.trim())
            .ok_or_else(|| failed(gettext("Not a room address, like #room:example.org")))?;
        let known = <&RoomId>::try_from(&*id)
            .ok()
            .and_then(|id| self.client.get_room(id));
        // An invitation to a direct chat makes a direct chat.
        let room = match known {
            Some(room) => {
                room.join().await.map_err(failed)?;
                room
            }
            None => self
                .client
                .join_room_by_id_or_alias(&id, &via)
                .await
                .map_err(failed)?,
        };
        Ok(room.room_id().to_string())
    }

    /// Joins the room that replaced this one. Returns its ID.
    async fn join_successor(
        &self,
        #[zbus(header)] header: Header<'_>,
        room: &str,
    ) -> zbus::fdo::Result<String> {
        let _working = access::check(&header)?;
        let old = self.room(room)?;
        let id = old
            .successor_room()
            .ok_or_else(|| failed("this room wasn't replaced"))?
            .room_id;
        // An ID alone needn't say where to ask. Whoever replaced the room is
        // in the new one, so their server knows it.
        let mut via: Vec<OwnedServerName> = Vec::new();
        let tombstone = old
            .get_state_event_static::<RoomTombstoneEventContent>()
            .await;
        if let Ok(Some(raw)) = tombstone
            && let Ok(event) = raw.deserialize()
        {
            via.push(event.sender().server_name().to_owned());
        }
        via.extend(id.server_name().map(ToOwned::to_owned));
        via.extend(self.client.user_id().map(|u| u.server_name().to_owned()));
        let mut seen = BTreeSet::new();
        via.retain(|server| seen.insert(server.clone()));
        let new = match self.client.get_room(&id) {
            Some(known) if known.state() == RoomState::Joined => known,
            // Also an invitation: the server knows about it.
            _ => self
                .client
                .join_room_by_id_or_alias((&*id).into(), &via)
                .await
                .map_err(failed)?,
        };
        Ok(new.room_id().to_string())
    }

    /// Keeps what the user is writing.
    async fn set_draft(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        room: &str,
        text: String,
        reply: (String, String),
        mentions: Vec<(String, String)>,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let room = self.room(room)?;
        let id = room.room_id().to_owned();
        if text.is_empty() && reply.0.is_empty() {
            if self.list.drafts.lock().unwrap().remove(&id).is_none() {
                return Ok(());
            }
            room.clear_composer_draft(None).await.map_err(failed)?;
        } else {
            let draft = Draft {
                text,
                reply,
                mentions,
            };
            let kept = draft.to_kept().map_err(failed)?;
            self.list.drafts.lock().unwrap().insert(id.clone(), draft);
            room.save_composer_draft(kept, None).await.map_err(failed)?;
        }
        let (changed, removed) = self.list.refresh(&self.client, [id], None).await;
        if !changed.is_empty() {
            Self::rooms_changed(&emitter, changed, removed).await?;
        }
        Ok(())
    }

    async fn attach_file(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        room: &str,
        path: &str,
        voice: bool,
    ) -> zbus::fdo::Result<String> {
        let _working = access::check(&header)?;
        let (room, path) = (self.room(room)?, Path::new(path));
        media::check_size(&self.client, path)
            .await
            .map_err(failed)?;
        let id = attached::keep(&room, &self.files, path, voice)
            .await
            .map_err(failed)?;
        self.attached_changed(&emitter, &room).await?;
        Ok(id)
    }

    async fn can_compress(
        &self,
        #[zbus(header)] header: Header<'_>,
        path: &str,
    ) -> zbus::fdo::Result<bool> {
        let _working = access::check(&header)?;
        let bytes = tokio::fs::read(path).await.map_err(failed)?;
        let small = tokio::task::spawn_blocking(move || photo::compress(&bytes).is_some());
        small.await.map_err(failed)
    }

    async fn list_attached(
        &self,
        #[zbus(header)] header: Header<'_>,
        room: &str,
    ) -> zbus::fdo::Result<Vec<(String, String, bool)>> {
        let _working = access::check(&header)?;
        let all = attached::list(&self.room(room)?).await.into_iter();
        Ok(all.map(|a| (a.id, a.name, a.voice)).collect())
    }

    async fn restore_attached(
        &self,
        #[zbus(header)] header: Header<'_>,
        room: &str,
        id: &str,
        path: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        attached::restore(&self.room(room)?, &self.files, id, Path::new(path))
            .await
            .map_err(failed)
    }

    async fn forget_attached(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        room: &str,
        id: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let room = self.room(room)?;
        attached::forget(&room, &self.files, id)
            .await
            .map_err(failed)?;
        self.attached_changed(&emitter, &room).await
    }

    /// Leaves, or declines an invitation.
    async fn leave_room(
        &self,
        #[zbus(header)] header: Header<'_>,
        room: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        self.room(room)?.leave().await.map_err(failed)
    }

    async fn was_removed(
        &self,
        #[zbus(header)] header: Header<'_>,
        room: &str,
    ) -> zbus::fdo::Result<bool> {
        let _working = access::check(&header)?;
        let room = self.room(room)?;
        if !matches!(room.state(), RoomState::Left | RoomState::Banned) {
            return Ok(false);
        }
        let me = room.own_user_id();
        let member = room.get_member_no_sync(me).await.map_err(failed)?;
        Ok(member.is_some_and(|m| {
            let out = matches!(
                m.membership(),
                MembershipState::Leave | MembershipState::Ban
            );
            out && m.event().sender() != me
        }))
    }

    /// The ID of the direct chat with a user, made if there is none.
    async fn start_chat(
        &self,
        #[zbus(header)] header: Header<'_>,
        user_id: &str,
    ) -> zbus::fdo::Result<String> {
        let _working = access::check(&header)?;
        let user = UserId::parse(user_id.trim())
            .map_err(|_| failed(gettext("Not a Matrix ID, like @user:example.org")))?;
        // Held while making one: asking twice mustn't make two.
        let mut new_chats = self.new_chats.lock().await;
        if let Some(room) = self.client.get_dm_room(&user) {
            new_chats.remove(&user);
            return Ok(room.room_id().to_string());
        }
        if let Some(id) = new_chats.get(&user) {
            // Unless it was left again meanwhile.
            let left = self
                .client
                .get_room(id)
                .is_some_and(|r| r.state() == RoomState::Left);
            if !left {
                return Ok(id.to_string());
            }
        }
        let room = self.client.create_dm(&user).await.map_err(failed)?;
        new_chats.insert(user, room.room_id().to_owned());
        Ok(room.room_id().to_string())
    }

    async fn list_left(&self, #[zbus(header)] header: Header<'_>) -> zbus::fdo::Result<Vec<Dict>> {
        let _working = access::check(&header)?;
        let mut rooms = Vec::new();
        for room in self.client.left_rooms() {
            // Those with a newer version are only history.
            if room.is_space() || room.successor_room().is_some() {
                continue;
            }
            let name = room.display_name().await;
            let mut dict = Dict::new();
            put(&mut dict, "id", room.room_id().as_str());
            let id = room.room_id().to_string();
            put(&mut dict, "name", name.map_or(id, |n| n.to_string()));
            let avatar = room.avatar_url().map(|u| u.to_string());
            put(&mut dict, "avatar", avatar.unwrap_or_default());
            let newest = std::cmp::Reverse(room.recency_stamp().map_or(0, u64::from));
            rooms.push((newest, dict));
        }
        rooms.sort_by_key(|(newest, _)| *newest);
        Ok(rooms.into_iter().map(|(_, dict)| dict).collect())
    }

    async fn forget_room(
        &self,
        #[zbus(header)] header: Header<'_>,
        room: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        self.room(room)?.forget().await.map_err(failed)
    }

    async fn set_direct(
        &self,
        #[zbus(header)] header: Header<'_>,
        room: &str,
        on: bool,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let room = self.room(room)?;
        room.set_is_direct(on).await.map_err(failed)
    }

    async fn get_emoji(&self, #[zbus(header)] header: Header<'_>) -> zbus::fdo::Result<Dict> {
        let _working = access::check(&header)?;
        // Without a connection, as it was.
        let own = match own::Own::load(&self.client, true).await {
            Ok(own) => own,
            Err(_) => own::Own::load(&self.client, false).await.map_err(failed)?,
        };
        let mut dict = Dict::new();
        let (mut id, mut name) = (String::new(), String::new());
        if let Some(room) = own.room() {
            id = room.room_id().to_string();
            name = room.display_name().await.map_err(failed)?.to_string();
        }
        put(&mut dict, "room", id);
        put(&mut dict, "name", name);
        put(&mut dict, "account", own.in_account());
        put(&mut dict, "pictures", own.told().pictures);
        Ok(dict)
    }

    async fn get_emoji_reactions(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<bool> {
        let _working = access::check(&header)?;
        let user = self.client.user_id().map(ToString::to_string);
        Ok(self.settings.picture_reactions(&user.unwrap_or_default()))
    }

    async fn add_emoji(
        &self,
        #[zbus(header)] header: Header<'_>,
        name: &str,
        path: &str,
    ) -> zbus::fdo::Result<String> {
        let _working = access::check(&header)?;
        own::add(&self.client, name, path).await.map_err(failed)
    }

    async fn remove_emoji(
        &self,
        #[zbus(header)] header: Header<'_>,
        name: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        own::remove(&self.client, name).await.map_err(failed)
    }

    async fn list_emoji_places(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<Vec<(String, String, bool, u64)>> {
        let _working = access::check(&header)?;
        own::places(&self.client).await.map_err(failed)
    }

    async fn set_emoji_place(
        &self,
        #[zbus(header)] header: Header<'_>,
        room: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let to = match room {
            "" => None,
            id => Some(RoomId::parse(id).map_err(failed)?),
        };
        own::set_place(&self.client, to.as_deref())
            .await
            .map_err(failed)
    }

    async fn make_emoji_place(
        &self,
        #[zbus(header)] header: Header<'_>,
        name: &str,
        space: bool,
    ) -> zbus::fdo::Result<String> {
        let _working = access::check(&header)?;
        let id = own::make_place(&self.client, name, space).await;
        Ok(id.map_err(failed)?.to_string())
    }

    async fn set_emoji_in_account(
        &self,
        #[zbus(header)] header: Header<'_>,
        on: bool,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        own::set_in_account(&self.client, on).await.map_err(failed)
    }

    async fn set_emoji_reactions(
        &self,
        #[zbus(header)] header: Header<'_>,
        on: bool,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let user = self.client.user_id().map(ToString::to_string);
        let user = user.unwrap_or_default();
        self.settings.set_picture_reactions(&user, on);
        Ok(())
    }

    async fn list_used_emoji(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<Vec<String>> {
        let _working = access::check(&header)?;
        used::most(&self.client).await.map_err(failed)
    }

    async fn list_used_stickers(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<Vec<String>> {
        let _working = access::check(&header)?;
        used::stickers(&self.client).await.map_err(failed)
    }

    async fn count_emoji(
        &self,
        #[zbus(header)] header: Header<'_>,
        emoji: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        used::add_soon(&self.client, emoji);
        Ok(())
    }

    async fn list_packs(&self, #[zbus(header)] header: Header<'_>) -> zbus::fdo::Result<Vec<Pack>> {
        let _working = access::check(&header)?;
        packs::all(&self.client).await.map_err(failed)
    }

    async fn set_pack_everywhere(
        &self,
        #[zbus(header)] header: Header<'_>,
        room: &str,
        key: &str,
        on: bool,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let room = RoomId::parse(room).map_err(failed)?;
        packs::everywhere(&self.client, &room, key, on)
            .await
            .map_err(failed)
    }

    async fn get_link(
        &self,
        #[zbus(header)] header: Header<'_>,
        room: &str,
    ) -> zbus::fdo::Result<String> {
        let _working = access::check(&header)?;
        let link = self.room(room)?.matrix_to_permalink().await;
        Ok(link.map_err(failed)?.to_string())
    }

    /// Makes a room and returns its ID.
    async fn create_room(
        &self,
        #[zbus(header)] header: Header<'_>,
        name: &str,
        topic: &str,
        address: &str,
        encrypted: bool,
        invite: Vec<&str>,
        space: &str,
        members: bool,
    ) -> zbus::fdo::Result<String> {
        let _working = access::check(&header)?;
        let mut request = CreateRoomRequest::new();
        let space = match space {
            "" => None,
            id => Some(self.room(id)?.room_id().to_owned()),
        };
        request.name = Some(name.trim().to_owned()).filter(|n| !n.is_empty());
        request.topic = Some(topic.trim().to_owned()).filter(|t| !t.is_empty());
        // The server adds itself: only the first part is asked for.
        let address = local_part(address);
        if address.is_empty() {
            request.preset = Some(RoomPreset::PrivateChat);
        } else {
            request.preset = Some(RoomPreset::PublicChat);
            request.visibility = Visibility::Public;
            request.room_alias_name = Some(address.to_owned());
        }
        for user in invite {
            request.invite.push(UserId::parse(user).map_err(failed)?);
        }
        request.power_level_content_override = Some(call::everyone_may().map_err(failed)?);
        if encrypted {
            request.initial_state.push(
                InitialStateEvent::with_empty_state_key(
                    RoomEncryptionEventContent::with_recommended_defaults(),
                )
                .to_raw_any(),
            );
        }
        if let Some(space) = &space
            && members
            && address.is_empty()
        {
            let rule = AllowRule::room_membership(space.clone());
            let rule = JoinRule::Restricted(Restricted::new(vec![rule]));
            request.initial_state.push(
                InitialStateEvent::with_empty_state_key(RoomJoinRulesEventContent::new(rule))
                    .to_raw_any(),
            );
        }
        let me = self.client.user_id();
        let here: Vec<_> = me.map(|m| m.server_name().to_owned()).into_iter().collect();
        if let Some(space) = &space {
            let parent = SpaceParentEventContent::new(here.clone());
            request
                .initial_state
                .push(InitialStateEvent::new(space.clone(), parent).to_raw_any());
        }
        let room = self.client.create_room(request).await.map_err(failed)?;
        let id = room.room_id().to_owned();
        if let Some(space) = space {
            // Not as below: that asks what the user may do in the room, which
            // isn't known until it comes with the sync.
            let added = async {
                let content = SpaceChildEventContent::new(here);
                let space = self.client.get_room(&space).context("no such space")?;
                space.send_state_event_for_key(&id, content).await?;
                anyhow::Ok(())
            };
            if let Err(e) = added.await {
                // The room is there all the same, and can be added later.
                tracing::warn!(room = %id, "not in its space: {e}");
            }
        }
        Ok(id.to_string())
    }

    /// Makes a space and returns its ID.
    async fn create_space(
        &self,
        #[zbus(header)] header: Header<'_>,
        name: &str,
        topic: &str,
        address: &str,
    ) -> zbus::fdo::Result<String> {
        let _working = access::check(&header)?;
        let mut request = CreateRoomRequest::new();
        request.name = Some(name.trim().to_owned()).filter(|n| !n.is_empty());
        request.topic = Some(topic.trim().to_owned()).filter(|t| !t.is_empty());
        let mut content = CreationContent::new();
        content.room_type = Some(RoomType::Space);
        request.creation_content = Some(Raw::new(&content).map_err(failed)?);
        let address = local_part(address);
        if address.is_empty() {
            request.preset = Some(RoomPreset::PrivateChat);
        } else {
            request.preset = Some(RoomPreset::PublicChat);
            request.visibility = Visibility::Public;
            request.room_alias_name = Some(address.to_owned());
        }
        // Nobody chats in it. Being in charge has to be given, as in other
        // rooms: the preset for private ones would give it to those invited.
        let levels = serde_json::json!({ "events_default": 100 });
        request.power_level_content_override = Some(Raw::from_json(
            serde_json::value::to_raw_value(&levels).map_err(failed)?,
        ));
        let room = self.client.create_room(request).await.map_err(failed)?;
        Ok(room.room_id().to_string())
    }

    async fn add_to_space(
        &self,
        #[zbus(header)] header: Header<'_>,
        space: &str,
        room: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let (space, room) = (self.room(space)?, self.room(room)?);
        // Not the SDK's way, which fails for a room that has only just been
        // made: what the user may do in it isn't known yet.
        let here = async |room: &Room| match room.route().await {
            Ok(servers) if !servers.is_empty() => servers,
            _ => vec![room.own_user_id().server_name().to_owned()],
        };
        space
            .send_state_event_for_key(
                room.room_id(),
                SpaceChildEventContent::new(here(&room).await),
            )
            .await
            .map_err(failed)?;
        // The other way round is only for finding one's way, and not everyone
        // may say it.
        let parent = SpaceParentEventContent::new(here(&space).await);
        let said = room.send_state_event_for_key(space.room_id(), parent).await;
        if let Err(e) = said {
            tracing::info!("a room can't say which space it's in: {e}");
        }
        Ok(())
    }

    /// The user needn't be in the room.
    async fn remove_from_space(
        &self,
        #[zbus(header)] header: Header<'_>,
        space: &str,
        room: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let space = self.room(space)?.room_id().to_owned();
        let room = RoomId::parse(room).map_err(failed)?;
        let spaces = SpaceService::new(self.client.clone()).await;
        spaces
            .remove_child_from_space(room, space)
            .await
            .map_err(failed)
    }

    /// `all`, `mentions`, `mute` or `default`.
    async fn set_notify(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        room: &str,
        mode: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let room = self.room(room)?;
        let (name, mode) = match mode {
            "default" => ("default", None),
            "all" => ("all", Some(RoomNotificationMode::AllMessages)),
            "mentions" => (
                "mentions",
                Some(RoomNotificationMode::MentionsAndKeywordsOnly),
            ),
            "mute" => ("mute", Some(RoomNotificationMode::Mute)),
            _ => return Err(zbus::fdo::Error::InvalidArgs(format!("no mode {mode}"))),
        };
        let settings = self.client.notification_settings().await;
        let id = room.room_id();
        if let Some(mode) = mode {
            let done = settings.set_room_notification_mode(id, mode).await;
            done.map_err(failed)?;
            room.update_cached_user_defined_notification_mode(mode);
        } else {
            let done = settings.delete_user_defined_room_rules(id).await;
            done.map_err(failed)?;
            room.clear_user_defined_notification_mode();
        }
        // The SDK says nothing about this change.
        let ids = [room.room_id().to_owned()];
        let chosen = (name, Instant::now());
        self.list
            .chosen
            .lock()
            .unwrap()
            .insert(ids[0].clone(), chosen);
        let (changed, removed) = self.list.refresh(&self.client, ids, None).await;
        if !changed.is_empty() {
            Self::rooms_changed(&emitter, changed, removed).await?;
        }
        Ok(())
    }

    async fn set_favourite(
        &self,
        #[zbus(header)] header: Header<'_>,
        room: &str,
        on: bool,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        self.room(room)?
            .set_is_favourite(on, None)
            .await
            .map_err(failed)
    }

    async fn set_low_priority(
        &self,
        #[zbus(header)] header: Header<'_>,
        room: &str,
        on: bool,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        self.room(room)?
            .set_is_low_priority(on, None)
            .await
            .map_err(failed)
    }

    async fn set_unread(
        &self,
        #[zbus(header)] header: Header<'_>,
        room: &str,
        on: bool,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let room = self.room(room)?;
        if !on {
            let me = self.client.user_id().map_or("", |u| u.as_str());
            let public = self.settings.sends_receipts(me, room.room_id().as_str());
            let receipt = if public {
                ReceiptType::Read
            } else {
                ReceiptType::ReadPrivate
            };
            // It knows which message is the newest.
            let timeline = room.timeline().await.map_err(failed)?;
            for kind in [receipt, ReceiptType::FullyRead] {
                timeline.mark_as_read(kind).await.map_err(failed)?;
            }
        }
        room.set_unread_flag(on).await.map_err(failed)
    }

    async fn set_ignored(
        &self,
        #[zbus(header)] header: Header<'_>,
        user_id: &str,
        on: bool,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let user = UserId::parse(user_id).map_err(failed)?;
        let account = self.client.account();
        if on {
            account.ignore_user(&user).await.map_err(failed)
        } else {
            account.unignore_user(&user).await.map_err(failed)
        }
    }

    async fn list_ignored(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<Vec<String>> {
        let _working = access::check(&header)?;
        let list = self
            .client
            .account()
            .account_data::<IgnoredUserListEventContent>()
            .await
            .map_err(failed)?;
        let Some(list) = list else {
            return Ok(Vec::new());
        };
        let list = list.deserialize().map_err(failed)?;
        Ok(list.ignored_users.keys().map(ToString::to_string).collect())
    }

    /// Rooms that are new or different, whole, and the IDs of rooms that left
    /// the list.
    #[zbus(signal)]
    async fn rooms_changed(
        emitter: &SignalEmitter<'_>,
        changed: Vec<Dict>,
        removed: Vec<String>,
    ) -> zbus::Result<()>;

    /// The others writing in a room now, by ID.
    #[zbus(signal)]
    async fn typing_changed(
        emitter: &SignalEmitter<'_>,
        room: &str,
        users: Vec<String>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn emoji_changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn used_emoji_changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    /// Version of this interface.
    #[zbus(property)]
    fn api_version(&self) -> u32 {
        ROOMS_API_VERSION
    }
}

#[cfg(test)]
mod tests {
    use super::address;

    #[test]
    fn addresses_and_links() {
        let read = |text: &str| {
            let (id, via) = address(text)?;
            let via: Vec<String> = via.iter().map(ToString::to_string).collect();
            Some((id.to_string(), via.join(" ")))
        };
        for (text, id, via) in [
            ("#a:b.org", "#a:b.org", "b.org"),
            ("!old:b.org", "!old:b.org", "b.org"),
            ("https://matrix.to/#/#a:b.org", "#a:b.org", "b.org"),
            ("https://matrix.to/#/%23a%3Ab.org", "#a:b.org", "b.org"),
            (
                "https://matrix.to/#/!NewKindOfID?via=c.org&via=d.org",
                "!NewKindOfID",
                "c.org d.org",
            ),
            (
                "https://matrix.to/#/!old:b.org/$event?via=c.org",
                "!old:b.org",
                "c.org b.org",
            ),
            ("matrix:r/a:b.org", "#a:b.org", "b.org"),
            (
                "matrix:roomid/NewKindOfID?via=c.org",
                "!NewKindOfID",
                "c.org",
            ),
        ] {
            assert_eq!(read(text), Some((id.into(), via.into())), "{text}");
        }
        for text in ["", "a", "@a:b.org", "https://matrix.to/#/@a:b.org"] {
            assert_eq!(read(text), None, "{text}");
        }
    }
}
