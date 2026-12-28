//! Making way for a newer version.
//!
//! An update leaves this process running, as it was. Flatpak then puts a file
//! named `.updated` in the old version's `/app`. The daemon watches for that
//! and has the Flatpak portal start the newest version, which replaces it. A
//! window that finds an older daemon asks for the same (see `replace_outdated`
//! there).
//!
//! Two daemons must never have the same data open. The new one queues for the
//! bus name and asks the old one to step aside until it agrees, which it does
//! once there is nothing to interrupt. The old one closes everything, and its
//! name goes to the new one as it ends. If the user quits it meanwhile, the
//! new one ends too: only an agreement lets it take over.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::Context;
use rustix::fs::inotify;
use spoon_dbus::{DAEMON_BUS_NAME, DaemonProxy};
use tokio::io::unix::AsyncFd;
use tokio::sync::watch;
use zbus::fdo::{RequestNameFlags, RequestNameReply};
use zbus::proxy::CacheProperties;
use zbus::zvariant::{Fd, Value};

use crate::daemon::Accounts;

/// Started like this, a daemon takes over from the one that is running.
const REPLACE: &str = "--replace";

const PORTAL: &str = "org.freedesktop.portal.Flatpak";
const PORTAL_PATH: &str = "/org/freedesktop/portal/Flatpak";
const LATEST_VERSION: u32 = 2;

const MARK: &str = ".updated";
/// Flatpak is still busy with the update when the mark appears.
const FINISHING: Duration = Duration::from_secs(5);

/// How often to look whether there is still something to interrupt.
const AGAIN: Duration = Duration::from_secs(1);
/// How long the old daemon gets to close everything.
const CLOSING: Duration = Duration::from_secs(40);

static WORKING: AtomicUsize = AtomicUsize::new(0);

/// Something is being done that a restart would interrupt.
pub struct Working(());

pub fn working() -> Working {
    WORKING.fetch_add(1, Ordering::SeqCst);
    Working(())
}

impl Drop for Working {
    fn drop(&mut self) {
        WORKING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Whether something would be interrupted now, besides an open window.
pub async fn busy(accounts: &Accounts) -> bool {
    WORKING.load(Ordering::SeqCst) > 0 || accounts.busy().await
}

/// Claims the daemon's name on the bus. False if this one isn't needed.
pub async fn claim_name(bus: &zbus::Connection) -> anyhow::Result<bool> {
    if !std::env::args().any(|a| a == REPLACE) {
        let claimed = bus
            .request_name_with_flags(DAEMON_BUS_NAME, RequestNameFlags::DoNotQueue.into())
            .await;
        if let Err(e) = &claimed {
            tracing::info!("another Spoon daemon is running ({e}); leaving it to that one");
        }
        return Ok(claimed.is_ok());
    }
    let dbus = zbus::fdo::DBusProxy::new(bus).await?;
    // Asked for by hand: zbus would take being in the queue for having it.
    let name = zbus::names::WellKnownName::try_from(DAEMON_BUS_NAME)?;
    // None of the flags: the default ones include not to queue.
    let none = RequestNameFlags::DoNotQueue & RequestNameFlags::AllowReplacement;
    let asked = dbus.request_name(name.clone(), none).await?;
    if asked != RequestNameReply::InQueue {
        tracing::info!("no other Spoon daemon is running; nothing to replace");
        return Ok(false);
    }
    let old = DaemonProxy::builder(bus)
        .cache_properties(CacheProperties::No)
        .build()
        .await?;
    let me = bus.unique_name().context("no name on the bus")?;
    let mine = || async {
        let owner = dbus.get_name_owner(name.clone().into()).await;
        owner.is_ok_and(|o| o == *me)
    };
    tracing::info!("waiting for the older daemon to step aside");
    loop {
        // Gone without agreeing: it was told to quit.
        if mine().await {
            tracing::info!("the older daemon was quit; not taking over");
            return Ok(false);
        }
        match tokio::time::timeout(Duration::from_secs(30), old.step_aside(false)).await {
            Ok(Ok(true)) => break,
            Ok(Ok(false)) | Err(_) => {}
            Ok(Err(e)) => {
                tracing::info!("the older daemon can't step aside: {e}");
                // Still starting, or on its way out.
                let error = e.to_string();
                let soon = error.contains(".Unknown") && !error.contains(".UnknownMethod");
                if !soon && !mine().await {
                    return Ok(false);
                }
            }
        }
        tokio::time::sleep(AGAIN).await;
    }
    let taken = tokio::time::timeout(CLOSING, async {
        while !mine().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    if taken.await.is_err() {
        tracing::warn!("another daemon took over instead");
        return Ok(false);
    }
    tracing::info!("took over from the older daemon");
    Ok(true)
}

/// The directory that is marked, if this could be updated under our feet.
fn app_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("SPOON_TEST_APP_DIR") {
        return Some(dir.into());
    }
    let flatpak = Path::new("/.flatpak-info").exists();
    flatpak.then(|| "/app".into())
}

/// Waits until this version has been replaced on disk by a newer one.
async fn updated(dir: &Path) -> anyhow::Result<()> {
    let flags = inotify::CreateFlags::NONBLOCK | inotify::CreateFlags::CLOEXEC;
    // SAFETY: it owns the descriptor, which nothing else closes.
    let events = unsafe { AsyncFd::register(inotify::init(flags)?) }?;
    let made = inotify::WatchFlags::CREATE
        | inotify::WatchFlags::MOVED_TO
        | inotify::WatchFlags::ATTRIB
        | inotify::WatchFlags::CLOSE_WRITE;
    inotify::add_watch(events.get_ref(), dir, made)?;
    // Only looked for once it's watched for, or one in between is missed.
    while !dir.join(MARK).exists() {
        let mut ready = events.readable().await?;
        // Whatever happened, the file itself is what counts. An app that is
        // removed gets a different one.
        let mut some = [0; 4096];
        while rustix::io::read(events.get_ref(), &mut some).is_ok_and(|n| n > 0) {}
        ready.clear_ready();
    }
    Ok(())
}

/// Starts the newest version once one is installed and nothing would be
/// interrupted. Inside Flatpak only.
pub async fn watch(
    bus: zbus::Connection,
    accounts: Arc<Accounts>,
    mut window: watch::Receiver<bool>,
) {
    let Some(dir) = app_dir() else { return };
    if let Err(e) = updated(&dir).await {
        tracing::warn!("can't tell when there is an update: {e:#}");
        return;
    }
    tracing::info!("a newer version is installed; starting it when nothing is going on");
    tokio::time::sleep(FINISHING).await;
    let mut wait = Duration::from_secs(60);
    loop {
        // An open window belongs to this version, and loses its place without
        // it.
        if window.wait_for(|open| !open).await.is_err() {
            return;
        }
        if busy(&accounts).await {
            tokio::time::sleep(AGAIN).await;
            continue;
        }
        match start_latest(&bus).await {
            Ok(()) => tracing::info!("started the newer version"),
            Err(e) => tracing::warn!("could not start the newer version: {e}"),
        }
        // It ends this one. If not, it couldn't start: perhaps later, or the
        // one after it.
        tokio::time::sleep(wait).await;
        wait = (wait * 4).min(Duration::from_secs(6 * 3600));
    }
}

async fn start_latest(bus: &zbus::Connection) -> zbus::Result<()> {
    let text = |s: &str| [s.as_bytes(), b"\0"].concat();
    let options: HashMap<&str, Value<'_>> = HashMap::new();
    let command = vec![text("spoon-daemon"), text(REPLACE)];
    let (fds, env) = (HashMap::<u32, Fd<'_>>::new(), HashMap::<&str, &str>::new());
    let asked = (text("/"), command, fds, env, LATEST_VERSION, options);
    bus.call_method(Some(PORTAL), PORTAL_PATH, Some(PORTAL), "Spawn", &asked)
        .await?;
    Ok(())
}
