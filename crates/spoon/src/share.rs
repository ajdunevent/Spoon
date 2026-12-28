//! Sharing the screen, or a window, in a call.
//!
//! Spoon never sees a screen by itself: the desktop's portal asks the user what
//! to share, and passes on only that, through PipeWire.
//! `SPOON_SCREEN_SOURCE` (a GStreamer source description) takes its place, for
//! trying things out.

use std::os::fd::{IntoRawFd, OwnedFd};

use adw::glib;
use ashpd::desktop::PersistMode;
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use futures_util::StreamExt;
use spoon_call::{View, gst};
use tokio::sync::oneshot;

use crate::capture::{self, Running};
use crate::client::run;

/// What's being shared. It ends when this is dropped.
pub struct Shared {
    running: Running,
    /// Tells the portal, by being dropped.
    _session: Option<oneshot::Sender<()>>,
}

impl Shared {
    pub fn pipeline(&self) -> &gst::Pipeline {
        &self.running.pipeline
    }
}

pub enum Failed {
    /// The user would rather not.
    Cancelled,
    Broken(String),
}

impl From<ashpd::Error> for Failed {
    fn from(e: ashpd::Error) -> Self {
        match e {
            ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled) => Self::Cancelled,
            e => Self::Broken(e.to_string()),
        }
    }
}

/// Whether the desktop lets apps share anything, without asking the user.
pub async fn is_possible() -> bool {
    if std::env::var_os("SPOON_SCREEN_SOURCE").is_some() {
        return true;
    }
    let sources = run(async { Screencast::new().await?.available_source_types().await });
    let there_is = |s: SourceType| s.intersects(SourceType::MONITOR | SourceType::WINDOW);
    sources.await.is_ok_and(there_is)
        && gst::init().is_ok()
        && gst::ElementFactory::find("pipewiresrc").is_some()
}

/// Lets the user choose what to share, and starts. The receiver hears of the
/// end, when it's the desktop that stops it: its own button, or a window that
/// was closed.
pub async fn start() -> Result<(Shared, oneshot::Receiver<()>), Failed> {
    let (ended, end) = oneshot::channel();
    let (source, portal, session) = match std::env::var("SPOON_SCREEN_SOURCE") {
        Ok(source) => {
            // Never by itself.
            glib::spawn_future_local(async move {
                let _ended = ended;
                std::future::pending::<()>().await;
            });
            (source, None, None)
        }
        Err(_) => {
            let (node, remote, session) = run(ask(ended)).await?;
            let copy = remote.try_clone();
            let copy = copy.map_err(|e| Failed::Broken(e.to_string()))?;
            // Nothing comes while nothing changes: now and then, once more what
            // there was, for those who join later.
            let source = format!(
                "pipewiresrc fd={} path={node} always-copy=true do-timestamp=true keepalive-time=500",
                copy.into_raw_fd()
            );
            (source, Some(remote), Some(session))
        }
    };
    // The small picture only tells that there's something.
    let described = format!(
        "{source} ! videoconvert ! tee name=t \
         t. ! queue leaky=downstream max-size-buffers=1 ! videoscale ! videoconvert \
         ! video/x-raw,format=RGBA,width=16,height=16 \
         ! appsink name=preview max-buffers=1 drop=true sync=false {}",
        spoon_call::branch("t", View::Screen)
    );
    let running = capture::play(described, portal).await;
    let shared = Shared {
        running: running.map_err(Failed::Broken)?,
        _session: session,
    };
    Ok((shared, end))
}

async fn ask(ended: oneshot::Sender<()>) -> Result<(u32, OwnedFd, oneshot::Sender<()>), Failed> {
    let portal = Screencast::new().await?;
    let session = portal.create_session(Default::default()).await?;
    let mut options = SelectSourcesOptions::default()
        .set_sources(SourceType::MONITOR | SourceType::WINDOW)
        .set_persist_mode(PersistMode::DoNot);
    // Pointing at things helps, but not every desktop can show it.
    let pointer = portal.available_cursor_modes().await.unwrap_or_default();
    if pointer.contains(CursorMode::EMBEDDED) {
        options = options.set_cursor_mode(CursorMode::EMBEDDED);
    }
    let asked = async {
        portal.select_sources(&session, options).await?.response()?;
        let started = portal.start(&session, None, Default::default()).await?;
        let node = started
            .response()?
            .streams()
            .first()
            .map(|s| s.pipe_wire_node_id());
        let remote = portal
            .open_pipe_wire_remote(&session, Default::default())
            .await?;
        Ok::<_, ashpd::Error>((node, remote))
    };
    let (node, remote) = match asked.await {
        Ok((Some(node), remote)) => (node, remote),
        failed => {
            let _ = session.close().await;
            return Err(match failed {
                Err(e) => e.into(),
                Ok(_) => Failed::Broken("nothing was chosen".into()),
            });
        }
    };
    let (stop, stopped) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let closed = async {
            match session.receive_closed().await {
                Ok(mut closed) => {
                    closed.next().await;
                }
                Err(_) => std::future::pending().await,
            }
        };
        tokio::select! {
            () = closed => {
                let _ = ended.send(());
            }
            _ = stopped => {
                let _ = session.close().await;
            }
        }
    });
    Ok((node, remote, stop))
}
