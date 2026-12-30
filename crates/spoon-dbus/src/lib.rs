//! Names, object paths and client proxies shared by the Spoon daemon and UI.
//!
//! The daemon serves the interfaces; the UI talks to them through the proxies
//! defined here. Every interface carries an `ApiVersion` property, and a
//! breaking change creates a new interface name ending in `.v2`.

use std::collections::HashMap;

pub mod marks;

use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

/// Application ID of the UI. Also its D-Bus name, icon name and desktop file name.
pub const APP_ID: &str = "net.dunevent.Spoon";

/// Well-known bus name owned by the daemon.
pub const DAEMON_BUS_NAME: &str = "net.dunevent.Spoon.Daemon";

/// Root object: carries the Daemon interface and the ObjectManager.
pub const ROOT_PATH: &str = "/net/dunevent/Spoon";

/// Accounts live at `ACCOUNT_PATH_PREFIX/<id>`.
pub const ACCOUNT_PATH_PREFIX: &str = "/net/dunevent/Spoon/account";

/// Version of the Daemon interface implemented by this build.
pub const DAEMON_API_VERSION: u32 = 1;

/// Version of the Account interface implemented by this build.
pub const ACCOUNT_API_VERSION: u32 = 1;

/// Version of the Rooms interface implemented by this build.
pub const ROOMS_API_VERSION: u32 = 1;

/// Version of the Room interface implemented by this build.
pub const ROOM_API_VERSION: u32 = 1;

/// Version of the Encryption interface implemented by this build.
pub const ENCRYPTION_API_VERSION: u32 = 1;

/// Emoji and stickers that are pictures, as a room has them.
#[derive(Clone, Debug, PartialEq, serde::Deserialize, serde::Serialize, zbus::zvariant::Type)]
pub struct Pack {
    /// Where it belongs, and which of that room's packs it is: often "". The
    /// user's own has no room here.
    pub room: String,
    pub key: String,
    pub name: String,
    /// What it's for.
    pub emoji: bool,
    pub stickers: bool,
    /// The user has it at hand in every room.
    pub everywhere: bool,
    /// Their names, without colons, and `mxc://` URIs.
    pub pictures: Vec<(String, String)>,
}

/// The emoji that are always there to react with, and how many of those the
/// user likes are below.
pub const QUICK: [&str; 6] = ["👍", "❤️", "😂", "😮", "😢", "🎉"];
pub const LIKED: usize = QUICK.len() - 1;

/// Around text in a message's markup that its sender covered up.
pub const COVER_START: char = '\u{F0000}';
pub const COVER_END: char = '\u{F0001}';
/// Around a block of code in a known language, whose name follows the first,
/// up to a new line.
pub const CODE_START: char = '\u{F0002}';
pub const CODE_END: char = '\u{F0003}';
/// Around an emoji that's a picture: its `mxc://` URI, a new line, and its name.
pub const EMOJI_START: char = '\u{F0004}';
pub const EMOJI_END: char = '\u{F0005}';

/// A part of a message, in its `parts`: what it is (`text`, `code` or `line`),
/// how many lists it's in, how many quotes, the bullet or number it begins
/// with, and its markup.
pub type Part = (String, u32, u32, String, String);

/// The version of Spoon that the caller is.
pub fn version() -> String {
    std::env::var("SPOON_TEST_VERSION").unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_owned())
}

/// Whether a version comes before another: 0.1.9 before 0.1.10.
pub fn is_older(version: &str, than: &str) -> bool {
    let numbers = |version: &str| {
        let mut numbers: Vec<u64> = version
            .split('.')
            .map(|part| {
                let end = part.find(|c: char| !c.is_ascii_digit());
                part[..end.unwrap_or(part.len())].parse().unwrap_or(0)
            })
            .collect();
        // 1.0 is 1.0.0.
        while numbers.last() == Some(&0) {
            numbers.pop();
        }
        numbers
    };
    numbers(version) < numbers(than)
}

/// A dictionary of named values, as D-Bus spells a record that can grow.
pub type Dict = HashMap<String, OwnedValue>;

/// One change to a list: at a position, that many items go and these come.
pub type Splice = (u32, u32, Vec<Dict>);

/// The values of the Account interface's `State` property.
pub mod state {
    /// Reaching the server, or waiting for the first sync.
    pub const CONNECTING: &str = "connecting";
    /// Up to date and receiving events.
    pub const CONNECTED: &str = "connected";
    /// The server can't be reached; the daemon keeps trying.
    pub const OFFLINE: &str = "offline";
    /// Something other than the network went wrong; the daemon tries again.
    pub const ERROR: &str = "error";
    /// The server ended the session. Only signing in again helps.
    pub const SIGNED_OUT: &str = "signed-out";
}

/// Client side of `net.dunevent.Spoon.Daemon`.
#[zbus::proxy(
    interface = "net.dunevent.Spoon.Daemon",
    default_service = "net.dunevent.Spoon.Daemon",
    default_path = "/net/dunevent/Spoon"
)]
pub trait Daemon {
    /// Sign in with a password and start syncing. Returns the account's path
    /// once the server has accepted the login.
    ///
    /// Options: `homeserver` (s), the server's URL, to skip discovery.
    fn add_account(
        &self,
        user_id: &str,
        password: &str,
        options: HashMap<&str, Value<'_>>,
    ) -> zbus::Result<OwnedObjectPath>;

    /// Start signing in with the browser. Returns an ID for this attempt and
    /// the page to open; `LoginFinished` tells how it went.
    ///
    /// `server` is a server name, a URL or a whole Matrix ID. Fails with
    /// `org.freedesktop.DBus.Error.NotSupported` if the server only takes
    /// passwords.
    fn begin_login(&self, server: &str) -> zbus::Result<(String, String)>;

    /// Give up an attempt to sign in with the browser.
    fn cancel_login(&self, id: &str) -> zbus::Result<()>;

    /// A sign-in with the browser ended: with the account's path, or with "/"
    /// and the reason.
    #[zbus(signal)]
    fn login_finished(
        &self,
        id: String,
        account: OwnedObjectPath,
        error: String,
    ) -> zbus::Result<()>;

    /// The room the window has in front of the user (account path and room
    /// ID), which needs no notifications. `"/"` and "" for none.
    fn set_viewing(&self, account: &ObjectPath<'_>, room: &str) -> zbus::Result<()>;

    /// Sign an account out and delete all its local data.
    fn remove_account(&self, account: &ObjectPath<'_>) -> zbus::Result<()>;

    /// Whether only devices that their owners have verified can read what an
    /// account sends. Closes the account and opens it again, and with it the
    /// rooms that are open.
    fn set_verified_only(&self, account: &ObjectPath<'_>, on: bool) -> zbus::Result<()>;

    /// The accounts' object paths, oldest first.
    fn list_accounts(&self) -> zbus::Result<Vec<OwnedObjectPath>>;

    /// Stop syncing and exit.
    fn quit(&self) -> zbus::Result<()>;

    /// Ask it to make way for another daemon, which it does unless something
    /// would be interrupted: a message or a file on its way, a sign-in, a
    /// verification, or an open window (but not one that just opened and asks
    /// itself, with `window`). Returns whether it does, and then ends.
    fn step_aside(&self, window: bool) -> zbus::Result<bool>;

    /// The version that is running, to compare with [`version`] by
    /// [`is_older`]. Those from before this was there are all older.
    #[zbus(property)]
    fn version(&self) -> zbus::Result<String>;

    /// Keep running, with notifications, after the window closes.
    #[zbus(property)]
    fn run_in_background(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn set_run_in_background(&self, on: bool) -> zbus::Result<()>;

    /// Start at login (always false while RunInBackground is).
    #[zbus(property)]
    fn start_at_login(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn set_start_at_login(&self, on: bool) -> zbus::Result<()>;

    /// The window's choice of where to open conversations: the newest message,
    /// or the last read one.
    #[zbus(property)]
    fn open_at_newest(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn set_open_at_newest(&self, on: bool) -> zbus::Result<()>;

    /// Let others see when the user is writing.
    #[zbus(property)]
    fn send_typing(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn set_send_typing(&self, on: bool) -> zbus::Result<()>;

    /// Let others see what the user has read.
    #[zbus(property)]
    fn send_receipts(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn set_send_receipts(&self, on: bool) -> zbus::Result<()>;

    /// Send what's written as Markdown, or else just as it's written.
    #[zbus(property)]
    fn markdown(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn set_markdown(&self, on: bool) -> zbus::Result<()>;

    /// Enter starts a new line, and only sends with Ctrl.
    #[zbus(property)]
    fn enter_new_line(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn set_enter_new_line(&self, on: bool) -> zbus::Result<()>;

    /// Make large photos smaller before they're sent: the last choice made.
    #[zbus(property)]
    fn compress_photos(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn set_compress_photos(&self, on: bool) -> zbus::Result<()>;

    /// Take location, time and camera out of pictures and videos before they're
    /// sent.
    #[zbus(property)]
    fn clean_photos(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn set_clean_photos(&self, on: bool) -> zbus::Result<()>;

    /// The window shows others' pictures only once they're clicked.
    #[zbus(property)]
    fn hide_images(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn set_hide_images(&self, on: bool) -> zbus::Result<()>;

    /// The window asks before quitting for good.
    #[zbus(property)]
    fn warn_on_quit(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn set_warn_on_quit(&self, on: bool) -> zbus::Result<()>;

    /// Like `HideImages`, but only in rooms that anyone can join.
    #[zbus(property)]
    fn hide_images_in_public(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn set_hide_images_in_public(&self, on: bool) -> zbus::Result<()>;

    /// Whether messages show what their links lead to: `never`,
    /// `unencrypted` (in unencrypted rooms only) or `always`. The server looks
    /// the pages up, and so learns which links there are.
    /// How chats show which account they're from, with several: `ring` or
    /// `badge`.
    #[zbus(property)]
    fn mark_style(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn set_mark_style(&self, style: &str) -> zbus::Result<()>;

    #[zbus(property)]
    fn link_previews(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn set_link_previews(&self, when: &str) -> zbus::Result<()>;

    /// Invitations come without the pictures of the room and who sent them.
    #[zbus(property)]
    fn hide_invite_pictures(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn set_hide_invite_pictures(&self, on: bool) -> zbus::Result<()>;

    /// Notifications say who wrote, but not what.
    #[zbus(property)]
    fn hide_content(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn set_hide_content(&self, on: bool) -> zbus::Result<()>;

    /// Version of this interface.
    #[zbus(property)]
    fn api_version(&self) -> zbus::Result<u32>;
}

/// Client side of `net.dunevent.Spoon.Account`, one object per account.
#[zbus::proxy(
    interface = "net.dunevent.Spoon.Account",
    default_service = "net.dunevent.Spoon.Daemon"
)]
pub trait Account {
    /// Like `@alice:example.org`.
    #[zbus(property)]
    fn user_id(&self) -> zbus::Result<String>;

    /// The ID the server gave this device.
    #[zbus(property)]
    fn device_id(&self) -> zbus::Result<String>;

    /// The URL the daemon talks to.
    #[zbus(property)]
    fn homeserver(&self) -> zbus::Result<String>;

    /// One of the values in [`state`].
    #[zbus(property)]
    fn state(&self) -> zbus::Result<String>;

    /// Why the account isn't connected, or "".
    #[zbus(property)]
    fn error(&self) -> zbus::Result<String>;

    /// What tells it from the other accounts: a color, like `#3584e4`, and an
    /// icon, one of [`marks::ICONS`]. Also whether the list shows its chats.
    fn get_mark(&self) -> zbus::Result<(String, String, bool)>;
    /// Whether only devices that their owners have verified can read what's
    /// sent. See `SetVerifiedOnly` of the daemon.
    fn get_verified_only(&self) -> zbus::Result<bool>;
    /// Fails if another account has it, or one that looks almost the same.
    fn set_color(&self, color: &str) -> zbus::Result<()>;
    fn set_icon(&self, icon: &str) -> zbus::Result<()>;
    fn set_listed(&self, on: bool) -> zbus::Result<()>;

    /// The user's own name and picture (`mxc://` URI), "" for none.
    fn get_profile(&self) -> zbus::Result<(String, String)>;

    /// "" removes it.
    fn set_display_name(&self, name: &str) -> zbus::Result<()>;

    /// Use the picture at a path, or none ("").
    fn set_picture(&self, path: &str) -> zbus::Result<()>;

    /// Whether anything notifies, on every device of the user's.
    fn get_notify(&self) -> zbus::Result<bool>;
    fn set_notify(&self, on: bool) -> zbus::Result<()>;
    /// What notifies in rooms without a choice of their own: `all`, `direct`
    /// for every message in direct chats and mentions elsewhere, or
    /// `mentions`.
    fn get_notify_level(&self) -> zbus::Result<String>;
    fn set_notify_level(&self, level: &str) -> zbus::Result<()>;

    /// The server's page about the account, or "" if it has none.
    fn get_account_page(&self) -> zbus::Result<String>;

    /// Words that notify like a mention does.
    fn list_keywords(&self) -> zbus::Result<Vec<String>>;
    fn set_keyword(&self, word: &str, on: bool) -> zbus::Result<()>;

    /// Where the account is signed in: `id`, `name`, `address` (s), `seen`
    /// (t, 0 for unknown), `current` and `verified` (b).
    fn list_sessions(&self) -> zbus::Result<Vec<Dict>>;
    fn rename_session(&self, id: &str, name: &str) -> zbus::Result<()>;

    /// The server's page to sign a session out on, or "" if the password does
    /// it here.
    fn get_session_page(&self, id: &str) -> zbus::Result<String>;

    /// Sign another session out, for servers without such a page.
    fn end_session(&self, id: &str, password: &str) -> zbus::Result<()>;

    /// What a web page is, as the server finds out by looking at it: `title`,
    /// `description`, `site` (s), and `picture` (s), an `mxc://` URI or "".
    fn get_link_preview(&self, url: &str) -> zbus::Result<Dict>;

    /// A small square version of a picture, from its `mxc://` URI.
    fn get_avatar(&self, uri: &str) -> zbus::Result<zbus::zvariant::OwnedFd>;

    /// Version of this interface.
    #[zbus(property)]
    fn api_version(&self) -> zbus::Result<u32>;
}

/// Client side of `net.dunevent.Spoon.Rooms`, on the account's object.
///
/// A room is a dictionary:
///
/// | Key | Type | |
/// | --- | --- | --- |
/// | `id` | s | `!abc:example.org` |
/// | `name` | s | Its name, or one made from its members |
/// | `topic` | s | "" for none |
/// | `avatar` | s | `mxc://` URI, "" for none; the other person's for a direct chat |
/// | `membership` | s | `joined`, `invited` or `knocked` |
/// | `direct` | b | A direct message rather than a group |
/// | `person` | s | Who a direct chat is with, "" for a group or several people |
/// | `space` | b | A space, which holds rooms rather than messages |
/// | `can-fill` | b | Only for a space: whether the user may put rooms in it |
/// | `encryption` | s | `encrypted`, `none`, or `unknown` while syncing |
/// | `members` | t | Joined members |
/// | `messages` | t | Unread messages, also those that don't notify |
/// | `unread` | t | Of those, the ones that do |
/// | `mentions` | t | Of those, the ones that mention the user |
/// | `marked-unread` | b | Marked by the user |
/// | `notify` | s | `all`, `mentions`, `mute`, or `default` |
/// | `preview` | s | The newest message in one line, or "" |
/// | `preview-sender` | s | Who wrote it; "" when it needs no name |
/// | `preview-from` | s | Their ID, "" for unknown |
/// | `time` | t | When, in milliseconds since 1970; 0 for unknown |
/// | `favourite` | b | |
/// | `low-priority` | b | |
/// | `inviter`, `inviter-name`, `inviter-avatar` | s | Who sent an invitation, "" for unknown |
/// | `successor` | s | The room that replaced this one, "" for none |
/// | `replaced` | b | The user is in that one, so this one needs no place in the list |
/// | `predecessor` | s | The room this one replaced, "" for none |
/// | `call` | as | Who is in the room's call, by ID; left out if there is none |
/// | `call-video` | b | Whether any of them came with a camera; left out too |
/// | `ringing` | s | Who calls the user now, by name; left out if nobody does |
/// | `ringing-video` | b | Whether with a camera; left out too |
/// | `draft` | s | What the user was writing; left out for nothing, as are the next three |
/// | `draft-reply` | s | The message it answers, "" for none |
/// | `draft-about` | s | What to show of that |
/// | `draft-mentions` | a(ss) | As for `Send` |
/// | `recency` | t | Higher is more recent; only for sorting |
#[zbus::proxy(
    interface = "net.dunevent.Spoon.Rooms",
    default_service = "net.dunevent.Spoon.Daemon"
)]
pub trait Rooms {
    /// Every room the user is in, invited to or knocking on, most recent first.
    fn list_rooms(&self) -> zbus::Result<Vec<Dict>>;

    /// The rooms in a space, joined or not: `id`, `name`, `topic`, `address`,
    /// `avatar`, `join` (s), `members` (t), `joined`, `space` (b), and `link`
    /// (s), to join by.
    fn get_space_rooms(&self, space: &str) -> zbus::Result<Vec<Dict>>;

    /// Look for words in every room's messages, newest first: those on this
    /// device and, with `server`, in unencrypted rooms also those on the
    /// server. The keys are those of Room.Search, and `room` (s), its ID.
    fn search_messages(&self, words: &str, server: bool) -> zbus::Result<Vec<Dict>>;

    /// Put a room on the bus, with its messages ([`RoomProxy`]), until
    /// `CloseRoom` or until the window goes away.
    fn open_room(&self, room: &str) -> zbus::Result<OwnedObjectPath>;
    fn close_room(&self, room: &str) -> zbus::Result<()>;

    /// Join the room's call, or start one, telling the others. The user leaves
    /// any other, and this one when the window goes. Returns where it is
    /// ([`CallProxy`]).
    fn join_call(&self, room: &str, video: bool) -> zbus::Result<OwnedObjectPath>;

    /// Stop ringing, on all of the user's devices, and tell the caller.
    fn decline_call(&self, room: &str) -> zbus::Result<()>;

    /// People known to the server whose name or ID has these words: `id`,
    /// `name`, `avatar` (s).
    fn find_people(&self, words: &str) -> zbus::Result<Vec<Dict>>;

    /// Public rooms with these words, biggest first, from the user's own
    /// server or another (`server`, "" for their own). `next` is "" at first,
    /// then what came with the rooms before; it comes back "" at the end.
    ///
    /// A room: `id`, `address`, `name`, `topic`, `avatar`, `join` (s) as for
    /// `LookAtRoom`, `members` (t), and `joined` (b).
    fn find_rooms(
        &self,
        words: &str,
        server: &str,
        next: &str,
    ) -> zbus::Result<(Vec<Dict>, String)>;

    /// What a room says of itself to those outside, by its address or a link:
    /// as for `FindRooms`. `join` is `public`, `knock`, `invite` or "" for
    /// unknown.
    fn look_at_room(&self, room: &str) -> zbus::Result<Dict>;

    /// Ask to be let into a room.
    fn knock(&self, room: &str, reason: &str) -> zbus::Result<()>;

    /// Join by ID, `#alias:example.org` or a link to either, or accept an
    /// invitation. Returns the room's ID.
    fn join_room(&self, room: &str) -> zbus::Result<String>;

    /// Join the room that replaced this one. Returns its ID.
    fn join_successor(&self, room: &str) -> zbus::Result<String>;

    /// Keep what the user is writing (or "" for nothing), the message it
    /// answers with something to show of that, and who it mentions.
    fn set_draft(
        &self,
        room: &str,
        text: &str,
        reply: (&str, &str),
        mentions: &[(String, String)],
    ) -> zbus::Result<()>;

    /// Leave, or decline an invitation.
    fn leave_room(&self, room: &str) -> zbus::Result<()>;
    /// Whether the user isn't in a room any more because someone else removed
    /// or banned them.
    fn was_removed(&self, room: &str) -> zbus::Result<bool>;

    /// The ID of the direct chat with a user, made if there is none.
    fn start_chat(&self, user_id: &str) -> zbus::Result<String>;

    /// Make a room and return its ID. With an `address` (like `tea`, on the
    /// user's own server) anyone can find and join it; without, only those who
    /// are invited can. It's put in `space`, unless that's "", whose members
    /// can join it too with `members`.
    fn create_room(
        &self,
        name: &str,
        topic: &str,
        address: &str,
        encrypted: bool,
        invite: Vec<&str>,
        space: &str,
        members: bool,
    ) -> zbus::Result<String>;

    /// Make a space and return its ID; `address` as for `CreateRoom`.
    fn create_space(&self, name: &str, topic: &str, address: &str) -> zbus::Result<String>;

    /// Put a room, or a space, in a space, or take it out.
    fn add_to_space(&self, space: &str, room: &str) -> zbus::Result<()>;
    fn remove_from_space(&self, space: &str, room: &str) -> zbus::Result<()>;

    /// Rooms the user has left, as far as this device knows: `id`, `name`,
    /// `avatar` (s). `JoinRoom` goes back.
    fn list_left(&self) -> zbus::Result<Vec<Dict>>;
    /// Have the server drop a room that was left, with its messages.
    fn forget_room(&self, room: &str) -> zbus::Result<()>;

    /// Whether a room is a direct chat, on every device of the user's.
    fn set_direct(&self, room: &str, on: bool) -> zbus::Result<()>;

    /// Keep a copy of a file that's to be sent with what the user is writing in
    /// a room. `voice`: it's a voice message. Returns an ID, or "" if it's too
    /// large to keep. Fails if the server doesn't take files that large.
    fn attach_file(&self, room: &str, path: &str, voice: bool) -> zbus::Result<String>;
    /// Whether a file is a large photo that `compress` in `SendFile` would make
    /// smaller.
    fn can_compress(&self, path: &str) -> zbus::Result<bool>;
    /// Those that are kept: the ID, the name, and whether it's a voice message.
    fn list_attached(&self, room: &str) -> zbus::Result<Vec<(String, String, bool)>>;
    /// Write one of them to a path.
    fn restore_attached(&self, room: &str, id: &str, path: &str) -> zbus::Result<()>;
    /// It was sent, or taken out again.
    fn forget_attached(&self, room: &str, id: &str) -> zbus::Result<()>;

    /// The user's own emoji and stickers: `room`, where they're kept, or "",
    /// with its `name`; `account` (b), also or instead in the account, for apps
    /// that look there; and `pictures` (a(ss)), as in [`Pack`].
    fn get_emoji(&self) -> zbus::Result<Dict>;
    /// Add the picture at a path. Returns its name, which gets a number if
    /// there is one by that name.
    fn add_emoji(&self, name: &str, path: &str) -> zbus::Result<String>;
    fn remove_emoji(&self, name: &str) -> zbus::Result<()>;
    /// Where they could be kept: the ID, the name, whether it's a space, and
    /// how many are in it.
    fn list_emoji_places(&self) -> zbus::Result<Vec<(String, String, bool, u64)>>;
    /// Move them to a room or space, or with "" out of the one they're in.
    /// They're gone if they aren't in the account either.
    fn set_emoji_place(&self, room: &str) -> zbus::Result<()>;
    /// Make a private room or space for them. Returns its ID.
    fn make_emoji_place(&self, name: &str, space: bool) -> zbus::Result<String>;
    fn set_emoji_in_account(&self, on: bool) -> zbus::Result<()>;
    /// Whether emoji that are pictures are offered to react with.
    fn get_emoji_reactions(&self) -> zbus::Result<bool>;
    fn set_emoji_reactions(&self, on: bool) -> zbus::Result<()>;
    /// Any emoji or stickers changed, the user's or a room's.
    #[zbus(signal)]
    fn emoji_changed(&self) -> zbus::Result<()>;

    /// The emoji the user reacts with or writes, the most used first. Those
    /// that are pictures as `mxc://` URIs, from any room.
    fn list_used_emoji(&self) -> zbus::Result<Vec<String>>;
    /// The stickers they send, likewise.
    fn list_used_stickers(&self) -> zbus::Result<Vec<String>>;
    /// One more was chosen for a message. Reactions count by themselves.
    fn count_emoji(&self, emoji: &str) -> zbus::Result<()>;
    #[zbus(signal)]
    fn used_emoji_changed(&self) -> zbus::Result<()>;

    /// The packs of emoji and stickers in the rooms the user is in, without
    /// their own.
    fn list_packs(&self) -> zbus::Result<Vec<Pack>>;
    /// Have a pack at hand in every room, or only where it belongs.
    fn set_pack_everywhere(&self, room: &str, key: &str, on: bool) -> zbus::Result<()>;

    /// A link to a room, for others to join it.
    fn get_link(&self, room: &str) -> zbus::Result<String>;

    /// `all`, `mentions`, `mute`, or `default` for as `SetNotifyLevel` says.
    fn set_notify(&self, room: &str, mode: &str) -> zbus::Result<()>;

    fn set_favourite(&self, room: &str, on: bool) -> zbus::Result<()>;
    fn set_low_priority(&self, room: &str, on: bool) -> zbus::Result<()>;

    /// Mark a room as unread, or everything in it as read.
    fn set_unread(&self, room: &str, on: bool) -> zbus::Result<()>;

    /// Ignore someone, in every room and on every device, or stop.
    fn set_ignored(&self, user_id: &str, on: bool) -> zbus::Result<()>;
    fn list_ignored(&self) -> zbus::Result<Vec<String>>;

    /// Rooms that are new or different, whole, and the IDs of rooms that left
    /// the list.
    #[zbus(signal)]
    fn rooms_changed(&self, changed: Vec<Dict>, removed: Vec<String>) -> zbus::Result<()>;

    /// The others writing in a room now, by ID.
    #[zbus(signal)]
    fn typing_changed(&self, room: &str, users: Vec<String>) -> zbus::Result<()>;

    /// Version of this interface.
    #[zbus(property)]
    fn api_version(&self) -> zbus::Result<u32>;
}

/// Client side of `net.dunevent.Spoon.Room`: an open room's messages.
///
/// The messages are a list of dictionaries, oldest first. Every item has:
///
/// | Key | Type | |
/// | --- | --- | --- |
/// | `key` | s | Stays the same while the item is shown |
/// | `kind` | s | `message`, `event` (someone joined, say), `day`, `new` (the line above unread messages) or `start` |
/// | `time` | t | Milliseconds since 1970, for `message`, `event` and `day` |
///
/// Messages and events also have:
///
/// | Key | Type | |
/// | --- | --- | --- |
/// | `id` | s | For the methods here; changes once a message is sent |
/// | `sender`, `sender-name`, `sender-avatar` | s | |
/// | `own` | b | |
/// | `body` | s | Plain text |
/// | `change` | s | For an event about who is here, so that several can be shown as one: `joined`, `left`, `invited`, `declined` or `renamed` |
///
/// And messages:
///
/// | Key | Type | |
/// | --- | --- | --- |
/// | `type` | s | `text`, `emote`, `notice`, `image`, `video`, `audio`, `file`, `sticker`, `poll`, `other`, `deleted` or `undecryptable` |
/// | `markup` | s | Pango markup of the text or caption, with [`COVER_START`] and [`COVER_END`] around spoilers, [`CODE_START`] and [`CODE_END`] around code, and [`EMOJI_START`] and [`EMOJI_END`] around emoji that are pictures |
/// | `parts` | a(suuss) | The same in parts, each a [`Part`], if it has any that go below each other |
/// | `geo` | s | where a `location` is, as a `geo:` link |
/// | `voice` | b | For `audio`: someone speaking, rather than a file |
/// | `waveform` | ad | For `audio`: how loud it is along the way, 0 to 1 |
/// | `thread` | s | The first message of the thread it's in |
/// | `replies` | u | How many messages are in the thread it began |
/// | `poll-question` | s | |
/// | `poll-answers` | a(ssub) | Each one's ID, text, votes, and whether the user voted for it |
/// | `poll-voters` | u | How many people voted |
/// | `poll-choices` | u | How many answers one may choose |
/// | `poll-hidden` | b | The votes show only once it has ended |
/// | `poll-ended` | b | |
/// | `state` | s | `sent`, `sending` or `failed` |
/// | `error` | s | Why it failed |
/// | `edited`, `editable`, `mention` | b | |
/// | `readers` | a(st) | Who else has read up to exactly here, latest first: their ID and when |
/// | `reactions` | a(sub) | Emoji (or the `mxc://` URI of one that's a picture), how many, whether that includes us |
/// | `reacted` | aas | Who that was, by ID, for each of them in turn |
/// | `progress` | u | Percent of a file sent so far, while it's `sending` |
/// | `shield` | s | A warning about the encryption, or "" |
/// | `reply-to` | s | The event it answers, or "" |
/// | `reply-sender`, `reply-body` | s | |
/// | `filename`, `mime` | s | For files of any type |
/// | `size` | t | |
/// | `width`, `height` | u | 0 for unknown |
#[zbus::proxy(
    interface = "net.dunevent.Spoon.Room",
    default_service = "net.dunevent.Spoon.Daemon"
)]
pub trait Room {
    /// Every loaded message, and the number of the last change they include.
    fn get_items(&self) -> zbus::Result<(u64, Vec<Dict>)>;

    /// Changes, numbered in order: each applies to the result of the one
    /// before it. Ignore those that `GetItems` already includes.
    #[zbus(signal)]
    fn items_changed(&self, serial: u64, splices: Vec<Splice>) -> zbus::Result<()>;

    /// Load older messages. True once there are no more.
    fn load_more(&self) -> zbus::Result<bool>;

    /// Show the part of the conversation around a message (its ID), the last
    /// one the user has read (`read`), the `newest`, or a thread by itself
    /// (`thread:` and the ID of its first message), into which then goes what
    /// is sent. Returns the message
    /// it's now at, "" for the end, and whether the list goes on to the
    /// newest message. If it doesn't, new messages aren't added until
    /// `LoadNewer` gets there.
    fn show(&self, at: &str) -> zbus::Result<(String, bool)>;

    /// Load newer messages when the list doesn't go on to the newest. True
    /// once it does. It may then start later than before, but not after the
    /// message `keep`.
    fn load_newer(&self, keep: &str) -> zbus::Result<bool>;

    /// Send Markdown text, in answer to a message unless `reply_to` is "".
    ///
    /// `mentions`: parts of the text that stand for people, with their Matrix
    /// IDs, like ("@Alice", "@alice:example.org"). They become links, and
    /// those people are told. Also parts that stand for emoji that are
    /// pictures, with their URIs, like (":cat:", "mxc://example.org/abc").
    fn send(&self, body: &str, reply_to: &str, mentions: &[(String, String)]) -> zbus::Result<()>;

    /// Send the file at a path, with a caption in Markdown or "".
    /// `reply_to` and `mentions`, for the caption, are as in `Send`.
    /// `about`, for videos and sound, as far as it's known: `width`, `height`
    /// and `duration` in milliseconds (t), `poster` (s), the path of a JPEG to
    /// show for it, `voice` (b) and `waveform` (ad) as in messages.
    /// For photos, `compress` (b): make it smaller first.
    fn send_file(
        &self,
        path: &str,
        caption: &str,
        reply_to: &str,
        mentions: &[(String, String)],
        about: &Dict,
    ) -> zbus::Result<()>;

    /// Ask the room something. `several`: they may choose more than one answer.
    /// `hidden`: the votes show only once it has ended.
    fn send_poll(
        &self,
        question: &str,
        answers: &[&str],
        several: bool,
        hidden: bool,
    ) -> zbus::Result<()>;

    /// Vote in a poll for the answers with these IDs, instead of what was
    /// voted before.
    fn vote(&self, id: &str, answers: &[&str]) -> zbus::Result<()>;

    /// End one's own poll. `text` tells how it ended, for other apps.
    fn end_poll(&self, id: &str, text: &str) -> zbus::Result<()>;

    /// The packs of emoji and stickers at hand here: those the user has
    /// everywhere, the room's own, and those of its spaces.
    fn list_packs(&self) -> zbus::Result<Vec<Pack>>;
    /// The packs that belong to the room itself, without the user's own.
    fn list_own_packs(&self) -> zbus::Result<Vec<Pack>>;
    /// Add the picture at a path to one of them, by its key; it's made if there
    /// is none. Returns the picture's name, which gets a number if there is one
    /// by that name.
    fn add_picture(&self, pack: &str, name: &str, path: &str) -> zbus::Result<String>;
    fn remove_picture(&self, pack: &str, name: &str) -> zbus::Result<()>;
    /// Send one of those at hand, by its `mxc://` URI. `reply_to` as in `Send`.
    fn send_sticker(&self, uri: &str, reply_to: &str) -> zbus::Result<()>;

    /// Send a place, as a `geo:` link.
    fn send_location(&self, geo: &str) -> zbus::Result<()>;

    /// What the user chose for this conversation alone: `typing` and
    /// `receipts` (s: `default`, `on` or `off`), and `urgent` (b), for
    /// notifications that show in spite of Do Not Disturb.
    fn get_choices(&self) -> zbus::Result<Dict>;
    fn set_typing_choice(&self, choice: &str) -> zbus::Result<()>;
    fn set_receipts_choice(&self, choice: &str) -> zbus::Result<()>;
    fn set_urgent(&self, on: bool) -> zbus::Result<()>;

    /// Change a message, or the caption of a file ("" for none).
    fn edit(&self, id: &str, body: &str, mentions: &[(String, String)]) -> zbus::Result<()>;

    /// Delete a message for everyone, or give up one that failed to send.
    fn delete(&self, id: &str) -> zbus::Result<()>;

    /// Add a reaction, or take it back.
    fn react(&self, id: &str, emoji: &str) -> zbus::Result<()>;

    /// Try again to send a message that failed.
    fn retry(&self, id: &str) -> zbus::Result<()>;

    /// Everything up to a message has been read, or simply everything ("").
    fn mark_read(&self, up_to: &str) -> zbus::Result<()>;

    /// Report a message to the admins of the user's own server.
    fn report(&self, id: &str, reason: &str) -> zbus::Result<()>;
    /// The messages here that were reported from this device, by ID.
    fn list_reported(&self) -> zbus::Result<Vec<String>>;

    /// A `matrix.to` link to a message.
    fn get_link(&self, id: &str) -> zbus::Result<String>;

    fn set_typing(&self, typing: bool) -> zbus::Result<()>;

    /// What a message has said, oldest first: when, and the text.
    fn get_versions(&self, id: &str) -> zbus::Result<Vec<(u64, String)>>;

    /// Delete what someone wrote, as far as it's on this device, for
    /// everyone. Returns how many messages that was.
    fn delete_messages_of(&self, user_id: &str, reason: &str) -> zbus::Result<u32>;

    /// Pinned messages, newest first, as `Search` gives them.
    fn list_pinned(&self) -> zbus::Result<Vec<Dict>>;
    fn set_pinned(&self, id: &str, on: bool) -> zbus::Result<()>;

    /// The pictures and files among the messages on this device, newest first,
    /// as `Search` gives them.
    fn list_files(&self) -> zbus::Result<Vec<Dict>>;

    /// Those whose identity isn't the one it was, by ID and name; true for
    /// ones the user had verified, who get no messages until it's accepted.
    #[zbus(property)]
    fn changed_identities(&self) -> zbus::Result<Vec<(String, String, bool)>>;
    fn accept_identity(&self, user_id: &str) -> zbus::Result<()>;

    /// A message's file, or a small picture of it, decrypted.
    fn get_media(&self, id: &str, thumbnail: bool) -> zbus::Result<zbus::zvariant::OwnedFd>;

    /// The members: `id`, `name`, `avatar` (s), `level` (x, 100 for an
    /// administrator) and `invited` (b).
    fn get_members(&self) -> zbus::Result<Vec<Dict>>;

    /// One of them, with the same keys and `verified` (b): whether the user
    /// has checked that they are who they say, and `ignored` (b).
    fn get_member(&self, user_id: &str) -> zbus::Result<Dict>;

    fn invite(&self, user_id: &str) -> zbus::Result<()>;

    /// What the room is like, and what the user may change: `name`, `topic`
    /// (and `topic-markup`, with links),
    /// `avatar`, `address` (s); `join`: `public`, `knock`, `invite` or
    /// `other`; `history`, who can read what came before them: `world`,
    /// `members`, `invited` or `joined`; `level` (x), the user's; and
    /// `can-name`, `can-topic`, `can-avatar`, `can-address`, `can-join`,
    /// `can-history`, `can-guests`, `can-packs`, `can-upgrade`, `can-invite`, `can-remove`, `can-ban`, `can-delete`,
    /// `can-roles`, `can-pin`, `can-join-calls` (b); `in-space` (b), for whether the user is in a
    /// space that it's in, so that `join` can be `space`.
    fn get_settings(&self) -> zbus::Result<Dict>;
    fn set_name(&self, name: &str) -> zbus::Result<()>;
    fn set_topic(&self, topic: &str) -> zbus::Result<()>;
    /// Use the picture at a path, or none ("").
    fn set_picture(&self, path: &str) -> zbus::Result<()>;
    /// `public`, `knock`, `invite`, or `space` for those in its spaces.
    fn set_join(&self, rule: &str) -> zbus::Result<()>;
    /// Whether those without an account can join.
    fn get_guests(&self) -> zbus::Result<bool>;
    fn set_guests(&self, on: bool) -> zbus::Result<()>;
    /// The level it takes to `send` messages, `notify` everyone, `pin`, take
    /// part in `calls`, `invite`, `remove` or `ban` people, `delete` others'
    /// messages, change what the room is `about` (name, topic and picture),
    /// who has `access` and by which address, and the `roles`.
    fn get_levels(&self) -> zbus::Result<HashMap<String, i64>>;
    fn set_level(&self, what: &str, level: i64) -> zbus::Result<()>;
    /// `world`, `members`, `invited` or `joined`.
    fn set_history(&self, who: &str) -> zbus::Result<()>;
    /// Like `#tea:example.org`, on the user's own server; "" for none.
    /// The one before still leads to the room.
    fn set_address(&self, address: &str) -> zbus::Result<()>;
    /// The other addresses that lead to it.
    fn list_addresses(&self) -> zbus::Result<Vec<String>>;
    fn add_address(&self, address: &str) -> zbus::Result<()>;
    fn remove_address(&self, address: &str) -> zbus::Result<()>;

    /// Whether the server makes rooms in a newer version now.
    fn can_be_newer(&self) -> zbus::Result<bool>;
    /// Make a new room of that version that takes this one's place, and invite
    /// everyone. Returns its ID. There's no way back.
    fn upgrade(&self) -> zbus::Result<String>;

    /// Whether the user's server lists it among its public rooms.
    fn is_listed(&self) -> zbus::Result<bool>;
    fn set_listed(&self, on: bool) -> zbus::Result<()>;

    /// Put someone out; they can come back if they're let in.
    fn remove_member(&self, user_id: &str, reason: &str) -> zbus::Result<()>;
    /// Put someone out for good, or let them in again.
    fn set_banned(&self, user_id: &str, on: bool, reason: &str) -> zbus::Result<()>;
    /// Those who are banned, like `GetMembers`.
    fn list_banned(&self) -> zbus::Result<Vec<Dict>>;
    /// 100 for an administrator, 50 for a moderator, 0 for a member.
    fn set_role(&self, user_id: &str, level: i64) -> zbus::Result<()>;
    /// Those who ask to be let in, like `GetMembers`. `Invite` lets them in,
    /// `RemoveMember` refuses.
    fn list_knocking(&self) -> zbus::Result<Vec<Dict>>;

    /// Report the room to the admins of the user's own server.
    fn report_room(&self, reason: &str) -> zbus::Result<()>;

    /// Whether the user may call everyone at once, with "@room" in `mentions`.
    fn can_call_all(&self) -> zbus::Result<bool>;

    /// Send a message on to another room.
    fn forward(&self, id: &str, room: &str) -> zbus::Result<()>;

    /// Look for words in the messages on this device, after loading some more
    /// if `more`. Returns those found, newest first (`id`, `sender`,
    /// `sender-name`, `sender-avatar`, `body` (s), `time` (t)), and whether
    /// all of the conversation is on this device.
    fn search(&self, words: &str, more: bool) -> zbus::Result<(Vec<Dict>, bool)>;

    /// Whether the room isn't encrypted and the user may change that.
    fn can_encrypt(&self) -> zbus::Result<bool>;

    /// Encrypt what's sent from now on. For good: nobody can turn it off.
    fn enable_encryption(&self) -> zbus::Result<()>;

    /// Version of this interface.
    #[zbus(property)]
    fn api_version(&self) -> zbus::Result<u32>;
}

/// The values of the Encryption interface's `Verification` property.
pub mod verification {
    /// Nothing is going on.
    pub const NONE: &str = "none";
    /// Another device or person asks to verify; accept or cancel.
    pub const REQUESTED: &str = "requested";
    /// Waiting for the other device.
    pub const WAITING: &str = "waiting";
    /// Both are ready: scan each other's code (`Qr`, `Scan`), or
    /// `CompareEmojis`.
    pub const CHOOSE: &str = "choose";
    /// The other device says it scanned the code. Confirm that it does, or
    /// cancel.
    pub const SCANNED: &str = "scanned";
    /// Compare the `Emojis` with the other device's, then confirm or cancel.
    pub const COMPARE: &str = "compare";
    pub const DONE: &str = "done";
    pub const CANCELLED: &str = "cancelled";
}

/// Client side of `net.dunevent.Spoon.Encryption`, on the account's object.
#[zbus::proxy(
    interface = "net.dunevent.Spoon.Encryption",
    default_service = "net.dunevent.Spoon.Daemon"
)]
pub trait Encryption {
    /// Whether this device is trusted by the user's others.
    #[zbus(property)]
    fn verified(&self) -> zbus::Result<bool>;

    /// The recovery key: `unknown` yet, `enabled`, `disabled` (never set up)
    /// or `incomplete` (set up, but not entered here).
    #[zbus(property)]
    fn recovery(&self) -> zbus::Result<String>;

    /// Verify this device and unlock old messages with the recovery key or
    /// passphrase.
    fn recover(&self, key: &str) -> zbus::Result<()>;

    /// Set recovery up. Returns the key to write down, which is not kept.
    fn enable_recovery(&self) -> zbus::Result<String>;

    /// The keys to all messages that this device can read, encrypted with
    /// `passphrase` as other Matrix apps do it too, and how many there are.
    fn export_keys(&self, passphrase: &str) -> zbus::Result<(zbus::zvariant::OwnedFd, u32)>;
    /// Take keys from such a file. Returns how many are new, and how many
    /// there were.
    fn import_keys(&self, path: &str, passphrase: &str) -> zbus::Result<(u32, u32)>;

    /// Start over without the recovery key: a new identity, which everyone
    /// has to verify again, and no way to read old messages that only other
    /// devices have the keys to. Returns the page on which to approve it, or
    /// "" if `FinishReset` needs the password.
    fn begin_reset(&self) -> zbus::Result<String>;
    /// Waits until it's approved, and done. Returns a new recovery key to
    /// write down.
    fn finish_reset(&self, password: &str) -> zbus::Result<String>;
    fn cancel_reset(&self) -> zbus::Result<()>;

    /// Ask the user's other devices ("") to verify this one, or someone else
    /// to verify each other.
    fn start_verification(&self, user_id: &str) -> zbus::Result<()>;
    /// Who the verification is with, "" for the user's own devices.
    fn get_verification_partner(&self) -> zbus::Result<String>;
    fn accept_verification(&self) -> zbus::Result<()>;
    /// Compare emojis rather than scan a code.
    fn compare_emojis(&self) -> zbus::Result<()>;
    /// What the other device's code says.
    fn scan(&self, data: &[u8]) -> zbus::Result<()>;
    /// The emojis match, or the other device did scan the code (or not, which
    /// cancels).
    fn confirm_verification(&self, matches: bool) -> zbus::Result<()>;
    fn cancel_verification(&self) -> zbus::Result<()>;

    /// One of the values in [`verification`].
    #[zbus(property)]
    fn verification(&self) -> zbus::Result<String>;

    /// The code for the other device to scan: how many squares wide, and each
    /// square, 1 for dark. None of it if the other can't.
    #[zbus(property)]
    fn qr(&self) -> zbus::Result<(u32, Vec<u8>)>;
    /// Whether the other device shows a code to scan.
    #[zbus(property)]
    fn can_scan(&self) -> zbus::Result<bool>;

    /// Seven emojis and what they show.
    #[zbus(property)]
    fn emojis(&self) -> zbus::Result<Vec<(String, String)>>;

    /// Version of this interface.
    #[zbus(property)]
    fn api_version(&self) -> zbus::Result<u32>;
}

/// A server that a call goes through: a name that tells it from others, `url`,
/// `token`, and whether it's the user's own, to send to.
pub type CallServer = (String, String, String, bool);
/// Another device in a call: `user` (their ID), `device`, `name`, `avatar`,
/// and the names it may go by on a server.
pub type CallPerson = (String, String, String, String, Vec<String>);
/// Whose key it is ("" for the user's own), its number, and the key.
pub type CallKey = (String, u8, Vec<u8>);

/// Client side of `net.dunevent.Spoon.Call`: the user's part in a call, as
/// long as it lasts. Sound and pictures are up to the window.
#[zbus::proxy(
    interface = "net.dunevent.Spoon.Call",
    default_service = "net.dunevent.Spoon.Daemon"
)]
pub trait Call {
    /// Listen to `ServersChanged` first, and likewise for the others.
    fn get_servers(&self) -> zbus::Result<Vec<CallServer>>;
    fn get_people(&self) -> zbus::Result<Vec<CallPerson>>;
    /// Empty when the room isn't encrypted.
    fn get_keys(&self) -> zbus::Result<Vec<CallKey>>;

    fn leave(&self) -> zbus::Result<()>;

    #[zbus(signal)]
    fn servers_changed(&self, servers: Vec<CallServer>) -> zbus::Result<()>;
    #[zbus(signal)]
    fn people_changed(&self, people: Vec<CallPerson>) -> zbus::Result<()>;
    #[zbus(signal)]
    fn new_key(&self, identity: &str, index: u8, key: Vec<u8>) -> zbus::Result<()>;
    /// Someone that it rang for doesn't want to answer, by name.
    #[zbus(signal)]
    fn declined(&self, who: &str) -> zbus::Result<()>;
    /// The user isn't in it any more.
    #[zbus(signal)]
    fn ended(&self) -> zbus::Result<()>;
}

#[cfg(test)]
mod tests {
    use super::is_older;

    #[test]
    fn versions_in_order() {
        assert!(is_older("0.1.9", "0.1.10"));
        assert!(is_older("0.1.0", "0.2"));
        assert!(is_older("", "0.1.0"));
        for (version, than) in [
            ("0.1.10", "0.1.9"),
            ("0.1.0", "0.1.0"),
            ("1.0", "1.0.0"),
            ("1.0", "0.9.9"),
        ] {
            assert!(!is_older(version, than), "{version} < {than}");
        }
    }
}
