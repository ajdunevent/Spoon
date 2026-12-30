//! The main window: the room list beside the open conversation.
//!
//! On narrow screens the split view collapses into one page at a time, so the
//! same window works on a phone.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use adw::prelude::*;
use adw::{gdk, gio, glib, gtk};
use futures_util::StreamExt;
use spoon_dbus::{
    AccountProxy, DAEMON_BUS_NAME, DaemonProxy, Dict, EncryptionProxy, RoomsProxy, state,
    verification,
};
use zbus::zvariant::OwnedObjectPath;

use crate::attach::Files;
use crate::chat::{Chat, Draft};
use crate::client::{self, run};
use crate::composer::typing_dots;
use crate::find::Everywhere;
use crate::i18n::{fill, gettext, ngettext};
use crate::marks::Marked;
use crate::typing::{Later, Typers};
use crate::util::{
    self, HIDE_INVITE_PICTURES, flag, load_avatar, number, room_picture, spinner, text,
};
use crate::viewer::Shown;
use crate::{call, details, dialogs, explore, verify};

/// How long a connection problem lasts before the banner shows it.
const BANNER_DELAY: Duration = Duration::from_secs(4);

/// Names a room in one of the accounts.
pub fn key(account: &str, room: &str) -> String {
    format!("{account} {room}")
}

/// What the window knows about an account.
pub struct Account {
    pub path: OwnedObjectPath,
    pub user_id: String,
    pub proxy: AccountProxy<'static>,
    pub rooms: RoomsProxy<'static>,
    pub encryption: EncryptionProxy<'static>,
    pub state: RefCell<String>,
    pub error: RefCell<String>,
    pub verified: Cell<bool>,
    pub recovery: RefCell<String>,
    /// What marks its chats, and whether the list has them.
    pub color: RefCell<String>,
    pub icon: RefCell<String>,
    pub listed: Cell<bool>,
    /// Called when emoji or stickers change, while a page shows them.
    pub emoji_shown: RefCell<Option<Box<dyn Fn()>>>,
    /// The most used first, and whether those that are pictures are offered to
    /// react with.
    pub used_emoji: RefCell<Vec<String>>,
    pub used_stickers: RefCell<Vec<String>>,
    pub picture_reactions: Cell<bool>,
    pub verified_only: Cell<bool>,
}

/// One row in the list: picture, name, when, the newest message and the
/// unread count or dot.
/// Which chats the list has, besides those in a space.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Kind {
    #[default]
    All,
    Unread,
    Favorites,
    People,
    Rooms,
}

impl Kind {
    const ALL: [Self; 5] = [
        Self::All,
        Self::Unread,
        Self::Favorites,
        Self::People,
        Self::Rooms,
    ];

    fn id(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Unread => "unread",
            Self::Favorites => "favorites",
            Self::People => "people",
            Self::Rooms => "rooms",
        }
    }

    fn name(self) -> String {
        match self {
            Self::All => gettext("All Chats"),
            Self::Unread => gettext("Unread"),
            Self::Favorites => gettext("Favorites"),
            Self::People => gettext("People"),
            Self::Rooms => gettext("Rooms"),
        }
    }

    fn has(self, room: &Dict) -> bool {
        match self {
            Self::All => true,
            Self::Unread => is_unread(room),
            Self::Favorites => flag(room, "favourite"),
            Self::People => flag(room, "direct"),
            Self::Rooms => !flag(room, "direct"),
        }
    }
}

/// How many messages there are for the user in particular.
fn count(room: &Dict) -> i64 {
    match flag(room, "direct") {
        true => number(room, "unread"),
        false => number(room, "mentions"),
    }
}

fn is_unread(room: &Dict) -> bool {
    text(room, "membership") == "invited"
        || count(room) > 0
        || number(room, "messages") > 0
        || flag(room, "marked-unread")
}

struct Entry {
    key: String,
    account: Rc<Account>,
    room: Dict,
    row: gtk::ListBoxRow,
    name: gtk::Label,
    time: gtk::Label,
    preview: gtk::Label,
    /// The newest message, or dots while someone writes.
    bottom: gtk::Stack,
    typers: Typers,
    typing_ends: Later,
    mute: gtk::Image,
    pin: gtk::Image,
    call: gtk::Image,
    badge: gtk::Label,
    avatar: adw::Avatar,
    mark: Marked,
}

/// A section of a menu, which only changes where it has to: the menu may be
/// open.
#[derive(Default)]
struct MenuPart {
    menu: gio::Menu,
    now: RefCell<Vec<MenuItem>>,
}

#[derive(PartialEq)]
struct MenuItem {
    name: String,
    action: String,
    target: Option<String>,
}

impl MenuPart {
    fn fill(&self, items: Vec<MenuItem>) {
        if *self.now.borrow() == items {
            return;
        }
        self.menu.remove_all();
        for item in &items {
            let target = item.target.as_ref().map(|t| t.to_variant());
            let entry = gio::MenuItem::new(Some(&item.name), None);
            entry.set_action_and_target_value(Some(&item.action), target.as_ref());
            self.menu.append_item(&entry);
        }
        self.now.replace(items);
    }
}

pub struct Window {
    pub window: adw::ApplicationWindow,
    split: adw::NavigationSplitView,
    list: gtk::ListBox,
    search: gtk::SearchEntry,
    sidebar_stack: gtk::Stack,
    /// Connection problems.
    banner: adw::Banner,
    /// This device isn't verified.
    verify_banner: adw::Banner,
    banner_waiting: Cell<bool>,
    /// What fills the window: the chats, and at times something over them.
    pub pages: adw::NavigationView,
    /// What's being loaded to be shown.
    opening: RefCell<Option<(String, glib::JoinHandle<()>)>>,
    doing: RefCell<HashSet<&'static str>>,
    /// Pictures and videos have a window of their own.
    pub viewer: RefCell<Option<Rc<Shown>>>,
    toasts: adw::ToastOverlay,
    entries: RefCell<HashMap<String, Entry>>,
    pub accounts: RefCell<Vec<Rc<Account>>>,
    open: RefCell<Option<(String, Rc<Chat>)>>,
    /// A room to open as soon as it's in the list.
    awaited: RefCell<Option<String>>,
    /// What was last being written, by room. Newer than what the daemon's
    /// list says.
    pub drafts: RefCell<HashMap<String, Draft>>,
    /// The files to go with it, by room.
    files: RefCell<HashMap<String, Rc<Files>>>,
    /// Make large photos smaller before they're sent.
    pub compress: Cell<bool>,
    /// What the daemon was last told the user is reading.
    viewing: RefCell<String>,
    /// Others' pictures wait for a click.
    pub hide_images: Cell<bool>,
    /// The same, but only in rooms that anyone can join.
    pub hide_images_in_public: Cell<bool>,
    /// `never`, `unencrypted` or `always`.
    pub link_previews: RefCell<String>,
    /// What's written is Markdown.
    pub markdown: Cell<bool>,
    /// Enter starts a new line rather than sending.
    pub enter_new_line: Cell<bool>,
    /// Joined spaces, by `key`.
    spaces: RefCell<HashMap<String, (Rc<Account>, Dict)>>,
    /// The one whose chats show, or "" for all.
    space: RefCell<String>,
    /// What's in that one, by `key`.
    space_members: RefCell<HashSet<String>>,
    /// The parts of the title's menu that change: the spaces, and what can be
    /// done with one.
    menu: [MenuPart; 2],
    /// The accounts there. A menu's own check boxes would close it.
    account_menu: gio::Menu,
    account_box: gtk::Box,
    account_checks: RefCell<Vec<(OwnedObjectPath, gtk::CheckButton)>>,
    /// Chats have a badge for their account, not a ring.
    pub badges: Cell<bool>,
    space_menu: gtk::MenuButton,
    /// The open dialog about one.
    pub inside: RefCell<Weak<explore::Inside>>,
    space_label: gtk::Label,
    kind: Cell<Kind>,
    /// Shown when the list has none.
    nothing: adw::StatusPage,
    loaded: Cell<bool>,
    placeholder: adw::NavigationPage,
    /// The call the user is in.
    pub call: RefCell<Option<Rc<call::Call>>>,
    bars: call::Bars,
    /// A room whose call to answer as soon as it's in the list.
    to_answer: RefCell<Option<(String, bool)>>,
}

/// What changed about an account.
fn load_used_emoji(account: &Rc<Account>) {
    let account = account.clone();
    glib::spawn_future_local(async move {
        let rooms = account.rooms.clone();
        let got = async move {
            zbus::Result::Ok((
                rooms.list_used_emoji().await?,
                rooms.list_used_stickers().await?,
                rooms.get_emoji_reactions().await?,
            ))
        };
        if let Ok((emoji, stickers, pictures)) = run(got).await {
            account.used_emoji.replace(emoji);
            account.used_stickers.replace(stickers);
            account.picture_reactions.set(pictures);
        }
    });
}

enum Event {
    State(String),
    Error(String),
    Verified(bool),
    Recovery(String),
    Verification(String),
    Rooms(Vec<Dict>, Vec<String>),
    Typing(String, Vec<String>),
    Emoji,
    UsedEmoji,
}

/// About as long as a page takes to slide in.
const SLIDES: Duration = Duration::from_millis(300);

impl Window {
    pub fn new(app: &adw::Application) -> Rc<Self> {
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::Single)
            .css_classes(["navigation-sidebar", "conversation-list"])
            .build();

        let welcome = adw::StatusPage::builder()
            .icon_name(spoon_dbus::APP_ID)
            .title(gettext("Welcome to Spoon"))
            .description(gettext("Sign in to Matrix to start chatting."))
            .child(
                &gtk::Button::builder()
                    .label(gettext("Sign In"))
                    .halign(gtk::Align::Center)
                    .css_classes(["pill", "suggested-action"])
                    .action_name("app.add-account")
                    .build(),
            )
            .build();
        let empty = adw::StatusPage::builder()
            .icon_name("chat-message-new-symbolic")
            .title(gettext("No Chats Yet"))
            .description(gettext("Start one with the + button."))
            .build();
        let loading = spinner();
        loading.set_halign(gtk::Align::Center);
        loading.set_valign(gtk::Align::Center);
        loading.set_size_request(32, 32);
        let nothing = adw::StatusPage::builder()
            .icon_name("system-search-symbolic")
            .title(gettext("No Chats Found"))
            .css_classes(["compact"])
            .build();
        list.set_placeholder(Some(&nothing));

        let sidebar_stack = gtk::Stack::new();
        sidebar_stack.add_named(&loading, Some("loading"));
        let updating = adw::StatusPage::builder()
            .title(gettext("Finishing an Update"))
            .description(gettext("Waiting for what’s still being sent"))
            .child(&spinner())
            .build();
        sidebar_stack.add_named(&updating, Some("updating"));
        sidebar_stack.add_named(&welcome, Some("welcome"));
        sidebar_stack.add_named(&empty, Some("empty"));
        let in_messages = gtk::Button::builder()
            .child(
                &adw::ButtonContent::builder()
                    .icon_name("system-search-symbolic")
                    .label(gettext("Search in _Messages"))
                    .use_underline(true)
                    .build(),
            )
            .halign(gtk::Align::Center)
            .margin_top(6)
            .margin_bottom(6)
            .visible(false)
            .css_classes(["flat"])
            .build();
        let column = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        column.append(&in_messages);
        column.append(
            &gtk::ScrolledWindow::builder()
                .hscrollbar_policy(gtk::PolicyType::Never)
                .child(&list)
                .vexpand(true)
                .build(),
        );
        sidebar_stack.add_named(&column, Some("list"));

        let menu = gio::Menu::new();
        let section = gio::Menu::new();
        section.append(Some(&gettext("_Preferences")), Some("app.preferences"));
        section.append(Some(&gettext("_Keyboard Shortcuts")), Some("app.shortcuts"));
        section.append(Some(&gettext("_About Spoon")), Some("app.about"));
        menu.append_section(None, &section);
        let section = gio::Menu::new();
        section.append(Some(&gettext("_Quit")), Some("app.quit-fully"));
        menu.append_section(None, &section);
        let new = gio::Menu::new();
        new.append(Some(&gettext("_New Chat…")), Some("app.new-chat"));
        new.append(Some(&gettext("New _Room…")), Some("app.new-room"));
        new.append(Some(&gettext("New _Space…")), Some("app.new-space"));
        new.append(Some(&gettext("_Join Room…")), Some("app.join-room"));
        let header = adw::HeaderBar::new();
        // The title chooses what's in the list: a kind of chats, or a space.
        let space_label = gtk::Label::builder()
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .width_chars(3)
            .max_width_chars(24)
            .css_classes(["title"])
            .build();
        let inside = gtk::Box::builder().spacing(4).build();
        inside.append(&space_label);
        inside.append(&gtk::Image::from_icon_name("pan-down-symbolic"));
        let space_menu = gtk::MenuButton::builder()
            .child(&inside)
            .tooltip_text(gettext("Choose Chats"))
            .css_classes(["flat"])
            .build();
        header.set_title_widget(Some(&space_menu));
        // Over the list, as in Barkeep and Salutations.
        let add = gtk::MenuButton::builder()
            .icon_name("list-add-symbolic")
            .direction(gtk::ArrowType::Up)
            .tooltip_text(gettext("New"))
            .menu_model(&new)
            .halign(gtk::Align::End)
            .valign(gtk::Align::End)
            .margin_end(18)
            .margin_bottom(18)
            .visible(false)
            .css_classes(["circular", "suggested-action", "add-float"])
            .build();
        // Beside a chat there's no need for that.
        let add_above = gtk::MenuButton::builder()
            .icon_name("list-add-symbolic")
            .tooltip_text(gettext("New"))
            .menu_model(&new)
            .build();
        header.pack_start(&add_above);
        header.pack_end(
            &gtk::MenuButton::builder()
                .icon_name("open-menu-symbolic")
                .tooltip_text(gettext("Main Menu"))
                .menu_model(&menu)
                .primary(true)
                .build(),
        );
        let search_button = gtk::ToggleButton::builder()
            .icon_name("system-search-symbolic")
            .tooltip_text(gettext("Search Chats"))
            .build();
        header.pack_end(&search_button);
        let search = gtk::SearchEntry::builder()
            .placeholder_text(gettext("Search chats"))
            .hexpand(true)
            .build();
        let search_bar = gtk::SearchBar::builder().child(&search).build();
        search_bar.connect_entry(&search);
        search_button
            .bind_property("active", &search_bar, "search-mode-enabled")
            .bidirectional()
            .build();
        let banner = adw::Banner::new("");
        let verify_banner = adw::Banner::builder()
            .title(gettext("This device isn’t verified"))
            .button_label(gettext("_Verify"))
            .build();

        let sidebar = adw::ToolbarView::new();
        sidebar.add_top_bar(&header);
        sidebar.add_top_bar(&search_bar);
        // Not as top bars: one that wraps would cover the first chat.
        let column = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        let bars = call::Bars::new();
        column.append(&bars.widget);
        column.append(&banner);
        column.append(&verify_banner);
        let under = gtk::Overlay::builder()
            .child(&sidebar_stack)
            .vexpand(true)
            .build();
        under.add_overlay(&add);
        let place_add = {
            let (stack, under) = (sidebar_stack.clone(), under.clone());
            move |alone: bool| {
                // Where there are chats, or could be.
                let page = stack.visible_child_name();
                let float = alone && matches!(page.as_deref(), Some("list" | "empty"));
                add.set_visible(float);
                add_above.set_visible(!alone);
                match float {
                    true => under.add_css_class("with-float"),
                    false => under.remove_css_class("with-float"),
                }
            }
        };
        column.append(&under);
        sidebar.set_content(Some(&column));

        let placeholder = adw::ToolbarView::builder()
            .top_bar_style(adw::ToolbarStyle::Raised)
            .build();
        placeholder.add_top_bar(&adw::HeaderBar::builder().show_title(false).build());
        placeholder.set_content(Some(
            &adw::StatusPage::builder()
                .icon_name("chat-message-new-symbolic")
                .title(gettext("No Chat Selected"))
                .build(),
        ));
        let placeholder = adw::NavigationPage::new(&placeholder, &gettext("Chat"));
        let split = adw::NavigationSplitView::builder()
            .sidebar(&adw::NavigationPage::new(&sidebar, "Spoon"))
            .content(&placeholder)
            .min_sidebar_width(280.0)
            .max_sidebar_width(420.0)
            .sidebar_width_fraction(0.32)
            .build();
        let place_add = Rc::new(place_add);
        place_add(split.is_collapsed());
        let place = place_add.clone();
        split.connect_collapsed_notify(move |split| place(split.is_collapsed()));
        let s = split.downgrade();
        sidebar_stack.connect_visible_child_name_notify(move |_| {
            if let Some(split) = s.upgrade() {
                place_add(split.is_collapsed());
            }
        });
        let toasts = adw::ToastOverlay::new();
        let pages = adw::NavigationView::new();
        pages.add(&adw::NavigationPage::new(&split, "Spoon"));
        toasts.set_child(Some(&pages));
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Spoon")
            .default_width(900)
            .default_height(640)
            .width_request(360)
            .height_request(294)
            .content(&toasts)
            .build();
        let breakpoint = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
            adw::BreakpointConditionLengthType::MaxWidth,
            600.0,
            adw::LengthUnit::Sp,
        ));
        breakpoint.add_setter(&split, "collapsed", Some(&true.to_value()));
        window.add_breakpoint(breakpoint);
        let find = gio::SimpleAction::new("search", None);
        find.connect_activate(move |_, _| search_button.set_active(true));
        window.add_action(&find);

        let this = Rc::new(Self {
            window,
            split,
            list,
            search,
            sidebar_stack,
            banner,
            verify_banner,
            banner_waiting: Cell::new(false),
            pages,
            toasts,
            opening: RefCell::default(),
            doing: RefCell::default(),
            viewer: RefCell::default(),
            entries: RefCell::default(),
            accounts: RefCell::default(),
            open: RefCell::default(),
            awaited: RefCell::default(),
            drafts: RefCell::default(),
            files: RefCell::default(),
            compress: Cell::new(true),
            viewing: RefCell::default(),
            hide_images: Cell::new(false),
            hide_images_in_public: Cell::new(false),
            link_previews: RefCell::default(),
            markdown: Cell::new(true),
            enter_new_line: Cell::new(false),
            loaded: Cell::new(false),
            placeholder,
            spaces: RefCell::default(),
            space: RefCell::default(),
            space_members: RefCell::default(),
            menu: Default::default(),
            account_menu: gio::Menu::new(),
            account_box: gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .css_classes(["menu-checks"])
                .build(),
            account_checks: RefCell::default(),
            badges: Cell::default(),
            space_menu,
            inside: RefCell::default(),
            space_label,
            kind: Cell::default(),
            nothing,
            call: RefCell::default(),
            bars,
            to_answer: RefCell::default(),
        });

        let choose = gio::SimpleAction::new_stateful(
            "space",
            Some(glib::VariantTy::STRING),
            &"".to_variant(),
        );
        let weak = Rc::downgrade(&this);
        choose.connect_activate(move |_, key| {
            let key = key.and_then(|k| k.get::<String>()).unwrap_or_default();
            if let Some(this) = weak.upgrade() {
                this.space_menu.popdown();
                this.choose_space(&key);
            }
        });
        this.window.add_action(&choose);
        let kind = gio::SimpleAction::new_stateful(
            "kind",
            Some(glib::VariantTy::STRING),
            &Kind::default().id().to_variant(),
        );
        let weak = Rc::downgrade(&this);
        kind.connect_activate(move |action, id| {
            let id = id.and_then(|i| i.get::<String>()).unwrap_or_default();
            let kind = Kind::ALL.into_iter().find(|k| k.id() == id);
            if let (Some(this), Some(kind)) = (weak.upgrade(), kind) {
                action.set_state(&id.to_variant());
                this.kind.set(kind);
                this.space_menu.popdown();
                this.show_spaces();
            }
        });
        this.window.add_action(&kind);
        let menu = gio::Menu::new();
        let kinds = gio::Menu::new();
        for kind in Kind::ALL {
            let item = gio::MenuItem::new(Some(&kind.name()), None);
            item.set_action_and_target_value(Some("win.kind"), Some(&kind.id().to_variant()));
            kinds.append_item(&item);
        }
        menu.append_section(None, &kinds);
        let [spaces, more] = &this.menu;
        menu.append_section(Some(&gettext("Accounts")), &this.account_menu);
        menu.append_section(Some(&gettext("Spaces")), &spaces.menu);
        menu.append_section(None, &more.menu);
        this.space_menu.set_menu_model(Some(&menu));
        this.show_spaces();
        let weak = Rc::downgrade(&this);
        this.split.connect_show_content_notify(move |_| {
            if let Some(this) = weak.upgrade() {
                // Back from a chat that was unread before, or where something
                // is still being written.
                this.refilter();
                if let Some((key, chat)) = &*this.open.borrow() {
                    chat.keep_draft();
                    if let Some(entry) = this.entries.borrow().get(key) {
                        entry.show(this.is_shown(key));
                    }
                }
            }
        });
        for name in ["space-rooms", "space-details", "leave-space"] {
            let action = gio::SimpleAction::new(name, None);
            let weak = Rc::downgrade(&this);
            action.connect_activate(move |_, _| {
                let Some(this) = weak.upgrade() else { return };
                let found = {
                    let spaces = this.spaces.borrow();
                    let space = spaces.get(&*this.space.borrow());
                    space.map(|(account, room)| (account.clone(), room.clone_dict()))
                };
                match found {
                    Some((account, room)) if name == "space-rooms" => {
                        explore::space_rooms(&this, &account, &room);
                    }
                    Some((account, room)) if name == "space-details" => {
                        details::of_space(&this, &account, room);
                    }
                    Some((account, room)) => dialogs::leave_room(&this, &account, &room),
                    None => {}
                }
            });
            this.window.add_action(&action);
        }

        for name in [
            "show-call",
            "hang-up",
            "answer-call",
            "answer-unseen",
            "decline-call",
        ] {
            let action = gio::SimpleAction::new(name, None);
            let weak = Rc::downgrade(&this);
            action.connect_activate(move |_, _| {
                let Some(this) = weak.upgrade() else { return };
                let call = this.call.borrow().clone();
                let rings = this.bars.rings.borrow().clone();
                match (name, call) {
                    ("show-call", Some(call)) => call.show(),
                    ("hang-up", Some(call)) => call.hang_up(),
                    ("answer-call", _) => this.answer(&rings, false),
                    ("answer-unseen", _) => this.answer(&rings, true),
                    ("decline-call", _) => this.decline(&rings),
                    _ => {}
                }
            });
            this.window.add_action(&action);
        }

        let find = gio::SimpleAction::new("find", None);
        let weak = Rc::downgrade(&this);
        find.connect_activate(move |_, _| {
            if let Some(this) = weak.upgrade()
                && let Some((_, chat)) = &*this.open.borrow()
            {
                chat.search();
            }
        });
        this.window.add_action(&find);

        for (name, step, unread) in [
            ("previous-room", -1, false),
            ("next-room", 1, false),
            ("previous-unread", -1, true),
            ("next-unread", 1, true),
        ] {
            let action = gio::SimpleAction::new(name, None);
            let weak = Rc::downgrade(&this);
            action.connect_activate(move |_, _| {
                if let Some(this) = weak.upgrade() {
                    this.step(step, unread);
                }
            });
            this.window.add_action(&action);
        }

        let weak = Rc::downgrade(&this);
        adw::StyleManager::default().connect_dark_notify(move |_| {
            if let Some(this) = weak.upgrade()
                && let Some((_, chat)) = &*this.open.borrow()
            {
                chat.redraw_code();
            }
        });

        // The list asks the window how rows compare and which ones show.
        let weak = Rc::downgrade(&this);
        this.list.set_sort_func(move |a, b| {
            let Some(this) = weak.upgrade() else {
                return gtk::Ordering::Equal;
            };
            let entries = this.entries.borrow();
            let rank = |row: &gtk::ListBoxRow| {
                entries.get(row.widget_name().as_str()).map(|e| {
                    (
                        text(&e.room, "membership") == "invited",
                        flag(&e.room, "favourite"),
                        !flag(&e.room, "low-priority"),
                        number(&e.room, "recency"),
                    )
                })
            };
            rank(b).cmp(&rank(a)).into()
        });
        let weak = Rc::downgrade(&this);
        this.list.set_filter_func(move |row| {
            let Some(this) = weak.upgrade() else {
                return true;
            };
            let wanted = this.search.text().to_lowercase();
            if wanted.trim().is_empty() {
                // Rooms with a newer version are there to be found, no more.
                let entries = this.entries.borrow();
                let entry = entries.get(row.widget_name().as_str());
                let here = this.space.borrow().is_empty()
                    || this
                        .space_members
                        .borrow()
                        .contains(row.widget_name().as_str());
                return here
                    && entry.is_some_and(|e| {
                        this.is_listed(&e.account)
                            && !flag(&e.room, "replaced")
                            && (this.kind.get().has(&e.room) || this.is_shown(&e.key))
                    });
            }
            this.entries
                .borrow()
                .get(row.widget_name().as_str())
                .is_some_and(|e| text(&e.room, "name").to_lowercase().contains(wanted.trim()))
        });
        let weak = Rc::downgrade(&this);
        let messages = Everywhere::new(move |room, message| {
            if let Some(this) = weak.upgrade() {
                this.open_room_at(room, Some(message));
            }
        });
        this.sidebar_stack
            .add_named(&messages.page, Some("messages"));
        let weak = Rc::downgrade(&this);
        let button = in_messages.clone();
        let m = messages.clone();
        this.search.connect_search_changed(move |search| {
            let Some(this) = weak.upgrade() else { return };
            button.set_visible(!search.text().trim().is_empty());
            this.refilter();
            // This comes a moment late: maybe those are what's being shown.
            let words = search.text().trim().to_owned();
            if *m.words.borrow() != words {
                m.words.take();
                if this.sidebar_stack.visible_child_name().as_deref() == Some("messages") {
                    this.sidebar_stack.set_visible_child_name("list");
                }
            }
        });
        let weak = Rc::downgrade(&this);
        let look = move || {
            let Some(this) = weak.upgrade() else { return };
            let words = this.search.text().trim().to_owned();
            if !words.is_empty() && !this.entries.borrow().is_empty() {
                this.sidebar_stack.set_visible_child_name("messages");
                messages.find(&this, &words);
            }
        };
        let l = look.clone();
        in_messages.connect_clicked(move |_| l());
        this.search.connect_activate(move |_| look());
        let weak = Rc::downgrade(&this);
        this.list.connect_row_activated(move |_, row| {
            if let Some(this) = weak.upgrade() {
                this.open_room(&row.widget_name());
            }
        });

        // Coming back to the window, or to the chat on a narrow one, reads
        // what arrived meanwhile.
        let weak = Rc::downgrade(&this);
        this.window.connect_is_active_notify(move |_| {
            if let Some(this) = weak.upgrade() {
                this.update_viewing();
            }
        });
        let weak = Rc::downgrade(&this);
        this.split.connect_show_content_notify(move |_| {
            if let Some(this) = weak.upgrade() {
                this.update_viewing();
            }
        });
        let weak = Rc::downgrade(&this);
        this.split.connect_collapsed_notify(move |_| {
            if let Some(this) = weak.upgrade() {
                this.show_call();
                if let Some((key, chat)) = &*this.open.borrow() {
                    chat.set_narrow(this.split.is_collapsed());
                    if let Some(entry) = this.entries.borrow().get(key) {
                        entry.show_typing(this.is_shown(key));
                    }
                }
            }
        });
        let weak = Rc::downgrade(&this);
        this.verify_banner.connect_button_clicked(move |_| {
            let Some(this) = weak.upgrade() else { return };
            let unverified = this.unverified();
            if let Some(account) = unverified {
                verify::show(&this, &account);
            }
        });
        let weak = Rc::downgrade(&this);
        crate::timefmt::on_change(move || {
            if let Some(this) = weak.upgrade() {
                if let Some((_, chat)) = &*this.open.borrow() {
                    chat.redraw_days();
                }
                for entry in this.entries.borrow().values() {
                    entry
                        .time
                        .set_label(&crate::timefmt::short(number(&entry.room, "time")));
                }
            }
        });
        Shown::close_with(&this);
        let weak = Rc::downgrade(&this);
        glib::spawn_future_local(async move {
            if let Some(this) = weak.upgrade() {
                this.load().await;
            }
        });
        this
    }

    pub fn toast(&self, text: &str) {
        if let Some(shown) = &*self.viewer.borrow()
            && shown.window.is_active()
        {
            shown.toasts.add_toast(adw::Toast::new(text));
            return;
        }
        let toast = adw::Toast::new(text);
        // On top of a dialog if there is one, not behind it.
        let dialog = self.window.visible_dialog();
        if let Some(dialog) = dialog.and_downcast_ref::<adw::PreferencesDialog>() {
            dialog.add_toast(toast);
        } else if let Some(overlay) = dialog
            .and_then(|d| d.child())
            .and_downcast::<adw::ToastOverlay>()
        {
            overlay.add_toast(toast);
        } else {
            self.toasts.add_toast(toast);
        }
    }

    /// The window that the user is in, and where it says something.
    pub fn here(&self) -> (gtk::Window, adw::ToastOverlay) {
        match &*self.viewer.borrow() {
            Some(shown) if shown.window.is_active() => {
                (shown.window.clone().upcast(), shown.toasts.clone())
            }
            _ => (self.window.clone().upcast(), self.toasts.clone()),
        }
    }

    /// A toast that stays until it's dismissed, for something that matters.
    pub fn toast_until_dismissed(&self, text: &str) {
        self.toasts
            .add_toast(adw::Toast::builder().title(text).timeout(0).build());
    }

    /// The files that are to go with the next message in a room.
    pub fn files(self: &Rc<Self>, account: &Rc<Account>, room: &str) -> Rc<Files> {
        let key = key(account.path.as_str(), room);
        let mut files = self.files.borrow_mut();
        let files = files.entry(key);
        let new = || Files::new(self, &account.rooms, room);
        files.or_insert_with(new).clone()
    }

    /// Runs a call to the daemon, and shows what went wrong if it fails.
    pub async fn try_call<T: Send + 'static>(
        &self,
        call: impl Future<Output = zbus::Result<T>> + Send + 'static,
    ) -> Option<T> {
        match run(call).await {
            Ok(value) => Some(value),
            Err(e) => {
                self.toast(&client::explain(&e));
                None
            }
        }
    }

    /// Loads a page or a dialog and shows it. Clicking again while it's on its
    /// way changes nothing, and choosing another one instead leaves it.
    pub fn opens(self: &Rc<Self>, what: &str, opening: impl Future<Output = ()> + 'static) {
        if let Some((now, task)) = self.opening.take() {
            if now == what {
                self.opening.replace(Some((now, task)));
                return;
            }
            task.abort();
        }
        let weak = Rc::downgrade(self);
        let task = glib::spawn_future_local(async move {
            opening.await;
            // Until it has slid in, what opened it can still be clicked.
            glib::timeout_future(SLIDES).await;
            if let Some(this) = weak.upgrade() {
                this.opening.take();
            }
        });
        self.opening.replace(Some((what.to_owned(), task)));
    }

    /// Does something that isn't to be done again before it's over.
    pub fn once(self: &Rc<Self>, what: &'static str, doing: impl Future<Output = ()> + 'static) {
        if !self.doing.borrow_mut().insert(what) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            doing.await;
            if let Some(this) = weak.upgrade() {
                this.doing.borrow_mut().remove(what);
            }
        });
    }

    /// Connects to the daemon (starting it if needed) and fills the window.
    async fn load(self: &Rc<Self>) {
        let bus = match client::bus().await {
            Ok(bus) => bus,
            Err(e) => return self.unreachable(&e),
        };
        // The daemon holds its name from the start but only answers once its
        // accounts are loaded (after the keyring opens, at login).
        let mut waited = 0;
        let mut checked = false;
        let paths = loop {
            let bus = bus.clone();
            let listed = run(async move { DaemonProxy::new(&bus).await?.list_accounts().await });
            match listed.await {
                Ok(_) if !checked => {
                    checked = true;
                    self.replace_outdated().await;
                }
                Ok(paths) => break paths,
                Err(zbus::Error::MethodError(name, _, _))
                    if waited < 240 && name.as_str().contains(".Unknown") =>
                {
                    waited += 1;
                    glib::timeout_future(Duration::from_millis(250)).await;
                }
                Err(e) => return self.unreachable(&e),
            }
        };
        let hide = run(async move {
            let daemon = DaemonProxy::new(&bus).await?;
            zbus::Result::Ok((
                daemon.hide_images().await?,
                daemon.hide_images_in_public().await?,
                daemon.hide_invite_pictures().await?,
                daemon.link_previews().await?,
                daemon.mark_style().await?,
                daemon.compress_photos().await?,
                daemon.markdown().await?,
                daemon.enter_new_line().await?,
            ))
        });
        let (all, public, invites, links, style, compress, markdown, new_line) =
            hide.await.unwrap_or_default();
        self.hide_images.set(all);
        self.hide_images_in_public.set(public);
        HIDE_INVITE_PICTURES.set(invites);
        self.link_previews.replace(links);
        self.badges.set(style == "badge");
        self.compress.set(compress);
        self.markdown.set(markdown);
        self.enter_new_line.set(new_line);
        for path in paths {
            self.add_account(path).await;
        }
        self.loaded.set(true);
        self.update_sidebar();
        if !self.accounts.borrow().is_empty() {
            self.ask_for_background();
        }
    }

    /// Asks the desktop to let the daemon run with no window.
    pub fn ask_for_background(self: &Rc<Self>) {
        let this = self.clone();
        glib::spawn_future_local(async move {
            let Ok(bus) = client::bus().await else { return };
            let wanted = run(async move {
                let daemon = DaemonProxy::new(&bus).await?;
                zbus::Result::Ok((
                    daemon.run_in_background().await?,
                    daemon.start_at_login().await?,
                ))
            });
            if let Ok((background, login)) = wanted.await
                && background
            {
                crate::background::ask(&this, background, login);
            }
        });
    }

    /// A daemon left running by an update makes way for the one that came with
    /// this window, which starts once it's called.
    async fn replace_outdated(self: &Rc<Self>) {
        let Ok(bus) = client::bus().await else { return };
        let old = run(async move {
            let daemon = DaemonProxy::builder(&bus)
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await?;
            let dbus = zbus::fdo::DBusProxy::new(&bus).await?;
            let version = daemon.version().await;
            // Not a newer one: this window may be what an update left behind.
            let older = |v: &String| spoon_dbus::is_older(v, &spoon_dbus::version());
            if version.as_ref().is_ok_and(|v| !older(v)) {
                return Ok(None);
            }
            let owner = dbus.get_name_owner(DAEMON_BUS_NAME.try_into()?).await?;
            anyhow::Ok(Some((daemon, dbus, owner, version.is_ok())))
        });
        let Ok(Some((daemon, dbus, owner, knows_how))) = old.await else {
            return;
        };
        glib::g_info!("spoon", "replacing the service of an older version");
        let mut asked = 0;
        loop {
            let daemon = daemon.clone();
            let aside = run(async move {
                match knows_how {
                    true => daemon.step_aside(true).await,
                    // What it was sending is kept, and goes on afterwards.
                    false => daemon.quit().await.map(|()| true),
                }
            });
            match aside.await {
                Ok(true) => break,
                // Something is on its way.
                Ok(false) => {
                    asked += 1;
                    if asked == 2 {
                        self.sidebar_stack.set_visible_child_name("updating");
                    }
                    glib::timeout_future(Duration::from_secs(1)).await;
                }
                // Gone already, perhaps.
                Err(e) => {
                    glib::g_info!("spoon", "the old service: {e}");
                    break;
                }
            }
        }
        run(async move {
            for _ in 0..400 {
                let name = DAEMON_BUS_NAME.try_into().expect("a valid name");
                if dbus.get_name_owner(name).await.ok().as_ref() != Some(&owner) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        self.update_sidebar();
    }

    fn unreachable(&self, error: &zbus::Error) {
        let page = adw::StatusPage::builder()
            .icon_name("dialog-error-symbolic")
            .title(gettext("Can’t Reach the Spoon Service"))
            .description(glib::markup_escape_text(&client::explain(error)))
            .build();
        self.sidebar_stack.add_named(&page, Some("error"));
        self.sidebar_stack.set_visible_child_name("error");
    }

    pub async fn add_account(self: &Rc<Self>, path: OwnedObjectPath) {
        if self.accounts.borrow().iter().any(|a| a.path == path) {
            return;
        }
        let Ok(bus) = client::bus().await else { return };
        let p = path.clone();
        let made = run(async move {
            let proxy = AccountProxy::builder(&bus).path(p.clone())?.build().await?;
            let rooms = RoomsProxy::builder(&bus).path(p.clone())?.build().await?;
            let encryption = EncryptionProxy::builder(&bus).path(p)?.build().await?;
            let known = (
                proxy.user_id().await?,
                proxy.state().await?,
                proxy.error().await?,
                encryption.verified().await?,
                encryption.recovery().await?,
                proxy.get_mark().await?,
                proxy.get_verified_only().await?,
            );
            zbus::Result::Ok((proxy, rooms, encryption, known))
        });
        let (proxy, rooms, encryption, known) = match made.await {
            Ok(made) => made,
            Err(e) => return self.toast(&client::explain(&e)),
        };
        let account = Rc::new(Account {
            path,
            user_id: known.0,
            proxy,
            rooms,
            encryption,
            state: RefCell::new(known.1),
            error: RefCell::new(known.2),
            verified: Cell::new(known.3),
            recovery: RefCell::new(known.4),
            color: RefCell::new(known.5.0),
            icon: RefCell::new(known.5.1),
            listed: Cell::new(known.5.2),
            emoji_shown: RefCell::default(),
            used_emoji: RefCell::default(),
            used_stickers: RefCell::default(),
            picture_reactions: Cell::default(),
            verified_only: Cell::new(known.6),
        });
        self.accounts.borrow_mut().push(account.clone());
        self.show_spaces();
        self.show_marks();

        // Listening first, then asking: nothing falls in between.
        let (proxy, rooms, encryption) = (
            account.proxy.clone(),
            account.rooms.clone(),
            account.encryption.clone(),
        );
        let events = client::forward(move || async move {
            macro_rules! follow {
                ($stream:expr, $event:path) => {
                    $stream
                        .filter_map(|c| async move { c.get().await.ok().map($event) })
                        .boxed()
                };
            }
            let changed = rooms.receive_rooms_changed().await.ok()?;
            let emoji = rooms.receive_emoji_changed().await.ok()?;
            let used = rooms.receive_used_emoji_changed().await.ok()?;
            let typing = rooms.receive_typing_changed().await.ok()?;
            Some(futures_util::stream::select_all([
                follow!(proxy.receive_state_changed().await, Event::State),
                follow!(proxy.receive_error_changed().await, Event::Error),
                follow!(encryption.receive_verified_changed().await, Event::Verified),
                follow!(encryption.receive_recovery_changed().await, Event::Recovery),
                follow!(
                    encryption.receive_verification_changed().await,
                    Event::Verification
                ),
                changed
                    .filter_map(|s| async move {
                        let args = s.args().ok()?;
                        Some(Event::Rooms(args.changed.clone(), args.removed.clone()))
                    })
                    .boxed(),
                typing
                    .filter_map(|s| async move {
                        let args = s.args().ok()?;
                        Some(Event::Typing(args.room.to_owned(), args.users.clone()))
                    })
                    .boxed(),
                emoji.map(|_| Event::Emoji).boxed(),
                used.map(|_| Event::UsedEmoji).boxed(),
            ]))
        });
        let rooms = account.rooms.clone();
        if let Some(rooms) = self.try_call(async move { rooms.list_rooms().await }).await {
            for room in rooms {
                self.set_room(&account, room);
            }
        }
        load_used_emoji(&account);
        let weak = Rc::downgrade(self);
        let listener = account.clone();
        glib::spawn_future_local(async move {
            while let Ok(event) = events.recv().await {
                let Some(this) = weak.upgrade() else { break };
                this.account_event(&listener, event);
            }
        });
        self.update_sidebar();
        self.update_banners();
    }

    fn account_event(self: &Rc<Self>, account: &Rc<Account>, event: Event) {
        match event {
            Event::State(state) => {
                // Nobody would say when they stop.
                if state != spoon_dbus::state::CONNECTED {
                    self.nobody_types(account);
                }
                account.state.replace(state);
            }
            Event::Typing(room, users) => {
                let key = key(account.path.as_str(), &room);
                if let Some(entry) = self.entries.borrow_mut().get_mut(&key) {
                    entry.typers.tell(users.clone(), Instant::now());
                }
                if self.is_open(&key)
                    && let Some((_, chat)) = &*self.open.borrow()
                {
                    chat.typing(users);
                }
                self.show_typing(&key);
                return;
            }
            Event::Error(error) => {
                account.error.replace(error);
            }
            Event::Verified(verified) => account.verified.set(verified),
            Event::Recovery(recovery) => {
                account.recovery.replace(recovery);
            }
            Event::Verification(state) => {
                if state == verification::REQUESTED {
                    verify::requested(self, account);
                }
                return;
            }
            Event::Emoji => {
                if let Some(shown) = &*account.emoji_shown.borrow() {
                    shown();
                }
                self.refresh_emoji(account);
                return;
            }
            Event::UsedEmoji => {
                load_used_emoji(account);
                return;
            }
            Event::Rooms(changed, removed) => {
                for room in changed {
                    self.set_room(account, room);
                }
                for id in removed {
                    self.room_gone(account, &id);
                }
                self.update_sidebar();
                return;
            }
        }
        self.update_sidebar();
        self.update_banners();
    }

    /// The dots of a chat in the list, unless the chat is there to show them.
    fn show_typing(self: &Rc<Self>, key: &str) {
        let shown = self.is_shown(key);
        if let Some(entry) = self.entries.borrow_mut().get_mut(key) {
            let (weak, key) = (Rc::downgrade(self), key.to_owned());
            let next = entry.typers.expire(Instant::now());
            entry.typing_ends.set(next, move || {
                if let Some(this) = weak.upgrade() {
                    this.show_typing(&key);
                }
            });
            entry.show_typing(shown);
        }
    }

    fn nobody_types(&self, account: &Rc<Account>) {
        for entry in self.entries.borrow_mut().values_mut() {
            if entry.account.path == account.path {
                entry.typers.clear();
                entry.show_typing(false);
            }
        }
        if let Some((_, chat)) = &*self.open.borrow()
            && chat.account.path == account.path
        {
            chat.nobody_types();
        }
    }

    fn refresh_emoji(&self, account: &Rc<Account>) {
        if let Some((_, chat)) = &*self.open.borrow()
            && chat.account.path == account.path
        {
            chat.fetch_packs();
        }
    }

    /// Signs an account out, and forgets it.
    pub async fn remove_account(self: &Rc<Self>, account: &Rc<Account>) {
        let Ok(bus) = client::bus().await else { return };
        let path = account.path.clone();
        let removed = self
            .try_call(async move { DaemonProxy::new(&bus).await?.remove_account(&path).await })
            .await;
        if removed.is_none() {
            return;
        }
        self.accounts
            .borrow_mut()
            .retain(|a| a.path != account.path);
        self.show_spaces();
        self.show_marks();
        let gone: Vec<String> = self
            .entries
            .borrow()
            .iter()
            .filter(|(_, e)| e.account.path == account.path)
            .map(|(key, _)| key.clone())
            .collect();
        for key in gone {
            self.remove_room(&key);
        }
        self.update_sidebar();
        self.update_banners();
    }

    /// Whether only verified devices can read what an account sends. False if
    /// that couldn't be changed.
    pub async fn set_verified_only(self: &Rc<Self>, account: &Rc<Account>, on: bool) -> bool {
        let Ok(bus) = client::bus().await else {
            return false;
        };
        let open = self.open.borrow().as_ref().map(|(key, chat)| {
            chat.keep_draft();
            (key.clone(), chat.account.path == account.path)
        });
        let path = account.path.clone();
        let set = async move {
            let daemon = DaemonProxy::new(&bus).await?;
            daemon.set_verified_only(&path, on).await
        };
        if self.try_call(set).await.is_none() {
            return false;
        }
        account.verified_only.set(on);
        // The daemon has closed the account's rooms.
        if let Some((key, true)) = open
            && self.is_open(&key)
        {
            let showing = self.split.shows_content();
            self.open.take();
            self.open_room(&key);
            self.split.set_show_content(showing);
        }
        true
    }

    /// An account whose encryption needs the user's attention.
    fn unverified(&self) -> Option<Rc<Account>> {
        self.accounts
            .borrow()
            .iter()
            .find(|a| !a.verified.get() && *a.state.borrow() == state::CONNECTED)
            .cloned()
    }

    fn update_banners(self: &Rc<Self>) {
        self.verify_banner.set_revealed(self.unverified().is_some());
        if self.problem().is_none() {
            self.banner.set_revealed(false);
            return;
        }
        if self.banner_waiting.replace(true) {
            return;
        }
        // Short interruptions aren't worth a mention.
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(BANNER_DELAY, move || {
            let Some(this) = weak.upgrade() else { return };
            this.banner_waiting.set(false);
            if let Some(problem) = this.problem() {
                this.banner.set_title(&problem);
                this.banner.set_revealed(true);
            }
        });
    }

    fn problem(&self) -> Option<String> {
        let accounts = self.accounts.borrow();
        let several = accounts.len() > 1;
        accounts.iter().find_map(|a| {
            let problem = match a.state.borrow().as_str() {
                state::OFFLINE => gettext("Offline"),
                state::CONNECTING => gettext("Connecting…"),
                state::SIGNED_OUT => {
                    gettext("Signed out by the server: remove the account and sign in again")
                }
                state::ERROR => a.error.borrow().clone(),
                _ => return None,
            };
            Some(if several {
                fill(
                    &gettext("{account}: {problem}"),
                    &[("account", &a.user_id), ("problem", &problem)],
                )
            } else {
                problem
            })
        })
    }

    /// A room's name and picture.
    pub fn room_look(&self, key: &str) -> Option<(String, String)> {
        let entries = self.entries.borrow();
        let room = &entries.get(key)?.room;
        Some((text(room, "name"), room_picture(room)))
    }

    fn update_sidebar(&self) {
        let page = if !self.loaded.get() && self.entries.borrow().is_empty() {
            "loading"
        } else if self.accounts.borrow().is_empty() {
            "welcome"
        } else if self.entries.borrow().is_empty() {
            let waiting = self
                .accounts
                .borrow()
                .iter()
                .any(|a| *a.state.borrow() == state::CONNECTING);
            if waiting { "loading" } else { "empty" }
        } else if self.sidebar_stack.visible_child_name().as_deref() == Some("messages") {
            return;
        } else {
            "list"
        };
        self.sidebar_stack.set_visible_child_name(page);
    }

    /// Adds a room to the list, or shows what's new about it.
    fn set_room(self: &Rc<Self>, account: &Rc<Account>, room: Dict) {
        let key = key(account.path.as_str(), &text(&room, "id"));
        // Spaces hold rooms, not messages: they narrow the list down. Being
        // invited to one is like to any other.
        if flag(&room, "space") && text(&room, "membership") == "joined" {
            if self.entries.borrow().contains_key(&key) {
                self.remove_room(&key);
            }
            let inside = self.inside.borrow().upgrade();
            if let Some(inside) = inside {
                inside.set_space(account, &room);
            }
            let entry = (account.clone(), room);
            self.spaces.borrow_mut().insert(key.clone(), entry);
            self.show_spaces();
            if self.awaited.borrow().as_deref() == Some(&key) {
                self.awaited.take();
                self.enter_space(&key);
            }
            return;
        }
        if !self.entries.borrow().contains_key(&key) {
            let entry = make_row(account, &key, &room);
            let several = self.listed().len() > 1;
            entry
                .mark
                .show(several.then_some(account), self.badges.get());
            let row = entry.row.clone();
            self.give_menu(&row);
            self.entries.borrow_mut().insert(key.clone(), entry);
            self.list.append(&row);
        }
        let row = {
            let mut entries = self.entries.borrow_mut();
            let entry = entries.get_mut(&key).expect("just added");
            if number(&room, "time") > number(&entry.room, "time") {
                entry.typers.wrote(&text(&room, "preview-from"));
            }
            entry.room = room.clone();
            entry.show(self.is_shown(&key));
            entry.row.clone()
        };
        row.changed();
        self.show_ringing();
        if self.is_open(&key)
            && let Some((_, chat)) = &*self.open.borrow()
        {
            chat.set_room(&room);
        }
        if self.awaited.borrow().as_deref() == Some(&key) {
            self.awaited.take();
            self.open_room(&key);
        }
        let to_answer = self.to_answer.borrow_mut().take_if(|(k, _)| *k == key);
        if let Some((_, unseen)) = to_answer {
            self.answer(&key, unseen);
        }
    }

    /// Answers a room's call, now or once it's in the list.
    pub fn answer(self: &Rc<Self>, key: &str, unseen: bool) {
        let found = {
            let entries = self.entries.borrow();
            let entry = entries.get(key);
            entry.map(|e| (e.account.clone(), e.room.clone_dict()))
        };
        match found {
            Some((account, room)) if room.contains_key("call") => {
                call::answer(self, &account, &room, key, unseen);
            }
            Some((_, room)) => {
                self.open_room(key);
                self.toast(&fill(
                    &gettext("The call in {room} is over"),
                    &[("room", &text(&room, "name"))],
                ));
            }
            None => {
                self.to_answer.replace(Some((key.to_owned(), unseen)));
            }
        }
    }

    fn decline(&self, key: &str) {
        if let Some((account, room)) = key.split_once(' ') {
            let (account, room) = (account.to_owned(), room.to_owned());
            client::finally(async move {
                if let Err(e) = client::decline_call(&account, &room).await {
                    eprintln!("couldn't decline a call: {e}");
                }
            });
        }
    }

    /// Shows how the call stands that the user is in.
    pub fn show_call(&self) {
        let call = self.call.borrow();
        self.bars.show_call(call.as_ref());
        if let Some((_, chat)) = &*self.open.borrow() {
            // Next to the list, once is enough.
            chat.bars.widget.set_visible(self.split.is_collapsed());
            chat.bars.show_call(call.as_ref());
            chat.show_call();
        }
    }

    fn show_ringing(&self) {
        let entries = self.entries.borrow();
        let rings = |e: &&Entry| e.room.contains_key("ringing");
        let before = entries.get(&*self.bars.rings.borrow()).filter(rings);
        let now = before.or_else(|| entries.values().find(rings));
        let now = now.map(|e| (&*e.key, &e.account, &e.room));
        self.bars.show_ringing(now);
        if let Some((_, chat)) = &*self.open.borrow() {
            chat.bars.show_ringing(now);
        }
    }

    /// Offers the kinds of chats, and the spaces, if there are any.
    fn show_spaces(self: &Rc<Self>) {
        let accounts = self.accounts.borrow().clone();
        let listed = self.listed();
        let is_listed = |account: &Account| listed.iter().any(|a| a.path == account.path);
        let chosen = self.space.borrow().clone();
        let there = self.spaces.borrow();
        let there = there.get(&chosen).is_some_and(|(a, _)| is_listed(a));
        if !chosen.is_empty() && !there {
            self.choose("space", "");
            self.space.take();
        }
        let chosen = self.space.borrow().clone();
        let spaces = self.spaces.borrow();
        let item = |name: &str, action: &str, target: Option<&str>| MenuItem {
            name: name.replace('_', "__"),
            action: action.to_owned(),
            target: target.map(ToOwned::to_owned),
        };
        self.show_listed(&accounts, &listed);
        let mut all: Vec<_> = spaces
            .iter()
            .filter(|(_, (a, _))| is_listed(a))
            .map(|(key, (account, room))| (text(room, "name"), account, key))
            .collect();
        all.sort_by_key(|(name, account, _)| (name.to_lowercase(), account.user_id.clone()));
        let mut section = Vec::new();
        if !all.is_empty() {
            section.push(item(&gettext("Everywhere"), "win.space", Some("")));
        }
        for (name, account, key) in &all {
            // Two accounts can be in the same one.
            let twice = all.iter().filter(|(n, ..)| n == name).count() > 1;
            let name = match twice {
                true => format!("{name} · {}", account.user_id),
                false => name.clone(),
            };
            section.push(item(&name, "win.space", Some(key)));
        }
        self.menu[0].fill(section);
        let mut section = Vec::new();
        if !chosen.is_empty() {
            for (name, action) in [
                (gettext("_Rooms in This Space…"), "win.space-rooms"),
                (gettext("Space _Details…"), "win.space-details"),
                (gettext("_Leave This Space…"), "win.leave-space"),
            ] {
                section.push(MenuItem {
                    name,
                    action: action.to_owned(),
                    target: None,
                });
            }
        }
        self.menu[1].fill(section);
        let kind = self.kind.get();
        let mut parts = Vec::new();
        if let Some((_, room)) = spaces.get(&chosen) {
            parts.push(text(room, "name"));
        }
        if listed.len() < accounts.len() {
            let n = u32::try_from(listed.len()).unwrap_or(u32::MAX);
            parts.push(match &listed[..] {
                [one] => one.user_id.clone(),
                _ => fill(
                    &ngettext("{n} Account", "{n} Accounts", n),
                    &[("n", &n.to_string())],
                ),
            });
        }
        // What's more particular says enough, but a number needs more.
        if kind != Kind::All
            || parts.is_empty()
            || (parts.len() == 1 && listed.len() > 1 && chosen.is_empty())
        {
            parts.insert(0, kind.name());
        }
        self.space_label.set_label(&parts.join(" · "));
        // What's in it, and in those within it.
        let mut members = HashSet::new();
        if let Some((account, _)) = spaces.get(&chosen) {
            let mut look = vec![chosen];
            while let Some(space) = look.pop() {
                let Some((_, room)) = spaces.get(&space) else {
                    continue;
                };
                for child in util::children(room) {
                    let child = key(account.path.as_str(), &child);
                    if members.insert(child.clone()) {
                        look.push(child);
                    }
                }
            }
        }
        self.space_members.replace(members);
        self.refilter();
    }

    /// Shows a space the user has just come to. Its rooms, if none of them
    /// are among the chats yet.
    fn enter_space(self: &Rc<Self>, key: &str) {
        self.choose_space(key);
        // Next to an open chat, the list may be out of sight.
        self.split.set_show_content(false);
        let none = {
            let (members, entries) = (self.space_members.borrow(), self.entries.borrow());
            !members.iter().any(|m| entries.contains_key(m))
        };
        let space = self
            .spaces
            .borrow()
            .get(key)
            .map(|(a, r)| (a.clone(), r.clone_dict()));
        if none && let Some((account, room)) = space {
            explore::space_rooms(self, &account, &room);
        }
    }

    /// Shows only the chats in a space, or ("") all of them.
    fn choose_space(self: &Rc<Self>, key: &str) {
        self.space.replace(key.to_owned());
        self.choose("space", key);
        self.show_spaces();
    }

    /// Marks what was chosen in the title's menu.
    fn choose(&self, action: &str, choice: &str) {
        if let Some(action) = self.window.lookup_action(action)
            && let Some(action) = action.downcast_ref::<gio::SimpleAction>()
        {
            action.set_state(&choice.to_variant());
        }
    }

    /// Whether chats need to say which account they're from.
    pub fn several(&self) -> bool {
        self.accounts.borrow().len() > 1
    }

    /// The accounts whose chats show: all, if it would be none.
    fn listed(&self) -> Vec<Rc<Account>> {
        let accounts = self.accounts.borrow().clone();
        let listed: Vec<_> = accounts
            .iter()
            .filter(|a| a.listed.get())
            .cloned()
            .collect();
        match listed.is_empty() || accounts.len() < 2 {
            true => accounts,
            false => listed,
        }
    }

    fn is_listed(&self, account: &Account) -> bool {
        account.listed.get()
            || !self.several()
            || !self.accounts.borrow().iter().any(|a| a.listed.get())
    }

    /// Has the title's menu say which accounts' chats show.
    fn show_listed(self: &Rc<Self>, accounts: &[Rc<Account>], listed: &[Rc<Account>]) {
        let mut checks = self.account_checks.borrow_mut();
        let same = checks.iter().map(|(path, _)| path);
        if !same.eq(accounts.iter().map(|a| &a.path)) {
            for (_, check) in checks.drain(..) {
                self.account_box.remove(&check);
            }
            for account in accounts {
                let check = gtk::CheckButton::with_label(&account.user_id);
                check.set_active(account.listed.get());
                let (weak, account2) = (Rc::downgrade(self), account.clone());
                check.connect_toggled(move |check| {
                    let on = check.is_active();
                    if let Some(this) = weak.upgrade()
                        && this.is_listed(&account2) != on
                    {
                        this.list_account(&account2, on);
                    }
                });
                self.account_box.append(&check);
                checks.push((account.path.clone(), check));
            }
        }
        let several = accounts.len() > 1;
        if several != (self.account_menu.n_items() > 0) {
            self.account_menu.remove_all();
            if several {
                let item = gio::MenuItem::new(None, None);
                item.set_attribute_value("custom", Some(&"accounts".to_variant()));
                self.account_menu.append_item(&item);
                if let Some(menu) = self.space_menu.popover().and_downcast::<gtk::PopoverMenu>() {
                    menu.add_child(&self.account_box, "accounts");
                }
            }
        }
        let checks: Vec<_> = checks.iter().map(|(_, check)| check.clone()).collect();
        for (account, check) in accounts.iter().zip(checks) {
            let on = listed.iter().any(|a| a.path == account.path);
            check.set_active(on);
            // Something has to stay.
            check.set_sensitive(!on || listed.len() > 1);
        }
    }

    /// Whether the list has an account's chats.
    fn list_account(self: &Rc<Self>, account: &Rc<Account>, on: bool) {
        // Those that show now are the ones to go on from.
        let listed = self.listed();
        for a in &*self.accounts.borrow() {
            a.listed.set(listed.iter().any(|l| l.path == a.path));
        }
        account.listed.set(on);
        self.show_spaces();
        self.show_marks();
        let proxy = account.proxy.clone();
        let this = self.clone();
        glib::spawn_future_local(async move {
            this.try_call(async move { proxy.set_listed(on).await })
                .await;
        });
    }

    /// Marks each chat as its account's, where there are several.
    pub fn show_marks(&self) {
        let accounts = self.accounts.borrow();
        crate::marks::style(&accounts);
        let badges = self.badges.get();
        let several = self.listed().len() > 1;
        for entry in self.entries.borrow().values() {
            entry.mark.show(several.then_some(&entry.account), badges);
        }
        if let Some((_, chat)) = &*self.open.borrow() {
            chat.show_mark(accounts.len() > 1, badges);
        }
    }

    /// The accounts, first those whose chats show.
    pub fn accounts_in_order(&self) -> Vec<Rc<Account>> {
        let mut accounts = self.accounts.borrow().clone();
        accounts.sort_by_key(|a| !a.listed.get());
        accounts
    }

    /// What can be done with a conversation from the list: a right click, or
    /// a long press.
    fn give_menu(self: &Rc<Self>, row: &gtk::ListBoxRow) {
        let click = gtk::GestureClick::builder().button(3).build();
        let press = gtk::GestureLongPress::builder()
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        let show = {
            let (weak, row) = (Rc::downgrade(self), row.downgrade());
            move |x: f64, y: f64| {
                if let (Some(this), Some(row)) = (weak.upgrade(), row.upgrade()) {
                    this.show_menu(&row, x, y);
                }
            }
        };
        let f = show.clone();
        click.connect_pressed(move |g, _, x, y| {
            g.set_state(gtk::EventSequenceState::Claimed);
            f(x, y);
        });
        press.connect_pressed(move |g, x, y| {
            g.set_state(gtk::EventSequenceState::Claimed);
            show(x, y);
        });
        row.add_controller(click);
        row.add_controller(press);
    }

    fn show_menu(self: &Rc<Self>, row: &gtk::ListBoxRow, x: f64, y: f64) {
        let Some((account, room)) = self
            .entries
            .borrow()
            .get(row.widget_name().as_str())
            .map(|e| (e.account.clone(), e.room.clone_dict()))
        else {
            return;
        };
        if text(&room, "membership") != "joined" {
            return;
        }
        let id = text(&room, "id");
        let unread = number(&room, "messages") > 0 || flag(&room, "marked-unread");
        let (favourite, low) = (flag(&room, "favourite"), flag(&room, "low-priority"));
        let muted = text(&room, "notify") == "mute";
        let menu = gio::Menu::new();
        let actions = gio::SimpleActionGroup::new();
        let section = gio::Menu::new();
        macro_rules! item {
            ($name:expr, $label:expr, |$rooms:ident, $id:ident| $call:expr) => {{
                section.append(Some(&$label), Some(concat!("row.", $name)));
                let action = gio::SimpleAction::new($name, None);
                let (weak, rooms, id) = (Rc::downgrade(self), account.rooms.clone(), id.clone());
                action.connect_activate(move |_, _| {
                    let Some(this) = weak.upgrade() else { return };
                    let ($rooms, $id) = (rooms.clone(), id.clone());
                    glib::spawn_future_local(async move {
                        this.try_call(async move { $call.await }).await;
                    });
                });
                actions.add_action(&action);
            }};
        }
        let label = if unread {
            gettext("Mark as _Read")
        } else {
            gettext("Mark as _Unread")
        };
        item!("unread", label, |rooms, id| rooms.set_unread(&id, !unread));
        let label = if favourite {
            gettext("Remove From _Favorites")
        } else {
            gettext("Add to _Favorites")
        };
        item!("favourite", label, |rooms, id| rooms
            .set_favourite(&id, !favourite));
        let label = if low {
            gettext("_Normal Priority")
        } else {
            gettext("_Low Priority")
        };
        item!("low", label, |rooms, id| rooms.set_low_priority(&id, !low));
        let label = if muted {
            gettext("Un_mute")
        } else {
            gettext("_Mute")
        };
        let mode = if muted { "default" } else { "mute" };
        item!("mute", label, |rooms, id| rooms.set_notify(&id, mode));
        menu.append_section(None, &section);
        let last = gio::Menu::new();
        last.append(Some(&gettext("L_eave…")), Some("row.leave"));
        menu.append_section(None, &last);
        let leave = gio::SimpleAction::new("leave", None);
        let weak = Rc::downgrade(self);
        leave.connect_activate(move |_, _| {
            if let Some(this) = weak.upgrade() {
                crate::dialogs::leave_room(&this, &account, &room);
            }
        });
        actions.add_action(&leave);
        row.insert_action_group("row", Some(&actions));
        let popover = gtk::PopoverMenu::from_model(Some(&menu));
        popover.set_parent(row);
        popover.set_has_arrow(false);
        popover.set_halign(gtk::Align::Start);
        popover.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        popover.connect_closed(|p| {
            // The choice is acted on after it closes.
            let p = p.clone();
            glib::idle_add_local_once(move || p.unparent());
        });
        popover.popup();
    }

    fn remove_room(self: &Rc<Self>, key: &str) {
        if self.spaces.borrow_mut().remove(key).is_some() {
            self.show_spaces();
        }
        self.unlist(key);
        self.close_room(key);
    }

    fn unlist(&self, key: &str) {
        // Not in the condition, which would hold on to the list meanwhile.
        let entry = self.entries.borrow_mut().remove(key);
        if let Some(entry) = entry {
            self.list.remove(&entry.row);
            self.show_ringing();
        }
        self.drafts.borrow_mut().remove(key);
        self.files.borrow_mut().remove(key);
    }

    /// The user isn't in a room any more. If someone else saw to that, what
    /// they were reading stays.
    fn room_gone(self: &Rc<Self>, account: &Rc<Account>, id: &str) {
        let key = key(account.path.as_str(), id);
        let joined = |c: &Chat| text(&c.room(), "membership") == "joined";
        let reading =
            self.is_open(&key) && self.open.borrow().as_ref().is_some_and(|(_, c)| joined(c));
        if !reading {
            self.remove_room(&key);
            return;
        }
        self.unlist(&key);
        let (weak, rooms, id) = (Rc::downgrade(self), account.rooms.clone(), id.to_owned());
        glib::spawn_future_local(async move {
            let removed = run(async move { rooms.was_removed(&id).await }).await;
            let Some(this) = weak.upgrade() else { return };
            // Back in it already.
            if this.knows(&key) {
                return;
            }
            if !removed.unwrap_or(false) {
                this.close_room(&key);
            } else if this.is_open(&key)
                && let Some((_, chat)) = &*this.open.borrow()
            {
                chat.show_removed();
            }
        });
    }

    /// Shows no chat instead of this one, and on a phone the list.
    fn close_room(&self, key: &str) {
        if self.is_open(key) {
            self.open.take();
            self.split.set_content(Some(&self.placeholder));
            self.split.set_show_content(false);
            self.update_viewing();
        }
    }

    /// One page at a time, as on a phone.
    pub fn is_narrow(&self) -> bool {
        self.split.is_collapsed()
    }

    /// Those of invitations, in the list and on their page.
    pub fn redraw_invitations(&self) {
        for (key, entry) in &*self.entries.borrow() {
            entry.show(self.is_shown(key));
        }
        if let Some((_, chat)) = &*self.open.borrow() {
            chat.redraw_invitation();
        }
    }

    pub fn redraw_links(&self) {
        if let Some((_, chat)) = &*self.open.borrow() {
            chat.redraw_links();
        }
    }

    pub fn redraw_pictures(&self) {
        if let Some((_, chat)) = &*self.open.borrow() {
            chat.redraw_pictures();
        }
    }

    /// The app ends: keeps what's being written.
    pub fn closing(&self) {
        if let Some((_, chat)) = &*self.open.borrow() {
            chat.keep_draft();
        }
        self.files.borrow().values().for_each(|f| f.close());
        let call = self.call.take();
        if let Some(call) = call {
            call.hang_up();
        }
    }

    /// Open, and to be seen. It stays in the list, though it's been read now.
    fn is_shown(&self, key: &str) -> bool {
        self.is_open(key) && (!self.split.is_collapsed() || self.split.shows_content())
    }

    /// Looks again which chats the list should have.
    fn refilter(&self) {
        let searching = !self.search.text().trim().is_empty();
        let (icon, title) = match self.kind.get() {
            Kind::Unread if !searching => ("object-select-symbolic", gettext("No Unread Chats")),
            Kind::Favorites if !searching => ("starred-symbolic", gettext("No Favorites")),
            _ => ("system-search-symbolic", gettext("No Chats Found")),
        };
        self.nothing.set_icon_name(Some(icon));
        self.nothing.set_title(&title);
        self.list.invalidate_filter();
    }

    fn is_open(&self, key: &str) -> bool {
        self.open.borrow().as_ref().is_some_and(|(k, _)| k == key)
    }

    /// Opens a room now, or once it's in the list.
    pub fn open_when_there(self: &Rc<Self>, key: String) {
        if self.entries.borrow().contains_key(&key) {
            self.open_room(&key);
        } else if self.spaces.borrow().contains_key(&key) {
            self.enter_space(&key);
        } else {
            self.awaited.replace(Some(key));
        }
    }

    pub fn open_room(self: &Rc<Self>, key: &str) {
        self.open_room_at(key, None);
    }

    /// Goes where a link from another app leads.
    pub fn follow_link(self: &Rc<Self>, uri: &str) {
        let Some((target, message)) = util::matrix_link(uri) else {
            self.toast(&gettext("Spoon can’t open this link"));
            return;
        };
        if !self.loaded.get() {
            // Started by the link: once it's known who is signed in.
            let (weak, uri) = (Rc::downgrade(self), uri.to_owned());
            glib::timeout_add_local_once(Duration::from_millis(200), move || {
                if let Some(this) = weak.upgrade() {
                    this.follow_link(&uri);
                }
            });
            return;
        }
        let known = self.accounts.borrow().iter().find_map(|a| {
            let key = key(a.path.as_str(), &target);
            self.knows(&key).then_some(key)
        });
        if let Some(key) = known {
            self.open_room_at(&key, message.as_deref());
        } else if target.starts_with('@') {
            crate::dialogs::new_chat(self, &target);
        } else {
            crate::dialogs::join_room(self, uri);
        }
    }

    /// The rooms of an account that can be written in, in the list's order.
    pub fn rooms_of(&self, account: &Rc<Account>) -> Vec<Dict> {
        let entries = self.entries.borrow();
        let mut rooms: Vec<&Dict> = entries
            .values()
            .filter(|e| Rc::ptr_eq(&e.account, account))
            .map(|e| &e.room)
            .filter(|r| text(r, "membership") == "joined" && text(r, "successor").is_empty())
            .collect();
        rooms.sort_by_key(|r| std::cmp::Reverse((flag(r, "favourite"), number(r, "recency"))));
        rooms.into_iter().map(CloneDict::clone_dict).collect()
    }

    /// Opens the room above or below the open one in the list, as it shows.
    /// `unread`: past those with nothing new.
    fn step(self: &Rc<Self>, by: i32, unread: bool) {
        let mut at = self.list.selected_row().map_or(-1, |r| r.index());
        loop {
            at += by;
            let Some(row) = self.list.row_at_index(at).filter(|_| at >= 0) else {
                return;
            };
            if row.is_child_visible() && (!unread || row.has_css_class("unread")) {
                self.open_room(&row.widget_name());
                return;
            }
        }
    }

    /// Whether this room is in the list.
    pub fn knows(&self, key: &str) -> bool {
        self.entries.borrow().contains_key(key)
    }

    /// What someone is called, if there's a direct chat with them.
    pub fn name_of(&self, account: &Rc<Account>, user: &str) -> Option<String> {
        let entries = self.entries.borrow();
        entries
            .values()
            .find(|e| Rc::ptr_eq(&e.account, account) && text(&e.room, "person") == user)
            .map(|e| text(&e.room, "name"))
    }

    /// Opens a room, at a message if there's one to go to.
    pub fn open_room_at(self: &Rc<Self>, key: &str, message: Option<&str>) {
        let Some((account, room, row)) = self
            .entries
            .borrow()
            .get(key)
            .map(|e| (e.account.clone(), e.room.clone_dict(), e.row.clone()))
        else {
            return;
        };
        self.list.select_row(Some(&row));
        if !self.is_open(key) {
            let chat = Chat::new(self, &account, room, key, message);
            chat.set_narrow(self.split.is_collapsed());
            self.split.set_content(Some(&chat.page));
            // The one before closes itself as it goes.
            chat.show_mark(self.several(), self.badges.get());
            let before = self.open.replace(Some((key.to_owned(), chat)));
            let entries = self.entries.borrow();
            let before = before.as_ref().map(|(k, _)| k.as_str());
            for key in [Some(key), before].into_iter().flatten() {
                if let Some(entry) = entries.get(key) {
                    entry.show(Some(key) != before);
                }
            }
            let typing = entries.get(key).map(|e| e.typers.told().to_vec());
            drop(entries);
            if let (Some(typing), Some((_, chat))) = (typing, &*self.open.borrow()) {
                chat.typing(typing);
            }
            self.refilter();
        } else if let (Some(id), Some((_, chat))) = (message, &*self.open.borrow()) {
            chat.go_to(id);
        }
        self.show_call();
        self.show_ringing();
        self.split.set_show_content(true);
        self.update_viewing();
        if !self.split.is_collapsed()
            && let Some((_, chat)) = &*self.open.borrow()
        {
            chat.focus();
        }
    }

    /// Whether the room `key` is in front of the user: open, on screen, and
    /// the window focused.
    pub fn reading(&self, key: &str) -> bool {
        self.is_open(key)
            && self.window.is_active()
            && (!self.split.is_collapsed() || self.split.shows_content())
    }

    /// Tells the daemon which room is in front of the user, so it notifies
    /// for every other one, and marks that one read.
    fn update_viewing(&self) {
        let now = self
            .open
            .borrow()
            .as_ref()
            .map(|(k, _)| k.clone())
            .filter(|k| self.reading(k))
            .unwrap_or_default();
        if !now.is_empty()
            && let Some((_, chat)) = &*self.open.borrow()
        {
            chat.mark_read();
        }
        if *self.viewing.borrow() == now {
            return;
        }
        self.viewing.replace(now.clone());
        glib::spawn_future_local(async move {
            let Ok(bus) = client::bus().await else { return };
            let _ = run(async move {
                let (account, room) = now.split_once(' ').unwrap_or(("/", ""));
                let account = zbus::zvariant::ObjectPath::try_from(account)?;
                DaemonProxy::new(&bus)
                    .await?
                    .set_viewing(&account, room)
                    .await
            })
            .await;
        });
    }
}

/// D-Bus values can hold file descriptors, so copying them can fail; ours
/// never do.
pub trait CloneDict {
    fn clone_dict(&self) -> Dict;
}

impl CloneDict for Dict {
    fn clone_dict(&self) -> Dict {
        self.iter()
            .filter_map(|(k, v)| Some((k.clone(), v.try_clone().ok()?)))
            .collect()
    }
}

fn make_row(account: &Rc<Account>, key: &str, room: &Dict) -> Entry {
    let avatar = adw::Avatar::new(40, None, true);
    let mark = Marked::new(&avatar);
    let name = gtk::Label::builder()
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .css_classes(["name"])
        .build();
    let icon = |icon: &str, tip: &str| {
        gtk::Image::builder()
            .icon_name(icon)
            .tooltip_text(tip)
            .pixel_size(12)
            .css_classes(["flag"])
            .build()
    };
    let mute = icon("notifications-disabled-symbolic", &gettext("Muted"));
    let pin = icon("starred-symbolic", &gettext("Favorite"));
    let time = gtk::Label::builder()
        .css_classes(["time", "dim-label"])
        .build();
    let top = gtk::Box::builder().spacing(6).build();
    let call = icon("call-start-symbolic", &gettext("Call in progress"));
    top.append(&name);
    top.append(&call);
    top.append(&mute);
    top.append(&pin);
    top.append(&time);
    let preview = gtk::Label::builder()
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .single_line_mode(true)
        .css_classes(["preview"])
        .build();
    let badge = gtk::Label::builder()
        .css_classes(["unread-badge"])
        .valign(gtk::Align::Center)
        .build();
    let bottom = gtk::Box::builder().spacing(6).build();
    let dots = typing_dots();
    dots.set_tooltip_text(Some(&gettext("Typing…")));
    dots.add_css_class("typing");
    let what = gtk::Stack::builder()
        .transition_type(gtk::StackTransitionType::Crossfade)
        .build();
    what.add_named(&preview, Some("preview"));
    what.add_named(&dots, Some("typing"));
    bottom.append(&what);
    bottom.append(&badge);
    let column = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(2)
        .valign(gtk::Align::Center)
        .hexpand(true)
        .build();
    column.append(&top);
    column.append(&bottom);
    let content = gtk::Box::builder()
        .spacing(10)
        .css_classes(["conversation-row"])
        .build();
    content.append(&mark.widget);
    content.append(&column);
    let row = gtk::ListBoxRow::builder()
        .child(&content)
        .activatable(true)
        .name(key)
        .build();
    Entry {
        key: key.to_owned(),
        account: account.clone(),
        room: room.clone_dict(),
        row,
        name,
        time,
        preview,
        bottom: what,
        typers: Typers::default(),
        typing_ends: Later::default(),
        mute,
        pin,
        call,
        badge,
        avatar,
        mark,
    }
}

impl Entry {
    /// `open`: as for `show`.
    fn show_typing(&self, open: bool) {
        let dots = !open && !self.typers.is_empty();
        let name = if dots { "typing" } else { "preview" };
        if self.bottom.visible_child_name().as_deref() != Some(name) {
            self.bottom.set_visible_child_name(name);
        }
    }

    /// `open`: it's the one beside the list.
    fn show(&self, open: bool) {
        let room = &self.room;
        let name = text(room, "name");
        self.name.set_label(&name);
        self.avatar.set_text(Some(&name));
        load_avatar(&self.avatar, &self.account.proxy, &room_picture(room));
        self.time
            .set_label(&crate::timefmt::short(number(room, "time")));
        self.mute.set_visible(text(room, "notify") == "mute");
        self.pin.set_visible(flag(room, "favourite"));
        self.call.set_visible(room.contains_key("call"));
        self.call
            .set_icon_name(Some(call::icon(flag(room, "call-video"))));
        let invited = text(room, "membership") == "invited";
        let asked = text(room, "membership") == "knocked";
        let draft = text(room, "draft").replace('\n', " ");
        let drafted = !invited
            && !asked
            && !open
            && (!draft.trim().is_empty() || number(room, "draft-files") > 0);
        let preview = if invited {
            gettext("Invitation")
        } else if asked {
            gettext("Asked to join")
        } else if drafted {
            let files = u32::try_from(number(room, "draft-files")).unwrap_or(0);
            let what = match (draft.trim(), files) {
                ("", 0 | 1) => gettext("a file"),
                ("", n) => fill(
                    &ngettext("{n} file", "{n} files", n),
                    &[("n", &n.to_string())],
                ),
                (draft, 0) => draft.to_owned(),
                (draft, _) => format!("📎 {draft}"),
            };
            what
        } else {
            let line = text(room, "preview");
            match text(room, "preview-sender").as_str() {
                "" => line,
                who => fill(
                    &gettext("{who}: {message}"),
                    &[("who", who), ("message", &line)],
                ),
            }
        };
        if drafted {
            let word = glib::markup_escape_text(&gettext("Draft:"));
            let what = glib::markup_escape_text(&preview);
            self.preview.set_markup(&format!("<b>{word}</b> {what}"));
        } else {
            self.preview.set_text(&preview);
        }

        // How many for what's meant for the user, and a dot for the rest.
        let count = count(room);
        let unread = is_unread(room);
        let label = match count {
            _ if invited => "!".to_owned(),
            0 => String::new(),
            n => n.to_string(),
        };
        self.badge.set_visible(unread);
        self.badge.set_label(&label);
        let toggle = |widget: &gtk::Widget, class: &str, on: bool| {
            if on {
                widget.add_css_class(class);
            } else {
                widget.remove_css_class(class);
            }
        };
        toggle(self.badge.upcast_ref(), "dot", label.is_empty());
        toggle(self.row.upcast_ref(), "unread", unread);
        toggle(self.preview.upcast_ref(), "draft", drafted);
        self.show_typing(open);
    }
}
