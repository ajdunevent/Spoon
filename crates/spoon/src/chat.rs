//! A conversation: its messages and the box to write in.
//!
//! The daemon keeps the list of messages; this follows its changes one by one
//! (see `Room` in spoon-dbus) and keeps one widget per item.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use adw::prelude::*;
use adw::{gdk, gio, glib, gtk};
use futures_util::StreamExt;
use spoon_dbus::{DaemonProxy, Dict, LIKED, Pack, Part, QUICK, RoomProxy, Splice};

use crate::attach::{self, Files, Strip};
use crate::beside::beside;
use crate::client::{self, run};
use crate::complete::{self, Completer, Sources};
use crate::composer::{Composer, HeaderTitle};
use crate::find::Finder;
use crate::format;
use crate::history::{History, content_width};
use crate::i18n::{fill, gettext, ngettext};
use crate::panel::{Liked, Panel, Pick};
use crate::parts;
use crate::people::{self, Person};
use crate::player::Playable;
use crate::rich::{Rich, no_hyphens};
use crate::typing::{Later, Typers, TypingRow};
use crate::util::{flag, load_avatar, load_picture, number, size, spinner, text, texture};
use crate::viewer::{self, Viewer};
use crate::window::{Account, CloneDict, Window};
use crate::{capture, link, location, moving, poll};
use crate::{details, player, text as markup_text, util};

/// Pictures larger than this wait for a click.
const PICTURE_LIMIT: i64 = 20_000_000;
/// The most room a picture takes.
const PICTURE_WIDTH: f64 = 360.0;
const PICTURE_HEIGHT: f64 = 300.0;
/// Older messages are loaded when there are fewer screens than this above.
const PAGES_AHEAD: f64 = 4.0;
/// How long the pointer rests on a reaction or the readers before it says who, and
/// how long it may be away again: there's a gap on the way to the list.
const REST: Duration = Duration::from_millis(500);
const AWAY: Duration = Duration::from_millis(300);
/// How many of the last messages to look through for ones that just came.
const LATEST: usize = 20;
/// Messages this close together, by one person, share a name.
const GROUP: i64 = 10 * 60 * 1000;

/// Parts of the text that stand for people, and their Matrix IDs. Also names of
/// emoji that are pictures, with their URIs.
pub type Mentions = Vec<(String, String)>;

/// The button to the newest messages: how far from the bottom and the side,
/// how far from its middle the count begins, and how near the side that gets.
const TO_NEWEST_MARGIN: i32 = 12;
const TO_NEWEST_EDGE: i32 = 20;
const TO_NEWEST_INTO: i32 = 8;
const TO_NEWEST_COUNT_EDGE: i32 = 4;

/// Puts the count at the button's lower right, beside its icon, as in Piopio.
/// It grows to the right, and where that's off the edge, the button makes way.
fn place_count(count: &gtk::Label, button: &gtk::Button) {
    if !count.is_visible() {
        button.set_margin_end(TO_NEWEST_EDGE);
        return;
    }
    // What they ask for includes their margins.
    let width = |w: &gtk::Widget| {
        w.measure(gtk::Orientation::Horizontal, -1).1 - w.margin_start() - w.margin_end()
    };
    let from_middle = width(button.upcast_ref()) / 2 - TO_NEWEST_INTO;
    let count_width = width(count.upcast_ref());
    let edge = TO_NEWEST_EDGE.max(count_width + TO_NEWEST_COUNT_EDGE - from_middle);
    button.set_margin_end(edge);
    count.set_margin_end(edge + from_middle - count_width);
}

/// The pictures of those who have read a message: how large, how far apart,
/// and how many.
const READER: i32 = 18;
const READERS_STEP: i32 = 9;
const READERS_MAX: usize = 4;
/// How many reactions go side by side.
const REACTIONS: usize = 5;
/// How many things to do with a message go side by side.
const ACTIONS: i32 = 5;

/// What Send does.
#[derive(Clone, Default)]
enum Mode {
    #[default]
    New,
    Reply(String),
    Edit(String),
}

/// What's written but not sent yet.
#[derive(Clone, Default, PartialEq)]
pub struct Draft {
    text: String,
    /// The message it answers, and what the window says of it.
    reply: (String, String),
    mentions: Mentions,
}

impl Draft {
    /// The one in a room's entry in the list.
    fn of(room: &Dict) -> Self {
        Self {
            text: text(room, "draft"),
            reply: (text(room, "draft-reply"), text(room, "draft-about")),
            mentions: room
                .get("draft-mentions")
                .and_then(|v| v.try_clone().ok()?.try_into().ok())
                .unwrap_or_default(),
        }
    }
}

struct Item {
    dict: Dict,
    row: gtk::Box,
    /// Drawn as going on from the message before it.
    grouped: bool,
    fold: Fold,
}

/// How something that happened shows when several come together.
#[derive(Clone, Debug, Default, PartialEq)]
enum Fold {
    /// By itself.
    #[default]
    No,
    /// Not at all: the first of them says it.
    Hidden,
    /// The first of them, with a line for all, and whether each shows too.
    First(String, bool),
}

/// Where to show the conversation.
enum Place {
    /// As the user chose: at the last message they read, or the newest.
    Usual,
    Newest,
    Message(String),
    /// By the message it began with.
    Thread(String),
}

enum Event {
    Items(u64, Vec<Splice>),
    Identities(Vec<(String, String, bool)>),
}

pub struct Chat {
    pub page: adw::NavigationPage,
    pub account: Rc<Account>,
    window: Weak<Window>,
    key: String,
    room: RefCell<Dict>,
    proxy: RefCell<Option<RoomProxy<'static>>>,
    /// What to do once there is one, or it's known that there won't be.
    on_open: RefCell<Option<Box<dyn FnOnce(&Rc<Self>)>>>,
    title: HeaderTitle,
    /// The messages, or an invitation, or a spinner.
    stack: gtk::Stack,
    history: History,
    top_spinner: gtk::Widget,
    items: RefCell<Vec<Item>>,
    serial: Cell<u64>,
    composer: Composer,
    composer_bar: gtk::Box,
    composer_clamp: adw::Clamp,
    /// Instead of the message box, in a room that was replaced.
    replaced_bar: gtk::Box,
    /// And in one the user was removed from.
    removed_bar: gtk::Label,
    send: gtk::Button,
    /// Whether messages go encrypted, and what that means.
    lock: gtk::MenuButton,
    lock_note: gtk::Box,
    /// The replies here to each message, first come first, by ID.
    replies: RefCell<HashMap<String, Vec<String>>>,
    /// Who reacted or has read something, if that's being shown.
    resting: glib::WeakRef<gtk::Popover>,
    /// Who is writing, and their place after the last message.
    typers: RefCell<Typers>,
    typing_row: TypingRow,
    /// Those in it, and whether it goes on from the message before it.
    typing_shown: RefCell<(Vec<Person>, bool)>,
    typing_ends: Later,
    mode: RefCell<Mode>,
    mentions: RefCell<Mentions>,
    /// What's being written, as the daemon last heard it.
    kept: RefCell<Draft>,
    keep_soon: Cell<bool>,
    /// A message to open the conversation at.
    go_first: RefCell<Option<String>>,
    details: RefCell<glib::WeakRef<adw::PreferencesDialog>>,
    mode_bar: gtk::Revealer,
    mode_label: gtk::Label,
    loading: Cell<bool>,
    at_start: Cell<bool>,
    /// The list goes on to the newest message.
    live: Cell<bool>,
    loading_newer: Cell<bool>,
    /// The first message under the "New" line, by its key.
    new_from: RefCell<String>,
    /// Everything there is has been read.
    caught_up: Cell<bool>,
    /// The last message the server was told is read.
    marked: RefCell<String>,
    /// One it's about to be told of.
    to_mark: RefCell<String>,
    to_newest: gtk::Button,
    to_newest_count: gtk::Label,
    /// Names and pictures of those in a room, to show who has read what.
    members: RefCell<HashMap<String, Person>>,
    typing_sent: Cell<bool>,
    /// How wide a picture can be in this window.
    picture_room: Cell<f64>,
    /// Of the things shown as one, those the user wants to see each of, by
    /// their keys.
    unfolded: RefCell<HashSet<String>>,
    drawn_on: RefCell<String>,
    completer: RefCell<Option<Rc<Completer>>>,
    panel: Rc<Panel>,
    /// What goes with the next message.
    files: Rc<Files>,
    strip: Strip,
    /// The emoji and stickers that are at hand here.
    packs: RefCell<Vec<Pack>>,
    /// The messages that were reported from this device.
    reported: RefCell<HashSet<String>>,
    call_all: Rc<Cell<bool>>,
    finder: RefCell<Option<Rc<Finder>>>,
    /// Shows the pinned messages; enabled when there are any.
    pinned: gio::SimpleAction,
    leave: gio::SimpleAction,
    /// What the user may do in the room, as `GetSettings` says.
    rights: RefCell<Dict>,
    may_encrypt: Cell<bool>,
    /// About people whose identity isn't what it was, and who they are.
    identity_bar: adw::Banner,
    /// The user's call and one that rings, where the chat takes up the window.
    pub bars: crate::call::Bars,
    call_button: gtk::MenuButton,
    /// There's a call that the user isn't in.
    call_bar: adw::Banner,
    thread_bar: adw::Banner,
    /// The thread that shows by itself, by its first message, or "".
    thread: RefCell<String>,
    changed: RefCell<Vec<(String, String, bool)>>,
    /// Sounds being played, by message.
    sounds: RefCell<HashMap<String, Playable>>,
    /// Pictures the user clicked to see, when they're hidden at first.
    revealed: RefCell<HashSet<String>>,
    /// Pictures already here, so that drawing a message again is instant.
    pictures: RefCell<HashMap<String, gdk::Texture>>,
}

impl Drop for Chat {
    fn drop(&mut self) {
        for sound in self.sounds.take().into_values() {
            sound.stream.pause();
            sound.stream.clear();
        }
        let (rooms, id) = (self.account.rooms.clone(), text(&self.room.borrow(), "id"));
        let proxy = self.proxy.take();
        let read = self.to_mark.take();
        let reading = proxy.clone().filter(|_| !read.is_empty());
        let typing = proxy.filter(|_| self.typing_sent.get());
        self.keep_draft();
        client::finally(async move {
            if let Some(proxy) = reading {
                let _ = proxy.mark_read(&read).await;
            }
            if let Some(proxy) = typing {
                let _ = proxy.set_typing(false).await;
            }
            let _ = rooms.close_room(&id).await;
        });
    }
}

impl Chat {
    /// `message`: the one to open it at.
    pub fn new(
        window: &Rc<Window>,
        account: &Rc<Account>,
        room: Dict,
        key: &str,
        message: Option<&str>,
    ) -> Rc<Self> {
        let title = HeaderTitle::new();
        let header = adw::HeaderBar::builder().show_title(false).build();
        header.pack_start(&title.widget);
        let menu = gio::Menu::new();
        let direct = flag(&room, "direct");
        menu.append(Some(&gettext("_Search Conversation…")), Some("chat.search"));
        // Only there when something is pinned.
        let pinned = gio::MenuItem::new(Some(&gettext("_Pinned Messages…")), Some("chat.pinned"));
        pinned.set_attribute_value("hidden-when", Some(&"action-disabled".to_variant()));
        menu.append_item(&pinned);
        menu.append(Some(&gettext("Pictures and _Files…")), Some("chat.files"));
        menu.append(
            Some(&if direct {
                gettext("Conversation _Details…")
            } else {
                gettext("Room _Details…")
            }),
            Some("chat.details"),
        );
        menu.append(
            Some(&if direct {
                gettext("_Leave Conversation…")
            } else {
                gettext("_Leave Room…")
            }),
            Some("chat.leave"),
        );
        let more = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text(if direct {
                gettext("Conversation Menu")
            } else {
                gettext("Room Menu")
            })
            .menu_model(&menu)
            .build();
        header.pack_end(&more);
        let calls = gio::Menu::new();
        calls.append(Some(&gettext("_Voice Call")), Some("chat.voice-call"));
        calls.append(Some(&gettext("V_ideo Call")), Some("chat.video-call"));
        let call_button = gtk::MenuButton::builder()
            .icon_name("call-start-symbolic")
            .tooltip_text(gettext("Call"))
            .menu_model(&calls)
            .visible(false)
            .build();
        header.pack_end(&call_button);

        let history = History::default();
        let typing_row = TypingRow::new();
        history.set_foot(&typing_row.widget);
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&history)
            .build();
        // Over the messages, not among them, where it would move them.
        let top_spinner = spinner();
        top_spinner.set_halign(gtk::Align::Center);
        top_spinner.set_valign(gtk::Align::Start);
        top_spinner.set_margin_top(12);
        top_spinner.set_size_request(24, 24);
        top_spinner.set_can_target(false);
        top_spinner.set_visible(false);
        let shown = gtk::Overlay::builder().child(&scroller).build();
        shown.add_overlay(&top_spinner);
        let to_newest_count = gtk::Label::builder()
            .css_classes(["to-newest-count"])
            .halign(gtk::Align::End)
            .valign(gtk::Align::End)
            .margin_bottom(TO_NEWEST_MARGIN)
            .can_target(false)
            .visible(false)
            .build();
        let to_newest = gtk::Button::builder()
            .icon_name("go-bottom-symbolic")
            .tooltip_text(gettext("Newest Messages"))
            .css_classes(["circular", "osd", "to-newest"])
            .halign(gtk::Align::End)
            .valign(gtk::Align::End)
            .margin_bottom(TO_NEWEST_MARGIN)
            .margin_end(TO_NEWEST_EDGE)
            .visible(false)
            .build();
        shown.add_overlay(&to_newest);
        shown.add_overlay(&to_newest_count);

        let mode_label = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["caption"])
            .build();
        let mode_close = gtk::Button::builder()
            .icon_name("window-close-symbolic")
            .tooltip_text(gettext("Cancel"))
            .css_classes(["flat", "circular"])
            .build();
        let mode_box = gtk::Box::builder().css_classes(["reply-bar"]).build();
        mode_box.append(&mode_label);
        mode_box.append(&mode_close);
        let mode_bar = gtk::Revealer::builder().child(&mode_box).build();

        let composer = Composer::new();
        let attach_menu = gio::Menu::new();
        fill_attach_menu(&attach_menu, (false, false, true, true));
        let attach = gtk::MenuButton::builder()
            .icon_name("list-add-symbolic")
            .direction(gtk::ArrowType::Up)
            .menu_model(&attach_menu)
            .tooltip_text(gettext("Add"))
            .valign(gtk::Align::End)
            .css_classes(["flat", "circular", "composer-button", "add-button"])
            .build();
        // One rounded box: Add on the left, then the text, the lock and a
        // round Send, which stay on the bottom line as the text grows.
        let lock_note = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .margin_start(6)
            .margin_end(6)
            .margin_top(4)
            .margin_bottom(4)
            .build();
        let lock = gtk::MenuButton::builder()
            .direction(gtk::ArrowType::Up)
            .popover(&gtk::Popover::builder().child(&lock_note).build())
            .valign(gtk::Align::End)
            .build();
        let send = gtk::Button::builder()
            .icon_name("send-arrow-symbolic")
            .tooltip_text(gettext("Send"))
            .sensitive(false)
            .valign(gtk::Align::End)
            .css_classes(["suggested-action", "circular", "send"])
            .build();
        let line = gtk::Box::builder().spacing(2).build();
        line.append(&attach);
        line.append(&composer.widget);
        line.append(&lock);
        line.append(&send);
        // Above it, files that go with the text.
        let strip = Strip::new();
        strip.follow(window);
        let inside = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .margin_top(8)
            .margin_bottom(8)
            // In line with the messages.
            .margin_start(2)
            .margin_end(2)
            .css_classes(["composer"])
            .build();
        inside.append(&strip.widget);
        inside.append(&line);
        let files = window.files(account, &text(&room, "id"));
        let composer_bar = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .css_classes(["composer-bar"])
            .build();
        let around = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        around.append(&mode_bar);
        around.append(&strip.note);
        around.append(&inside);
        around.append(&strip.compress);
        let composer_clamp = adw::Clamp::builder()
            .maximum_size(860)
            .child(&around)
            .build();
        composer_bar.append(&composer_clamp);

        let replaced_bar = gtk::Box::builder()
            .spacing(12)
            .halign(gtk::Align::Center)
            .margin_top(12)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .visible(false)
            .build();
        replaced_bar.append(
            &gtk::Label::builder()
                .label(gettext("This room continues in a new one"))
                .wrap(true)
                .natural_wrap_mode(gtk::NaturalWrapMode::None)
                .build(),
        );
        let to_new = gtk::Button::builder()
            .label(gettext("_Go to New Room"))
            .use_underline(true)
            .valign(gtk::Align::Center)
            .css_classes(["pill", "suggested-action"])
            .build();
        replaced_bar.append(&to_new);
        let removed_bar = gtk::Label::builder()
            .label(gettext("You’re no longer in this room"))
            .wrap(true)
            .justify(gtk::Justification::Center)
            .margin_top(18)
            .margin_bottom(18)
            .margin_start(12)
            .margin_end(12)
            .visible(false)
            .build();

        let loading = spinner();
        loading.set_halign(gtk::Align::Center);
        loading.set_valign(gtk::Align::Center);
        loading.set_size_request(32, 32);
        let stack = gtk::Stack::builder().vexpand(true).build();
        stack.add_named(&loading, Some("loading"));
        stack.add_named(&shown, Some("history"));
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        let bars = crate::call::Bars::new();
        content.append(&bars.widget);
        let panel = Panel::new(&account.proxy, &stack);
        content.append(&panel.widget);
        content.append(&composer_bar);
        content.append(&replaced_bar);
        content.append(&removed_bar);

        let view = adw::ToolbarView::builder()
            .top_bar_style(adw::ToolbarStyle::Raised)
            .build();
        view.add_top_bar(&header);
        let identity_bar = adw::Banner::builder()
            .button_label(gettext("More…"))
            .use_markup(false)
            .build();
        view.add_top_bar(&identity_bar);
        let call_bar = adw::Banner::builder()
            .title(gettext("Call in progress"))
            .button_label(gettext("_Join"))
            .build();
        view.add_top_bar(&call_bar);
        let thread_bar = adw::Banner::builder()
            .title(gettext("Only this thread is shown"))
            .button_label(gettext("Show _All"))
            .build();
        view.add_top_bar(&thread_bar);
        view.set_content(Some(&content));
        let page = adw::NavigationPage::new(&view, &text(&room, "name"));

        let this = Rc::new(Self {
            page,
            account: account.clone(),
            window: Rc::downgrade(window),
            key: key.to_owned(),
            room: RefCell::new(Dict::new()),
            proxy: RefCell::default(),
            on_open: RefCell::default(),
            title,
            stack,
            history,
            top_spinner,
            items: RefCell::default(),
            serial: Cell::new(0),
            composer,
            composer_bar,
            composer_clamp,
            replaced_bar,
            removed_bar,
            send: send.clone(),
            lock,
            lock_note,
            replies: RefCell::default(),
            resting: glib::WeakRef::new(),
            typers: RefCell::default(),
            typing_row,
            typing_shown: RefCell::default(),
            typing_ends: Later::default(),
            mode: RefCell::default(),
            mentions: RefCell::default(),
            kept: RefCell::default(),
            keep_soon: Cell::new(false),
            go_first: RefCell::default(),
            details: RefCell::default(),
            mode_bar,
            mode_label,
            loading: Cell::new(false),
            at_start: Cell::new(false),
            live: Cell::new(true),
            loading_newer: Cell::new(false),
            new_from: RefCell::default(),
            caught_up: Cell::new(false),
            marked: RefCell::default(),
            to_mark: RefCell::default(),
            to_newest,
            to_newest_count,
            members: RefCell::default(),
            typing_sent: Cell::new(false),
            picture_room: Cell::new(PICTURE_WIDTH),
            unfolded: RefCell::default(),
            drawn_on: RefCell::default(),
            completer: RefCell::default(),
            panel,
            files,
            strip,
            packs: RefCell::default(),
            reported: RefCell::default(),
            call_all: Rc::default(),
            finder: RefCell::default(),
            pinned: gio::SimpleAction::new("pinned", None),
            leave: gio::SimpleAction::new("leave", None),
            rights: RefCell::default(),
            may_encrypt: Cell::new(false),
            identity_bar,
            bars,
            call_button,
            call_bar,
            thread_bar,
            thread: RefCell::default(),
            changed: RefCell::default(),
            sounds: RefCell::default(),
            revealed: RefCell::default(),
            pictures: RefCell::default(),
        });
        let draft = window.drafts.borrow().get(key).cloned();
        let draft = draft.unwrap_or_else(|| Draft::of(&room));
        this.composer.set_text(&draft.text);
        this.mentions.replace(draft.mentions.clone());
        if !draft.reply.0.is_empty() {
            this.mode_label.set_label(&draft.reply.1);
            this.mode.replace(Mode::Reply(draft.reply.0.clone()));
            this.mode_bar.set_reveal_child(true);
        }
        this.kept.replace(draft);
        let weak = Rc::downgrade(&this);
        this.files.connect_changed(move || {
            if let Some(this) = weak.upgrade() {
                this.show_attached();
            }
        });
        this.show_attached();
        this.files.restore();
        this.make_finder(&view);
        this.connect(&attach, &attach_menu, &send, &mode_close);
        let weak = Rc::downgrade(&this);
        to_new.connect_clicked(move |button| {
            if let Some(this) = weak.upgrade() {
                this.go_to_successor(button);
            }
        });
        if let Some(id) = message {
            this.go_first.replace(Some(id.to_owned()));
        }
        this.set_room(&room);
        this.may_send();
        this
    }

    fn connect(
        self: &Rc<Self>,
        attach: &gtk::MenuButton,
        attach_menu: &gio::Menu,
        send: &gtk::Button,
        mode_close: &gtk::Button,
    ) {
        macro_rules! on {
            (|$this:ident| $body:expr) => {{
                let weak = Rc::downgrade(self);
                move || {
                    if let Some($this) = weak.upgrade() {
                        $body
                    }
                }
            }};
        }
        let actions = gio::SimpleActionGroup::new();
        let details = gio::SimpleAction::new("details", None);
        let f = on!(|this| {
            details::show(&this);
        });
        details.connect_activate(move |_, _| f());
        actions.add_action(&details);
        let search = gio::SimpleAction::new("search", None);
        let f = on!(|this| this.search());
        search.connect_activate(move |_, _| f());
        actions.add_action(&search);
        let f = on!(|this| this.confirm_leave());
        self.leave.connect_activate(move |_, _| f());
        actions.add_action(&self.leave);
        let f = on!(|this| this.show_pinned());
        self.pinned.connect_activate(move |_, _| f());
        self.pinned.set_enabled(false);
        actions.add_action(&self.pinned);
        let files = gio::SimpleAction::new("files", None);
        let f = on!(|this| this.show_files());
        files.connect_activate(move |_, _| f());
        actions.add_action(&files);
        for (name, video) in [("voice-call", false), ("video-call", true)] {
            let action = gio::SimpleAction::new(name, None);
            let f = on!(|this| this.call_room(video));
            action.connect_activate(move |_, _| f());
            actions.add_action(&action);
        }
        let f = on!(|this| {
            if let Some(window) = this.window.upgrade() {
                window.answer(&this.key, false);
            }
        });
        self.call_bar.connect_button_clicked(move |_| f());
        self.page.insert_action_group("chat", Some(&actions));
        let f = on!(|this| this.about_identity());
        self.identity_bar.connect_button_clicked(move |_| f());
        let f = on!(|this| this.close_thread());
        self.thread_bar.connect_button_clicked(move |_| f());
        // The picture: who, or what, this is.
        let f = on!(|this| {
            let person = Person::other(&this.room());
            match person {
                Some(person) => people::info(&this, &person),
                None => {
                    details::show(&this);
                }
            }
        });
        self.title.picture.connect_clicked(move |_| f());
        let share = gio::SimpleActionGroup::new();
        macro_rules! share {
            ($name:expr, |$this:ident| $body:expr) => {{
                let action = gio::SimpleAction::new($name, None);
                let f = on!(|$this| $body);
                action.connect_activate(move |_, _| f());
                share.add_action(&action);
            }};
        }
        share!("file", |this| this.pick_file());
        share!("emoji", |this| this.show_panel());
        share!("link", |this| this.add_link());
        for (action, _, kind) in format::all() {
            let menu = attach.downgrade();
            share!(action, |this| {
                let menu = menu.upgrade().and_then(|b| b.popover());
                this.format(kind, menu)
            });
        }
        let menu = attach.downgrade();
        share!("new-line", |this| {
            this.composer.insert("\n");
            this.write_on(menu.upgrade().and_then(|b| b.popover()));
        });
        share!("photo", |this| this.capture(Some(capture::Mode::Photo)));
        share!("video", |this| this.capture(Some(capture::Mode::Video)));
        share!("audio", |this| this.capture(None));
        share!("location", |this| this.send_location());
        share!("poll", |this| this.new_poll());
        self.page.insert_action_group("attach", Some(&share));
        // Whether there's a camera and a microphone, now and whenever the
        // menu opens: a headset may be plugged in meanwhile.
        let (menu, shown) = (
            attach_menu.clone(),
            Rc::new(Cell::new((false, false, true, true))),
        );
        let weak = Rc::downgrade(self);
        let check = move || {
            let (menu, shown) = (menu.clone(), shown.clone());
            let window = weak.upgrade().and_then(|this| this.window());
            let (markdown, sends) = window.map_or((true, true), |w| {
                (w.markdown.get(), !w.enter_new_line.get())
            });
            glib::spawn_future_local(async move {
                let camera = capture::has_camera().await;
                let microphone = capture::has_microphone().await != Some(false);
                let now = (camera, microphone, markdown, sends);
                if shown.replace(now) != now {
                    fill_attach_menu(&menu, now);
                }
            });
        };
        check();
        attach.connect_active_notify(move |b| {
            if b.is_active() {
                check();
            }
        });
        let f = on!(|this| this.send());
        send.connect_clicked(move |_| f());
        let weak = Rc::downgrade(self);
        let first = move |key| {
            weak.upgrade()
                .and_then(|this| this.completer.borrow().clone())
                .is_some_and(|c| c.key(key))
        };
        let weak = Rc::downgrade(self);
        let new_line = move || {
            let window = weak.upgrade().and_then(|this| this.window());
            window.is_some_and(|w| w.enter_new_line.get())
        };
        self.composer
            .connect_activate(first, new_line, on!(|this| this.send()));
        self.complete();
        let f = on!(|this| this.set_mode(Mode::New, ""));
        mode_close.connect_clicked(move |_| f());
        let weak = Rc::downgrade(self);
        self.composer.connect_changed(move |text| {
            if let Some(this) = weak.upgrade() {
                this.typed(!text.trim().is_empty());
                this.strip.show_note(&this.files, !text.trim().is_empty());
                this.may_send();
                this.keep_draft_soon();
            }
        });
        // A phone's keyboard takes its place.
        let focus = gtk::EventControllerFocus::new();
        let weak = Rc::downgrade(self);
        focus.connect_enter(move |_| {
            if let Some(this) = weak.upgrade().filter(|t| t.panel.is_open()) {
                this.panel.close();
            }
        });
        self.composer.view.add_controller(focus);
        // Escape leaves a reply or an edit.
        let keys = gtk::EventControllerKey::new();
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, _| {
            let Some(this) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let editing = !matches!(*this.mode.borrow(), Mode::New);
            if key == gdk::Key::Escape && editing {
                this.set_mode(Mode::New, "");
                return glib::Propagation::Stop;
            }
            if key == gdk::Key::Escape && !this.thread.borrow().is_empty() {
                this.close_thread();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        self.composer.view.add_controller(keys);
        // The up arrow in an empty box changes what was sent last. Before the
        // box itself, which has its own use for the key.
        let keys = gtk::EventControllerKey::builder()
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, state| {
            let mask = gdk::ModifierType::CONTROL_MASK
                | gdk::ModifierType::ALT_MASK
                | gdk::ModifierType::SHIFT_MASK;
            let edits = key == gdk::Key::Up
                && !state.intersects(mask)
                && weak.upgrade().is_some_and(|this| this.edit_last());
            if edits {
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        self.composer.view.add_controller(keys);
        // Pictures and files from the clipboard.
        let weak = Rc::downgrade(self);
        self.composer.view.connect_paste_clipboard(move |view| {
            if weak
                .upgrade()
                .is_some_and(|this| this.paste(&view.clipboard()))
            {
                view.stop_signal_emission_by_name("paste-clipboard");
            }
        });
        // Files dropped on the conversation.
        let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        let weak = Rc::downgrade(self);
        drop.connect_drop(move |_, value, _, _| {
            let (Some(this), Ok(files)) = (weak.upgrade(), value.get::<gdk::FileList>()) else {
                return false;
            };
            let files = files.files();
            let paths = files.iter().filter_map(gio::File::path);
            paths.for_each(|path| this.attach_file(path, false));
            true
        });
        self.stack.add_controller(drop);
        let weak = Rc::downgrade(self);
        self.history.connect_scrolled(move || {
            if let Some(this) = weak.upgrade() {
                this.scrolled();
            }
        });
        // The button goes by where it is, however it came there.
        if let Some(adj) = self.history.vadjustment() {
            let weak = Rc::downgrade(self);
            let moved = move || {
                let weak = weak.clone();
                // Not in the middle of laying out.
                glib::idle_add_local_once(move || {
                    if let Some(this) = weak.upgrade() {
                        this.update_to_newest();
                    }
                });
            };
            let changed = moved.clone();
            adj.connect_changed(move |_| changed());
            adj.connect_value_changed(move |_| moved());
        }
        let f = on!(|this| this.go_to_newest());
        self.to_newest.connect_clicked(move |_| f());
        // While what's below moves, GTK sends the button motion of the mouse,
        // which ends a tap. This listens to fingers alone.
        let tap = gtk::GestureClick::builder().touch_only(true).build();
        tap.set_propagation_phase(gtk::PropagationPhase::Capture);
        let f = on!(|this| this.go_to_newest());
        tap.connect_released(move |tap, _, x, y| {
            if tap.widget().is_some_and(|button| button.contains(x, y)) {
                tap.set_state(gtk::EventSequenceState::Claimed);
                f();
            }
        });
        self.to_newest.add_controller(tap);
        let weak = Rc::downgrade(self);
        self.history.connect_resized(move || {
            let Some(this) = weak.upgrade() else { return };
            let width = content_width(this.history.width());
            // As wide as the messages.
            this.composer_clamp.set_maximum_size(width);
            this.composer_clamp.set_tightening_threshold(width);
            // Beside it: the sender's picture, the menu button, who has read
            // it, margins.
            let room = (f64::from(this.history.width()) - 194.0).clamp(100.0, PICTURE_WIDTH);
            if this.picture_room.replace(room) != room {
                this.redraw_pictures();
            }
        });
    }

    /// Offers names and emoji while the user writes.
    fn complete(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        let people = move || {
            let Some(this) = weak.upgrade() else {
                return Vec::new();
            };
            let mut last: HashMap<String, usize> = HashMap::new();
            for (i, item) in this.items.borrow().iter().enumerate() {
                last.insert(text(&item.dict, "sender"), i + 1);
            }
            let mut people: Vec<Person> = this
                .members
                .borrow()
                .values()
                .filter(|p| p.id != this.account.user_id)
                .cloned()
                .collect();
            people.sort_by_cached_key(|p| {
                let last = last.get(&p.id).copied().unwrap_or(0);
                (std::cmp::Reverse(last), p.name.to_lowercase())
            });
            people
        };
        let weak = Rc::downgrade(self);
        let pictures = move || {
            let Some(this) = weak.upgrade() else {
                return Vec::new();
            };
            let packs = this.packs.borrow();
            let packs = packs.iter().filter(|p| p.emoji);
            let all = packs.flat_map(|pack| {
                pack.pictures.iter().map(|(name, uri)| complete::Picture {
                    name: name.clone(),
                    uri: uri.clone(),
                    pack: pack.name.clone(),
                })
            });
            all.collect()
        };
        let account = self.account.proxy.clone();
        let proxy = account.clone();
        let weak = Rc::downgrade(self);
        let weak2 = weak.clone();
        let completer = Completer::new(
            &self.composer.view,
            Sources {
                people: Box::new(people),
                everyone: self.call_all.clone(),
                avatar: Box::new(move |avatar, uri| load_avatar(avatar, &account, uri)),
                pictures: Box::new(pictures),
                picture: Box::new(move |image, uri| {
                    let image = image.clone();
                    load_picture(&proxy, uri, move |p| image.set_paintable(p.as_ref()));
                }),
            },
            Box::new(move |shown, id| {
                if let Some(this) = weak.upgrade() {
                    this.stands_for(shown, id);
                }
            }),
            Box::new(move |shown, id| {
                if let Some(this) = weak2.upgrade() {
                    // Unless one was chosen that has the same name.
                    let known = this.mentions.borrow().iter().any(|(s, _)| s == shown);
                    if !known {
                        this.stands_for(shown, id);
                    }
                }
            }),
        );
        self.completer.replace(Some(completer));
    }

    /// Remembers what a part of the text means.
    fn stands_for(&self, shown: &str, what: &str) {
        let mut mentions = self.mentions.borrow_mut();
        // Of two people by the same name, both are told.
        if what.starts_with("mxc://") {
            mentions.retain(|(s, _)| s != shown);
        }
        mentions.push((shown.to_owned(), what.to_owned()));
    }

    /// Asks which emoji and stickers there are to choose from.
    pub fn fetch_packs(self: &Rc<Self>) {
        let Some(proxy) = self.proxy() else { return };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let packs = run(async move { proxy.list_packs().await }).await;
            if let (Some(this), Ok(packs)) = (weak.upgrade(), packs) {
                this.panel.update(&packs);
                this.packs.replace(packs);
            }
        });
    }

    /// Formats what's selected, or makes a place to write in, and goes on
    /// there.
    fn format(&self, kind: format::Kind, menu: Option<gtk::Popover>) {
        self.composer.format(kind);
        self.write_on(menu);
    }

    /// Back to the message box after choosing something in a menu.
    fn write_on(&self, menu: Option<gtk::Popover>) {
        self.composer.grab_focus();
        // GTK then gives the focus to what was clicked in the menu, though
        // that's closed. Taken back when it does.
        let window = self.composer.view.root().and_downcast::<gtk::Window>();
        let (Some(window), Some(menu)) = (window, menu) else {
            return;
        };
        let view = self.composer.view.downgrade();
        let id = window.connect_focus_widget_notify(move |w| {
            let focus = gtk::prelude::GtkWindowExt::focus(w);
            if !menu.is_mapped() && focus.is_some_and(|f| f.is_ancestor(&menu)) {
                let view = view.clone();
                glib::idle_add_local_once(move || {
                    if let Some(view) = view.upgrade() {
                        view.grab_focus();
                    }
                });
            }
        });
        glib::timeout_add_local_once(Duration::from_secs(1), move || window.disconnect(id));
    }

    /// Asks for a link, to put in place of what's selected or where the
    /// cursor is.
    fn add_link(self: &Rc<Self>) {
        let Some(window) = self.window() else { return };
        let ask = adw::AlertDialog::new(Some(&gettext("Add Link")), None);
        let shown = adw::EntryRow::builder().title(gettext("Text")).build();
        shown.set_text(&self.composer.selected_text().replace('\n', " "));
        let address = adw::EntryRow::builder()
            .title(gettext("Address"))
            .input_purpose(gtk::InputPurpose::Url)
            .build();
        let group = adw::PreferencesGroup::new();
        for row in [&shown, &address] {
            row.set_activates_default(true);
            group.add(row);
        }
        ask.set_extra_child(Some(&group));
        ask.add_responses(&[("cancel", &gettext("_Cancel")), ("add", &gettext("_Add"))]);
        ask.set_response_appearance("add", adw::ResponseAppearance::Suggested);
        ask.set_default_response(Some("add"));
        ask.set_response_enabled("add", false);
        let weak = ask.downgrade();
        address.connect_changed(move |row| {
            if let Some(ask) = weak.upgrade() {
                ask.set_response_enabled("add", format::address(&row.text()).is_some());
            }
        });
        let first = if shown.text().is_empty() {
            &shown
        } else {
            &address
        };
        ask.set_focus(Some(first));
        let weak = Rc::downgrade(self);
        ask.connect_response(Some("add"), move |_, _| {
            if let (Some(this), Some(to)) = (weak.upgrade(), format::address(&address.text())) {
                this.composer.insert(&format::link(&shown.text(), &to));
                this.composer.grab_focus();
            }
        });
        ask.present(Some(&window.window));
    }

    /// All emoji and stickers, to put into the message.
    fn show_panel(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        let packs = self.packs.borrow().clone();
        self.tell_used();
        self.panel.open(packs, true, true, move |pick| {
            let Some(this) = weak.upgrade() else { return };
            match pick {
                Pick::Emoji(emoji) => {
                    this.composer.insert(emoji);
                    this.count_emoji(emoji.to_owned());
                }
                Pick::Picture(name, uri) => {
                    let shown = format!(":{name}:");
                    this.composer.insert_word(&shown);
                    this.stands_for(&shown, &uri);
                    this.count_emoji(uri);
                }
                Pick::Sticker(uri) => {
                    this.panel.close();
                    this.send_sticker(uri);
                }
            }
        });
    }

    fn tell_used(&self) {
        let emoji = self.account.used_emoji.borrow().clone();
        let stickers = self.account.used_stickers.borrow().clone();
        self.panel.set_used(emoji, stickers);
    }

    fn count_emoji(&self, emoji: String) {
        let rooms = self.account.rooms.clone();
        glib::spawn_future_local(run(async move { rooms.count_emoji(&emoji).await }));
    }

    fn send_sticker(self: &Rc<Self>, uri: String) {
        let to = match &*self.mode.borrow() {
            Mode::Reply(id) => id.clone(),
            _ => String::new(),
        };
        if !to.is_empty() {
            self.mode.replace(Mode::New);
            self.mode_bar.set_reveal_child(false);
            self.keep_draft_soon();
        }
        self.follow_sent();
        self.call(|p| async move { p.send_sticker(&uri, &to).await });
    }

    pub fn search(&self) {
        // Nothing to search in an invitation.
        if self.proxy.borrow().is_some()
            && let Some(finder) = &*self.finder.borrow()
        {
            finder.open();
        }
    }

    /// The search bar, and what it finds in place of the conversation.
    fn make_finder(self: &Rc<Self>, view: &adw::ToolbarView) {
        let proxy = Rc::downgrade(self);
        let show = Rc::downgrade(self);
        let pick = Rc::downgrade(self);
        let account = self.account.proxy.clone();
        let finder = Finder::new(
            Box::new(move || proxy.upgrade()?.proxy()),
            Box::new(move |avatar, uri| load_avatar(avatar, &account, uri)),
            move |found| {
                if let Some(this) = show.upgrade().filter(|t| t.proxy.borrow().is_some()) {
                    let page = if found { "found" } else { "history" };
                    this.stack.set_visible_child_name(page);
                }
            },
            move |id| {
                if let Some(this) = pick.upgrade() {
                    this.go_to(id);
                }
            },
        );
        self.stack.add_named(&finder.page, Some("found"));
        view.add_top_bar(&finder.bar);
        self.finder.replace(Some(finder));
    }

    /// Whether the user wants to see what links lead to in this room.
    fn previews_links(&self) -> bool {
        let Some(window) = self.window() else {
            return false;
        };
        match window.link_previews.borrow().as_str() {
            "always" => true,
            "unencrypted" => text(&self.room.borrow(), "encryption") == "none",
            _ => false,
        }
    }

    pub fn redraw_links(self: &Rc<Self>) {
        self.redraw(|m| link::first(&text(m, "markup")).is_some());
    }

    /// Shows which account it's with, if there are several.
    pub fn show_mark(&self, several: bool, badges: bool) {
        let account = several.then_some(&*self.account);
        self.title.mark.show(account, badges);
    }

    pub fn redraw_pictures(self: &Rc<Self>) {
        self.redraw(|m| m.contains_key("filename"));
    }

    /// After changing between light and dark, which some of the text is colored for.
    pub fn redraw_code(self: &Rc<Self>) {
        self.redraw(|m| {
            let markup = text(m, "markup");
            // And people, who are in the color of the text.
            markup.contains(spoon_dbus::CODE_START) || markup.contains("<a href=")
        });
    }

    fn redraw(self: &Rc<Self>, which: impl Fn(&Dict) -> bool) {
        let messages: Vec<usize> = self
            .items
            .borrow()
            .iter()
            .enumerate()
            .filter(|(_, i)| which(&i.dict))
            .map(|(n, _)| n)
            .collect();
        for n in messages {
            self.draw(n);
        }
    }

    pub fn window(&self) -> Option<Rc<Window>> {
        self.window.upgrade()
    }

    pub fn proxy(&self) -> Option<RoomProxy<'static>> {
        self.proxy.borrow().clone()
    }

    pub fn room(&self) -> Dict {
        self.room.borrow().clone_dict()
    }

    pub fn focus(&self) {
        self.composer.grab_focus();
    }

    /// Runs a call to the daemon about this room.
    fn call<F, Fut>(self: &Rc<Self>, call: F)
    where
        F: FnOnce(RoomProxy<'static>) -> Fut,
        Fut: Future<Output = zbus::Result<()>> + Send + 'static,
    {
        let (Some(proxy), Some(window)) = (self.proxy(), self.window()) else {
            return;
        };
        let call = call(proxy);
        glib::spawn_future_local(async move {
            window.try_call(call).await;
        });
    }

    /// The room's entry in the list, now and whenever it changes.
    pub fn set_room(self: &Rc<Self>, room: &Dict) {
        let before = self.room.replace(room.clone_dict());
        self.show_call();
        let name = text(room, "name");
        self.title.set_title(&name);
        self.page.set_title(&name);
        load_avatar(
            &self.title.avatar,
            &self.account.proxy,
            &util::room_picture(room),
        );
        let topic = text(room, "topic").replace('\n', " ");
        let members = number(room, "members");
        self.title.set_subtitle(
            &if !topic.is_empty() || flag(room, "direct") || members == 0 {
                topic
            } else {
                let n = u32::try_from(members).unwrap_or(u32::MAX);
                fill(
                    &ngettext("{count} member", "{count} members", n),
                    &[("count", &members.to_string())],
                )
            },
        );
        self.show_lock();
        self.pinned.set_enabled(!pinned(room).is_empty());
        let replaced = !text(room, "successor").is_empty();
        let membership = text(room, "membership");
        let invited = membership == "invited";
        let asked = membership == "knocked";
        let outside = invited || asked;
        self.composer_bar.set_visible(!outside && !replaced);
        self.replaced_bar.set_visible(!outside && replaced);
        if self.removed_bar.is_visible() {
            self.removed_bar.set_visible(false);
            self.leave.set_enabled(true);
            self.fetch_rights();
        }
        if membership == text(&before, "membership") {
            // The count can come after the message it's about.
            self.mark_read();
            return;
        }
        if invited {
            self.show_invitation();
        } else if asked {
            self.show_request();
        } else {
            self.stack.set_visible_child_name("loading");
            let this = Rc::downgrade(self);
            glib::spawn_future_local(async move { Self::open(this).await });
        }
    }

    /// Someone removed the user: there's only what was said until then.
    pub fn show_removed(self: &Rc<Self>) {
        self.set_mode(Mode::New, "");
        self.rights.take();
        self.show_call();
        self.composer_bar.set_visible(false);
        self.replaced_bar.set_visible(false);
        self.removed_bar.set_visible(true);
        self.leave.set_enabled(false);
    }

    /// Goes to the room that replaced this one, joining it if need be.
    fn go_to_successor(self: &Rc<Self>, button: &gtk::Button) {
        let Some(window) = self.window() else { return };
        let (rooms, id) = (self.account.rooms.clone(), text(&self.room.borrow(), "id"));
        let (account, button) = (self.account.path.clone(), button.clone());
        button.set_sensitive(false);
        glib::spawn_future_local(async move {
            let new = window.try_call(async move { rooms.join_successor(&id).await });
            if let Some(new) = new.await {
                window.open_when_there(crate::window::key(account.as_str(), &new));
            }
            button.set_sensitive(true);
        });
    }

    /// What's at the start of a room that replaced another: a way back.
    fn beginning(self: &Rc<Self>) -> Option<gtk::Widget> {
        // A thread begins with its first message.
        if !self.thread.borrow().is_empty() {
            return None;
        }
        let old = text(&self.room.borrow(), "predecessor");
        let key = crate::window::key(self.account.path.as_str(), &old);
        if old.is_empty() || !self.window()?.knows(&key) {
            return None;
        }
        let button = gtk::Button::builder()
            .label(gettext("Earlier Messages"))
            .tooltip_text(gettext("Go to the room this one continues"))
            .halign(gtk::Align::Center)
            .margin_top(12)
            .margin_bottom(6)
            .css_classes(["pill"])
            .build();
        let weak = self.window.clone();
        button.connect_clicked(move |_| {
            if let Some(window) = weak.upgrade() {
                window.open_room(&key);
            }
        });
        Some(button.upcast())
    }

    /// A page to show instead of messages.
    fn show_page(&self, page: &adw::StatusPage, name: &str) {
        if let Some(old) = self.stack.child_by_name(name) {
            self.stack.remove(&old);
        }
        self.stack.add_named(page, Some(name));
        self.stack.set_visible_child_name(name);
    }

    /// After a change to what an invitation shows.
    pub fn redraw_invitation(self: &Rc<Self>) {
        let room = self.room();
        if text(&room, "membership") == "invited" {
            load_avatar(
                &self.title.avatar,
                &self.account.proxy,
                &util::room_picture(&room),
            );
            self.show_invitation();
        }
    }

    /// The user asked to join, and waits for an answer.
    fn show_request(self: &Rc<Self>) {
        let back = gtk::Button::builder()
            .label(gettext("_Take Back Request"))
            .use_underline(true)
            .halign(gtk::Align::Center)
            .css_classes(["pill"])
            .build();
        let weak = Rc::downgrade(self);
        back.connect_clicked(move |button| {
            let Some(this) = weak.upgrade() else { return };
            let Some(window) = this.window() else { return };
            let (rooms, id) = (this.account.rooms.clone(), text(&this.room.borrow(), "id"));
            let button = button.clone();
            button.set_sensitive(false);
            glib::spawn_future_local(async move {
                let done = window.try_call(async move { rooms.leave_room(&id).await });
                if done.await.is_none() {
                    button.set_sensitive(true);
                }
            });
        });
        let page = adw::StatusPage::builder()
            .icon_name("mail-unread-symbolic")
            .title(glib::markup_escape_text(&text(&self.room.borrow(), "name")))
            .description(gettext(
                "You’ve asked to join. Someone in the room has to let you in.",
            ))
            .child(&back)
            .build();
        self.show_page(&page, "request");
    }

    fn show_invitation(self: &Rc<Self>) {
        let button = |label: &str, class: &str| {
            gtk::Button::builder()
                .label(label)
                .use_underline(true)
                .css_classes(["pill", class])
                .build()
        };
        let decline = button(&gettext("_Decline"), "flat");
        let accept = button(&gettext("_Accept"), "suggested-action");
        let buttons = gtk::Box::builder()
            .spacing(12)
            .halign(gtk::Align::Center)
            .build();
        buttons.append(&decline);
        buttons.append(&accept);
        let room = self.room.borrow();
        let page = adw::StatusPage::builder()
            .title(glib::markup_escape_text(&text(&room, "name")))
            .description(if flag(&room, "direct") {
                gettext("Wants to chat with you")
            } else {
                if flag(&self.room.borrow(), "space") {
                    gettext("You’re invited to join this space, which holds several rooms")
                } else {
                    gettext("You’re invited to join this room")
                }
            })
            .build();
        let below = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(24)
            .build();
        let inviter = text(&room, "inviter");
        if inviter.is_empty() {
            page.set_icon_name(Some("mail-unread-symbolic"));
        } else {
            let (name, picture) = (text(&room, "inviter-name"), text(&room, "inviter-avatar"));
            let avatar = adw::Avatar::new(48, Some(&name), true);
            if !util::HIDE_INVITE_PICTURES.get() {
                load_avatar(&avatar, &self.account.proxy, &picture);
            }
            let who = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .valign(gtk::Align::Center)
                .build();
            let line = |label: &str, class: &str| {
                gtk::Label::builder()
                    .label(label)
                    .xalign(0.0)
                    .ellipsize(gtk::pango::EllipsizeMode::Middle)
                    .css_classes([class])
                    .build()
            };
            who.append(&line(&name, "heading"));
            // The name can be anyone's; the ID can't.
            who.append(&line(&inviter, "dim-label"));
            let person = gtk::Box::builder()
                .spacing(12)
                .halign(gtk::Align::Center)
                .build();
            person.append(&avatar);
            person.append(&who);
            below.append(&person);
        }
        below.append(&buttons);
        if !inviter.is_empty() {
            let ignore = gtk::Button::builder()
                .label(gettext("Decline and _Ignore This Person"))
                .use_underline(true)
                .halign(gtk::Align::Center)
                .css_classes(["flat"])
                .build();
            let weak = Rc::downgrade(self);
            let buttons = below.clone();
            ignore.connect_clicked(move |_| {
                let Some(this) = weak.upgrade() else { return };
                let Some(window) = this.window() else { return };
                let (rooms, id) = (this.account.rooms.clone(), text(&this.room.borrow(), "id"));
                let (who, buttons) = (inviter.clone(), buttons.clone());
                buttons.set_sensitive(false);
                glib::spawn_future_local(async move {
                    let done = window.try_call(async move {
                        rooms.set_ignored(&who, true).await?;
                        rooms.leave_room(&id).await
                    });
                    if done.await.is_none() {
                        buttons.set_sensitive(true);
                    }
                });
            });
            below.append(&ignore);
        }
        page.set_child(Some(&below));
        self.show_page(&page, "invitation");
        for (button, join) in [(&accept, true), (&decline, false)] {
            let weak = Rc::downgrade(self);
            let buttons = buttons.clone();
            button.connect_clicked(move |_| {
                let Some(this) = weak.upgrade() else { return };
                let Some(window) = this.window() else { return };
                let (rooms, id) = (this.account.rooms.clone(), text(&this.room.borrow(), "id"));
                buttons.set_sensitive(false);
                let buttons = buttons.clone();
                glib::spawn_future_local(async move {
                    let answered = window.try_call(async move {
                        if join {
                            rooms.join_room(&id).await.map(|_| ())
                        } else {
                            rooms.leave_room(&id).await
                        }
                    });
                    if answered.await.is_none() {
                        buttons.set_sensitive(true);
                    }
                });
            });
        }
    }

    /// `then`: what to do as soon as the room can be asked about things.
    pub fn when_open(&self, then: impl FnOnce(&Rc<Self>) + 'static) {
        self.on_open.replace(Some(Box::new(then)));
    }

    fn opened(self: &Rc<Self>) {
        let then = self.on_open.take();
        if let Some(then) = then {
            then(self);
        }
    }

    /// Has the daemon put the room on the bus, and follows its messages.
    async fn open(this: Weak<Self>) {
        let Some((rooms, id)) = this
            .upgrade()
            .map(|t| (t.account.rooms.clone(), text(&t.room.borrow(), "id")))
        else {
            return;
        };
        let opened = run(async move {
            let path = rooms.open_room(&id).await?;
            RoomProxy::builder(rooms.inner().connection())
                .path(path)?
                .build()
                .await
        })
        .await;
        let proxy = match opened {
            Ok(proxy) => proxy,
            Err(e) => {
                if let Some(this) = this.upgrade() {
                    let page = adw::StatusPage::builder()
                        .icon_name("dialog-error-symbolic")
                        .title(gettext("Can’t Open This Room"))
                        .description(glib::markup_escape_text(&client::explain(&e)))
                        .build();
                    this.stack.add_named(&page, Some("error"));
                    this.stack.set_visible_child_name("error");
                    this.opened();
                }
                return;
            }
        };
        // Listening first, then asking: nothing falls in between.
        let (ready_tx, ready) = async_channel::bounded::<()>(1);
        let p = proxy.clone();
        let events = client::forward(move || async move {
            let items = p.receive_items_changed().await.ok()?;
            let changed = p.receive_changed_identities_changed().await;
            let _ = ready_tx.send(()).await;
            Some(futures_util::stream::select(
                items
                    .filter_map(|s| async move {
                        let args = s.args().ok()?;
                        let splices = args
                            .splices
                            .iter()
                            .map(|(at, gone, new)| {
                                (*at, *gone, new.iter().map(CloneDict::clone_dict).collect())
                            })
                            .collect();
                        Some(Event::Items(args.serial, splices))
                    })
                    .boxed(),
                changed
                    .filter_map(|c| async move { c.get().await.ok().map(Event::Identities) })
                    .boxed(),
            ))
        });
        let _ = ready.recv().await;
        let place = {
            let Some(this) = this.upgrade() else { return };
            this.proxy.replace(Some(proxy));
            this.opened();
            this.go_first.take().map_or(Place::Usual, Place::Message)
        };
        // Meanwhile changes gather in the channel; those that are in what
        // this gets are skipped.
        Self::go(this.clone(), place).await;
        if let Some(this) = this.upgrade() {
            this.stack.set_visible_child_name("history");
            this.fetch_members();
            this.fetch_packs();
            this.fetch_reported();
            this.fetch_rights();
        }
        while let Ok(event) = events.recv().await {
            let Some(this) = this.upgrade() else { return };
            match event {
                Event::Items(serial, splices) => {
                    if serial > this.serial.get() {
                        this.serial.set(serial);
                        let before = this.items.borrow().len();
                        let known = this.latest();
                        for (at, gone, new) in splices {
                            this.splice(at as usize, gone as usize, new);
                        }
                        // Older messages were let go of: they can be loaded
                        // again.
                        if this.items.borrow().len() < before {
                            this.at_start.set(false);
                        }
                        this.take_places(&known);
                        this.arrived();
                        this.scrolled();
                    }
                }
                Event::Identities(who) => this.show_identities(who),
            }
        }
    }

    /// Shows a part of the conversation, loading it if need be.
    async fn go(this: Weak<Self>, place: Place) {
        let Some((proxy, window)) = this.upgrade().and_then(|t| Some((t.proxy()?, t.window()?)))
        else {
            return;
        };
        let at = match &place {
            Place::Message(id) => id.clone(),
            Place::Thread(id) => format!("thread:{id}"),
            Place::Newest => "newest".to_owned(),
            Place::Usual => {
                let newest = async {
                    let bus = client::bus().await?;
                    run(async move { DaemonProxy::new(&bus).await?.open_at_newest().await }).await
                };
                match newest.await {
                    Ok(true) => "newest".to_owned(),
                    _ => "read".to_owned(),
                }
            }
        };
        let got = run(async move {
            // The rest is worth having even if the message can't be found.
            let shown = proxy.show(&at).await;
            (shown, proxy.get_items().await)
        });
        let (shown, items) = got.await;
        let Some(this) = this.upgrade() else { return };
        let Ok((serial, items)) = items else { return };
        let (found, live) = match shown {
            Ok(shown) => shown,
            Err(e) => {
                let said = match place {
                    Place::Thread(_) => gettext("Can’t open this thread: {reason}"),
                    _ => gettext("Can’t go to that message: {reason}"),
                };
                window.toast(&fill(&said, &[("reason", &client::explain(&e))]));
                // What was there stays, and it's still the right place.
                if !this.items.borrow().is_empty() {
                    return;
                }
                (String::new(), true)
            }
        };
        this.serial.set(serial);
        let thread = match &place {
            Place::Thread(id) => id,
            _ => "",
        };
        let other = this.thread.replace(thread.to_owned()) != thread;
        this.thread_bar.set_revealed(!thread.is_empty());
        this.live.set(live);
        this.at_start.set(false);
        this.history.set_partial(!live);
        let before = this.items.borrow().len();
        this.splice(0, before, items);
        // Those in both kept their looks.
        if other {
            this.redraw(|m| m.contains_key("thread") || number(m, "replies") > 0);
        }
        match place {
            Place::Message(_) if !found.is_empty() => this.show_message(&found),
            Place::Usual if !found.is_empty() => {
                this.marked.replace(found.clone());
                this.set_new_line();
                let row = {
                    let items = this.items.borrow();
                    let new = this.new_from.borrow();
                    items
                        .iter()
                        .find(|i| text(&i.dict, "key") == *new)
                        .map(|i| i.row.clone())
                };
                match row {
                    Some(row) => this.history.scroll_to(&row),
                    None => this.history.scroll_to_end(),
                }
            }
            _ => this.history.scroll_to_end(),
        }
        this.scrolled_soon();
    }

    /// Shows only a thread.
    fn open_thread(self: &Rc<Self>, id: &str) {
        if self.proxy.borrow().is_some() && *self.thread.borrow() != id {
            let place = Place::Thread(id.to_owned());
            glib::spawn_future_local(Self::go(Rc::downgrade(self), place));
        }
    }

    /// Back to the conversation, where the thread began if that's known.
    fn close_thread(self: &Rc<Self>) {
        if !self.thread.borrow().is_empty() {
            glib::spawn_future_local(Self::go(Rc::downgrade(self), Place::Newest));
        }
    }

    /// Asks for everyone's names and pictures, to show who has read what.
    fn fetch_members(self: &Rc<Self>) {
        let Some(proxy) = self.proxy() else { return };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let list = run(async move { proxy.get_members().await }).await;
            let (Some(this), Ok(list)) = (weak.upgrade(), list) else {
                return;
            };
            let members = list
                .iter()
                .map(Person::member)
                .map(|p| (p.id.clone(), p))
                .collect();
            this.members.replace(members);
            let (weak, proxy) = (Rc::downgrade(&this), this.proxy());
            if let Some(proxy) = proxy {
                glib::spawn_future_local(async move {
                    let can = run(async move { proxy.can_call_all().await }).await;
                    if let Some(this) = weak.upgrade() {
                        this.call_all.set(can.unwrap_or(false));
                    }
                });
            }
            let read: Vec<usize> = this
                .items
                .borrow()
                .iter()
                .enumerate()
                .filter(|(_, i)| !readers(&i.dict).is_empty())
                .map(|(i, _)| i)
                .collect();
            for i in read {
                this.draw(i);
            }
        });
    }

    // ----- The messages -----

    /// Applies one change to the list of messages.
    fn splice(self: &Rc<Self>, at: usize, gone: usize, new: Vec<Dict>) {
        let count = new.len();
        let mut stale = Vec::new();
        {
            let mut items = self.items.borrow_mut();
            let at = at.min(items.len());
            let gone = gone.min(items.len() - at);
            // A message that is only different keeps its row, and with it its
            // place, focus and selection.
            let mut old: HashMap<String, Item> = items
                .splice(at..at + gone, [])
                .map(|item| (text(&item.dict, "key"), item))
                .collect();
            for (i, dict) in new.into_iter().enumerate() {
                let known = old.remove(&text(&dict, "key"));
                if known.as_ref().is_none_or(|k| k.dict != dict) {
                    stale.push(at + i);
                }
                let row = known.map_or_else(
                    || {
                        gtk::Box::builder()
                            .orientation(gtk::Orientation::Vertical)
                            .css_classes(["message-row"])
                            .build()
                    },
                    |k| k.row,
                );
                let item = Item {
                    dict,
                    row,
                    grouped: false,
                    fold: Fold::No,
                };
                items.insert(at + i, item);
            }
            let rows: Vec<gtk::Box> = items[at..at + count]
                .iter()
                .map(|i| i.row.clone())
                .collect();
            self.history.splice(at, gone, &rows);
        }
        // What comes before a message decides whether it shows a name, and
        // what comes after the line above new ones whether that shows.
        for i in [at.wrapping_sub(1), at, at + count] {
            if !stale.contains(&i) {
                stale.push(i);
            }
        }
        // The same goes for messages that kept their rows but have others
        // before them now.
        {
            let items = self.items.borrow();
            for i in at..(at + count).min(items.len()) {
                if grouped(&items, i) != items[i].grouped && !stale.contains(&i) {
                    stale.push(i);
                }
            }
        }
        for i in self.refold(at, at + count) {
            if !stale.contains(&i) {
                stale.push(i);
            }
        }
        for i in self.find_replies() {
            if !stale.contains(&i) {
                stale.push(i);
            }
        }
        for i in stale {
            self.draw(i);
        }
    }

    /// Looks again which messages have been replied to. Returns those that
    /// look different now.
    fn find_replies(&self) -> Vec<usize> {
        let items = self.items.borrow();
        let mut now: HashMap<String, Vec<String>> = HashMap::new();
        for dict in items.iter().map(|i| &i.dict) {
            let to = text(dict, "reply-to");
            if !to.is_empty() && text(dict, "type") != "deleted" {
                now.entry(to).or_default().push(text(dict, "id"));
            }
        }
        let before = self.replies.replace(now);
        let now = self.replies.borrow();
        let count =
            |of: &HashMap<String, Vec<String>>, id| of.get(id).map_or(0, |r| r.len().min(2));
        let changed: HashSet<&String> = before
            .keys()
            .chain(now.keys())
            .filter(|id| count(&before, *id) != count(&now, *id))
            .collect();
        if changed.is_empty() {
            return Vec::new();
        }
        (0..items.len())
            .filter(|i| changed.contains(&text(&items[*i].dict, "id")))
            .collect()
    }

    /// Goes to the reply to a message, or the first of them.
    fn replied(self: &Rc<Self>, m: &Dict, own: bool) -> Option<gtk::Button> {
        let id = text(m, "id");
        let count = self.replies.borrow().get(&id).map_or(0, Vec::len);
        if count == 0 || id.is_empty() {
            return None;
        }
        // Down and toward the reply: right under theirs, left under ours.
        let icon = if own {
            "replied-ours-symbolic"
        } else {
            "replied-symbolic"
        };
        let button = gtk::Button::builder()
            .child(&gtk::Image::builder().icon_name(icon).pixel_size(12).build())
            .tooltip_text(match count {
                1 => gettext("Go to Reply"),
                _ => gettext("Go to the First Reply"),
            })
            .valign(gtk::Align::Center)
            .css_classes(["reply-badge", "pill"])
            .build();
        let weak = Rc::downgrade(self);
        button.connect_clicked(move |_| {
            let Some(this) = weak.upgrade() else { return };
            let first = this
                .replies
                .borrow()
                .get(&id)
                .and_then(|r| r.first().cloned());
            if let Some(reply) = first {
                this.go_to(&reply);
            }
        });
        Some(button)
    }

    /// Decides again which of the things that happened show as one, around
    /// the items `from` to `to`. Returns those that look different now.
    fn refold(&self, from: usize, to: usize) -> Vec<usize> {
        let mut items = self.items.borrow_mut();
        let unfolded = self.unfolded.borrow();
        let mut start = from.min(items.len());
        while start > 0 && foldable(&items[start - 1].dict) {
            start -= 1;
        }
        let mut stale = Vec::new();
        let mut i = start;
        while i < items.len() && (i < to || foldable(&items[i].dict)) {
            let mut end = i;
            while end < items.len() && foldable(&items[end].dict) {
                end += 1;
            }
            let run: Vec<&Dict> = items[i..end].iter().map(|i| &i.dict).collect();
            let line = folded(&run);
            let open = run.iter().any(|d| unfolded.contains(&text(d, "key")));
            for n in i..end.max(i + 1) {
                let fold = match &line {
                    Some(line) if n == i => Fold::First(line.clone(), open),
                    Some(_) if !open => Fold::Hidden,
                    _ => Fold::No,
                };
                if items[n].fold != fold {
                    items[n].fold = fold;
                    stale.push(n);
                }
            }
            i = end.max(i + 1);
        }
        stale
    }

    /// Shows each of the things that happened, or one line for all of them.
    fn unfold(self: &Rc<Self>, key: &str, open: bool) {
        let at = {
            let items = self.items.borrow();
            let Some(at) = items.iter().position(|i| text(&i.dict, "key") == key) else {
                return;
            };
            let mut unfolded = self.unfolded.borrow_mut();
            for item in items[at..].iter().take_while(|i| foldable(&i.dict)) {
                let key = text(&item.dict, "key");
                if open {
                    unfolded.insert(key);
                } else {
                    unfolded.remove(&key);
                }
            }
            at
        };
        for i in self.refold(at, at + 1) {
            self.draw(i);
        }
    }

    /// The days' names depend on what day it is.
    pub fn redraw_days(self: &Rc<Self>) {
        let today = glib::DateTime::now_local()
            .and_then(|now| now.format("%F"))
            .map(|today| today.to_string())
            .unwrap_or_default();
        if self.drawn_on.replace(today.clone()) == today {
            return;
        }
        let days: Vec<usize> = {
            let items = self.items.borrow();
            let days = items.iter().enumerate();
            days.filter(|(_, i)| text(&i.dict, "kind") == "day")
                .map(|(i, _)| i)
                .collect()
        };
        for i in days {
            self.draw(i);
        }
    }

    fn draw(self: &Rc<Self>, index: usize) {
        let joined = {
            let mut items = self.items.borrow_mut();
            if index >= items.len() {
                return;
            }
            let joined = grouped(&items, index);
            items[index].grouped = joined;
            joined
        };
        let items = self.items.borrow();
        let item = &items[index];
        while let Some(child) = item.row.first_child() {
            item.row.remove(&child);
        }
        let dict = &item.dict;
        let new = !text(dict, "key").is_empty() && text(dict, "key") == *self.new_from.borrow();
        if new {
            item.row.append(&new_line());
        }
        if item.fold == Fold::Hidden {
            item.row.add_css_class("folded");
            return;
        }
        item.row.remove_css_class("folded");
        if let Fold::First(line, open) = &item.fold {
            item.row.append(&self.fold_button(dict, line, *open));
            if !open {
                return;
            }
        }
        let widget = match text(dict, "kind").as_str() {
            "message" => self.message(dict, joined && !new),
            "event" if !text(dict, "body").is_empty() => gtk::Label::builder()
                .label(text(dict, "body"))
                .wrap(true)
                .justify(gtk::Justification::Center)
                .css_classes(["event"])
                .build()
                .upcast(),
            "day" => gtk::Label::builder()
                .label(day(number(dict, "time")))
                .css_classes(["day"])
                .build()
                .upcast(),
            "start" => match self.beginning() {
                Some(widget) => widget,
                None => return,
            },
            // The daemon's "new" line follows what is read; this window draws
            // its own, which stays where it was.
            _ => return,
        };
        item.row.append(&widget);
    }

    fn fold_button(self: &Rc<Self>, dict: &Dict, line: &str, open: bool) -> gtk::Button {
        let line = gtk::Label::builder()
            .label(line)
            .wrap(true)
            .justify(gtk::Justification::Center)
            .build();
        let content = beside(&line, 4, gtk::Align::Start, false);
        content.append(
            &gtk::Image::builder()
                .icon_name(if open {
                    "pan-up-symbolic"
                } else {
                    "pan-down-symbolic"
                })
                .pixel_size(12)
                .build(),
        );
        let button = gtk::Button::builder()
            .child(&content)
            .halign(gtk::Align::Center)
            .css_classes(["flat", "event", "fold"])
            .build();
        let (weak, key) = (Rc::downgrade(self), text(dict, "key"));
        button.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.unfold(&key, !open);
            }
        });
        button
    }

    /// Puts the "New" line above the first message, by someone else, after the
    /// last read one.
    fn set_new_line(self: &Rc<Self>) {
        let (old, new) = {
            let items = self.items.borrow();
            let marked = self.marked.borrow();
            let after = position(&items, &marked).map_or(0, |i| i + 1);
            let new = items[after..]
                .iter()
                .position(|i| text(&i.dict, "kind") == "message" && !flag(&i.dict, "own"))
                .map(|i| i + after);
            let old = self.new_from.borrow();
            let old = items.iter().position(|i| text(&i.dict, "key") == *old);
            let key = new.map_or_else(String::new, |i| text(&items[i].dict, "key"));
            (old, (new, key))
        };
        self.new_from.replace(new.1);
        for i in [old, new.0].into_iter().flatten() {
            self.draw(i);
        }
    }

    /// New messages that aren't seen as they come in get a line above them.
    fn arrived(self: &Rc<Self>) {
        let Some(window) = self.window() else { return };
        let seen = window.reading(&self.key) && self.history.near_end();
        if !self.live.get() || seen || self.marked.borrow().is_empty() {
            return;
        }
        // A line stays where it is until all there was has been read.
        let more = {
            let items = self.items.borrow();
            let marked = position(&items, &self.marked.borrow());
            items[marked.map_or(items.len(), |m| m + 1)..]
                .iter()
                .any(|i| text(&i.dict, "kind") == "message" && !flag(&i.dict, "own"))
        };
        if more && self.caught_up.replace(false) {
            self.set_new_line();
        }
    }

    /// Who has read up to a message: a stack of their pictures, latest on
    /// top. Always as wide, so that nothing moves as they come and go.
    fn readers(self: &Rc<Self>, m: &Dict) -> gtk::Widget {
        let who = readers(m);
        if who.is_empty() {
            // In another: what a widget asks for includes its margins in the
            // style, which come on top of the pictures.
            let space = gtk::Box::default();
            space.append(&gtk::Box::builder().width_request(READER).build());
            return space.upcast();
        }
        let people: Vec<(Person, u64)> =
            who.iter().map(|(id, at)| (self.person(id), *at)).collect();
        // The first to read it in front, at the bottom, and later ones behind
        // it, each a bit higher; dots in the last place if there are more. As
        // tall as a message of one line.
        let shown = people.len().min(READERS_MAX);
        let more = people.len() > READERS_MAX;
        let stack = gtk::Fixed::builder()
            .width_request(READER)
            .height_request(READER + READERS_STEP * (shown as i32 - 1))
            .build();
        for (i, (person, _)) in people.iter().rev().take(shown).enumerate().rev() {
            let y = f64::from(READERS_STEP) * (shown - 1 - i) as f64;
            if more && i == READERS_MAX - 1 {
                let rest = gtk::Box::builder()
                    .width_request(READER)
                    .height_request(READER)
                    .css_classes(["readers-more"])
                    .build();
                stack.put(&rest, 0.0, y);
                // In the part that shows.
                let dots = gtk::Image::builder()
                    .icon_name("view-more-horizontal-symbolic")
                    .pixel_size(12)
                    .build();
                stack.put(&dots, 3.0, y - 1.0);
                continue;
            }
            let avatar = adw::Avatar::new(READER, Some(&person.name), i == 0);
            load_avatar(&avatar, &self.account.proxy, &person.avatar);
            if i > 0 {
                avatar.add_css_class("under");
            }
            stack.put(&avatar, 0.0, y);
        }
        let names: Vec<&str> = people
            .iter()
            .take(8)
            .map(|(p, _)| p.name.as_str())
            .collect();
        let mut names = names.join(", ");
        if people.len() > 8 {
            names.push('…');
        }
        let button = gtk::Button::builder()
            .child(&stack)
            .valign(gtk::Align::End)
            .css_classes(["flat", "readers"])
            .build();
        let said = fill(&gettext("Read by {names}"), &[("names", &names)]);
        button.update_property(&[gtk::accessible::Property::Label(&said)]);
        let list = {
            let (weak, button) = (Rc::downgrade(self), button.downgrade());
            move || {
                let (this, button) = (weak.upgrade()?, button.upgrade()?);
                Some(this.people_popover(button.upcast_ref(), &people))
            }
        };
        let f = list.clone();
        button.connect_clicked(move |_| {
            if let Some(list) = f() {
                list.popup();
            }
        });
        self.tell_at_rest(&button, list);
        button.upcast()
    }

    /// A list of people that lead to their info, each with a time if there is
    /// one, to show at `anchor`.
    fn people_popover(
        self: &Rc<Self>,
        anchor: &gtk::Widget,
        people: &[(Person, u64)],
    ) -> gtk::Popover {
        let list = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        let popover = gtk::Popover::new();
        // One at a time.
        if let Some(before) = self.resting.upgrade() {
            before.popdown();
        }
        self.resting.set(Some(&popover));
        for (person, at) in people.iter().take(100) {
            let line = gtk::Box::builder().spacing(8).build();
            let avatar = adw::Avatar::new(24, Some(&person.name), true);
            load_avatar(&avatar, &self.account.proxy, &person.avatar);
            line.append(&avatar);
            line.append(
                &gtk::Label::builder()
                    .label(&person.name)
                    .xalign(0.0)
                    .hexpand(true)
                    .ellipsize(gtk::pango::EllipsizeMode::End)
                    .max_width_chars(28)
                    .build(),
            );
            if *at > 0 {
                line.append(
                    &gtk::Label::builder()
                        .label(crate::timefmt::message(*at as i64))
                        .css_classes(["caption", "dim-label"])
                        .build(),
                );
            }
            let button = gtk::Button::builder()
                .child(&line)
                .css_classes(["flat", "reader"])
                .build();
            let (weak, person, p) = (Rc::downgrade(self), person.clone(), popover.downgrade());
            button.connect_clicked(move |_| {
                if let Some(p) = p.upgrade() {
                    p.popdown();
                }
                if let Some(this) = weak.upgrade() {
                    people::info(&this, &person);
                }
            });
            list.append(&button);
        }
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .propagate_natural_width(true)
            .max_content_height(320)
            .child(&list)
            .build();
        popover.set_child(Some(&scroller));
        popover.set_parent(anchor);
        popover.connect_closed(|p| {
            let p = p.clone();
            glib::idle_add_local_once(move || {
                if p.parent().is_some() {
                    p.unparent();
                }
            });
        });
        // The message may be drawn anew meanwhile.
        let weak = popover.downgrade();
        anchor.connect_unmap(move |_| {
            if let Some(p) = weak.upgrade().filter(|p| p.parent().is_some()) {
                p.unparent();
            }
        });
        popover
    }

    fn message(self: &Rc<Self>, m: &Dict, grouped: bool) -> gtk::Widget {
        let own = flag(m, "own");
        let direct = flag(&self.room.borrow(), "direct");
        let align = if own {
            gtk::Align::End
        } else {
            gtk::Align::Start
        };
        let side = if own { "outgoing" } else { "incoming" };
        let column = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(2)
            .halign(align)
            .build();
        if !own && !direct && !grouped {
            column.append(
                &gtk::Label::builder()
                    .label(text(m, "sender-name"))
                    .tooltip_text(text(m, "sender"))
                    .xalign(0.0)
                    .ellipsize(gtk::pango::EllipsizeMode::End)
                    .css_classes(["message-sender"])
                    .build(),
            );
        }
        let bubble = self.bubble(m);
        let kind = text(m, "type");
        let line = beside(&bubble, 4, align, false);
        if kind != "deleted" {
            let more = gtk::Button::builder()
                .icon_name("view-more-symbolic")
                .tooltip_text(gettext("Message Menu"))
                .valign(gtk::Align::Center)
                .css_classes(["flat", "circular", "message-menu"])
                .build();
            let (weak, id) = (Rc::downgrade(self), text(m, "id"));
            more.connect_clicked(move |b| {
                if let Some(this) = weak.upgrade() {
                    this.show_menu(b.upcast_ref(), &id);
                }
            });
            if own {
                line.prepend(&more);
            } else {
                line.append(&more);
            }
            // Also with a right click or a long press.
            let click = gtk::GestureClick::builder().button(3).build();
            let anchor = more.downgrade();
            click.connect_pressed(move |g, _, _, _| {
                g.set_state(gtk::EventSequenceState::Claimed);
                if let Some(more) = anchor.upgrade() {
                    more.emit_clicked();
                }
            });
            bubble.add_controller(click);
            let press = gtk::GestureLongPress::builder()
                .propagation_phase(gtk::PropagationPhase::Capture)
                .build();
            let anchor = more.downgrade();
            press.connect_pressed(move |g, _, _| {
                g.set_state(gtk::EventSequenceState::Claimed);
                if let Some(more) = anchor.upgrade() {
                    more.emit_clicked();
                }
            });
            bubble.add_controller(press);
        }
        column.append(&line);
        let reactions: Vec<(String, u32, bool)> = m
            .get("reactions")
            .and_then(|v| v.try_clone().ok()?.try_into().ok())
            .unwrap_or_default();
        if !reactions.is_empty() {
            let bar = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .spacing(4)
                .halign(align)
                .css_classes(["reactions"])
                .build();
            // In rows: a phone has room for only so many side by side.
            let count = Cell::new(0);
            let append = |button: &gtk::Widget| {
                if count.get() % REACTIONS == 0 {
                    bar.append(&gtk::Box::builder().spacing(4).halign(align).build());
                }
                count.set(count.get() + 1);
                if let Some(row) = bar.last_child().and_downcast::<gtk::Box>() {
                    row.append(button);
                }
            };
            for (emoji, count, ours) in reactions {
                // Some react with words.
                let picture = emoji.starts_with("mxc://");
                let label = gtk::Label::builder()
                    .label(match picture {
                        true => count.to_string(),
                        false => format!("{emoji} {count}"),
                    })
                    .ellipsize(gtk::pango::EllipsizeMode::Middle)
                    .max_width_chars(12)
                    .build();
                let inside = gtk::Box::builder().spacing(5).build();
                if picture {
                    let image = gtk::Image::builder().pixel_size(20).build();
                    inside.append(&image);
                    load_picture(&self.account.proxy, &emoji, move |p| {
                        image.set_paintable(p.as_ref());
                    });
                }
                inside.append(&label);
                let button = gtk::ToggleButton::builder()
                    .child(&inside)
                    .active(ours)
                    .css_classes(["reaction"])
                    .build();
                self.tell_reactors(&button, &text(m, "id"), &emoji);
                let (weak, id) = (Rc::downgrade(self), text(m, "id"));
                button.connect_clicked(move |_| {
                    if let Some(this) = weak.upgrade() {
                        this.react(&id, &emoji);
                    }
                });
                append(button.upcast_ref());
            }
            let add = gtk::Button::builder()
                .icon_name("list-add-symbolic")
                .tooltip_text(gettext("Add Reaction"))
                .css_classes(["flat", "reaction"])
                .build();
            let (weak, id) = (Rc::downgrade(self), text(m, "id"));
            add.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.choose_reaction(&id);
                }
            });
            append(add.upcast_ref());
            column.append(&bar);
        }
        let row = if own || direct {
            column
        } else {
            // In a room, their picture beside the first of each group.
            let row = beside(&column, 4, gtk::Align::Start, false);
            if grouped {
                row.prepend(&gtk::Box::builder().width_request(32).build());
            } else {
                let name = text(m, "sender-name");
                let avatar = adw::Avatar::new(32, Some(&name), true);
                avatar.set_valign(gtk::Align::Start);
                load_avatar(&avatar, &self.account.proxy, &text(m, "sender-avatar"));
                let button = gtk::Button::builder()
                    .child(&avatar)
                    .tooltip_text(&name)
                    .valign(gtk::Align::Start)
                    .css_classes(["flat", "circular", "sender-picture"])
                    .build();
                let (weak, person) = (Rc::downgrade(self), Person::sender(m));
                button.connect_clicked(move |_| {
                    if let Some(this) = weak.upgrade() {
                        people::info(&this, &person);
                    }
                });
                row.prepend(&button);
            }
            row
        };
        // Who has read what, down the right side.
        row.add_css_class("message");
        row.add_css_class(side);
        row.set_hexpand(true);
        let line = beside(&row, 4, gtk::Align::Start, true);
        let readers = self.readers(m);
        readers.add_css_class("readers-place");
        line.append(&readers);
        let row = line;
        if !grouped {
            row.set_margin_top(6);
        }
        row.upcast()
    }

    /// Some or all of what a message says. `covers`: how many covers there
    /// were before.
    fn words(
        self: &Rc<Self>,
        m: &Dict,
        markup: &str,
        covers: &mut usize,
        code: bool,
    ) -> gtk::Widget {
        let kind = text(m, "type");
        let id = text(m, "id");
        let dark = adw::StyleManager::default().is_dark();
        let colored = markup_text::color(markup, dark);
        let markup = markup_text::cover(&colored, covers, |n| {
            self.revealed.borrow().contains(&format!("{id}#{n}"))
        });
        let (markup, emoji) = markup_text::emoji(&markup);
        // As the message's other text, or it would be hard to read there.
        let color = match dark {
            true => "foreground=\"#ffffff\"",
            false => "foreground=\"#000006\" fgalpha=\"80%\"",
        };
        let (markup, mut mentions) = markup_text::people(&markup, color);
        // It can't be selected: it would take each touch that should scroll,
        // or open the menu. That has Select instead.
        let label = gtk::Label::builder()
            .wrap(!code)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .xalign(0.0)
            .build();
        let as_is = gtk::pango::AttrList::new();
        as_is.insert(no_hyphens());
        label.set_attributes(Some(&as_is));
        // Only what parses: anything else is shown as it was written.
        if gtk::pango::parse_markup(&without_links(&markup), '\0').is_ok() {
            label.set_markup(&markup);
        } else {
            label.set_label(&text(m, "body"));
            mentions.clear();
        }
        if flag(m, "everyone") {
            mentions.extend(markup_text::everyone(&label.text()));
        }
        // They can be mixed with those in fonts.
        let alone = markup_text::PLACE.to_string();
        let few = !m.contains_key("parts") && few_emoji(&label.text().replace(&alone, "🙂"));
        match kind.as_str() {
            "deleted" | "undecryptable" => {
                label.add_css_class("undecryptable");
            }
            "notice" | "other" => label.add_css_class("dim-label"),
            "text" if few => label.add_css_class("emoji-only"),
            _ => {}
        }
        let (weak, shown) = (Rc::downgrade(self), markup.clone());
        label.connect_activate_link(move |_, uri| {
            let taken = weak.upgrade().is_some_and(|this| {
                this.uncover(&id, uri) || this.follow_link(uri) || this.doubt_link(&shown, uri)
            });
            match taken {
                true => glib::Propagation::Stop,
                false => glib::Propagation::Proceed,
            }
        });
        if emoji.is_empty() && mentions.is_empty() {
            return label.upcast();
        }
        let size = if few { 48 } else { 22 };
        let rich = Rich::new(&label, &emoji, size, &self.account.proxy);
        rich.highlight(mentions, flag(m, "own"));
        rich.upcast()
    }

    fn bubble(self: &Rc<Self>, m: &Dict) -> gtk::Box {
        let own = flag(m, "own");
        let kind = text(m, "type");
        let bubble = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(2)
            .css_classes(["bubble", if own { "outgoing" } else { "incoming" }])
            .build();
        let reply = text(m, "reply-to");
        if !reply.is_empty() && kind != "deleted" {
            bubble.append(&self.quote(m, reply));
        }
        if m.contains_key("filename") {
            // A video by the picture that comes with it.
            let sized = number(m, "width") > 0 && number(m, "height") > 0;
            bubble.append(&match kind.as_str() {
                "image" | "sticker" => self.picture(m),
                "video" if sized => self.picture(m),
                _ => self.file(m),
            });
        }
        let place = location::parse_geo(&text(m, "geo"));
        if let Some(place) = &place {
            bubble.append(&location::card(place, &text(m, "geo")));
        }
        let id = text(m, "id");
        let markup = text(m, "markup");
        let poll = kind == "poll";
        if poll {
            let (weak, id) = (Rc::downgrade(self), id.clone());
            bubble.append(&poll::card(m, move |answers| {
                let Some(this) = weak.upgrade() else { return };
                let id = id.clone();
                this.call(|p| async move {
                    let answers: Vec<&str> = answers.iter().map(String::as_str).collect();
                    p.vote(&id, &answers).await
                });
            }));
        }
        // What a place or a poll says is for apps that can't show one.
        if !markup.is_empty() && place.is_none() && !poll {
            let parts: Vec<Part> = m
                .get("parts")
                .and_then(|v| v.try_clone().ok()?.try_into().ok())
                .unwrap_or_default();
            let covers = &mut 0;
            let said: gtk::Widget = if parts.is_empty() || kind == "emote" {
                let mut said = markup.clone();
                if kind == "emote" {
                    let name = glib::markup_escape_text(&text(m, "sender-name"));
                    said = format!("<i><b>{name}</b> {said}</i>");
                }
                self.words(m, &said, covers, false)
            } else {
                parts::show(&parts, |markup, code| self.words(m, markup, covers, code))
            };
            bubble.append(&said);
            if self.previews_links()
                && !matches!(kind.as_str(), "deleted" | "undecryptable")
                && let Some(uri) = link::first(&markup)
            {
                let weak = Rc::downgrade(self);
                link::preview(&said, &self.account.proxy, uri, move |uri| {
                    let window = weak.upgrade().and_then(|this| this.window());
                    gtk::UriLauncher::new(uri).launch(
                        window.as_ref().map(|w| &w.window),
                        gio::Cancellable::NONE,
                        |_| {},
                    );
                });
            }
        }
        if flag(m, "mention") && !own {
            bubble.add_css_class("mention");
        }
        if own && text(m, "state") == "failed" {
            // In sight: a finger can't hover over a mark.
            let why = fill(
                &gettext("Not sent: {reason}"),
                &[("reason", &text(m, "error"))],
            );
            bubble.append(
                &gtk::Label::builder()
                    .label(why)
                    .wrap(true)
                    .wrap_mode(gtk::pango::WrapMode::WordChar)
                    .xalign(0.0)
                    .css_classes(["caption", "message-failed"])
                    .build(),
            );
        }

        let meta = gtk::Box::builder()
            .spacing(4)
            .halign(if own {
                gtk::Align::End
            } else {
                gtk::Align::Start
            })
            .build();
        let caption = |label: String| {
            gtk::Label::builder()
                .label(label)
                .css_classes(["caption", "dim-label"])
                .build()
        };
        let replied = self.replied(m, own);
        if let Some(replied) = replied.as_ref().filter(|_| own) {
            meta.append(replied);
        }
        if flag(m, "edited") {
            meta.append(&caption(gettext("edited")));
        }
        if flag(m, "unverified") {
            // Across the message, whichever side the time is on.
            meta.set_halign(gtk::Align::Fill);
            meta.add_css_class("unverified");
            let label = glib::markup_escape_text(&gettext("Unverified device"));
            let label = gtk::Label::builder()
                .label(format!("<i>{label}</i>"))
                .use_markup(true)
                .css_classes(["caption"])
                .build();
            if own {
                label.set_hexpand(true);
                label.set_halign(gtk::Align::End);
            }
            meta.append(&label);
        }
        let shield = text(m, "shield");
        if !shield.is_empty() {
            meta.append(
                &gtk::Image::builder()
                    .icon_name("dialog-warning-symbolic")
                    .tooltip_text(shield)
                    .pixel_size(12)
                    .css_classes(["message-unencrypted"])
                    .build(),
            );
        }
        let done = number(m, "progress");
        if text(m, "state") == "sending" && m.contains_key("progress") {
            let percent = done.to_string();
            let line = fill(&gettext("Sending: {percent}%"), &[("percent", &percent)]);
            meta.append(&caption(line));
        }
        meta.append(&caption(crate::timefmt::message(number(m, "time"))));
        if let Some(replied) = replied.as_ref().filter(|_| !own) {
            meta.append(replied);
        }
        if self.reported.borrow().contains(&text(m, "id")) {
            meta.append(
                &gtk::Image::builder()
                    .icon_name("mail-mark-junk-symbolic")
                    .tooltip_text(gettext("You reported this message"))
                    .pixel_size(12)
                    .css_classes(["dim-label"])
                    .build(),
            );
        }
        // Its thread, or the one it began, unless that's what shows.
        let (root, replies) = (text(m, "thread"), number(m, "replies"));
        if self.thread.borrow().is_empty() && (!root.is_empty() || replies > 0) {
            let label = match replies {
                1.. if root.is_empty() => fill(
                    &ngettext("{count} reply", "{count} replies", replies as u32),
                    &[("count", &replies.to_string())],
                ),
                _ => gettext("Thread"),
            };
            let button = gtk::Button::builder()
                .label(label)
                .tooltip_text(gettext("Show Only This Thread"))
                .css_classes(["flat", "thread"])
                .build();
            let root = if root.is_empty() { text(m, "id") } else { root };
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.open_thread(&root);
                }
            });
            meta.append(&button);
        }
        if own {
            // Sent needs no mark; who has read it shows beside it.
            match text(m, "state").as_str() {
                "sending" => bubble.add_css_class("pending"),
                "failed" => meta.append(
                    &gtk::Image::builder()
                        .icon_name("dialog-error-symbolic")
                        .tooltip_text(text(m, "error"))
                        .pixel_size(16)
                        .css_classes(["message-failed"])
                        .build(),
                ),
                _ => {}
            }
        }
        bubble.append(&meta);
        bubble
    }

    fn quote(self: &Rc<Self>, m: &Dict, reply: String) -> gtk::Box {
        let quote = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .css_classes(["quote", "caption"])
            .tooltip_text(gettext("Go to Message"))
            .build();
        let label = |text: String, class: &str| {
            gtk::Label::builder()
                .label(text)
                .xalign(0.0)
                .single_line_mode(true)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .css_classes([class])
                .build()
        };
        let sender = text(m, "reply-sender");
        // As tall while it's loading as after, so that nothing moves.
        quote.append(&label(sender, "caption-heading"));
        let body = text(m, "reply-body");
        let body = if body.is_empty() {
            gettext("Loading…")
        } else {
            body
        };
        quote.append(&label(body, "caption"));
        let click = gtk::GestureClick::new();
        let weak = Rc::downgrade(self);
        click.connect_released(move |g, _, _, _| {
            g.set_state(gtk::EventSequenceState::Claimed);
            if let Some(this) = weak.upgrade() {
                this.go_to(&reply);
            }
        });
        quote.add_controller(click);
        quote
    }

    /// In place of a picture, and as large, until it's clicked.
    fn hidden_picture(self: &Rc<Self>, id: String, w: i32, h: i32) -> gtk::Widget {
        let inside = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build();
        inside.append(&gtk::Image::from_icon_name("image-x-generic-symbolic"));
        // Small ones have no room for words.
        if w >= 120 && h >= 60 {
            inside.append(
                &gtk::Label::builder()
                    .label(gettext("Click to Show"))
                    .css_classes(["caption"])
                    .build(),
            );
        }
        let button = gtk::Button::builder()
            .child(&inside)
            .tooltip_text(gettext("Hidden Image"))
            .width_request(w)
            .height_request(h)
            .halign(gtk::Align::Start)
            .build();
        let weak = Rc::downgrade(self);
        button.connect_clicked(move |_| {
            let Some(this) = weak.upgrade() else { return };
            this.revealed.borrow_mut().insert(id.clone());
            let at = position(&this.items.borrow(), &id);
            if let Some(at) = at {
                this.draw(at);
            }
        });
        button.upcast()
    }

    /// A picture at the size it will have, filled in once it's here.
    fn picture(self: &Rc<Self>, m: &Dict) -> gtk::Widget {
        let (w, h) = (number(m, "width") as f64, number(m, "height") as f64);
        let limit = if text(m, "type") == "sticker" {
            0.5
        } else {
            1.0
        };
        let (w, h) = if w > 0.0 && h > 0.0 {
            let scale = (self.picture_room.get() * limit / w)
                .min(PICTURE_HEIGHT * limit / h)
                .min(1.0);
            ((w * scale).max(24.0), (h * scale).max(24.0))
        } else {
            (200.0, 150.0)
        };
        let (id, name) = (text(m, "id"), text(m, "filename"));
        let video = text(m, "type") == "video";
        let public = flag(&self.room.borrow(), "public");
        let hide = self
            .window()
            .is_some_and(|w| w.hide_images.get() || (public && w.hide_images_in_public.get()));
        if hide && !flag(m, "own") && !self.revealed.borrow().contains(&id) {
            return self.hidden_picture(id, w as i32, h as i32);
        }
        let picture = gtk::Picture::builder()
            .width_request(w as i32)
            .height_request(h as i32)
            .can_shrink(true)
            .content_fit(gtk::ContentFit::Contain)
            .alternative_text(match text(m, "body") {
                caption if caption.is_empty() => text(m, "filename"),
                caption => caption,
            })
            .css_classes(["attachment-picture"])
            .build();
        let waiting = spinner();
        waiting.set_halign(gtk::Align::Center);
        waiting.set_valign(gtk::Align::Center);
        let overlay = gtk::Overlay::builder().child(&picture).build();
        overlay.add_overlay(&waiting);
        if video {
            picture.add_css_class("video");
            let play = gtk::Image::builder()
                .icon_name("media-playback-start-symbolic")
                .pixel_size(24)
                .halign(gtk::Align::Center)
                .valign(gtk::Align::Center)
                .css_classes(["play"])
                .build();
            overlay.add_overlay(&play);
            if let long @ 1.. = number(m, "duration") {
                let long = gtk::Label::builder()
                    .label(util::length(long))
                    .halign(gtk::Align::End)
                    .valign(gtk::Align::End)
                    .css_classes(["length", "caption", "numeric"])
                    .build();
                overlay.add_overlay(&long);
            }
            waiting.set_visible(false);
        }
        // The clamp keeps a large picture from asking for its own size.
        let clamp = adw::Clamp::builder()
            .maximum_size(w as i32)
            .child(&overlay)
            .build();
        let button = gtk::Button::builder()
            .child(&clamp)
            .tooltip_text(text(m, "filename"))
            .halign(gtk::Align::Start)
            .css_classes(["picture", "flat"])
            .build();
        if number(m, "size") > PICTURE_LIMIT && !video && !flag(m, "thumbnail") {
            return self.file(m);
        }
        // The small version of one that moves doesn't.
        let mime = text(m, "mime");
        let moves = !video && moving::may(&mime) && {
            // Most PNGs don't move, and large ones have a small version.
            let limit = if mime == "image/png" {
                500_000
            } else {
                moving::LIMIT
            };
            number(m, "size") <= limit
        };
        let known = self.pictures.borrow().get(&id).cloned();
        if let Some(texture) = known {
            picture.set_paintable(Some(&texture));
            waiting.set_visible(false);
        } else if let Some(proxy) = self.proxy() {
            let (id, weak) = (id.clone(), picture.downgrade());
            let (this, key) = (Rc::downgrade(self), id.clone());
            glib::spawn_future_local(async move {
                let bytes = run(async move {
                    let fd = proxy.get_media(&id, !moves).await.ok()?;
                    util::read(fd).ok()
                })
                .await;
                waiting.set_visible(false);
                if let (true, Some(bytes), Some(picture)) = (moves, &bytes, weak.upgrade())
                    && moving::play(&picture, bytes)
                {
                    return;
                }
                let texture = match bytes {
                    Some(bytes) => texture(bytes).await,
                    None => None,
                };
                if let (Some(this), Some(t)) = (this.upgrade(), &texture) {
                    this.pictures.borrow_mut().insert(key, t.clone());
                }
                let Some(picture) = weak.upgrade() else {
                    return;
                };
                match texture {
                    Some(t) => picture.set_paintable(Some(&t)),
                    // There's a sign to play it already.
                    None if video => {}
                    None => {
                        let broken = gtk::Image::from_icon_name("image-missing-symbolic");
                        broken.set_pixel_size(32);
                        overlay.add_overlay(&broken);
                    }
                }
            });
        }
        let weak = Rc::downgrade(self);
        button.connect_clicked(move |_| {
            let Some(this) = weak.upgrade() else { return };
            if video {
                this.play_video(&id, &name);
            } else {
                this.view_picture(&id, &name);
            }
        });
        button.upcast()
    }

    /// A picture on its own, as large as fits.
    fn play_video(self: &Rc<Self>, id: &str, name: &str) {
        let (Some(window), Some(proxy)) = (self.window(), self.proxy()) else {
            return;
        };
        let start = player::show_video(&window, name);
        let id = id.to_owned();
        glib::spawn_future_local(async move {
            let fetched = window.try_call(async move { proxy.get_media(&id, false).await });
            if let Some(file) = fetched.await {
                start(Playable::new(file));
            }
        });
    }

    /// Fetches a sound, and puts what controls it in the message.
    fn play_sound(self: &Rc<Self>, id: &str, button: &gtk::Button) {
        let (Some(window), Some(proxy)) = (self.window(), self.proxy()) else {
            return;
        };
        button.set_sensitive(false);
        let (weak, id, button) = (Rc::downgrade(self), id.to_owned(), button.clone());
        glib::spawn_future_local(async move {
            let wanted = id.clone();
            let fetched = window.try_call(async move { proxy.get_media(&wanted, false).await });
            let file = fetched.await;
            button.set_sensitive(true);
            let (Some(this), Some(file)) = (weak.upgrade(), file) else {
                return;
            };
            // One at a time.
            for sound in this.sounds.borrow().values() {
                sound.stream.pause();
            }
            let sound = Playable::new(file);
            sound.stream.play();
            this.sounds.borrow_mut().insert(id.clone(), sound);
            let at = position(&this.items.borrow(), &id);
            if let Some(at) = at {
                this.draw(at);
            }
        });
    }

    fn view_picture(self: &Rc<Self>, id: &str, name: &str) {
        let (Some(window), Some(proxy)) = (self.window(), self.proxy()) else {
            return;
        };
        let viewer = Viewer::new();
        let file = viewer::Fetched::default();
        let save = viewer::save_button(&window, name, &file);
        let copy = gtk::Button::builder()
            .icon_name("edit-copy-symbolic")
            .tooltip_text(gettext("Copy Image"))
            .build();
        let waiting = spinner();
        waiting.set_size_request(32, 32);
        waiting.set_halign(gtk::Align::Center);
        waiting.set_valign(gtk::Align::Center);
        let content = gtk::Overlay::builder().child(&viewer.scroll).build();
        content.add_overlay(&waiting);
        // What the gestures are about has to last as long as it's shown.
        let keep = RefCell::new(Some(viewer.clone()));
        viewer::present(&window, name, &[&save, &copy], &content, move || {
            keep.take();
        });
        copy.set_sensitive(false);
        let (weak, v) = (Rc::downgrade(&window), Rc::downgrade(&viewer));
        copy.connect_clicked(move |button| {
            let picture = v.upgrade().and_then(|v| v.picture.paintable());
            let picture = picture.and_downcast::<gdk::Texture>();
            if let (Some(window), Some(picture)) = (weak.upgrade(), picture) {
                button.clipboard().set_texture(&picture);
                window.toast(&gettext("Image copied"));
            }
        });
        let id = id.to_owned();
        let viewer = Rc::downgrade(&viewer);
        glib::spawn_future_local(async move {
            let fetched = window.try_call(async move { proxy.get_media(&id, false).await });
            let fetched = fetched.await;
            waiting.set_visible(false);
            let Some(fetched) = fetched else { return };
            file.set(&fetched);
            save.set_sensitive(true);
            let Ok(bytes) = util::read(fetched) else {
                return;
            };
            Viewer::show(viewer, bytes).await;
            copy.set_sensitive(true);
        });
    }

    fn file(self: &Rc<Self>, m: &Dict) -> gtk::Widget {
        let name = text(m, "filename");
        let icon = match text(m, "type").as_str() {
            "audio" => "audio-x-generic-symbolic",
            "video" => "video-x-generic-symbolic",
            "image" => "image-x-generic-symbolic",
            _ => "text-x-generic-symbolic",
        };
        let labels = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .hexpand(true)
            .build();
        let voice = flag(m, "voice");
        let waveform: Vec<f64> = m
            .get("waveform")
            .and_then(|v| v.try_clone().ok()?.try_into().ok())
            .unwrap_or_default();
        if voice && !waveform.is_empty() {
            labels.append(&player::waveform(waveform));
        } else {
            let shown = match voice {
                true => gettext("Voice Message"),
                false => name.clone(),
            };
            labels.append(
                &gtk::Label::builder()
                    .label(shown)
                    .xalign(0.0)
                    .ellipsize(gtk::pango::EllipsizeMode::Middle)
                    .max_width_chars(32)
                    .build(),
            );
        }
        let mut about = Vec::new();
        if let long @ 1.. = number(m, "duration") {
            about.push(util::length(long));
        }
        if let bytes @ 1.. = number(m, "size")
            && !voice
        {
            about.push(size(bytes));
        }
        if !about.is_empty() {
            labels.append(
                &gtk::Label::builder()
                    .label(about.join(" · "))
                    .xalign(0.0)
                    .css_classes(["caption", "dim-label"])
                    .build(),
            );
        }
        let save = gtk::Button::builder()
            .icon_name("floppy-symbolic")
            .tooltip_text(gettext("Save As…"))
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular"])
            .build();
        let (weak, id) = (Rc::downgrade(self), text(m, "id"));
        save.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.save_file(&id, &name);
            }
        });
        let line = gtk::Box::builder()
            .spacing(10)
            .css_classes(["attachment"])
            .build();
        let (id, kind) = (text(m, "id"), text(m, "type"));
        if let Some(sound) = self.sounds.borrow().get(&id) {
            let controls = gtk::MediaControls::new(Some(&sound.stream));
            controls.set_width_request(260);
            line.append(&controls);
            line.append(&save);
            return line.upcast();
        }
        if matches!(kind.as_str(), "audio" | "video") {
            let play = gtk::Button::builder()
                .icon_name("media-playback-start-symbolic")
                .tooltip_text(gettext("Play"))
                .valign(gtk::Align::Center)
                .css_classes(["circular"])
                .build();
            let (weak, name) = (Rc::downgrade(self), text(m, "filename"));
            play.connect_clicked(move |button| {
                let Some(this) = weak.upgrade() else { return };
                if kind == "video" {
                    this.play_video(&id, &name);
                } else {
                    this.play_sound(&id, button);
                }
            });
            line.append(&play);
        } else {
            line.append(&gtk::Image::from_icon_name(icon));
        }
        line.append(&labels);
        line.append(&save);
        line.upcast()
    }

    fn save_file(self: &Rc<Self>, id: &str, name: &str) {
        let (Some(window), Some(proxy)) = (self.window(), self.proxy()) else {
            return;
        };
        let id = id.to_owned();
        let w = window.clone();
        let bytes = async move {
            let fetched = w.try_call(async move { proxy.get_media(&id, false).await });
            fetched.await.and_then(|fd| util::read(fd).ok())
        };
        glib::spawn_future_local(viewer::save(window, name.to_owned(), bytes));
    }

    // ----- What can be done with a message -----

    fn show_menu(self: &Rc<Self>, anchor: &gtk::Widget, id: &str) {
        let items = self.items.borrow();
        let Some(m) = items.iter().map(|i| &i.dict).find(|d| text(d, "id") == id) else {
            return;
        };
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        let popover = gtk::Popover::builder()
            .child(&content)
            .css_classes(["menu", "message-menu"])
            .build();
        let sent = id.starts_with('$');
        let readable = text(m, "type") != "undecryptable";
        // Nothing can be changed any more after being removed.
        let inside = !self.removed_bar.is_visible();
        if inside && sent && readable {
            let line = || gtk::Box::builder().homogeneous(true).build();
            let quick = |one: &Liked| {
                let button = gtk::Button::new();
                let emoji = match one {
                    Liked::Emoji(emoji) => {
                        button.set_label(emoji);
                        (*emoji).to_owned()
                    }
                    Liked::Picture(name, uri) => {
                        let image = gtk::Image::builder().pixel_size(22).build();
                        button.set_child(Some(&image));
                        button.set_tooltip_text(Some(&format!(":{name}:")));
                        load_picture(&self.account.proxy, uri, move |p| {
                            image.set_paintable(p.as_ref());
                        });
                        uri.clone()
                    }
                };
                // Only that, or they'd have wide margins, as those with words.
                button.set_css_classes(&["flat"]);
                let (weak, id, p) = (Rc::downgrade(self), id.to_owned(), popover.downgrade());
                button.connect_clicked(move |_| {
                    if let Some(p) = p.upgrade() {
                        p.popdown();
                    }
                    if let Some(this) = weak.upgrade() {
                        this.react(&id, &emoji);
                    }
                });
                button
            };
            let more = gtk::Button::builder()
                .icon_name("list-add-symbolic")
                .tooltip_text(gettext("More Emoji"))
                .css_classes(["flat"])
                .build();
            let (weak, id, p) = (Rc::downgrade(self), id.to_owned(), popover.downgrade());
            more.connect_clicked(move |_| {
                if let Some(p) = p.upgrade() {
                    p.popdown();
                }
                if let Some(this) = weak.upgrade() {
                    this.choose_reaction(&id);
                }
            });
            let first = line();
            for emoji in QUICK {
                first.append(&quick(&Liked::Emoji(emoji)));
            }
            content.append(&first);
            // Below, those the user likes, and at its end all others.
            let packs = self.packs.borrow();
            let packs: &[Pack] = match self.account.picture_reactions.get() {
                true => &packs,
                false => &[],
            };
            let used = self.panel.known(&self.account.used_emoji.borrow(), packs);
            let used = used.into_iter();
            let used = used.filter(|l| !QUICK.iter().any(|q| *l == Liked::Emoji(q)));
            let used: Vec<_> = used.take(LIKED).collect();
            if used.is_empty() {
                first.append(&more);
            } else {
                let second = line();
                for one in &used {
                    second.append(&quick(one));
                }
                for _ in used.len()..LIKED {
                    second.append(&gtk::Box::builder().build());
                }
                second.append(&more);
                content.append(&second);
            }
        }
        // Each has a word: a finger can't hover to find out what it is.
        let grid = gtk::Grid::builder()
            .column_homogeneous(true)
            .css_classes(["message-actions"])
            .build();
        let count = Cell::new(0);
        // `more` says it in full, where that takes more than a word or two.
        let add = |icon: &str, label: String, more: &str, action: Box<dyn Fn(&Rc<Chat>)>| {
            let inside = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .spacing(3)
                .valign(gtk::Align::Center)
                .build();
            inside.append(&gtk::Image::from_icon_name(icon));
            inside.append(
                &gtk::Label::builder()
                    .label(&label)
                    .ellipsize(gtk::pango::EllipsizeMode::End)
                    .max_width_chars(11)
                    .build(),
            );
            let button = gtk::Button::builder()
                .child(&inside)
                .tooltip_text(if more.is_empty() { &label } else { more })
                .css_classes(["flat"])
                .build();
            let (weak, p) = (Rc::downgrade(self), popover.downgrade());
            button.connect_clicked(move |_| {
                if let Some(p) = p.upgrade() {
                    p.popdown();
                }
                if let Some(this) = weak.upgrade() {
                    action(&this);
                }
            });
            let at = count.replace(count.get() + 1);
            grid.attach(&button, at % ACTIONS, at / ACTIONS, 1, 1);
            button
        };
        let body = text(m, "body");
        let own_id = id.to_owned();
        if text(m, "state") == "failed" {
            let i = own_id.clone();
            add(
                "view-refresh-symbolic",
                gettext("Try Again"),
                "",
                Box::new(move |this| {
                    let i = i.clone();
                    this.call(|p| async move { p.retry(&i).await });
                }),
            );
        }
        if inside && sent && readable {
            let (i, name) = (own_id.clone(), text(m, "sender-name"));
            let quoted = if body.is_empty() {
                text(m, "filename")
            } else {
                body.clone()
            };
            add(
                "mail-reply-sender-symbolic",
                gettext("Reply"),
                "",
                Box::new(move |this| {
                    let about = fill(
                        &gettext("Replying to {who}: {message}"),
                        &[("who", &name), ("message", &quoted.replace('\n', " "))],
                    );
                    this.set_mode(Mode::Reply(i.clone()), &about);
                }),
            );
            if self.thread.borrow().is_empty() {
                let root = match text(m, "thread") {
                    root if root.is_empty() => own_id.clone(),
                    root => root,
                };
                add(
                    "mail-reply-all-symbolic",
                    gettext("Thread"),
                    &gettext("Reply in Thread"),
                    Box::new(move |this| this.open_thread(&root)),
                );
            }
        }
        if inside && flag(m, "editable") {
            let (i, b, pictures) = (own_id.clone(), body.clone(), pictures_in(m));
            let (label, about) = match (m.contains_key("filename"), body.is_empty()) {
                (false, _) => (gettext("Edit"), gettext("Editing")),
                (true, false) => (gettext("Edit Caption"), gettext("Editing caption")),
                (true, true) => (gettext("Add Caption"), gettext("Adding a caption")),
            };
            add(
                "document-edit-symbolic",
                label,
                "",
                Box::new(move |this| {
                    this.set_mode(Mode::Edit(i.clone()), &about);
                    this.composer.set_text(&b);
                    this.mentions.replace(pictures.clone());
                }),
            );
        }
        if inside && sent && flag(m, "own") && text(m, "type") == "poll" && !flag(m, "poll-ended") {
            let (i, outcome) = (own_id.clone(), poll::outcome(m));
            add(
                "poll-end-symbolic",
                gettext("End Poll"),
                "",
                Box::new(move |this| {
                    let (i, outcome) = (i.clone(), outcome.clone());
                    this.call(|p| async move { p.end_poll(&i, &outcome).await });
                }),
            );
        }
        if sent && readable && flag(&self.rights.borrow(), "can-pin") {
            let i = own_id.clone();
            let on = !pinned(&self.room.borrow()).contains(&i);
            let (icon, label) = match on {
                true => ("view-pin-symbolic", gettext("Pin")),
                false => ("unpin-symbolic", gettext("Unpin")),
            };
            add(
                icon,
                label,
                "",
                Box::new(move |this| {
                    let i = i.clone();
                    this.call(|p| async move { p.set_pinned(&i, on).await });
                }),
            );
        }
        if !body.is_empty() && readable {
            let b = body.clone();
            add(
                "edit-copy-symbolic",
                gettext("Copy"),
                &gettext("Copy Text"),
                Box::new(move |this| this.page.clipboard().set_text(&b)),
            );
            let b = body.clone();
            add(
                "edit-select-all-symbolic",
                gettext("Select"),
                &gettext("Select Text"),
                Box::new(move |this| this.select_text(&b)),
            );
        }
        if sent {
            let i = own_id.clone();
            add(
                "chain-link-symbolic",
                gettext("Link"),
                &gettext("Copy Message Link"),
                Box::new(move |this| this.copy_link(&i)),
            );
        }
        if sent && readable && text(m, "type") != "other" {
            let i = own_id.clone();
            add(
                "mail-forward-symbolic",
                gettext("Forward"),
                "",
                Box::new(move |this| this.forward(&i)),
            );
        }
        if m.contains_key("filename") {
            let (i, name) = (own_id.clone(), text(m, "filename"));
            add(
                "floppy-symbolic",
                gettext("Save"),
                &gettext("Save As…"),
                Box::new(move |this| this.save_file(&i, &name)),
            );
        }
        if text(m, "type") == "image" {
            let i = own_id.clone();
            // Of a caption, there's a copy already.
            let (icon, label) = match body.is_empty() {
                true => ("edit-copy-symbolic", gettext("Copy")),
                false => ("image-x-generic-symbolic", gettext("Image")),
            };
            add(
                icon,
                label,
                &gettext("Copy Image"),
                Box::new(move |this| this.copy_image(&i)),
            );
        }
        if sent && flag(m, "edited") {
            let i = own_id.clone();
            add(
                "document-open-recent-symbolic",
                gettext("Versions"),
                &gettext("Earlier Versions"),
                Box::new(move |this| this.show_versions(&i)),
            );
        }
        let others = sent && flag(&self.rights.borrow(), "can-delete");
        if inside && (flag(m, "own") || others) {
            let i = own_id.clone();
            add(
                "user-trash-symbolic",
                gettext("Delete"),
                "",
                Box::new(move |this| this.confirm_delete(&i)),
            );
        }
        // In a direct chat, there's no doubt who's meant.
        if !flag(m, "own") && !flag(&self.room.borrow(), "direct") {
            type Act = fn(&Rc<Chat>, &Person);
            let direct = gettext("Direct Message");
            let all: [(&str, String, &str, Act); 3] = [
                ("mention-symbolic", gettext("Mention"), "", |c, p| {
                    c.mention(p);
                }),
                (
                    "chat-new-symbolic",
                    gettext("Message"),
                    &direct,
                    people::direct_message,
                ),
                ("person-i-symbolic", gettext("Info"), "", people::info),
            ];
            for (icon, label, more, act) in all {
                let person = Person::sender(m);
                add(icon, label, more, Box::new(move |this| act(this, &person)));
            }
        }
        if sent && !flag(m, "own") {
            let icon = "mail-mark-junk-symbolic";
            if self.reported.borrow().contains(&own_id) {
                add(icon, gettext("Reported"), "", Box::new(|_| {})).set_sensitive(false);
            } else {
                add(
                    icon,
                    gettext("Report"),
                    "",
                    Box::new(move |this| this.report(&own_id)),
                );
            }
        }
        if count.get() > 0 {
            if content.first_child().is_some() {
                content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
            }
            content.append(&grid);
        } else if content.first_child().is_none() {
            return;
        }
        popover.set_parent(anchor);
        popover.connect_closed(|p| {
            let p = p.clone();
            glib::idle_add_local_once(move || p.unparent());
        });
        popover.popup();
    }

    fn call_room(&self, video: bool) {
        if let Some(window) = self.window.upgrade() {
            let room = self.room.borrow().clone_dict();
            crate::call::start(&window, &self.account, &room, &self.key, video);
        }
    }

    /// Offers to call, or to join the call there is.
    pub fn show_call(&self) {
        let may = flag(&self.rights.borrow(), "can-join-calls");
        let room = self.room.borrow();
        let window = self.window.upgrade();
        let here = window.is_some_and(|w| {
            let call = w.call.borrow();
            call.as_ref().is_some_and(|c| c.key == self.key)
        });
        let there_is = room.contains_key("call");
        // One that rings has a bar of its own.
        let rings = room.contains_key("ringing");
        self.call_button.set_visible(may && !there_is && !here);
        self.call_bar
            .set_revealed(may && there_is && !here && !rings);
    }

    /// Learns what the user may do here.
    fn fetch_rights(self: &Rc<Self>) {
        let Some(proxy) = self.proxy() else { return };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let p = proxy.clone();
            let rights = run(async move { p.get_settings().await }).await;
            let p = proxy.clone();
            let encrypt = run(async move { p.can_encrypt().await }).await;
            let changed = run(async move { proxy.changed_identities().await }).await;
            let Some(this) = weak.upgrade() else { return };
            this.may_encrypt.set(encrypt.unwrap_or(false));
            if let Ok(rights) = rights {
                this.rights.replace(rights);
                this.show_call();
                this.show_lock();
            }
            if let Ok(changed) = changed {
                this.show_identities(changed);
            }
        });
    }

    fn show_pinned(self: &Rc<Self>) {
        let none = gettext("The pinned messages can’t be shown.");
        self.show_messages(gettext("Pinned Messages"), none, |p| async move {
            p.list_pinned().await
        });
    }

    fn show_files(self: &Rc<Self>) {
        let none = gettext("There are no pictures or files among the messages on this device.");
        self.show_messages(gettext("Pictures and Files"), none, |p| async move {
            p.list_files().await
        });
    }

    fn show_messages<Fut>(
        self: &Rc<Self>,
        title: String,
        none: String,
        list: fn(RoomProxy<'static>) -> Fut,
    ) where
        Fut: Future<Output = zbus::Result<Vec<Dict>>> + Send + 'static,
    {
        let (Some(proxy), Some(window)) = (self.proxy(), self.window()) else {
            return;
        };
        let (weak, account) = (Rc::downgrade(self), self.account.clone());
        glib::spawn_future_local(async move {
            let Some(found) = window.try_call(list(proxy)).await else {
                return;
            };
            crate::find::show_messages(&window, &account, &title, &none, found, move |id| {
                if let Some(this) = weak.upgrade() {
                    this.go_to(id);
                }
            });
        });
    }

    /// Says whose identity has changed, until the user accepts it.
    fn show_identities(&self, who: Vec<(String, String, bool)>) {
        if let Some((_, name, _)) = who.first() {
            let title = if who.len() == 1 {
                fill(&gettext("{who}’s identity has changed"), &[("who", name)])
            } else {
                gettext("The identities of several people have changed")
            };
            self.identity_bar.set_title(&title);
        }
        self.identity_bar.set_revealed(!who.is_empty());
        self.changed.replace(who);
    }

    /// Explains it, one person at a time.
    fn about_identity(self: &Rc<Self>) {
        let first = self.changed.borrow().first().cloned();
        let (Some((id, name, verified)), Some(window)) = (first, self.window()) else {
            return;
        };
        let mut body = gettext(
            "This happens when someone signs in again after losing their recovery key. It could also mean that someone else is pretending to be them. If in doubt, ask them another way, or verify them.",
        );
        if verified {
            body.push_str("\n\n");
            body.push_str(&gettext(
                "You had verified them, so nothing is sent to them until you accept this or verify them again.",
            ));
        }
        let ask = adw::AlertDialog::new(
            Some(&fill(
                &gettext("{who}’s Identity Has Changed"),
                &[("who", &name)],
            )),
            Some(&body),
        );
        ask.add_responses(&[
            ("cancel", &gettext("_Cancel")),
            ("verify", &gettext("_Verify…")),
            ("accept", &gettext("_Accept")),
        ]);
        let weak = Rc::downgrade(self);
        ask.connect_response(None, move |_, response| {
            let Some(this) = weak.upgrade() else { return };
            let id = id.clone();
            match response {
                "accept" => this.call(|p| async move { p.accept_identity(&id).await }),
                "verify" => {
                    let person = Person {
                        id,
                        name: name.clone(),
                        avatar: String::new(),
                    };
                    if let Some(window) = this.window() {
                        crate::verify::person(&window, &this.account, &person);
                    }
                }
                _ => {}
            }
        });
        ask.present(Some(&window.window));
    }

    /// Starts changing the last message the user sent, if nothing is being
    /// written. False if there's none, or something is.
    fn edit_last(self: &Rc<Self>) -> bool {
        if !self.composer.text().is_empty() || !matches!(*self.mode.borrow(), Mode::New) {
            return false;
        }
        let last = {
            let items = self.items.borrow();
            let last = items
                .iter()
                .map(|i| &i.dict)
                .rev()
                .find(|m| flag(m, "own") && flag(m, "editable") && !m.contains_key("filename"));
            last.map(|m| (text(m, "id"), text(m, "body"), pictures_in(m)))
        };
        let Some((id, body, pictures)) = last else {
            return false;
        };
        self.set_mode(Mode::Edit(id), &gettext("Editing"));
        self.composer.set_text(&body);
        self.mentions.replace(pictures);
        true
    }

    /// Resting the pointer on a reaction says who that was, until it goes
    /// elsewhere. So does a long press or a right click, until dismissed.
    fn tell_reactors(self: &Rc<Self>, button: &gtk::ToggleButton, id: &str, emoji: &str) {
        let list = {
            let (weak, id, emoji) = (Rc::downgrade(self), id.to_owned(), emoji.to_owned());
            let button = button.downgrade();
            move || {
                let (this, button) = (weak.upgrade()?, button.upgrade()?);
                let who = this.reactors(&id, &emoji);
                let who: Vec<_> = who.iter().map(|id| (this.person(id), 0)).collect();
                if who.is_empty() {
                    return None;
                }
                Some(this.people_popover(button.upcast_ref(), &who))
            }
        };
        let press = gtk::GestureLongPress::builder()
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        let f = list.clone();
        press.connect_pressed(move |g, _, _| {
            // Or it would react as well.
            g.set_state(gtk::EventSequenceState::Claimed);
            if let Some(list) = f() {
                list.popup();
            }
        });
        button.add_controller(press);
        let click = gtk::GestureClick::builder().button(3).build();
        let f = list.clone();
        click.connect_pressed(move |g, _, _, _| {
            g.set_state(gtk::EventSequenceState::Claimed);
            if let Some(list) = f() {
                list.popup();
            }
        });
        button.add_controller(click);
        self.tell_at_rest(button, list);
    }

    /// Shows `list` while the pointer rests on the button, or is on the list.
    fn tell_at_rest(
        &self,
        button: &(impl IsA<gtk::Button> + IsA<gtk::Widget>),
        list: impl Fn() -> Option<gtk::Popover> + Clone + 'static,
    ) {
        // Opening it, or closing it: whichever is next.
        let next = Rc::new(Later::default());
        let shown: Rc<glib::WeakRef<gtk::Popover>> = Rc::default();
        let close = {
            let (next, shown) = (Rc::downgrade(&next), shown.clone());
            move || {
                let Some(next) = next.upgrade() else { return };
                let shown = shown.clone();
                next.set(Some(AWAY), move || {
                    if let Some(list) = shown.upgrade() {
                        list.popdown();
                    }
                });
            }
        };
        let open = {
            let (weak, shown, close) = (Rc::downgrade(&next), shown.clone(), close.clone());
            move || {
                let Some(list) = list() else { return };
                // The reaction can still be clicked.
                list.set_autohide(false);
                let motion = gtk::EventControllerMotion::new();
                let next = weak.clone();
                motion.connect_enter(move |_, _, _| {
                    if let Some(next) = next.upgrade() {
                        next.set(None, || ());
                    }
                });
                let close = close.clone();
                motion.connect_leave(move |_| close());
                list.add_controller(motion);
                shown.set(Some(&list));
                list.popup();
            }
        };
        let motion = gtk::EventControllerMotion::new();
        let at = Cell::new(None);
        let (f, was) = (next.clone(), shown.clone());
        motion.connect_motion(move |c, x, y| {
            let finger = c
                .current_event_device()
                .is_some_and(|d| d.source() == gdk::InputSource::Touchscreen);
            // Coming under a pointer that's still isn't resting it there.
            let still = at.replace(Some((x, y))).is_none_or(|was| was == (x, y));
            if finger || still {
                return;
            }
            if was.upgrade().is_some_and(|list| list.is_visible()) {
                f.set(None, || ());
            } else {
                f.set(Some(REST), open.clone());
            }
        });
        let f = next.clone();
        motion.connect_leave(move |_| match shown.upgrade() {
            Some(_) => close(),
            None => f.set(None, || ()),
        });
        button.add_controller(motion);
        button.connect_clicked(move |_| next.set(None, || ()));
    }

    /// Those who reacted like that, by ID.
    fn reactors(&self, id: &str, emoji: &str) -> Vec<String> {
        let items = self.items.borrow();
        let Some(m) = items.iter().map(|i| &i.dict).find(|d| text(d, "id") == id) else {
            return Vec::new();
        };
        let of = |key: &str| m.get(key).and_then(|v| v.try_clone().ok());
        let all: Vec<(String, u32, bool)> = of("reactions")
            .and_then(|v| v.try_into().ok())
            .unwrap_or_default();
        let mut by: Vec<Vec<String>> = of("reacted")
            .and_then(|v| v.try_into().ok())
            .unwrap_or_default();
        match all.iter().position(|(e, ..)| e == emoji) {
            Some(n) if n < by.len() => by.swap_remove(n),
            _ => Vec::new(),
        }
    }

    /// Someone in the room, or at least their ID.
    fn person(&self, id: &str) -> Person {
        let members = self.members.borrow();
        members.get(id).cloned().unwrap_or_else(|| Person {
            id: id.to_owned(),
            name: id
                .trim_start_matches('@')
                .split(':')
                .next()
                .unwrap_or(id)
                .to_owned(),
            avatar: String::new(),
        })
    }

    /// Reacts with any emoji there is.
    fn choose_reaction(self: &Rc<Self>, id: &str) {
        let (weak, id) = (Rc::downgrade(self), id.to_owned());
        let rooms = self.account.rooms.clone();
        glib::spawn_future_local(async move {
            let pictures = run(async move { rooms.get_emoji_reactions().await }).await;
            let Some(this) = weak.upgrade() else { return };
            let packs = this.packs.borrow().clone();
            let pictures = pictures.unwrap_or_default();
            this.tell_used();
            this.panel.open(packs, pictures, false, move |pick| {
                let Some(this) = weak.upgrade() else { return };
                this.panel.close();
                match pick {
                    Pick::Emoji(emoji) => this.react(&id, emoji),
                    // As other apps do it.
                    Pick::Picture(_, uri) | Pick::Sticker(uri) => this.react(&id, &uri),
                }
            });
        });
    }

    fn react(self: &Rc<Self>, id: &str, emoji: &str) {
        let (id, emoji) = (id.to_owned(), emoji.to_owned());
        self.call(|p| async move { p.react(&id, &emoji).await });
    }

    fn forward(self: &Rc<Self>, id: &str) {
        let Some(window) = self.window() else { return };
        let (weak, id) = (Rc::downgrade(self), id.to_owned());
        let title = gettext("Forward To");
        crate::dialogs::choose_room(&window, &self.account, &title, move |room| {
            let Some(this) = weak.upgrade() else { return };
            let (Some(proxy), Some(window)) = (this.proxy(), this.window()) else {
                return;
            };
            let (id, to) = (id.clone(), text(room, "id"));
            let done = fill(&gettext("Sent to {room}"), &[("room", &text(room, "name"))]);
            glib::spawn_future_local(async move {
                let sent = window.try_call(async move { proxy.forward(&id, &to).await });
                if sent.await.is_some() {
                    window.toast(&done);
                }
            });
        });
    }

    fn copy_image(self: &Rc<Self>, id: &str) {
        let (Some(window), Some(proxy)) = (self.window(), self.proxy()) else {
            return;
        };
        let id = id.to_owned();
        glib::spawn_future_local(async move {
            let fetched = window.try_call(async move { proxy.get_media(&id, false).await });
            let Some(fd) = fetched.await else { return };
            let Ok(bytes) = util::read(fd) else { return };
            if let Some(picture) = texture(bytes).await {
                window.window.clipboard().set_texture(&picture);
                window.toast(&gettext("Image copied"));
            }
        });
    }

    /// A message's text on its own, to copy some of it. A finger can select
    /// there, too.
    fn select_text(&self, body: &str) {
        const TALLEST: i32 = 480;
        let words = gtk::TextBuffer::new(None);
        words.set_text(body);
        let view = gtk::TextView::builder()
            .buffer(&words)
            .editable(false)
            .cursor_visible(false)
            .wrap_mode(gtk::WrapMode::WordChar)
            .top_margin(12)
            .bottom_margin(12)
            .left_margin(12)
            .right_margin(12)
            .css_classes(["select-text"])
            .build();
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .max_content_height(TALLEST)
            .child(&view)
            .build();
        // The view only knows how tall it is once its lines are laid out,
        // after it's asked: until then a short message would scroll.
        let s = scroller.downgrade();
        scroller.vadjustment().connect_upper_notify(move |place| {
            let tall = (place.upper().ceil() as i32).min(TALLEST);
            if let Some(s) = s.upgrade().filter(|s| s.min_content_height() != tall) {
                s.set_min_content_height(tall);
            }
        });
        let copy = gtk::Button::builder()
            .icon_name("edit-copy-symbolic")
            .tooltip_text(gettext("Copy Selected Text"))
            .build();
        let header = adw::HeaderBar::new();
        header.pack_start(&copy);
        let content = adw::ToolbarView::new();
        content.add_top_bar(&header);
        content.set_content(Some(&scroller));
        let dialog = adw::Dialog::builder()
            .title(gettext("Select Text"))
            .content_width(480)
            .child(&content)
            .build();
        let button = copy.downgrade();
        words.connect_has_selection_notify(move |words| {
            if let Some(button) = button.upgrade() {
                button.set_sensitive(words.has_selection());
            }
        });
        words.select_range(&words.start_iter(), &words.end_iter());
        let d = dialog.downgrade();
        copy.connect_clicked(move |button| {
            if let Some((from, to)) = words.selection_bounds() {
                button.clipboard().set_text(&words.text(&from, &to, false));
            }
            if let Some(d) = d.upgrade() {
                d.close();
            }
        });
        dialog.present(Some(&self.page));
        view.grab_focus();
    }

    /// What an edited message said before.
    fn show_versions(self: &Rc<Self>, id: &str) {
        let (Some(window), Some(proxy)) = (self.window(), self.proxy()) else {
            return;
        };
        let id = id.to_owned();
        let w = window.clone();
        w.opens("versions", async move {
            let found = window.try_call(async move { proxy.get_versions(&id).await });
            let Some(found) = found.await else { return };
            let page = adw::PreferencesPage::new();
            let group = adw::PreferencesGroup::new();
            let last = found.len().saturating_sub(1);
            for (n, (time, body)) in found.iter().enumerate().rev() {
                let when = crate::timefmt::message(i64::try_from(*time).unwrap_or(0));
                let title = match n {
                    0 => fill(&gettext("{when}, as first sent"), &[("when", &when)]),
                    n if n == last => fill(&gettext("{when}, as it is now"), &[("when", &when)]),
                    _ => when,
                };
                group.add(
                    &adw::ActionRow::builder()
                        .title(glib::markup_escape_text(&title))
                        .subtitle(glib::markup_escape_text(body))
                        .subtitle_selectable(true)
                        .css_classes(["property"])
                        .build(),
                );
            }
            page.add(&group);
            let dialog = adw::PreferencesDialog::builder()
                .title(gettext("Earlier Versions"))
                .build();
            dialog.add(&page);
            dialog.present(Some(&window.window));
        });
    }

    fn copy_link(self: &Rc<Self>, id: &str) {
        let (Some(window), Some(proxy)) = (self.window(), self.proxy()) else {
            return;
        };
        let id = id.to_owned();
        glib::spawn_future_local(async move {
            let link = window.try_call(async move { proxy.get_link(&id).await });
            if let Some(link) = link.await {
                window.window.clipboard().set_text(&link);
                window.toast(&gettext("Link copied"));
            }
        });
    }

    fn fetch_reported(self: &Rc<Self>) {
        let Some(proxy) = self.proxy() else { return };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let ids = run(async move { proxy.list_reported().await }).await;
            if let (Some(this), Ok(ids)) = (weak.upgrade(), ids) {
                this.mark_reported(ids);
            }
        });
    }

    fn mark_reported(self: &Rc<Self>, ids: Vec<String>) {
        self.reported.borrow_mut().extend(ids.iter().cloned());
        self.redraw(|m| ids.contains(&text(m, "id")));
    }

    fn report(self: &Rc<Self>, id: &str) {
        let Some(window) = self.window() else { return };
        let server = self.account.user_id.split_once(':').map_or("", |(_, s)| s);
        let ask = adw::AlertDialog::new(
            Some(&gettext("Report Message?")),
            Some(&fill(
                &gettext(
                    "The admins of {server}, your server, will be told about it. The room’s moderators won’t.",
                ),
                &[("server", server)],
            )),
        );
        let reason = adw::EntryRow::builder().title(gettext("Reason")).build();
        let group = adw::PreferencesGroup::new();
        group.add(&reason);
        ask.set_extra_child(Some(&group));
        ask.add_responses(&[
            ("cancel", &gettext("_Cancel")),
            ("report", &gettext("_Report")),
        ]);
        ask.set_response_appearance("report", adw::ResponseAppearance::Destructive);
        let (weak, id) = (Rc::downgrade(self), id.to_owned());
        ask.connect_response(Some("report"), move |_, _| {
            let Some(this) = weak.upgrade() else { return };
            let (Some(window), Some(proxy)) = (this.window(), this.proxy()) else {
                return;
            };
            let (id, reason) = (id.clone(), reason.text().to_string());
            glib::spawn_future_local(async move {
                let about = id.clone();
                let told = window.try_call(async move { proxy.report(&about, &reason).await });
                if told.await.is_some() {
                    this.mark_reported(vec![id]);
                    window.toast(&gettext("Reported"));
                }
            });
        });
        ask.present(Some(&window.window));
    }

    fn confirm_delete(self: &Rc<Self>, id: &str) {
        let Some(window) = self.window() else { return };
        let ask = adw::AlertDialog::new(
            Some(&gettext("Delete Message?")),
            Some(&gettext("It will be deleted for everyone in the room.")),
        );
        ask.add_responses(&[
            ("cancel", &gettext("_Cancel")),
            ("delete", &gettext("_Delete")),
        ]);
        ask.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
        let (weak, id) = (Rc::downgrade(self), id.to_owned());
        ask.connect_response(Some("delete"), move |_, _| {
            if let Some(this) = weak.upgrade() {
                let id = id.clone();
                this.call(|p| async move { p.delete(&id).await });
            }
        });
        ask.present(Some(&window.window));
    }

    pub fn confirm_leave(self: &Rc<Self>) {
        if let Some(window) = self.window() {
            crate::dialogs::leave_room(&window, &self.account, &self.room.borrow());
        }
    }

    /// Links to people and rooms open here. True if it was one.
    /// Takes a cover off, if that's what was clicked.
    fn uncover(self: &Rc<Self>, id: &str, uri: &str) -> bool {
        let Some(n) = uri.strip_prefix(markup_text::COVER_LINK) else {
            return false;
        };
        self.revealed.borrow_mut().insert(format!("{id}#{n}"));
        let at = position(&self.items.borrow(), id);
        // Not while the label is still handling the click.
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let (Some(this), Some(at)) = (weak.upgrade(), at) {
                this.draw(at);
            }
        });
        true
    }

    /// Asks before following a link that reads like one to another site.
    fn doubt_link(self: &Rc<Self>, markup: &str, uri: &str) -> bool {
        let (Some(shown), Some(window)) = (markup_text::disguised(markup, uri), self.window())
        else {
            return false;
        };
        let ask = adw::AlertDialog::new(
            Some(&gettext("Open This Link?")),
            Some(&fill(
                &gettext("It says {shown}, but goes to {address}"),
                &[("shown", &shown), ("address", uri)],
            )),
        );
        ask.add_responses(&[("cancel", &gettext("_Cancel")), ("open", &gettext("_Open"))]);
        ask.set_response_appearance("open", adw::ResponseAppearance::Destructive);
        ask.set_default_response(Some("cancel"));
        let (w, uri) = (window.clone(), uri.to_owned());
        ask.connect_response(Some("open"), move |_, _| {
            gtk::UriLauncher::new(&uri).launch(Some(&w.window), gio::Cancellable::NONE, |_| {});
        });
        ask.present(Some(&window.window));
        true
    }

    pub fn follow_link(self: &Rc<Self>, uri: &str) -> bool {
        let Some((target, message)) = util::matrix_link(uri) else {
            return false;
        };
        let Some(window) = self.window() else {
            return false;
        };
        // A room we're in: at the message, if it's a link to one.
        let room = crate::window::key(self.account.path.as_str(), &target);
        if window.knows(&room) {
            window.open_room_at(&room, message.as_deref());
            return true;
        }
        if target.starts_with(['#', '!']) {
            // The whole link: it can say which servers to ask.
            crate::dialogs::join_room(&window, uri);
            return true;
        }
        // People: who they are, or their ID to start a chat with.
        if target.starts_with('@') {
            let member = self.members.borrow().get(&target).cloned();
            if let Some(person) = member {
                people::info(self, &person);
                return true;
            }
            self.page.clipboard().set_text(&target);
            window.toast(&fill(&gettext("{user} copied"), &[("user", &target)]));
            return true;
        }
        false
    }

    // ----- Writing -----

    fn set_mode(self: &Rc<Self>, mode: Mode, about: &str) {
        let was_edit = matches!(*self.mode.borrow(), Mode::Edit(_));
        self.mode_label.set_label(about);
        self.mode_bar.set_reveal_child(!matches!(mode, Mode::New));
        self.mode.replace(mode);
        self.show_attached();
        if was_edit {
            self.composer.set_text("");
        }
        self.composer.grab_focus();
        self.keep_draft_soon();
    }

    /// Has the daemon keep what's written, in case the window closes.
    pub fn keep_draft(&self) {
        let written = self.composer.text();
        let reply = match &*self.mode.borrow() {
            Mode::Reply(id) => (id.clone(), self.mode_label.label().to_string()),
            _ => Default::default(),
        };
        let draft = if matches!(*self.mode.borrow(), Mode::Edit(_))
            || (written.trim().is_empty() && reply.0.is_empty())
        {
            Draft::default()
        } else {
            Draft {
                text: written,
                reply,
                mentions: self.mentions.borrow().clone(),
            }
        };
        if self.kept.replace(draft.clone()) == draft {
            return;
        }
        if let Some(window) = self.window.upgrade() {
            let mut drafts = window.drafts.borrow_mut();
            drafts.insert(self.key.clone(), draft.clone());
        }
        let (rooms, id) = (self.account.rooms.clone(), text(&self.room.borrow(), "id"));
        client::finally(async move {
            let reply = (draft.reply.0.as_str(), draft.reply.1.as_str());
            let _ = rooms
                .set_draft(&id, &draft.text, reply, &draft.mentions)
                .await;
        });
    }

    fn keep_draft_soon(self: &Rc<Self>) {
        if self.keep_soon.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(Duration::from_secs(1), move || {
            if let Some(this) = weak.upgrade() {
                this.keep_soon.set(false);
                this.keep_draft();
            }
        });
    }

    /// Changing a caption. It can go away altogether; a message is deleted
    /// instead.
    fn captioning(&self) -> bool {
        matches!(&*self.mode.borrow(), Mode::Edit(id) if {
            let items = self.items.borrow();
            position(&items, id).is_some_and(|i| items[i].dict.contains_key("filename"))
        })
    }

    /// Send only with something to send.
    fn may_send(&self) {
        let empty = self.composer.text().trim().is_empty();
        let editing = matches!(*self.mode.borrow(), Mode::Edit(_));
        let files = !editing && !self.files.is_empty();
        self.send
            .set_sensitive(!empty || files || self.captioning());
    }

    /// The lock in the message box: encrypted is the usual case, and quiet.
    fn show_lock(self: &Rc<Self>) {
        let encrypted = text(&self.room.borrow(), "encryption") == "encrypted";
        let (icon, title, class, means) = if encrypted {
            (
                "padlock-closed-symbolic",
                gettext("Encrypted"),
                "on",
                gettext("Only the people in this conversation can read its messages."),
            )
        } else {
            (
                "padlock-exclamation-symbolic",
                gettext("Not Encrypted"),
                "off",
                gettext("The servers this conversation goes through can read its messages."),
            )
        };
        self.lock.set_icon_name(icon);
        self.lock.set_tooltip_text(Some(&title));
        self.lock
            .set_css_classes(&["flat", "circular", "composer-button", "encryption", class]);
        while let Some(child) = self.lock_note.first_child() {
            self.lock_note.remove(&child);
        }
        let heading = gtk::Label::builder()
            .label(title)
            .xalign(0.0)
            .css_classes(["heading"])
            .build();
        let note = gtk::Label::builder()
            .label(means)
            .xalign(0.0)
            .wrap(true)
            .max_width_chars(28)
            .css_classes(["dim-label"])
            .build();
        self.lock_note.append(&heading);
        self.lock_note.append(&note);
        if !encrypted && self.may_encrypt.get() {
            let turn_on = gtk::Button::builder()
                .label(gettext("_Turn On Encryption…"))
                .use_underline(true)
                .halign(gtk::Align::Start)
                .margin_top(6)
                .build();
            let weak = Rc::downgrade(self);
            turn_on.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.lock.popdown();
                    details::confirm_encryption(&this, glib::WeakRef::new());
                }
            });
            self.lock_note.append(&turn_on);
        }
    }

    /// On a phone the message box grows less before it scrolls.
    pub fn set_narrow(&self, narrow: bool) {
        self.composer.set_narrow(narrow);
        match narrow {
            true => self.history.add_css_class("narrow"),
            false => self.history.remove_css_class("narrow"),
        }
    }

    fn send(self: &Rc<Self>) {
        let body = self.composer.text().trim().to_owned();
        let (Some(proxy), Some(window)) = (self.proxy(), self.window()) else {
            return;
        };
        let mode = self.mode.borrow().clone();
        let editing = matches!(mode, Mode::Edit(_));
        let with_files = !editing && !self.files.is_empty();
        if body.is_empty() && !self.captioning() && !with_files {
            return;
        }
        self.composer.set_text("");
        if self.panel.is_for_writing() {
            self.panel.close();
        }
        self.mode.replace(Mode::New);
        self.mode_bar.set_reveal_child(false);
        if !editing {
            self.follow_sent();
        }
        if with_files {
            let to = match mode {
                Mode::Reply(to) => to,
                _ => String::new(),
            };
            self.send_files(body, to);
            return;
        }
        // They come back after a change to an earlier message.
        self.show_attached();
        let mentions = self.mentions.take();
        let (weak, kept) = (Rc::downgrade(self), (body.clone(), mentions.clone()));
        glib::spawn_future_local(async move {
            let sent = window.try_call(async move {
                match mode {
                    Mode::New => proxy.send(&body, "", &mentions).await,
                    Mode::Reply(to) => proxy.send(&body, &to, &mentions).await,
                    Mode::Edit(id) => proxy.edit(&id, &body, &mentions).await,
                }
            });
            // Not lost if it couldn't even be queued.
            if sent.await.is_none()
                && let Some(this) = weak.upgrade()
                && this.composer.text().is_empty()
            {
                this.composer.set_text(&kept.0);
                this.mentions.replace(kept.1);
            }
        });
    }

    /// Writes someone's name, as a link to them that also lets them know.
    pub fn mention(&self, person: &Person) {
        let shown = format!("@{}", person.name.trim_start_matches('@'));
        self.composer.insert_word(&shown);
        self.mentions.borrow_mut().push((shown, person.id.clone()));
        self.composer.grab_focus();
    }

    /// The details dialog that's open, if any.
    pub fn set_details(&self, dialog: &adw::PreferencesDialog) {
        self.details.borrow().set(Some(dialog));
    }

    pub fn close_details(&self) {
        if let Some(dialog) = self.details.borrow().upgrade() {
            dialog.close();
        }
    }

    fn typed(self: &Rc<Self>, writing: bool) {
        if self.typing_sent.replace(writing) == writing {
            return;
        }
        if let Some(proxy) = self.proxy() {
            glib::spawn_future_local(async move {
                let _ = run(async move { proxy.set_typing(writing).await }).await;
            });
        }
        if writing {
            // Servers forget after a few seconds: the next key says it again.
            let weak = Rc::downgrade(self);
            glib::timeout_add_local_once(Duration::from_secs(4), move || {
                if let Some(this) = weak.upgrade() {
                    this.typing_sent.set(false);
                }
            });
        }
    }

    /// The newest messages here, by key.
    fn latest(&self) -> HashSet<String> {
        let items = self.items.borrow();
        let last = items.iter().rev().take(LATEST);
        last.map(|i| text(&i.dict, "key")).collect()
    }

    /// Messages came: those by people who were writing them take the place of
    /// the dots, in the same moment.
    fn take_places(self: &Rc<Self>, known: &HashSet<String>) {
        if self.typers.borrow().is_empty() {
            return;
        }
        let new: Vec<String> = {
            let items = self.items.borrow();
            let last = items.iter().rev().take(LATEST).map(|i| &i.dict);
            // Not older ones that were loaded meanwhile.
            last.filter(|m| text(m, "kind") == "message")
                .take_while(|m| !known.is_empty() && !known.contains(&text(m, "key")))
                .map(|m| text(m, "sender"))
                .collect()
        };
        let mut typers = self.typers.borrow_mut();
        let there = new.iter().filter(|id| typers.wrote(id)).count() > 0;
        let done = typers.is_empty();
        drop(typers);
        if there {
            if done {
                self.typing_row.give_way();
                self.typing_shown.take();
            }
            self.history.ease();
        }
        self.show_typing();
    }

    /// What's at the end is what was said last, not a thread or long ago.
    fn at_present(&self) -> bool {
        self.live.get() && self.thread.borrow().is_empty()
    }

    /// Someone is writing, and their dots after the last message can't be
    /// seen: the title has some.
    fn typing_above(&self) -> bool {
        !self.typers.borrow().is_empty() && !(self.at_present() && self.history.sees_foot())
    }

    /// Who is writing here now, by ID.
    pub fn typing(self: &Rc<Self>, who: Vec<String>) {
        self.typers.borrow_mut().tell(who, Instant::now());
        self.show_typing();
    }

    pub fn nobody_types(self: &Rc<Self>) {
        self.typers.borrow_mut().clear();
        self.show_typing();
    }

    fn show_typing(self: &Rc<Self>) {
        let next = self.typers.borrow_mut().expire(Instant::now());
        let weak = Rc::downgrade(self);
        self.typing_ends.set(next, move || {
            if let Some(this) = weak.upgrade() {
                this.show_typing();
            }
        });
        let people: Vec<Person> = match self.at_present() {
            true => self.typers.borrow().ids().map(|t| self.person(t)).collect(),
            false => Vec::new(),
        };
        // As their message would.
        let grouped = match people.as_slice() {
            [one] => self.items.borrow().last().is_some_and(|last| {
                let now = glib::real_time() / 1000;
                text(&last.dict, "kind") == "message"
                    && text(&last.dict, "sender") == one.id
                    && now - number(&last.dict, "time") < GROUP
            }),
            _ => false,
        };
        let shown = (people, grouped);
        if *self.typing_shown.borrow() != shown {
            let (people, grouped) = &shown;
            if people.is_empty() {
                self.typing_row.close();
            } else {
                let direct = flag(&self.room.borrow(), "direct");
                self.typing_row
                    .show(people, direct, *grouped, &self.account.proxy);
            }
            self.typing_shown.replace(shown);
        }
        self.title.show_typing(self.typing_above());
    }

    /// Takes a photo or records (video, or sound without a mode), then asks
    /// before sending it.
    fn capture(self: &Rc<Self>, mode: Option<capture::Mode>) {
        let Some(window) = self.window() else { return };
        let weak = Rc::downgrade(self);
        let send = move |file: capture::Outgoing| {
            if let Some(this) = weak.upgrade() {
                this.attach_file(file.path, true);
            }
        };
        match mode {
            Some(mode) => capture::camera(&window, mode, send),
            None => capture::voice(&window, send),
        }
    }

    /// Finds where the user is and sends it.
    fn send_location(self: &Rc<Self>) {
        let Some(window) = self.window() else { return };
        let weak = Rc::downgrade(self);
        location::share(&window, move |geo| {
            if let Some(this) = weak.upgrade() {
                this.follow_sent();
                this.call(|p| async move { p.send_location(&geo).await });
            }
        });
    }

    fn pick_file(self: &Rc<Self>) {
        let this = self.clone();
        glib::spawn_future_local(async move {
            let Some(window) = this.window() else { return };
            let dialog = gtk::FileDialog::builder()
                .title(gettext("Attach File"))
                .build();
            let chosen = dialog.open_multiple_future(Some(&window.window)).await;
            for file in chosen.iter().flat_map(|all| all.iter::<gio::File>()) {
                if let Some(path) = file.ok().and_then(|f| f.path()) {
                    this.attach_file(path, false);
                }
            }
        });
    }

    /// Offers to send what's in the clipboard. False if it's only text.
    fn paste(self: &Rc<Self>, clipboard: &gdk::Clipboard) -> bool {
        let formats = clipboard.formats();
        let files = formats.contains_type(gdk::FileList::static_type());
        // As they are, where decoding would lose something: the movement.
        let moving = ["image/gif", "image/webp", "image/apng"]
            .into_iter()
            .find(|m| formats.contain_mime_type(m));
        if !files && moving.is_none() && !formats.contains_type(gdk::Texture::static_type()) {
            return false;
        }
        let (weak, clipboard) = (Rc::downgrade(self), clipboard.clone());
        glib::spawn_future_local(async move {
            if files {
                let list = clipboard
                    .read_value_future(gdk::FileList::static_type(), glib::Priority::DEFAULT)
                    .await;
                let list = list.ok().and_then(|v| v.get::<gdk::FileList>().ok());
                let list = list.map(|l| l.files()).unwrap_or_default();
                if !list.is_empty() {
                    if let Some(this) = weak.upgrade() {
                        let paths = list.iter().filter_map(gio::File::path);
                        paths.for_each(|path| this.attach_file(path, false));
                    }
                    return;
                }
            }
            let (bytes, kind) = if let Some(mime) = moving {
                let read = clipboard.read_future(&[mime], glib::Priority::DEFAULT);
                let Ok((stream, _)) = read.await else { return };
                let out = gio::MemoryOutputStream::new_resizable();
                let flags = gio::OutputStreamSpliceFlags::CLOSE_SOURCE
                    | gio::OutputStreamSpliceFlags::CLOSE_TARGET;
                let copied = out.splice_future(&stream, flags, glib::Priority::DEFAULT);
                if copied.await.is_err() {
                    return;
                }
                (
                    out.steal_as_bytes(),
                    mime.trim_start_matches("image/").to_owned(),
                )
            } else {
                let Ok(Some(texture)) = clipboard.read_texture_future().await else {
                    return;
                };
                (texture.save_to_png_bytes(), "png".to_owned())
            };
            if let Some(this) = weak.upgrade() {
                this.send_made(&bytes, &kind);
            }
        });
        true
    }

    /// Offers to send a picture that isn't a file yet.
    fn send_made(self: &Rc<Self>, bytes: &[u8], kind: &str) {
        let stamp = glib::DateTime::now_local()
            .and_then(|now| now.format("%Y%m%d-%H%M%S"))
            .map(|s| s.to_string())
            .unwrap_or_default();
        let made = attach::new_folder().and_then(|dir| {
            let path = dir.join(format!("image-{stamp}.{kind}"));
            std::fs::write(&path, bytes).map(|()| path)
        });
        match made {
            Ok(path) => self.attach_file(path, true),
            Err(e) => {
                if let Some(window) = self.window() {
                    window.toast(&e.to_string());
                }
            }
        }
    }

    /// Has a file go with the next message.
    fn attach_file(self: &Rc<Self>, path: PathBuf, made: bool) {
        // Not to what's being changed, but to what comes next.
        if matches!(*self.mode.borrow(), Mode::Edit(_)) {
            self.set_mode(Mode::New, "");
        }
        self.files.add(path, made);
        // Not on a phone, where it would bring up the keyboard.
        if self.window().is_some_and(|w| !w.is_narrow()) {
            self.composer.grab_focus();
        }
    }

    /// The files changed, or how they're shown.
    fn show_attached(self: &Rc<Self>) {
        let editing = matches!(*self.mode.borrow(), Mode::Edit(_));
        let text = !self.composer.text().trim().is_empty();
        self.strip.show(&self.files, text, editing);
        self.composer
            .set_hint(&match self.files.is_empty() || editing {
                true => gettext("Message"),
                false => gettext("Add a caption…"),
            });
        self.may_send();
    }

    /// Sends the files, one after another, with a text for the first.
    fn send_files(self: &Rc<Self>, body: String, reply_to: String) {
        let (Some(proxy), Some(window)) = (self.proxy(), self.window()) else {
            return;
        };
        let (files, all) = (self.files.clone(), self.files.take());
        let mentions = self.mentions.take();
        let compress = window.compress.get();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            for (i, file) in all.iter().enumerate() {
                let (path, about) = files.ready(file, compress).await;
                let proxy = proxy.clone();
                let (text, to, people) = match i {
                    0 => (body.clone(), reply_to.clone(), mentions.clone()),
                    _ => Default::default(),
                };
                let sent = window.try_call(async move {
                    proxy.send_file(&path, &text, &to, &people, &about).await
                });
                if sent.await.is_some() {
                    files.sent(file);
                    continue;
                }
                // Not lost: these didn't go.
                files.put_back(&all[i..]);
                if i == 0
                    && let Some(this) = weak.upgrade()
                    && this.composer.text().is_empty()
                {
                    this.composer.set_text(&body);
                    this.mentions.replace(mentions);
                }
                return;
            }
        });
    }

    // ----- Reading and scrolling -----

    /// After scrolling, and whenever the messages change.
    fn scrolled(self: &Rc<Self>) {
        self.mark_read();
        self.load_older();
        self.load_newer();
        self.update_to_newest();
        self.show_typing();
    }

    /// After going somewhere, once that's laid out.
    fn scrolled_soon(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(Duration::from_millis(100), move || {
            if let Some(this) = weak.upgrade() {
                this.scrolled();
            }
        });
    }

    /// Tells the server how far the user has read, if they can see it: the
    /// last message on screen, a moment after scrolling stops.
    pub fn mark_read(self: &Rc<Self>) {
        let Some(window) = self.window() else { return };
        // A thread is only some of what there is to read.
        let part = !self.thread.borrow().is_empty();
        if part || !window.reading(&self.key) || self.proxy.borrow().is_none() {
            return;
        }
        let end = self.live.get() && self.history.near_end();
        let read = {
            let items = self.items.borrow();
            let last = match end {
                true => items.len().checked_sub(1),
                false => self.history.last_visible(),
            };
            let Some(last) = last.filter(|l| *l < items.len()) else {
                return;
            };
            let id = |i: usize| text(&items[i].dict, "id");
            let Some(last) = (0..=last).rev().find(|i| id(*i).starts_with('$')) else {
                return;
            };
            // Never backwards.
            if position(&items, &self.marked.borrow()).is_some_and(|m| m >= last) {
                None
            } else {
                Some(id(last))
            }
        };
        let room = self.room.borrow();
        let unread = number(&room, "messages") > 0 || flag(&room, "marked-unread");
        if let Some(read) = read {
            self.marked.replace(read.clone());
            self.caught_up.set(end);
            // At the end, simply everything, at once.
            let wait = if end { 0 } else { 600 };
            if self.to_mark.replace(read).is_empty() || end {
                let weak = Rc::downgrade(self);
                glib::timeout_add_local_once(Duration::from_millis(wait), move || {
                    if let Some(this) = weak.upgrade() {
                        let read = this.to_mark.take();
                        if !read.is_empty() {
                            this.tell_read(if end { String::new() } else { read });
                        }
                    }
                });
            }
        } else if end && unread {
            // The count can come after the message it's about.
            self.tell_read(String::new());
        }
    }

    fn tell_read(self: &Rc<Self>, up_to: String) {
        if let Some(proxy) = self.proxy() {
            glib::spawn_future_local(async move {
                let _ = run(async move { proxy.mark_read(&up_to).await }).await;
            });
        }
    }

    /// The button for going to the newest message, and how many there are to
    /// read until then.
    fn update_to_newest(&self) {
        let live = self.live.get();
        let away = !live || self.history.pages_below() > 0.5;
        self.to_newest.set_visible(away);
        if !away {
            self.to_newest_count.set_visible(false);
            return;
        }
        let count = if live {
            let items = self.items.borrow();
            let after = position(&items, &self.marked.borrow()).map_or(items.len(), |i| i + 1);
            items[after..]
                .iter()
                .filter(|i| text(&i.dict, "kind") == "message" && !flag(&i.dict, "own"))
                .count()
        } else {
            // Those further on aren't here to be counted.
            100
        };
        let label = match count {
            0 => String::new(),
            1..100 => count.to_string(),
            _ => "99+".to_owned(),
        };
        self.to_newest_count.set_label(&label);
        self.to_newest_count.set_visible(count > 0);
        place_count(&self.to_newest_count, &self.to_newest);
    }

    fn new_poll(self: &Rc<Self>) {
        let Some(window) = self.window() else { return };
        let weak = Rc::downgrade(self);
        poll::create(&window, move |question, answers, several, hidden| {
            let Some(this) = weak.upgrade() else { return };
            this.follow_sent();
            this.call(|p| async move {
                let answers: Vec<&str> = answers.iter().map(String::as_str).collect();
                p.send_poll(&question, &answers, several, hidden).await
            });
        });
    }

    /// To what's being sent, unless the user has scrolled back to read: they
    /// stay where they are.
    fn follow_sent(self: &Rc<Self>) {
        if self.live.get() && self.history.about_at_end() {
            self.go_to_newest();
        }
    }

    fn go_to_newest(self: &Rc<Self>) {
        if self.live.get() {
            self.history.scroll_to_end();
            self.scrolled_soon();
        } else {
            glib::spawn_future_local(Self::go(Rc::downgrade(self), Place::Newest));
        }
    }

    /// In a part of the conversation from long ago: loads what comes after,
    /// well before it's reached, until the newest.
    fn load_newer(self: &Rc<Self>) {
        if self.live.get() || self.loading_newer.get() || self.history.pages_below() > PAGES_AHEAD {
            return;
        }
        let Some(proxy) = self.proxy() else { return };
        // Everything on screen, and a little above, must stay.
        let keep = {
            let items = self.items.borrow();
            let first = self.history.first_near().min(items.len());
            items[first..]
                .iter()
                .map(|i| text(&i.dict, "id"))
                .find(|id| id.starts_with('$'))
                .unwrap_or_default()
        };
        self.loading_newer.set(true);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let done = run(async move { proxy.load_newer(&keep).await }).await;
            // The changes themselves come separately.
            glib::timeout_future(Duration::from_millis(50)).await;
            let Some(this) = weak.upgrade() else { return };
            this.loading_newer.set(false);
            match done {
                Ok(live) => {
                    if live {
                        this.live.set(true);
                        this.at_start.set(false);
                        this.history.set_partial(false);
                    }
                    this.scrolled();
                }
                // Offline, say. Scrolling tries again.
                Err(e) => glib::g_debug!("spoon", "no newer messages: {e}"),
            }
        });
    }

    /// Loads older messages well before they're reached, so that they're there,
    /// decrypted and laid out, by the time they are on screen.
    fn load_older(self: &Rc<Self>) {
        if self.at_start.get() || self.history.pages_above() > PAGES_AHEAD || self.loading.get() {
            return;
        }
        let Some(proxy) = self.proxy() else { return };
        self.loading.set(true);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let load = run(async move { proxy.load_more().await });
            // Only worth a mention when it's being waited for.
            let waiting = weak.clone();
            let show = glib::spawn_future_local(async move {
                loop {
                    glib::timeout_future(Duration::from_millis(400)).await;
                    let Some(this) = waiting.upgrade() else {
                        return;
                    };
                    this.top_spinner
                        .set_visible(this.history.pages_above() < 0.5);
                }
            });
            let done = load.await;
            show.abort();
            // The changes themselves come separately.
            glib::timeout_future(Duration::from_millis(50)).await;
            let Some(this) = weak.upgrade() else { return };
            this.top_spinner.set_visible(false);
            this.loading.set(false);
            match done {
                Ok(start) => {
                    this.at_start.set(start);
                    this.load_older();
                }
                // Offline, say. Scrolling tries again.
                Err(e) => glib::g_debug!("spoon", "no older messages: {e}"),
            }
        });
    }

    /// Shows a message, however far back it is.
    pub fn go_to(self: &Rc<Self>, id: &str) {
        if position(&self.items.borrow(), id).is_some() {
            self.show_message(id);
        } else if self.proxy.borrow().is_some() {
            let place = Place::Message(id.to_owned());
            glib::spawn_future_local(Self::go(Rc::downgrade(self), place));
        } else {
            self.go_first.replace(Some(id.to_owned()));
        }
    }

    /// Scrolls to a message that's here, and lights it up for a moment.
    fn show_message(self: &Rc<Self>, id: &str) {
        let items = self.items.borrow();
        let Some(row) = position(&items, id).map(|i| items[i].row.clone()) else {
            return;
        };
        self.history.scroll_to(&row);
        self.scrolled_soon();
        row.add_css_class("found");
        glib::timeout_add_local_once(Duration::from_millis(1500), move || {
            row.remove_css_class("found");
        });
    }
}

/// Where a message is in the list, by its ID.
/// What the message box's plus offers: a file, or something made now. Whether
/// there's a camera and a microphone, and if it's Markdown and Enter sends.
fn fill_attach_menu(
    menu: &gio::Menu,
    (camera, microphone, markdown, sends): (bool, bool, bool, bool),
) {
    menu.remove_all();
    let all = [
        (true, gettext("Choose _File…"), "attach.file"),
        (true, gettext("_Emoji and Stickers…"), "attach.emoji"),
        (markdown, gettext("Add _Link…"), "attach.link"),
        (markdown, gettext("Fo_rmatting"), ""),
        // For keyboards on the screen, which have no Shift+Enter.
        (sends, gettext("_New Line"), "attach.new-line"),
        (camera, gettext("Take _Photo…"), "attach.photo"),
        (camera, gettext("Record _Video…"), "attach.video"),
        (microphone, gettext("Record _Audio…"), "attach.audio"),
        (true, gettext("Send _Location…"), "attach.location"),
        (true, gettext("Create _Poll…"), "attach.poll"),
    ];
    for (there, label, action) in all {
        if there && action.is_empty() {
            let kinds = gio::Menu::new();
            for (action, label, _) in format::all() {
                kinds.append(Some(&label), Some(&format!("attach.{action}")));
            }
            menu.append_submenu(Some(&label), &kinds);
        } else if there {
            menu.append(Some(&label), Some(action));
        }
    }
}

/// The emoji in a message that are pictures, as they were written.
fn pictures_in(message: &Dict) -> Mentions {
    let (_, all) = crate::text::emoji(&text(message, "markup"));
    let all = all.into_iter();
    all.map(|(uri, name)| (format!(":{}:", name.trim_matches(':')), uri))
        .collect()
}

/// The IDs of a room's pinned messages.
fn pinned(room: &Dict) -> Vec<String> {
    let ids = room.get("pinned").and_then(|v| v.try_clone().ok());
    ids.and_then(|v| v.try_into().ok()).unwrap_or_default()
}

fn position(items: &[Item], id: &str) -> Option<usize> {
    if id.is_empty() {
        return None;
    }
    items.iter().rposition(|i| text(&i.dict, "id") == id)
}

/// Whether a message goes on from the one before it.
/// Whether something is of the kind that can be shown together with others:
/// who came, went or has another name now.
fn foldable(dict: &Dict) -> bool {
    text(dict, "kind") == "event"
        && (!text(dict, "change").is_empty() || text(dict, "body").is_empty())
}

/// One line for all of these, if there are enough.
fn folded(run: &[&Dict]) -> Option<String> {
    let count = |change: &str| {
        let n = run.iter().filter(|d| text(d, "change") == change).count();
        u32::try_from(n).unwrap_or(u32::MAX)
    };
    let mut parts = Vec::new();
    let mut total = 0;
    let mut add = |n: u32, one: &str, more: &str| {
        total += n;
        if n > 0 {
            parts.push(fill(&ngettext(one, more, n), &[("count", &n.to_string())]));
        }
    };
    add(
        count("joined"),
        "{count} person joined",
        "{count} people joined",
    );
    add(count("left"), "{count} person left", "{count} people left");
    add(
        count("invited"),
        "{count} person invited",
        "{count} people invited",
    );
    add(
        count("declined"),
        "{count} invitation declined",
        "{count} invitations declined",
    );
    add(
        count("renamed"),
        "{count} person changed their name",
        "{count} people changed their names",
    );
    (total >= 3).then(|| parts.join(" · "))
}

fn grouped(items: &[Item], index: usize) -> bool {
    let Some(before) = index.checked_sub(1).map(|i| &items[i].dict) else {
        return false;
    };
    let dict = &items[index].dict;
    text(dict, "kind") == "message"
        && text(before, "kind") == "message"
        && text(before, "sender") == text(dict, "sender")
        && number(dict, "time") - number(before, "time") < GROUP
}

/// Who else has read up to a message, and when.
fn readers(m: &Dict) -> Vec<(String, u64)> {
    m.get("readers")
        .and_then(|v| v.try_clone().ok()?.try_into().ok())
        .unwrap_or_default()
}

fn new_line() -> gtk::Box {
    let line = gtk::Box::builder()
        .spacing(8)
        .css_classes(["new-line"])
        .build();
    let rule = || {
        gtk::Separator::builder()
            .hexpand(true)
            .valign(gtk::Align::Center)
            .build()
    };
    line.append(&rule());
    line.append(&gtk::Label::new(Some(&gettext("New"))));
    line.append(&rule());
    line
}

/// Labels know links, but Pango alone doesn't: what's left for it to check.
fn without_links(markup: &str) -> String {
    let mut out = String::new();
    let mut rest = markup;
    while let Some(start) = rest.find("<a href=") {
        out.push_str(&rest[..start]);
        // Quotes and angle brackets in the address are escaped.
        rest = rest[start..].split_once('>').map_or("", |(_, after)| after);
    }
    out.push_str(rest);
    out.replace("</a>", "")
}

/// Up to three emoji and nothing else.
fn few_emoji(body: &str) -> bool {
    let body = body.trim();
    let bases = body
        .chars()
        .filter(|c| !matches!(*c as u32, 0xFE0F | 0x200D | 0x1F3FB..=0x1F3FF))
        .collect::<Vec<_>>();
    !bases.is_empty()
        && bases.len() <= 3
        && bases
            .iter()
            .all(|c| matches!(*c as u32, 0x2600..=0x27BF | 0x1F300..=0x1FAFF | 0x2B00..=0x2BFF))
}

fn day(ms: i64) -> String {
    let Ok(when) = glib::DateTime::from_unix_local(ms / 1000) else {
        return String::new();
    };
    let Ok(now) = glib::DateTime::now_local() else {
        return String::new();
    };
    let midnight = |t: &glib::DateTime| {
        glib::DateTime::from_local(t.year(), t.month(), t.day_of_month(), 0, 0, 0.0).ok()
    };
    let days = match (midnight(&now), midnight(&when)) {
        // Rounded: a day can be 23 or 25 hours long.
        (Some(a), Some(b)) => (a.difference(&b).as_hours() + 12) / 24,
        _ => return String::new(),
    };
    let format = match days {
        0 => return gettext("Today"),
        1 => return gettext("Yesterday"),
        _ if when.year() == now.year() => gettext("%A, %B %-e"),
        _ => gettext("%B %-e, %Y"),
    };
    when.format(&format)
        .map(|s| s.to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{few_emoji, without_links};

    #[test]
    fn links_are_left_out_of_the_check() {
        assert_eq!(
            without_links("a <a href=\"https://b.org/?x&amp;y\">b</a> <b>c</b>"),
            "a b <b>c</b>"
        );
    }

    #[test]
    fn emoji_on_their_own() {
        assert!(few_emoji("👍"));
        assert!(few_emoji("❤️👍🏽"));
        assert!(!few_emoji("👍 ok"));
        assert!(!few_emoji("👍👍👍👍"));
        assert!(!few_emoji("12"));
        assert!(!few_emoji(""));
    }
}
