//! Desktop notifications, through the Notification portal.
//!
//! A room has at most one: the newest message, or how many there are and the
//! newest. It goes once the room is read, here or on another device. The
//! unread counts it follows are the SDK's, which apply the user's push rules
//! after decrypting, so what notifies here is what notifies in Element.
//!
//! Clicking one activates the window with `app.open-room`; the window is
//! D-Bus activatable, so that works whether or not it is running.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use matrix_sdk::Client;
use zbus::zvariant::Value;

use crate::activity::Activity;
use crate::i18n::{fill, gettext, ngettext};
use crate::rooms::{RoomList, Summary};
use crate::settings::Settings;
use crate::{media, update};

/// How long new messages are gathered into one alert.
const GATHER: Duration = Duration::from_millis(1200);
/// How long to wait for a picture: the message matters more.
const PICTURE: Duration = Duration::from_secs(3);

#[derive(Clone)]
pub struct Notifier {
    pub bus: zbus::Connection,
    pub client: Client,
    pub activity: Arc<Activity>,
    pub settings: Arc<Settings>,
    /// The account's object path.
    pub account: String,
    /// Rooms with a notification showing, and ones about to get one.
    pub shown: Arc<Mutex<HashSet<String>>>,
}

impl Notifier {
    pub fn id(&self, room: &str) -> String {
        // The portal is particular about IDs.
        format!("{}{room}", self.account)
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect()
    }

    /// Whether a room has one, also for the next daemon: they stay when this
    /// one ends, in whatever way.
    fn set_shown(&self, room: &str, on: bool) -> bool {
        let changed = {
            let mut shown = self.shown.lock().unwrap();
            match on {
                true => shown.insert(room.to_owned()),
                false => shown.remove(room),
            }
        };
        let me = self.client.user_id().map_or("", |u| u.as_str());
        self.settings.set_shown(me, room, on);
        changed
    }

    /// Takes over those left showing by the daemon before.
    pub fn recall(&self, list: &RoomList) {
        let me = self.client.user_id().map_or("", |u| u.as_str());
        let left = self.settings.shown(me, list.ids());
        let ids = left.iter().map(|room| self.id(room));
        SHOWING.lock().unwrap().ids.extend(ids);
        self.shown.lock().unwrap().extend(left.iter().cloned());
        for room in left {
            let now = list.get(&room);
            if now.is_none_or(|r| r.messages == 0 && r.membership != "invited") {
                self.withdraw(&room);
            }
        }
    }

    /// Takes back those of an account that's being removed.
    pub async fn withdraw_all(&self) {
        let rooms = self.shown.lock().unwrap().clone();
        for room in rooms {
            self.set_shown(&room, false);
            remove(&self.bus, &self.id(&room)).await;
        }
    }

    /// A room's entry in the list changed.
    pub fn changed(&self, list: &RoomList, room: &str, old: Option<&Summary>, new: &Summary) {
        let was = old.map_or(0, |o| o.unread);
        let invited = new.membership == "invited" && old.is_none_or(|o| o.membership != "invited");
        if new.unread > was || invited {
            if self.activity.is_viewing(&self.account, room) {
                return;
            }
            self.set_shown(room, true);
            let (this, list, room) = (self.clone(), list.clone(), room.to_owned());
            let working = update::working();
            tokio::spawn(async move {
                let _working = working;
                tokio::time::sleep(GATHER).await;
                this.show(&list, &room).await;
            });
        } else if new.unread == 0 && new.membership != "invited" {
            self.withdraw(room);
        }
    }

    pub fn withdraw(&self, room: &str) {
        if !self.set_shown(room, false) {
            return;
        }
        let (bus, id) = (self.bus.clone(), self.id(room));
        tokio::spawn(async move { remove(&bus, &id).await });
    }

    async fn show(&self, list: &RoomList, room: &str) {
        // Read, opened or left meanwhile.
        let Some(now) = list.get(room) else { return };
        if self.activity.is_viewing(&self.account, room)
            || !self.shown.lock().unwrap().contains(room)
        {
            return;
        }
        let count = |n: u64| {
            let n = u32::try_from(n).unwrap_or(u32::MAX);
            let text = ngettext("{count} new message", "{count} new messages", n);
            fill(&text, &[("count", &n.to_string())])
        };
        let invited = now.membership == "invited";
        let body = if invited {
            gettext("You’re invited to join")
        } else if self.settings.get().hide_content {
            match now.unread {
                0 => return,
                n => count(n),
            }
        } else {
            let newest = match now.preview_sender.as_str() {
                "" => now.preview.clone(),
                who => format!("{who}: {}", now.preview),
            };
            match now.unread {
                0 => return,
                1 => newest,
                n => format!("{}\n{newest}", count(n)),
            }
        };
        let me = self.client.user_id().map_or("", |u| u.as_str());
        // GNOME shows urgent ones even during Do Not Disturb.
        let urgent = self.settings.choices(me, room).urgent;
        let mut notification: HashMap<&str, Value<'_>> = HashMap::from([
            ("title", now.name.as_str().into()),
            ("body", for_account(body, &self.client).into()),
            ("priority", if urgent { "urgent" } else { "high" }.into()),
            ("category", "im.received".into()),
            ("display-hint", vec!["show-as-new"].into()),
            ("default-action", "app.open-room".into()),
            (
                "default-action-target",
                Value::from((self.account.as_str(), room)),
            ),
        ]);
        if !invited {
            let button: HashMap<&str, Value<'_>> = HashMap::from([
                ("label", gettext("Mark as Read").into()),
                ("action", "app.mark-read".into()),
                ("target", Value::from((self.account.as_str(), room))),
            ]);
            notification.insert("buttons", vec![button].into());
        }
        // The person or the room; without one, whoever wrote.
        let picture = match now.avatar.as_str() {
            "" => &now.sender_avatar,
            uri => uri,
        };
        let icon = tokio::time::timeout(PICTURE, media::fetch_icon(&self.client, picture)).await;
        if let Ok(Some(bytes)) = icon {
            notification.insert("icon", Value::from(("bytes", Value::from(bytes))));
        }
        // Read while the picture was on its way.
        if !self.shown.lock().unwrap().contains(room) {
            return;
        }
        let id = self.id(room);
        match add(&self.bus, &id, notification).await {
            Ok(()) => {
                tracing::debug!(room, "notification shown");
                if urgent {
                    override_quiet(&self.bus).await;
                }
            }
            Err(e) => tracing::warn!("the portal refused a notification: {e}"),
        }
    }
}

/// On Phosh: asks feedbackd to sound even in its Quiet or Silent profile. In
/// the Full profile Phosh already does so for the notification.
async fn override_quiet(bus: &zbus::Connection) {
    let name = "org.sigxcpu.Feedback";
    let Ok(feedback) = zbus::Proxy::new(bus, name, "/org/sigxcpu/Feedback", name).await else {
        return;
    };
    // No feedbackd here, or nothing to override.
    let profile = feedback.get_property::<String>("Profile").await;
    if profile.is_err() || profile.is_ok_and(|p| p == "full") {
        return;
    }
    let hints: HashMap<&str, Value<'_>> =
        HashMap::from([("important", true.into()), ("profile", "full".into())]);
    let request = (spoon_dbus::APP_ID, "message-new-instant", hints, -1i32);
    let asked: zbus::Result<u32> = feedback.call("TriggerFeedback", &request).await;
    if let Err(e) = asked {
        tracing::debug!("feedbackd: {e}");
    }
}

/// Tells about a new session of the account.
pub async fn new_session(bus: &zbus::Connection, account: &str, id: &str, name: &str) {
    let notification: HashMap<&str, Value<'_>> = HashMap::from([
        ("title", gettext("New Sign-In").into()),
        (
            "body",
            fill(
                &gettext("{session} signed in to {account}. If that wasn’t you, sign it out in Preferences."),
                &[("session", name), ("account", account)],
            )
            .into(),
        ),
        ("priority", "high".into()),
        ("default-action", "app.preferences".into()),
    ]);
    let id = format!("session-{id}");
    if let Err(e) = add(bus, &id, notification).await {
        tracing::warn!("the portal refused a notification: {e}");
    }
}

/// How many accounts there are.
static ACCOUNTS: AtomicUsize = AtomicUsize::new(0);

pub fn account_came() {
    ACCOUNTS.fetch_add(1, Ordering::Relaxed);
}

pub fn account_went() {
    ACCOUNTS.fetch_sub(1, Ordering::Relaxed);
}

/// A notification's text, and which account it's for if there are several.
pub fn for_account(body: String, client: &Client) -> String {
    match client.user_id() {
        Some(me) if ACCOUNTS.load(Ordering::Relaxed) > 1 => format!("{body}\n{me}"),
        _ => body,
    }
}

/// The notifications that show now.
#[derive(Default)]
struct Showing {
    ids: BTreeSet<String>,
    /// Spoon quits: there are to be no more.
    over: bool,
}

static SHOWING: Mutex<Showing> = Mutex::new(Showing {
    ids: BTreeSet::new(),
    over: false,
});

pub async fn add(
    bus: &zbus::Connection,
    id: &str,
    notification: HashMap<&str, Value<'_>>,
) -> zbus::Result<()> {
    {
        let mut showing = SHOWING.lock().unwrap();
        if showing.over {
            return Ok(());
        }
        showing.ids.insert(id.to_owned());
    }
    portal(bus, "AddNotification", &(id, notification)).await
}

pub async fn remove(bus: &zbus::Connection, id: &str) {
    SHOWING.lock().unwrap().ids.remove(id);
    let _ = portal(bus, "RemoveNotification", &(id,)).await;
}

/// Takes all of them back, as Spoon quits: they'd look as if it still ran.
pub async fn clear(bus: &zbus::Connection, settings: &Settings) {
    settings.forget_shown();
    let ids = {
        let mut showing = SHOWING.lock().unwrap();
        showing.over = true;
        std::mem::take(&mut showing.ids)
    };
    let all = ids.iter().map(|id| remove(bus, id));
    let all = futures_util::future::join_all(all);
    // Not kept from quitting by a portal that doesn't answer.
    let _ = tokio::time::timeout(Duration::from_secs(3), all).await;
}

async fn portal<B>(bus: &zbus::Connection, method: &str, body: &B) -> zbus::Result<()>
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
{
    bus.call_method(
        Some("org.freedesktop.portal.Desktop"),
        "/org/freedesktop/portal/desktop",
        Some("org.freedesktop.portal.Notification"),
        method,
        body,
    )
    .await?;
    Ok(())
}
