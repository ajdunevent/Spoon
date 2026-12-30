//! Finding people to write to, and rooms to join.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::{Rc, Weak};

use adw::prelude::*;
use adw::{gio, glib, gtk};
use spoon_dbus::{Dict, RoomProxy};

use crate::client::{self, run};
use crate::i18n::{fill, gettext, ngettext};
use crate::util::{children, flag, load_avatar, matrix_link, number, spinner, text};
use crate::window::{Account, CloneDict, Window, key};

/// A dialog with a search, what it finds, and pages about that.
struct Explorer {
    window: Rc<Window>,
    dialog: adw::Dialog,
    pages: adw::NavigationView,
    header: adw::HeaderBar,
    search: gtk::SearchEntry,
    list: gtk::ListBox,
    /// What it says when there is nothing to list.
    note: gtk::Label,
    spinner: gtk::Widget,
    /// Goes on where the list ends.
    more: gtk::Button,
    accounts: Vec<Rc<Account>>,
    account: Cell<usize>,
    /// What's in the list.
    found: RefCell<Vec<Dict>>,
    /// Which search is the latest: slow answers to earlier ones are dropped.
    turn: Cell<u32>,
    /// Where the next rooms are, and on which server they're looked for.
    next: RefCell<String>,
    server: RefCell<String>,
}

impl Explorer {
    /// Shows a page over the list. A second click that comes while it slides in
    /// is still one on the list, and changes nothing.
    fn push(&self, view: &adw::ToolbarView, title: &str) {
        let page = self.pages.visible_page().and_then(|p| p.tag());
        if page.is_some_and(|tag| tag == "list") {
            self.pages.push(&adw::NavigationPage::new(view, title));
        }
    }

    /// `account`: the only one it's for, if it is.
    fn new(
        window: &Rc<Window>,
        title: &str,
        hint: &str,
        account: Option<&Rc<Account>>,
    ) -> Rc<Self> {
        let accounts = match account {
            Some(account) => vec![account.clone()],
            None => window.accounts_in_order(),
        };
        let header = adw::HeaderBar::new();
        let search = gtk::SearchEntry::builder()
            .placeholder_text(hint)
            .search_delay(400)
            .hexpand(true)
            .build();
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .valign(gtk::Align::Start)
            .visible(false)
            .build();
        let note = gtk::Label::builder()
            .wrap(true)
            .justify(gtk::Justification::Center)
            .margin_top(24)
            .css_classes(["dim-label"])
            .build();
        let spinner = spinner();
        spinner.set_visible(false);
        spinner.set_margin_top(24);
        spinner.set_halign(gtk::Align::Center);
        let more = gtk::Button::builder()
            .label(gettext("Show _More"))
            .use_underline(true)
            .halign(gtk::Align::Center)
            .css_classes(["pill"])
            .visible(false)
            .build();
        let body = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_top(6)
            .margin_bottom(18)
            .margin_start(12)
            .margin_end(12)
            .build();
        body.append(&list);
        body.append(&note);
        body.append(&spinner);
        body.append(&more);
        let bar = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .margin_start(12)
            .margin_end(12)
            .margin_bottom(6)
            .build();
        let names: Vec<&str> = accounts.iter().map(|a| a.user_id.as_str()).collect();
        let chooser = gtk::DropDown::from_strings(&names);
        chooser.set_visible(accounts.len() > 1);
        bar.append(&chooser);
        bar.append(&search);
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.add_top_bar(&bar);
        view.set_content(Some(
            &gtk::ScrolledWindow::builder()
                .hscrollbar_policy(gtk::PolicyType::Never)
                .child(&body)
                .build(),
        ));
        let pages = adw::NavigationView::new();
        pages.add(&adw::NavigationPage::with_tag(&view, title, "list"));
        let dialog = adw::Dialog::builder()
            .title(title)
            .content_width(440)
            .content_height(600)
            .child(&pages)
            .focus_widget(&search)
            .build();
        let this = Rc::new(Self {
            window: window.clone(),
            dialog,
            pages,
            header,
            search,
            list,
            note,
            spinner,
            more,
            accounts,
            account: Cell::default(),
            found: RefCell::default(),
            turn: Cell::default(),
            next: RefCell::default(),
            server: RefCell::default(),
        });
        let weak = Rc::downgrade(&this);
        chooser.connect_selected_notify(move |c| {
            if let Some(this) = weak.upgrade() {
                this.account.set(c.selected() as usize);
                this.search.emit_by_name::<()>("search-changed", &[]);
            }
        });
        // It lives as long as the dialog.
        let keep = RefCell::new(Some(this.clone()));
        this.dialog.connect_closed(move |_| {
            keep.take();
        });
        this
    }

    fn account(&self) -> Rc<Account> {
        self.accounts[self.account.get().min(self.accounts.len() - 1)].clone()
    }

    /// Starts a search over: true if it's still the latest later on.
    fn begin(&self) -> u32 {
        let turn = self.turn.get().wrapping_add(1);
        self.turn.set(turn);
        turn
    }

    fn clear(&self) {
        while let Some(row) = self.list.first_child() {
            self.list.remove(&row);
        }
        self.found.borrow_mut().clear();
        self.list.set_visible(false);
        self.more.set_visible(false);
    }

    fn say(&self, note: &str) {
        self.spinner.set_visible(false);
        self.note.set_label(note);
        self.note.set_visible(!note.is_empty());
    }

    fn busy(&self) {
        self.note.set_visible(false);
        self.more.set_visible(false);
        self.spinner.set_visible(true);
    }

    /// Adds to the list.
    fn add(&self, thing: Dict, subtitle: &str) -> adw::ActionRow {
        let name = text(&thing, "name");
        let row = adw::ActionRow::builder()
            .title(glib::markup_escape_text(&name))
            .title_lines(1)
            .subtitle(glib::markup_escape_text(subtitle))
            .subtitle_lines(2)
            .activatable(true)
            .build();
        let avatar = adw::Avatar::new(40, Some(&name), true);
        load_avatar(&avatar, &self.account().proxy, &text(&thing, "avatar"));
        row.add_prefix(&avatar);
        self.found.borrow_mut().push(thing);
        self.list.append(&row);
        self.list.set_visible(true);
        row
    }

    fn go_to(&self, room: &str) {
        self.dialog.close();
        self.window
            .open_when_there(key(self.account().path.as_str(), room));
    }
}

/// Finds someone and starts a chat. `with`: whom to look for at first.
pub fn new_chat(window: &Rc<Window>, with: &str) {
    pick_person(window, &gettext("New Chat"), with, None, |this, user| {
        this.begin();
        this.clear();
        this.busy();
        let this = this.clone();
        glib::spawn_future_local(async move {
            let rooms = this.account().rooms.clone();
            match run(async move { rooms.start_chat(&user).await }).await {
                Ok(room) => this.go_to(&room),
                Err(e) => this.say(&client::explain(&e)),
            }
        });
    });
}

/// Finds people to invite to a room, one after another.
pub fn invite(window: &Rc<Window>, account: &Rc<Account>, room: &RoomProxy<'static>) {
    let room = room.clone();
    let title = gettext("Invite");
    pick_person(window, &title, "", Some(account), move |this, user| {
        let (this, room) = (this.clone(), room.clone());
        glib::spawn_future_local(async move {
            let who = user.clone();
            match run(async move { room.invite(&user).await }).await {
                Ok(()) => {
                    this.search.set_text("");
                    this.clear();
                    this.say(&fill(&gettext("Invited {who}"), &[("who", &who)]));
                }
                Err(e) => this.say(&client::explain(&e)),
            }
        });
    });
}

fn pick_person(
    window: &Rc<Window>,
    title: &str,
    with: &str,
    account: Option<&Rc<Account>>,
    picked: impl Fn(&Rc<Explorer>, String) + 'static,
) {
    let hint = gettext("Name or Matrix ID, like @friend:example.org");
    let this = Explorer::new(window, title, &hint, account);
    let weak = Rc::downgrade(&this);
    this.search.connect_search_changed(move |search| {
        if let Some(this) = weak.upgrade()
            // What was said about the last one may stay.
            && !(search.text().is_empty() && this.note.is_visible())
        {
            find_people(&this);
        }
    });
    let weak = Rc::downgrade(&this);
    this.list.connect_row_activated(move |_, row| {
        let Some(this) = weak.upgrade() else { return };
        let user = this.found.borrow().get(row.index() as usize).cloned();
        if let Some(user) = user {
            picked(&this, text(&user, "id"));
        }
    });
    this.search.set_text(with);
    find_people(&this);
    this.dialog.present(Some(&window.window));
}

fn find_people(this: &Rc<Explorer>) {
    let turn = this.begin();
    let words = this.search.text().trim().to_owned();
    if words.is_empty() {
        this.clear();
        this.say(&gettext(
            "Messages between the two of you will be encrypted.",
        ));
        return;
    }
    // A link to someone is as good as their ID.
    let id = match matrix_link(&words) {
        Some((target, _)) => target,
        None => words.clone(),
    };
    let whole = id.starts_with('@') && id.split_once(':').is_some_and(|(_, s)| !s.is_empty());
    this.busy();
    let this = this.clone();
    glib::spawn_future_local(async move {
        let rooms = this.account().rooms.clone();
        let wanted = id.clone();
        let found = run(async move { rooms.find_people(&wanted).await }).await;
        if this.turn.get() != turn {
            return;
        }
        this.clear();
        let me = this.account().user_id.clone();
        let (mut people, error) = match found {
            Ok(people) => (people, String::new()),
            Err(e) => (vec![], client::explain(&e)),
        };
        people.retain(|p| text(p, "id") != me);
        // Not everyone lets themselves be found.
        if whole && !people.iter().any(|p| text(p, "id") == id) {
            let name = id.trim_start_matches('@').split(':').next();
            let person = [("id", id.as_str()), ("name", name.unwrap_or(&id))];
            let person = person.map(|(k, v)| {
                let v = adw::glib::GString::from(v).to_string();
                (
                    k.to_owned(),
                    zbus::zvariant::Value::from(v).try_into().unwrap(),
                )
            });
            people.insert(0, person.into_iter().collect());
        }
        let none = people.is_empty();
        for person in people {
            let id = text(&person, "id");
            this.add(person, &id);
        }
        this.say(&match (none, error.is_empty()) {
            (false, _) => String::new(),
            (true, false) => error,
            (true, true) => {
                gettext("Nobody found. Not everyone can be found by name: ask for their Matrix ID.")
            }
        });
    });
}

/// Finds a public room, or the one at an address, to look at and join.
pub fn join_room(window: &Rc<Window>, address: &str) {
    let this = Explorer::new(
        window,
        &gettext("Join Room"),
        &gettext("Name or address, like #room:example.org"),
        None,
    );
    // Other servers have other rooms to offer.
    let entry = gtk::Entry::builder()
        .placeholder_text("example.org")
        .input_hints(gtk::InputHints::NO_SPELLCHECK | gtk::InputHints::LOWERCASE)
        .build();
    let label = gtk::Label::builder()
        .label(gettext("Look for rooms on another server"))
        .wrap(true)
        .max_width_chars(24)
        .build();
    let body = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .margin_top(6)
        .margin_bottom(6)
        .margin_start(6)
        .margin_end(6)
        .build();
    body.append(&label);
    body.append(&entry);
    let popover = gtk::Popover::builder().child(&body).build();
    let server = gtk::MenuButton::builder()
        .icon_name("network-server-symbolic")
        .tooltip_text(gettext("Server"))
        .popover(&popover)
        .build();
    this.header.pack_start(&server);
    let weak = Rc::downgrade(&this);
    popover.connect_closed(move |_| {
        let Some(this) = weak.upgrade() else { return };
        let server = entry.text().trim().to_owned();
        if *this.server.borrow() != server {
            this.server.replace(server);
            find_rooms(&this, false);
        }
    });
    if let Some(entry) = body.last_child().and_downcast::<gtk::Entry>() {
        entry.connect_activate(move |_| popover.popdown());
    }
    let weak = Rc::downgrade(&this);
    this.search.connect_search_changed(move |_| {
        if let Some(this) = weak.upgrade() {
            find_rooms(&this, false);
        }
    });
    let weak = Rc::downgrade(&this);
    this.more.connect_clicked(move |_| {
        if let Some(this) = weak.upgrade() {
            find_rooms(&this, true);
        }
    });
    let weak = Rc::downgrade(&this);
    this.list.connect_row_activated(move |_, row| {
        let Some(this) = weak.upgrade() else { return };
        let room = this.found.borrow().get(row.index() as usize).cloned();
        if let Some(room) = room {
            // Its ID alone doesn't say where it can be found.
            let way = match text(&room, "address") {
                a if a.is_empty() => text(&room, "id"),
                a => a,
            };
            show_room(&this, &room, &way);
        }
    });
    this.search.set_text(address);
    find_rooms(&this, false);
    this.dialog.present(Some(&window.window));
}

/// The rooms in a space, to open or join, and for those who may to add to.
pub fn space_rooms(window: &Rc<Window>, account: &Rc<Account>, space: &Dict) {
    let this = Explorer::new(
        window,
        &text(space, "name"),
        &gettext("Name"),
        Some(account),
    );
    let inside = Rc::new(Inside {
        explorer: Rc::downgrade(&this),
        account: account.clone(),
        space: RefCell::new(space.clone_dict()),
        button: gtk::MenuButton::builder()
            .icon_name("list-add-symbolic")
            .tooltip_text(gettext("Add"))
            .visible(flag(space, "can-fill"))
            .build(),
        rooms: RefCell::default(),
    });
    let shown = inside.clone();
    this.search.connect_search_changed(move |_| shown.show());
    let weak = Rc::downgrade(&this);
    this.list.connect_row_activated(move |_, row| {
        let Some(this) = weak.upgrade() else { return };
        let room = this.found.borrow().get(row.index() as usize).cloned();
        if let Some(room) = room {
            if flag(&room, "joined") {
                this.go_to(&text(&room, "id"));
            } else {
                show_room(&this, &room, &text(&room, "link"));
            }
        }
    });
    let menu = gio::Menu::new();
    menu.append(Some(&gettext("_Add Rooms…")), Some("space.add"));
    menu.append(Some(&gettext("_New Room…")), Some("space.new"));
    inside.button.set_menu_model(Some(&menu));
    this.header.pack_start(&inside.button);
    let actions = gio::SimpleActionGroup::new();
    let add = gio::SimpleAction::new("add", None);
    let i = inside.clone();
    add.connect_activate(move |_, _| i.choose());
    actions.add_action(&add);
    let new = gio::SimpleAction::new("new", None);
    let i = inside.clone();
    new.connect_activate(move |_, _| {
        if let Some(this) = i.explorer.upgrade() {
            this.dialog.close();
            let space = (i.account.clone(), i.space.borrow().clone_dict());
            crate::dialogs::new_room(&this.window, Some(space));
        }
    });
    actions.add_action(&new);
    this.dialog.insert_action_group("space", Some(&actions));
    inside.load();
    window.inside.replace(Rc::downgrade(&inside));
    this.dialog.present(Some(&window.window));
}

/// What a space's dialog lists.
pub struct Inside {
    explorer: Weak<Explorer>,
    account: Rc<Account>,
    space: RefCell<Dict>,
    /// To add rooms with.
    button: gtk::MenuButton,
    rooms: RefCell<Vec<Dict>>,
}

impl Inside {
    /// Something about the space has changed.
    pub fn set_space(self: &Rc<Self>, account: &Rc<Account>, space: &Dict) {
        let same = Rc::ptr_eq(account, &self.account)
            && text(&self.space.borrow(), "id") == text(space, "id");
        let Some(this) = self.explorer.upgrade().filter(|_| same) else {
            return;
        };
        let before = self.space.replace(space.clone_dict());
        let name = text(space, "name");
        this.dialog.set_title(&name);
        if let Some(page) = this.pages.find_page("list") {
            page.set_title(&name);
        }
        let may = flag(space, "can-fill");
        if self.button.get_visible() != may {
            self.button.set_visible(may);
            self.show();
        }
        if children(&before) != children(space) {
            self.load();
        }
    }

    fn load(self: &Rc<Self>) {
        let Some(this) = self.explorer.upgrade() else {
            return;
        };
        this.clear();
        this.busy();
        let turn = this.begin();
        let (inside, rooms) = (self.clone(), self.account.rooms.clone());
        let id = text(&self.space.borrow(), "id");
        glib::spawn_future_local(async move {
            let found = run(async move { rooms.get_space_rooms(&id).await }).await;
            if this.turn.get() != turn {
                return;
            }
            match found {
                Ok(found) => {
                    inside.rooms.replace(found);
                    inside.show();
                }
                Err(e) => this.say(&client::explain(&e)),
            }
        });
    }

    fn show(self: &Rc<Self>) {
        let Some(this) = self.explorer.upgrade() else {
            return;
        };
        let words = this.search.text().trim().to_lowercase();
        this.clear();
        let mut none = true;
        for room in self.rooms.borrow().iter() {
            if !text(room, "name").to_lowercase().contains(&words) {
                continue;
            }
            let about = match (flag(room, "joined"), flag(room, "space")) {
                (true, _) => gettext("Joined"),
                (_, true) => gettext("Space"),
                _ => members(room),
            };
            let row = this.add(room.clone_dict(), &about);
            none = false;
            if self.button.get_visible() {
                let button = gtk::Button::builder()
                    .icon_name("list-remove-symbolic")
                    .tooltip_text(gettext("Take Out of This Space"))
                    .valign(gtk::Align::Center)
                    .css_classes(["flat"])
                    .build();
                let (inside, room) = (Rc::downgrade(self), room.clone_dict());
                button.connect_clicked(move |_| {
                    if let Some(inside) = inside.upgrade() {
                        inside.take_out(&room);
                    }
                });
                row.add_suffix(&button);
            }
        }
        this.say(&if !none {
            String::new()
        } else if words.is_empty() && self.button.get_visible() {
            gettext("No rooms here yet. Add some with the plus button.")
        } else {
            gettext("No rooms here")
        });
    }

    /// Asks first.
    fn take_out(self: &Rc<Self>, room: &Dict) {
        let Some(this) = self.explorer.upgrade() else {
            return;
        };
        let ask = adw::AlertDialog::new(
            Some(&fill(
                &gettext("Take {room} Out of This Space?"),
                &[("room", &text(room, "name"))],
            )),
            Some(&gettext(
                "The room stays, and so does everyone in it. You can add it again.",
            )),
        );
        ask.add_responses(&[
            ("cancel", &gettext("_Cancel")),
            ("take", &gettext("_Take Out")),
        ]);
        ask.set_response_appearance("take", adw::ResponseAppearance::Destructive);
        let (inside, room) = (self.clone(), text(room, "id"));
        ask.connect_response(Some("take"), move |_, _| {
            let (inside, room) = (inside.clone(), room.clone());
            glib::spawn_future_local(async move {
                let (rooms, space) = (
                    inside.account.rooms.clone(),
                    text(&inside.space.borrow(), "id"),
                );
                let id = room.clone();
                let done = run(async move { rooms.remove_from_space(&space, &id).await }).await;
                match done {
                    Ok(()) => {
                        inside.rooms.borrow_mut().retain(|r| text(r, "id") != room);
                        inside.show();
                    }
                    Err(e) => inside.fail(&e),
                }
            });
        });
        ask.present(Some(&this.dialog));
    }

    fn fail(&self, e: &zbus::Error) {
        if let Some(this) = self.explorer.upgrade() {
            let said = adw::AlertDialog::new(
                Some(&gettext("Can’t Change This Space")),
                Some(&client::explain(e)),
            );
            said.add_response("close", &gettext("_Close"));
            said.present(Some(&this.dialog));
        }
    }

    /// A page to choose which of the user's rooms to add.
    fn choose(self: &Rc<Self>) {
        let Some(this) = self.explorer.upgrade() else {
            return;
        };
        let here: HashSet<String> = self.rooms.borrow().iter().map(|r| text(r, "id")).collect();
        let mut rooms = this.window.rooms_of(&self.account);
        rooms.retain(|r| !flag(r, "direct") && !here.contains(&text(r, "id")));
        let group = adw::PreferencesGroup::new();
        if rooms.is_empty() {
            group.set_description(Some(&gettext("All of your rooms are here already.")));
        }
        let add = gtk::Button::builder()
            .label(gettext("_Add"))
            .use_underline(true)
            .css_classes(["suggested-action"])
            .sensitive(false)
            .build();
        let mut checks = Vec::new();
        for room in &rooms {
            let name = text(room, "name");
            let check = gtk::CheckButton::builder()
                .valign(gtk::Align::Center)
                .build();
            let row = adw::ActionRow::builder()
                .title(glib::markup_escape_text(&name))
                .title_lines(1)
                .activatable_widget(&check)
                .build();
            let avatar = adw::Avatar::new(32, Some(&name), true);
            load_avatar(&avatar, &self.account.proxy, &text(room, "avatar"));
            row.add_prefix(&avatar);
            row.add_suffix(&check);
            group.add(&row);
            checks.push((check, text(room, "id")));
        }
        let checks = Rc::new(checks);
        for (check, _) in checks.iter() {
            let (all, add) = (Rc::downgrade(&checks), add.clone());
            check.connect_toggled(move |_| {
                let any = all
                    .upgrade()
                    .is_some_and(|a| a.iter().any(|c| c.0.is_active()));
                add.set_sensitive(any);
            });
        }
        let page = adw::PreferencesPage::new();
        page.add(&group);
        let header = adw::HeaderBar::builder()
            .show_end_title_buttons(false)
            .build();
        header.pack_end(&add);
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.set_content(Some(&page));
        let weak = Rc::downgrade(self);
        add.connect_clicked(move |add| {
            let Some(inside) = weak.upgrade() else { return };
            let chosen: Vec<String> = checks
                .iter()
                .filter(|(check, _)| check.is_active())
                .map(|(_, id)| id.clone())
                .collect();
            add.set_sensitive(false);
            page.set_sensitive(false);
            let (rooms, space) = (
                inside.account.rooms.clone(),
                text(&inside.space.borrow(), "id"),
            );
            glib::spawn_future_local(async move {
                let done = run(async move {
                    for room in chosen {
                        rooms.add_to_space(&space, &room).await?;
                    }
                    Ok(())
                });
                let done: zbus::Result<()> = done.await;
                if let Some(this) = inside.explorer.upgrade() {
                    this.pages.pop();
                }
                inside.load();
                if let Err(e) = done {
                    inside.fail(&e);
                }
            });
        });
        this.push(&view, &gettext("Add Rooms"));
    }
}

/// `more`: the ones after those in the list.
fn find_rooms(this: &Rc<Explorer>, more: bool) {
    let turn = this.begin();
    let words = this.search.text().trim().to_owned();
    let address = words.starts_with(['#', '!']) || matrix_link(&words).is_some();
    if address && words.starts_with('#') && !words.contains(':') {
        this.clear();
        this.say(&gettext(
            "An address has a server at the end, like #room:example.org.",
        ));
        return;
    }
    this.busy();
    let this = this.clone();
    glib::spawn_future_local(async move {
        let rooms = this.account().rooms.clone();
        if address {
            let way = words.clone();
            let found = run(async move { rooms.look_at_room(&way).await }).await;
            if this.turn.get() != turn {
                return;
            }
            this.clear();
            let known = found.is_ok();
            let room = found.unwrap_or_else(|_| {
                // Some rooms say nothing of themselves to those outside.
                let name = matrix_link(&words).map_or(words.clone(), |(target, _)| target);
                let value = zbus::zvariant::Value::from(name).try_into();
                value
                    .map(|v| [("name".to_owned(), v)].into())
                    .unwrap_or_default()
            });
            let subtitle = if known {
                about(&room)
            } else {
                gettext("Nothing is known about this room")
            };
            this.add(room.clone(), &subtitle);
            this.say("");
            show_room(&this, &room, &words);
            return;
        }
        let (server, next) = (this.server.borrow().clone(), this.next.borrow().clone());
        let next = if more { next } else { String::new() };
        let found = run(async move { rooms.find_rooms(&words, &server, &next).await }).await;
        if this.turn.get() != turn {
            return;
        }
        if !more {
            this.clear();
        }
        match found {
            Ok((found, next)) => {
                this.more.set_visible(!next.is_empty());
                this.next.replace(next);
                for room in found {
                    let subtitle = about(&room);
                    this.add(room, &subtitle);
                }
                let none = this.found.borrow().is_empty();
                this.say(&if none {
                    gettext("No public rooms found. If you know a room’s address, enter it above.")
                } else {
                    String::new()
                });
            }
            Err(e) => this.say(&client::explain(&e)),
        }
    });
}

fn members(room: &Dict) -> String {
    let n = number(room, "members");
    let n = u32::try_from(n).unwrap_or(u32::MAX);
    fill(
        &ngettext("{count} member", "{count} members", n),
        &[("count", &n.to_string())],
    )
}

/// How big a room is, and what it's about, on two lines.
fn about(room: &Dict) -> String {
    let topic = text(room, "topic");
    let topic = topic.split_whitespace().collect::<Vec<_>>().join(" ");
    match topic.as_str() {
        "" => members(room),
        topic => format!("{} · {topic}", members(room)),
    }
}

/// A page about a room, with a button to join it. `way`: how to get there.
fn show_room(this: &Rc<Explorer>, room: &Dict, way: &str) {
    let name = text(room, "name");
    let body = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(12)
        .margin_bottom(24)
        .margin_start(18)
        .margin_end(18)
        .build();
    let avatar = adw::Avatar::new(96, Some(&name), true);
    load_avatar(&avatar, &this.account().proxy, &text(room, "avatar"));
    body.append(&avatar);
    let label = |text: &str, classes: &[&str]| {
        gtk::Label::builder()
            .label(text)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .justify(gtk::Justification::Center)
            .css_classes(classes.to_vec())
            .build()
    };
    body.append(&label(&name, &["title-2"]));
    let address = text(room, "address");
    if !address.is_empty() && address != name {
        body.append(&label(&address, &["dim-label"]));
    }
    if number(room, "members") > 0 {
        body.append(&label(&members(room), &["dim-label"]));
    }
    let topic = text(room, "topic");
    if !topic.is_empty() {
        body.append(&label(&topic, &[]));
    }
    let rule = text(room, "join");
    let joined = flag(room, "joined");
    let button = gtk::Button::builder()
        .use_underline(true)
        .css_classes(["pill", "suggested-action"])
        .halign(gtk::Align::Center)
        .margin_top(12)
        .build();
    let knocks = !joined && rule == "knock";
    button.set_label(&if joined {
        gettext("_Open")
    } else if knocks {
        gettext("_Ask to Join")
    } else {
        gettext("_Join")
    });
    let reason = adw::EntryRow::builder()
        .title(gettext("Message, if you like"))
        .build();
    if knocks {
        body.append(&label(
            &gettext("Someone in the room has to let you in."),
            &["dim-label"],
        ));
        let group = adw::PreferencesGroup::new();
        group.add(&reason);
        body.append(&group);
    } else if !joined && rule == "invite" {
        body.append(&label(
            &gettext("Only people with an invitation can join."),
            &["dim-label"],
        ));
    }
    let error = label("", &["error"]);
    error.set_visible(false);
    body.append(&error);
    body.append(&button);
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(
        &gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&body)
            .build(),
    ));
    let (weak, id, way) = (Rc::downgrade(this), text(room, "id"), way.to_owned());
    button.connect_clicked(move |button| {
        let Some(this) = weak.upgrade() else { return };
        if joined {
            this.go_to(&id);
            return;
        }
        button.set_sensitive(false);
        error.set_visible(false);
        let rooms = this.account().rooms.clone();
        let (way, why) = (way.clone(), reason.text().to_string());
        let (button, error) = (button.clone(), error.clone());
        glib::spawn_future_local(async move {
            let done = run(async move {
                if knocks {
                    return rooms.knock(&way, &why).await.map(|()| None);
                }
                rooms.join_room(&way).await.map(Some)
            });
            match done.await {
                Ok(Some(room)) => this.go_to(&room),
                Ok(None) => {
                    this.dialog.close();
                    this.window
                        .toast(&gettext("Asked to join: you’ll be invited if they agree"));
                }
                Err(e) => {
                    error.set_label(&client::explain(&e));
                    error.set_visible(true);
                    button.set_sensitive(true);
                }
            }
        });
    });
    this.push(&view, &name);
    // Not in the message, which would bring up a keyboard on a phone.
    button.grab_focus();
}
