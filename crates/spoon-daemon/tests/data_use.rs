//! How much the daemon downloads by itself. Nobody sees it happen, and on a
//! phone it costs money and the battery.

mod common;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{TestDaemon, number, other_device, server, text};
use futures_util::future::join_all;
use matrix_sdk::ruma::RoomId;
use matrix_sdk::ruma::events::room::message::RoomMessageEventContent;
use spoon_dbus::state;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use zbus::zvariant::OwnedObjectPath;

async fn signed_in(url: &str, user: &str) -> (TestDaemon, OwnedObjectPath) {
    let spoon = TestDaemon::start().await;
    let path = spoon.add(user, "password", url).await.unwrap();
    spoon.wait_state(&path, state::CONNECTED).await;
    (spoon, path)
}

const REFUSAL: &[u8] = b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\
    Content-Type: application/json\r\nContent-Length: 40\r\n\r\n\
    {\"errcode\":\"M_UNKNOWN_POS\",\"error\":\"No\"}";

/// Stands between the daemon and the server, and counts.
#[derive(Clone, Default)]
struct Meter {
    bytes: Arc<AtomicU64>,
    requests: Arc<Mutex<Vec<String>>>,
    /// Refuses every sync from now on.
    refusing: Arc<AtomicBool>,
}

impl Meter {
    /// Returns the address to use instead of the server's.
    async fn before(url: &str) -> (Self, String) {
        let to = url.trim_start_matches("http://").trim_end_matches('/');
        let (this, to) = (Self::default(), to.to_owned());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let meter = this.clone();
        tokio::spawn(async move {
            while let Ok((near, _)) = listener.accept().await {
                let far = TcpStream::connect(&to).await.unwrap();
                let (mut near_in, near_out) = near.into_split();
                let near_out = Arc::new(tokio::sync::Mutex::new(near_out));
                let (mut far_in, mut far_out) = far.into_split();
                let (up, back) = (meter.clone(), near_out.clone());
                tokio::spawn(async move {
                    let mut buffer = vec![0; 65536];
                    while let Ok(n @ 1..) = near_in.read(&mut buffer).await {
                        let head = String::from_utf8_lossy(&buffer[..n.min(400)]).into_owned();
                        let line = head.lines().next().unwrap_or_default();
                        if line.contains(" /_matrix/") {
                            up.requests.lock().unwrap().push(line.to_owned());
                        }
                        if up.refusing.load(Ordering::Relaxed) && line.contains("/sync") {
                            let _ = back.lock().await.write_all(REFUSAL).await;
                            break;
                        }
                        if far_out.write_all(&buffer[..n]).await.is_err() {
                            break;
                        }
                    }
                });
                let down = meter.clone();
                tokio::spawn(async move {
                    let mut buffer = vec![0; 65536];
                    while let Ok(n @ 1..) = far_in.read(&mut buffer).await {
                        down.bytes.fetch_add(n as u64, Ordering::Relaxed);
                        if near_out.lock().await.write_all(&buffer[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        (this, address)
    }

    /// Bytes, requests for older messages and those to sync, since last asked.
    fn take(&self) -> (u64, usize, usize) {
        let requests = std::mem::take(&mut *self.requests.lock().unwrap());
        let count = |what: &str| requests.iter().filter(|r| r.contains(what)).count();
        let bytes = self.bytes.swap(0, Ordering::Relaxed);
        (bytes, count("/messages?"), count("/sync"))
    }
}

/// In a busy room that the user is far behind in, only what's new is loaded.
#[tokio::test]
async fn a_busy_room_left_unread() {
    let Some(url) = server() else { return };
    let (meter, address) = Meter::before(&url).await;
    let kim = other_device(&url, "kim").await;
    other_device(&url, "lou").await;
    let (spoon, path) = signed_in(&address, "lou").await;
    let id = spoon.rooms(&path).await;
    let id = id
        .create_room("Busy", "", "", false, vec!["@kim:localhost"], "", false)
        .await
        .unwrap();
    let room_id = RoomId::parse(&id).unwrap();
    let theirs = kim.join_room_by_id(&room_id).await.unwrap();
    let say = async |count: usize| {
        for _ in 0..count.div_ceil(20) {
            let some = (0..count.min(20)).map(async |_| {
                let text = "Spoons, forks, and what to do with them. ".repeat(4);
                theirs.send(RoomMessageEventContent::text_plain(text)).await
            });
            for sent in join_all(some).await {
                sent.unwrap();
            }
        }
    };
    say(1).await;
    let room = spoon.open(&path, &id).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    room.mark_read("").await.unwrap();
    spoon
        .wait_room(&path, &room_id, "nothing unread", |r| {
            number(r, "unread") == 0
        })
        .await;
    let dir = spoon.dir.clone();
    spoon.quit().await;
    say(5000).await;
    meter.take();
    let spoon = TestDaemon::start_on(dir).await;
    tokio::time::sleep(Duration::from_secs(12)).await;
    let (bytes, older, syncs) = meter.take();
    println!("start: {bytes} bytes, {older} pages, {syncs} syncs");
    // Back to what was there before, or not much further.
    assert!(older <= 10, "{older}");
    let unread = async || {
        let rooms = spoon.rooms(&path).await.list_rooms().await.unwrap();
        number(
            rooms.iter().find(|r| text(r, "id") == id).unwrap(),
            "unread",
        )
    };
    let mut before = unread().await;
    println!("{before} unread");
    assert!(before > 500, "{before}");
    for i in 0..4 {
        say(4).await;
        tokio::time::sleep(Duration::from_secs(4)).await;
        let (bytes, older, syncs) = meter.take();
        let now = unread().await;
        println!("{i}: {bytes} bytes, {older} pages, {syncs} syncs, {now} unread");
        assert!(older <= 2, "{older}");
        assert!(bytes < 30_000, "{bytes}");
        assert_eq!(now, before + 4, "all of them are counted");
        before = now;
    }
}

/// Two on the same data would break it, whatever happened to the lock.
#[tokio::test]
async fn never_two_at_once() {
    let one = TestDaemon::start().await;
    let lock = one.dir.path().join("data/daemon.lock");
    std::fs::remove_file(lock).unwrap();
    let two = tokio::time::timeout(
        Duration::from_secs(5),
        TestDaemon::start_on(one.dir.clone()),
    );
    assert!(two.await.is_err(), "the other one waits");
    let dir = one.dir.clone();
    one.quit().await;
    TestDaemon::start_on(dir).await.quit().await;
}

/// If the server can be reached but syncing fails, that isn't tried all the time.
#[tokio::test]
async fn syncing_keeps_failing() {
    let Some(url) = server() else { return };
    let (meter, address) = Meter::before(&url).await;
    other_device(&url, "oda").await;
    let (spoon, path) = signed_in(&address, "oda").await;
    meter.refusing.store(true, Ordering::Relaxed);
    // Out of the request that's waiting for news.
    spoon
        .rooms(&path)
        .await
        .create_room("Any", "", "", false, vec![], "", false)
        .await
        .unwrap();
    spoon.wait_state(&path, state::OFFLINE).await;
    tokio::time::sleep(Duration::from_secs(30)).await;
    let (_, _, syncs) = meter.take();
    println!("{syncs} syncs");
    assert!(syncs < 40, "{syncs}");
    meter.refusing.store(false, Ordering::Relaxed);
    // It goes on by itself.
    let account = spoon.account(&path).await;
    let connected = async {
        while account.state().await.unwrap() != state::CONNECTED {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    };
    let soon = tokio::time::timeout(Duration::from_secs(90), connected);
    soon.await.unwrap();
}
