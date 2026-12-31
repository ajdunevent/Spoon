//! Two daemons talking to each other.

mod common;

use matrix_sdk::config::SyncSettings;
use matrix_sdk::ruma::api::client::receipt::create_receipt::v3::ReceiptType;
use matrix_sdk::ruma::events::receipt::ReceiptThread;
use matrix_sdk::ruma::events::room::message::RoomMessageEventContent;
use std::io::Read;
use std::time::{Duration, Instant};

use common::*;
use futures_util::StreamExt;
use spoon_dbus::{Dict, state, verification};
use tokio::time::timeout;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

async fn signed_in(url: &str, user: &str) -> (TestDaemon, OwnedObjectPath) {
    let spoon = TestDaemon::start().await;
    let path = spoon.add(user, "password", url).await.unwrap();
    spoon.wait_state(&path, state::CONNECTED).await;
    (spoon, path)
}

fn read(fd: zbus::zvariant::OwnedFd) -> Vec<u8> {
    let fd: std::os::fd::OwnedFd = fd.into();
    let mut bytes = Vec::new();
    std::fs::File::from(fd).read_to_end(&mut bytes).unwrap();
    bytes
}

#[tokio::test]
async fn an_encrypted_conversation() {
    let Some(url) = server() else { return };
    other_device(&url, "ann").await;
    let ben_elsewhere = other_device(&url, "ben").await;
    let picture = "mxc://localhost/ben".into();
    ben_elsewhere
        .account()
        .set_avatar_url(Some(picture))
        .await
        .unwrap();
    let (ann, ann_path) = signed_in(&url, "ann").await;
    let (ben, ben_path) = signed_in(&url, "ben").await;

    // Ann starts a chat; asking again finds the same one.
    let ann_rooms = ann.rooms(&ann_path).await;
    let id = ann_rooms.start_chat("@ben:localhost").await.unwrap();
    assert_eq!(ann_rooms.start_chat("@ben:localhost").await.unwrap(), id);
    let room_id = matrix_sdk::ruma::RoomId::parse(&id).unwrap();
    let invited = ben
        .wait_room(&ben_path, &room_id, "the invitation", |r| {
            text(r, "membership") == "invited"
        })
        .await;
    assert!(flag(&invited, "direct"));
    assert_eq!(text(&invited, "name"), "ann");
    ben.rooms(&ben_path).await.join_room(&id).await.unwrap();
    ann.wait_room(&ann_path, &room_id, "Ben to join", |r| {
        number(r, "members") == 2 && text(r, "encryption") == "encrypted"
    })
    .await;
    // The chat looks like the person in it.
    ann.wait_room(&ann_path, &room_id, "Ben's picture", |r| {
        text(r, "avatar") == "mxc://localhost/ben" && text(r, "person") == "@ben:localhost"
    })
    .await;
    let theirs = ben.open(&ben_path, &id).await;
    let ours = ann.open(&ann_path, &id).await;

    // Text, with its formatting made safe.
    ours.send("**Hello** <b>Ben</b> & co", "", &[])
        .await
        .unwrap();
    let hello = "**Hello** <b>Ben</b> & co";
    let got = wait_message(&theirs, hello, |_| true).await;
    assert_eq!(text(&got, "type"), "text");
    assert_eq!(text(&got, "markup"), "<b>Hello</b> <b>Ben</b> &amp; co");
    assert_eq!(text(&got, "sender"), "@ann:localhost");
    assert!(!flag(&got, "own"));
    let sent = wait_message(&ours, hello, |i| text(i, "state") == "sent").await;
    assert!(flag(&sent, "own"));
    assert_eq!(text(&sent, "id"), text(&got, "id"));

    // The list shows it, unread, until it's read; and Ann sees that it was.
    ben.wait_room(&ben_path, &room_id, "an unread message", |r| {
        number(r, "unread") == 1 && text(r, "preview") == hello
    })
    .await;
    theirs.mark_read("").await.unwrap();
    ben.wait_room(&ben_path, &room_id, "nothing unread", |r| {
        number(r, "unread") == 0
    })
    .await;
    let readers =
        |i: &Dict| -> Vec<(String, u64)> { i["readers"].try_clone().unwrap().try_into().unwrap() };
    let seen = wait_message(&ours, hello, |i| !readers(i).is_empty()).await;
    assert_eq!(readers(&seen)[0].0, "@ben:localhost");
    assert!(readers(&seen)[0].1 > 0);

    // A reply, a reaction, an edit, and a deletion.
    theirs.send("Hi Ann", text(&got, "id"), &[]).await.unwrap();
    let reply = wait_message(&ours, "Hi Ann", |i| !text(i, "reply-body").is_empty()).await;
    assert_eq!(text(&reply, "reply-body"), hello);
    assert_eq!(text(&reply, "reply-sender"), "ann");
    ours.react(text(&reply, "id"), "🥄").await.unwrap();
    let reactions = |i: &Dict| -> Vec<(String, u32, bool)> {
        i["reactions"].try_clone().unwrap().try_into().unwrap()
    };
    let liked = wait_message(&theirs, "Hi Ann", |i| {
        !reactions(i).is_empty() && text(i, "state") == "sent"
    })
    .await;
    assert_eq!(reactions(&liked), [("🥄".to_owned(), 1, false)]);
    // Which counts, on every device.
    let rooms = ann.rooms(&ann_path).await;
    rooms.count_emoji("👀").await.unwrap();
    rooms.count_emoji("👀").await.unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    while rooms.list_used_emoji().await.unwrap() != ["👀", "🥄"] {
        assert!(Instant::now() < end, "the emoji weren't counted");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // Pictures, too, but where no other app sees them.
    rooms.count_emoji("mxc://localhost/cat").await.unwrap();
    while rooms.list_used_emoji().await.unwrap() != ["👀", "mxc://localhost/cat", "🥄"] {
        assert!(Instant::now() < end, "the picture wasn't counted");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let who = liked["reacted"].try_clone().unwrap();
    let who: Vec<Vec<String>> = who.try_into().unwrap();
    assert_eq!(who.len(), 1);
    assert_eq!(who[0].len(), 1);
    assert!(flag(&liked, "editable"));
    theirs
        .edit(text(&liked, "id"), "Hi there", &[])
        .await
        .unwrap();
    let edited = wait_message(&ours, "Hi there", |i| flag(i, "edited")).await;
    assert!(!flag(&edited, "editable"));
    theirs.delete(text(&liked, "id")).await.unwrap();
    wait_message(&ours, "Message deleted", |i| text(i, "type") == "deleted").await;

    // Mentioning someone: a link, and they're told it's for them.
    let who = [("@ben".to_owned(), "@ben:localhost".to_owned())];
    ours.send("ping @ben!", "", &who).await.unwrap();
    let ping = wait_message(&theirs, "ping @ben!", |i| flag(i, "mention")).await;
    assert_eq!(
        text(&ping, "markup"),
        "ping <a href=\"https://matrix.to/#/@ben:localhost\">@ben</a>!"
    );

    // Not as Markdown: just as it's written, but for the people in it.
    let daemon = ann.daemon().await;
    daemon.set_markdown(false).await.unwrap();
    ours.send("2 * 3 * 4 <_x_>\n||no||", "", &[]).await.unwrap();
    let plain = wait_message(&theirs, "2 * 3 * 4 <_x_>\n||no||", |_| true).await;
    let markup = text(&plain, "markup");
    assert!(
        markup.is_empty() || markup == "2 * 3 * 4 &lt;_x_&gt;\n||no||",
        "{markup}"
    );
    ours.send("*you* @ben", "", &who).await.unwrap();
    let plain = wait_message(&theirs, "*you* @ben", |i| flag(i, "mention")).await;
    assert_eq!(
        text(&plain, "markup"),
        "*you* <a href=\"https://matrix.to/#/@ben:localhost\">@ben</a>"
    );
    daemon.set_markdown(true).await.unwrap();

    // Typing.
    let list = ben.rooms(&ben_path).await;
    let mut signals = list.receive_typing_changed().await.unwrap();
    ours.set_typing(true).await.unwrap();
    let signal = signals.next().await.unwrap();
    let args = signal.args().unwrap();
    assert_eq!(args.room, room_id.as_str());
    assert_eq!(args.users, ["@ann:localhost"]);

    // A file arrives as it was sent, and is never on disk in the clear.
    let content: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
    let file = ann.dir.path().join("spoon drawing.bin");
    std::fs::write(&file, &content).unwrap();
    ours.send_file(file.to_str().unwrap(), "", "", &[], &Dict::new())
        .await
        .unwrap();
    let is_file = |i: &Dict| i.contains_key("filename") && text(i, "state") == "sent";
    let got = wait_message(&theirs, "", is_file).await;
    assert_eq!(text(&got, "type"), "file");
    assert_eq!(text(&got, "filename"), "spoon drawing.bin");
    assert_eq!(number(&got, "size"), 100_000);
    let received = theirs.get_media(text(&got, "id"), false).await.unwrap();
    assert!(read(received) == content);
    let stored = walk(&ben.dir.path().join("data"));
    assert!(stored.iter().any(|(_, bytes)| bytes.len() > 100_000));
    for (path, bytes) in stored {
        assert!(!contains(&bytes, &content[..64]), "{path} has the file");
        assert!(!contains(&bytes, b"Hi there"), "{path} has a message");
    }

    // Members, with the one who made the room first.
    let members = theirs.get_members().await.unwrap();
    let ids: Vec<_> = members.iter().map(|m| text(m, "id")).collect();
    assert_eq!(ids, ["@ann:localhost", "@ben:localhost"]);

    let member = theirs.get_member("@ann:localhost").await.unwrap();
    assert_eq!(text(&member, "name"), "ann");
    assert!(!flag(&member, "verified"));

    // Ben and Ann verify each other by comparing emojis.
    let (one, two) = (
        ann.encryption(&ann_path).await,
        ben.encryption(&ben_path).await,
    );
    one.start_verification("@ben:localhost").await.unwrap();
    wait_for("Ann's request", || async {
        (two.verification().await.unwrap() == verification::REQUESTED).then_some(())
    })
    .await;
    assert_eq!(
        two.get_verification_partner().await.unwrap(),
        "@ann:localhost"
    );
    assert_eq!(
        one.get_verification_partner().await.unwrap(),
        "@ben:localhost"
    );
    two.accept_verification().await.unwrap();
    for side in [&one, &two] {
        wait_for("the choice of a way", || async {
            (side.verification().await.unwrap() == verification::CHOOSE).then_some(())
        })
        .await;
        assert!(side.can_scan().await.unwrap());
        assert!(side.qr().await.unwrap().0 > 20);
    }
    assert!(two.scan(b"MATRIX, or not").await.is_err());
    two.compare_emojis().await.unwrap();
    for side in [&one, &two] {
        wait_for("emojis", || async {
            (side.verification().await.unwrap() == verification::COMPARE).then_some(())
        })
        .await;
    }
    assert_eq!(one.emojis().await.unwrap(), two.emojis().await.unwrap());
    one.confirm_verification(true).await.unwrap();
    two.confirm_verification(true).await.unwrap();
    for side in [&one, &two] {
        wait_for("the verification to finish", || async {
            (side.verification().await.unwrap() == verification::DONE).then_some(())
        })
        .await;
    }
    for (room, who) in [(&ours, "@ben:localhost"), (&theirs, "@ann:localhost")] {
        let them = room.get_member(who).await.unwrap();
        assert!(flag(&them, "verified"), "{who}");
    }

    // A link to a message, and reporting it.
    let got = wait_message(&theirs, hello, |_| true).await;
    let link = theirs.get_link(text(&got, "id")).await.unwrap();
    assert!(link.starts_with("https://matrix.to/#/"), "{link}");
    assert!(link.contains(&text(&got, "id")[1..]), "{link}");
    theirs
        .report(text(&got, "id"), "Not a spoon")
        .await
        .unwrap();
    let reported = theirs.list_reported().await.unwrap();
    assert_eq!(reported, [text(&got, "id")]);

    // Closed rooms leave the bus; what was said is still there after.
    ben.rooms(&ben_path).await.close_room(&id).await.unwrap();
    assert!(theirs.get_items().await.is_err());
    let theirs = ben.open(&ben_path, &id).await;
    wait_message(&theirs, hello, |_| true).await;
}

fn walk(dir: &std::path::Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push((path.display().to_string(), std::fs::read(&path).unwrap()));
        }
    }
    out
}

fn contains(all: &[u8], part: &[u8]) -> bool {
    all.windows(part.len()).any(|w| w == part)
}

/// The changes a window is told about add up to what it would get by asking.
#[tokio::test]
async fn changes_add_up() {
    let Some(url) = server() else { return };
    other_device(&url, "cat").await;
    let (cat, path) = signed_in(&url, "cat").await;
    let rooms = cat.rooms(&path).await;
    let id = rooms
        .create_room("Notes", "", "", false, vec![], "", false)
        .await
        .unwrap();
    let room = cat.open(&path, &id).await;
    // Read all the while: a full queue holds up everything else on the bus.
    let mut stream = room.receive_items_changed().await.unwrap();
    let (tx, mut signals) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(signal) = stream.next().await {
            let _ = tx.send(signal);
        }
    });
    let (mut serial, mut items) = room.get_items().await.unwrap();
    for i in 0..60 {
        room.send(&format!("note {i}"), "", &[]).await.unwrap();
    }
    let last = wait_message(&room, "note 59", |i| text(i, "state") == "sent").await;
    room.react(text(&last, "id"), "👍").await.unwrap();
    let second = wait_message(&room, "note 58", |i| text(i, "state") == "sent").await;
    room.delete(text(&second, "id")).await.unwrap();
    wait_message(&room, "Message deleted", |i| text(i, "state") == "sent").await;

    let same = |a: &[Dict], b: &[Dict]| format!("{a:?}").len() == format!("{b:?}").len() && a == b;
    timeout(Duration::from_secs(20), async {
        loop {
            let (now, want) = room.get_items().await.unwrap();
            while serial < now {
                let signal = signals.recv().await.unwrap();
                let args = signal.args().unwrap();
                if args.serial <= serial {
                    continue;
                }
                assert_eq!(args.serial, serial + 1, "no change is missing");
                serial = args.serial;
                for (at, gone, new) in args.splices {
                    let at = at as usize;
                    items.splice(at..at + gone as usize, new);
                }
            }
            if serial == now {
                assert!(same(&items, &want));
                let texts = want.iter().filter(|i| text(i, "kind") == "message");
                assert_eq!(texts.count(), 60);
                return;
            }
        }
    })
    .await
    .expect("the changes arrive");
}

/// A second device gets old messages with the recovery key, or by comparing
/// emojis with the first.
#[tokio::test]
async fn a_new_device_reads_old_messages() {
    let Some(url) = server() else { return };
    other_device(&url, "dot").await;
    let (first, first_path) = signed_in(&url, "dot").await;
    let one = first.encryption(&first_path).await;
    wait_for("the first device to trust itself", || async {
        one.verified().await.unwrap().then_some(())
    })
    .await;
    wait_for("recovery to be known", || async {
        (one.recovery().await.unwrap() == "disabled").then_some(())
    })
    .await;
    let id = first
        .rooms(&first_path)
        .await
        .create_room("Secrets", "", "", true, vec![], "", false)
        .await
        .unwrap();
    let room = first.open(&first_path, &id).await;
    room.send("the old secret", "", &[]).await.unwrap();
    wait_message(&room, "the old secret", |i| text(i, "state") == "sent").await;
    let key = one.enable_recovery().await.unwrap();
    assert!(one.enable_recovery().await.is_err(), "only once");

    // With the key.
    let (second, second_path) = signed_in(&url, "dot").await;
    let two = second.encryption(&second_path).await;
    wait_for("recovery to be needed", || async {
        (two.recovery().await.unwrap() == "incomplete").then_some(())
    })
    .await;
    assert!(!two.verified().await.unwrap());
    let room = second.open(&second_path, &id).await;
    wait_message(&room, "Verify this device to read this message", |_| true).await;
    assert!(two.recover("not the key").await.is_err());
    two.recover(&key).await.unwrap();
    wait_message(&room, "the old secret", |_| true).await;
    wait_for("the second device to be trusted", || async {
        two.verified().await.unwrap().then_some(())
    })
    .await;

    // With a file.
    let (file, count) = one.export_keys("open sesame").await.unwrap();
    assert!(count >= 1);
    let mut said = String::new();
    std::fs::File::from(std::os::fd::OwnedFd::from(file))
        .read_to_string(&mut said)
        .unwrap();
    assert!(said.starts_with("-----BEGIN MEGOLM SESSION DATA-----"));
    let place = tempfile::tempdir().unwrap();
    let place = place.path().join("keys.txt");
    std::fs::write(&place, said).unwrap();
    let place = place.to_str().unwrap();
    let (other, other_path) = signed_in(&url, "dot").await;
    let another = other.encryption(&other_path).await;
    let room = other.open(&other_path, &id).await;
    wait_message(&room, "Verify this device to read this message", |_| true).await;
    let wrong = another.import_keys(place, "open barley").await;
    assert!(wrong.unwrap_err().to_string().contains("passphrase"));
    let nothing = another.import_keys("/etc/hostname", "open sesame").await;
    assert!(
        nothing
            .unwrap_err()
            .to_string()
            .contains("no encryption keys")
    );
    assert_eq!(
        another.import_keys(place, "open sesame").await.unwrap(),
        (count, count)
    );
    wait_message(&room, "the old secret", |_| true).await;
    assert_eq!(
        another.import_keys(place, "open sesame").await.unwrap(),
        (0, count)
    );
    other.quit().await;

    // By comparing emojis.
    let (third, third_path) = signed_in(&url, "dot").await;
    let three = third.encryption(&third_path).await;
    three.start_verification("").await.unwrap();
    wait_for("the request", || async {
        (one.verification().await.unwrap() == verification::REQUESTED).then_some(())
    })
    .await;
    one.accept_verification().await.unwrap();
    for device in [&one, &three] {
        wait_for("the choice of a way", || async {
            (device.verification().await.unwrap() == verification::CHOOSE).then_some(())
        })
        .await;
    }
    three.compare_emojis().await.unwrap();
    for device in [&one, &three] {
        wait_for("emojis", || async {
            (device.verification().await.unwrap() == verification::COMPARE).then_some(())
        })
        .await;
    }
    let emojis = one.emojis().await.unwrap();
    assert_eq!(emojis.len(), 7);
    assert_eq!(emojis, three.emojis().await.unwrap());
    one.confirm_verification(true).await.unwrap();
    three.confirm_verification(true).await.unwrap();
    wait_for("the third device to be trusted", || async {
        three.verified().await.unwrap().then_some(())
    })
    .await;
    let room = third.open(&third_path, &id).await;
    wait_message(&room, "the old secret", |_| true).await;

    // One at a time.
    wait_for("the first device to be done", || async {
        (one.verification().await.unwrap() == verification::DONE).then_some(())
    })
    .await;

    // By a code: the new device scans the old one's.
    let (fourth, fourth_path) = signed_in(&url, "dot").await;
    let four = fourth.encryption(&fourth_path).await;
    four.start_verification("").await.unwrap();
    wait_for("the request", || async {
        (one.verification().await.unwrap() == verification::REQUESTED).then_some(())
    })
    .await;
    one.accept_verification().await.unwrap();
    for device in [&one, &four] {
        wait_for("the choice of a way", || async {
            (device.verification().await.unwrap() == verification::CHOOSE).then_some(())
        })
        .await;
    }
    let (width, squares) = one.qr().await.unwrap();
    four.scan(&read_code(width as usize, &squares))
        .await
        .unwrap();
    wait_for("the old device to hear of it", || async {
        (one.verification().await.unwrap() == verification::SCANNED).then_some(())
    })
    .await;
    one.confirm_verification(true).await.unwrap();
    for device in [&one, &four] {
        wait_for("the end", || async {
            (device.verification().await.unwrap() == verification::DONE).then_some(())
        })
        .await;
    }
    wait_for("the fourth device to be trusted", || async {
        four.verified().await.unwrap().then_some(())
    })
    .await;
}

/// What a camera would make of a code on the screen.
fn read_code(width: usize, squares: &[u8]) -> Vec<u8> {
    let (edge, size) = (4, 5);
    let side = (width + 2 * edge) * size;
    let mut picture = rqrr::PreparedImage::prepare_from_greyscale(side, side, |x, y| {
        let (x, y) = ((x / size).checked_sub(edge), (y / size).checked_sub(edge));
        match (x, y) {
            (Some(x), Some(y)) if x < width && y < width && squares[y * width + x] == 1 => 0,
            _ => 255,
        }
    });
    let mut said = Vec::new();
    picture.detect_grids()[0].decode_to(&mut said).unwrap();
    said
}

#[tokio::test]
async fn notifications_come_and_go() {
    let Some(url) = server() else { return };
    let eva_elsewhere = other_device(&url, "eva").await;
    let square = include_bytes!("common/square.png");
    eva_elsewhere
        .account()
        .upload_avatar(&mime::IMAGE_PNG, square.to_vec())
        .await
        .unwrap();
    let fin_elsewhere = other_device(&url, "fin").await;
    let (eva, eva_path) = signed_in(&url, "eva").await;
    let (fin, fin_path) = signed_in(&url, "fin").await;
    let id = eva
        .rooms(&eva_path)
        .await
        .start_chat("@fin:localhost")
        .await
        .unwrap();
    let room_id = matrix_sdk::ruma::RoomId::parse(&id).unwrap();
    fin.wait_room(&fin_path, &room_id, "the invitation", |_| true)
        .await;
    fin.rooms(&fin_path).await.join_room(&id).await.unwrap();
    eva.wait_room(&eva_path, &room_id, "Fin to join", |r| {
        number(r, "members") == 2
    })
    .await;

    // Started again, so that the account is no longer new.
    let fin = TestDaemon::start_on(fin.quit().await).await;
    let portal = Portal::default();
    let server = fin.bus.object_server();
    server
        .at("/org/freedesktop/portal/desktop", portal.clone())
        .await
        .unwrap();
    fin.bus
        .request_name("org.freedesktop.portal.Desktop")
        .await
        .unwrap();
    fin.wait_state(&fin_path, state::CONNECTED).await;

    let ours = eva.open(&eva_path, &id).await;
    ours.send("Dinner?", "", &[]).await.unwrap();
    let shown = wait_for("a notification", || async {
        portal
            .0
            .lock()
            .unwrap()
            .pop()
            .and_then(|(id, n)| Some((id, n?)))
    })
    .await;
    let field = |key: &str| shown.1[key].downcast_ref::<String>().unwrap();
    assert_eq!(field("title"), "eva");
    assert_eq!(field("body"), "Dinner?");
    let icon: zbus::zvariant::Structure = shown.1["icon"].downcast_ref().unwrap();
    assert_eq!(icon.signature().to_string(), "(sv)");
    assert_eq!(icon.fields()[0], "bytes".into());
    let zbus::zvariant::Value::Value(bytes) = &icon.fields()[1] else {
        panic!("not a variant");
    };
    let bytes = Vec::<u8>::try_from(bytes.try_clone().unwrap()).unwrap();
    assert!(bytes.starts_with(b"\x89PNG"));
    assert_eq!(field("default-action"), "app.open-room");
    assert!(shown.1.contains_key("buttons"));

    // Read: it goes.
    let theirs = fin.open(&fin_path, &id).await;
    wait_message(&theirs, "Dinner?", |_| true).await;
    theirs.mark_read("").await.unwrap();
    wait_for("the notification to go", || async {
        let calls = portal.0.lock().unwrap();
        calls
            .iter()
            .any(|(i, n)| *i == shown.0 && n.is_none())
            .then_some(())
    })
    .await;

    // Not what it says, if that's how the user wants it.
    let daemon = fin.daemon().await;
    daemon.set_hide_content(true).await.unwrap();
    theirs.set_urgent(true).await.unwrap();
    ours.send("Surprise party", "", &[]).await.unwrap();
    let shown = wait_for("a discreet one", || async {
        portal.0.lock().unwrap().pop().and_then(|(_, n)| n)
    })
    .await;
    let body = shown["body"].downcast_ref::<String>().unwrap();
    assert_eq!(body, "1 new message");
    let priority = shown["priority"].downcast_ref::<String>().unwrap();
    assert_eq!(priority, "urgent", "in spite of Do Not Disturb");
    wait_message(&theirs, "Surprise party", |_| true).await;
    theirs.mark_read("").await.unwrap();
    wait_for("it to go", || async {
        let calls = portal.0.lock().unwrap();
        calls.iter().any(|(_, n)| n.is_none()).then_some(())
    })
    .await;

    // Read while there was no daemon, which had been killed.
    ours.send("Never mind", "", &[]).await.unwrap();
    let shown = wait_for("another", || async {
        portal.0.lock().unwrap().pop().filter(|(_, n)| n.is_some())
    })
    .await;
    let dir = fin.killed().await;
    let last = wait_message(&ours, "Never mind", |i| text(i, "state") == "sent").await;
    fin_elsewhere.sync_once(SyncSettings::new()).await.unwrap();
    let there = fin_elsewhere.get_room(&room_id).unwrap();
    let last = matrix_sdk::ruma::EventId::parse(text(&last, "id")).unwrap();
    let (kind, thread) = (ReceiptType::Read, ReceiptThread::Unthreaded);
    there.send_single_receipt(kind, thread, last).await.unwrap();
    let fin = TestDaemon::start_on(dir).await;
    let portal = Portal::default();
    let server = fin.bus.object_server();
    let path = "/org/freedesktop/portal/desktop";
    server.at(path, portal.clone()).await.unwrap();
    let name = "org.freedesktop.portal.Desktop";
    fin.bus.request_name(name).await.unwrap();
    wait_for("it to go all the same", || async {
        let calls = portal.0.lock().unwrap();
        let gone = calls.iter().any(|(id, n)| *id == shown.0 && n.is_none());
        gone.then_some(())
    })
    .await;
    let daemon = fin.daemon().await;
    let theirs = fin.open(&fin_path, &id).await;

    // In front of the user: none.
    portal.0.lock().unwrap().clear();
    fin.bus.request_name(spoon_dbus::APP_ID).await.unwrap();
    daemon.set_viewing(&fin_path, &id).await.unwrap();
    ours.send("Hello?", "", &[]).await.unwrap();
    wait_message(&theirs, "Hello?", |_| true).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(portal.0.lock().unwrap().is_empty());

    // With another account, they say which one it's for. Quitting takes back
    // what still shows.
    other_device(&url, "flo").await;
    fin.add("flo", "password", &url).await.unwrap();
    daemon.set_viewing(&fin_path, "").await.unwrap();
    ours.send("Anyone?", "", &[]).await.unwrap();
    let shown = wait_for("one more", || async { portal.0.lock().unwrap().pop() }).await;
    let body = shown.1.as_ref().unwrap()["body"].downcast_ref::<String>();
    assert!(body.unwrap().ends_with("\n@fin:localhost"));
    daemon.quit().await.unwrap();
    wait_for("it to go with Spoon", || async {
        let calls = portal.0.lock().unwrap();
        let gone = calls.iter().any(|(id, n)| *id == shown.0 && n.is_none());
        gone.then_some(())
    })
    .await;
}

/// A reply counts as a mention, also from apps that don't say it is one, and
/// never twice.
#[tokio::test]
async fn replies_are_mentions() {
    let Some(url) = server() else { return };
    let elsewhere = other_device(&url, "pia").await;
    let quin = other_device(&url, "quin").await;
    let (pia, path) = signed_in(&url, "pia").await;
    let rooms = pia.rooms(&path).await;
    let id = rooms
        .create_room("Replies", "", "", false, vec!["@quin:localhost"], "", false)
        .await
        .unwrap();
    let room_id = matrix_sdk::ruma::RoomId::parse(&id).unwrap();
    quin.join_room_by_id(&room_id).await.unwrap();
    pia.wait_room(&path, &room_id, "Quin", |r| number(r, "members") == 2)
        .await;
    let room = pia.open(&path, &id).await;
    room.send("mine", "", &[]).await.unwrap();
    let mine = wait_message(&room, "mine", |i| text(i, "state") == "sent").await;
    let mine = text(&mine, "id").to_owned();
    let say = async |body: &str, to: &str, mentions: bool| {
        let mut content = serde_json::json!({ "msgtype": "m.text", "body": body });
        if !to.is_empty() {
            content["m.relates_to"] = serde_json::json!({ "m.in_reply_to": { "event_id": to } });
        }
        let who: &[&str] = if mentions { &["@pia:localhost"] } else { &[] };
        content["m.mentions"] = serde_json::json!({ "user_ids": who });
        let request =
            matrix_sdk::ruma::api::client::message::send_message_event::v3::Request::new_raw(
                room_id.clone(),
                body.into(),
                "m.room.message".into(),
                matrix_sdk::ruma::serde::Raw::new(&content)
                    .unwrap()
                    .cast_unchecked(),
            );
        quin.send(request).await.unwrap().event_id.to_string()
    };
    // What the room has once that's there and all is counted.
    let has = async |body: &str, unread: u64, mentions: u64| {
        pia.wait_room(&path, &room_id, body, |r| {
            text(r, "preview").ends_with(body)
                && number(r, "unread") == unread
                && number(r, "mentions") == mentions
        })
        .await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        let list = rooms.list_rooms().await.unwrap();
        let now = find(&list, &room_id).unwrap();
        assert_eq!(number(now, "unread"), unread, "after {body}");
        assert_eq!(number(now, "mentions"), mentions, "after {body}");
    };
    rooms.set_notify(&id, "mentions").await.unwrap();
    let theirs = say("one", "", false).await;
    has("one", 0, 0).await;
    say("two", &theirs, false).await;
    has("two", 0, 0).await;
    say("three", &mine, false).await;
    has("three", 1, 1).await;
    say("four", &mine, true).await;
    has("four", 2, 2).await;
    let three = wait_message(&room, "three", |_| true).await;
    assert!(flag(&three, "mention"));
    room.mark_read("").await.unwrap();
    has("four", 0, 0).await;
    say("five", "", false).await;
    has("five", 0, 0).await;

    // With everything on, it's one all the same.
    room.mark_read("").await.unwrap();
    rooms.set_notify(&id, "all").await.unwrap();
    say("six", &mine, false).await;
    has("six", 1, 1).await;
    room.mark_read("").await.unwrap();
    has("six", 0, 0).await;

    // Read on another device, while something newer is still unread.
    rooms.set_notify(&id, "mentions").await.unwrap();
    let eight = say("eight", &mine, false).await;
    has("eight", 1, 1).await;
    say("nine", "", false).await;
    has("nine", 1, 1).await;
    elsewhere.sync_once(SyncSettings::new()).await.unwrap();
    let there = elsewhere.get_room(&room_id).unwrap();
    let eight = matrix_sdk::ruma::EventId::parse(eight).unwrap();
    let (kind, thread) = (ReceiptType::Read, ReceiptThread::Unthreaded);
    there
        .send_single_receipt(kind, thread, eight)
        .await
        .unwrap();
    has("nine", 0, 0).await;
    say("ten", &mine, false).await;
    has("ten", 1, 1).await;

    rooms.set_notify(&id, "mute").await.unwrap();
    room.mark_read("").await.unwrap();
    say("seven", &mine, false).await;
    has("seven", 0, 0).await;

    // A sticker says who it's for, too.
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("cat.png");
    image::RgbImage::new(20, 20).save(&file).unwrap();
    room.add_picture("", "cat", file.to_str().unwrap())
        .await
        .unwrap();
    let cat = wait_for("the picture", || async {
        let packs = room.list_own_packs().await.unwrap();
        packs.first()?.pictures.first().map(|(_, uri)| uri.clone())
    })
    .await;
    room.send_sticker(&cat, &theirs).await.unwrap();
    let sent = wait_message(&room, "", |i| {
        i.contains_key("type") && text(i, "type") == "sticker" && text(i, "state") == "sent"
    })
    .await;
    assert_eq!(text(&sent, "reply-to"), theirs);
    let sent = matrix_sdk::ruma::EventId::parse(text(&sent, "id")).unwrap();
    let there = quin.get_room(&room_id).unwrap();
    let event = there.event(&sent, None).await.unwrap();
    let content = event.raw().get_field::<serde_json::Value>("content");
    let content = content.unwrap().unwrap();
    assert_eq!(content["m.mentions"]["user_ids"][0], "@quin:localhost");
}

/// Only those who may can encrypt a room, and then it is.
#[tokio::test]
async fn encrypting_a_room() {
    let Some(url) = server() else { return };
    other_device(&url, "ivy").await;
    let jon_elsewhere = other_device(&url, "jon").await;
    let (ivy, ivy_path) = signed_in(&url, "ivy").await;
    let (jon, jon_path) = signed_in(&url, "jon").await;
    let id = ivy
        .rooms(&ivy_path)
        .await
        .create_room("Open", "", "", false, vec!["@jon:localhost"], "", false)
        .await
        .unwrap();
    let room_id = matrix_sdk::ruma::RoomId::parse(&id).unwrap();
    jon.wait_room(&jon_path, &room_id, "the invitation", |_| true)
        .await;
    jon.rooms(&jon_path).await.join_room(&id).await.unwrap();
    ivy.wait_room(&ivy_path, &room_id, "Jon to join", |r| {
        number(r, "members") == 2
    })
    .await;
    let ours = ivy.open(&ivy_path, &id).await;
    let theirs = jon.open(&jon_path, &id).await;
    assert!(ours.can_encrypt().await.unwrap());
    assert!(!theirs.can_encrypt().await.unwrap(), "not an admin");
    assert!(theirs.enable_encryption().await.is_err());

    theirs.send("out loud", "", &[]).await.unwrap();
    wait_message(&ours, "out loud", |_| true).await;
    ours.enable_encryption().await.unwrap();
    for (spoon, path) in [(&ivy, &ivy_path), (&jon, &jon_path)] {
        spoon
            .wait_room(path, &room_id, "encryption", |r| {
                text(r, "encryption") == "encrypted"
            })
            .await;
    }
    assert!(!ours.can_encrypt().await.unwrap(), "only once");
    theirs.send("in secret", "", &[]).await.unwrap();
    let got = wait_message(&ours, "in secret", |_| true).await;
    assert_ne!(text(&got, "shield"), "Not encrypted");
    // What was said before isn't suspicious, what's in the clear now is.
    let old = wait_message(&ours, "out loud", |_| true).await;
    assert_eq!(text(&old, "shield"), "");
    ivy.rooms(&ivy_path).await.close_room(&id).await.unwrap();
    let ours = ivy.open(&ivy_path, &id).await;
    let old = wait_message(&ours, "out loud", |_| true).await;
    assert_eq!(text(&old, "shield"), "");
    let content = serde_json::json!({"msgtype": "m.text", "body": "oops"});
    jon_elsewhere.join_room_by_id(&room_id).await.unwrap();
    jon_elsewhere
        .send(
            matrix_sdk::ruma::api::client::message::send_message_event::v3::Request::new_raw(
                room_id.clone(),
                "oops".into(),
                "m.room.message".into(),
                matrix_sdk::ruma::serde::Raw::new(&content)
                    .unwrap()
                    .cast_unchecked(),
            ),
        )
        .await
        .unwrap();
    wait_message(&ours, "oops", |i| text(i, "shield") == "Not encrypted").await;
}

/// Only verified devices can read what's sent, unless others are let in.
#[tokio::test]
async fn unverified_devices_are_left_out() {
    let Some(url) = server() else { return };
    other_device(&url, "una").await;
    // Never verified, unlike the device that signs in after it.
    let vic_elsewhere = other_device(&url, "vic").await;
    let (una, una_path) = signed_in(&url, "una").await;
    let (vic, vic_path) = signed_in(&url, "vic").await;
    let rooms = una.rooms(&una_path).await;
    let id = rooms.start_chat("@vic:localhost").await.unwrap();
    let room_id = matrix_sdk::ruma::RoomId::parse(&id).unwrap();
    vic.wait_room(&vic_path, &room_id, "the invitation", |_| true)
        .await;
    vic.rooms(&vic_path).await.join_room(&id).await.unwrap();
    una.wait_room(&una_path, &room_id, "Vic to join", |r| {
        number(r, "members") == 2 && text(r, "encryption") == "encrypted"
    })
    .await;
    let theirs = vic.open(&vic_path, &id).await;
    // Whether the unverified device can read a message.
    let reads = async |body: &str| {
        let got = wait_message(&theirs, body, |_| true).await;
        let event = matrix_sdk::ruma::EventId::parse(text(&got, "id")).unwrap();
        // The key comes with a sync of its own.
        for _ in 0..20 {
            let now = SyncSettings::new().timeout(Duration::from_millis(100));
            vic_elsewhere.sync_once(now).await.unwrap();
            if let Some(room) = vic_elsewhere.get_room(&room_id)
                && let Ok(event) = room.event(&event, None).await
                && !event.kind.is_utd()
            {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    };
    let account = una.account(&una_path).await;
    assert!(account.get_verified_only().await.unwrap());
    let send = async |body: &str| {
        let ours = una.open(&una_path, &id).await;
        ours.send(body, "", &[]).await.unwrap();
        wait_message(&ours, body, |i| text(i, "state") == "sent").await;
    };
    send("only for the verified").await;
    assert!(!reads("only for the verified").await);

    let daemon = una.daemon().await;
    let started = std::time::Instant::now();
    daemon.set_verified_only(&una_path, false).await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "nothing lingers"
    );
    assert!(!account.get_verified_only().await.unwrap());
    send("for all").await;
    assert!(reads("for all").await);

    // Not for those who had been let in, either.
    daemon.set_verified_only(&una_path, true).await.unwrap();
    send("only for the verified again").await;
    assert!(!reads("only for the verified again").await);

    // What such a device sends still shows, and that it's from one.
    let content = RoomMessageEventContent::text_plain("from who knows");
    let room = vic_elsewhere.get_room(&room_id).unwrap();
    room.send(content).await.unwrap();
    let ours = una.open(&una_path, &id).await;
    wait_message(&ours, "from who knows", |i| flag(i, "unverified")).await;
    theirs.send("from Vic", "", &[]).await.unwrap();
    wait_message(&ours, "from Vic", |i| !flag(i, "unverified")).await;
}

/// Opens where the user left off, however long ago, and goes on from there.
#[tokio::test]
async fn opening_at_the_last_read_message() {
    let Some(url) = server() else { return };
    other_device(&url, "gus").await;
    let hal = other_device(&url, "hal").await;
    let (gus, path) = signed_in(&url, "gus").await;
    let rooms = gus.rooms(&path).await;
    let id = rooms
        .create_room("Busy", "", "", false, vec!["@hal:localhost"], "", false)
        .await
        .unwrap();
    let room_id = matrix_sdk::ruma::RoomId::parse(&id).unwrap();
    let theirs = hal.join_room_by_id(&room_id).await.unwrap();
    let say = async |from: usize, to: usize| {
        use matrix_sdk::ruma::events::room::message::RoomMessageEventContent;
        for i in from..to {
            let text = RoomMessageEventContent::text_plain(format!("m{i}"));
            theirs.send(text).await.unwrap();
        }
    };
    say(0, 10).await;
    let room = gus.open(&path, &id).await;
    wait_message(&room, "m9", |_| true).await;
    room.mark_read("").await.unwrap();
    gus.wait_room(&path, &room_id, "nothing unread", |r| {
        number(r, "unread") == 0
    })
    .await;
    // Nothing new: the end.
    assert_eq!(room.show("read").await.unwrap(), (String::new(), true));
    rooms.close_room(&id).await.unwrap();

    let place = async |room: &spoon_dbus::RoomProxy<'_>, id: &str| {
        let (_, items) = room.get_items().await.unwrap();
        let at = items
            .iter()
            .position(|i| i.contains_key("id") && text(i, "id") == id);
        (at.expect("the message is there"), items)
    };
    let next = |items: &[Dict], at: usize| {
        let mut rest = items[at + 1..]
            .iter()
            .filter(|i| text(i, "kind") == "message");
        text(rest.next().unwrap(), "body").to_owned()
    };

    // A little.
    say(10, 90).await;
    gus.wait_room(&path, &room_id, "new messages", |r| {
        number(r, "unread") > 0 && text(r, "preview").ends_with("m89")
    })
    .await;
    let room = gus.open(&path, &id).await;
    let (at, live) = room.show("read").await.unwrap();
    assert!(live, "near enough to load everything since");
    let (index, items) = place(&room, &at).await;
    assert_eq!(text(&items[index], "body"), "m9");
    assert_eq!(next(&items, index), "m10");
    // Reading on moves the place.
    let m30 = wait_message(&room, "m30", |_| true).await;
    room.mark_read(text(&m30, "id")).await.unwrap();
    rooms.close_room(&id).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let room = gus.open(&path, &id).await;
    let (at, _) = room.show("read").await.unwrap();
    assert_eq!(at, text(&m30, "id"));
    rooms.close_room(&id).await.unwrap();

    // A lot.
    say(90, 620).await;
    gus.wait_room(&path, &room_id, "many messages", |r| {
        text(r, "preview").ends_with("m619")
    })
    .await;
    let room = gus.open(&path, &id).await;
    let (at, live) = room.show("read").await.unwrap();
    assert_eq!(at, text(&m30, "id"));
    assert!(!live, "too far to load everything since");
    let (index, items) = place(&room, &at).await;
    assert_eq!(next(&items, index), "m31");
    assert!(items.len() < 200);
    // What's sent meanwhile isn't mixed in.
    say(620, 621).await;
    let mut keep;
    loop {
        let (_, items) = room.get_items().await.unwrap();
        keep = items[items.len() - 20].try_clone_all();
        if room.load_newer(text(&keep, "id")).await.unwrap() {
            break;
        }
        assert!(
            items
                .iter()
                .all(|i| !i.contains_key("body") || text(i, "body") != "m620")
        );
    }
    // Without a seam: the same key, and everything once and in order.
    wait_message(&room, "m620", |_| true).await;
    let (index, items) = place(&room, text(&keep, "id")).await;
    assert_eq!(text(&items[index], "key"), text(&keep, "key"));
    let bodies: Vec<_> = items
        .iter()
        .filter(|i| text(i, "kind") == "message")
        .map(|i| text(i, "body")[1..].parse::<usize>().unwrap())
        .collect();
    assert!(bodies.windows(2).all(|w| w[1] == w[0] + 1), "{bodies:?}");
    assert_eq!(bodies.last(), Some(&620));

    // To a message by its ID, back, and there again.
    let (at, _) = room.show(text(&m30, "id")).await.unwrap();
    assert_eq!(at, text(&m30, "id"));
    place(&room, &at).await;
    assert_eq!(room.show("newest").await.unwrap(), (String::new(), true));
    wait_message(&room, "m620", |_| true).await;

    // What was chosen is what's shown, at once, whichever way it went.
    for mode in ["mentions", "all", "mentions", "mute", "all"] {
        rooms.set_notify(&id, mode).await.unwrap();
        let list = rooms.list_rooms().await.unwrap();
        assert_eq!(text(find(&list, &room_id).unwrap(), "notify"), mode);
    }

    // Ignoring takes their messages away, and is undone.
    rooms.set_ignored("@hal:localhost", true).await.unwrap();
    wait_for("Hal to be ignored", || async {
        (rooms.list_ignored().await.unwrap() == ["@hal:localhost"]).then_some(())
    })
    .await;
    assert!(flag(
        &room.get_member("@hal:localhost").await.unwrap(),
        "ignored"
    ));
    rooms.set_ignored("@hal:localhost", false).await.unwrap();
    wait_for("Hal to be back", || async {
        rooms.list_ignored().await.unwrap().is_empty().then_some(())
    })
    .await;
    // With no need to open the room again.
    wait_message(&room, "m620", |_| true).await;
    gus.wait_room(&path, &room_id, "the preview", |r| {
        text(r, "preview").ends_with("m620")
    })
    .await;
}

trait TryCloneAll {
    fn try_clone_all(&self) -> Dict;
}

impl TryCloneAll for Dict {
    fn try_clone_all(&self) -> Dict {
        self.iter()
            .map(|(k, v)| (k.clone(), v.try_clone().unwrap()))
            .collect()
    }
}

/// What's written but not sent is there after a restart, and what the user
/// keeps to themselves stays there.
#[tokio::test]
async fn drafts_photos_and_privacy() {
    let Some(url) = server() else { return };
    other_device(&url, "dora").await;
    other_device(&url, "eli").await;
    let (ann, ann_path) = signed_in(&url, "dora").await;
    let (ben, ben_path) = signed_in(&url, "eli").await;
    let ben_rooms = ben.rooms(&ben_path).await;
    let id = ben_rooms.start_chat("@dora:localhost").await.unwrap();
    let room_id = matrix_sdk::ruma::RoomId::parse(&id).unwrap();
    ann.wait_room(&ann_path, &room_id, "who invited her", |r| {
        text(r, "inviter") == "@eli:localhost" && text(r, "inviter-name") == "eli"
    })
    .await;
    let ann_rooms = ann.rooms(&ann_path).await;
    ann_rooms.join_room(&id).await.unwrap();
    ben.wait_room(&ben_path, &room_id, "Ann", |r| number(r, "members") == 2)
        .await;
    let theirs = ben.open(&ben_path, &id).await;
    let ours = ann.open(&ann_path, &id).await;

    // A picture loses where it was taken, but not which way up it goes.
    let mut picture = b"\xff\xd8\xff\xe1\0\x38Exif\0\0MM\0\x2a\0\0\0\x08".to_vec();
    picture.extend(b"\0\x02\x01\x0f\0\x02\0\0\0\x0a\0\0\0\x26");
    picture.extend(b"\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0SpyCam 3k\0");
    picture.extend(b"\xff\xc0\0\x0b\x08\0\x14\0\x1e\x01\x01\x11\0");
    picture.extend(b"\xff\xda\0\x08\x01\x01\0\0\x3f\0\x2a\xff\xd9");
    assert!(contains(&picture, b"SpyCam"));
    let daemon = ann.daemon().await;
    assert!(daemon.clean_photos().await.unwrap());
    for (name, clean) in [("clean.jpg", true), ("whole.jpg", false)] {
        daemon.set_clean_photos(clean).await.unwrap();
        let file = ann.dir.path().join(name);
        std::fs::write(&file, &picture).unwrap();
        ours.send_file(file.to_str().unwrap(), "", "", &[], &Dict::new())
            .await
            .unwrap();
        let got = wait_message(&theirs, "", |i| {
            i.contains_key("filename") && text(i, "filename") == name && text(i, "state") == "sent"
        })
        .await;
        let received = read(theirs.get_media(text(&got, "id"), false).await.unwrap());
        assert_eq!(received == picture, !clean);
        assert_eq!(contains(&received, b"SpyCam"), !clean);
        assert_eq!(number(&got, "size"), received.len() as u64);
        if clean {
            // On its side.
            let side = |key: &str| got[key].downcast_ref::<u32>().unwrap();
            assert_eq!((side("width"), side("height")), (20, 30));
        }
    }

    // With a caption, which can be changed and taken away.
    let file = ann.dir.path().join("whole.jpg");
    let file = file.to_str().unwrap();
    ours.send_file(file, "A **spoon**", "", &[], &Dict::new())
        .await
        .unwrap();
    let got = wait_message(&theirs, "A **spoon**", |i| text(i, "type") == "image").await;
    assert_eq!(text(&got, "markup"), "A <b>spoon</b>");
    assert_eq!(text(&got, "filename"), "whole.jpg");
    let own = wait_message(&ours, "A **spoon**", |i| {
        text(i, "state") == "sent" && flag(i, "editable")
    })
    .await;
    let id_of = text(&own, "id").to_owned();
    ours.edit(&id_of, "A fork", &[]).await.unwrap();
    wait_message(&theirs, "A fork", |i| text(i, "filename") == "whole.jpg").await;
    ours.edit(&id_of, "", &[]).await.unwrap();
    wait_message(&theirs, "", |i| {
        text(i, "id") == id_of && text(i, "filename") == "whole.jpg"
    })
    .await;

    // Typing and reading, kept to herself.
    theirs.send("Hello?", "", &[]).await.unwrap();
    ann.wait_room(&ann_path, &room_id, "an unread message", |r| {
        number(r, "unread") == 1
    })
    .await;
    daemon.set_send_receipts(false).await.unwrap();
    daemon.set_send_typing(false).await.unwrap();
    let list = ben.rooms(&ben_path).await;
    let mut typing = list.receive_typing_changed().await.unwrap();
    ours.set_typing(true).await.unwrap();
    ours.mark_read("").await.unwrap();
    // Her own devices know, though.
    ann.wait_room(&ann_path, &room_id, "nothing unread", |r| {
        number(r, "unread") == 0
    })
    .await;
    ours.send("Later", "", &[]).await.unwrap();
    wait_message(&theirs, "Later", |_| true).await;
    let readers =
        |i: &Dict| -> Vec<(String, u64)> { i["readers"].try_clone().unwrap().try_into().unwrap() };
    let hello = wait_message(&theirs, "Hello?", |_| true).await;
    assert!(
        readers(&hello)
            .iter()
            .all(|(who, _)| who != "@dora:localhost")
    );
    let none = timeout(Duration::from_millis(10), typing.next()).await;
    assert!(none.is_err());

    // Though not from those in this conversation.
    ours.set_receipts_choice("on").await.unwrap();
    ours.set_typing_choice("on").await.unwrap();
    let choices = ours.get_choices().await.unwrap();
    assert_eq!(text(&choices, "receipts"), "on");
    assert_eq!(text(&choices, "typing"), "on");
    assert!(ours.set_typing_choice("maybe").await.is_err());
    ours.set_typing(true).await.unwrap();
    let seen = typing.next().await.unwrap();
    assert_eq!(seen.args().unwrap().users, ["@dora:localhost"]);
    ours.set_typing(false).await.unwrap();
    theirs.send("Secret?", "", &[]).await.unwrap();
    wait_message(&ours, "Secret?", |_| true).await;
    ours.mark_read("").await.unwrap();
    wait_message(&theirs, "Secret?", |i| {
        readers(i).iter().any(|(who, _)| who == "@dora:localhost")
    })
    .await;
    ours.set_receipts_choice("default").await.unwrap();
    ours.set_typing_choice("default").await.unwrap();

    // Large pictures come with a small one, and places are places.
    let mut noise = image::RgbImage::new(1200, 900);
    for (x, y, p) in noise.enumerate_pixels_mut() {
        *p = image::Rgb([
            (x * 7 % 251) as u8,
            (y * 13 % 241) as u8,
            (x * y % 239) as u8,
        ]);
    }
    let file = ann.dir.path().join("large.png");
    noise.save(&file).unwrap();
    ours.send_file(file.to_str().unwrap(), "", "", &[], &Dict::new())
        .await
        .unwrap();
    let got = wait_message(&theirs, "", |i| {
        i.contains_key("filename") && text(i, "filename") == "large.png"
    })
    .await;
    assert!(flag(&got, "thumbnail"));
    let small = read(theirs.get_media(text(&got, "id"), true).await.unwrap());
    let small = image::load_from_memory(&small).unwrap();
    assert_eq!((small.width(), small.height()), (800, 600));
    // A video, with what the window found out about it.
    let (video, poster) = (ann.dir.path().join("v.webm"), ann.dir.path().join("p.jpg"));
    std::fs::write(&video, b"not much of a video").unwrap();
    image::RgbImage::new(320, 180).save(&poster).unwrap();
    let put = |v: zbus::zvariant::Value<'static>| OwnedValue::try_from(v).unwrap();
    let about = Dict::from([
        ("width".to_owned(), put(640u64.into())),
        ("height".to_owned(), put(360u64.into())),
        ("duration".to_owned(), put(1500u64.into())),
        (
            "poster".to_owned(),
            put(poster.to_str().unwrap().to_owned().into()),
        ),
    ]);
    ours.send_file(video.to_str().unwrap(), "", "", &[], &about)
        .await
        .unwrap();
    let got = wait_message(&theirs, "", |i| {
        i.contains_key("filename") && text(i, "filename") == "v.webm"
    })
    .await;
    assert_eq!(text(&got, "type"), "video");
    assert!(flag(&got, "thumbnail"));
    let about = ["width", "height", "duration"].map(|k| u32::try_from(&got[k]).unwrap());
    assert_eq!(about, [640, 360, 1500]);
    let small = read(theirs.get_media(text(&got, "id"), true).await.unwrap());
    assert_eq!(image::load_from_memory(&small).unwrap().width(), 320);
    // Someone speaking.
    let sound = ann.dir.path().join("said.ogg");
    std::fs::write(&sound, b"not much of a sound").unwrap();
    let about = Dict::from([
        ("voice".to_owned(), put(true.into())),
        ("waveform".to_owned(), put(vec![0.0, 0.5, 1.0].into())),
        ("duration".to_owned(), put(900u64.into())),
    ]);
    ours.send_file(sound.to_str().unwrap(), "", "", &[], &about)
        .await
        .unwrap();
    let got = wait_message(&theirs, "", |i| {
        i.contains_key("filename") && text(i, "filename") == "said.ogg"
    })
    .await;
    assert!(flag(&got, "voice"));
    let waveform: Vec<f64> = got["waveform"].try_clone().unwrap().try_into().unwrap();
    assert_eq!(waveform, [0.0, 0.5, 1.0]);

    // A thread: what's sent while it shows goes into it, and it's marked in
    // the conversation.
    ours.send("Who brings what?", "", &[]).await.unwrap();
    let begun = wait_message(&theirs, "Who brings what?", |_| true).await;
    let root = text(&begun, "id").to_owned();
    let at = format!("thread:{root}");
    assert_eq!(theirs.show(&at).await.unwrap(), (String::new(), true));
    theirs.send("I bring forks", "", &[]).await.unwrap();
    let answer = wait_message(&ours, "I bring forks", |_| true).await;
    assert_eq!(text(&answer, "thread"), root);
    ours.show(&at).await.unwrap();
    ours.send("And I the soup", "", &[]).await.unwrap();
    wait_message(&theirs, "And I the soup", |i| text(i, "thread") == root).await;
    let messages = |items: Vec<Dict>| -> Vec<String> {
        let all = items.iter().filter(|i| i.contains_key("body"));
        let all = all.filter(|i| text(i, "kind") == "message");
        all.map(|i| text(i, "body").to_owned()).collect()
    };
    tokio::time::sleep(Duration::from_secs(1)).await;
    for room in [&theirs, &ours] {
        let (_, items) = room.get_items().await.unwrap();
        assert_eq!(
            messages(items),
            ["Who brings what?", "I bring forks", "And I the soup"],
            "from its beginning, and each once"
        );
    }
    for room in [&ours, &theirs] {
        room.show("newest").await.unwrap();
        let (_, items) = room.get_items().await.unwrap();
        assert!(messages(items).len() > 3);
    }
    // Opened with something in it already, then written in.
    theirs.show(&at).await.unwrap();
    for i in 0..3 {
        theirs.send(&format!("More {i}"), "", &[]).await.unwrap();
    }
    wait_message(&ours, "More 2", |_| true).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (_, items) = theirs.get_items().await.unwrap();
    assert_eq!(messages(items).len(), 6, "each once");
    theirs.show("newest").await.unwrap();
    // One that's out of the thread again.
    ours.send("Good", "", &[]).await.unwrap();
    let good = wait_message(&theirs, "Good", |_| true).await;
    assert!(!good.contains_key("thread"));

    // A poll: one votes, thinks better of it, and it ends.
    ours.send_poll("Lunch?", &["Soup", " ", "Salad"], false, false)
        .await
        .unwrap();
    assert!(
        ours.send_poll("Lunch?", &["Soup"], false, false)
            .await
            .is_err()
    );
    type Answers = Vec<(String, String, u32, bool)>;
    let answers = |i: &Dict| -> Answers {
        let all = i["poll-answers"].try_clone().unwrap();
        all.try_into().unwrap()
    };
    let poll = wait_message(&theirs, "Poll: Lunch?", |_| true).await;
    let (poll, all) = (text(&poll, "id").to_owned(), answers(&poll));
    assert_eq!((all[0].1.as_str(), all[1].1.as_str()), ("Soup", "Salad"));
    theirs.vote(&poll, &[&all[0].0]).await.unwrap();
    wait_message(&ours, "Poll: Lunch?", |i| answers(i)[0].2 == 1).await;
    theirs.vote(&poll, &[&all[1].0]).await.unwrap();
    wait_message(&theirs, "Poll: Lunch?", |i| {
        answers(i)[0].2 == 0 && answers(i)[1].3
    })
    .await;
    wait_message(&ours, "Poll: Lunch?", |i| {
        answers(i)[1].2 == 1 && !answers(i)[1].3
    })
    .await;
    ours.end_poll(&poll, "Salad it is").await.unwrap();
    wait_message(&theirs, "Poll: Lunch?", |i| flag(i, "poll-ended")).await;
    ours.send_location("geo:41.878114,-87.629798;u=12")
        .await
        .unwrap();
    let place = wait_message(&theirs, "Location: geo:41.878114,-87.629798;u=12", |_| true).await;
    assert_eq!(text(&place, "type"), "location");
    assert_eq!(text(&place, "geo"), "geo:41.878114,-87.629798;u=12");
    assert!(ours.send_location("https://example.org").await.is_err());

    // From the list: unread again, then read, and out of the way.
    ann_rooms.set_unread(&id, true).await.unwrap();
    ann.wait_room(&ann_path, &room_id, "the mark", |r| {
        flag(r, "marked-unread")
    })
    .await;
    theirs.send("Are you there?", "", &[]).await.unwrap();
    ann.wait_room(&ann_path, &room_id, "one more", |r| number(r, "unread") > 0)
        .await;
    ann_rooms.set_unread(&id, false).await.unwrap();
    ann_rooms.set_low_priority(&id, true).await.unwrap();
    ann.wait_room(&ann_path, &room_id, "it to be read", |r| {
        number(r, "unread") == 0 && !flag(r, "marked-unread") && flag(r, "low-priority")
    })
    .await;

    // A draft.
    let who = [("@ben".to_owned(), "@eli:localhost".to_owned())];
    let about = ("$question", "Replying to ben");
    ann_rooms
        .set_draft(&id, "I think, @ben, that", about, &who)
        .await
        .unwrap();
    let kept = |r: &Dict| {
        r.contains_key("draft")
            && text(r, "draft") == "I think, @ben, that"
            && text(r, "draft-reply") == "$question"
            && text(r, "draft-about") == "Replying to ben"
    };
    ann.wait_room(&ann_path, &room_id, "the draft", kept).await;
    let dir = ann.quit().await;
    for (path, bytes) in walk(&dir.path().join("data")) {
        assert!(!contains(&bytes, b"I think, @ben"), "{path} has the draft");
    }
    let ann = TestDaemon::start_on(dir).await;
    let ann_path = ann.daemon().await.list_accounts().await.unwrap().remove(0);
    let there = ann
        .wait_room(&ann_path, &room_id, "the draft again", kept)
        .await;
    let mentions: Vec<(String, String)> = there["draft-mentions"]
        .try_clone()
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(mentions, who);
    assert!(!ann.daemon().await.send_receipts().await.unwrap());
    ann.rooms(&ann_path)
        .await
        .set_draft(&id, "", ("", ""), &[])
        .await
        .unwrap();
    ann.wait_room(&ann_path, &room_id, "no draft", |r| {
        !r.contains_key("draft")
    })
    .await;
}

/// A room replaced by a newer version of itself.
#[tokio::test]
async fn a_room_moves_on() {
    use matrix_sdk::ruma::api::client::room::create_room::v3::{Request, RoomPreset};
    use matrix_sdk::ruma::api::client::room::upgrade_room::v3::Request as Upgrade;
    let Some(url) = server() else { return };
    let owner = other_device(&url, "owner").await;
    other_device(&url, "fay").await;
    let (ann, path) = signed_in(&url, "fay").await;
    let mut request = Request::new();
    request.name = Some("Tea".into());
    request.preset = Some(RoomPreset::PublicChat);
    let old = owner.create_room(request).await.unwrap();
    let old = old.room_id().to_owned();
    let rooms = ann.rooms(&path).await;
    let link = format!("https://matrix.to/#/{old}?via=localhost");
    assert_eq!(rooms.join_room(&link).await.unwrap(), old.as_str());
    let before = ann.wait_room(&path, &old, "the old room", |_| true).await;
    assert_eq!(text(&before, "successor"), "");
    assert!(rooms.join_successor(old.as_str()).await.is_err());

    let version = "11".try_into().unwrap();
    let new = owner
        .send(Upgrade::new(old.clone(), version))
        .await
        .unwrap()
        .replacement_room;
    let after = ann
        .wait_room(&path, &old, "its successor", |r| {
            text(r, "successor") == new.as_str()
        })
        .await;
    assert!(!flag(&after, "replaced"));
    assert_eq!(
        rooms.join_successor(old.as_str()).await.unwrap(),
        new.as_str()
    );
    ann.wait_room(&path, &new, "the way back", |r| {
        text(r, "predecessor") == old.as_str()
    })
    .await;
    ann.wait_room(&path, &old, "to be replaced", |r| flag(r, "replaced"))
        .await;
}

/// What came while Spoon was off is counted to the last one, however much.
#[tokio::test]
async fn many_messages_while_away() {
    use matrix_sdk::ruma::api::client::room::create_room::v3::{Request, RoomPreset};
    use matrix_sdk::ruma::events::Mentions;
    use matrix_sdk::ruma::events::room::message::RoomMessageEventContent as Content;
    use matrix_sdk::ruma::user_id;
    let Some(url) = server() else { return };
    let guy = other_device(&url, "zoe").await;
    other_device(&url, "yan").await;
    let (hal, path) = signed_in(&url, "yan").await;
    let hal_id = user_id!("@yan:localhost");
    let make = |direct: bool| {
        let mut request = Request::new();
        request.preset = Some(RoomPreset::PrivateChat);
        request.is_direct = direct;
        request.invite = vec![hal_id.to_owned()];
        guy.create_room(request)
    };
    let (chat, room, quiet) = (
        make(true).await.unwrap(),
        make(false).await.unwrap(),
        make(false).await.unwrap(),
    );
    let rooms = hal.rooms(&path).await;
    for r in [&chat, &room, &quiet] {
        r.send(Content::text_plain("First")).await.unwrap();
        hal.wait_room(&path, r.room_id(), "the invitation", |_| true)
            .await;
        rooms.join_room(r.room_id().as_str()).await.unwrap();
        hal.wait_room(&path, r.room_id(), "being in it", |d| {
            text(d, "membership") == "joined"
        })
        .await;
        let open = hal.open(&path, r.room_id().as_str()).await;
        wait_message(&open, "First", |_| true).await;
        open.mark_read("").await.unwrap();
        hal.wait_room(&path, r.room_id(), "nothing new", |d| {
            number(d, "messages") == 0
        })
        .await;
    }
    rooms
        .set_notify(quiet.room_id().as_str(), "mute")
        .await
        .unwrap();
    hal.wait_room(&path, quiet.room_id(), "quiet", |d| {
        text(d, "notify") == "mute"
    })
    .await;
    let dir = hal.quit().await;
    for n in 0..80 {
        for r in [&chat, &room, &quiet] {
            let mut content = Content::text_plain(format!("Number {n}"));
            if n == 3 {
                content = content.add_mentions(Mentions::with_user_ids([hal_id.to_owned()]));
            }
            r.send(content).await.unwrap();
        }
    }
    let hal = TestDaemon::start_on(dir).await;
    hal.wait_room(&path, chat.room_id(), "80 in the chat", |d| {
        number(d, "unread") == 80
    })
    .await;
    hal.wait_room(&path, room.room_id(), "80 and a mention", |d| {
        number(d, "messages") == 80 && number(d, "mentions") == 1
    })
    .await;
    hal.wait_room(&path, quiet.room_id(), "80 that say nothing", |d| {
        number(d, "messages") == 80 && number(d, "unread") == 0
    })
    .await;
    let rooms = hal.rooms(&path).await;
    for r in [&chat, &room, &quiet] {
        rooms.set_unread(r.room_id().as_str(), false).await.unwrap();
        hal.wait_room(&path, r.room_id(), "all read", |d| {
            number(d, "messages") == 0 && number(d, "mentions") == 0
        })
        .await;
    }
}

/// Covered text, calling everyone, forwarding, and looking for words.
#[tokio::test]
async fn covers_forwards_and_searches() {
    let Some(url) = server() else { return };
    other_device(&url, "liv").await;
    let max = other_device(&url, "max").await;
    let (liv, path) = signed_in(&url, "liv").await;
    let rooms = liv.rooms(&path).await;
    let one = rooms
        .create_room("One", "", "", true, vec!["@max:localhost"], "", false)
        .await
        .unwrap();
    let two = rooms
        .create_room("Two", "", "", false, vec![], "", false)
        .await
        .unwrap();
    let one_id = matrix_sdk::ruma::RoomId::parse(&one).unwrap();
    let two_id = matrix_sdk::ruma::RoomId::parse(&two).unwrap();
    max.join_room_by_id(&one_id).await.unwrap();
    let here = liv
        .wait_room(&path, &one_id, "Max", |r| number(r, "members") == 2)
        .await;
    assert_eq!(text(&here, "encryption"), "encrypted");
    let room = liv.open(&path, &one).await;
    let joined = wait_for("Max to be seen joining", || async {
        let (_, items) = room.get_items().await.unwrap();
        items
            .into_iter()
            .find(|i| i.contains_key("change") && text(i, "change") == "joined")
    })
    .await;
    assert_eq!(text(&joined, "kind"), "event");

    room.send("It was ||the **butler**||!", "", &[])
        .await
        .unwrap();
    let covered = wait_message(&room, "It was ||the **butler**||!", |i| {
        text(i, "state") == "sent"
    })
    .await;
    let markup = text(&covered, "markup");
    let expected = format!(
        "It was {}the <b>butler</b>{}!",
        spoon_dbus::COVER_START,
        spoon_dbus::COVER_END
    );
    assert_eq!(markup, expected);
    liv.wait_room(&path, &one_id, "a preview that tells nothing", |r| {
        text(r, "preview") == "It was ▒▒▒!"
    })
    .await;

    assert!(room.can_call_all().await.unwrap());
    let all = [("@room".to_owned(), "@room".to_owned())];
    room.send("@room tea", "", &all).await.unwrap();
    wait_message(&room, "@room tea", |i| text(i, "state") == "sent").await;

    // What's found is what was written, also when encrypted.
    let found = wait_for("the message to be kept", || async {
        let (found, _) = room.search("TEA", false).await.unwrap();
        Some(found).filter(|f| !f.is_empty())
    })
    .await;
    assert_eq!(found.len(), 1);
    assert_eq!(text(&found[0], "body"), "@room tea");
    assert_eq!(text(&found[0], "sender-name"), "liv");
    assert!(room.search("coffee", false).await.unwrap().0.is_empty());
    let open = liv.open(&path, &two).await;
    open.send("Chai for everyone", "", &[]).await.unwrap();
    let rooms = liv.rooms(&path).await;
    wait_for("the server to find it", || async {
        let found = rooms.search_messages("chai", true).await.unwrap();
        (found.len() == 1 && text(&found[0], "room") == two).then_some(())
    })
    .await;
    for server in [false, true] {
        let rooms = liv.rooms(&path).await;
        let found = rooms.search_messages("tea @room", server).await.unwrap();
        assert_eq!(found.len(), 1, "in every room, and once");
        assert_eq!(text(&found[0], "room"), one);
        assert!(rooms.search_messages(" ", server).await.unwrap().is_empty());
    }
    let (found, _) = room.search("butler", false).await.unwrap();
    assert_eq!(text(&found[0], "body"), "It was ▒▒▒!");
    let (_, whole) = room.search("coffee", true).await.unwrap();
    assert!(whole, "a short conversation is all there");

    // On to another room: only what it says.
    room.forward(text(&covered, "id"), &two).await.unwrap();
    let other = liv.open(&path, &two).await;
    let got = wait_message(&other, "It was ||the **butler**||!", |i| {
        text(i, "state") == "sent"
    })
    .await;
    assert_eq!(text(&got, "markup"), markup);
    liv.wait_room(&path, &two_id, "it in the list", |r| {
        text(r, "preview") == "It was ▒▒▒!"
    })
    .await;
}

/// Finding people and rooms, looking before joining, changing a room, and
/// keeping order in it.
#[tokio::test]
async fn people_and_rooms() {
    let Some(url) = server() else { return };
    let una_elsewhere = other_device(&url, "una").await;
    let account = una_elsewhere.account();
    account.set_display_name(Some("Una Leaf")).await.unwrap();
    other_device(&url, "rolf").await;
    let (una, una_path) = signed_in(&url, "una").await;
    let (rolf, rolf_path) = signed_in(&url, "rolf").await;
    let (una_rooms, rolf_rooms) = (una.rooms(&una_path).await, rolf.rooms(&rolf_path).await);

    // A room, and everything about it.
    let id = una_rooms
        .create_room("Garden", "", "", false, vec![], "", false)
        .await
        .unwrap();
    let room_id = matrix_sdk::ruma::RoomId::parse(&id).unwrap();
    let garden = una.open(&una_path, &id).await;
    garden.set_name("Green Garden").await.unwrap();
    garden.set_topic("Plants").await.unwrap();
    garden.set_join("public").await.unwrap();
    garden.set_history("world").await.unwrap();
    garden.set_address("#garden:localhost").await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let picture = dir.path().join("square.png");
    std::fs::write(&picture, include_bytes!("common/square.png")).unwrap();
    garden.set_picture(picture.to_str().unwrap()).await.unwrap();
    let settings = wait_for("the changes", || async {
        let s = garden.get_settings().await.unwrap();
        (text(&s, "avatar").starts_with("mxc://") && text(&s, "address") != "").then_some(s)
    })
    .await;
    assert_eq!(text(&settings, "name"), "Green Garden");
    assert_eq!(text(&settings, "topic"), "Plants");
    assert_eq!(text(&settings, "topic-markup"), "Plants");
    assert_eq!(text(&settings, "join"), "public");
    assert_eq!(text(&settings, "history"), "world");
    assert_eq!(text(&settings, "address"), "#garden:localhost");
    for right in ["can-name", "can-join", "can-ban", "can-roles"] {
        assert!(flag(&settings, right), "{right}");
    }
    // The same address again is fine; another room's isn't.
    garden.set_address("#garden:localhost").await.unwrap();

    // Several addresses, one of them the main one.
    garden.add_address("#plot:localhost").await.unwrap();
    garden.add_address("#beds:localhost").await.unwrap();
    assert!(garden.add_address("plot").await.is_err());
    let others = async || garden.list_addresses().await.unwrap();
    wait_for("the other addresses", || async {
        (others().await == ["#beds:localhost", "#plot:localhost"]).then_some(())
    })
    .await;
    garden.set_address("#plot:localhost").await.unwrap();
    wait_for("the other main address", || async {
        (others().await == ["#beds:localhost", "#garden:localhost"]).then_some(())
    })
    .await;
    garden.remove_address("#beds:localhost").await.unwrap();
    garden.set_address("#garden:localhost").await.unwrap();
    wait_for("the first main address again", || async {
        (others().await == ["#plot:localhost"]).then_some(())
    })
    .await;
    assert!(rolf_rooms.look_at_room("#beds:localhost").await.is_err());

    // What it takes to do things.
    let levels = garden.get_levels().await.unwrap();
    assert_eq!(
        (levels["send"], levels["ban"], levels["roles"]),
        (0, 50, 100)
    );
    garden.set_level("about", 100).await.unwrap();
    garden.set_level("notify", 0).await.unwrap();
    assert!(garden.set_level("fly", 0).await.is_err());
    garden.set_guests(true).await.unwrap();
    wait_for("the new rules", || async {
        let levels = garden.get_levels().await.unwrap();
        let guests = garden.get_guests().await.unwrap();
        ((levels["about"], levels["notify"], guests) == (100, 0, true)).then_some(())
    })
    .await;
    assert!(!garden.can_be_newer().await.unwrap());

    // Rolf looks before he joins.
    let seen = rolf_rooms.look_at_room("#garden:localhost").await.unwrap();
    assert_eq!(text(&seen, "name"), "Green Garden");
    assert_eq!(text(&seen, "join"), "public");
    assert_eq!(number(&seen, "members"), 1);
    assert!(!flag(&seen, "joined"));
    rolf_rooms.join_room("#garden:localhost").await.unwrap();
    rolf.wait_room(&rolf_path, &room_id, "Una", |r| number(r, "members") == 2)
        .await;
    let theirs = rolf.open(&rolf_path, &id).await;
    let settings = theirs.get_settings().await.unwrap();
    assert!(!flag(&settings, "can-name") && !flag(&settings, "can-ban"));
    assert!(theirs.set_name("Mine").await.is_err());
    let people = rolf_rooms.find_people("una").await.unwrap();
    assert_eq!(text(&people[0], "id"), "@una:localhost");
    assert_eq!(text(&people[0], "name"), "Una Leaf");
    // Found only once it's in the directory.
    let (rooms, next) = rolf_rooms.find_rooms("garden", "", "").await.unwrap();
    assert!(rooms.is_empty() && next.is_empty());
    assert!(!garden.is_listed().await.unwrap());
    garden.set_listed(true).await.unwrap();
    assert!(garden.is_listed().await.unwrap());
    let (rooms, _) = rolf_rooms.find_rooms("garden", "", "").await.unwrap();
    assert_eq!(text(&rooms[0], "address"), "#garden:localhost");
    assert_eq!(text(&rooms[0], "topic"), "Plants");
    assert!(flag(&rooms[0], "joined"));

    // Moderator, removed, banned, and forgiven.
    garden.set_role("@rolf:localhost", 50).await.unwrap();
    wait_for("Rolf to be a moderator", || async {
        let s = theirs.get_settings().await.unwrap();
        flag(&s, "can-ban").then_some(())
    })
    .await;
    let garden_id = text(&rooms[0], "id");
    assert!(!rolf_rooms.was_removed(&garden_id).await.unwrap());
    garden.remove_member("@rolf:localhost", "").await.unwrap();
    wait_for("Rolf to be out", || async {
        let members = garden.get_members().await.unwrap();
        (members.len() == 1).then_some(())
    })
    .await;
    garden
        .set_banned("@rolf:localhost", true, "Trampled the roses")
        .await
        .unwrap();
    wait_for("Rolf among the banned", || async {
        let banned = garden.list_banned().await.unwrap();
        (banned.len() == 1).then_some(())
    })
    .await;
    assert!(rolf_rooms.join_room("#garden:localhost").await.is_err());
    wait_for("Rolf to know that he's out", || async {
        let removed = rolf_rooms.was_removed(&garden_id).await.unwrap();
        removed.then_some(())
    })
    .await;
    garden
        .set_banned("@rolf:localhost", false, "")
        .await
        .unwrap();

    // Knocking.
    garden.set_join("knock").await.unwrap();
    rolf_rooms
        .knock("#garden:localhost", "Please?")
        .await
        .unwrap();
    let asking = wait_for("Rolf to ask", || async {
        garden.list_knocking().await.unwrap().pop()
    })
    .await;
    assert_eq!(text(&asking, "id"), "@rolf:localhost");
    garden.invite("@rolf:localhost").await.unwrap();
    rolf.wait_room(&rolf_path, &room_id, "the invitation", |r| {
        text(r, "membership") == "invited"
    })
    .await;

    // The profile.
    let me = rolf.account(&rolf_path).await;
    me.set_display_name("Rolf Snow").await.unwrap();
    me.set_picture(picture.to_str().unwrap()).await.unwrap();
    let (name, picture) = me.get_profile().await.unwrap();
    assert_eq!(name, "Rolf Snow");
    assert!(picture.starts_with("mxc://"));
    me.set_picture("").await.unwrap();
    assert_eq!(me.get_profile().await.unwrap().1, "");

    // Sessions: this one first; the other one goes with the password.
    let sessions = me.list_sessions().await.unwrap();
    assert_eq!(sessions.len(), 2);
    assert!(flag(&sessions[0], "current") && !flag(&sessions[1], "current"));
    let other = text(&sessions[1], "id");
    me.rename_session(other, "Old Laptop").await.unwrap();
    let sessions = me.list_sessions().await.unwrap();
    assert_eq!(text(&sessions[1], "name"), "Old Laptop");
    assert_eq!(me.get_session_page(other).await.unwrap(), "");
    assert!(me.end_session(other, "wrong").await.is_err());
    me.end_session(other, "password").await.unwrap();
    assert_eq!(me.list_sessions().await.unwrap().len(), 1);

    // Without the recovery key: all over again.
    let encryption = rolf.encryption(&rolf_path).await;
    assert_eq!(encryption.begin_reset().await.unwrap(), "");
    assert!(encryption.finish_reset("wrong").await.is_err());
    assert_eq!(encryption.begin_reset().await.unwrap(), "");
    let key = encryption.finish_reset("password").await.unwrap();
    assert!(key.split(' ').count() > 5, "{key}");
    wait_for("a trusted device", || async {
        encryption.verified().await.unwrap().then_some(())
    })
    .await;
}

/// Pinned messages, a room's files, words that notify, and someone whose
/// identity changes.
#[tokio::test]
async fn pins_files_words_and_identities() {
    let Some(url) = server() else { return };
    other_device(&url, "pia").await;
    other_device(&url, "wim").await;
    let (wim, wim_path) = signed_in(&url, "wim").await;
    let (pia, pia_path) = signed_in(&url, "pia").await;
    let id = wim
        .rooms(&wim_path)
        .await
        .start_chat("@pia:localhost")
        .await
        .unwrap();
    let room_id = matrix_sdk::ruma::RoomId::parse(&id).unwrap();
    pia.wait_room(&pia_path, &room_id, "the invitation", |_| true)
        .await;
    pia.rooms(&pia_path).await.join_room(&id).await.unwrap();
    wim.wait_room(&wim_path, &room_id, "Pia to join", |r| {
        number(r, "members") == 2
    })
    .await;
    let room = wim.open(&wim_path, &id).await;
    let theirs = pia.open(&pia_path, &id).await;

    room.send("The key is under the mat", "", &[])
        .await
        .unwrap();
    let key = wait_message(&room, "The key is under the mat", |i| {
        text(i, "state") == "sent"
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let picture = dir.path().join("square.png");
    std::fs::write(&picture, include_bytes!("common/square.png")).unwrap();
    room.send_file(picture.to_str().unwrap(), "The mat", "", &[], &Dict::new())
        .await
        .unwrap();
    wait_message(&theirs, "The mat", |_| true).await;

    let files = wait_for("the picture", || async {
        let files = theirs.list_files().await.unwrap();
        (files.len() == 1).then_some(files)
    })
    .await;
    assert_eq!(text(&files[0], "type"), "image");
    assert_eq!(text(&files[0], "filename"), "square.png");
    assert_eq!(text(&files[0], "body"), "The mat");
    assert!(room.list_pinned().await.unwrap().is_empty());
    let key = text(&key, "id");
    room.set_pinned(key, true).await.unwrap();
    pia.wait_room(&pia_path, &room_id, "a pinned message", |r| {
        let pinned: Vec<String> = r["pinned"].try_clone().unwrap().try_into().unwrap();
        pinned == [key]
    })
    .await;
    let pinned = theirs.list_pinned().await.unwrap();
    assert_eq!(text(&pinned[0], "body"), "The key is under the mat");
    room.set_pinned(key, false).await.unwrap();
    wait_for("nothing pinned", || async {
        let pinned = theirs.list_pinned().await.unwrap();
        pinned.is_empty().then_some(())
    })
    .await;

    let account = wim.account(&wim_path).await;
    account.set_keyword("spoon", true).await.unwrap();
    wait_for("the word", || async {
        (account.list_keywords().await.unwrap() == ["spoon"]).then_some(())
    })
    .await;
    account.set_keyword("spoon", false).await.unwrap();
    wait_for("no words", || async {
        account
            .list_keywords()
            .await
            .unwrap()
            .is_empty()
            .then_some(())
    })
    .await;

    // Pia starts over: Wim is told, until he says it's fine.
    assert!(room.changed_identities().await.unwrap().is_empty());
    let encryption = pia.encryption(&pia_path).await;
    encryption.begin_reset().await.unwrap();
    encryption.finish_reset("password").await.unwrap();
    let changed = wait_for("Pia's new identity", || async {
        let now = zbus::proxy::Builder::<spoon_dbus::RoomProxy>::new(&wim.bus)
            .path(room.inner().path().to_owned())
            .unwrap()
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .unwrap();
        now.changed_identities().await.unwrap().pop()
    })
    .await;
    assert_eq!(changed.0, "@pia:localhost");
    assert!(!changed.2, "she wasn't verified");
    room.accept_identity("@pia:localhost").await.unwrap();
    wait_for("the warning to go", || async {
        let left = room.changed_identities().await.unwrap();
        left.is_empty().then_some(())
    })
    .await;
}

/// Public rooms, leaving and coming back, defaults for notifications, and what
/// a message used to say.
#[tokio::test]
async fn rooms_old_and_new() {
    let Some(url) = server() else { return };
    other_device(&url, "kai").await;
    other_device(&url, "noa").await;
    let (kai, kai_path) = signed_in(&url, "kai").await;
    let (noa, noa_path) = signed_in(&url, "noa").await;
    let (rooms, theirs) = (kai.rooms(&kai_path).await, noa.rooms(&noa_path).await);
    let id = rooms
        .create_room(
            "Teahouse",
            "All the teas",
            "#teahouse",
            false,
            vec![],
            "",
            false,
        )
        .await
        .unwrap();
    let room_id = matrix_sdk::ruma::RoomId::parse(&id).unwrap();
    kai.wait_room(&kai_path, &room_id, "a public room", |r| flag(r, "public"))
        .await;
    let (found, _) = theirs.find_rooms("teahouse", "", "").await.unwrap();
    assert_eq!(text(&found[0], "topic"), "All the teas");
    let link = rooms.get_link(&id).await.unwrap();
    assert_eq!(link, "https://matrix.to/#/%23teahouse:localhost");
    theirs.join_room(&link).await.unwrap();
    noa.wait_room(&noa_path, &room_id, "Kai", |r| number(r, "members") == 2)
        .await;

    // A direct chat, and not.
    for on in [true, false] {
        theirs.set_direct(&id, on).await.unwrap();
        noa.wait_room(&noa_path, &room_id, "the change", |r| {
            flag(r, "direct") == on
        })
        .await;
    }

    // What a message said before.
    let room = kai.open(&kai_path, &id).await;
    let seen = noa.open(&noa_path, &id).await;
    seen.send("Grene tea", "", &[]).await.unwrap();
    let m = wait_message(&seen, "Grene tea", |i| text(i, "state") == "sent").await;
    let message = text(&m, "id").to_owned();
    for now in ["Green te", "Green tea"] {
        seen.edit(&message, now, &[]).await.unwrap();
        wait_message(&room, now, |i| flag(i, "edited")).await;
    }
    let versions = room.get_versions(&message).await.unwrap();
    let said: Vec<&str> = versions.iter().map(|(_, body)| body.as_str()).collect();
    assert_eq!(said, ["Grene tea", "Green te", "Green tea"]);
    // Everything of theirs, in one go.
    seen.send("And black", "", &[]).await.unwrap();
    wait_message(&room, "And black", |_| true).await;
    let gone = wait_for("both to be stored", || async {
        let gone = room.delete_messages_of("@noa:localhost", "").await.unwrap();
        (gone > 0).then_some(gone)
    })
    .await;
    assert!(gone >= 1);

    // Back to the default, and what that is.
    let account = kai.account(&kai_path).await;
    for mode in ["mute", "default"] {
        rooms.set_notify(&id, mode).await.unwrap();
        kai.wait_room(&kai_path, &room_id, mode, |r| text(r, "notify") == mode)
            .await;
    }
    for level in ["mentions", "direct", "all"] {
        account.set_notify_level(level).await.unwrap();
        wait_for(level, || async {
            (account.get_notify_level().await.unwrap() == level).then_some(())
        })
        .await;
    }
    assert!(account.set_notify_level("some").await.is_err());
    for on in [false, true] {
        account.set_notify(on).await.unwrap();
        wait_for("the switch", || async {
            (account.get_notify().await.unwrap() == on).then_some(())
        })
        .await;
    }
    assert_eq!(account.get_account_page().await.unwrap(), "");

    // Left, back again, and forgotten.
    let left = |there: bool| {
        let theirs = &theirs;
        let id = &id;
        async move {
            wait_for("the room among those left", || async {
                let left = theirs.list_left().await.unwrap();
                (left.iter().any(|r| text(r, "id") == id) == there).then_some(())
            })
            .await;
        }
    };
    theirs.leave_room(&id).await.unwrap();
    left(true).await;
    assert!(!theirs.was_removed(&id).await.unwrap());
    theirs.join_room(&id).await.unwrap();
    left(false).await;
    theirs.leave_room(&id).await.unwrap();
    left(true).await;
    theirs.forget_room(&id).await.unwrap();
    left(false).await;

    // Asking to join, and thinking better of it.
    room.set_join("knock").await.unwrap();
    theirs.knock("#teahouse:localhost", "").await.unwrap();
    noa.wait_room(&noa_path, &room_id, "the request", |r| {
        text(r, "membership") == "knocked"
    })
    .await;
    theirs.leave_room(&id).await.unwrap();
    wait_for("no request", || async {
        room.list_knocking().await.unwrap().is_empty().then_some(())
    })
    .await;
}

/// A poll shows in the list even if votes come right after it.
#[tokio::test]
async fn votes_hide_no_poll() {
    let Some(url) = server() else { return };
    other_device(&url, "ula").await;
    let zed = other_device(&url, "zed").await;
    let (ula, path) = signed_in(&url, "ula").await;
    let rooms = ula.rooms(&path).await;
    let send = |room: &matrix_sdk::Room, kind: &str, content: serde_json::Value| {
        let (room, kind) = (room.clone(), kind.to_owned());
        async move { room.send_raw(&kind, content).await.unwrap() }
    };
    const POLL: &str = "org.matrix.msc3381.poll";
    for i in 0..4 {
        let id = rooms
            .create_room(
                &format!("Poll {i}"),
                "",
                "",
                false,
                vec!["@zed:localhost"],
                "",
                false,
            )
            .await
            .unwrap();
        let id = matrix_sdk::ruma::RoomId::parse(&id).unwrap();
        let room = zed.join_room_by_id(&id).await.unwrap();
        let text = |t: &str| serde_json::json!({"org.matrix.msc1767.text": t});
        let mut answer = text("Yes");
        answer["id"] = "y".into();
        let start = serde_json::json!({
            "org.matrix.msc3381.poll.start": {
                "question": text("Well?"), "kind": "org.matrix.msc3381.poll.disclosed",
                "max_selections": 1, "answers": [answer],
            },
            "org.matrix.msc1767.text": "Well?",
        });
        let poll = send(&room, &format!("{POLL}.start"), start).await;
        for _ in 0..3 {
            let vote = serde_json::json!({
                "org.matrix.msc3381.poll.response": {"answers": ["y"]},
                "m.relates_to": {"rel_type": "m.reference", "event_id": poll.response.event_id},
            });
            send(&room, &format!("{POLL}.response"), vote).await;
        }
        ula.wait_room(&path, &id, "the poll in the list", |r| {
            common::text(r, "preview") == "Poll: Well?"
        })
        .await;
    }
}

/// Someone else's space: what's in it, joined or not.
#[tokio::test]
async fn spaces() {
    use matrix_sdk::ruma::api::client::room::create_room::v3::{
        CreationContent, Request, RoomPreset,
    };
    use matrix_sdk::ruma::events::space::child::SpaceChildEventContent;
    use matrix_sdk::ruma::room::RoomType;
    let Some(url) = server() else { return };
    let tess = other_device(&url, "tess").await;
    other_device(&url, "sky").await;
    let (sky, path) = signed_in(&url, "sky").await;

    let mut room = Request::new();
    room.name = Some("Potting shed".into());
    room.preset = Some(RoomPreset::PublicChat);
    let shed = tess.create_room(room).await.unwrap();
    let mut room = Request::new();
    room.name = Some("Garden".into());
    room.preset = Some(RoomPreset::PublicChat);
    let mut content = CreationContent::new();
    content.room_type = Some(RoomType::Space);
    room.creation_content = Some(matrix_sdk::ruma::serde::Raw::new(&content).unwrap());
    let garden = tess.create_room(room).await.unwrap();

    let rooms = sky.rooms(&path).await;
    rooms.join_room(garden.room_id().as_str()).await.unwrap();
    let children = |r: &Dict| -> Vec<String> {
        let all = r.get("children").and_then(|v| v.try_clone().ok());
        all.map(|v| v.try_into().unwrap()).unwrap_or_default()
    };
    sky.wait_room(&path, garden.room_id(), "the space", |r| {
        flag(r, "space") && children(r).is_empty()
    })
    .await;
    // Something put in it later shows up.
    let content = SpaceChildEventContent::new(vec!["localhost".try_into().unwrap()]);
    garden
        .send_state_event_for_key(shed.room_id(), content)
        .await
        .unwrap();
    sky.wait_room(&path, garden.room_id(), "the shed in it", |r| {
        children(r) == [shed.room_id().as_str()]
    })
    .await;
    let list = async || {
        let id = garden.room_id().as_str();
        rooms.get_space_rooms(id).await.unwrap()
    };
    let inside = list().await;
    assert_eq!(inside.len(), 1);
    assert_eq!(text(&inside[0], "name"), "Potting shed");
    assert!(!flag(&inside[0], "joined"));
    rooms.join_room(text(&inside[0], "link")).await.unwrap();
    assert!(flag(&list().await[0], "joined"));
}

/// The user's own space: making it, filling it, and rooms made in it.
#[tokio::test]
async fn own_space() {
    let Some(url) = server() else { return };
    let ivy = other_device(&url, "park-ivy").await;
    other_device(&url, "park-oak").await;
    let (oak, path) = signed_in(&url, "park-oak").await;
    let rooms = oak.rooms(&path).await;
    let children = |r: &Dict| -> Vec<String> {
        let all = r.get("children").and_then(|v| v.try_clone().ok());
        all.map(|v| v.try_into().unwrap()).unwrap_or_default()
    };
    use matrix_sdk::ruma::RoomId;
    let old = rooms
        .create_room("Bench", "", "", false, vec![], "", false)
        .await
        .unwrap();
    let id = rooms.create_space("Park", "Trees", "").await.unwrap();
    let space = <&RoomId>::try_from(id.as_str()).unwrap();
    oak.wait_room(&path, space, "the space", |r| {
        flag(r, "space") && flag(r, "can-fill") && text(r, "name") == "Park"
    })
    .await;
    oak.wait_room(&path, old.as_str().try_into().unwrap(), "the bench", |_| {
        true
    })
    .await;
    rooms.add_to_space(&id, &old).await.unwrap();
    oak.wait_room(&path, space, "the bench in it", |r| children(r) == [&*old])
        .await;
    let new = rooms
        .create_room("Pond", "", "", false, vec![], &id, true)
        .await
        .unwrap();
    oak.wait_room(&path, space, "the pond too", |r| children(r).len() == 2)
        .await;

    // Someone in the space gets into the pond by that alone, not to the bench.
    let room = oak.open(&path, &id).await;
    room.invite("@park-ivy:localhost").await.unwrap();
    let join = async |id: &str| ivy.join_room_by_id(id.try_into().unwrap()).await;
    assert!(join(&new).await.is_err());
    join(&id).await.unwrap();
    join(&new).await.unwrap();
    assert!(join(&old).await.is_err());

    // Let those in the space into the other one as well.
    let bench = oak.open(&path, &old).await;
    let settings = bench.get_settings().await.unwrap();
    assert_eq!(text(&settings, "join"), "invite");
    assert!(flag(&settings, "in-space"));
    bench.set_join("space").await.unwrap();
    join(&old).await.unwrap();

    rooms.remove_from_space(&id, &old).await.unwrap();
    oak.wait_room(&path, space, "only the pond", |r| children(r) == [&*new])
        .await;
}

/// The user's own emoji, in a room, in the account, and in both.
#[tokio::test]
async fn own_emoji() {
    let Some(url) = server() else { return };
    let elsewhere = other_device(&url, "emma").await;
    let finn = other_device(&url, "finn").await;
    let (emma, path) = signed_in(&url, "emma").await;
    let rooms = emma.rooms(&path).await;
    let pictures = async || -> Vec<(String, String)> {
        let now = rooms.get_emoji().await.unwrap();
        now["pictures"].try_clone().unwrap().try_into().unwrap()
    };
    let names = async || -> Vec<String> { pictures().await.into_iter().map(|p| p.0).collect() };
    let account = async || -> serde_json::Value {
        let raw = elsewhere
            .account()
            .fetch_account_data("im.ponies.user_emotes".into())
            .await;
        raw.unwrap()
            .map(|r| r.deserialize_as_unchecked().unwrap())
            .unwrap_or_default()
    };
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("cat.png");
    std::fs::write(&file, include_bytes!("common/square.png")).unwrap();
    let file = file.to_str().unwrap();

    // Nowhere to put them yet.
    assert!(rooms.add_emoji("cat", file).await.is_err());
    rooms.set_emoji_in_account(true).await.unwrap();
    assert!(rooms.add_emoji("the cat", file).await.is_err());
    assert_eq!(rooms.add_emoji("cat", file).await.unwrap(), "cat");
    assert_eq!(rooms.add_emoji("cat", file).await.unwrap(), "cat2");
    assert_eq!(names().await, ["cat", "cat2"]);
    assert_eq!(account().await["images"].as_object().unwrap().len(), 2);

    // Into a space as well, where the standard has them.
    let space = rooms.make_emoji_place("Mine", true).await.unwrap();
    let now = rooms.get_emoji().await.unwrap();
    assert_eq!((text(&now, "room"), text(&now, "name")), (&*space, "Mine"));
    assert!(flag(&now, "account"));
    assert_eq!(names().await, ["cat", "cat2"]);

    // Another app that only knows the account takes one out and adds one.
    let mut other = account().await;
    let images = other["images"].as_object_mut().unwrap();
    images.remove("cat2");
    images.insert(
        "dog".into(),
        serde_json::json!({ "url": "mxc://localhost/dog" }),
    );
    let raw = matrix_sdk::ruma::serde::Raw::new(&other)
        .unwrap()
        .cast_unchecked();
    elsewhere
        .account()
        .set_account_data_raw("im.ponies.user_emotes".into(), raw)
        .await
        .unwrap();
    wait_for("the space to have the same", || async {
        (names().await == ["cat", "dog"]).then_some(())
    })
    .await;

    // Only in the space: then the account has nothing.
    rooms.set_emoji_in_account(false).await.unwrap();
    assert!(account().await.get("images").is_none());
    assert_eq!(names().await, ["cat", "dog"]);

    // Used in a room that they aren't from.
    let id = rooms
        .create_room(
            "Zoo",
            "",
            "",
            false,
            vec!["@finn:localhost".into()],
            "",
            false,
        )
        .await
        .unwrap();
    let room_id: &matrix_sdk::ruma::RoomId = id.as_str().try_into().unwrap();
    emma.wait_room(&path, room_id, "the zoo", |_| true).await;
    finn.join_room_by_id(room_id).await.unwrap();
    let zoo = emma.open(&path, &id).await;
    let hand = wait_for("them to be at hand", || async {
        let packs = zoo.list_packs().await.unwrap();
        packs.into_iter().find(|p| p.pictures.len() == 2)
    })
    .await;
    assert!(hand.room.is_empty() && hand.emoji && hand.stickers);
    let cat = pictures().await[0].1.clone();
    let inside = [(":cat:".to_owned(), cat.clone())];
    zoo.send("A **:cat:** `:cat:`", "", &inside).await.unwrap();
    let got = wait_message(&zoo, "A **:cat:** `:cat:`", |i| text(i, "state") == "sent").await;
    let markup = text(&got, "markup");
    assert!(
        markup.contains(&cat) && markup.contains(":cat:</tt>"),
        "{markup}"
    );
    zoo.send_sticker(&cat, "").await.unwrap();
    wait_message(&zoo, "", |i| {
        i.contains_key("type") && text(i, "type") == "sticker"
    })
    .await;
    wait_for("the sticker to be counted", || async {
        (rooms.list_used_stickers().await.unwrap() == [&*cat]).then_some(())
    })
    .await;
    assert!(zoo.send_sticker("mxc://localhost/none", "").await.is_err());

    // The room's own, apart from the user's.
    assert!(zoo.list_own_packs().await.unwrap().is_empty());
    assert_eq!(zoo.add_picture("", "zebra", file).await.unwrap(), "zebra");
    assert_eq!(zoo.add_picture("", "zebra", file).await.unwrap(), "zebra2");
    zoo.remove_picture("", "zebra").await.unwrap();
    wait_for("the room's pack", || async {
        let packs = zoo.list_own_packs().await.unwrap();
        let [pack] = &packs[..] else { return None };
        (pack.pictures.len() == 1 && pack.pictures[0].0 == "zebra2").then_some(())
    })
    .await;
    zoo.remove_picture("", "zebra2").await.unwrap();
    wait_for("it to be gone", || async {
        zoo.list_own_packs().await.unwrap().is_empty().then_some(())
    })
    .await;

    // Moved to that room; the space has none any more.
    let places = rooms.list_emoji_places().await.unwrap();
    assert!(places.iter().any(|p| p.0 == id && !p.2) && places.iter().any(|p| p.0 == space && p.2));
    rooms.set_emoji_place(&id).await.unwrap();
    assert_eq!(text(&rooms.get_emoji().await.unwrap(), "room"), id);
    assert_eq!(names().await, ["cat", "dog"]);
    rooms.remove_emoji("dog").await.unwrap();
    assert_eq!(names().await, ["cat"]);
    // It's the user's own, not listed among those of rooms.
    assert!(rooms.list_packs().await.unwrap().is_empty());
    rooms.set_emoji_place("").await.unwrap();
    assert!(names().await.is_empty());

    assert!(!rooms.get_emoji_reactions().await.unwrap());
    rooms.set_emoji_reactions(true).await.unwrap();
    assert!(rooms.get_emoji_reactions().await.unwrap());
}

/// A newer room takes the old one's place, in its space too, and everyone is
/// invited.
#[tokio::test]
async fn a_newer_room() {
    let Some(url) = server() else { return };
    let ash_elsewhere = other_device(&url, "ash").await;
    let elm = other_device(&url, "elm").await;
    let mut ask = matrix_sdk::ruma::api::client::room::create_room::v3::Request::new();
    ask.name = Some("Old Hut".into());
    ask.room_version = Some("9".try_into().unwrap());
    ask.invite = vec!["@elm:localhost".try_into().unwrap()];
    let old = ash_elsewhere.create_room(ask).await.unwrap();
    let old = old.room_id().to_owned();
    elm.join_room_by_id(&old).await.unwrap();
    let (ash, path) = signed_in(&url, "ash").await;
    let rooms = ash.rooms(&path).await;
    ash.wait_room(&path, &old, "Elm", |r| number(r, "members") == 2)
        .await;
    let space = rooms.create_space("Village", "", "").await.unwrap();
    rooms.add_to_space(&space, old.as_str()).await.unwrap();
    let space = matrix_sdk::ruma::RoomId::parse(&space).unwrap();
    let children = |r: &Dict| -> Vec<String> {
        let all = r.get("children").and_then(|v| v.try_clone().ok());
        all.and_then(|v| v.try_into().ok()).unwrap_or_default()
    };
    ash.wait_room(&path, &space, "the hut", |r| children(r) == [old.as_str()])
        .await;

    let hut = ash.open(&path, old.as_str()).await;
    assert!(hut.can_be_newer().await.unwrap());
    let new = hut.upgrade().await.unwrap();
    let new_id = matrix_sdk::ruma::RoomId::parse(&new).unwrap();
    ash.wait_room(&path, &new_id, "the new hut", |r| {
        text(r, "name") == "Old Hut"
    })
    .await;
    ash.wait_room(&path, &space, "only the new hut", |r| {
        children(r) == [&*new]
    })
    .await;
    wait_for("the old one to say so", || async {
        (!hut.can_be_newer().await.unwrap()).then_some(())
    })
    .await;
    wait_for("Elm's invitation", || async {
        elm.join_room_by_id(&new_id).await.ok()
    })
    .await;
}

/// Each account has a color and an icon of its own.
#[tokio::test]
async fn telling_accounts_apart() {
    let Some(url) = server() else { return };
    other_device(&url, "mark-liv").await;
    other_device(&url, "mark-max").await;
    let (spoon, liv_path) = signed_in(&url, "mark-liv").await;
    let max_path = spoon.add("mark-max", "password", &url).await.unwrap();
    let (liv, max) = (
        spoon.account(&liv_path).await,
        spoon.account(&max_path).await,
    );
    let (color, icon, listed) = liv.get_mark().await.unwrap();
    let other = max.get_mark().await.unwrap();
    assert!(listed && other.0 != color && other.1 != icon);
    assert!(max.set_color(&color).await.is_err());
    assert!(max.set_icon(&icon).await.is_err());
    assert!(max.set_color("blue").await.is_err());
    assert!(max.set_icon("spoon").await.is_err());
    max.set_color("#102030").await.unwrap();
    max.set_icon("cat").await.unwrap();
    max.set_listed(false).await.unwrap();
    let daemon = spoon.daemon().await;
    assert_eq!(daemon.mark_style().await.unwrap(), "ring");
    daemon.set_mark_style("badge").await.unwrap();

    // It's kept, and free again once an account is gone.
    let spoon = TestDaemon::start_on(spoon.quit().await).await;
    let max = spoon.account(&max_path).await;
    let kept = max.get_mark().await.unwrap();
    assert_eq!(kept, ("#102030".into(), "cat".into(), false));
    let daemon = spoon.daemon().await;
    assert_eq!(daemon.mark_style().await.unwrap(), "badge");
    daemon.remove_account(&liv_path).await.unwrap();
    max.set_color(&color).await.unwrap();
    max.set_icon(&icon).await.unwrap();
}

/// Files wait with the text until it's sent, also when Spoon starts again and
/// the originals are gone.
#[tokio::test]
async fn files_wait_with_a_draft() {
    let Some(url) = server() else { return };
    let june_elsewhere = other_device(&url, "june").await;
    let (june, path) = signed_in(&url, "june").await;
    let rooms = june.rooms(&path).await;
    let id = rooms
        .create_room("Attic", "", "", false, vec![], "", false)
        .await
        .unwrap();
    let room_id: &matrix_sdk::ruma::RoomId = id.as_str().try_into().unwrap();
    june.wait_room(&path, room_id, "the attic", |_| true).await;
    let place = tempfile::tempdir().unwrap();
    let file = place.path().join("the box.bin");
    // More than is copied at once.
    let content: Vec<u8> = (0..300_000u32).map(|n| (n * 7 % 251) as u8).collect();
    std::fs::write(&file, &content).unwrap();
    let from = file.to_str().unwrap();
    let kept = rooms.attach_file(&id, from, false).await.unwrap();
    let other = rooms.attach_file(&id, from, true).await.unwrap();
    assert!(!kept.is_empty() && kept != other);
    std::fs::remove_file(&file).unwrap();
    june.wait_room(&path, room_id, "two files", |r| {
        r.contains_key("draft-files") && number_of(r, "draft-files") == 2
    })
    .await;

    // On the disk they can't be read.
    let dir = june.dir.path().to_owned();
    let mut found = 0;
    let mut look = vec![dir];
    while let Some(dir) = look.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                look.push(path);
            } else if path.file_name().unwrap().to_string_lossy() == kept {
                let bytes = std::fs::read(path).unwrap();
                assert_eq!(bytes.len(), content.len());
                assert_ne!(bytes, content);
                found += 1;
            }
        }
    }
    assert_eq!(found, 1);

    let june = TestDaemon::start_on(june.quit().await).await;
    let rooms = june.rooms(&path).await;
    let all = rooms.list_attached(&id).await.unwrap();
    let name = "the box.bin".to_owned();
    assert_eq!(
        all,
        [
            (kept.clone(), name.clone(), false),
            (other.clone(), name, true)
        ]
    );
    let back = place.path().join("back.bin");
    let to = back.to_str().unwrap();
    rooms.restore_attached(&id, &kept, to).await.unwrap();
    assert_eq!(std::fs::read(&back).unwrap(), content);
    rooms.forget_attached(&id, &kept).await.unwrap();
    assert!(rooms.restore_attached(&id, &kept, to).await.is_err());
    assert_eq!(rooms.list_attached(&id).await.unwrap().len(), 1);

    // A caption is like any other text: with people, and in answer to others.
    june.wait_state(&path, state::CONNECTED).await;
    let attic = june.open(&path, &id).await;
    attic.send("Look", "", &[]).await.unwrap();
    let first = wait_message(&attic, "Look", |i| text(i, "state") == "sent").await;
    let me = [("@june".to_owned(), "@june:localhost".to_owned())];
    attic
        .send_file(to, "For **@june**", text(&first, "id"), &me, &Dict::new())
        .await
        .unwrap();
    let sent = wait_message(&attic, "For **@june**", |i| text(i, "state") == "sent").await;
    assert_eq!(text(&sent, "filename"), "back.bin");
    assert_eq!(text(&sent, "reply-body"), "Look");
    assert!(text(&sent, "markup").contains("<b><a href="), "{sent:?}");
    drop(june_elsewhere);

    // A large photo, smaller if that's wanted.
    let mut seed = 1u32;
    let noise = image::RgbImage::from_fn(1000, 700, |_, _| {
        image::Rgb([0; 3].map(|_: u8| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 24) as u8
        }))
    });
    let photo = place.path().join("noise.png");
    noise.save(&photo).unwrap();
    let size = std::fs::metadata(&photo).unwrap().len();
    let photo = photo.to_str().unwrap();
    assert!(rooms.can_compress(photo).await.unwrap());
    assert!(!rooms.can_compress(to).await.unwrap());
    let mut about = Dict::new();
    about.insert("compress".into(), true.into());
    for (caption, about) in [("small", &about), ("large", &Dict::new())] {
        attic
            .send_file(photo, caption, "", &[], about)
            .await
            .unwrap();
        let sent = wait_message(&attic, caption, |i| text(i, "state") == "sent").await;
        let name = text(&sent, "filename");
        assert_eq!(name == "noise.jpg", caption == "small", "{name}");
        assert_eq!(number(&sent, "size") < size, caption == "small");
    }
}

fn number_of(dict: &Dict, key: &str) -> u32 {
    dict[key].downcast_ref().unwrap()
}
