//! Calls, as far as the daemon goes: who is in one, and their keys. The
//! server gives out tokens when it's run with LIVEKIT_SERVER set.

mod common;

use std::collections::HashMap;
use std::time::Duration;

use common::*;
use futures_util::StreamExt;
use matrix_sdk::ruma::RoomId;
use spoon_dbus::{CallProxy, state};
use zbus::proxy::CacheProperties;
use zbus::zvariant::OwnedObjectPath;

async fn signed_in(url: &str, user: &str) -> (TestDaemon, OwnedObjectPath) {
    other_device(url, user).await;
    let spoon = TestDaemon::start().await;
    let path = spoon.add(user, "password", url).await.unwrap();
    spoon.wait_state(&path, state::CONNECTED).await;
    (spoon, path)
}

async fn join(spoon: &TestDaemon, account: &OwnedObjectPath, room: &str) -> CallProxy<'static> {
    let rooms = spoon.rooms(account).await;
    let path = rooms.join_call(room, false).await.unwrap();
    CallProxy::builder(&spoon.bus)
        .path(path)
        .unwrap()
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .unwrap()
}

/// The newest key of each identity: index and key.
async fn keys(call: &CallProxy<'_>) -> HashMap<String, (u8, Vec<u8>)> {
    let mut newest = HashMap::new();
    for (who, index, key) in call.get_keys().await.unwrap() {
        newest.insert(who, (index, key));
    }
    newest
}

fn calling(room: &spoon_dbus::Dict) -> Vec<String> {
    let call = room.get("call").map(|v| v.try_clone().unwrap());
    call.map(|v| v.try_into().unwrap()).unwrap_or_default()
}

#[tokio::test]
async fn who_and_keys() {
    let Some(url) = server() else { return };
    if std::env::var("SPOON_TEST_LIVEKIT").is_err() {
        eprintln!("no server for calls; skipping (set LIVEKIT_SERVER)");
        return;
    }
    let (ada, ada_path) = signed_in(&url, "call-ada").await;
    let (ben, ben_path) = signed_in(&url, "call-ben").await;
    let rooms = ada.rooms(&ada_path).await;
    let invite = vec!["@call-ben:localhost"];
    let id = rooms
        .create_room("Phone", "", "", true, invite, "", false)
        .await
        .unwrap();
    let room = <&RoomId>::try_from(id.as_str()).unwrap();
    ben.wait_room(&ben_path, room, "the invitation", |_| true)
        .await;
    ben.rooms(&ben_path).await.join_room(&id).await.unwrap();
    ada.wait_room(&ada_path, room, "ben", |r| number(r, "members") == 2)
        .await;

    let one = join(&ada, &ada_path, &id).await;
    let servers = one.get_servers().await.unwrap();
    assert_eq!(servers.len(), 1);
    assert!(servers[0].3 && servers[0].1.starts_with("ws://"));
    let own = keys(&one).await[""].clone();
    assert_eq!((own.0, own.1.len()), (0, 32));
    ben.wait_room(&ben_path, room, "a call", |r| {
        calling(r) == ["@call-ada:localhost"] && !flag(r, "call-video")
    })
    .await;

    let two = join(&ben, &ben_path, &id).await;
    for (call, other) in [(&one, "ben"), (&two, "ada")] {
        wait_for("the other", || async {
            let people = call.get_people().await.unwrap();
            let [(user, device, name, _, identities)] = &people[..] else {
                return None;
            };
            assert_eq!(*user, format!("@call-{other}:localhost"));
            assert_eq!(*name, format!("call-{other}"));
            assert_eq!(identities[0], format!("{user}:{device}"));
            Some(())
        })
        .await;
    }
    // Each has the other's key, by whatever name.
    for (call, other) in [(&one, &two), (&two, &one)] {
        let (_, _, _, _, identities) = call.get_people().await.unwrap().remove(0);
        wait_for("the other's key", || async {
            let theirs = keys(other).await[""].clone();
            let known = keys(call).await;
            identities
                .iter()
                .all(|i| known.get(i) == Some(&theirs))
                .then_some(())
        })
        .await;
    }

    // Once one is gone, the other goes on with a new key.
    two.leave().await.unwrap();
    ada.wait_room(&ada_path, room, "ben gone", |r| calling(r).len() == 1)
        .await;
    wait_for("nobody", || async {
        one.get_people().await.unwrap().is_empty().then_some(())
    })
    .await;
    wait_for("a new key", || async {
        (keys(&one).await[""].0 > own.0).then_some(())
    })
    .await;
    assert!(two.get_people().await.is_err(), "off the bus");

    // Quitting hangs up.
    ada.quit().await;
    ben.wait_room(&ben_path, room, "no call", |r| calling(r).is_empty())
        .await;
}

/// In a direct chat, a call rings until it's declined, or over.
#[tokio::test]
async fn ringing() {
    let Some(url) = server() else { return };
    if std::env::var("SPOON_TEST_LIVEKIT").is_err() {
        return;
    }
    let (eve, eve_path) = signed_in(&url, "call-eve").await;
    let (dan, dan_path) = signed_in(&url, "call-dan").await;
    let id = eve
        .rooms(&eve_path)
        .await
        .start_chat("@call-dan:localhost")
        .await
        .unwrap();
    let room = <&RoomId>::try_from(id.as_str()).unwrap();
    dan.wait_room(&dan_path, room, "the invitation", |_| true)
        .await;
    let rooms = dan.rooms(&dan_path).await;
    rooms.join_room(&id).await.unwrap();
    eve.wait_room(&eve_path, room, "dan", |r| number(r, "members") == 2)
        .await;

    let rings = |r: &spoon_dbus::Dict| {
        r.contains_key("ringing") && text(r, "ringing") == "call-eve" && !flag(r, "ringing-video")
    };
    let quiet = |r: &spoon_dbus::Dict| !r.contains_key("ringing");
    let call = join(&eve, &eve_path, &id).await;
    dan.wait_room(&dan_path, room, "ringing", rings).await;
    let mut declined = call.receive_declined().await.unwrap();
    rooms.decline_call(&id).await.unwrap();
    let said = tokio::time::timeout(Duration::from_secs(10), declined.next()).await;
    assert_eq!(*said.unwrap().unwrap().args().unwrap().who(), "call-dan");
    dan.wait_room(&dan_path, room, "quiet", quiet).await;
    call.leave().await.unwrap();
    dan.wait_room(&dan_path, room, "nobody", |r| calling(r).is_empty())
        .await;

    // Hung up before there was an answer.
    let call = join(&eve, &eve_path, &id).await;
    dan.wait_room(&dan_path, room, "ringing again", rings).await;
    call.leave().await.unwrap();
    dan.wait_room(&dan_path, room, "quiet again", quiet).await;

    // Answered: nothing rings for the one who came first.
    let _call = join(&eve, &eve_path, &id).await;
    dan.wait_room(&dan_path, room, "a third time", rings).await;
    let _answer = join(&dan, &dan_path, &id).await;
    dan.wait_room(&dan_path, room, "an answer", |r| {
        quiet(r) && calling(r).len() == 2
    })
    .await;
    eve.wait_room(&eve_path, room, "an answer", |r| {
        calling(r).len() == 2 && quiet(r)
    })
    .await;
}

/// Opening a chat brings its newest events once more: that's no other call.
#[tokio::test]
async fn ringing_while_opened() {
    let Some(url) = server() else { return };
    if std::env::var("SPOON_TEST_LIVEKIT").is_err() {
        return;
    }
    let (gus, gus_path) = signed_in(&url, "call-gus").await;
    let hal = other_device(&url, "call-hal").await;
    let id = gus
        .rooms(&gus_path)
        .await
        .start_chat("@call-hal:localhost")
        .await
        .unwrap();
    let room = <&RoomId>::try_from(id.as_str()).unwrap();
    hal.sync_once(Default::default()).await.unwrap();
    hal.get_room(room).unwrap().join().await.unwrap();
    gus.wait_room(&gus_path, room, "hal", |r| number(r, "members") == 2)
        .await;
    let hal = TestDaemon::start().await;
    let hal_path = hal.add("call-hal", "password", &url).await.unwrap();
    hal.wait_state(&hal_path, state::CONNECTED).await;
    hal.wait_room(&hal_path, room, "the chat", |r| flag(r, "direct"))
        .await;

    let _call = join(&gus, &gus_path, &id).await;
    let rings = |r: &spoon_dbus::Dict| r.contains_key("ringing");
    hal.wait_room(&hal_path, room, "ringing", rings).await;
    let _open = hal.open(&hal_path, &id).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let rooms = hal.rooms(&hal_path).await;
    let list = rooms.list_rooms().await.unwrap();
    assert!(rings(find(&list, room).unwrap()), "opening it stopped it");
    // Nor does it ring again once it's declined.
    rooms.decline_call(&id).await.unwrap();
    hal.wait_room(&hal_path, room, "quiet", |r| !rings(r)).await;
}
