//! App-wide settings, in a small file beside the accounts' data.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use spoon_dbus::marks;

/// What the user chose for one conversation. None: as everywhere.
#[derive(Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Choices {
    pub typing: Option<bool>,
    pub receipts: Option<bool>,
    /// Its notifications show in spite of Do Not Disturb.
    pub urgent: bool,
}

/// How a conversation is known in the file, which isn't encrypted: not by
/// name.
fn alias(user: &str, room: &str) -> String {
    let hash = Sha256::digest(format!("{user} {room}"));
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Values {
    pub run_in_background: bool,
    pub start_at_login: bool,
    /// Open conversations at the newest message, not the last read one.
    pub open_at_newest: bool,
    /// Let others see when the user is writing.
    pub send_typing: bool,
    /// Let others see what the user has read.
    pub send_receipts: bool,
    /// Take where, when and how a picture was made out of it.
    pub clean_photos: bool,
    /// Make large photos smaller before they're sent.
    pub compress_photos: bool,
    /// What's written is Markdown.
    pub markdown: bool,
    /// Enter starts a new line rather than sending.
    pub enter_new_line: bool,
    /// Show others' pictures only once they're clicked.
    pub hide_images: bool,
    /// The same, but only in rooms that anyone can join.
    pub hide_images_in_public: bool,
    pub hide_invite_pictures: bool,
    /// Ask before quitting for good.
    pub warn_on_quit: bool,
    /// Notifications say who wrote, but not what.
    pub hide_content: bool,
    /// Show what links lead to.
    pub link_previews: LinkPreviews,
    /// By [`alias`]; only those with something chosen.
    rooms: BTreeMap<String, Choices>,
    /// Rooms with a notification that was left showing, by [`alias`].
    shown: BTreeSet<String>,
    /// Accounts that offer emoji that are pictures for reactions, by [`alias`].
    picture_reactions: BTreeSet<String>,
    /// Accounts that send to devices that aren't verified, too, by [`alias`].
    unverified_devices: BTreeSet<String>,
    /// What tells accounts apart, by [`alias`].
    marks: BTreeMap<String, Mark>,
    /// Chats show their account's color and icon, not only a ring.
    pub badges: bool,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Mark {
    pub color: String,
    pub icon: String,
    /// Its chats aren't in the list.
    pub unlisted: bool,
}

impl Default for Values {
    fn default() -> Self {
        Self {
            run_in_background: true,
            start_at_login: true,
            open_at_newest: false,
            send_typing: true,
            send_receipts: true,
            clean_photos: true,
            compress_photos: true,
            markdown: true,
            enter_new_line: false,
            hide_images: false,
            hide_images_in_public: false,
            hide_invite_pictures: false,
            warn_on_quit: true,
            hide_content: false,
            link_previews: LinkPreviews::Never,
            rooms: BTreeMap::new(),
            shown: BTreeSet::new(),
            picture_reactions: BTreeSet::new(),
            unverified_devices: BTreeSet::new(),
            marks: BTreeMap::new(),
            badges: false,
        }
    }
}

/// The server looks pages up, and so learns which links are in messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LinkPreviews {
    Never,
    /// Only where it can read them anyway.
    Unencrypted,
    Always,
}

pub struct Settings {
    file: PathBuf,
    values: Mutex<Values>,
}

impl Settings {
    pub fn load(file: PathBuf) -> Arc<Self> {
        let values = std::fs::read(&file)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Arc::new(Self {
            file,
            values: Mutex::new(values),
        })
    }

    pub fn get(&self) -> Values {
        self.values.lock().unwrap().clone()
    }

    pub fn choices(&self, user: &str, room: &str) -> Choices {
        let values = self.values.lock().unwrap();
        let found = values.rooms.get(&alias(user, room));
        found.copied().unwrap_or_default()
    }

    pub fn choose(&self, user: &str, room: &str, choose: impl FnOnce(&mut Choices)) {
        let mut choices = self.choices(user, room);
        choose(&mut choices);
        self.change(|values| {
            if choices == Choices::default() {
                values.rooms.remove(&alias(user, room));
            } else {
                values.rooms.insert(alias(user, room), choices);
            }
        });
    }

    /// Whether to offer emoji that are pictures for reactions.
    pub fn picture_reactions(&self, user: &str) -> bool {
        let values = self.values.lock().unwrap();
        values.picture_reactions.contains(&alias(user, ""))
    }

    pub fn set_picture_reactions(&self, user: &str, on: bool) {
        self.change(|values| {
            if on {
                values.picture_reactions.insert(alias(user, ""));
            } else {
                values.picture_reactions.remove(&alias(user, ""));
            }
        });
    }

    /// Whether only verified devices can read what this account sends.
    pub fn verified_only(&self, user: &str) -> bool {
        let values = self.values.lock().unwrap();
        !values.unverified_devices.contains(&alias(user, ""))
    }

    pub fn set_verified_only(&self, user: &str, on: bool) {
        self.change(|values| {
            if on {
                values.unverified_devices.remove(&alias(user, ""));
            } else {
                values.unverified_devices.insert(alias(user, ""));
            }
        });
    }

    /// An account's mark, which it's given if it has none yet.
    pub fn mark(&self, user: &str) -> Mark {
        let name = alias(user, "");
        if let Some(mark) = self.values.lock().unwrap().marks.get(&name) {
            return mark.clone();
        }
        let mut new = Mark::default();
        self.change(|values| {
            let all = values.marks.values();
            let colors: Vec<&str> = all.clone().map(|m| m.color.as_str()).collect();
            let icons: Vec<&str> = all.map(|m| m.icon.as_str()).collect();
            new.color = marks::free_color(&colors);
            new.icon = marks::free_icon(&icons);
            values.marks.insert(name, new.clone());
        });
        new
    }

    /// Changes an account's mark, unless another one has the same color or
    /// icon. Returns whether it did.
    pub fn set_mark(&self, user: &str, change: impl FnOnce(&mut Mark)) -> bool {
        let old = self.mark(user);
        let mut new = old.clone();
        change(&mut new);
        let name = alias(user, "");
        let taken = |m: &Mark| {
            new.color != old.color && marks::alike(&m.color, &new.color)
                || new.icon != old.icon && m.icon == new.icon
        };
        let mut fine = false;
        self.change(|values| {
            let mut others = values.marks.iter().filter(|(n, _)| **n != name);
            fine = !others.any(|(_, m)| taken(m));
            if fine {
                values.marks.insert(name.clone(), new.clone());
            }
        });
        fine
    }

    /// The account is gone: others may have its color.
    pub fn forget_mark(&self, user: &str) {
        self.change(|values| {
            values.marks.remove(&alias(user, ""));
        });
    }

    /// Keeps that a room has a notification, or hasn't one any more. At once:
    /// the daemon may be killed, and the notification stays.
    pub fn set_shown(&self, user: &str, room: &str, on: bool) {
        let room = alias(user, room);
        if self.values.lock().unwrap().shown.contains(&room) == on {
            return;
        }
        self.change(|values| {
            if on {
                values.shown.insert(room);
            } else {
                values.shown.remove(&room);
            }
        });
    }

    /// Those of `rooms` that have one, from this daemon or the one before.
    pub fn shown(&self, user: &str, mut rooms: Vec<String>) -> Vec<String> {
        let values = self.values.lock().unwrap();
        rooms.retain(|room| values.shown.contains(&alias(user, room)));
        rooms
    }

    /// They were all taken back.
    pub fn forget_shown(&self) {
        self.change(|values| values.shown.clear());
    }

    /// Whether others in a room see when the user is writing.
    pub fn sends_typing(&self, user: &str, room: &str) -> bool {
        let choice = self.choices(user, room).typing;
        choice.unwrap_or_else(|| self.get().send_typing)
    }

    /// Whether others in a room see what the user has read.
    pub fn sends_receipts(&self, user: &str, room: &str) -> bool {
        let choice = self.choices(user, room).receipts;
        choice.unwrap_or_else(|| self.get().send_receipts)
    }

    pub fn change(&self, change: impl FnOnce(&mut Values)) {
        let mut values = self.values.lock().unwrap();
        change(&mut values);
        // Written aside first: a crash can't leave half a file.
        let new = self.file.with_extension("new");
        let written = serde_json::to_vec_pretty(&*values)
            .map_err(std::io::Error::from)
            .and_then(|json| std::fs::write(&new, json))
            .and_then(|()| std::fs::rename(&new, &self.file));
        if let Err(e) = written {
            tracing::warn!("could not save the settings: {e}");
        }
    }
}
