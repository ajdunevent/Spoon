//! Helpers for the end-to-end tests: a real daemon on a private bus.
//!
//! Tests that need a homeserver are skipped unless run through
//! `tests/server/run.sh`.

#![allow(dead_code)]

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use matrix_sdk::Client;
use matrix_sdk::ruma::RoomId;
use matrix_sdk::ruma::api::client::account::register::v3::Request as RegisterRequest;
use matrix_sdk::ruma::api::client::uiaa::{AuthData, Dummy};
use spoon_dbus::{AccountProxy, DaemonProxy, Dict, EncryptionProxy, RoomProxy, RoomsProxy};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};
use zbus::proxy::CacheProperties;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

/// A private bus with a daemon on it; both are killed when dropped.
pub struct TestDaemon {
    child: Child,
    address: String,
    pub bus: zbus::Connection,
    pub dir: Arc<tempfile::TempDir>,
    _dbus: Child,
}

fn run_daemon(address: &str, dir: &tempfile::TempDir, version: &str, args: &[&str]) -> Child {
    std::fs::create_dir_all(dir.path().join(version)).unwrap();
    Command::new(env!("CARGO_BIN_EXE_spoon-daemon"))
        .args(args)
        .env("DBUS_SESSION_BUS_ADDRESS", address)
        .env("SPOON_DATA_DIR", dir.path().join("data"))
        .env(
            "SPOON_TEST_PLAINTEXT_SECRETS_DIR",
            dir.path().join("secrets"),
        )
        .env("SPOON_TEST_VERSION", version)
        .env("SPOON_TEST_APP_DIR", dir.path().join(version))
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

impl TestDaemon {
    pub async fn start() -> Self {
        Self::start_on(Arc::new(tempfile::tempdir().unwrap())).await
    }

    /// On existing data, to test what survives a restart.
    pub async fn start_on(dir: Arc<tempfile::TempDir>) -> Self {
        let mut dbus = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("dbus-daemon is installed");
        let mut address = String::new();
        BufReader::new(dbus.stdout.take().unwrap())
            .read_line(&mut address)
            .await
            .unwrap();
        let address = address.trim();
        std::fs::create_dir_all(dir.path().join("secrets")).unwrap();
        let child = run_daemon(address, &dir, "0.1.9", &[]);
        let bus = zbus::connection::Builder::address(address)
            .unwrap()
            .build()
            .await
            .unwrap();
        let this = Self {
            child,
            address: address.to_owned(),
            bus,
            dir,
            _dbus: dbus,
        };
        wait_for("the daemon to answer", || async {
            this.daemon().await.list_accounts().await.ok()
        })
        .await;
        this
    }

    /// Starts a newer daemon beside this one, to take its place.
    pub fn replacement(&self) -> Child {
        run_daemon(&self.address, &self.dir, "0.1.10", &["--replace"])
    }

    /// Once that has taken over, and the old one ended well.
    pub async fn replaced_by(&mut self, new: Child) {
        let mut old = std::mem::replace(&mut self.child, new);
        let ended = timeout(Duration::from_secs(40), old.wait()).await;
        assert!(ended.expect("the old daemon ends").unwrap().success());
        wait_for("the new daemon to answer", || async {
            let daemon = self.daemon().await;
            daemon.list_accounts().await.ok()?;
            (daemon.version().await.unwrap() == "0.1.10").then_some(())
        })
        .await;
    }

    /// Waits until the daemon has ended.
    pub async fn ended(&mut self) {
        let ended = timeout(Duration::from_secs(15), self.child.wait()).await;
        assert!(ended.expect("the daemon quits").unwrap().success());
    }

    /// Ends the session bus, as if the daemon was cut off from it.
    pub async fn cut_off(&mut self) {
        self._dbus.kill().await.unwrap();
    }

    /// Kills the daemon, which can't tidy up.
    pub async fn killed(mut self) -> Arc<tempfile::TempDir> {
        self.child.kill().await.unwrap();
        self.dir.clone()
    }

    /// Asks the daemon to quit and waits until it has.
    pub async fn quit(mut self) -> Arc<tempfile::TempDir> {
        self.daemon().await.quit().await.unwrap();
        let status = timeout(Duration::from_secs(15), self.child.wait())
            .await
            .expect("the daemon quits")
            .unwrap();
        assert!(status.success());
        self.dir.clone()
    }

    pub async fn daemon(&self) -> DaemonProxy<'static> {
        DaemonProxy::builder(&self.bus)
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .unwrap()
    }

    pub async fn account(&self, path: &OwnedObjectPath) -> AccountProxy<'static> {
        AccountProxy::builder(&self.bus)
            .path(path.clone())
            .unwrap()
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .unwrap()
    }

    pub async fn rooms(&self, path: &OwnedObjectPath) -> RoomsProxy<'static> {
        RoomsProxy::builder(&self.bus)
            .path(path.clone())
            .unwrap()
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .unwrap()
    }

    pub async fn encryption(&self, path: &OwnedObjectPath) -> EncryptionProxy<'static> {
        EncryptionProxy::builder(&self.bus)
            .path(path.clone())
            .unwrap()
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .unwrap()
    }

    /// Opens a room that is, or soon will be, in the list.
    pub async fn open(&self, account: &OwnedObjectPath, id: &str) -> RoomProxy<'static> {
        let rooms = self.rooms(account).await;
        let path = wait_for("the room to open", || async {
            rooms.open_room(id).await.ok()
        })
        .await;
        RoomProxy::builder(&self.bus)
            .path(path)
            .unwrap()
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .unwrap()
    }

    pub async fn add(
        &self,
        user: &str,
        password: &str,
        url: &str,
    ) -> zbus::Result<OwnedObjectPath> {
        self.daemon()
            .await
            .add_account(
                &format!("@{user}:localhost"),
                password,
                HashMap::from([("homeserver", Value::from(url))]),
            )
            .await
    }

    pub async fn wait_state(&self, path: &OwnedObjectPath, wanted: &str) {
        let account = self.account(path).await;
        wait_for(&format!("the account to be {wanted}"), || async {
            (account.state().await.unwrap() == wanted).then_some(())
        })
        .await;
    }

    pub async fn wait_room(
        &self,
        path: &OwnedObjectPath,
        id: &RoomId,
        what: &str,
        check: impl Fn(&Dict) -> bool,
    ) -> Dict {
        let rooms = self.rooms(path).await;
        wait_for(what, || async {
            let list = rooms.list_rooms().await.unwrap();
            find(&list, id).filter(|r| check(r)).cloned()
        })
        .await
    }

    /// How many accounts have files or secrets left.
    pub fn leftovers(&self) -> (usize, usize) {
        let count =
            |dir: &str| std::fs::read_dir(self.dir.path().join(dir)).map_or(0, |d| d.count());
        (count("data/accounts"), count("secrets"))
    }
}

pub async fn wait_for<T, Fut>(what: &str, mut check: impl FnMut() -> Fut) -> T
where
    Fut: Future<Output = Option<T>>,
{
    timeout(Duration::from_secs(30), async {
        loop {
            if let Some(value) = check().await {
                return value;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

pub fn find<'a>(rooms: &'a [Dict], id: &RoomId) -> Option<&'a Dict> {
    rooms.iter().find(|r| text(r, "id") == id.as_str())
}

pub fn text<'a>(dict: &'a Dict, key: &str) -> &'a str {
    dict[key].downcast_ref().unwrap()
}

pub fn number(dict: &Dict, key: &str) -> u64 {
    dict[key].downcast_ref().unwrap()
}

pub fn flag(dict: &Dict, key: &str) -> bool {
    dict[key].downcast_ref().unwrap()
}

pub fn server() -> Option<String> {
    let url = std::env::var("SPOON_TEST_SERVER").ok();
    if url.is_none() {
        eprintln!("no homeserver; skipping (use tests/server/run.sh)");
    }
    url
}

/// Registers a user, and signs in as them on another device than Spoon's.
pub async fn other_device(url: &str, user: &str) -> Client {
    let client = Client::builder().homeserver_url(url).build().await.unwrap();
    let mut request = RegisterRequest::new();
    request.username = Some(user.to_owned());
    request.password = Some("password".to_owned());
    request.auth = Some(AuthData::Dummy(Dummy::new()));
    client.matrix_auth().register(request).await.unwrap();
    client
}

/// Passes connections on to a server until the task is aborted.
pub async fn proxy(listener: TcpListener, target: String) {
    let mut open = tokio::task::JoinSet::new();
    loop {
        let (mut from, _) = listener.accept().await.unwrap();
        let target = target.clone();
        open.spawn(async move {
            if let Ok(mut to) = TcpStream::connect(target).await {
                let _ = tokio::io::copy_bidirectional(&mut from, &mut to).await;
            }
        });
    }
}

/// Waits for a message with this text, and returns it.
pub async fn wait_message(room: &RoomProxy<'_>, body: &str, check: impl Fn(&Dict) -> bool) -> Dict {
    wait_for(&format!("the message {body:?}"), || async {
        let (_, items) = room.get_items().await.unwrap();
        items
            .into_iter()
            .find(|i| i.contains_key("body") && text(i, "body") == body && check(i))
    })
    .await
}

/// Passes connections on to a server, but lets nothing through while held.
pub async fn held_proxy(
    listener: TcpListener,
    target: String,
    held: tokio::sync::watch::Receiver<bool>,
) {
    async fn pass(
        mut from: impl AsyncRead + Unpin,
        mut to: impl AsyncWrite + Unpin,
        mut held: tokio::sync::watch::Receiver<bool>,
    ) {
        let mut some = vec![0; 16_384];
        while let Ok(n @ 1..) = from.read(&mut some).await {
            let _ = held.wait_for(|held| !held).await;
            if to.write_all(&some[..n]).await.is_err() {
                return;
            }
        }
    }
    let mut open = tokio::task::JoinSet::new();
    loop {
        let (from, _) = listener.accept().await.unwrap();
        let (target, held) = (target.clone(), held.clone());
        open.spawn(async move {
            if let Ok(to) = TcpStream::connect(target).await {
                let ((a, b), (c, d)) = (from.into_split(), to.into_split());
                tokio::select! {
                    () = pass(a, d, held.clone()) => {}
                    () = pass(c, b, held) => {}
                }
            }
        });
    }
}

/// The part of the desktop that shows notifications.
#[derive(Clone, Default)]
pub struct Portal(pub Arc<Mutex<Vec<(String, Option<HashMap<String, OwnedValue>>)>>>);

#[zbus::interface(name = "org.freedesktop.portal.Notification")]
impl Portal {
    fn add_notification(&self, id: String, notification: HashMap<String, OwnedValue>) {
        self.0.lock().unwrap().push((id, Some(notification)));
    }

    fn remove_notification(&self, id: String) {
        self.0.lock().unwrap().push((id, None));
    }
}
