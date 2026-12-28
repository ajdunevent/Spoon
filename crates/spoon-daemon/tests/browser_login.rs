//! Signing in with the browser, through the Matrix Authentication Service.
//! Run through `tests/server/run-mas.sh`; skipped otherwise.

mod common;

use std::time::Duration;

use common::*;
use futures_util::StreamExt;
use spoon_dbus::state;
use tokio::process::Command;
use tokio::time::timeout;

#[tokio::test]
async fn sign_in_with_the_browser() {
    let Ok(url) = std::env::var("SPOON_TEST_MAS") else {
        eprintln!("no authentication service; skipping (use tests/server/run-mas.sh)");
        return;
    };
    let spoon = TestDaemon::start().await;
    let daemon = spoon.daemon().await;

    // Given up: nothing stays behind.
    let (id, _) = daemon.begin_login(&url).await.unwrap();
    assert_eq!(spoon.leftovers(), (1, 0));
    daemon.cancel_login(&id).await.unwrap();
    wait_for("the attempt to be cleaned up", || async {
        (spoon.leftovers() == (0, 0)).then_some(())
    })
    .await;

    let mut finished = daemon.receive_login_finished().await.unwrap();
    let (id, page) = daemon.begin_login(&url).await.unwrap();
    let browser = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/server/browser.py");
    let output = Command::new("python3")
        .args([browser, &page, "olive", "password"])
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let signal = timeout(Duration::from_secs(20), finished.next())
        .await
        .unwrap()
        .unwrap();
    let args = signal.args().unwrap();
    assert_eq!((args.id.as_str(), args.error.as_str()), (&*id, ""));
    let path = args.account.clone();
    spoon.wait_state(&path, state::CONNECTED).await;
    let account = spoon.account(&path).await;
    assert_eq!(account.user_id().await.unwrap(), "@olive:localhost");
    let device = account.device_id().await.unwrap();

    // The session is renewed (the test server's lasts a minute), and the new
    // one is kept: it works after a restart too.
    let secret = |spoon: &TestDaemon| {
        let file = std::fs::read_dir(spoon.dir.path().join("secrets"))
            .unwrap()
            .next();
        std::fs::read(file.unwrap().unwrap().path()).unwrap()
    };
    let first = secret(&spoon);
    timeout(Duration::from_secs(120), async {
        while secret(&spoon) == first {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    })
    .await
    .expect("the tokens are renewed and saved");
    let spoon = TestDaemon::start_on(spoon.quit().await).await;
    spoon.wait_state(&path, state::CONNECTED).await;
    assert_eq!(
        spoon.account(&path).await.device_id().await.unwrap(),
        device
    );
    let rooms = spoon.rooms(&path).await;
    rooms
        .create_room("Still in", "", "", false, vec![], "", false)
        .await
        .unwrap();

    spoon.daemon().await.remove_account(&path).await.unwrap();
    assert_eq!(spoon.leftovers(), (0, 0));
}

#[tokio::test]
async fn servers_with_only_passwords_say_so() {
    let Some(url) = server() else { return };
    let spoon = TestDaemon::start().await;
    let error = spoon.daemon().await.begin_login(&url).await.unwrap_err();
    assert!(error.to_string().contains("NotSupported"), "{error}");
    assert_eq!(spoon.leftovers(), (0, 0));
}
