//! Spoon daemon: owns the Matrix connections and exposes them on the session
//! bus.
//!
//! The daemon never loads GTK. It is D-Bus activatable as
//! `net.dunevent.Spoon.Daemon` and keeps running when no window is open.

// The SDK nests its futures deeply.
#![recursion_limit = "512"]

mod access;
mod account;
mod activity;
mod attached;
mod call;
mod daemon;
mod encryption;
mod i18n;
mod items;
mod login;
mod markup;
mod media;
mod notify;
mod own;
mod packs;
mod photo;
mod problem;
mod replies;
mod ring;
mod room;
mod rooms;
mod rules;
mod search;
mod secrets;
mod settings;
mod update;
mod used;
mod wake;

use std::os::unix::fs::DirBuilderExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Context;
use spoon_dbus::{DAEMON_BUS_NAME, ROOT_PATH};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;

/// How long closing everything may take. Then this process ends anyway: stuck,
/// it would keep the data locked and another one couldn't start.
const CLOSING: Duration = Duration::from_secs(30);

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    i18n::init();
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("SPOON_LOG")
                .unwrap_or_else(|_| "error,matrix_sdk::http_client=off,spoon_daemon=info".into()),
        )
        .init();

    // Only one daemon, ever, on this data: two would both use the same device
    // and corrupt its encryption sessions. The bus name is claimed first, and
    // the data directory stays locked.
    let connection = zbus::connection::Builder::session()?
        .build()
        .await
        .context("could not connect to the session bus")?;
    // The object server first: until the objects are there, calls get an
    // error at once (which callers retry) instead of no answer at all.
    let _ = connection.object_server();
    if !update::claim_name(&connection).await? {
        return Ok(());
    }
    let dir = login::data_dir();
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    // Both the folder itself and a file in it, which is what versions before
    // 0.1.6 look at. Two daemons on the same data break its database, download
    // the same again and again, and lose the sign-in: a file that can be
    // deleted isn't enough.
    let lock = (
        std::fs::File::open(&dir)?,
        std::fs::File::create(dir.join("daemon.lock"))?,
    );
    // A daemon that just quit may still be letting go: give it the time it has.
    let mut tries = 0;
    while lock.0.try_lock().is_err() || lock.1.try_lock().is_err() {
        tries += 1;
        if tries > 200 {
            tracing::info!("another Spoon daemon has this data open; leaving it to that one");
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    let followed = Arc::new(AtomicBool::new(false));
    let (quit, mut quit_asked) = watch::channel(false);
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let stop = async {
        tokio::select! {
            _ = quit_asked.wait_for(|quit| *quit) => {
                tracing::info!("quit requested over D-Bus");
                true
            }
            _ = interrupt.recv() => {
                tracing::info!("interrupted");
                false
            }
            // Such as at the end of the session: it's back with the next one.
            _ = terminate.recv() => {
                tracing::info!("terminated");
                false
            }
            // Nobody can reach this daemon any more, not even to end it, and
            // the next one needs the data.
            () = connection.closed() => {
                tracing::info!("cut off from the session bus");
                false
            }
        }
    };
    tokio::pin!(stop);

    // The keyring can stay locked for a long time after login: being told to
    // stop must work then too.
    let secrets = tokio::select! {
        _ = &mut stop => return Ok(()),
        secrets = open_secrets() => secrets,
    };
    let activity = activity::Activity::watch(&connection).await?;
    let mut window = activity.window();
    let present = activity.window();
    let settings = settings::Settings::load(dir.join("settings.json"));
    let accounts = daemon::Accounts::new(account::Shared {
        bus: connection.clone(),
        secrets: Arc::new(secrets),
        activity,
        settings: settings.clone(),
    });
    let server = connection.object_server();
    server.at(ROOT_PATH, zbus::fdo::ObjectManager).await?;
    accounts.load().await?;
    // The root object last: callers find the accounts already there.
    let root = daemon::Daemon {
        accounts: accounts.clone(),
        settings: settings.clone(),
        quit: quit.clone(),
        followed: followed.clone(),
        window: present.clone(),
    };
    server.at(ROOT_PATH, root).await?;
    tokio::spawn(wake::watch(accounts.clone()));
    tokio::spawn(wake::watch_network(connection.clone(), accounts.clone()));
    tokio::spawn(update::watch(connection.clone(), accounts.clone(), present));
    tokio::spawn(wake::keep_status(connection.clone(), accounts.clone()));
    // Without Run in Background, closing the window ends the daemon too.
    let kept = settings.clone();
    tokio::spawn(async move {
        while window.changed().await.is_ok() {
            if !*window.borrow_and_update() && !settings.get().run_in_background {
                tracing::info!("window closed and not running in the background");
                let _ = quit.send(true);
            }
        }
    });
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        "{DAEMON_BUS_NAME} is running"
    );

    let quits = stop.await;
    std::thread::spawn(|| {
        std::thread::sleep(CLOSING);
        tracing::warn!("closing takes too long; ending without");
        std::process::exit(0);
    });
    if quits && !followed.load(Ordering::Relaxed) {
        notify::clear(&connection, &kept).await;
    }
    // First, so that no window takes this for a daemon without accounts.
    let _ = server.remove::<daemon::Daemon, _>(ROOT_PATH).await;
    accounts.stop_all().await;
    // Held until the process ends, and with it whatever still has data open.
    std::mem::forget(lock);
    Ok(())
}

/// Waits until the keyring is there and unlocked.
async fn open_secrets() -> secrets::Secrets {
    loop {
        // An attempt can hang while the keyring waits to be unlocked.
        let opened = tokio::time::timeout(Duration::from_secs(30), secrets::Secrets::open())
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("the keyring didn't answer")));
        match opened {
            Ok(secrets) => return secrets,
            Err(e) => tracing::info!("waiting for the keyring: {e:#}"),
        }
        tokio::time::sleep(Duration::from_secs(15)).await;
    }
}
