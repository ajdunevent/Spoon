//! The user's own part in a room's call, as far as Matrix goes: being in it,
//! knowing who else is, where their sound and pictures are, and the keys to
//! those. The rest is up to the window: a call goes on only while there is one.
//!
//! This is MatrixRTC as Element Call does it by default ("compatibility"):
//! each device in a call has a state event in the room, with the LiveKit
//! server it sends to. In encrypted rooms everyone makes a key of their own,
//! and hands it to the others' devices.
//!
//! In case Spoon goes away without a word, the server is asked to take the
//! user out of the call by itself after a while, and put off again and again.

use std::collections::{BTreeMap, HashMap};
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use base64::Engine;
use base64::prelude::{BASE64_STANDARD, BASE64_STANDARD_NO_PAD};
use futures_util::StreamExt;
use matrix_sdk::deserialized_responses::RawAnySyncOrStrippedState;
use matrix_sdk::ruma::api::client::account::request_openid_token;
use matrix_sdk::ruma::api::client::delayed_events::update_delayed_event::UpdateAction;
use matrix_sdk::ruma::events::room::member::MembershipState;
use matrix_sdk::ruma::events::{
    AnySyncTimelineEvent, StateEventType, TimelineEventType, ToDeviceEventType,
};
use matrix_sdk::ruma::serde::Raw;
use matrix_sdk::ruma::{
    EventId, MilliSecondsSinceUnixEpoch, OwnedDeviceId, OwnedEventId, OwnedUserId, ServerName,
    UserId,
};
use matrix_sdk::{Client, Room};
use matrix_sdk_base::crypto::CollectStrategy;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, MissedTickBehavior};
use zbus::message::Header;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::ObjectPath;

use crate::i18n::gettext;
use crate::problem::failed;
use crate::{access, ring, rules, update};

/// What a device in a call has in the room.
pub const MEMBER: &str = "org.matrix.msc3401.call.member";
/// What brings a key.
const KEYS: &str = "io.element.call.encryption_keys";
/// The one call that a room has.
const SLOT: &str = "m.call#ROOM";
/// Being in a call is taken for over after this long, unless said anew.
const EXPIRES: Duration = Duration::from_secs(4 * 60 * 60);
/// How long after the last sign of life the server takes the user out.
const LAPSE: Duration = Duration::from_secs(18);
const ALIVE: Duration = Duration::from_secs(5);
/// How long a new key is passed around before it's used.
const PASSING: Duration = Duration::from_secs(1);
/// Nobody needs a new key if someone comes this soon after the last one.
const FRESH: Duration = Duration::from_secs(10);
/// How long others are told of a call that starts.
const RINGING: Duration = Duration::from_secs(90);

/// A LiveKit server in a call: `name`, `url`, `token`, and whether it's the
/// user's own, to send to.
type Server = (String, String, String, bool);
/// Someone's device in a call: `user`, `device`, `name`, `avatar`, and what
/// LiveKit may call it.
type Person = (String, String, String, String, Vec<String>);
/// `identity` ("" for the user's own), `index`, `key`.
type Key = (String, u8, Vec<u8>);

/// Where a device's sound and pictures are.
#[derive(Clone, Debug, PartialEq)]
struct Place {
    /// The server itself, for homeservers that give out tokens.
    url: Option<String>,
    /// What gives out tokens for it otherwise.
    service: Option<String>,
    /// As it was said, to say it again.
    said: Value,
}

impl Place {
    fn read(said: &Value) -> Option<Self> {
        let kind = said.get("type")?.as_str()?;
        if kind != "livekit" && kind != "m.livekit" {
            return None;
        }
        let text = |key: &str| said.get(key).and_then(Value::as_str).map(str::to_owned);
        let (url, service) = (text("url"), text("livekit_service_url"));
        (url.is_some() || service.is_some()).then(|| Self {
            url,
            service,
            said: said.clone(),
        })
    }

    /// Tells it from others.
    fn name(&self) -> String {
        let either = self.service.as_ref().or(self.url.as_ref());
        either.map_or_else(String::new, |s| s.trim_end_matches('/').to_owned())
    }
}

/// Another device in the call.
#[derive(Clone, Debug, PartialEq)]
pub struct Member {
    pub user: OwnedUserId,
    pub device: String,
    /// What it calls itself, for its keys.
    id: String,
    pub since: u64,
    place: Option<Place>,
    pub video: bool,
}

impl Member {
    /// What it may be called on a LiveKit server: older ones by who it is,
    /// newer ones by a number that says nothing to outsiders.
    fn identities(user: &UserId, device: &str, id: &str) -> Vec<String> {
        let hashed = Sha256::digest(json!([user, id]).to_string());
        vec![
            format!("{user}:{device}"),
            BASE64_STANDARD_NO_PAD.encode(hashed),
        ]
    }
}

fn now() -> u64 {
    MilliSecondsSinceUnixEpoch::now().get().into()
}

/// One of a room's call events, if it says that someone is in the call.
fn read_member(event: &Value) -> Option<Member> {
    let content = event.get("content")?;
    let text = |key: &str| content.get(key).and_then(Value::as_str);
    // Calls of other kinds, or among some of the room only.
    if text("application")? != "m.call"
        || text("call_id")? != ""
        || text("scope").is_some_and(|s| s != "m.room")
    {
        return None;
    }
    let user = UserId::parse(event.get("sender")?.as_str()?).ok()?;
    let device = text("device_id")?.to_owned();
    let number = |of: &Value, key: &str| of.get(key).and_then(Value::as_u64);
    let sent = number(event, "origin_server_ts").unwrap_or(0);
    let since = number(content, "created_ts").unwrap_or(sent);
    let expires = number(content, "expires").unwrap_or(EXPIRES.as_millis() as u64);
    if since.saturating_add(expires) < now() {
        return None;
    }
    let id = text("membershipID").map(str::to_owned);
    let places = content.get("foci_preferred").and_then(Value::as_array);
    Some(Member {
        id: id.unwrap_or_else(|| format!("{user}:{device}")),
        since,
        place: places.and_then(|p| p.iter().find_map(Place::read)),
        video: text("m.call.intent") != Some("audio"),
        user,
        device,
    })
}

/// Who is in the room's call, first come first.
pub async fn members(room: &Room) -> Vec<Member> {
    let kind = StateEventType::from(MEMBER);
    let events = room.get_state_events(kind).await.unwrap_or_default();
    let mut members: Vec<Member> = events
        .iter()
        .filter_map(|event| match event {
            RawAnySyncOrStrippedState::Sync(raw) => {
                let event = raw.deserialize_as_unchecked::<Value>().ok()?;
                read_member(&event)
            }
            RawAnySyncOrStrippedState::Stripped(_) => None,
        })
        .collect();
    members.sort_by_key(|m| m.since);
    let mut here = Vec::new();
    for member in members {
        // Whoever leaves the room is out of its call, said or not.
        let profile = room.get_member_no_sync(&member.user).await;
        let left = profile
            .ok()
            .flatten()
            .is_some_and(|p| *p.membership() != MembershipState::Join);
        if !left {
            here.push(member);
        }
    }
    here
}

/// For a new room: that everyone in it may take part in calls, which by
/// default only those in charge can. The rest is as usual; it has to be said
/// because this takes the place of all of it.
pub fn everyone_may<T>() -> serde_json::Result<Raw<T>> {
    let levels = json!({
        "events": {
            "m.room.name": 50,
            "m.room.avatar": 50,
            "m.room.canonical_alias": 50,
            "m.room.power_levels": 100,
            "m.room.history_visibility": 100,
            "m.room.server_acl": 100,
            "m.room.encryption": 100,
            "m.room.tombstone": 100,
            MEMBER: 0,
        },
    });
    Raw::from_json_string(levels.to_string())
}

/// Whether everyone in a room may take part in calls.
pub async fn is_for_everyone(room: &Room) -> bool {
    let Ok(levels) = room.power_levels().await else {
        return false;
    };
    let needed = levels.events.get(&TimelineEventType::from(MEMBER));
    *needed.unwrap_or(&levels.state_default) <= levels.users_default
}

/// The servers that the user's homeserver offers to send to.
async fn places(client: &Client) -> Vec<Place> {
    let found = client.discover_rtc_transports().await;
    let mut found = found.ok().flatten().unwrap_or_default();
    if found.is_empty() {
        // Homeservers that can be asked may still not know, and only say so
        // where all did before. (It's marked for going away along with that.)
        #[allow(deprecated)]
        let said = client.well_known_rtc_transports().await;
        found = said.unwrap_or_default();
    }
    let read = found.iter().filter_map(|t| {
        let mut said = Value::Object(t.data().into_owned());
        said["type"] = t.transport_type().into();
        Place::read(&said)
    });
    read.collect()
}

/// The user's part in a call. It leaves when this goes away.
pub struct Call {
    pub path: ObjectPath<'static>,
    leave: mpsc::Sender<oneshot::Sender<()>>,
}

impl Call {
    pub async fn leave(&self) {
        let (done, wait) = oneshot::channel();
        if self.leave.send(done).await.is_ok() {
            // It has to go on even without the network.
            let _ = tokio::time::timeout(Duration::from_secs(5), wait).await;
        }
    }
}

/// What the window is told.
#[derive(Default)]
struct State {
    servers: Vec<Server>,
    people: Vec<Person>,
    keys: Vec<Key>,
}

pub struct CallInterface {
    state: Arc<Mutex<State>>,
    leave: mpsc::Sender<oneshot::Sender<()>>,
}

#[zbus::interface(name = "net.dunevent.Spoon.Call")]
impl CallInterface {
    async fn get_servers(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<Vec<Server>> {
        access::check(&header)?;
        Ok(self.state.lock().unwrap().servers.clone())
    }

    async fn get_people(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<Vec<Person>> {
        access::check(&header)?;
        Ok(self.state.lock().unwrap().people.clone())
    }

    async fn get_keys(&self, #[zbus(header)] header: Header<'_>) -> zbus::fdo::Result<Vec<Key>> {
        access::check(&header)?;
        Ok(self.state.lock().unwrap().keys.clone())
    }

    async fn leave(&self, #[zbus(header)] header: Header<'_>) -> zbus::fdo::Result<()> {
        access::check(&header)?;
        let (done, _) = oneshot::channel();
        let _ = self.leave.send(done).await;
        Ok(())
    }

    #[zbus(signal)]
    async fn servers_changed(emitter: &SignalEmitter<'_>, servers: Vec<Server>)
    -> zbus::Result<()>;

    #[zbus(signal)]
    async fn people_changed(emitter: &SignalEmitter<'_>, people: Vec<Person>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_key(
        emitter: &SignalEmitter<'_>,
        identity: &str,
        index: u8,
        key: Vec<u8>,
    ) -> zbus::Result<()>;

    /// Someone that it rang for doesn't want to answer, by name.
    #[zbus(signal)]
    async fn declined(emitter: &SignalEmitter<'_>, who: &str) -> zbus::Result<()>;

    /// The user is no longer in the call. It's off the bus after this.
    #[zbus(signal)]
    async fn ended(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

/// Joins the room's call, or starts one.
pub async fn join(
    bus: &zbus::Connection,
    client: &Client,
    room: Room,
    path: ObjectPath<'static>,
    video: bool,
) -> anyhow::Result<Call> {
    let me = client.user_id().context("not signed in")?.to_owned();
    if let Ok(levels) = room.power_levels().await
        && !levels.user_can_send_state(&me, StateEventType::from(MEMBER))
    {
        bail!(gettext(
            "Only those in charge of this room can make calls in it"
        ));
    }
    // Who is called has to be able to answer: not every app sees to that.
    if room.is_direct().await.unwrap_or(false)
        && !is_for_everyone(&room).await
        && let Err(e) = rules::set(&room, "calls", 0).await
    {
        tracing::info!("the other one may not be able to answer: {e:#}");
    }
    let device = client.device_id().context("not signed in")?.to_owned();
    let encrypted = room.latest_encryption_state().await?.is_encrypted();
    let others = {
        let mut members = members(&room).await;
        members.retain(|m| m.user != me || m.device != device.as_str());
        members
    };
    let mut place = places(client).await.into_iter().next();
    if place.is_none() {
        // Someone else's will do as well.
        place = others.iter().find_map(|m| m.place.clone());
    }
    let Some(place) = place else {
        bail!(gettext("Your server doesn’t support calls"));
    };

    let mut part = Part {
        client: client.clone(),
        video,
        encrypted,
        place,
        since: None,
        delayed: None,
        tokens: HashMap::new(),
        members: Vec::new(),
        own: None,
        state: Arc::default(),
        said: None,
        emitter: SignalEmitter::new(bus, path.clone())?.into_owned(),
        me,
        device,
        room,
    };
    // Listening before anyone can know.
    let keys = client.subscribe_to_custom_to_device_messages(vec![ToDeviceEventType::from(KEYS)]);
    let keys = keys.filter_map(|message| async move {
        // Unencrypted, it's not to be trusted.
        let info = message.encryption_info?;
        let event = message.raw.deserialize_as_unchecked::<Value>().ok()?;
        Some((info.sender, info.sender_device, event))
    });
    let (tx, declines) = mpsc::unbounded_channel();
    let handler = part
        .room
        .add_event_handler(move |raw: Raw<AnySyncTimelineEvent>| {
            if let Ok(event) = raw.deserialize_as_unchecked::<Value>()
                && let Some((who, about)) = ring::read_decline(&event)
            {
                let _ = tx.send((who, about));
            }
            std::future::ready(())
        });
    let handler = client.event_handler_drop_guard(handler);
    // Without a place to send to there's no point in being there.
    part.token(&part.place.clone(), None).await?;
    if encrypted {
        part.make_key(0);
    }
    part.look(others).await;
    let event = part.say(EXPIRES).await?;
    part.since = Some(now());
    part.delay().await;
    if part.members.is_empty() {
        part.announce(event).await;
    }

    let (leave, asked) = mpsc::channel(4);
    let interface = CallInterface {
        state: part.state.clone(),
        leave: leave.clone(),
    };
    bus.object_server().at(&path, interface).await?;
    let (bus, path2) = (bus.clone(), path.clone());
    tokio::spawn(async move {
        // A restart would end the call.
        let _working = update::working();
        let _handler = handler;
        let emitter = part.emitter.clone();
        let done = part.stay(asked, keys, declines).await;
        let _ = CallInterface::ended(&emitter).await;
        let _ = bus.object_server().remove::<CallInterface, _>(&path2).await;
        if let Some(done) = done {
            let _ = done.send(());
        }
    });
    Ok(Call { path, leave })
}

/// Something for this device alone: who sent it, from which device, and it.
type Message = (OwnedUserId, Option<OwnedDeviceId>, Value);

/// The user's own key.
struct Own {
    index: u8,
    key: [u8; 32],
    made: Instant,
    /// Who has it: user, device, and since when they're in the call.
    with: Vec<(OwnedUserId, String, u64)>,
    /// When it's to be used, if it isn't yet.
    from: Option<Instant>,
}

struct Part {
    client: Client,
    room: Room,
    me: OwnedUserId,
    device: OwnedDeviceId,
    video: bool,
    encrypted: bool,
    place: Place,
    since: Option<u64>,
    /// What takes the user out if nothing else does.
    delayed: Option<String>,
    tokens: HashMap<String, (String, String)>,
    /// The others.
    members: Vec<Member>,
    own: Option<Own>,
    state: Arc<Mutex<State>>,
    emitter: SignalEmitter<'static>,
    /// What told the others of the call.
    said: Option<OwnedEventId>,
}

impl Part {
    fn state_key(&self) -> String {
        format!("_{}_{}_m.call", self.me, self.device)
    }

    fn id(&self) -> String {
        format!("{}:{}", self.me, self.device)
    }

    /// Says in the room that the user is in the call. Returns the event's ID.
    async fn say(&self, expires: Duration) -> anyhow::Result<String> {
        let mut place = self.place.said.clone();
        // What all understand.
        place["type"] = "livekit".into();
        if self.place.service.is_some() {
            place["livekit_alias"] = self.room.room_id().as_str().into();
        }
        let mut content = json!({
            "application": "m.call",
            "call_id": "",
            "scope": "m.room",
            "device_id": self.device,
            "membershipID": self.id(),
            "expires": expires.as_millis() as u64,
            "m.call.intent": if self.video { "video" } else { "audio" },
            "focus_active": { "type": "livekit", "focus_selection": "multi_sfu" },
            "foci_preferred": [place],
        });
        if let Some(since) = self.since {
            content["created_ts"] = since.into();
        }
        let sent = self
            .room
            .send_state_event_raw(MEMBER, &self.state_key(), content)
            .await?;
        Ok(sent.event_id.to_string())
    }

    /// Has the server take the user out in a while. Not all of them can.
    async fn delay(&mut self) {
        let key = self.state_key();
        let asked = self
            .room
            .send_state_event_raw(MEMBER, &key, json!({}))
            .into_delayed(LAPSE);
        match asked.await {
            Ok(answer) => self.delayed = Some(answer.delay_id),
            Err(e) => {
                self.delayed = None;
                tracing::info!("the server won't leave a call by itself: {e}");
            }
        }
    }

    async fn alive(&mut self) {
        let Some(id) = self.delayed.clone() else {
            return;
        };
        let kept = self
            .client
            .update_delayed_event(id, UpdateAction::Restart, None)
            .await;
        if let Err(e) = kept {
            let gone = e
                .as_client_api_error()
                .is_some_and(|e| e.status_code.as_u16() == 404);
            tracing::info!("a call goes on without a word: {e}");
            if gone {
                // It has been done: the server lost sight of us.
                if let Err(e) = self.say(EXPIRES).await {
                    tracing::warn!("can't get back into a call: {e:#}");
                }
                self.delay().await;
            }
        }
    }

    async fn gone(&mut self) {
        if let Some(id) = self.delayed.take() {
            let sent = self
                .client
                .update_delayed_event(id, UpdateAction::Send, None)
                .await;
            if sent.is_ok() {
                return;
            }
        }
        let left = self
            .room
            .send_state_event_raw(MEMBER, &self.state_key(), json!({}))
            .await;
        if let Err(e) = left {
            tracing::warn!("can't leave a call: {e}");
        }
    }

    /// Lets everyone else know that there's a call.
    async fn announce(&mut self, event: String) {
        let direct = self.room.is_direct().await.unwrap_or(false);
        let kind = if direct { "ring" } else { "notification" };
        let content = json!({
            "sender_ts": now(),
            "lifetime": RINGING.as_millis() as u64,
            "notification_type": kind,
            "m.mentions": { "user_ids": [], "room": true },
            "m.relates_to": { "rel_type": "m.reference", "event_id": event },
            "m.call.intent": if self.video { "video" } else { "audio" },
        });
        // By the name that others know: the SDK has only what it's meant to be.
        match self.room.send_raw(ring::STARTED[0], content).await {
            Ok(sent) => self.said = Some(sent.response.event_id),
            Err(e) => tracing::warn!("can't tell the others of a call: {e}"),
        }
    }

    /// Gets a token for a server. `of`: the homeserver whose it is, if it
    /// isn't the user's.
    async fn token(&mut self, place: &Place, of: Option<&ServerName>) -> anyhow::Result<()> {
        let name = place.name();
        if self.tokens.contains_key(&name) {
            return Ok(());
        }
        let mut found = None;
        if let Some(url) = &place.url {
            let answer = self
                .client
                .rtc_livekit_get_token(
                    url.clone(),
                    self.room.room_id().to_owned(),
                    SLOT.to_owned(),
                    self.id(),
                    of.map(ToOwned::to_owned),
                )
                .await;
            match answer {
                Ok(answer) => found = Some((url.clone(), answer.jwt)),
                Err(e) if place.service.is_none() => return Err(e.into()),
                Err(e) => tracing::info!("no token for a call from the homeserver: {e}"),
            }
        }
        if found.is_none()
            && let Some(service) = &place.service
        {
            found = Some(self.ask_service(service).await?);
        }
        let found = found.context("no way to a call's server")?;
        self.tokens.insert(name, found);
        Ok(())
    }

    /// Has a server's own service give a token, to whom the homeserver vouches
    /// for.
    async fn ask_service(&self, service: &str) -> anyhow::Result<(String, String)> {
        let request = request_openid_token::v3::Request::new(self.me.clone());
        let vouched = self.client.send(request).await?;
        let body = json!({
            "room": self.room.room_id(),
            "device_id": self.device,
            "openid_token": {
                "access_token": vouched.access_token,
                "token_type": "Bearer",
                "matrix_server_name": vouched.matrix_server_name,
                "expires_in": vouched.expires_in.as_secs(),
            },
        });
        let answer = self
            .client
            .http_client()
            .raw()
            .post(format!("{}/sfu/get", service.trim_end_matches('/')))
            .header("Content-Type", "application/json")
            .body(body.to_string())
            .timeout(Duration::from_secs(20))
            .send()
            .await?;
        let status = answer.status();
        let text = answer.text().await?;
        if !status.is_success() {
            tracing::warn!("a call's server refused: {status} {text}");
            bail!(gettext("The server for calls refused"));
        }
        let answer: Value = serde_json::from_str(&text)?;
        let part = |key: &str| answer.get(key).and_then(Value::as_str).map(str::to_owned);
        Ok((
            part("url").context("the call's server has no address")?,
            part("jwt").context("the call's server gave no token")?,
        ))
    }

    /// Takes in who else is there now.
    async fn look(&mut self, members: Vec<Member>) {
        let before = std::mem::replace(&mut self.members, members);
        let ours = self.place.name();
        // Everyone's server, and the user's own first.
        let mut wanted = vec![(self.place.clone(), None)];
        for member in &self.members {
            if let Some(place) = &member.place
                && !wanted.iter().any(|(p, _)| p.name() == place.name())
            {
                wanted.push((place.clone(), Some(member.user.server_name().to_owned())));
            }
        }
        let mut servers = Vec::new();
        for (place, of) in wanted {
            let name = place.name();
            if let Err(e) = self.token(&place, of.as_deref()).await {
                tracing::warn!(name, "can't hear those on this server: {e:#}");
                continue;
            }
            let (url, token) = self.tokens[&name].clone();
            let own = name == ours;
            servers.push((name, url, token, own));
        }
        self.tokens
            .retain(|name, _| servers.iter().any(|(n, ..)| n == name));
        let changed = {
            let mut state = self.state.lock().unwrap();
            let changed = state.servers != servers;
            state.servers.clone_from(&servers);
            changed
        };
        if changed {
            let _ = CallInterface::servers_changed(&self.emitter, servers).await;
        }

        if before != self.members {
            let mut people = Vec::new();
            for member in &self.members {
                let profile = self.room.get_member_no_sync(&member.user).await;
                let profile = profile.ok().flatten();
                let name = profile.as_ref().map(|p| p.name().to_owned());
                let avatar = profile
                    .as_ref()
                    .and_then(|p| p.avatar_url())
                    .map(ToString::to_string);
                people.push((
                    member.user.to_string(),
                    member.device.clone(),
                    name.unwrap_or_else(|| member.user.localpart().to_owned()),
                    avatar.unwrap_or_default(),
                    Member::identities(&member.user, &member.device, &member.id),
                ));
            }
            self.state.lock().unwrap().people.clone_from(&people);
            let _ = CallInterface::people_changed(&self.emitter, people).await;
        }
        if self.encrypted {
            self.share().await;
        }
    }

    fn make_key(&mut self, index: u8) {
        let mut key = [0; 32];
        getrandom::fill(&mut key).expect("the system has random numbers");
        self.own = Some(Own {
            index,
            key,
            made: Instant::now(),
            with: Vec::new(),
            from: None,
        });
        if index == 0 && self.since.is_none() {
            // Nobody could have the first one yet.
            let key = (String::new(), index, key.to_vec());
            self.state.lock().unwrap().keys.push(key);
        }
    }

    /// Sees to it that those who are in the call have the user's key, and
    /// those who have left don't.
    async fn share(&mut self) {
        let here: Vec<_> = self
            .members
            .iter()
            .map(|m| (m.user.clone(), m.device.clone(), m.since))
            .collect();
        let Some(own) = &self.own else { return };
        let left = own.with.iter().any(|w| !here.contains(w));
        let came = here.iter().any(|h| !own.with.contains(h));
        if !left && !came {
            return;
        }
        // What was said before isn't for those who come later, either.
        if left || (own.made.elapsed() > FRESH && !own.with.is_empty()) {
            let next = own.index.wrapping_add(1);
            self.make_key(next);
            if let Some(own) = &mut self.own {
                own.from = Some(Instant::now() + PASSING);
            }
        }
        let Some(own) = &self.own else { return };
        let missing: Vec<_> = here.into_iter().filter(|h| !own.with.contains(h)).collect();
        let key = json!({ "index": own.index, "key": BASE64_STANDARD.encode(own.key) });
        let content = json!({
            "room_id": self.room.room_id(),
            "member_id": self.id(),
            "media_key": key,
            // The same for older ones.
            "keys": key,
            "member": { "id": self.id(), "claimed_device_id": self.device },
            "session": { "application": "m.call", "call_id": "", "scope": "m.room" },
            "sent_ts": now(),
        });
        let have = self.send(&content, missing).await;
        if let Some(own) = &mut self.own {
            own.with.extend(have);
        }
    }

    /// Sends something to devices, encrypted. Returns those that got it.
    async fn send(
        &self,
        content: &Value,
        to: Vec<(OwnedUserId, String, u64)>,
    ) -> Vec<(OwnedUserId, String, u64)> {
        let encryption = self.client.encryption();
        let mut devices = Vec::new();
        let mut have = Vec::new();
        for target in to {
            let id: OwnedDeviceId = target.1.as_str().into();
            let mut device = encryption.get_device(&target.0, &id).await.ok().flatten();
            if device.is_none() {
                // New since the user's devices were last asked for.
                let _ = encryption.request_user_identity(&target.0).await;
                device = encryption.get_device(&target.0, &id).await.ok().flatten();
            }
            match device {
                Some(device) => {
                    devices.push(device);
                    have.push(target);
                }
                None => tracing::warn!(user = %target.0, "no such device to send a key to"),
            }
        }
        if devices.is_empty() {
            return Vec::new();
        }
        let raw = match Raw::from_json_string(content.to_string()) {
            Ok(raw) => raw,
            Err(_) => return Vec::new(),
        };
        let sent = encryption
            .encrypt_and_send_raw_to_device(
                devices.iter().collect(),
                KEYS,
                raw,
                CollectStrategy::default(),
            )
            .await;
        match sent {
            Ok(failed) => {
                for (user, device) in failed {
                    tracing::warn!(%user, "a key for a call didn't arrive");
                    have.retain(|h| h.0 != user || h.1 != device.as_str());
                }
                have
            }
            Err(e) => {
                tracing::warn!("can't share the key for a call: {e}");
                Vec::new()
            }
        }
    }

    /// Someone's key.
    async fn received(&self, message: Message) {
        let (sender, from, event) = message;
        let Some(keys) = read_keys(&event["content"], self.room.room_id().as_str()) else {
            return;
        };
        let (device, id, index, key) = keys;
        if from.is_some_and(|d| d.as_str() != device) {
            tracing::warn!(user = %sender, "a key for another device");
            return;
        }
        let id = id.unwrap_or_else(|| format!("{sender}:{device}"));
        for identity in Member::identities(&sender, &device, &id) {
            let new = (identity.clone(), index, key.clone());
            {
                let mut state = self.state.lock().unwrap();
                state.keys.retain(|k| k.0 != identity || k.1 != index);
                state.keys.push(new);
            }
            let _ = CallInterface::new_key(&self.emitter, &identity, index, key.clone()).await;
        }
    }

    /// Begins to use the key that everyone has by now.
    async fn use_key(&mut self) {
        let Some(own) = &mut self.own else { return };
        own.from = None;
        let (index, key) = (own.index, own.key.to_vec());
        {
            let mut state = self.state.lock().unwrap();
            state.keys.retain(|k| !k.0.is_empty());
            state.keys.push((String::new(), index, key.clone()));
        }
        let _ = CallInterface::new_key(&self.emitter, "", index, key).await;
    }

    /// Goes on until the user leaves.
    async fn stay(
        mut self,
        mut asked: mpsc::Receiver<oneshot::Sender<()>>,
        keys: impl futures_util::Stream<Item = Message>,
        mut declines: mpsc::UnboundedReceiver<(OwnedUserId, OwnedEventId)>,
    ) -> Option<oneshot::Sender<()>> {
        let mut keys = pin!(keys);
        let mut changes = self.room.subscribe_info();
        let mut alive = tokio::time::interval(ALIVE);
        alive.set_missed_tick_behavior(MissedTickBehavior::Delay);
        // Those who vanished without a word are out once their time is up,
        // which no event tells of.
        let mut again = tokio::time::interval(Duration::from_secs(60));
        again.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut spoken = Instant::now();
        let mut tries = 0;
        let mut share_at = None;
        let done = loop {
            let from = self.own.as_ref().and_then(|o| o.from);
            let use_key = async {
                match from {
                    Some(from) => tokio::time::sleep_until(from).await,
                    None => std::future::pending().await,
                }
            };
            // Someone hasn't got the user's key: they hear nothing until then.
            if !self.unshared(&self.members) {
                tries = 0;
                share_at = None;
            } else if share_at.is_none() {
                share_at = Some(Instant::now() + retry(tries));
            }
            let share_again = async {
                match share_at {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                done = asked.recv() => break done,
                () = share_again => {
                    tries += 1;
                    share_at = None;
                    self.share().await;
                }
                Some(message) = keys.next() => self.received(message).await,
                Some((who, about)) = declines.recv() => self.declined(&who, &about).await,
                Some(_) = changes.next() => self.see().await,
                () = use_key => self.use_key().await,
                _ = alive.tick() => self.alive().await,
                _ = again.tick() => {
                    self.see().await;
                    if spoken.elapsed() > EXPIRES / 2 {
                        spoken = Instant::now();
                        let since = self.since.unwrap_or_else(now);
                        let been = Duration::from_millis(now().saturating_sub(since));
                        if let Err(e) = self.say(been + EXPIRES).await {
                            tracing::warn!("can't stay in a call: {e:#}");
                        }
                    }
                }
            }
        };
        self.gone().await;
        done
    }

    async fn declined(&self, who: &UserId, about: &EventId) {
        if who == self.me || self.said.as_deref() != Some(about) {
            return;
        }
        let member = self.room.get_member_no_sync(who).await.ok().flatten();
        let name = member.map_or_else(|| who.localpart().to_owned(), |m| m.name().to_owned());
        let _ = CallInterface::declined(&self.emitter, &name).await;
    }

    async fn see(&mut self) {
        let mut members = members(&self.room).await;
        members.retain(|m| m.user != self.me || m.device != self.device.as_str());
        if members != self.members || self.unshared(&members) {
            self.look(members).await;
        }
    }

    /// Whether any of them still needs the user's key.
    fn unshared(&self, members: &[Member]) -> bool {
        let own = self.own.as_ref().filter(|_| self.encrypted);
        own.is_some_and(|o| o.with.len() != members.len())
    }
}

/// How long to wait before trying again to share a key.
fn retry(tries: u32) -> Duration {
    Duration::from_secs(1 << tries.min(4))
}

/// Which device a key is from, what it calls itself, the key's number, and
/// the key.
fn read_keys(content: &Value, room: &str) -> Option<(String, Option<String>, u8, Vec<u8>)> {
    if content.get("room_id")?.as_str()? != room {
        return None;
    }
    let read = |key: &Value| {
        let index = u8::try_from(key.get("index")?.as_u64()?).ok()?;
        let key = key.get("key")?.as_str()?.trim_end_matches('=');
        Some((index, BASE64_STANDARD_NO_PAD.decode(key).ok()?))
    };
    let (index, key) = content
        .get("media_key")
        .and_then(read)
        .or_else(|| read(content.get("keys")?))?;
    let member = content.get("member")?;
    let id = content.get("member_id").or_else(|| member.get("id"));
    Some((
        member.get("claimed_device_id")?.as_str()?.to_owned(),
        id.and_then(Value::as_str).map(str::to_owned),
        index,
        key,
    ))
}

/// The calls that this account is in, by room.
pub type Calls = Arc<tokio::sync::Mutex<BTreeMap<String, Call>>>;

/// Leaves them all: the window is gone.
pub async fn leave_all(calls: &Calls) {
    let calls = std::mem::take(&mut *calls.lock().await);
    futures_util::future::join_all(calls.values().map(Call::leave)).await;
}

/// For the caller of a method.
pub fn problem(e: anyhow::Error) -> zbus::fdo::Error {
    failed(format!("{e:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn who_is_in_it() {
        let event = |content: Value| {
            json!({
                "type": MEMBER,
                "sender": "@ann:example.org",
                "origin_server_ts": now() - 1000,
                "state_key": "_@ann:example.org_PHONE_m.call",
                "content": content,
            })
        };
        let content = json!({
            "application": "m.call",
            "call_id": "",
            "scope": "m.room",
            "device_id": "PHONE",
            "expires": 14_400_000,
            "focus_active": { "type": "livekit", "focus_selection": "multi_sfu" },
            "foci_preferred": [
                { "type": "something.else" },
                { "type": "livekit", "livekit_service_url": "https://sfu.example.org/" },
            ],
            "m.call.intent": "audio",
        });
        let member = read_member(&event(content.clone())).unwrap();
        assert_eq!(member.id, "@ann:example.org:PHONE");
        assert_eq!(member.place.unwrap().name(), "https://sfu.example.org");
        assert!(!member.video);

        assert_eq!(read_member(&event(json!({}))), None);
        for (key, value) in [
            ("call_id", json!("breakout")),
            ("application", json!("game")),
            ("expires", json!(500)),
        ] {
            let mut other = content.clone();
            other[key] = value;
            assert_eq!(read_member(&event(other)), None, "{key}");
        }
    }

    #[test]
    fn keys() {
        let key = json!({ "index": 3, "key": "AQID" });
        let mut content = json!({
            "room_id": "!a:b",
            "keys": key,
            "member": { "claimed_device_id": "PHONE", "id": "x" },
        });
        let read = ("PHONE".to_owned(), Some("x".to_owned()), 3, vec![1, 2, 3]);
        assert_eq!(read_keys(&content, "!a:b"), Some(read));
        assert_eq!(read_keys(&content, "!c:d"), None);
        content["media_key"] = json!({ "index": 4, "key": "BAU=" });
        assert_eq!(read_keys(&content, "!a:b").unwrap().3, [4, 5]);
    }

    const HASHED: &str = "kdoL6DH/v+ENAbyuE5tNzRKz8egmS4Q0yuQTwxOoj60";

    /// As matrix-js-sdk reckons it.
    #[test]
    fn hidden_identity() {
        let user = <&UserId>::try_from("@alice:example.org").unwrap();
        let known = Member::identities(user, "D", "@alice:example.org:D");
        assert_eq!(known[0], "@alice:example.org:D");
        assert_eq!(known[1], HASHED);
    }
}
