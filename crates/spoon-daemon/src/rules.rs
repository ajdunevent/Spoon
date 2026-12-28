//! How a room is run: what each role may do in it, the addresses that lead to
//! it, and moving it to a newer version.

use std::collections::BTreeSet;
use std::time::Duration;

use matrix_sdk::ruma::api::client::room::{aliases, upgrade_room};
use matrix_sdk::ruma::api::client::state::get_state_event_for_key;
use matrix_sdk::ruma::api::error::ErrorKind;
use matrix_sdk::ruma::events::StateEventType;
use matrix_sdk::ruma::events::room::canonical_alias::RoomCanonicalAliasEventContent;
use matrix_sdk::ruma::events::room::join_rules::JoinRule;
use matrix_sdk::ruma::events::space::child::SpaceChildEventContent;
use matrix_sdk::ruma::{OwnedRoomAliasId, OwnedRoomId, RoomAliasId, RoomVersionId, UserId};
use matrix_sdk::{Room, RoomMemberships};
use serde_json::{Value, json};

use crate::call;
use crate::i18n::gettext;

/// What the room says about something, asked of the server: what's known here
/// can be from before the change that was made a moment ago, which would be
/// undone.
pub async fn said(room: &Room, about: StateEventType, key: &str) -> anyhow::Result<Value> {
    let id = room.room_id().to_owned();
    let ask = get_state_event_for_key::v3::Request::new(id, about, key.to_owned());
    match room.client().send(ask).await {
        Ok(answer) => Ok(serde_json::from_str(answer.event_or_content.get())?),
        Err(e) if e.client_api_error_kind() == Some(&ErrorKind::NotFound) => Ok(json!({})),
        Err(e) => Err(e.into()),
    }
}

/// With whatever Spoon doesn't know about.
async fn levels(room: &Room) -> anyhow::Result<Value> {
    said(room, StateEventType::RoomPowerLevels, "").await
}

/// The main address and the others that the room names.
async fn named(room: &Room) -> anyhow::Result<(Option<OwnedRoomAliasId>, Vec<OwnedRoomAliasId>)> {
    let said = said(room, StateEventType::RoomCanonicalAlias, "").await?;
    let content: RoomCanonicalAliasEventContent = serde_json::from_value(said)?;
    Ok((content.alias, content.alt_aliases))
}

/// Whether those without an account can join. The server doesn't tell unless
/// it's asked.
pub async fn guests(room: &Room) -> anyhow::Result<bool> {
    let said = said(room, StateEventType::RoomGuestAccess, "").await?;
    Ok(said["guest_access"] == "can_join")
}

/// Where the level for something is written, all of them to be the same, and
/// what counts when it isn't written: another one, or a number.
struct Rule {
    places: &'static [&'static [&'static str]],
    otherwise: Otherwise,
}

enum Otherwise {
    Is(i64),
    /// What counts for all changes to the room that aren't named.
    AsForChanges,
}

fn rule(what: &str) -> Option<Rule> {
    use Otherwise::{AsForChanges, Is};
    let (places, otherwise): (&'static [&'static [&'static str]], _) = match what {
        "send" => (&[&["events_default"]], Is(0)),
        "notify" => (&[&["notifications", "room"]], Is(50)),
        "pin" => (&[&["events", "m.room.pinned_events"]], AsForChanges),
        "calls" => (&[&["events", call::MEMBER]], AsForChanges),
        "invite" => (&[&["invite"]], Is(0)),
        "remove" => (&[&["kick"]], Is(50)),
        "ban" => (&[&["ban"]], Is(50)),
        "delete" => (&[&["redact"]], Is(50)),
        "about" => (
            &[
                &["events", "m.room.name"],
                &["events", "m.room.topic"],
                &["events", "m.room.avatar"],
            ],
            AsForChanges,
        ),
        "access" => (
            &[
                &["events", "m.room.join_rules"],
                &["events", "m.room.history_visibility"],
                &["events", "m.room.canonical_alias"],
                &["events", "m.room.guest_access"],
            ],
            AsForChanges,
        ),
        "roles" => (&[&["events", "m.room.power_levels"]], AsForChanges),
        _ => return None,
    };
    Some(Rule { places, otherwise })
}

/// All that [`rule`] knows.
const RULES: [&str; 11] = [
    "send", "notify", "pin", "calls", "invite", "remove", "ban", "delete", "about", "access",
    "roles",
];

fn level(levels: &Value, rule: &Rule) -> i64 {
    let changes = levels["state_default"].as_i64().unwrap_or(50);
    let otherwise = match rule.otherwise {
        Otherwise::Is(n) => n,
        Otherwise::AsForChanges => changes,
    };
    let written = |place: &&[&str]| {
        let at = place.iter().fold(levels, |v, key| &v[*key]);
        at.as_i64().unwrap_or(otherwise)
    };
    // Whoever may do all of it.
    rule.places.iter().map(written).max().unwrap_or(otherwise)
}

/// The level it takes for each thing.
pub async fn all(room: &Room) -> anyhow::Result<Vec<(&'static str, i64)>> {
    let levels = levels(room).await?;
    let known = RULES
        .iter()
        .filter_map(|what| Some((*what, level(&levels, &rule(what)?))));
    Ok(known.collect())
}

fn write(levels: &mut Value, rule: &Rule, new: i64) {
    for place in rule.places {
        let mut at = &mut *levels;
        for key in *place {
            at = &mut at[*key];
        }
        *at = new.into();
    }
}

pub async fn set(room: &Room, what: &str, new: i64) -> anyhow::Result<()> {
    let rule = rule(what).ok_or_else(|| anyhow::anyhow!("no rule for {what}"))?;
    let mut levels = levels(room).await?;
    write(&mut levels, &rule, new);
    room.send_state_event_raw("m.room.power_levels", "", levels)
        .await?;
    Ok(())
}

/// Gives someone another role.
pub async fn set_role(room: &Room, who: &UserId, new: i64) -> anyhow::Result<()> {
    let mut levels = levels(room).await?;
    let usual = levels["users_default"].as_i64().unwrap_or(0);
    match levels["users"].as_object_mut() {
        Some(users) if new == usual => {
            users.remove(who.as_str());
        }
        _ => levels["users"][who.as_str()] = new.into(),
    }
    room.send_state_event_raw("m.room.power_levels", "", levels)
        .await?;
    Ok(())
}

// ----- Addresses -----

/// Those that lead to the room, besides its main one, as far as the user's
/// server knows, or the room says.
pub async fn addresses(room: &Room) -> anyhow::Result<Vec<String>> {
    let ask = aliases::v3::Request::new(room.room_id().to_owned());
    let known = room.client().send(ask).await?.aliases;
    let (main, others) = named(room).await?;
    let mut all: BTreeSet<OwnedRoomAliasId> = known.into_iter().collect();
    all.extend(others);
    Ok(all
        .into_iter()
        .filter(|a| Some(a) != main.as_ref())
        .map(|a| a.to_string())
        .collect())
}

fn parse(address: &str) -> anyhow::Result<OwnedRoomAliasId> {
    RoomAliasId::parse(address.trim())
        .map_err(|_| anyhow::anyhow!(gettext("Not a room address, like #room:example.org")))
}

/// Has the server lead an address here. Fine if it does already.
async fn claim(room: &Room, address: &RoomAliasId) -> anyhow::Result<()> {
    let settings = room.privacy_settings();
    if !settings
        .publish_room_alias_in_room_directory(address)
        .await?
    {
        let there = room.client().resolve_room_alias(address).await?;
        anyhow::ensure!(
            there.room_id == room.room_id(),
            gettext("Another room has this address")
        );
    }
    Ok(())
}

/// Makes an address the main one, or leaves the room without. The one before
/// it still leads here.
pub async fn set_main(room: &Room, address: &str) -> anyhow::Result<()> {
    let new = match address.trim() {
        "" => None,
        address => Some(parse(address)?),
    };
    if let Some(new) = &new {
        claim(room, new).await?;
    }
    let (before, mut others) = named(room).await?;
    others.extend(before);
    let mut seen = BTreeSet::new();
    others.retain(|a| Some(a) != new.as_ref() && seen.insert(a.clone()));
    let settings = room.privacy_settings();
    Ok(settings.update_canonical_alias(new, others).await?)
}

pub async fn add_address(room: &Room, address: &str) -> anyhow::Result<()> {
    let new = parse(address)?;
    claim(room, &new).await?;
    let (main, mut others) = named(room).await?;
    if main.as_ref() == Some(&new) || others.contains(&new) {
        return Ok(());
    }
    others.push(new);
    let settings = room.privacy_settings();
    Ok(settings.update_canonical_alias(main, others).await?)
}

pub async fn remove_address(room: &Room, address: &str) -> anyhow::Result<()> {
    let old = parse(address)?;
    let settings = room.privacy_settings();
    let (main, mut others) = named(room).await?;
    let count = others.len();
    others.retain(|a| *a != old);
    if others.len() != count {
        settings.update_canonical_alias(main, others).await?;
    }
    // Another server's is for its own people to take away.
    if room.own_user_id().server_name() == old.server_name() {
        settings.remove_room_alias_from_room_directory(&old).await?;
    }
    Ok(())
}

// ----- A newer version -----

/// The version the server makes rooms in now, if this one's is older.
pub async fn newer(room: &Room) -> Option<RoomVersionId> {
    let capabilities = room.client().homeserver_capabilities();
    let best = capabilities.room_versions().await.ok()?.default;
    is_newer(room.version()?.as_str(), best.as_str()).then_some(best)
}

/// Versions are only names, but the official ones are numbers.
fn is_newer(now: &str, best: &str) -> bool {
    match (now.parse::<u32>(), best.parse::<u32>()) {
        (Ok(now), Ok(best)) => now < best,
        _ => false,
    }
}

/// Has the server make a new room that takes this one's place. Returns its ID;
/// [`bring_along`] does the rest.
pub async fn upgrade(room: &Room) -> anyhow::Result<OwnedRoomId> {
    let version = newer(room)
        .await
        .ok_or_else(|| anyhow::anyhow!("there's no newer version"))?;
    let ask = upgrade_room::v3::Request::new(room.room_id().to_owned(), version);
    Ok(room.client().send(ask).await?.replacement_room)
}

/// Puts the new room where the old one was, and invites everyone who can't get
/// in by themselves. Those who aren't reached can still follow the link in the
/// old one if they may join.
pub async fn bring_along(old: Room, new: OwnedRoomId, spaces: Vec<OwnedRoomId>) {
    let client = old.client();
    for space in spaces.iter().filter_map(|id| client.get_room(id)) {
        let via = vec![old.own_user_id().server_name().to_owned()];
        let child = SpaceChildEventContent::new(via);
        let done = space.send_state_event_for_key(&new, child).await;
        if let Err(e) = done {
            tracing::info!("the new room can't be put in its space: {e}");
            continue;
        }
        let gone = SpaceChildEventContent::new(Vec::new());
        let _ = space.send_state_event_for_key(old.room_id(), gone).await;
    }
    let members = old
        .members(RoomMemberships::JOIN | RoomMemberships::INVITE)
        .await
        .unwrap_or_default();
    let there = tokio::time::timeout(Duration::from_secs(60), client.await_room_remote_echo(&new));
    let Ok(new) = there.await else {
        return tracing::warn!("the new room doesn't show up");
    };
    if old.join_rule() != Some(JoinRule::Public) {
        let me = old.own_user_id();
        for person in members.iter().map(|m| m.user_id()).filter(|p| *p != me) {
            if let Err(e) = new.invite_user_by_id(person).await {
                tracing::info!("can't invite someone to the new room: {e}");
            }
        }
    }
    if old.is_direct().await.unwrap_or(false)
        && let Err(e) = new.set_is_direct(true).await
    {
        tracing::info!("the new room can't be made a direct chat: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_and_their_defaults() {
        let read = |levels: &Value, what: &str| level(levels, &rule(what).unwrap());
        let nothing = json!({});
        let usual: Vec<_> = RULES.iter().map(|what| read(&nothing, what)).collect();
        assert_eq!(usual, [0, 50, 50, 50, 0, 50, 50, 50, 50, 50, 50]);
        let mut levels = json!({
            "state_default": 60,
            "events": {"m.room.name": 0, "m.room.power_levels": 100},
            "org.example": "kept",
        });
        assert_eq!(read(&levels, "pin"), 60);
        assert_eq!(read(&levels, "roles"), 100);
        assert_eq!(read(&levels, "about"), 60);
        for (what, new) in [("about", 0), ("notify", 100), ("send", 50)] {
            write(&mut levels, &rule(what).unwrap(), new);
            assert_eq!(read(&levels, what), new);
        }
        assert_eq!(levels["events"]["m.room.topic"], 0);
        assert_eq!(levels["notifications"]["room"], 100);
        assert_eq!(levels["org.example"], "kept");
        assert_eq!(read(&levels, "pin"), 60);
    }

    #[test]
    fn newer_versions() {
        assert!(is_newer("9", "12"));
        assert!(!is_newer("12", "12") && !is_newer("12", "10"));
        assert!(!is_newer("org.example.fancy", "12"));
    }
}
