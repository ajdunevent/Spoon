//! Looking for words in a conversation: a search bar, and what it finds.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use adw::{glib, gtk};
use spoon_dbus::{Dict, RoomProxy};

use crate::client::{self, run};
use crate::i18n::gettext;
use crate::util::{load_avatar, number, spinner, text};
use crate::window::{Account, Window};

type Proxy = Box<dyn Fn() -> Option<RoomProxy<'static>>>;

pub struct Finder {
    pub bar: gtk::SearchBar,
    pub page: gtk::Widget,
    entry: gtk::SearchEntry,
    list: gtk::ListBox,
    note: gtk::Label,
    older: gtk::Button,
    waiting: gtk::Widget,
    proxy: Proxy,
    load_picture: Box<dyn Fn(&adw::Avatar, &str)>,
    found: RefCell<Vec<String>>,
    /// Which search is the latest: answers to others are too late.
    turn: Cell<u32>,
    /// All of the conversation is on this device.
    whole: Cell<bool>,
}

impl Finder {
    /// `show`: puts the results, or the conversation, on screen. `pick`: goes
    /// to a message.
    pub fn new(
        proxy: Proxy,
        load_picture: Box<dyn Fn(&adw::Avatar, &str)>,
        show: impl Fn(bool) + 'static,
        pick: impl Fn(&str) + 'static,
    ) -> Rc<Self> {
        let entry = gtk::SearchEntry::builder()
            .placeholder_text(gettext("Search Conversation"))
            .hexpand(true)
            .build();
        let clamp = adw::Clamp::builder()
            .maximum_size(500)
            .child(&entry)
            .build();
        let bar = gtk::SearchBar::builder()
            .child(&clamp)
            .show_close_button(true)
            .build();
        bar.connect_entry(&entry);
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .visible(false)
            .build();
        let note = gtk::Label::builder()
            .wrap(true)
            .justify(gtk::Justification::Center)
            .css_classes(["dim-label"])
            .build();
        let older = gtk::Button::builder()
            .label(gettext("Search _Older Messages"))
            .use_underline(true)
            .halign(gtk::Align::Center)
            .css_classes(["pill"])
            .build();
        let waiting = spinner();
        waiting.set_size_request(24, 24);
        waiting.set_halign(gtk::Align::Center);
        waiting.set_visible(false);
        let column = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(18)
            .margin_top(18)
            .margin_bottom(18)
            .margin_start(12)
            .margin_end(12)
            .build();
        column.append(&list);
        column.append(&note);
        column.append(&waiting);
        column.append(&older);
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(
                &adw::Clamp::builder()
                    .maximum_size(700)
                    .child(&column)
                    .build(),
            )
            .build();
        let this = Rc::new(Self {
            bar,
            page: scroller.upcast(),
            entry,
            list,
            note,
            older,
            waiting,
            proxy,
            load_picture,
            found: RefCell::default(),
            turn: Cell::new(0),
            whole: Cell::new(false),
        });
        let show = Rc::new(show);
        let (weak, s) = (Rc::downgrade(&this), show.clone());
        this.entry.connect_search_changed(move |entry| {
            let Some(this) = weak.upgrade() else { return };
            let empty = entry.text().trim().is_empty();
            s(!empty && this.bar.is_search_mode());
            if !empty {
                this.find(false);
            }
        });
        let s = show.clone();
        this.bar.connect_search_mode_enabled_notify(move |bar| {
            if !bar.is_search_mode() {
                s(false);
            }
        });
        let weak = Rc::downgrade(&this);
        this.older.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.find(true);
            }
        });
        let weak = Rc::downgrade(&this);
        this.list.connect_row_activated(move |_, row| {
            let Some(this) = weak.upgrade() else { return };
            let id = this.found.borrow().get(row.index() as usize).cloned();
            if let Some(id) = id {
                this.bar.set_search_mode(false);
                pick(&id);
            }
        });
        this
    }

    pub fn open(&self) {
        self.bar.set_search_mode(true);
        self.entry.grab_focus();
    }

    fn find(self: &Rc<Self>, more: bool) {
        let Some(proxy) = (self.proxy)() else { return };
        let words = self.entry.text().trim().to_owned();
        let turn = self.turn.get().wrapping_add(1);
        self.turn.set(turn);
        self.older.set_visible(false);
        // Not for the blink that it usually takes.
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(Duration::from_millis(300), move || {
            if let Some(this) = weak.upgrade().filter(|t| t.turn.get() == turn) {
                this.waiting.set_visible(true);
            }
        });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let found = run(async move { proxy.search(&words, more).await }).await;
            let Some(this) = weak.upgrade().filter(|t| t.turn.get() == turn) else {
                return;
            };
            this.turn.set(turn.wrapping_add(1));
            this.waiting.set_visible(false);
            match found {
                Ok((found, whole)) => {
                    this.whole.set(this.whole.get() || whole);
                    this.show(&found);
                }
                Err(e) => this.note.set_label(&client::explain(&e)),
            }
            this.older.set_visible(!this.whole.get());
        });
    }

    fn show(&self, found: &[Dict]) {
        clear(&self.list);
        for m in found {
            self.list.append(&message_row(m, &*self.load_picture));
        }
        self.list.set_visible(!found.is_empty());
        self.found
            .replace(found.iter().map(|m| text(m, "id")).collect());
        self.note
            .set_label(&match (found.is_empty(), self.whole.get()) {
                (true, true) => gettext("Nothing Found"),
                (true, false) => gettext("Nothing found in the messages on this device"),
                (false, true) => String::new(),
                (false, false) => gettext("Only the messages on this device are searched"),
            });
        self.note.set_visible(!self.note.label().is_empty());
    }
}

/// Looking for words in every conversation, beneath the list's search.
pub struct Everywhere {
    pub page: gtk::Widget,
    list: gtk::ListBox,
    note: gtk::Label,
    waiting: gtk::Widget,
    /// The rooms, by `window::key`, and the messages in them.
    found: RefCell<Vec<(String, String)>>,
    turn: Cell<u32>,
    /// What was looked for.
    pub words: RefCell<String>,
}

impl Everywhere {
    /// `pick`: goes to a message in a room.
    pub fn new(pick: impl Fn(&str, &str) + 'static) -> Rc<Self> {
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["navigation-sidebar"])
            .visible(false)
            .build();
        let note = gtk::Label::builder()
            .wrap(true)
            .justify(gtk::Justification::Center)
            .margin_start(12)
            .margin_end(12)
            .css_classes(["dim-label"])
            .build();
        let waiting = spinner();
        waiting.set_size_request(24, 24);
        waiting.set_halign(gtk::Align::Center);
        let column = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_bottom(18)
            .build();
        column.append(&list);
        column.append(&waiting);
        column.append(&note);
        let page = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&column)
            .build();
        let this = Rc::new(Self {
            page: page.upcast(),
            list,
            note,
            waiting,
            found: RefCell::default(),
            turn: Cell::new(0),
            words: RefCell::default(),
        });
        let weak = Rc::downgrade(&this);
        this.list.connect_row_activated(move |_, row| {
            let Some(this) = weak.upgrade() else { return };
            let found = this.found.borrow().get(row.index() as usize).cloned();
            if let Some((room, message)) = found {
                pick(&room, &message);
            }
        });
        this
    }

    /// What's on this device first, then with what the servers know.
    pub fn find(self: &Rc<Self>, window: &Rc<Window>, words: &str) {
        let turn = self.turn.get().wrapping_add(1);
        self.turn.set(turn);
        self.words.replace(words.to_owned());
        clear(&self.list);
        self.list.set_visible(false);
        self.note.set_visible(false);
        self.waiting.set_visible(true);
        let (weak, words) = (Rc::downgrade(self), words.to_owned());
        let weak_window = Rc::downgrade(window);
        let accounts = window.accounts.borrow().clone();
        glib::spawn_future_local(async move {
            let mut problem = None;
            for server in [false, true] {
                let mut all = Vec::new();
                for account in &accounts {
                    let (rooms, words) = (account.rooms.clone(), words.clone());
                    let found =
                        run(async move { rooms.search_messages(&words, server).await }).await;
                    match found {
                        Ok(found) => all.extend(found.into_iter().map(|m| (account.clone(), m))),
                        Err(e) => problem = Some(client::explain(&e)),
                    }
                }
                let Some(this) = weak.upgrade().filter(|t| t.turn.get() == turn) else {
                    return;
                };
                let Some(window) = weak_window.upgrade() else {
                    return;
                };
                // Without the server, what was there already stays.
                if !server || problem.is_none() {
                    all.sort_by_key(|(_, m)| std::cmp::Reverse(number(m, "time")));
                    this.show(&window, all);
                }
                if server {
                    this.waiting.set_visible(false);
                    let nothing = this.found.borrow().is_empty();
                    this.note.set_label(&match problem.take() {
                        Some(problem) => problem,
                        None if nothing => gettext("Nothing Found"),
                        None => gettext(
                            "In encrypted rooms, only the messages on this device are searched",
                        ),
                    });
                    this.note.set_visible(true);
                }
            }
        });
    }

    fn show(&self, window: &Window, found: Vec<(Rc<Account>, Dict)>) {
        clear(&self.list);
        let mut keys = Vec::new();
        for (account, mut m) in found {
            let key = crate::window::key(account.path.as_str(), &text(&m, "room"));
            let Some((name, picture)) = window.room_look(&key) else {
                continue;
            };
            let said = format!("{}: {}", text(&m, "sender-name"), text(&m, "body"));
            for (k, v) in [
                ("sender-name", name),
                ("sender-avatar", picture),
                ("body", said),
            ] {
                crate::util::put_text(&mut m, k, &v);
            }
            let load = |avatar: &adw::Avatar, uri: &str| load_avatar(avatar, &account.proxy, uri);
            self.list.append(&message_row(&m, &load));
            keys.push((key, text(&m, "id")));
        }
        self.list.set_visible(!keys.is_empty());
        self.found.replace(keys);
    }
}

fn clear(list: &gtk::ListBox) {
    while let Some(row) = list.row_at_index(0) {
        list.remove(&row);
    }
}

/// A message in a list of them: who, when, and what.
fn message_row(m: &Dict, load_picture: &dyn Fn(&adw::Avatar, &str)) -> adw::ActionRow {
    let name = text(m, "sender-name");
    let body = text(m, "body");
    let row = adw::ActionRow::builder()
        .title(glib::markup_escape_text(&name))
        .subtitle(glib::markup_escape_text(
            &body.split_whitespace().collect::<Vec<_>>().join(" "),
        ))
        .subtitle_lines(2)
        .activatable(true)
        .build();
    let avatar = adw::Avatar::new(32, Some(&name), true);
    load_picture(&avatar, &text(m, "sender-avatar"));
    row.add_prefix(&avatar);
    row.add_suffix(
        &gtk::Label::builder()
            .label(crate::timefmt::short(number(m, "time")))
            .css_classes(["caption", "dim-label"])
            .build(),
    );
    row
}

/// A dialog with messages to go to. `none`: what it says without any.
pub fn show_messages(
    window: &Rc<Window>,
    account: &Rc<Account>,
    title: &str,
    none: &str,
    messages: Vec<Dict>,
    pick: impl Fn(&str) + 'static,
) {
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .valign(gtk::Align::Start)
        .margin_top(6)
        .margin_bottom(18)
        .margin_start(12)
        .margin_end(12)
        .build();
    for m in &messages {
        let load = |avatar: &adw::Avatar, uri: &str| load_avatar(avatar, &account.proxy, uri);
        let row = message_row(m, &load);
        let file = text(m, "filename");
        if !file.is_empty() {
            let about = match text(m, "body") {
                b if b.is_empty() || b == file => file,
                b => format!("{file} · {b}"),
            };
            row.set_subtitle(&glib::markup_escape_text(&about));
            row.add_suffix(&gtk::Image::from_icon_name(
                match text(m, "type").as_str() {
                    "image" => "image-x-generic-symbolic",
                    "video" => "video-x-generic-symbolic",
                    "audio" => "audio-x-generic-symbolic",
                    _ => "text-x-generic-symbolic",
                },
            ));
        }
        list.append(&row);
    }
    let content: gtk::Widget = if messages.is_empty() {
        adw::StatusPage::builder()
            .description(none)
            .css_classes(["compact"])
            .build()
            .upcast()
    } else {
        gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&list)
            .build()
            .upcast()
    };
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(&content));
    let dialog = adw::Dialog::builder()
        .title(title)
        .content_width(440)
        .content_height(560)
        .child(&view)
        .build();
    let d = dialog.downgrade();
    list.connect_row_activated(move |_, row| {
        if let Some(d) = d.upgrade() {
            d.close();
        }
        if let Some(m) = messages.get(row.index() as usize) {
            pick(&text(m, "id"));
        }
    });
    dialog.present(Some(&window.window));
}
