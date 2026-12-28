//! A daemon making way for the one of a newer version.

mod common;

use std::collections::HashMap;
use std::ffi::CString;
use std::time::Duration;

use common::*;
use spoon_dbus::{DAEMON_BUS_NAME, state};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio::time::{sleep, timeout};
use zbus::zvariant::{OwnedFd, OwnedValue};

async fn running(spoon: &TestDaemon) -> bool {
    let dbus = zbus::fdo::DBusProxy::new(&spoon.bus).await.unwrap();
    let name = DAEMON_BUS_NAME.try_into().unwrap();
    dbus.name_has_owner(name).await.unwrap()
}

#[tokio::test]
async fn takes_over_when_it_may() {
    let mut spoon = TestDaemon::start().await;
    assert_eq!(spoon.daemon().await.version().await.unwrap(), "0.1.9");

    // Not from under an open window, unless that is what asks.
    spoon.bus.request_name(spoon_dbus::APP_ID).await.unwrap();
    sleep(Duration::from_millis(300)).await;
    assert!(!spoon.daemon().await.step_aside(false).await.unwrap());
    let mut new = spoon.replacement();
    sleep(Duration::from_secs(3)).await;
    assert_eq!(spoon.daemon().await.version().await.unwrap(), "0.1.9");
    assert!(new.try_wait().unwrap().is_none(), "it waits");
    spoon.bus.release_name(spoon_dbus::APP_ID).await.unwrap();
    spoon.replaced_by(new).await;
    spoon.quit().await;
}

#[tokio::test]
async fn a_new_version_that_fails_changes_nothing() {
    let spoon = TestDaemon::start().await;
    spoon.bus.request_name(spoon_dbus::APP_ID).await.unwrap();
    let mut new = spoon.replacement();
    sleep(Duration::from_secs(2)).await;
    new.kill().await.unwrap();
    spoon.bus.release_name(spoon_dbus::APP_ID).await.unwrap();
    sleep(Duration::from_secs(2)).await;
    assert_eq!(spoon.daemon().await.version().await.unwrap(), "0.1.9");
    spoon.quit().await;
}

#[tokio::test]
async fn what_was_quit_stays_quit() {
    let mut spoon = TestDaemon::start().await;
    spoon.bus.request_name(spoon_dbus::APP_ID).await.unwrap();
    let mut new = spoon.replacement();
    sleep(Duration::from_secs(2)).await;
    spoon.daemon().await.quit().await.unwrap();
    let ended = timeout(Duration::from_secs(20), new.wait()).await;
    assert!(ended.expect("the new one ends too").unwrap().success());
    wait_for("nothing to run", || async {
        (!running(&spoon).await).then_some(())
    })
    .await;

    // Nor does one start with nothing to replace.
    let mut new = spoon.replacement();
    let ended = timeout(Duration::from_secs(20), new.wait()).await;
    assert!(ended.expect("it ends").unwrap().success());
    assert!(!running(&spoon).await);
    // By then the first has ended as well.
    spoon.ended().await;
}

/// Stands in for the portal that starts another version.
struct Flatpak(mpsc::UnboundedSender<(Vec<String>, u32)>);

#[zbus::interface(name = "org.freedesktop.portal.Flatpak")]
impl Flatpak {
    fn spawn(
        &self,
        _cwd: Vec<u8>,
        command: Vec<Vec<u8>>,
        _fds: HashMap<u32, OwnedFd>,
        _env: HashMap<String, String>,
        flags: u32,
        _options: HashMap<String, OwnedValue>,
    ) -> u32 {
        let text = |a: Vec<u8>| CString::from_vec_with_nul(a).unwrap().into_string();
        let command = command.into_iter().map(|a| text(a).unwrap()).collect();
        self.0.send((command, flags)).unwrap();
        1
    }
}

#[tokio::test]
async fn an_update_starts_the_new_version() {
    let mut spoon = TestDaemon::start().await;
    let (asked, mut asks) = mpsc::unbounded_channel();
    let path = "/org/freedesktop/portal/Flatpak";
    let server = spoon.bus.object_server();
    server.at(path, Flatpak(asked)).await.unwrap();
    let name = "org.freedesktop.portal.Flatpak";
    spoon.bus.request_name(name).await.unwrap();

    // Being removed isn't being updated, nor is anything else.
    let app = spoon.dir.path().join("0.1.9");
    std::fs::write(app.join(".removed"), "").unwrap();
    let nothing = timeout(Duration::from_secs(7), asks.recv()).await;
    assert!(nothing.is_err());

    // With a window open, only once it closes.
    spoon.bus.request_name(spoon_dbus::APP_ID).await.unwrap();
    std::fs::write(app.join(".updated"), "").unwrap();
    let nothing = timeout(Duration::from_secs(7), asks.recv()).await;
    assert!(nothing.is_err());
    spoon.bus.release_name(spoon_dbus::APP_ID).await.unwrap();
    let ask = timeout(Duration::from_secs(5), asks.recv()).await;
    let (command, flags) = ask.unwrap().unwrap();
    assert_eq!(command, ["spoon-daemon", "--replace"]);
    assert_eq!(flags, 2, "the latest version");
    let new = spoon.replacement();
    spoon.replaced_by(new).await;

    // One that was updated before it could watch for it.
    let dir = spoon.quit().await;
    let mut spoon = TestDaemon::start_on(dir).await;
    let (asked, mut asks) = mpsc::unbounded_channel();
    let server = spoon.bus.object_server();
    server.at(path, Flatpak(asked)).await.unwrap();
    spoon.bus.request_name(name).await.unwrap();
    let ask = timeout(Duration::from_secs(10), asks.recv()).await;
    assert!(ask.unwrap().is_some());
    let new = spoon.replacement();
    spoon.replaced_by(new).await;
    spoon.quit().await;
}

/// Nothing sent is lost or doubled, and no notification repeated or missed.
#[tokio::test]
async fn nobody_notices() {
    let Some(url) = server() else { return };
    let target = url.strip_prefix("http://").unwrap().to_owned();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ours = format!("http://{}", listener.local_addr().unwrap());
    let (hold, held) = watch::channel(false);
    let network = tokio::spawn(held_proxy(listener, target, held));

    other_device(&url, "una2").await;
    other_device(&url, "vic").await;
    let una = TestDaemon::start().await;
    let una_path = una.add("una2", "password", &url).await.unwrap();
    let vic = TestDaemon::start().await;
    let vic_path = vic.add("vic", "password", &ours).await.unwrap();
    una.wait_state(&una_path, state::CONNECTED).await;
    vic.wait_state(&vic_path, state::CONNECTED).await;
    let id = una.rooms(&una_path).await;
    let id = id.start_chat("@vic:localhost").await.unwrap();
    let room = matrix_sdk::ruma::RoomId::parse(&id).unwrap();
    vic.wait_room(&vic_path, &room, "the invitation", |_| true)
        .await;
    vic.rooms(&vic_path).await.join_room(&id).await.unwrap();
    una.wait_room(&una_path, &room, "Vic to join", |r| {
        number(r, "members") == 2
    })
    .await;

    // Started again, so that the account is no longer new.
    let mut vic = TestDaemon::start_on(vic.quit().await).await;
    let portal = Portal::default();
    let path = "/org/freedesktop/portal/desktop";
    vic.bus
        .object_server()
        .at(path, portal.clone())
        .await
        .unwrap();
    let name = "org.freedesktop.portal.Desktop";
    vic.bus.request_name(name).await.unwrap();
    vic.wait_state(&vic_path, state::CONNECTED).await;
    let told = |body: &str| {
        let calls = portal.0.lock().unwrap();
        let bodies = calls.iter().filter_map(|(_, n)| n.as_ref());
        bodies
            .filter(|n| n["body"].downcast_ref::<String>().unwrap() == body)
            .count()
    };

    let theirs = una.open(&una_path, &id).await;
    theirs.send("One", "", &[]).await.unwrap();
    wait_for("a notification", || async {
        (told("One") == 1).then_some(())
    })
    .await;

    // Another comes just as the new version takes over.
    let new = vic.replacement();
    theirs.send("Two", "", &[]).await.unwrap();
    vic.replaced_by(new).await;
    vic.wait_state(&vic_path, state::CONNECTED).await;
    wait_for("the second message's", || async {
        (told("2 new messages\nTwo") == 1).then_some(())
    })
    .await;
    // And without any coming, there is nothing new to tell.
    let new = vic.replacement();
    vic.replaced_by(new).await;
    vic.wait_state(&vic_path, state::CONNECTED).await;
    sleep(Duration::from_secs(3)).await;
    assert_eq!(portal.0.lock().unwrap().len(), 2, "each told once");
    // What the first one showed, this one takes away.
    let ours = vic.open(&vic_path, &id).await;
    wait_message(&ours, "Two", |_| true).await;
    ours.mark_read("").await.unwrap();
    wait_for("the notification to go", || async {
        let calls = portal.0.lock().unwrap();
        calls.iter().any(|(_, n)| n.is_none()).then_some(())
    })
    .await;

    // Not while a file is on its way.
    let file = vic.dir.path().join("large.bin");
    std::fs::write(&file, vec![7; 3_000_000]).unwrap();
    hold.send_replace(true);
    ours.send_file(file.to_str().unwrap(), "", "", &[], &Default::default())
        .await
        .unwrap();
    let new = vic.replacement();
    sleep(Duration::from_secs(5)).await;
    let daemon = vic.daemon().await;
    assert_eq!(daemon.version().await.unwrap(), "0.1.10");
    assert!(!daemon.step_aside(true).await.unwrap(), "it's sending");
    hold.send_replace(false);
    vic.replaced_by(new).await;
    let is_file = |i: &spoon_dbus::Dict| i.contains_key("filename");
    wait_message(&theirs, "", is_file).await;

    // Offline, a message waits, and is the next one's to send.
    vic.wait_state(&vic_path, state::CONNECTED).await;
    network.abort();
    let _ = network.await;
    vic.wait_state(&vic_path, state::OFFLINE).await;
    let ours = vic.open(&vic_path, &id).await;
    ours.send("Later", "", &[]).await.unwrap();
    let new = vic.replacement();
    vic.replaced_by(new).await;
    let address = vic.account(&vic_path).await.homeserver().await.unwrap();
    let address = address.strip_prefix("http://").unwrap();
    let listener = TcpListener::bind(address.trim_end_matches('/')).await;
    let target = url.strip_prefix("http://").unwrap().to_owned();
    let _network = tokio::spawn(proxy(listener.unwrap(), target));
    wait_for("the message to arrive once", || async {
        let (_, items) = theirs.get_items().await.unwrap();
        let count = |f: &dyn Fn(&&spoon_dbus::Dict) -> bool| items.iter().filter(f).count();
        let later = count(&|i| i.contains_key("body") && text(i, "body") == "Later");
        (later == 1 && count(&|i| is_file(i)) == 1).then_some(())
    })
    .await;
    sleep(Duration::from_secs(2)).await;
    let (_, items) = theirs.get_items().await.unwrap();
    let mine = items
        .iter()
        .filter(|i| is_file(i) || i.get("body").is_some());
    let mine = mine.filter(|i| is_file(i) || text(i, "body") == "Later");
    assert_eq!(mine.count(), 2, "nothing twice");
}
