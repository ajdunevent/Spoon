//! Whether a Spoon window is open, and what the user has in front of them.
//!
//! The window owns the bus name `net.dunevent.Spoon` for as long as it
//! exists, so the daemon watches that name instead of asking the window to
//! report in. It does report which room is on screen: messages there need no
//! notification.

use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use tokio::sync::watch;

pub struct Activity {
    present: watch::Receiver<bool>,
    /// Account path and room ID.
    viewing: Mutex<(String, String)>,
}

impl Activity {
    /// Starts watching for the window's bus name.
    pub async fn watch(bus: &zbus::Connection) -> zbus::Result<Arc<Self>> {
        let dbus = zbus::fdo::DBusProxy::new(bus).await?;
        let mut changes = dbus
            .receive_name_owner_changed_with_args(&[(0, spoon_dbus::APP_ID)])
            .await?;
        let name = zbus::names::BusName::try_from(spoon_dbus::APP_ID).expect("a valid name");
        let (tx, present) = watch::channel(dbus.name_has_owner(name).await.unwrap_or(false));
        let this = Arc::new(Self {
            present,
            viewing: Mutex::default(),
        });
        let activity = this.clone();
        tokio::spawn(async move {
            while let Some(change) = changes.next().await {
                if let Ok(args) = change.args() {
                    let present = args.new_owner().is_some();
                    if !present {
                        activity.set_viewing("/", "");
                    }
                    tx.send_replace(present);
                }
            }
        });
        Ok(this)
    }

    /// Follows whether a window is open.
    pub fn window(&self) -> watch::Receiver<bool> {
        self.present.clone()
    }

    pub fn set_viewing(&self, account: &str, room: &str) {
        *self.viewing.lock().unwrap() = (account.to_owned(), room.to_owned());
    }

    pub fn is_viewing(&self, account: &str, room: &str) -> bool {
        let viewing = self.viewing.lock().unwrap();
        *self.present.borrow() && viewing.0 == account && viewing.1 == room
    }
}
