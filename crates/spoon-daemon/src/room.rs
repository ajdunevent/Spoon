//! `net.dunevent.Spoon.Room`: an open room and its messages.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use futures_util::{StreamExt, pin_mut};
use matrix_sdk::RoomMemberships;
use matrix_sdk::attachment::{
    AttachmentInfo, BaseAudioInfo, BaseFileInfo, BaseImageInfo, BaseVideoInfo,
};
use matrix_sdk::deserialized_responses::SyncOrStrippedState;
use matrix_sdk::deserialized_responses::TimelineEvent;
use matrix_sdk::room::edit::EditedContent;
use matrix_sdk::room::{IncludeRelations, RelationsOptions};
use matrix_sdk::room::{Receipts, RoomMember};
use matrix_sdk::ruma::api::client::receipt::create_receipt::v3::ReceiptType;
use matrix_sdk::ruma::api::client::room::Visibility;
use matrix_sdk::ruma::events::fully_read::FullyReadEventContent;
use matrix_sdk::ruma::events::poll::start::PollKind;
use matrix_sdk::ruma::events::poll::unstable_end::UnstablePollEndEventContent;
use matrix_sdk::ruma::events::poll::unstable_response::UnstablePollResponseEventContent;
use matrix_sdk::ruma::events::poll::unstable_start::{
    NewUnstablePollStartEventContent, UnstablePollAnswer, UnstablePollStartContentBlock,
};
use matrix_sdk::ruma::events::receipt::{ReceiptThread, ReceiptType as StoredReceipt};
use matrix_sdk::ruma::events::relation::{RelationType, Reply};
use matrix_sdk::ruma::events::room::encryption::RoomEncryptionEventContent;
use matrix_sdk::ruma::events::room::guest_access::{GuestAccess, RoomGuestAccessEventContent};
use matrix_sdk::ruma::events::room::history_visibility::HistoryVisibility;
use matrix_sdk::ruma::events::room::join_rules::{AllowRule, JoinRule, Restricted};
use matrix_sdk::ruma::events::room::member::MembershipState;
use matrix_sdk::ruma::events::room::message::{
    FormattedBody, LocationMessageEventContent, MessageType, RoomMessageEventContent,
    RoomMessageEventContentWithoutRelation, TextMessageEventContent,
};
use matrix_sdk::ruma::events::room::power_levels::UserPowerLevel;
use matrix_sdk::ruma::events::space::child::SpaceChildEventContent;
use matrix_sdk::ruma::events::{
    AnyMessageLikeEventContent, Mentions, StateEventType, SyncStateEvent,
};
use matrix_sdk::ruma::{
    EventId, MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UInt,
    UserId,
};
use matrix_sdk::{Client, EncryptionState, Room};
use matrix_sdk_base::crypto::IdentityState;
use matrix_sdk_ui::eyeball_im::VectorDiff;
use matrix_sdk_ui::timeline::{
    AttachmentConfig, AttachmentSource, EventTimelineItem, RoomExt, SendTarget, Timeline,
    TimelineDetails, TimelineEventFocusThreadMode, TimelineEventItemId, TimelineFocus,
    TimelineItem, TimelineReadReceiptTracking,
};
use spoon_dbus::{Dict, Pack, ROOM_API_VERSION, Splice};
use tokio::task::{AbortHandle, JoinSet};
use zbus::message::Header;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedFd};

use crate::i18n::gettext;
use crate::items::{self, put};
use crate::packs::Inline;
use crate::problem::failed;
use crate::rooms::Page;
use crate::secrets::{hex, random};
use crate::settings::{Choices, Settings};
use crate::{access, markup, media, packs, photo, rules, search};

/// How many events to load at a time.
const PAGE: u16 = 40;
/// Going to a message up to this many times 100 back loads everything since.
/// Beyond that, only what's around it.
const NEAR_PAGES: usize = 4;
/// How long to look for a message.
const PATIENCE: Duration = Duration::from_secs(25);
/// Pictures up to this size are shown without a smaller version.
const SMALL_PICTURE: u64 = 2_000_000;

/// A timeline's items, and what the window knows them as.
#[derive(Default)]
struct List {
    list: Vec<Arc<TimelineItem>>,
    /// Tells this timeline's keys from those of others.
    tag: String,
    /// What the window knows each message as, also if it was in another
    /// timeline before, or gone for a moment: it keeps its key, and so its row.
    keys: HashMap<OwnedEventId, String>,
    /// For a part of the conversation from long ago: when the room began to be
    /// encrypted.
    since: Option<MilliSecondsSinceUnixEpoch>,
}

impl List {
    /// Applies a change, and says the same as "at a position, that many go
    /// and these come".
    fn apply(
        &mut self,
        diff: VectorDiff<Arc<TimelineItem>>,
    ) -> (usize, usize, Vec<Arc<TimelineItem>>) {
        let len = self.list.len();
        let (at, gone, new) = match diff {
            VectorDiff::Append { values } => (len, 0, values.into_iter().collect()),
            VectorDiff::Clear => (0, len, Vec::new()),
            VectorDiff::PushFront { value } => (0, 0, vec![value]),
            VectorDiff::PushBack { value } => (len, 0, vec![value]),
            VectorDiff::PopFront => (0, 1, Vec::new()),
            VectorDiff::PopBack => (len.saturating_sub(1), 1, Vec::new()),
            VectorDiff::Insert { index, value } => (index, 0, vec![value]),
            VectorDiff::Set { index, value } => (index, 1, vec![value]),
            VectorDiff::Remove { index } => (index, 1, Vec::new()),
            VectorDiff::Truncate { length } => (length, len.saturating_sub(length), Vec::new()),
            VectorDiff::Reset { values } => (0, len, values.into_iter().collect()),
        };
        let at = at.min(len);
        let gone = gone.min(len - at);
        self.list.splice(at..at + gone, new.iter().cloned());
        self.learn(&new);
        (at, gone, new)
    }

    fn learn(&mut self, items: &[Arc<TimelineItem>]) {
        for item in items {
            if let Some(id) = item.as_event().and_then(|e| e.event_id())
                && !self.keys.contains_key(id)
            {
                let key = format!("{}{}", self.tag, item.unique_id().0);
                self.keys.insert(id.to_owned(), key);
            }
        }
    }

    fn key(&self, item: &TimelineItem) -> String {
        item.as_event()
            .and_then(|e| self.keys.get(e.event_id()?).cloned())
            .unwrap_or_else(|| format!("{}{}", self.tag, item.unique_id().0))
    }

    fn dict(&self, item: &TimelineItem, me: &UserId) -> Dict {
        let mut dict = items::to_dict(item, me);
        put(&mut dict, "key", self.key(item));
        if let Some(event) = item.as_event()
            && items::in_clear(event)
            && self.before_encryption(item, event)
        {
            put(&mut dict, "shield", "");
        }
        dict
    }

    /// Whether a message is older than the room's encryption. Its place tells,
    /// rather than its time, which its sender can make up.
    fn before_encryption(&self, item: &TimelineItem, event: &EventTimelineItem) -> bool {
        let start = self
            .list
            .iter()
            .position(|i| i.as_event().is_some_and(items::starts_encryption));
        match start {
            Some(start) => self.list[..start]
                .iter()
                .any(|i| i.unique_id() == item.unique_id()),
            None => self.since.is_some_and(|since| event.timestamp() < since),
        }
    }

    fn dicts(&self, me: &UserId) -> Vec<Dict> {
        self.list.iter().map(|i| self.dict(i, me)).collect()
    }

    /// The keys of its messages, for another timeline to go on with.
    fn known(&self) -> HashMap<OwnedEventId, String> {
        self.keys.clone()
    }

    fn events(&self) -> impl DoubleEndedIterator<Item = &EventTimelineItem> {
        self.list.iter().filter_map(|i| i.as_event())
    }

    fn has(&self, id: &EventId) -> bool {
        self.events().any(|e| e.event_id() == Some(id))
    }

    /// Where the event is: itself, or if it isn't shown (a reaction, say) the
    /// newest one from before it. None if it's further back.
    fn place(&self, id: &EventId, time: MilliSecondsSinceUnixEpoch) -> Option<OwnedEventId> {
        if self.has(id) {
            return Some(id.to_owned());
        }
        self.events()
            .rev()
            // One from the same moment could be from after it.
            .filter(|e| e.timestamp() < time)
            .find_map(|e| e.event_id())
            .map(ToOwned::to_owned)
    }
}

/// A part of the conversation from long ago, or a thread by itself, shown
/// instead of the newest.
struct Past {
    /// For a thread, whose end is an end: nothing comes after it.
    thread: bool,
    timeline: Arc<Timeline>,
    items: List,
    /// Follows its changes.
    follow: Option<AbortHandle>,
}

impl Drop for Past {
    fn drop(&mut self) {
        if let Some(follow) = &self.follow {
            follow.abort();
        }
    }
}

/// The items as the window has them after change number `serial`.
#[derive(Default)]
struct Items {
    serial: u64,
    /// The newest messages, kept current even while not shown.
    live: List,
    past: Option<Past>,
    /// How many times something else was shown.
    turns: u64,
}

impl Items {
    fn shown(&self) -> &List {
        self.past.as_ref().map_or(&self.live, |p| &p.items)
    }
}

/// An open room, as its tasks and its D-Bus interface share it.
struct Shared {
    bus: zbus::Connection,
    path: ObjectPath<'static>,
    me: OwnedUserId,
    /// The newest messages.
    live: Arc<Timeline>,
    items: Mutex<Items>,
    /// Held while going somewhere else in the room.
    going: tokio::sync::Mutex<()>,
    /// Held while loading: one thing at a time.
    loading: tokio::sync::Mutex<()>,
    page: Page,
}

impl Shared {
    /// The timeline the window is looking at.
    fn timeline(&self) -> Arc<Timeline> {
        let items = self.items.lock().unwrap();
        items
            .past
            .as_ref()
            .map_or_else(|| self.live.clone(), |p| p.timeline.clone())
    }

    /// Where new messages go: into the thread that's shown, if one is.
    fn target(&self) -> Arc<Timeline> {
        let items = self.items.lock().unwrap();
        match &items.past {
            Some(past) if past.thread => past.timeline.clone(),
            _ => self.live.clone(),
        }
    }

    async fn announce(&self, serial: u64, splices: Vec<Splice>) {
        if let Ok(emitter) = SignalEmitter::new(&self.bus, &self.path) {
            let sent = RoomInterface::items_changed(&emitter, serial, splices).await;
            if let Err(e) = sent {
                tracing::warn!("could not announce changed messages: {e}");
            }
        }
    }

    /// Takes in changes to a timeline: the newest messages, or what turn
    /// number `past` showed. False once that one is no longer shown.
    async fn changed(
        &self,
        past: Option<u64>,
        timeline: &Arc<Timeline>,
        diffs: Vec<VectorDiff<Arc<TimelineItem>>>,
    ) -> bool {
        let change = {
            let mut items = self.items.lock().unwrap();
            if past.is_some_and(|turn| turn != items.turns || items.past.is_none()) {
                return false;
            }
            let shown = past.is_some() || items.past.is_none();
            let list = match (&mut items.past, past) {
                (Some(p), Some(_)) => &mut p.items,
                _ => &mut items.live,
            };
            let mut splices: Vec<Splice> = Vec::new();
            for diff in diffs {
                let (at, gone, new) = list.apply(diff);
                fetch_quotes(timeline, &new);
                if shown {
                    let started = new
                        .iter()
                        .any(|i| i.as_event().is_some_and(items::starts_encryption));
                    let new = new.iter().map(|i| list.dict(i, &self.me)).collect();
                    splices.push((at as u32, gone as u32, new));
                    // What came before may just have been called unencrypted.
                    if started && at > 0 {
                        let before = list.list[..at].iter();
                        let before = before.map(|i| list.dict(i, &self.me)).collect();
                        splices.push((0, at as u32, before));
                    }
                }
            }
            shown.then(|| {
                items.serial += 1;
                (items.serial, splices)
            })
        };
        if let Some((serial, splices)) = change {
            self.announce(serial, splices).await;
        }
        true
    }

    /// Replaces what the window sees with a part from long ago, or with the
    /// newest messages. Messages in both keep their keys.
    async fn switch(&self, past: Option<Past>) {
        let (serial, splice) = {
            let mut items = self.items.lock().unwrap();
            if past.is_none() && items.past.is_none() {
                return;
            }
            let known = items.shown().known();
            let gone = items.shown().list.len();
            items.past = past;
            items.serial += 1;
            let list = match &mut items.past {
                Some(p) => &mut p.items,
                None => &mut items.live,
            };
            // In the other direction this one's own keys are among them.
            list.keys.extend(known);
            (
                items.serial,
                (0, gone as u32, items.shown().dicts(&self.me)),
            )
        };
        self.announce(serial, vec![splice]).await;
    }

    /// Loads older messages into the newest ones, and waits until they're
    /// listed. True at the start of the room.
    async fn more_live(&self, count: u16) -> anyhow::Result<bool> {
        let _page = self.page.lock().await;
        let len = || self.items.lock().unwrap().live.list.len();
        let before = len();
        let start = self.live.paginate_backwards(count).await?;
        for _ in 0..40 {
            if len() != before {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(start)
    }

    /// The last thing the user has read, if there's something after it.
    async fn last_read(&self) -> Option<OwnedEventId> {
        let room = self.live.room();
        if room.num_unread_messages() == 0 && room.num_unread_notifications() == 0 {
            return None;
        }
        if let Some(id) = last_receipt(room, &self.me).await {
            return Some(id);
        }
        let marker = room
            .account_data_static::<FullyReadEventContent>()
            .await
            .ok()??;
        Some(marker.deserialize().ok()?.content.event_id)
    }

    /// Shows the part of the conversation where an event is. Returns the
    /// message it's at.
    async fn go_to(self: &Arc<Self>, id: &EventId) -> anyhow::Result<OwnedEventId> {
        if self.items.lock().unwrap().shown().has(id) {
            return Ok(id.to_owned());
        }
        let room = self.live.room();
        let event = room.load_or_fetch_event(id, None).await?;
        let time = event.timestamp().context("an event without a time")?;
        // Not so far back, usually.
        let place = || self.items.lock().unwrap().live.place(id, time);
        let mut found = place();
        for _ in 0..NEAR_PAGES {
            if found.is_some() {
                break;
            }
            let start = self.more_live(100).await?;
            // The list can be a moment behind.
            for _ in 0..if start { 50 } else { 1 } {
                found = place();
                if found.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if start {
                break;
            }
        }
        if let Some(place) = found {
            self.switch(None).await;
            return Ok(place);
        }
        // Further than that, starting there. The SDK shows only the thread if
        // the event is in one: then from the message beside it.
        let mut target = id.to_owned();
        if thread_of(&event) {
            let around = room
                .event_with_context(id, false, 20u32.into(), None)
                .await?;
            let near = around.events_before.iter().chain(&around.events_after);
            if let Some(other) = near.filter(|e| !thread_of(e)).find_map(|e| e.event_id()) {
                target = other.to_owned();
            }
        }
        let timeline = Arc::new(
            room.timeline_builder()
                .with_focus(TimelineFocus::Event {
                    target,
                    num_context_events: PAGE,
                    thread_mode: TimelineEventFocusThreadMode::Automatic {
                        hide_threaded_events: false,
                    },
                })
                .track_read_marker_and_receipts(TimelineReadReceiptTracking::MessageLikeEvents)
                .build()
                .await?,
        );
        self.look_at(timeline, false, |items| {
            items
                .place(id, time)
                .or_else(|| items.events().find_map(|e| e.event_id()).map(Into::into))
        })
        .await?
        .context("there is nothing to show there")
    }

    /// Shows a thread by itself.
    async fn open_thread(self: &Arc<Self>, root: &EventId) -> anyhow::Result<()> {
        let focus = TimelineFocus::Thread {
            thread_id: root.to_owned(),
        };
        let timeline = Arc::new(
            self.live
                .room()
                .timeline_builder()
                .with_focus(focus)
                .track_read_marker_and_receipts(TimelineReadReceiptTracking::MessageLikeEvents)
                .build()
                .await?,
        );
        // What's on this device comes first, without its beginning.
        for _ in 0..5 {
            let start = timeline.paginate_backwards(PAGE).await?;
            if start || timeline.items().await.len() >= usize::from(PAGE) {
                break;
            }
        }
        self.look_at(timeline, true, |_| Some(())).await?;
        Ok(())
    }

    /// Shows a timeline instead of the newest messages, and follows it.
    /// Unless `check` finds nothing in it.
    async fn look_at<T>(
        self: &Arc<Self>,
        timeline: Arc<Timeline>,
        thread: bool,
        check: impl FnOnce(&List) -> Option<T>,
    ) -> anyhow::Result<Option<T>> {
        let room = self.live.room();
        let (first, changes) = timeline.subscribe().await;
        let first: Vec<_> = first.into_iter().collect();
        fetch_quotes(&timeline, &first);
        let turn = {
            let mut items = self.items.lock().unwrap();
            items.turns += 1;
            items.turns
        };
        let mut items = List {
            list: first.clone(),
            tag: format!("{turn}:"),
            keys: HashMap::new(),
            since: room
                .get_state_event_static::<RoomEncryptionEventContent>()
                .await
                .ok()
                .flatten()
                .and_then(|raw| raw.deserialize().ok()?.as_sync()?.origin_server_ts().into()),
        };
        items.learn(&first);
        let Some(found) = check(&items) else {
            return Ok(None);
        };
        self.switch(Some(Past {
            timeline: timeline.clone(),
            items,
            thread,
            follow: None,
        }))
        .await;
        // Weak: it mustn't keep alive what ends it.
        let this = Arc::downgrade(self);
        let follow = tokio::spawn(async move {
            timeline.fetch_members().await;
            pin_mut!(changes);
            while let Some(diffs) = changes.next().await {
                let Some(this) = this.upgrade() else { return };
                if !this.changed(Some(turn), &timeline, diffs).await {
                    return;
                }
            }
        });
        if let Some(past) = &mut self.items.lock().unwrap().past {
            past.follow = Some(follow.abort_handle());
        }
        Ok(Some(found))
    }

    /// Loads newer messages after a part from long ago. At its end the newest
    /// messages take over, going back to the message `keep` at least. True
    /// once they have.
    async fn newer(&self, keep: &str) -> anyhow::Result<bool> {
        let timeline = {
            let items = self.items.lock().unwrap();
            match &items.past {
                Some(past) if !past.thread => past.timeline.clone(),
                _ => return Ok(true),
            }
        };
        if !timeline.paginate_forwards(PAGE).await? {
            return Ok(false);
        }
        if let Ok(keep) = EventId::parse(keep) {
            let there = || self.items.lock().unwrap().live.has(&keep);
            let len = || self.items.lock().unwrap().live.list.len();
            // A page can bring fewer than asked for: as long as there are
            // more.
            let mut same = 0;
            while !there() && same < 5 {
                let before = len();
                self.more_live(100).await?;
                same = if len() > before { 0 } else { same + 1 };
            }
            // Rather later than losing the place.
            if !there() {
                return Ok(false);
            }
        }
        self.switch(None).await;
        Ok(true)
    }
}

/// The last message the user has read, by the receipts they sent.
pub async fn last_receipt(room: &Room, me: &UserId) -> Option<OwnedEventId> {
    let mut newest = None;
    for kind in [StoredReceipt::Read, StoredReceipt::ReadPrivate] {
        for thread in [ReceiptThread::Unthreaded, ReceiptThread::Main] {
            let receipt = room.load_user_receipt(kind.clone(), &thread, me).await;
            if let Ok(Some((id, receipt))) = receipt {
                newest = newest.max(Some((receipt.ts, id)));
            }
        }
    }
    newest.map(|(_, id)| id)
}

/// Whether a message is in a thread.
fn thread_of(event: &TimelineEvent) -> bool {
    #[derive(serde::Deserialize)]
    struct Relation {
        rel_type: Option<String>,
    }
    #[derive(serde::Deserialize)]
    struct Content {
        #[serde(rename = "m.relates_to")]
        relates_to: Option<Relation>,
    }
    let content = event.raw().get_field::<Content>("content").ok().flatten();
    content
        .and_then(|c| c.relates_to?.rel_type)
        .is_some_and(|t| t == "m.thread")
}

/// A room on the bus. Its tasks end when this is dropped.
pub struct OpenRoom {
    pub path: ObjectPath<'static>,
    _tasks: JoinSet<()>,
}

pub async fn open(
    bus: &zbus::Connection,
    client: &Client,
    settings: &Arc<Settings>,
    page: Page,
    room: Room,
    path: ObjectPath<'static>,
) -> anyhow::Result<OpenRoom> {
    let timeline = Arc::new(
        room.timeline_builder()
            .track_read_marker_and_receipts(TimelineReadReceiptTracking::MessageLikeEvents)
            .build()
            .await?,
    );
    let me = client.user_id().context("not signed in")?.to_owned();
    let (first, changes) = timeline.subscribe().await;
    let mut newest = List {
        list: first.into_iter().collect(),
        ..Default::default()
    };
    let first = newest.list.clone();
    newest.learn(&first);
    let shared = Arc::new(Shared {
        bus: bus.clone(),
        path: path.clone(),
        me,
        live: timeline.clone(),
        items: Mutex::new(Items {
            live: newest,
            ..Default::default()
        }),
        going: Default::default(),
        loading: Default::default(),
        page,
    });
    let (typing_guard, typing) = room.subscribe_to_typing_notifications();
    bus.object_server()
        .at(
            &path,
            RoomInterface {
                client: client.clone(),
                settings: settings.clone(),
                shared: shared.clone(),
                typing: Vec::new(),
                changed: Vec::new(),
            },
        )
        .await?;

    let mut tasks = JoinSet::new();
    {
        let (shared, timeline) = (shared.clone(), timeline.clone());
        tasks.spawn(async move {
            let first: Vec<_> = shared.items.lock().unwrap().live.list.clone();
            fetch_quotes(&timeline, &first);
            pin_mut!(changes);
            while let Some(diffs) = changes.next().await {
                shared.changed(None, &timeline, diffs).await;
            }
        });
    }
    {
        let (bus, path, room) = (bus.clone(), path.clone(), room.clone());
        tasks.spawn(async move { follow_typing(typing, typing_guard, room, bus, path).await });
    }
    {
        let (bus, path) = (bus.clone(), path.clone());
        tasks.spawn(async move { follow_identities(room, bus, path).await });
    }
    // Names and pictures of everyone, then enough history to fill a window.
    tasks.spawn(async move {
        timeline.fetch_members().await;
        let _loading = shared.loading.lock().await;
        let few = shared.items.lock().unwrap().live.list.len() < usize::from(PAGE);
        if few && let Err(e) = shared.more_live(PAGE).await {
            tracing::info!("could not load older messages: {e}");
        }
    });
    Ok(OpenRoom {
        path,
        _tasks: tasks,
    })
}

/// Loads the messages that others answer, when they aren't in the timeline.
fn fetch_quotes(timeline: &Arc<Timeline>, items: &[Arc<TimelineItem>]) {
    for item in items {
        let Some(event) = item.as_event() else {
            continue;
        };
        let missing = event
            .content()
            .in_reply_to()
            .is_some_and(|r| matches!(r.event, TimelineDetails::Unavailable));
        if let (true, Some(id)) = (missing, event.event_id()) {
            let (timeline, id) = (timeline.clone(), id.to_owned());
            tokio::spawn(async move {
                if let Err(e) = timeline.fetch_details_for_event(&id).await {
                    tracing::debug!("could not load a quoted message: {e}");
                }
            });
        }
    }
}

async fn follow_typing<G>(
    mut typing: tokio::sync::broadcast::Receiver<Vec<OwnedUserId>>,
    _guard: G,
    room: Room,
    bus: zbus::Connection,
    path: ObjectPath<'static>,
) {
    use tokio::sync::broadcast::error::RecvError;
    loop {
        let users = match typing.recv().await {
            Ok(users) => users,
            Err(RecvError::Lagged(_)) => continue,
            Err(RecvError::Closed) => return,
        };
        let mut names = Vec::new();
        for user in users {
            names.push(match room.get_member_no_sync(&user).await {
                Ok(Some(member)) => member.name().to_owned(),
                _ => user.localpart().to_owned(),
            });
        }
        let Ok(interface) = bus
            .object_server()
            .interface::<_, RoomInterface>(&path)
            .await
        else {
            return;
        };
        let mut this = interface.get_mut().await;
        if this.typing != names {
            this.typing = names;
            let _ = this.typing_changed(interface.signal_emitter()).await;
        }
    }
}

/// Keeps up with who in the room has another identity than before.
async fn follow_identities(room: Room, bus: zbus::Connection, path: ObjectPath<'static>) {
    let changes = match room.subscribe_to_identity_status_changes().await {
        Ok(changes) => changes,
        Err(e) => return tracing::warn!("identities aren't watched: {e}"),
    };
    pin_mut!(changes);
    while let Some(changes) = changes.next().await {
        let Ok(interface) = bus
            .object_server()
            .interface::<_, RoomInterface>(&path)
            .await
        else {
            return;
        };
        let mut now = interface.get().await.changed.clone();
        for change in changes {
            let user = change.user_id;
            now.retain(|(id, ..)| *id != user.as_str());
            let verified = match change.changed_to {
                IdentityState::VerificationViolation => true,
                IdentityState::PinViolation => false,
                IdentityState::Verified | IdentityState::Pinned => continue,
            };
            let name = match room.get_member_no_sync(&user).await {
                Ok(Some(member)) => member.name().to_owned(),
                _ => user.localpart().to_owned(),
            };
            now.push((user.to_string(), name, verified));
        }
        let mut this = interface.get_mut().await;
        if this.changed != now {
            this.changed = now;
            let _ = this
                .changed_identities_changed(interface.signal_emitter())
                .await;
        }
    }
}

pub struct RoomInterface {
    client: Client,
    settings: Arc<Settings>,
    shared: Arc<Shared>,
    typing: Vec<String>,
    /// Whose identity isn't what it was: ID, name, and whether the user had
    /// verified it.
    changed: Vec<(String, String, bool)>,
}

/// What the user wrote as a reason, if anything.
fn given(reason: &str) -> Option<&str> {
    Some(reason.trim()).filter(|r| !r.is_empty())
}

/// When a message or a change to one was sent, and what it says.
fn version(event: &TimelineEvent) -> Option<(u64, String)> {
    let event: serde_json::Value = event.raw().deserialize_as_unchecked().ok()?;
    let content = &event["content"];
    let content = match &content["m.new_content"] {
        serde_json::Value::Null => content,
        new => new,
    };
    let body = content["body"].as_str()?;
    Some((event["origin_server_ts"].as_u64()?, body.to_owned()))
}

fn chosen(choice: &str) -> zbus::fdo::Result<Option<bool>> {
    match choice {
        "default" => Ok(None),
        "on" => Ok(Some(true)),
        "off" => Ok(Some(false)),
        _ => Err(zbus::fdo::Error::InvalidArgs(
            "it's default, on or off".into(),
        )),
    }
}

impl RoomInterface {
    fn choose(&self, choose: impl FnOnce(&mut Choices)) {
        let room = self.shared.live.room().room_id().as_str();
        self.settings.choose(self.shared.me.as_str(), room, choose);
    }

    async fn those(&self, who: RoomMemberships) -> zbus::fdo::Result<Vec<Dict>> {
        let members = self.shared.live.room().members(who).await;
        Ok(members.map_err(failed)?.iter().map(person).collect())
    }

    fn id(id: &str) -> zbus::fdo::Result<TimelineEventItemId> {
        items::parse_id(id)
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs(format!("not a message ID: {id}")))
    }

    fn file(&self, id: &TimelineEventItemId) -> zbus::fdo::Result<items::File> {
        self.shared
            .items
            .lock()
            .unwrap()
            .shown()
            .events()
            .find(|e| e.identifier() == *id)
            .and_then(|e| items::file(e.content()))
            .ok_or_else(|| failed("this message has no file"))
    }
}

#[zbus::interface(name = "net.dunevent.Spoon.Room")]
impl RoomInterface {
    async fn get_items(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<(u64, Vec<Dict>)> {
        let _working = access::check(&header)?;
        let items = self.shared.items.lock().unwrap();
        Ok((items.serial, items.shown().dicts(&self.shared.me)))
    }

    #[zbus(signal)]
    async fn items_changed(
        emitter: &SignalEmitter<'_>,
        serial: u64,
        splices: Vec<Splice>,
    ) -> zbus::Result<()>;

    async fn load_more(&self, #[zbus(header)] header: Header<'_>) -> zbus::fdo::Result<bool> {
        let _working = access::check(&header)?;
        let _loading = self.shared.loading.lock().await;
        let _page = self.shared.page.lock().await;
        self.shared
            .timeline()
            .paginate_backwards(PAGE)
            .await
            .map_err(failed)
    }

    async fn show(
        &self,
        #[zbus(header)] header: Header<'_>,
        at: &str,
    ) -> zbus::fdo::Result<(String, bool)> {
        let _working = access::check(&header)?;
        let _going = self.shared.going.lock().await;
        if at == "newest" {
            // It's there already, so there's no waiting for what is loading.
            self.shared.switch(None).await;
            return Ok((String::new(), true));
        }
        let _loading = self.shared.loading.lock().await;
        if let Some(root) = at.strip_prefix("thread:") {
            let root = EventId::parse(root).map_err(failed)?;
            let opening = tokio::time::timeout(PATIENCE, self.shared.open_thread(&root));
            return match opening.await {
                Ok(opened) => opened.map(|()| (String::new(), true)).map_err(failed),
                Err(_) => Err(failed(gettext("The server takes too long to answer"))),
            };
        }
        let read = at == "read";
        let target = match at {
            "read" => self.shared.last_read().await,
            id => Some(EventId::parse(id).map_err(failed)?),
        };
        let Some(target) = target else {
            self.shared.switch(None).await;
            return Ok((String::new(), true));
        };
        let going = tokio::time::timeout(PATIENCE, self.shared.go_to(&target)).await;
        let place = match going {
            Ok(Ok(place)) => place.to_string(),
            // Better the newest than nothing.
            Ok(Err(e)) if read => {
                tracing::info!("could not go to the last read message: {e:#}");
                self.shared.switch(None).await;
                String::new()
            }
            Err(_) if read => {
                self.shared.switch(None).await;
                String::new()
            }
            Ok(Err(e)) => return Err(failed(e)),
            Err(_) => return Err(failed(gettext("The server takes too long to answer"))),
        };
        let live = self.shared.items.lock().unwrap().past.is_none();
        Ok((place, live))
    }

    async fn load_newer(
        &self,
        #[zbus(header)] header: Header<'_>,
        keep: &str,
    ) -> zbus::fdo::Result<bool> {
        let _working = access::check(&header)?;
        let _loading = self.shared.loading.lock().await;
        self.shared.newer(keep).await.map_err(failed)
    }

    async fn send(
        &self,
        #[zbus(header)] header: Header<'_>,
        body: &str,
        reply_to: &str,
        mentions: Vec<(String, String)>,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let content = message(body, &mentions, self.settings.get().markdown)?;
        if reply_to.is_empty() {
            self.shared
                .target()
                .send(content.with_relation(None).into())
                .await
                .map_err(failed)?;
        } else {
            let to = EventId::parse(reply_to).map_err(failed)?;
            self.shared
                .target()
                .send_reply(content, to)
                .await
                .map_err(failed)?;
        }
        Ok(())
    }

    async fn send_file(
        &self,
        #[zbus(header)] header: Header<'_>,
        path: &str,
        caption: &str,
        reply_to: &str,
        mentions: Vec<(String, String)>,
        about: Dict,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let path = Path::new(path);
        let mut filename = path
            .file_name()
            .ok_or_else(|| failed("not a file"))?
            .to_string_lossy()
            .into_owned();
        // Said now rather than after the upload.
        media::check_size(&self.client, path)
            .await
            .map_err(failed)?;
        let mut bytes = tokio::fs::read(path).await.map_err(failed)?;
        let mut mime = mime_guess::from_path(path).first_or_octet_stream();
        let wanted = about.get("compress").and_then(|v| bool::try_from(v).ok());
        if wanted == Some(true) && mime.type_() == mime::IMAGE {
            let made = tokio::task::spawn_blocking(move || (photo::compress(&bytes), bytes));
            let small;
            (small, bytes) = made.await.map_err(failed)?;
            if let Some((small, kind)) = small {
                bytes = small;
                mime = kind;
                let name = Path::new(&filename).with_extension(match mime == mime::IMAGE_PNG {
                    true => "png",
                    false => "jpg",
                });
                filename = name.to_string_lossy().into_owned();
            }
        }
        let mut turn = 1;
        if self.settings.get().clean_photos {
            let understood;
            (bytes, turn, understood) = tokio::task::spawn_blocking(move || {
                let (turn, understood) = photo::clean(&mut bytes);
                (bytes, turn, understood)
            })
            .await
            .map_err(failed)?;
            if !understood {
                return Err(failed(gettext(
                    "Can’t remove the location and other details from this file. You can send it as it is by turning that off in Preferences.",
                )));
            }
        }
        let size = UInt::try_from(bytes.len()).ok();
        let info = if mime.type_() == mime::IMAGE {
            // As it's shown, which can be on its side.
            let sides = imagesize::blob_size(&bytes).ok().map(|s| match turn {
                5..=8 => (s.height, s.width),
                _ => (s.width, s.height),
            });
            AttachmentInfo::Image(BaseImageInfo {
                width: sides.and_then(|s| UInt::try_from(s.0).ok()),
                height: sides.and_then(|s| UInt::try_from(s.1).ok()),
                size,
                ..Default::default()
            })
        } else {
            let known = |key: &str| about.get(key).and_then(|v| u64::try_from(v).ok());
            let duration = known("duration").map(Duration::from_millis);
            let side = |key| known(key).and_then(|n| UInt::try_from(n).ok());
            if mime.type_() == mime::VIDEO {
                AttachmentInfo::Video(BaseVideoInfo {
                    duration,
                    width: side("width"),
                    height: side("height"),
                    size,
                    ..Default::default()
                })
            } else if mime.type_() == mime::AUDIO {
                let voice = about.get("voice").and_then(|v| bool::try_from(v).ok());
                let waveform = about.get("waveform").and_then(|v| v.try_clone().ok());
                let waveform: Option<Vec<f64>> = waveform.and_then(|v| v.try_into().ok());
                let info = BaseAudioInfo {
                    duration,
                    size,
                    waveform: waveform
                        .map(|w| w.iter().map(|v| v.clamp(0.0, 1.0) as f32).collect()),
                };
                match voice {
                    Some(true) => AttachmentInfo::Voice(info),
                    _ => AttachmentInfo::Audio(info),
                }
            } else {
                AttachmentInfo::File(BaseFileInfo { size })
            }
        };
        let poster = match about.get("poster").map(|v| <&str>::try_from(v)) {
            Some(Ok(path)) => tokio::fs::read(path).await.ok(),
            _ => None,
        };
        let room = self.shared.live.room();
        let small = if mime.type_() == mime::IMAGE && room.encryption_state().is_encrypted() {
            let made = tokio::task::spawn_blocking(move || (photo::small(&bytes), bytes)).await;
            let small;
            (small, bytes) = made.map_err(failed)?;
            small
        } else {
            poster.and_then(photo::poster)
        };
        let (caption, mentions) = match caption.trim() {
            "" => (None, None),
            caption => {
                let markdown = self.settings.get().markdown;
                let (html, mentions) = formatted(caption, &mentions, markdown)?;
                let mut text = TextMessageEventContent::plain(caption);
                text.formatted = html;
                (Some(text), mentions)
            }
        };
        let in_reply_to = match reply_to {
            "" => None,
            id => Some(EventId::parse(id).map_err(failed)?),
        };
        self.shared
            .target()
            .send_attachment(
                AttachmentSource::Data { bytes, filename },
                mime,
                AttachmentConfig {
                    info: Some(info),
                    thumbnail: small,
                    caption,
                    mentions,
                    in_reply_to,
                    ..Default::default()
                },
            )
            .use_send_queue()
            .await
            .map_err(failed)
    }

    async fn edit(
        &self,
        #[zbus(header)] header: Header<'_>,
        id: &str,
        body: &str,
        mentions: Vec<(String, String)>,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let id = Self::id(id)?;
        let markdown = self.settings.get().markdown;
        let content = if self.file(&id).is_ok() {
            let caption = body.trim();
            let (formatted_caption, mentions) = formatted(caption, &mentions, markdown)?;
            EditedContent::MediaCaption {
                caption: Some(caption.to_owned()).filter(|c| !c.is_empty()),
                formatted_caption,
                mentions,
            }
        } else {
            EditedContent::RoomMessage(message(body, &mentions, markdown)?)
        };
        self.shared
            .timeline()
            .edit(&id, content)
            .await
            .map_err(failed)
    }

    async fn delete(&self, #[zbus(header)] header: Header<'_>, id: &str) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        self.shared
            .timeline()
            .redact(&Self::id(id)?, None)
            .await
            .map_err(failed)
    }

    async fn react(
        &self,
        #[zbus(header)] header: Header<'_>,
        id: &str,
        emoji: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        self.shared
            .timeline()
            .toggle_reaction(&Self::id(id)?, emoji)
            .await
            .map_err(failed)?;
        Ok(())
    }

    async fn retry(&self, #[zbus(header)] header: Header<'_>, id: &str) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        self.shared.live.room().send_queue().set_enabled(true);
        self.shared
            .timeline()
            .retry_send(&Self::id(id)?, SendTarget::Event)
            .await
            .map_err(failed)?;
        Ok(())
    }

    async fn list_packs(&self, #[zbus(header)] header: Header<'_>) -> zbus::fdo::Result<Vec<Pack>> {
        let _working = access::check(&header)?;
        packs::at_hand(self.shared.live.room())
            .await
            .map_err(failed)
    }

    async fn list_own_packs(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<Vec<Pack>> {
        let _working = access::check(&header)?;
        packs::of(self.shared.live.room()).await.map_err(failed)
    }

    async fn add_picture(
        &self,
        #[zbus(header)] header: Header<'_>,
        pack: &str,
        name: &str,
        path: &str,
    ) -> zbus::fdo::Result<String> {
        let _working = access::check(&header)?;
        packs::add(self.shared.live.room(), pack, name, path)
            .await
            .map_err(failed)
    }

    async fn remove_picture(
        &self,
        #[zbus(header)] header: Header<'_>,
        pack: &str,
        name: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        packs::remove(self.shared.live.room(), pack, name)
            .await
            .map_err(failed)
    }

    async fn send_sticker(
        &self,
        #[zbus(header)] header: Header<'_>,
        uri: &str,
        reply_to: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let mut sticker = packs::sticker(self.shared.live.room(), uri)
            .await
            .map_err(failed)?;
        if !reply_to.is_empty() {
            let to = EventId::parse(reply_to).map_err(failed)?;
            sticker.relates_to = Some(matrix_sdk::ruma::events::room::message::Relation::Reply(
                Reply::with_event_id(to),
            ));
        }
        self.shared
            .target()
            .send(sticker.into())
            .await
            .map_err(failed)?;
        Ok(())
    }

    /// Asks the room something.
    async fn send_poll(
        &self,
        #[zbus(header)] header: Header<'_>,
        question: &str,
        answers: Vec<String>,
        several: bool,
        hidden: bool,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let invalid = |e: &str| zbus::fdo::Error::InvalidArgs(e.to_owned());
        let answers: Vec<_> = answers
            .iter()
            .map(|a| a.trim())
            .filter(|a| !a.is_empty())
            .collect();
        if question.trim().is_empty() || answers.len() < 2 {
            return Err(invalid("a poll needs a question and two answers"));
        }
        let choices = if several { answers.len() } else { 1 };
        let mut all = Vec::new();
        for answer in &answers {
            let id = hex(&random::<8>().map_err(failed)?);
            all.push(UnstablePollAnswer::new(id, *answer));
        }
        // For apps that don't know polls.
        let mut plain = question.trim().to_owned();
        for (i, answer) in answers.iter().enumerate() {
            plain.push_str(&format!("\n{}. {answer}", i + 1));
        }
        let all = all
            .try_into()
            .map_err(|_| invalid("a poll has no more than 20 answers"))?;
        let mut poll = UnstablePollStartContentBlock::new(question.trim(), all);
        poll.kind = match hidden {
            true => PollKind::Undisclosed,
            false => PollKind::Disclosed,
        };
        poll.max_selections = UInt::try_from(choices).unwrap_or(UInt::MIN);
        let content = NewUnstablePollStartEventContent::plain_text(plain, poll);
        let sent = self
            .shared
            .target()
            .send(AnyMessageLikeEventContent::UnstablePollStart(
                content.into(),
            ))
            .await;
        sent.map(|_| ()).map_err(failed)
    }

    /// Votes in a poll, instead of what was voted before.
    async fn vote(
        &self,
        #[zbus(header)] header: Header<'_>,
        id: &str,
        answers: Vec<String>,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let content =
            UnstablePollResponseEventContent::new(answers, EventId::parse(id).map_err(failed)?);
        let sent = self
            .shared
            .live
            .send(AnyMessageLikeEventContent::UnstablePollResponse(content))
            .await;
        sent.map(|_| ()).map_err(failed)
    }

    /// Ends one's own poll. `text` tells how it ended, for apps that don't
    /// know polls.
    async fn end_poll(
        &self,
        #[zbus(header)] header: Header<'_>,
        id: &str,
        text: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let content = UnstablePollEndEventContent::new(text, EventId::parse(id).map_err(failed)?);
        let sent = self
            .shared
            .live
            .send(AnyMessageLikeEventContent::UnstablePollEnd(content))
            .await;
        sent.map(|_| ()).map_err(failed)
    }

    async fn send_location(
        &self,
        #[zbus(header)] header: Header<'_>,
        geo: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        if !geo.starts_with("geo:") {
            return Err(zbus::fdo::Error::InvalidArgs("not a geo: link".into()));
        }
        // The text is for apps that don't know what a location is.
        let place = LocationMessageEventContent::new(format!("Location: {geo}"), geo.to_owned());
        let content = RoomMessageEventContent::new(MessageType::Location(place));
        let sent = self.shared.target().send(content.into()).await;
        sent.map(|_| ()).map_err(failed)
    }

    async fn get_choices(&self, #[zbus(header)] header: Header<'_>) -> zbus::fdo::Result<Dict> {
        let _working = access::check(&header)?;
        let room = self.shared.live.room().room_id().as_str();
        let choices = self.settings.choices(self.shared.me.as_str(), room);
        let name = |choice| match choice {
            None => "default",
            Some(true) => "on",
            Some(false) => "off",
        };
        let mut dict = Dict::new();
        put(&mut dict, "typing", name(choices.typing));
        put(&mut dict, "receipts", name(choices.receipts));
        put(&mut dict, "urgent", choices.urgent);
        Ok(dict)
    }

    async fn set_typing_choice(
        &self,
        #[zbus(header)] header: Header<'_>,
        choice: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let choice = chosen(choice)?;
        self.choose(|c| c.typing = choice);
        Ok(())
    }

    async fn set_receipts_choice(
        &self,
        #[zbus(header)] header: Header<'_>,
        choice: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let choice = chosen(choice)?;
        self.choose(|c| c.receipts = choice);
        Ok(())
    }

    async fn set_urgent(
        &self,
        #[zbus(header)] header: Header<'_>,
        on: bool,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        self.choose(|c| c.urgent = on);
        Ok(())
    }

    async fn mark_read(
        &self,
        #[zbus(header)] header: Header<'_>,
        up_to: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        // The second moves the line above unread messages, on other devices
        // too.
        let (live, room) = (&self.shared.live, self.shared.live.room());
        // A private one still counts for the user's own devices.
        let public = self
            .settings
            .sends_receipts(self.shared.me.as_str(), room.room_id().as_str());
        let receipt = if public {
            ReceiptType::Read
        } else {
            ReceiptType::ReadPrivate
        };
        if up_to.is_empty() {
            for kind in [receipt, ReceiptType::FullyRead] {
                live.mark_as_read(kind).await.map_err(failed)?;
            }
        } else {
            let id = EventId::parse(up_to).map_err(failed)?;
            let receipts = Receipts::new().fully_read_marker(id.clone());
            let receipts = if public {
                receipts.public_read_receipt(id)
            } else {
                receipts.private_read_receipt(id)
            };
            room.send_multiple_receipts(receipts)
                .await
                .map_err(failed)?;
        }
        if room.is_marked_unread() {
            room.set_unread_flag(false).await.map_err(failed)?;
        }
        Ok(())
    }

    async fn report(
        &self,
        #[zbus(header)] header: Header<'_>,
        id: &str,
        reason: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let id = EventId::parse(id).map_err(failed)?;
        let reason = Some(reason.trim().to_owned()).filter(|r| !r.is_empty());
        let room = self.shared.live.room();
        room.report_content(id.clone(), reason)
            .await
            .map_err(failed)?;
        // It was told, even if that can't be remembered.
        if let Err(e) = remember_reported(room, &id).await {
            tracing::warn!("can't remember what was reported: {e:#}");
        }
        Ok(())
    }

    async fn list_reported(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<Vec<String>> {
        let _working = access::check(&header)?;
        let all = reported(self.shared.live.room()).await.map_err(failed)?;
        Ok(all.into_iter().collect())
    }

    async fn get_link(
        &self,
        #[zbus(header)] header: Header<'_>,
        id: &str,
    ) -> zbus::fdo::Result<String> {
        let _working = access::check(&header)?;
        let id = EventId::parse(id).map_err(failed)?;
        let link = self.shared.live.room().matrix_to_event_permalink(id).await;
        Ok(link.map_err(failed)?.to_string())
    }

    async fn set_typing(
        &self,
        #[zbus(header)] header: Header<'_>,
        typing: bool,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let room = self.shared.live.room().room_id();
        let me = self.shared.me.as_str();
        if typing && !self.settings.sends_typing(me, room.as_str()) {
            return Ok(());
        }
        self.shared
            .live
            .room()
            .typing_notice(typing)
            .await
            .map_err(failed)
    }

    #[zbus(property)]
    fn typing(&self) -> Vec<String> {
        self.typing.clone()
    }

    async fn get_media(
        &self,
        #[zbus(header)] header: Header<'_>,
        id: &str,
        thumbnail: bool,
    ) -> zbus::fdo::Result<OwnedFd> {
        let _working = access::check(&header)?;
        let file = self.file(&Self::id(id)?)?;
        let source = match (thumbnail, file.thumbnail) {
            (true, Some(source)) => source,
            // Only pictures can stand in for themselves, and not huge ones.
            (true, None) if !file.mime.starts_with("image/") || file.size > SMALL_PICTURE => {
                use matrix_sdk::ruma::events::room::MediaSource;
                let MediaSource::Plain(uri) = file.source else {
                    return Err(failed("there is no small version of this file"));
                };
                let bytes = media::fetch_scaled(&self.client, uri, 800, 600)
                    .await
                    .map_err(failed)?;
                return media::memory_file(&bytes).map_err(failed);
            }
            _ => file.source,
        };
        let bytes = media::fetch(&self.client, source).await.map_err(failed)?;
        media::memory_file(&bytes).map_err(failed)
    }

    async fn get_members(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<Vec<Dict>> {
        let _working = access::check(&header)?;
        let mut members = self
            .shared
            .live
            .room()
            .members(RoomMemberships::JOIN | RoomMemberships::INVITE)
            .await
            .map_err(failed)?;
        members.sort_by_cached_key(|m| (-level(m).min(i64::MAX - 1), m.name().to_lowercase()));
        Ok(members.iter().map(person).collect())
    }

    async fn get_member(
        &self,
        #[zbus(header)] header: Header<'_>,
        user_id: &str,
    ) -> zbus::fdo::Result<Dict> {
        let _working = access::check(&header)?;
        let user = UserId::parse(user_id).map_err(failed)?;
        let member = self
            .shared
            .live
            .room()
            .get_member(&user)
            .await
            .map_err(failed)?
            // Not those who left or were banned.
            .filter(|m| {
                matches!(
                    m.membership(),
                    MembershipState::Join | MembershipState::Invite
                )
            })
            .ok_or_else(|| failed("there is no such member"))?;
        let mut dict = person(&member);
        let identity = self.client.encryption().get_user_identity(&user).await;
        let verified = matches!(identity, Ok(Some(i)) if i.is_verified());
        put(&mut dict, "verified", verified);
        let ignored = self.client.is_user_ignored(&user).await;
        put(&mut dict, "ignored", ignored);
        Ok(dict)
    }

    async fn invite(
        &self,
        #[zbus(header)] header: Header<'_>,
        user_id: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let user = UserId::parse(user_id).map_err(failed)?;
        self.shared
            .live
            .room()
            .invite_user_by_id(&user)
            .await
            .map_err(failed)
    }

    async fn get_settings(&self, #[zbus(header)] header: Header<'_>) -> zbus::fdo::Result<Dict> {
        let _working = access::check(&header)?;
        let room = self.shared.live.room();
        let levels = room.power_levels().await.map_err(failed)?;
        let me = &self.shared.me;
        let may = |kind: StateEventType| levels.user_can_send_state(me, kind);
        let mut dict = Dict::new();
        put(&mut dict, "name", room.name().unwrap_or_default());
        let topic = room.topic().unwrap_or_default();
        put(&mut dict, "topic-markup", crate::markup::from_plain(&topic));
        put(&mut dict, "topic", topic);
        let avatar = room.avatar_url().map(|u| u.to_string());
        put(&mut dict, "avatar", avatar.unwrap_or_default());
        let address = room.canonical_alias().map(|a| a.to_string());
        put(&mut dict, "address", address.unwrap_or_default());
        let join = match room.join_rule() {
            Some(JoinRule::Public) => "public",
            Some(JoinRule::Knock) => "knock",
            Some(JoinRule::Invite | JoinRule::Private) | None => "invite",
            Some(JoinRule::Restricted(_)) => "space",
            _ => "other",
        };
        put(&mut dict, "join", join);
        put(&mut dict, "in-space", !holders(room).await.is_empty());
        let history = match room.history_visibility_or_default() {
            HistoryVisibility::WorldReadable => "world",
            HistoryVisibility::Invited => "invited",
            HistoryVisibility::Joined => "joined",
            _ => "members",
        };
        put(&mut dict, "history", history);
        let level = match levels.for_user(me) {
            UserPowerLevel::Infinite => i64::MAX,
            UserPowerLevel::Int(n) => n.into(),
            _ => 0,
        };
        put(&mut dict, "level", level);
        for (key, kind) in [
            ("can-name", StateEventType::RoomName),
            ("can-topic", StateEventType::RoomTopic),
            ("can-avatar", StateEventType::RoomAvatar),
            ("can-address", StateEventType::RoomCanonicalAlias),
            ("can-join", StateEventType::RoomJoinRules),
            ("can-history", StateEventType::RoomHistoryVisibility),
            ("can-roles", StateEventType::RoomPowerLevels),
            ("can-guests", StateEventType::RoomGuestAccess),
            ("can-packs", StateEventType::RoomImagePack),
            ("can-upgrade", StateEventType::RoomTombstone),
            ("can-pin", StateEventType::RoomPinnedEvents),
            ("can-join-calls", StateEventType::CallMember),
        ] {
            put(&mut dict, key, may(kind));
        }
        put(&mut dict, "can-invite", levels.user_can_invite(me));
        put(&mut dict, "can-remove", levels.user_can_kick(me));
        put(&mut dict, "can-ban", levels.user_can_ban(me));
        put(
            &mut dict,
            "can-delete",
            levels.user_can_redact_event_of_other(me),
        );
        Ok(dict)
    }

    async fn set_name(
        &self,
        #[zbus(header)] header: Header<'_>,
        name: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let room = self.shared.live.room();
        room.set_name(name.trim().to_owned())
            .await
            .map_err(failed)?;
        Ok(())
    }

    async fn set_topic(
        &self,
        #[zbus(header)] header: Header<'_>,
        topic: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let room = self.shared.live.room();
        room.set_room_topic(topic.trim()).await.map_err(failed)?;
        Ok(())
    }

    async fn set_picture(
        &self,
        #[zbus(header)] header: Header<'_>,
        path: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let room = self.shared.live.room();
        if path.is_empty() {
            room.remove_avatar().await.map_err(failed)?;
        } else {
            let (mime, bytes) = media::picture_file(path).await.map_err(failed)?;
            room.upload_avatar(&mime, bytes, None)
                .await
                .map_err(failed)?;
        }
        Ok(())
    }

    async fn set_join(
        &self,
        #[zbus(header)] header: Header<'_>,
        rule: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let rule = match rule {
            "public" => JoinRule::Public,
            "knock" => JoinRule::Knock,
            "invite" => JoinRule::Invite,
            "space" => {
                let spaces = holders(self.shared.live.room()).await;
                let spaces = spaces.into_iter().map(AllowRule::room_membership);
                JoinRule::Restricted(Restricted::new(spaces.collect()))
            }
            _ => return Err(zbus::fdo::Error::InvalidArgs(format!("no rule {rule}"))),
        };
        let room = self.shared.live.room();
        let settings = room.privacy_settings();
        settings.update_join_rule(rule).await.map_err(failed)
    }

    async fn get_guests(&self, #[zbus(header)] header: Header<'_>) -> zbus::fdo::Result<bool> {
        let _working = access::check(&header)?;
        rules::guests(self.shared.live.room()).await.map_err(failed)
    }

    async fn set_guests(
        &self,
        #[zbus(header)] header: Header<'_>,
        on: bool,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let guests = match on {
            true => GuestAccess::CanJoin,
            false => GuestAccess::Forbidden,
        };
        let room = self.shared.live.room();
        room.send_state_event(RoomGuestAccessEventContent::new(guests))
            .await
            .map_err(failed)?;
        Ok(())
    }

    async fn get_levels(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<HashMap<&'static str, i64>> {
        let _working = access::check(&header)?;
        let all = rules::all(self.shared.live.room()).await.map_err(failed)?;
        Ok(all.into_iter().collect())
    }

    async fn set_level(
        &self,
        #[zbus(header)] header: Header<'_>,
        what: &str,
        level: i64,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        rules::set(self.shared.live.room(), what, level)
            .await
            .map_err(failed)
    }

    async fn list_addresses(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<Vec<String>> {
        let _working = access::check(&header)?;
        rules::addresses(self.shared.live.room())
            .await
            .map_err(failed)
    }

    async fn add_address(
        &self,
        #[zbus(header)] header: Header<'_>,
        address: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        rules::add_address(self.shared.live.room(), address)
            .await
            .map_err(failed)
    }

    async fn remove_address(
        &self,
        #[zbus(header)] header: Header<'_>,
        address: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        rules::remove_address(self.shared.live.room(), address)
            .await
            .map_err(failed)
    }

    async fn can_be_newer(&self, #[zbus(header)] header: Header<'_>) -> zbus::fdo::Result<bool> {
        let _working = access::check(&header)?;
        let room = self.shared.live.room();
        Ok(room.tombstone_content().is_none() && rules::newer(room).await.is_some())
    }

    async fn upgrade(&self, #[zbus(header)] header: Header<'_>) -> zbus::fdo::Result<String> {
        let working = access::check(&header)?;
        let room = self.shared.live.room().clone();
        let spaces = holders(&room).await;
        let new = rules::upgrade(&room).await.map_err(failed)?;
        let id = new.to_string();
        // Inviting many people takes a while.
        tokio::spawn(async move {
            let _working = working;
            rules::bring_along(room, new, spaces).await;
        });
        Ok(id)
    }

    async fn set_history(
        &self,
        #[zbus(header)] header: Header<'_>,
        who: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let who = match who {
            "world" => HistoryVisibility::WorldReadable,
            "members" => HistoryVisibility::Shared,
            "invited" => HistoryVisibility::Invited,
            "joined" => HistoryVisibility::Joined,
            _ => {
                return Err(zbus::fdo::Error::InvalidArgs(format!(
                    "nobody called {who}"
                )));
            }
        };
        let room = self.shared.live.room();
        let settings = room.privacy_settings();
        settings
            .update_room_history_visibility(who)
            .await
            .map_err(failed)
    }

    async fn set_address(
        &self,
        #[zbus(header)] header: Header<'_>,
        address: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        rules::set_main(self.shared.live.room(), address)
            .await
            .map_err(failed)
    }

    async fn is_listed(&self, #[zbus(header)] header: Header<'_>) -> zbus::fdo::Result<bool> {
        let _working = access::check(&header)?;
        let room = self.shared.live.room();
        let settings = room.privacy_settings();
        let listed = settings.get_room_visibility().await.map_err(failed)?;
        Ok(listed == Visibility::Public)
    }

    async fn set_listed(
        &self,
        #[zbus(header)] header: Header<'_>,
        on: bool,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let room = self.shared.live.room();
        let settings = room.privacy_settings();
        let how = if on {
            Visibility::Public
        } else {
            Visibility::Private
        };
        settings.update_room_visibility(how).await.map_err(failed)
    }

    async fn remove_member(
        &self,
        #[zbus(header)] header: Header<'_>,
        user_id: &str,
        reason: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let user = UserId::parse(user_id).map_err(failed)?;
        let room = self.shared.live.room();
        room.kick_user(&user, given(reason)).await.map_err(failed)
    }

    async fn set_banned(
        &self,
        #[zbus(header)] header: Header<'_>,
        user_id: &str,
        on: bool,
        reason: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let user = UserId::parse(user_id).map_err(failed)?;
        let room = self.shared.live.room();
        if on {
            room.ban_user(&user, given(reason)).await.map_err(failed)
        } else {
            room.unban_user(&user, given(reason)).await.map_err(failed)
        }
    }

    async fn list_banned(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<Vec<Dict>> {
        let _working = access::check(&header)?;
        self.those(RoomMemberships::BAN).await
    }

    async fn list_knocking(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<Vec<Dict>> {
        let _working = access::check(&header)?;
        self.those(RoomMemberships::KNOCK).await
    }

    async fn set_role(
        &self,
        #[zbus(header)] header: Header<'_>,
        user_id: &str,
        level: i64,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let user = UserId::parse(user_id).map_err(failed)?;
        rules::set_role(self.shared.live.room(), &user, level)
            .await
            .map_err(failed)
    }

    async fn report_room(
        &self,
        #[zbus(header)] header: Header<'_>,
        reason: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let room = self.shared.live.room();
        room.report_room(reason.trim().to_owned())
            .await
            .map_err(failed)?;
        Ok(())
    }

    async fn can_call_all(&self, #[zbus(header)] header: Header<'_>) -> zbus::fdo::Result<bool> {
        let _working = access::check(&header)?;
        let room = self.shared.live.room();
        let levels = room.power_levels().await.map_err(failed)?;
        Ok(levels.user_can_trigger_room_notification(&self.shared.me))
    }

    async fn forward(
        &self,
        #[zbus(header)] header: Header<'_>,
        id: &str,
        room: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let id = Self::id(id)?;
        let target = RoomId::parse(room).map_err(failed)?;
        let target = self
            .client
            .get_room(&target)
            .ok_or_else(|| failed("there is no such room"))?;
        let content: AnyMessageLikeEventContent = {
            let items = self.shared.items.lock().unwrap();
            let event = items.shown().events().find(|e| e.identifier() == id);
            let content = event.map(|e| e.content());
            // Only what it says: not whom it answered or called.
            if let Some(message) = content.and_then(|c| c.as_message()) {
                RoomMessageEventContent::new(message.msgtype().clone()).into()
            } else if let Some(sticker) = content.and_then(|c| c.as_sticker()) {
                sticker.content().clone().into()
            } else {
                return Err(failed("this can't be forwarded"));
            }
        };
        target.send_queue().send(content).await.map_err(failed)?;
        Ok(())
    }

    async fn search(
        &self,
        #[zbus(header)] header: Header<'_>,
        words: &str,
        more: bool,
    ) -> zbus::fdo::Result<(Vec<Dict>, bool)> {
        let _working = access::check(&header)?;
        let room = self.shared.live.room();
        let mut whole = false;
        if more {
            let caches = self
                .client
                .event_cache()
                .ok_or_else(|| failed("no messages are kept"))?;
            let (cache, _drop) = caches.room(room.room_id()).await.map_err(failed)?;
            // Through what's here first, then from the server.
            let mut new = 0;
            for _ in 0..40 {
                let _page = self.shared.page.lock().await;
                let got = cache.pagination().run_backwards_once(100).await;
                let got = got.map_err(failed)?;
                whole = got.reached_start;
                if got.from_network {
                    new += got.events.len();
                }
                if whole || new >= 500 {
                    break;
                }
            }
        }
        let mut found = search::find(
            &search::stored(&self.client, self.shared.live.room().room_id())
                .await
                .map_err(failed)?,
            words,
        );
        found.truncate(100);
        Ok((
            search::describe(self.shared.live.room(), found).await,
            whole,
        ))
    }

    async fn get_versions(
        &self,
        #[zbus(header)] header: Header<'_>,
        id: &str,
    ) -> zbus::fdo::Result<Vec<(u64, String)>> {
        let _working = access::check(&header)?;
        let id = EventId::parse(id).map_err(failed)?;
        let room = self.shared.live.room();
        let first = room.load_or_fetch_event(&id, None).await.map_err(failed)?;
        let edits = room
            .relations(
                id,
                RelationsOptions {
                    limit: Some(UInt::from(50u32)),
                    include_relations: IncludeRelations::RelationsOfType(RelationType::Replacement),
                    ..Default::default()
                },
            )
            .await
            .map_err(failed)?;
        let author = first.sender();
        // Newest first, as they come.
        let own = edits.chunk.into_iter().filter(|e| e.sender() == author);
        let all = std::iter::once(first).chain(own.collect::<Vec<_>>().into_iter().rev());
        Ok(all.filter_map(|e| version(&e)).collect())
    }

    async fn delete_messages_of(
        &self,
        #[zbus(header)] header: Header<'_>,
        user_id: &str,
        reason: &str,
    ) -> zbus::fdo::Result<u32> {
        let _working = access::check(&header)?;
        let user = UserId::parse(user_id).map_err(failed)?;
        let room = self.shared.live.room();
        let mut count = 0;
        for hit in search::all(
            &search::stored(&self.client, self.shared.live.room().room_id())
                .await
                .map_err(failed)?,
        ) {
            if hit.sender == user {
                room.redact(&hit.id, given(reason), None)
                    .await
                    .map_err(failed)?;
                count += 1;
            }
        }
        Ok(count)
    }

    async fn list_pinned(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<Vec<Dict>> {
        let _working = access::check(&header)?;
        let room = self.shared.live.room();
        let pinned = room.pinned_event_ids().unwrap_or_default();
        // What's here has the changes made to them; the rest is fetched.
        let mut events = search::stored(&self.client, self.shared.live.room().room_id())
            .await
            .map_err(failed)?;
        for id in pinned.iter().rev().take(100) {
            if !events
                .iter()
                .any(|e| e.event_id().is_some_and(|e| *e == **id))
            {
                match room.load_or_fetch_event(id, None).await {
                    Ok(event) => events.push(event),
                    Err(e) => tracing::info!("could not load a pinned message: {e}"),
                }
            }
        }
        let mut found = search::all(&events);
        found.retain(|hit| pinned.contains(&hit.id));
        Ok(search::describe(self.shared.live.room(), found).await)
    }

    async fn set_pinned(
        &self,
        #[zbus(header)] header: Header<'_>,
        id: &str,
        on: bool,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let id = EventId::parse(id).map_err(failed)?;
        let room = self.shared.live.room();
        if on {
            room.pin_event(&id).await.map_err(failed)?;
        } else {
            room.unpin_event(&id).await.map_err(failed)?;
        }
        Ok(())
    }

    async fn list_files(&self, #[zbus(header)] header: Header<'_>) -> zbus::fdo::Result<Vec<Dict>> {
        let _working = access::check(&header)?;
        let mut found = search::all(
            &search::stored(&self.client, self.shared.live.room().room_id())
                .await
                .map_err(failed)?,
        );
        found.retain(|hit| hit.file.is_some());
        found.truncate(300);
        Ok(search::describe(self.shared.live.room(), found).await)
    }

    #[zbus(property)]
    fn changed_identities(&self) -> Vec<(String, String, bool)> {
        self.changed.clone()
    }

    async fn accept_identity(
        &self,
        #[zbus(header)] header: Header<'_>,
        user_id: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let user = UserId::parse(user_id).map_err(failed)?;
        let encryption = self.client.encryption();
        let identity = encryption.get_user_identity(&user).await.map_err(failed)?;
        let identity = identity.ok_or_else(|| failed("no such identity"))?;
        if identity.has_verification_violation() {
            identity.withdraw_verification().await.map_err(failed)?;
        }
        identity.pin().await.map_err(failed)
    }

    async fn can_encrypt(&self, #[zbus(header)] header: Header<'_>) -> zbus::fdo::Result<bool> {
        let _working = access::check(&header)?;
        let room = self.shared.live.room();
        let state = room.latest_encryption_state().await.map_err(failed)?;
        if state != EncryptionState::NotEncrypted {
            return Ok(false);
        }
        let me = room.get_member(&self.shared.me).await.map_err(failed)?;
        Ok(me.is_some_and(|m| m.can_send_state(StateEventType::RoomEncryption)))
    }

    async fn enable_encryption(&self, #[zbus(header)] header: Header<'_>) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let room = self.shared.live.room();
        room.enable_encryption().await.map_err(failed)
    }

    /// Version of this interface.
    #[zbus(property)]
    fn api_version(&self) -> u32 {
        ROOM_API_VERSION
    }
}

fn level(m: &RoomMember) -> i64 {
    match m.power_level() {
        UserPowerLevel::Infinite => i64::MAX,
        UserPowerLevel::Int(n) => n.into(),
        _ => 0,
    }
}

fn person(m: &RoomMember) -> Dict {
    let mut dict = Dict::new();
    put(&mut dict, "id", m.user_id().as_str());
    put(&mut dict, "name", m.name());
    let avatar = m.avatar_url().map(|u| u.to_string()).unwrap_or_default();
    put(&mut dict, "avatar", avatar);
    put(&mut dict, "level", level(m));
    let invited = *m.membership() == MembershipState::Invite;
    put(&mut dict, "invited", invited);
    dict
}

/// A text as a message, in Markdown or just as it is; `/me` makes it an action.
/// `mentions`: parts of the text that stand for people, and who.
fn message(
    body: &str,
    mentions: &[(String, String)],
    markdown: bool,
) -> zbus::fdo::Result<RoomMessageEventContentWithoutRelation> {
    use RoomMessageEventContentWithoutRelation as Content;
    let body = body.trim();
    if body.is_empty() {
        return Err(zbus::fdo::Error::InvalidArgs("the message is empty".into()));
    }
    let (action, body) = match body.strip_prefix("/me ") {
        Some(action) => (true, action),
        None => (false, body),
    };
    let (html, mentions) = formatted(body, mentions, markdown)?;
    let content = match (html, action) {
        (Some(html), true) => Content::emote_html(body, html.body),
        (Some(html), false) => Content::text_html(body, html.body),
        (None, true) => Content::emote_plain(body),
        (None, false) => Content::text_plain(body),
    };
    Ok(match mentions {
        Some(mentions) => content.add_mentions(mentions),
        None => content,
    })
}

/// A text as HTML, if it needs to be, and who it's to tell.
fn formatted(
    body: &str,
    mentions: &[(String, String)],
    markdown: bool,
) -> zbus::fdo::Result<(Option<FormattedBody>, Option<Mentions>)> {
    let inline = Inline::new(mentions.iter().map(|(a, b)| (a.as_str(), b.as_str())));
    let mut people = Vec::new();
    let mut all = false;
    for (shown, user) in mentions {
        if user == "@room" {
            all |= body.contains("@room");
            continue;
        }
        if user.starts_with("mxc://") {
            continue;
        }
        if !shown.is_empty() && body.contains(shown.as_str()) {
            people.push((shown.as_str(), UserId::parse(user).map_err(failed)?));
        }
    }
    let plain = |text: &str| markup::escape(text).replace('\n', "<br>");
    let away = inline.put_away(&link_people(body, &people, markdown));
    let mut formatted = match markdown {
        true => FormattedBody::markdown(cover(&away)),
        // Only for what isn't text.
        false if people.is_empty() => None,
        false => Some(FormattedBody::html(away.clone())),
    };
    if inline.is_in(&away) {
        // Then it's HTML in any case.
        let html = match formatted {
            Some(formatted) => formatted.body,
            None => plain(&away),
        };
        formatted = Some(FormattedBody::html(inline.bring_back(&html)));
    }
    if people.is_empty() && !all {
        return Ok((formatted, None));
    }
    let people = people.into_iter().map(|(_, user)| user);
    let mut mentions = Mentions::with_user_ids(people);
    mentions.room = all;
    Ok((formatted, Some(mentions)))
}

/// Covers up what's between two pairs of bars, `||like this||`.
fn cover(body: &str) -> String {
    let parts: Vec<&str> = body.split("||").collect();
    // Bars mean something else in code, and one pair alone nothing.
    if parts.len() < 3 || body.contains('`') {
        return body.to_owned();
    }
    let mut out = String::new();
    for (i, part) in parts.iter().enumerate() {
        let closes = i + 1 < parts.len();
        if i % 2 == 1 && closes && !part.trim().is_empty() && !part.contains('\n') {
            out.push_str(&format!("<span data-mx-spoiler>{part}</span>"));
        } else {
            if i % 2 == 1 {
                out.push_str("||");
            }
            out.push_str(part);
            if i % 2 == 1 && closes {
                out.push_str("||");
            }
        }
    }
    out
}

/// Turns the parts that stand for people into links to them. The result is
/// Markdown, or if the text isn't and there are any, HTML.
fn link_people(body: &str, people: &[(&str, OwnedUserId)], markdown: bool) -> String {
    if !markdown && people.is_empty() {
        return body.to_owned();
    }
    let mut out = String::new();
    let mut rest = body;
    while let Some(c) = rest.chars().next() {
        // The longest that fits: "@Ann" is also how "@Anna" starts.
        let person = people
            .iter()
            .filter(|(shown, _)| rest.starts_with(shown))
            .max_by_key(|(shown, _)| shown.len());
        if let Some((shown, user)) = person
            && !markdown
        {
            let (uri, name) = (user.matrix_to_uri(), markup::escape(shown));
            out.push_str(&format!("<a href=\"{uri}\">{name}</a>"));
            rest = &rest[shown.len()..];
        } else if let Some((shown, user)) = person {
            out.push('[');
            for c in shown.chars() {
                if c.is_ascii_punctuation() {
                    out.push('\\');
                }
                out.push(c);
            }
            out.push_str(&format!("]({})", user.matrix_to_uri()));
            rest = &rest[shown.len()..];
        } else {
            match c {
                '\n' if !markdown => out.push_str("<br>"),
                c if !markdown => out.push_str(&markup::escape(c.encode_utf8(&mut [0; 4]))),
                c => out.push(c),
            }
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

/// The spaces the user is in that this room is in.
async fn holders(room: &Room) -> Vec<OwnedRoomId> {
    let mut holders = Vec::new();
    for space in room.client().joined_space_rooms() {
        let child = space
            .get_state_event_static_for_key::<SpaceChildEventContent, RoomId>(room.room_id())
            .await;
        let Ok(Some(child)) = child else { continue };
        if let Ok(SyncOrStrippedState::Sync(SyncStateEvent::Original(e))) = child.deserialize()
            && !e.content.via.is_empty()
        {
            holders.push(space.room_id().to_owned());
        }
    }
    holders
}

#[cfg(test)]
mod tests {
    use matrix_sdk::ruma::user_id;

    use super::{cover, link_people};

    #[test]
    fn bars_cover() {
        for (body, html) in [
            ("a || b", "a || b"),
            (
                "it was ||him||!",
                "it was <span data-mx-spoiler>him</span>!",
            ),
            (
                "||a|| ||b||",
                "<span data-mx-spoiler>a</span> <span data-mx-spoiler>b</span>",
            ),
            ("||a|| or || b", "<span data-mx-spoiler>a</span> or || b"),
            ("`a || b || c`", "`a || b || c`"),
        ] {
            assert_eq!(cover(body), html);
        }
    }

    #[test]
    fn people_become_links() {
        let people = [
            ("@Ann", user_id!("@ann:b.org").to_owned()),
            ("@Anna [x]", user_id!("@anna:b.org").to_owned()),
        ];
        assert_eq!(
            link_people("hi @Anna [x] and @Ann, *é*", &people, true),
            "hi [\\@Anna \\[x\\]](https://matrix.to/#/@anna:b.org) and \
             [\\@Ann](https://matrix.to/#/@ann:b.org), *é*"
        );
        assert_eq!(
            link_people("@Ann <*b*>\n", &people, false),
            "<a href=\"https://matrix.to/#/@ann:b.org\">@Ann</a> &lt;*b*&gt;<br>"
        );
    }
}

/// Under which it's kept what was reported in a room. Only here: the server
/// doesn't tell.
fn reported_key(room: &Room) -> Vec<u8> {
    format!("net.dunevent.Spoon.reported {}", room.room_id()).into_bytes()
}

async fn reported(room: &Room) -> anyhow::Result<BTreeSet<String>> {
    let client = room.client();
    let key = reported_key(room);
    let known = client.state_store().get_custom_value(&key).await?;
    Ok(known
        .and_then(|k| serde_json::from_slice(&k).ok())
        .unwrap_or_default())
}

async fn remember_reported(room: &Room, id: &EventId) -> anyhow::Result<()> {
    let mut all = reported(room).await?;
    all.insert(id.to_string());
    let client = room.client();
    let all = serde_json::to_vec(&all)?;
    client
        .state_store()
        .set_custom_value(&reported_key(room), all)
        .await?;
    Ok(())
}
