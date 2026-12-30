//! Accounts and the room list.

mod common;

use std::collections::HashMap;
use std::time::Duration;

use common::*;
use futures_util::StreamExt;
use matrix_sdk::config::SyncSettings;
use matrix_sdk::ruma::UserId;
use matrix_sdk::ruma::api::client::room::create_room::v3::Request as CreateRoomRequest;
use matrix_sdk::ruma::api::client::uiaa::AuthData;
use matrix_sdk::ruma::events::room::message::RoomMessageEventContent;
use spoon_dbus::state;
use tokio::net::TcpListener;
use tokio::time::timeout;
use zbus::zvariant::{OwnedObjectPath, Value};

#[tokio::test]
async fn empty_daemon_answers_and_quits() {
    let spoon = TestDaemon::start().await;
    let daemon = spoon.daemon().await;
    assert_eq!(daemon.api_version().await.unwrap(), 1);
    assert!(daemon.list_accounts().await.unwrap().is_empty());

    for bad in ["alice", "@alice", "alice@example.org", ""] {
        let error = daemon.add_account(bad, "x", HashMap::new()).await;
        assert!(error.unwrap_err().to_string().contains("InvalidArgs"));
    }
    let typo = HashMap::from([("homesever", Value::from("http://localhost"))]);
    assert!(daemon.add_account("@a:localhost", "x", typo).await.is_err());
    let unknown = OwnedObjectPath::try_from("/net/dunevent/Spoon/account/none").unwrap();
    assert!(daemon.remove_account(&unknown).await.is_err());
    spoon.quit().await;
}

#[tokio::test]
async fn failed_sign_in_leaves_nothing() {
    let Some(url) = server() else { return };
    other_device(&url, "wrongpw").await;
    let spoon = TestDaemon::start().await;

    let error = spoon.add("wrongpw", "nope", &url).await.unwrap_err();
    assert!(
        error.to_string().contains("Wrong username or password"),
        "{error}"
    );
    assert!(!error.to_string().contains("nope"));
    // Nothing listens on port 1.
    assert!(
        spoon
            .add("wrongpw", "password", "http://127.0.0.1:1")
            .await
            .is_err()
    );

    assert!(
        spoon
            .daemon()
            .await
            .list_accounts()
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(spoon.leftovers(), (0, 0));
}

#[tokio::test]
async fn rooms_follow_the_server() {
    let Some(url) = server() else { return };
    let alice = other_device(&url, "alice").await;
    let bob = other_device(&url, "bob").await;
    let spoon = TestDaemon::start().await;
    let path = spoon.add("alice", "password", &url).await.unwrap();
    assert!(spoon.add("alice", "password", &url).await.is_err());
    spoon.wait_state(&path, state::CONNECTED).await;
    let account = spoon.account(&path).await;
    assert_eq!(account.user_id().await.unwrap(), "@alice:localhost");
    assert_eq!(account.error().await.unwrap(), "");
    let rooms = spoon.rooms(&path).await;
    assert!(rooms.list_rooms().await.unwrap().is_empty());
    let mut signals = rooms.receive_rooms_changed().await.unwrap();

    // An invitation arrives, and is announced.
    let mut request = CreateRoomRequest::new();
    request.name = Some("Cutlery".to_owned());
    request.topic = Some("There is a spoon".to_owned());
    request.invite = vec![UserId::parse("@alice:localhost").unwrap()];
    let room = bob.create_room(request).await.unwrap();
    let id = room.room_id();
    let invited = spoon
        .wait_room(&path, id, "the invitation", |r| {
            text(r, "membership") == "invited"
        })
        .await;
    assert_eq!(text(&invited, "name"), "Cutlery");
    let signal = timeout(Duration::from_secs(5), signals.next())
        .await
        .unwrap()
        .unwrap();
    assert!(find(&signal.args().unwrap().changed, id).is_some());

    // Joining on another device shows here too.
    alice.join_room_by_id(id).await.unwrap();
    let joined = spoon
        .wait_room(&path, id, "the room to be joined", |r| {
            text(r, "membership") == "joined" && number(r, "members") == 2
        })
        .await;
    assert_eq!(text(&joined, "topic"), "There is a spoon");
    assert_eq!(text(&joined, "encryption"), "none");
    assert!(!flag(&joined, "direct"));
    assert!(!flag(&joined, "space"));

    // A message counts as unread; mentions are counted apart.
    bob.sync_once(SyncSettings::default()).await.unwrap();
    let room = bob.get_room(id).unwrap();
    room.send(RoomMessageEventContent::text_plain("bend it"))
        .await
        .unwrap();
    spoon
        .wait_room(&path, id, "an unread message", |r| number(r, "unread") >= 1)
        .await;

    // Encryption turned on shows; so does the room going away.
    room.enable_encryption().await.unwrap();
    spoon
        .wait_room(&path, id, "encryption", |r| {
            text(r, "encryption") == "encrypted"
        })
        .await;
    alice.sync_once(SyncSettings::default()).await.unwrap();
    alice.get_room(id).unwrap().leave().await.unwrap();
    wait_for("the room to leave the list", || async {
        find(&rooms.list_rooms().await.unwrap(), id)
            .is_none()
            .then_some(())
    })
    .await;
    timeout(Duration::from_secs(5), async {
        while let Some(signal) = signals.next().await {
            if signal
                .args()
                .unwrap()
                .removed
                .iter()
                .any(|r| r == id.as_str())
            {
                return;
            }
        }
    })
    .await
    .expect("the removal is announced");
}

#[tokio::test]
async fn account_survives_a_restart_without_a_server() {
    let Some(url) = server() else { return };
    let user = other_device(&url, "carol").await;
    let mut request = CreateRoomRequest::new();
    request.name = Some("Drawer".to_owned());
    let id = user
        .create_room(request)
        .await
        .unwrap()
        .room_id()
        .to_owned();

    let target = url.trim_start_matches("http://").to_owned();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let online = tokio::spawn(proxy(listener, target.clone()));

    let spoon = TestDaemon::start().await;
    let path = spoon
        .add("carol", "password", &format!("http://{address}"))
        .await
        .unwrap();
    spoon.wait_state(&path, state::CONNECTED).await;
    spoon
        .wait_room(&path, &id, "the room", |r| text(r, "name") == "Drawer")
        .await;
    let device = spoon.account(&path).await.device_id().await.unwrap();
    let dir = spoon.quit().await;

    // Quitting at once, while the sync is only starting, doesn't hang.
    let spoon = TestDaemon::start_on(dir).await;
    let started = std::time::Instant::now();
    let dir = spoon.quit().await;
    assert!(started.elapsed() < Duration::from_secs(5));

    // Offline: the same device, with its rooms already there.
    online.abort();
    let _ = online.await;
    let spoon = TestDaemon::start_on(dir).await;
    assert_eq!(
        spoon.daemon().await.list_accounts().await.unwrap(),
        std::slice::from_ref(&path)
    );
    assert_eq!(
        spoon.account(&path).await.device_id().await.unwrap(),
        device
    );
    let rooms = spoon.rooms(&path).await.list_rooms().await.unwrap();
    assert_eq!(text(find(&rooms, &id).unwrap(), "name"), "Drawer");
    spoon.wait_state(&path, state::OFFLINE).await;

    // And back by itself once the server is.
    let listener = TcpListener::bind(address).await.unwrap();
    let online = tokio::spawn(proxy(listener, target));
    spoon.wait_state(&path, state::CONNECTED).await;
    spoon.quit().await;
    online.abort();
}

#[tokio::test]
async fn removing_signs_out_and_deletes_everything() {
    let Some(url) = server() else { return };
    let user = other_device(&url, "dave").await;
    let spoon = TestDaemon::start().await;
    let path = spoon.add("dave", "password", &url).await.unwrap();
    spoon.wait_state(&path, state::CONNECTED).await;
    assert_eq!(user.devices().await.unwrap().devices.len(), 2);
    assert_eq!(spoon.leftovers(), (1, 1));

    let daemon = spoon.daemon().await;
    daemon.remove_account(&path).await.unwrap();
    assert!(daemon.list_accounts().await.unwrap().is_empty());
    assert!(spoon.account(&path).await.state().await.is_err());
    // The server can take a moment over it.
    wait_for("the device to be gone", || async {
        (user.devices().await.unwrap().devices.len() == 1).then_some(())
    })
    .await;
    assert_eq!(spoon.leftovers(), (0, 0));
    // The way is clear to add it again.
    spoon.add("dave", "password", &url).await.unwrap();
}

#[tokio::test]
async fn signed_out_by_the_server() {
    let Some(url) = server() else { return };
    let user = other_device(&url, "erin").await;
    let spoon = TestDaemon::start().await;
    let path = spoon.add("erin", "password", &url).await.unwrap();
    spoon.wait_state(&path, state::CONNECTED).await;
    // Changing the password ends every other session.
    use matrix_sdk::ruma::api::client::uiaa::{MatrixUserIdentifier, Password, UserIdentifier};
    let who = UserIdentifier::Matrix(MatrixUserIdentifier::new("erin".to_owned()));
    let error = user
        .account()
        .change_password("new", None)
        .await
        .unwrap_err();
    let mut auth = Password::new(who, "password".to_owned());
    auth.session = error.as_uiaa_response().unwrap().session.clone();
    user.account()
        .change_password("new", Some(AuthData::Password(auth)))
        .await
        .unwrap();
    spoon.wait_state(&path, state::SIGNED_OUT).await;
    // It can still be removed, though the server no longer knows it.
    spoon.daemon().await.remove_account(&path).await.unwrap();
    assert_eq!(spoon.leftovers(), (0, 0));
}

/// However it ends, its data is there for the next one.
#[tokio::test]
async fn nothing_keeps_the_data_locked() {
    let dir = TestDaemon::start().await.killed().await;
    let mut spoon = TestDaemon::start_on(dir.clone()).await;
    // Nobody could reach it any more, and it would stay in the way of others.
    spoon.cut_off().await;
    spoon.ended().await;
    TestDaemon::start_on(dir).await.quit().await;
}
