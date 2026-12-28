//! The bridge between GTK's main loop and the daemon.
//!
//! zbus runs on a small tokio runtime of its own. The UI awaits results with
//! [`run`], and daemon signals reach the main loop through channels made by
//! [`forward`], so no GTK object ever leaves the main thread.

use std::future::Future;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::{Stream, StreamExt};
use tokio::runtime::Runtime;

pub fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("tokio runtime")
    })
}

/// How many of [`finally`]'s calls are still on their way.
static LAST_WORDS: AtomicUsize = AtomicUsize::new(0);

/// Makes a call that nothing waits for, but that must arrive even if the
/// window closes now.
pub fn finally(call: impl Future<Output = ()> + Send + 'static) {
    LAST_WORDS.fetch_add(1, Ordering::SeqCst);
    runtime().spawn(async move {
        call.await;
        LAST_WORDS.fetch_sub(1, Ordering::SeqCst);
    });
}

/// Waits for those calls, though not for long, before the process ends.
pub fn finish() {
    for _ in 0..200 {
        if LAST_WORDS.load(Ordering::SeqCst) == 0 {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Runs `future` on the D-Bus runtime and waits for it from the main loop.
pub async fn run<F>(future: F) -> F::Output
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    runtime().spawn(future).await.expect("D-Bus task panicked")
}

/// Pumps a stream from the D-Bus runtime into a channel the main loop reads.
pub fn forward<S, T, Fut>(make: impl FnOnce() -> Fut + Send + 'static) -> async_channel::Receiver<T>
where
    Fut: Future<Output = Option<S>> + Send + 'static,
    S: Stream<Item = T> + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = async_channel::unbounded();
    runtime().spawn(async move {
        let Some(stream) = make().await else { return };
        let mut stream = std::pin::pin!(stream);
        while let Some(item) = stream.next().await {
            if tx.send(item).await.is_err() {
                break;
            }
        }
    });
    rx
}

/// The session bus connection, opened on first use.
pub async fn bus() -> zbus::Result<zbus::Connection> {
    static BUS: tokio::sync::OnceCell<zbus::Connection> = tokio::sync::OnceCell::const_new();
    run(async {
        BUS.get_or_try_init(zbus::Connection::session)
            .await
            .cloned()
    })
    .await
}

/// A short, human message for a D-Bus error.
pub fn explain(error: &zbus::Error) -> String {
    match error {
        zbus::Error::MethodError(_, Some(text), _) => text.clone(),
        zbus::Error::FDO(e) => match e.as_ref() {
            zbus::fdo::Error::InvalidArgs(t)
            | zbus::fdo::Error::Failed(t)
            | zbus::fdo::Error::AccessDenied(t) => t.clone(),
            other => other.to_string(),
        },
        other => other.to_string(),
    }
}

/// Declines a room's call, for a notification's button.
pub async fn decline_call(account: &str, room: &str) -> zbus::Result<()> {
    rooms(account).await?.decline_call(room).await
}

/// Marks a room as read, for a notification's button.
pub async fn mark_read(account: &str, room: &str) -> zbus::Result<()> {
    rooms(account).await?.set_unread(room, false).await
}

async fn rooms(account: &str) -> zbus::Result<spoon_dbus::RoomsProxy<'static>> {
    spoon_dbus::RoomsProxy::builder(&bus().await?)
        .path(account.to_owned())?
        .build()
        .await
}
