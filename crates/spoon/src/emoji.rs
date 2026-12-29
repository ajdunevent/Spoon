//! The user's own emoji and stickers, and those of their rooms: pages in the
//! preferences of an account.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;

use adw::prelude::*;
use adw::{gio, glib, gtk};
use spoon_dbus::Pack;

use crate::chat::Chat;
use crate::i18n::{fill, gettext, ngettext};
use crate::profile::subpage;
use crate::util::{flag, load_picture, plain_row, spinner, text};
use crate::window::{Account, Window};

fn group(title: String) -> adw::PreferencesGroup {
    adw::PreferencesGroup::builder().title(title).build()
}

fn count(n: usize) -> String {
    let n = u32::try_from(n).unwrap_or(u32::MAX);
    let text = ngettext("{n} picture", "{n} pictures", n);
    fill(&text, &[("n", &n.to_string())])
}

struct Page {
    window: Rc<Window>,
    account: Rc<Account>,
    dialog: glib::WeakRef<adw::PreferencesDialog>,
    place: gtk::Label,
    in_account: adw::SwitchRow,
    mine: adw::PreferencesGroup,
    list: RefCell<Vec<gtk::Widget>>,
    theirs: adw::PreferencesGroup,
    switches: RefCell<Vec<gtk::Widget>>,
    /// The room or space they're in, or "", and its name.
    room: RefCell<(String, String)>,
    pictures: RefCell<Vec<(String, String)>>,
    packs: RefCell<Vec<Pack>>,
    /// While switches follow what the daemon says.
    following: Cell<bool>,
}

pub fn show(window: &Rc<Window>, account: &Rc<Account>, dialog: &adw::PreferencesDialog) {
    let own = group(gettext("My Emoji"));
    own.set_description(Some(&gettext(
        "Matrix keeps custom emoji and stickers in a room or space.",
    )));
    let place_row = plain_row(&gettext("Room or Space"));
    let place = gtk::Label::builder()
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .max_width_chars(16)
        .css_classes(["dim-label"])
        .build();
    place_row.add_suffix(&place);
    place_row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    own.add(&place_row);
    let in_account = adw::SwitchRow::builder()
        .title(gettext("Keep in My Account"))
        .subtitle(gettext(
            "Not part of the Matrix standard, but some apps look for them there",
        ))
        .build();
    own.add(&in_account);
    let mine = adw::PreferencesGroup::new();
    mine.set_visible(false);
    let reactions = group(gettext("Reactions"));
    let react = adw::SwitchRow::builder()
        .title(gettext("Use in Reactions"))
        .subtitle(gettext(
            "Not part of the Matrix standard. Some apps will show a line of text instead.",
        ))
        .sensitive(false)
        .build();
    reactions.add(&react);
    let theirs = group(gettext("From Your Rooms"));
    theirs.set_description(Some(&gettext("Turn one on to use it in all your chats.")));
    theirs.set_visible(false);
    let page = Rc::new(Page {
        window: window.clone(),
        account: account.clone(),
        dialog: dialog.downgrade(),
        place,
        in_account: in_account.clone(),
        mine: mine.clone(),
        list: RefCell::default(),
        theirs: theirs.clone(),
        switches: RefCell::default(),
        room: RefCell::default(),
        pictures: RefCell::default(),
        packs: RefCell::default(),
        following: Cell::new(false),
    });
    in_account.set_sensitive(false);
    let weak = Rc::downgrade(&page);
    in_account.connect_active_notify(move |row| {
        if let Some(this) = weak.upgrade().filter(|t| !t.following.get()) {
            this.set_in_account(row.is_active());
        }
    });
    let weak = Rc::downgrade(&page);
    place_row.connect_activated(move |_| {
        if let Some(this) = weak.upgrade() {
            this.choose_place();
        }
    });
    // This is also what keeps the page.
    let this = page.clone();
    let shown = move || this.refresh();
    account.emoji_shown.replace(Some(Box::new(shown)));
    let a = account.clone();
    dialog.connect_closed(move |_| {
        a.emoji_shown.take();
    });
    let (rooms, w, a) = (account.rooms.clone(), window.clone(), account.clone());
    glib::spawn_future_local(async move {
        let known = rooms.clone();
        let on = w.try_call(async move { known.get_emoji_reactions().await });
        let Some(on) = on.await else { return };
        react.set_active(on);
        react.set_sensitive(true);
        react.connect_active_notify(move |row| {
            let (w, rooms, on) = (w.clone(), rooms.clone(), row.is_active());
            a.picture_reactions.set(on);
            glib::spawn_future_local(async move {
                w.try_call(async move { rooms.set_emoji_reactions(on).await })
                    .await;
            });
        });
    });
    page.refresh();
    let title = gettext("Emoji and Stickers");
    subpage(dialog, &title, &[&own, &mine, &reactions, &theirs]);
}

impl Page {
    fn refresh(self: &Rc<Self>) {
        let this = self.clone();
        glib::spawn_future_local(async move {
            let rooms = this.account.rooms.clone();
            let got = this
                .window
                .try_call(async move { Ok((rooms.get_emoji().await?, rooms.list_packs().await?)) });
            let Some((own, packs)) = got.await else {
                return;
            };
            let pictures: Vec<(String, String)> = own
                .get("pictures")
                .and_then(|v| v.try_clone().ok()?.try_into().ok())
                .unwrap_or_default();
            let (room, name) = (text(&own, "room"), text(&own, "name"));
            let in_account = flag(&own, "account");
            this.place.set_label(&if !room.is_empty() {
                name.clone()
            } else if in_account {
                gettext("None")
            } else {
                gettext("Choose…")
            });
            this.following.set(true);
            this.in_account.set_active(in_account);
            this.following.set(false);
            this.in_account.set_sensitive(true);
            let kept = in_account || !room.is_empty();
            this.room.replace((room, name));
            this.fill_mine(pictures, kept);
            this.fill_theirs(packs);
        });
    }

    fn fill_mine(self: &Rc<Self>, pictures: Vec<(String, String)>, kept: bool) {
        self.mine.set_visible(kept);
        let same = *self.pictures.borrow() == pictures && !self.list.borrow().is_empty();
        if same {
            return;
        }
        let mut list = self.list.borrow_mut();
        for row in list.drain(..) {
            self.mine.remove(&row);
        }
        for (name, uri) in &pictures {
            let (row, remove) = picture_row(&self.account, name, uri);
            let (weak, name) = (Rc::downgrade(self), name.clone());
            remove.connect_clicked(move |button| {
                let Some(this) = weak.upgrade() else { return };
                button.set_sensitive(false);
                let (name, button) = (name.clone(), button.clone());
                glib::spawn_future_local(async move {
                    let rooms = this.account.rooms.clone();
                    let done = this
                        .window
                        .try_call(async move { rooms.remove_emoji(&name).await })
                        .await;
                    button.set_sensitive(done.is_none());
                    this.refresh();
                });
            });
            self.mine.add(&row);
            list.push(row.upcast());
        }
        let add = add_row();
        let weak = Rc::downgrade(self);
        add.connect_activated(move |_| {
            let Some(this) = weak.upgrade() else { return };
            glib::spawn_future_local(async move {
                let file = choose_file(&this.window).await;
                let (Some(file), Some(dialog)) = (file, this.dialog.upgrade()) else {
                    return;
                };
                let (window, rooms) = (this.window.clone(), this.account.rooms.clone());
                let add = move |name: String, path: String| {
                    let rooms = rooms.clone();
                    async move { rooms.add_emoji(&name, &path).await }
                };
                show_add(&window, &dialog, file, add, move || this.refresh());
            });
        });
        self.mine.add(&add);
        list.push(add.upcast());
        self.pictures.replace(pictures);
    }

    fn fill_theirs(self: &Rc<Self>, packs: Vec<Pack>) {
        self.theirs.set_visible(!packs.is_empty());
        if *self.packs.borrow() == packs {
            return;
        }
        let mut switches = self.switches.borrow_mut();
        for row in switches.drain(..) {
            self.theirs.remove(&row);
        }
        for pack in &packs {
            let row = adw::SwitchRow::builder()
                .title(&pack.name)
                .use_markup(false)
                .subtitle(count(pack.pictures.len()))
                .active(pack.everywhere)
                .build();
            let (weak, room, key) = (Rc::downgrade(self), pack.room.clone(), pack.key.clone());
            row.connect_active_notify(move |row| {
                let Some(this) = weak.upgrade() else { return };
                let (room, key, on) = (room.clone(), key.clone(), row.is_active());
                // It stays as it's set here, whatever comes in between.
                for pack in &mut *this.packs.borrow_mut() {
                    if pack.room == room && pack.key == key {
                        pack.everywhere = on;
                    }
                }
                glib::spawn_future_local(async move {
                    let rooms = this.account.rooms.clone();
                    let call = async move { rooms.set_pack_everywhere(&room, &key, on).await };
                    this.window.try_call(call).await;
                });
            });
            self.theirs.add(&row);
            switches.push(row.upcast());
        }
        self.packs.replace(packs);
    }

    /// Whether to go on with taking them out of the last place they're in.
    async fn sure(&self, only: &str) -> bool {
        let n = self.pictures.borrow().len();
        if n == 0 {
            return true;
        }
        let ask = adw::AlertDialog::new(
            Some(&gettext("Delete My Emoji?")),
            Some(&format!(
                "{only}\n\n{}",
                gettext("Messages you’ve sent keep theirs.")
            )),
        );
        ask.add_responses(&[
            ("cancel", &gettext("_Cancel")),
            ("delete", &gettext("_Delete")),
        ]);
        ask.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
        ask.choose_future(Some(&self.window.window)).await == "delete"
    }

    fn set_in_account(self: &Rc<Self>, on: bool) {
        let this = self.clone();
        this.in_account.set_sensitive(false);
        glib::spawn_future_local(async move {
            if !on && this.room.borrow().0.is_empty() {
                let n = u32::try_from(this.pictures.borrow().len()).unwrap_or(u32::MAX);
                let only = ngettext(
                    "Your account is the only place this picture is kept. Turning this off deletes it.",
                    "Your account is the only place these {n} pictures are kept. Turning this off deletes them.",
                    n,
                );
                if !this.sure(&fill(&only, &[("n", &n.to_string())])).await {
                    this.refresh();
                    return;
                }
            }
            let rooms = this.account.rooms.clone();
            this.window
                .try_call(async move { rooms.set_emoji_in_account(on).await })
                .await;
            this.refresh();
        });
    }

    /// Goes back to this page once they're somewhere else.
    async fn moved(
        self: &Rc<Self>,
        pages: usize,
        call: impl Future<Output = zbus::Result<()>> + Send + 'static,
    ) -> bool {
        let done = self.window.try_call(call).await.is_some();
        if done && let Some(dialog) = self.dialog.upgrade() {
            for _ in 0..pages {
                dialog.pop_subpage();
            }
        }
        self.refresh();
        done
    }

    fn choose_place(self: &Rc<Self>) {
        let this = self.clone();
        glib::spawn_future_local(async move {
            let rooms = this.account.rooms.clone();
            let places = this
                .window
                .try_call(async move { rooms.list_emoji_places().await });
            let (Some(places), Some(dialog)) = (places.await, this.dialog.upgrade()) else {
                return;
            };
            let list = adw::PreferencesGroup::new();
            list.set_description(Some(&gettext(
                "Everyone in a room or space can use the pictures you keep there.",
            )));
            let current = this.room.borrow().clone();
            let none = gtk::CheckButton::builder()
                .valign(gtk::Align::Center)
                .active(true)
                .build();
            let row = adw::ActionRow::builder()
                .title(gettext("None"))
                .activatable_widget(&none)
                .build();
            row.add_prefix(&none);
            list.add(&row);
            let kinds = [
                (
                    true,
                    gettext("Create Private Space"),
                    gettext("Suggested. Stays out of most chat lists."),
                ),
                (false, gettext("Create Private Room"), String::new()),
            ];
            let mut rows = Vec::new();
            for (space, title, subtitle) in kinds {
                let row = plain_row(&title);
                row.set_subtitle(&subtitle);
                // In line with the round buttons.
                let plus = gtk::Image::builder()
                    .icon_name("list-add-symbolic")
                    .margin_start(5)
                    .margin_end(5)
                    .build();
                row.add_prefix(&plus);
                row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
                let this = this.clone();
                row.connect_activated(move |_| this.show_make(space, &title));
                rows.push(row);
            }
            let mut choices = vec![(none.clone(), String::new())];
            let mut chosen = none.clone();
            for (id, name, space, people) in places {
                let people = match u32::try_from(people).unwrap_or(u32::MAX) {
                    0 | 1 => gettext("only you"),
                    n => fill(
                        &ngettext("{n} member", "{n} members", n),
                        &[("n", &n.to_string())],
                    ),
                };
                let kind = match space {
                    true => gettext("Space, {people}"),
                    false => gettext("Room, {people}"),
                };
                let check = gtk::CheckButton::builder()
                    .valign(gtk::Align::Center)
                    .group(&none)
                    .build();
                let row = adw::ActionRow::builder()
                    .title(&name)
                    .use_markup(false)
                    .title_lines(1)
                    .subtitle(fill(&kind, &[("people", &people)]))
                    .activatable_widget(&check)
                    .build();
                row.add_prefix(&check);
                if id == current.0 {
                    // Not somewhere far down.
                    check.set_active(true);
                    chosen = check.clone();
                    rows.insert(0, row);
                } else {
                    rows.push(row);
                }
                choices.push((check, id));
            }
            for row in &rows {
                list.add(row);
            }
            for (check, id) in choices {
                let (this, chosen, list) = (this.clone(), chosen.clone(), list.downgrade());
                check.connect_toggled(move |check| {
                    if !check.is_active() || this.room.borrow().0 == id {
                        return;
                    }
                    let Some(list) = list.upgrade() else { return };
                    list.set_sensitive(false);
                    let (this, id, chosen) = (this.clone(), id.clone(), chosen.clone());
                    glib::spawn_future_local(async move {
                        if !this.set_place(id).await {
                            chosen.set_active(true);
                        }
                        list.set_sensitive(true);
                    });
                });
            }
            subpage(&dialog, &gettext("Room or Space"), &[&list]);
        });
    }

    /// Keeps them in a room or space, or with "" in none. False if they stay.
    async fn set_place(self: &Rc<Self>, id: String) -> bool {
        if id.is_empty() && !self.in_account.is_active() {
            let n = u32::try_from(self.pictures.borrow().len()).unwrap_or(u32::MAX);
            let only = ngettext(
                "{name} is the only place this picture is kept. Choosing none deletes it.",
                "{name} is the only place these {n} pictures are kept. Choosing none deletes them.",
                n,
            );
            let name = self.room.borrow().1.clone();
            let only = fill(&only, &[("name", &name), ("n", &n.to_string())]);
            if !self.sure(&only).await {
                return false;
            }
        }
        let rooms = self.account.rooms.clone();
        self.moved(1, async move { rooms.set_emoji_place(&id).await })
            .await
    }

    /// Asks what to call a new room or space.
    fn show_make(self: &Rc<Self>, space: bool, title: &str) {
        let Some(dialog) = self.dialog.upgrade() else {
            return;
        };
        let group = adw::PreferencesGroup::new();
        let name = adw::EntryRow::builder()
            .title(gettext("Name"))
            .text(gettext("My Emoji"))
            .build();
        group.add(&name);
        let make = pill(&gettext("_Create"));
        group.add(&make);
        let b = make.clone();
        name.connect_changed(move |n| b.set_sensitive(!n.text().trim().is_empty()));
        let this = self.clone();
        make.connect_clicked(move |button| {
            let (this, name) = (this.clone(), name.text().to_string());
            let button = button.clone();
            let label = button.label();
            button.set_sensitive(false);
            button.set_child(Some(&spinner()));
            glib::spawn_future_local(async move {
                let rooms = this.account.rooms.clone();
                let call = async move { rooms.make_emoji_place(&name, space).await.map(|_| ()) };
                if !this.moved(2, call).await {
                    button.set_label(&label.unwrap_or_default());
                    button.set_use_underline(true);
                    button.set_sensitive(true);
                }
            });
        });
        subpage(&dialog, title, &[&group]);
    }
}

/// Shows a picture and asks for its name. `add_it` gets that and the path.
fn show_add<Fut>(
    window: &Rc<Window>,
    dialog: &adw::PreferencesDialog,
    file: gio::File,
    add_it: impl Fn(String, String) -> Fut + 'static,
    then: impl Fn() + 'static,
) where
    Fut: Future<Output = zbus::Result<String>> + Send + 'static,
{
    let picture = gtk::Picture::builder()
        .content_fit(gtk::ContentFit::ScaleDown)
        .height_request(144)
        .build();
    let another = gtk::Button::builder()
        .label(gettext("_Choose Another…"))
        .use_underline(true)
        .halign(gtk::Align::Center)
        .css_classes(["pill"])
        .build();
    let above = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(18)
        .build();
    let clamp = adw::Clamp::builder()
        .maximum_size(200)
        .child(&picture)
        .build();
    above.append(&clamp);
    above.append(&another);
    let top = adw::PreferencesGroup::new();
    top.add(&above);
    let group = adw::PreferencesGroup::new();
    let name = adw::EntryRow::builder().title(gettext("Name")).build();
    group.add(&name);
    let hint = gtk::Label::builder()
        .label(gettext(
            "Letters without accents, digits, “-” and “_”, without spaces",
        ))
        .wrap(true)
        .xalign(0.0)
        .margin_top(6)
        .margin_start(12)
        .margin_end(12)
        .css_classes(["caption", "dim-label"])
        .visible(false)
        .build();
    group.add(&hint);
    let add = pill(&gettext("_Add"));
    group.add(&add);
    let b = add.clone();
    name.connect_changed(move |name| {
        let name = name.text();
        b.set_sensitive(is_name(&name));
        hint.set_visible(!name.is_empty() && !is_name(&name));
    });
    add.set_sensitive(false);
    let chosen = Rc::new(RefCell::new(None));
    let take = {
        let (picture, name, chosen) = (picture.clone(), name.clone(), chosen.clone());
        move |file: gio::File| {
            picture.set_file(Some(&file));
            let path = file.path();
            name.set_text(&path.as_deref().map(name_of).unwrap_or_default());
            chosen.replace(path);
        }
    };
    take(file);
    let w = window.clone();
    another.connect_clicked(move |_| {
        let (window, take) = (w.clone(), take.clone());
        glib::spawn_future_local(async move {
            if let Some(file) = choose_file(&window).await {
                take(file);
            }
        });
    });
    let (w, d) = (window.clone(), dialog.downgrade());
    let then = Rc::new(then);
    add.connect_clicked(move |button| {
        let Some(path) = chosen.borrow().clone() else {
            return;
        };
        let (w, d, button, then) = (w.clone(), d.clone(), button.clone(), then.clone());
        let path = path.to_string_lossy().into_owned();
        let call = add_it(name.text().to_string(), path);
        button.set_sensitive(false);
        glib::spawn_future_local(async move {
            if w.try_call(call).await.is_some()
                && let Some(d) = d.upgrade()
            {
                d.pop_subpage();
            }
            button.set_sensitive(true);
            then();
        });
    });
    subpage(dialog, &gettext("Add Picture"), &[&top, &group]);
}

/// A picture and its name, and a button to remove it.
fn picture_row(account: &Rc<Account>, name: &str, uri: &str) -> (adw::ActionRow, gtk::Button) {
    let row = adw::ActionRow::builder()
        .title(format!(":{name}:"))
        .use_markup(false)
        .title_lines(1)
        .build();
    let image = gtk::Image::builder().pixel_size(28).build();
    row.add_prefix(&image);
    load_picture(&account.proxy, uri, move |p| {
        image.set_paintable(p.as_ref())
    });
    let remove = gtk::Button::builder()
        .icon_name("window-close-symbolic")
        .tooltip_text(gettext("Remove"))
        .valign(gtk::Align::Center)
        .css_classes(["flat", "circular"])
        .build();
    row.add_suffix(&remove);
    (row, remove)
}

fn add_row() -> adw::ActionRow {
    let row = plain_row(&gettext("Add Picture…"));
    row.add_suffix(&gtk::Image::from_icon_name("list-add-symbolic"));
    row
}

/// The emoji and stickers of a room, for everyone in it.
pub fn show_room(chat: &Rc<Chat>, dialog: &adw::PreferencesDialog, may: bool) {
    let page = adw::PreferencesPage::new();
    let (view, space) = (adw::ToolbarView::new(), flag(&chat.room(), "space"));
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(&page));
    let shown = Rc::new(RefCell::new(Vec::new()));
    fill_room(chat, dialog, &page, &shown, may, space);
    // Changes show once the server has told of them.
    let (c, d, p) = (Rc::downgrade(chat), dialog.downgrade(), page.downgrade());
    let again = move || {
        if let (Some(chat), Some(dialog), Some(page)) = (c.upgrade(), d.upgrade(), p.upgrade()) {
            fill_room(&chat, &dialog, &page, &shown, may, space);
        }
    };
    chat.account.emoji_shown.replace(Some(Box::new(again)));
    let account = chat.account.clone();
    dialog.connect_closed(move |_| {
        account.emoji_shown.take();
    });
    let title = gettext("Emoji and Stickers");
    dialog.push_subpage(&adw::NavigationPage::new(&view, &title));
}

type Groups = Rc<RefCell<Vec<adw::PreferencesGroup>>>;

/// Shows them as they are now.
fn fill_room(
    chat: &Rc<Chat>,
    dialog: &adw::PreferencesDialog,
    page: &adw::PreferencesPage,
    shown: &Groups,
    may: bool,
    space: bool,
) {
    let (Some(proxy), Some(window)) = (chat.proxy(), chat.window()) else {
        return;
    };
    let (weak, dialog, page) = (Rc::downgrade(chat), dialog.downgrade(), page.downgrade());
    let (account, shown) = (chat.account.clone(), shown.clone());
    let again = {
        let (dialog, page, shown) = (dialog.clone(), page.clone(), shown.clone());
        Rc::new(move || {
            if let (Some(chat), Some(dialog), Some(page)) =
                (weak.upgrade(), dialog.upgrade(), page.upgrade())
            {
                fill_room(&chat, &dialog, &page, &shown, may, space);
            }
        })
    };
    glib::spawn_future_local(async move {
        let p = proxy.clone();
        let packs = window.try_call(async move { p.list_own_packs().await });
        let (Some(mut packs), Some(page)) = (packs.await, page.upgrade()) else {
            return;
        };
        // The one to add to is always there.
        let main = packs.iter().position(|p| p.key.is_empty());
        let main = main.map(|i| packs.remove(i));
        for group in shown.borrow_mut().drain(..) {
            page.remove(&group);
        }
        let own = adw::PreferencesGroup::new();
        own.set_description(Some(&match space {
            true => gettext("Everyone can use these in the rooms of this space."),
            false => gettext("Everyone in this room can use these here."),
        }));
        let mut all = vec![(own, main)];
        for pack in packs {
            let group = adw::PreferencesGroup::new();
            group.set_title(&glib::markup_escape_text(&pack.name));
            all.push((group, Some(pack)));
        }
        for (group, pack) in all {
            let key = pack.as_ref().map(|p| p.key.clone()).unwrap_or_default();
            // Someone's own: nobody else can change it.
            let may = may && !key.starts_with('@');
            for (name, uri) in pack.into_iter().flat_map(|p| p.pictures) {
                let (row, remove) = picture_row(&account, &name, &uri);
                remove.set_visible(may);
                let (window, proxy, again) = (window.clone(), proxy.clone(), again.clone());
                let key = key.clone();
                remove.connect_clicked(move |button| {
                    button.set_sensitive(false);
                    let (window, proxy, again) = (window.clone(), proxy.clone(), again.clone());
                    let (key, name, button) = (key.clone(), name.clone(), button.clone());
                    glib::spawn_future_local(async move {
                        let call = async move { proxy.remove_picture(&key, &name).await };
                        if window.try_call(call).await.is_some() {
                            again();
                        }
                        button.set_sensitive(true);
                    });
                });
                group.add(&row);
            }
            if may {
                let add = add_row();
                let (window, proxy, again) = (window.clone(), proxy.clone(), again.clone());
                let dialog = dialog.clone();
                add.connect_activated(move |_| {
                    let (window, proxy, again) = (window.clone(), proxy.clone(), again.clone());
                    let (dialog, key) = (dialog.clone(), key.clone());
                    glib::spawn_future_local(async move {
                        let file = choose_file(&window).await;
                        let (Some(file), Some(dialog)) = (file, dialog.upgrade()) else {
                            return;
                        };
                        let add = move |name: String, path: String| {
                            let (proxy, key) = (proxy.clone(), key.clone());
                            async move { proxy.add_picture(&key, &name, &path).await }
                        };
                        show_add(&window, &dialog, file, add, move || again());
                    });
                });
                group.add(&add);
            }
            page.add(&group);
            shown.borrow_mut().push(group);
        }
    });
}

fn pill(label: &str) -> gtk::Button {
    gtk::Button::builder()
        .label(label)
        .use_underline(true)
        .halign(gtk::Align::Center)
        .margin_top(18)
        .css_classes(["pill", "suggested-action"])
        .build()
}

async fn choose_file(window: &Rc<Window>) -> Option<gio::File> {
    let filter = gtk::FileFilter::new();
    filter.add_mime_type("image/*");
    let dialog = gtk::FileDialog::builder()
        .title(gettext("Choose Picture"))
        .default_filter(&filter)
        .build();
    let file = dialog.open_future(Some(&window.window)).await.ok()?;
    file.path().is_some().then_some(file)
}

/// As the standard has it.
fn is_name(name: &str) -> bool {
    let fine = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    (1..=100).contains(&name.len()) && name.chars().all(fine)
}

/// What a file's name makes of it.
fn name_of(path: &Path) -> String {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let fine = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    let parts = stem.split(|c: char| !fine(c)).filter(|p| !p.is_empty());
    let name = parts.collect::<Vec<_>>().join("_").to_lowercase();
    name.chars().take(40).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(name_of(Path::new("/a/Happy Cat (2).png")), "happy_cat_2");
        assert_eq!(name_of(Path::new("/a/été.png")), "t");
        assert!(is_name("leaf_ok-2") && !is_name("leaf ok") && !is_name(""));
    }
}
