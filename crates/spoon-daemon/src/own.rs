//! The user's own emoji and stickers. As the Matrix standard has it they're a
//! pack in a room or space: one that has the user's ID as its key, so that no
//! one else can change it, and that is at hand everywhere. That also tells
//! where it is, on every device.
//!
//! Some apps look for them in the account instead, which isn't in the
//! standard. They can be in both places, which are kept the same.

use std::collections::BTreeMap;
use std::time::Duration;

use matrix_sdk::ruma::api::client::room::Visibility;
use matrix_sdk::ruma::api::client::room::create_room::v3::{
    CreationContent, Request as CreateRoomRequest, RoomPreset,
};
use matrix_sdk::ruma::events::room::ImageInfo;
use matrix_sdk::ruma::events::room::image_pack::ImagePackImage;
use matrix_sdk::ruma::events::{
    AnyGlobalAccountDataEvent, AnyGlobalAccountDataEventContent, AnySyncStateEvent,
    GlobalAccountDataEventType, StateEventType,
};
use matrix_sdk::ruma::room::RoomType;
use matrix_sdk::ruma::serde::Raw;
use matrix_sdk::ruma::{OwnedRoomId, RoomId, UInt};
use matrix_sdk::{Client, Room, RoomState};
use serde_json::{Value, json};
use spoon_dbus::Pack;
use tokio::sync::{Mutex, mpsc};
use zbus::zvariant::ObjectPath;

use crate::i18n::{fill, gettext};
use crate::packs::is_code;
use crate::rooms::{Rooms, RoomsSignals};
use crate::{media, photo, rules};

const PLACES: &str = "m.image_pack.rooms";
const PERSONAL: &str = "im.ponies.user_emotes";
pub const KIND: StateEventType = StateEventType::RoomImagePack;
/// Under which it's kept what both places last had.
const LAST: &[u8] = b"net.dunevent.Spoon.emoji";
/// One change at a time.
pub static CHANGING: Mutex<()> = Mutex::const_new(());

/// Pictures by name, with whatever their pack says about them.
type Images = BTreeMap<String, Value>;

#[derive(Default)]
pub struct Own {
    user: String,
    place: Option<(Room, Value)>,
    account: Option<Value>,
}

pub fn images(pack: &Value) -> Images {
    let Some(all) = pack["images"].as_object() else {
        return Images::new();
    };
    let real = all.iter().filter(|(code, image)| {
        is_code(code)
            && image["url"]
                .as_str()
                .is_some_and(|u| u.starts_with("mxc://"))
    });
    real.map(|(c, i)| (c.clone(), i.clone())).collect()
}

/// Puts them into a pack, but leaves those alone that aren't understood.
pub fn put_images(pack: &mut Value, wanted: &Images) {
    let known = images(pack);
    if !pack["images"].is_object() {
        pack["images"] = json!({});
    }
    if let Some(all) = pack["images"].as_object_mut() {
        all.retain(|code, _| !known.contains_key(code));
        all.extend(wanted.iter().map(|(c, i)| (c.clone(), i.clone())));
    }
}

fn uri(image: &Value) -> &str {
    image["url"].as_str().unwrap_or_default()
}

/// The name, or if it's taken, the first of name2, name3 and so on that isn't.
pub fn free(all: &Images, code: &str) -> String {
    if !all.contains_key(code) {
        return code.to_owned();
    }
    // It mustn't get too long, either.
    let short = &code[..code.len().min(90)];
    let mut names = (2..).map(|n| format!("{short}{n}"));
    names.find(|n| !all.contains_key(n)).unwrap_or_default()
}

/// What both places should have. `last`: the URIs that both had when they were
/// last the same, which tells what was added since from what was removed.
fn merge(last: &BTreeMap<String, String>, one: Images, mut other: Images) -> Images {
    let mut out = Images::new();
    let mut extra = Vec::new();
    for (code, image) in one {
        let before = last.get(&code).map(String::as_str);
        match other.remove(&code) {
            Some(theirs) if uri(&theirs) == uri(&image) => {
                out.insert(code, image);
            }
            // Another one took its place there.
            Some(theirs) if before == Some(uri(&image)) => {
                out.insert(code, theirs);
            }
            Some(theirs) => {
                if before != Some(uri(&theirs)) {
                    extra.push((code.clone(), theirs));
                }
                out.insert(code, image);
            }
            // Removed there.
            None if before == Some(uri(&image)) => {}
            None => {
                out.insert(code, image);
            }
        }
    }
    let new = other
        .into_iter()
        .filter(|(code, image)| last.get(code).map(String::as_str) != Some(uri(image)));
    // Those with a name to themselves first.
    for (code, image) in new.collect::<Vec<_>>().into_iter().chain(extra) {
        let code = free(&out, &code);
        out.insert(code, image);
    }
    out
}

/// Something in the account's data, as the server has it or as it's known here.
async fn account_data(client: &Client, kind: &str, fresh: bool) -> anyhow::Result<Value> {
    let kind = GlobalAccountDataEventType::from(kind);
    let account = client.account();
    let found: Option<Raw<AnyGlobalAccountDataEventContent>> = if fresh {
        account.fetch_account_data(kind).await?
    } else {
        account.account_data_raw(kind).await?
    };
    Ok(match found {
        Some(raw) => raw.deserialize_as_unchecked()?,
        None => json!({}),
    })
}

async fn write_account(client: &Client, pack: &Value) -> anyhow::Result<()> {
    let raw = Raw::new(pack)?.cast_unchecked();
    let account = client.account();
    account.set_account_data_raw(PERSONAL.into(), raw).await?;
    Ok(())
}

impl Own {
    /// `fresh`: as the server has it now, which can be newer.
    pub async fn load(client: &Client, fresh: bool) -> anyhow::Result<Self> {
        let user = client.user_id().map(ToString::to_string);
        let user = user.unwrap_or_default();
        let places = account_data(client, PLACES, fresh).await?;
        let mut own = Self {
            user,
            ..Default::default()
        };
        for (id, keys) in places["rooms"].as_object().into_iter().flatten() {
            if keys.get(&own.user).is_none() {
                continue;
            }
            let room = RoomId::parse(id).ok().and_then(|id| client.get_room(&id));
            let Some(room) = room.filter(|r| r.state() == RoomState::Joined) else {
                continue;
            };
            let pack = if fresh {
                rules::said(&room, KIND, &own.user).await?
            } else {
                known(&room, &own.user).await?
            };
            own.place = Some((room, pack));
            break;
        }
        let account = account_data(client, PERSONAL, fresh).await?;
        own.account = Some(account).filter(|a| a["images"].is_object());
        Ok(own)
    }

    /// Whether that's the one in a room.
    pub fn is(&self, pack: &Pack) -> bool {
        let place = self.place.as_ref();
        pack.key == self.user && place.is_some_and(|(r, _)| r.room_id().as_str() == pack.room)
    }

    pub fn images(&self) -> Images {
        let mut all = self.account.as_ref().map(images).unwrap_or_default();
        if let Some((_, pack)) = &self.place {
            // They're the same, but for a moment.
            all = images(pack);
        }
        all
    }

    pub fn told(&self) -> Pack {
        let pictures = self.images().into_iter();
        Pack {
            room: String::new(),
            key: String::new(),
            name: gettext("My Emoji"),
            emoji: true,
            stickers: true,
            everywhere: true,
            pictures: pictures.map(|(c, i)| (c, uri(&i).to_owned())).collect(),
        }
    }

    pub fn room(&self) -> Option<&Room> {
        self.place.as_ref().map(|(room, _)| room)
    }

    pub fn in_account(&self) -> bool {
        self.account.is_some()
    }

    /// Has these, and nothing else, wherever they're kept.
    async fn write(&mut self, client: &Client, wanted: &Images) -> anyhow::Result<()> {
        if let Some((room, pack)) = &mut self.place
            && images(pack) != *wanted
        {
            put_images(pack, wanted);
            write_place(room, &self.user, pack).await?;
        }
        if let Some(pack) = &mut self.account
            && images(pack) != *wanted
        {
            put_images(pack, wanted);
            write_account(client, pack).await?;
        }
        let last = match (&self.place, &self.account) {
            (Some(_), Some(_)) => {
                let all = wanted.iter();
                Some(all.map(|(c, i)| (c.clone(), uri(i).to_owned())).collect())
            }
            _ => None,
        };
        remember(client, last).await
    }

    /// What both places should have.
    async fn wanted(&self, client: &Client) -> anyhow::Result<Images> {
        let (Some((_, pack)), Some(account)) = (&self.place, &self.account) else {
            return Ok(self.images());
        };
        let last = client.state_store().get_custom_value(LAST).await?;
        let last = last.and_then(|l| serde_json::from_slice(&l).ok());
        let last = last.unwrap_or_default();
        Ok(merge(&last, images(pack), images(account)))
    }
}

async fn remember(client: &Client, last: Option<BTreeMap<String, String>>) -> anyhow::Result<()> {
    let store = client.state_store();
    match last {
        Some(last) => {
            let last = serde_json::to_vec(&last)?;
            store.set_custom_value(LAST, last).await?;
        }
        None => {
            store.remove_custom_value(LAST).await?;
        }
    }
    Ok(())
}

async fn known(room: &Room, key: &str) -> anyhow::Result<Value> {
    use matrix_sdk::deserialized_responses::RawAnySyncOrStrippedState::{Stripped, Sync};
    let event: Option<Value> = match room.get_state_event(KIND, key).await? {
        Some(Sync(raw)) => Some(raw.deserialize_as_unchecked()?),
        Some(Stripped(raw)) => Some(raw.deserialize_as_unchecked()?),
        None => None,
    };
    Ok(event.map_or_else(|| json!({}), |mut e| e["content"].take()))
}

pub async fn write_place(room: &Room, user: &str, pack: &Value) -> anyhow::Result<()> {
    room.send_state_event_raw("m.room.image_pack", user, pack.clone())
        .await?;
    Ok(())
}

/// Makes both places the same after something changed in one of them.
async fn settle(client: &Client) -> anyhow::Result<()> {
    let own = Own::load(client, false).await?;
    if own.place.is_none() || own.account.is_none() {
        return Ok(());
    }
    let _guard = CHANGING.lock().await;
    let mut own = Own::load(client, true).await?;
    let wanted = own.wanted(client).await?;
    own.write(client, &wanted).await
}

/// Rooms and spaces that the user may keep them in, by name: the ID, the name,
/// whether it's a space, and how many are in it.
pub async fn places(client: &Client) -> anyhow::Result<Vec<(String, String, bool, u64)>> {
    let mut places = Vec::new();
    let Some(me) = client.user_id() else {
        return Ok(places);
    };
    for room in client.joined_rooms() {
        // Theirs as much as the user's.
        if room.is_direct().await? || room.successor_room().is_some() {
            continue;
        }
        let Ok(levels) = room.power_levels().await else {
            continue;
        };
        if levels.user_can_send_state(me, KIND) {
            let name = room.display_name().await?.to_string();
            let id = room.room_id().to_string();
            places.push((id, name, room.is_space(), room.joined_members_count()));
        }
    }
    places.sort_by_key(|(_, name, ..)| name.to_lowercase());
    Ok(places)
}

/// Keeps them in this room or space from now on, or in none.
pub async fn set_place(client: &Client, to: Option<&RoomId>) -> anyhow::Result<()> {
    let _guard = CHANGING.lock().await;
    let mut own = Own::load(client, true).await?;
    if own.room().map(|r| r.room_id()) == to {
        return Ok(());
    }
    let all = own.wanted(client).await?;
    let old = own.place.take();
    let account = client.account();
    if let Some(id) = to {
        let room = client.get_room(id);
        let room = room.ok_or_else(|| anyhow::anyhow!("there is no such room"))?;
        let mut pack = rules::said(&room, KIND, &own.user).await?;
        // From another time, maybe.
        let all = merge(&BTreeMap::new(), all, images(&pack));
        put_images(&mut pack, &all);
        // The others see it, if there are any.
        pack["pack"]["display_name"] = if room.joined_members_count() > 1 {
            let me = account.get_display_name().await?;
            let me = me.unwrap_or_else(|| own.user.clone());
            json!(fill(&gettext("{name}’s Emoji"), &[("name", &me)]))
        } else {
            json!(gettext("My Emoji"))
        };
        write_place(&room, &own.user, &pack).await?;
        account
            .set_image_pack_enabled_globally(id, &own.user, true)
            .await?;
        own.place = Some((room, pack));
        own.write(client, &all).await?;
    } else {
        remember(client, None).await?;
    }
    if let Some((room, _)) = old {
        account
            .set_image_pack_enabled_globally(room.room_id(), &own.user, false)
            .await?;
        // As the standard has it, that's how to delete one. It may not be
        // allowed any more.
        if let Err(e) = write_place(&room, &own.user, &json!({})).await {
            tracing::warn!("can't remove the user's pack: {e:#}");
        }
    }
    Ok(())
}

/// Makes a room or space just for them, and keeps them there.
pub async fn make_place(client: &Client, name: &str, space: bool) -> anyhow::Result<OwnedRoomId> {
    let mut request = CreateRoomRequest::new();
    request.name = Some(name.trim().to_owned()).filter(|n| !n.is_empty());
    request.preset = Some(RoomPreset::PrivateChat);
    request.visibility = Visibility::Private;
    if space {
        let mut content = CreationContent::new();
        content.room_type = Some(RoomType::Space);
        request.creation_content = Some(Raw::new(&content)?);
    }
    let room = client.create_room(request).await?;
    let id = room.room_id().to_owned();
    set_place(client, Some(&id)).await?;
    // Until it's known by name here.
    for _ in 0..50 {
        if room.name().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(id)
}

/// Whether to have them in the account, for other apps.
pub async fn set_in_account(client: &Client, on: bool) -> anyhow::Result<()> {
    let _guard = CHANGING.lock().await;
    let mut own = Own::load(client, true).await?;
    if own.in_account() == on {
        return Ok(());
    }
    if on {
        let all = own.images();
        let mut pack = json!({});
        put_images(&mut pack, &all);
        write_account(client, &pack).await?;
        own.account = Some(pack);
        own.write(client, &all).await
    } else {
        remember(client, None).await?;
        write_account(client, &json!({})).await
    }
}

/// Uploads the picture at `path`, to be in a pack as `code`.
pub async fn upload(client: &Client, code: &str, path: &str) -> anyhow::Result<Value> {
    anyhow::ensure!(
        is_code(code),
        gettext("A name can have letters without accents, digits, “-” and “_”")
    );
    let (mut mime, mut bytes) = media::picture_file(path).await?;
    // Nobody needs a photo in full size for this. What moves stays as it is.
    let still = mime == mime::IMAGE_JPEG
        || mime == mime::IMAGE_PNG && !bytes.windows(4).any(|w| w == b"acTL");
    if still {
        let (kept, small) = tokio::task::spawn_blocking(move || {
            let small = photo::small(&bytes);
            (bytes, small)
        })
        .await?;
        bytes = kept;
        if let Some(small) = small {
            (mime, bytes) = (small.content_type, small.data);
        }
    }
    let mut info = ImageInfo::new();
    if let Ok(size) = imagesize::blob_size(&bytes) {
        info.width = UInt::try_from(size.width).ok();
        info.height = UInt::try_from(size.height).ok();
    }
    info.size = UInt::try_from(bytes.len()).ok();
    info.mimetype = Some(mime.to_string());
    let done = client.media().upload(&mime, bytes, None).await?;
    let mut image = ImagePackImage::new(done.content_uri);
    image.info = Some(info);
    Ok(serde_json::to_value(image)?)
}

/// Adds the picture at `path`. Returns its name, which has a number if there
/// was one with that name.
pub async fn add(client: &Client, code: &str, path: &str) -> anyhow::Result<String> {
    let image = upload(client, code, path).await?;
    let _guard = CHANGING.lock().await;
    let mut own = Own::load(client, true).await?;
    anyhow::ensure!(
        own.place.is_some() || own.account.is_some(),
        "nowhere to keep it"
    );
    let mut all = own.wanted(client).await?;
    let code = free(&all, code);
    all.insert(code.clone(), image);
    own.write(client, &all).await?;
    Ok(code)
}

pub async fn remove(client: &Client, code: &str) -> anyhow::Result<()> {
    let _guard = CHANGING.lock().await;
    let mut own = Own::load(client, true).await?;
    let mut all = own.wanted(client).await?;
    all.remove(code);
    own.write(client, &all).await
}

/// Waits for changes to any pack, made here or elsewhere, and tells of them.
pub async fn follow(client: Client, bus: zbus::Connection, path: ObjectPath<'static>) {
    let (tx, mut changes) = mpsc::unbounded_channel();
    let tx2 = tx.clone();
    let rooms = client.add_event_handler(move |raw: Raw<AnySyncStateEvent>| {
        let kind = raw.get_field::<String>("type").ok().flatten();
        if kind.as_deref() == Some("m.room.image_pack") {
            let _ = tx2.send(());
        }
        std::future::ready(())
    });
    let account = client.add_event_handler(move |raw: Raw<AnyGlobalAccountDataEvent>| {
        let kind = raw.get_field::<String>("type").ok().flatten();
        if matches!(kind.as_deref(), Some(PLACES | PERSONAL)) {
            let _ = tx.send(());
        }
        std::future::ready(())
    });
    let _guards = [rooms, account].map(|h| client.event_handler_drop_guard(h));
    while changes.recv().await.is_some() {
        // They come in groups, and the store has them only a moment later.
        tokio::time::sleep(Duration::from_millis(500)).await;
        while changes.try_recv().is_ok() {}
        let interface = bus.object_server().interface::<_, Rooms>(&path).await;
        if let Ok(interface) = interface {
            let _ = interface.emoji_changed().await;
        }
        while let Err(e) = settle(&client).await {
            tracing::warn!("can't keep the user's emoji the same: {e:#}");
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(all: &[(&str, &str)]) -> Images {
        let all = all.iter();
        all.map(|(c, u)| ((*c).to_owned(), json!({ "url": format!("mxc://x/{u}") })))
            .collect()
    }

    fn merged(last: &[(&str, &str)], one: &[(&str, &str)], other: &[(&str, &str)]) -> Images {
        let last = set(last).into_iter();
        let last = last.map(|(c, i)| (c, uri(&i).to_owned())).collect();
        merge(&last, set(one), set(other))
    }

    #[test]
    fn two_places() {
        // The first time, everything stays.
        assert_eq!(
            merged(&[], &[("a", "1")], &[("b", "2")]),
            set(&[("a", "1"), ("b", "2")])
        );
        // Two by the same name do, too.
        assert_eq!(
            merged(&[], &[("a", "1"), ("a2", "3")], &[("a", "2")]),
            set(&[("a", "1"), ("a2", "3"), ("a3", "2")])
        );
        let last = [("a", "1"), ("b", "2")];
        // Removed in one or the other.
        assert_eq!(merged(&last, &last, &[("a", "1")]), set(&[("a", "1")]));
        assert_eq!(merged(&last, &[("a", "1")], &last), set(&[("a", "1")]));
        // Replaced.
        let new = [("a", "3"), ("b", "2")];
        assert_eq!(merged(&last, &new, &last), set(&new));
        assert_eq!(merged(&last, &last, &new), set(&new));
        // Removed here, added there.
        let more = [("a", "1"), ("b", "2"), ("c", "3")];
        assert_eq!(merged(&last, &[("b", "2")], &more), set(&more[1..]));
    }

    #[test]
    fn what_is_not_understood_stays() {
        let mut pack = json!({ "images": { "a": { "url": "mxc://x/1" }, "ä": { "url": "mxc://x/2" } }, "x": 1 });
        put_images(&mut pack, &set(&[("b", "3")]));
        assert_eq!(
            pack,
            json!({ "images": { "b": { "url": "mxc://x/3" }, "ä": { "url": "mxc://x/2" } }, "x": 1 })
        );
    }
}
