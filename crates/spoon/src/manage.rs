//! Changing a room, and keeping order in it. What the user may not do isn't
//! offered.

use std::future::Future;
use std::rc::Rc;

use adw::prelude::*;
use adw::{glib, gtk};
use spoon_dbus::{Dict, RoomProxy};

use crate::chat::Chat;
use crate::client::run;
use crate::i18n::{fill, gettext};
use crate::people::{self, Person};
use crate::profile::{field, picture, subpage};
use crate::util::{flag, load_avatar, number, plain_row, text};
use crate::window::Window;

/// Whether there's anything about the room that the user may change.
pub fn may_edit(settings: &Dict) -> bool {
    ["name", "topic", "avatar", "address", "join", "history"]
        .iter()
        .any(|what| flag(settings, &format!("can-{what}")))
}

/// The page to change a room on.
pub fn edit(chat: &Rc<Chat>, dialog: &adw::PreferencesDialog, settings: &Dict) {
    let (Some(window), Some(proxy)) = (chat.window(), chat.proxy()) else {
        return;
    };
    let may = |what: &str| flag(settings, &format!("can-{what}"));
    let top = adw::PreferencesGroup::builder()
        .visible(may("avatar"))
        .build();
    let name = text(&chat.room(), "name");
    let p = proxy.clone();
    top.add(&picture(
        &window,
        &chat.account,
        &name,
        &text(settings, "avatar"),
        move |path| {
            let p = p.clone();
            async move { p.set_picture(&path).await }
        },
    ));

    let words = adw::PreferencesGroup::new();
    macro_rules! entry {
        ($title:expr, $key:literal, $call:ident) => {{
            let p = proxy.clone();
            let row = field(&window, &$title, &text(settings, $key), move |value| {
                let p = p.clone();
                async move { p.$call(&value).await }
            });
            row.set_visible(may($key));
            words.add(&row);
            row
        }};
    }
    entry!(gettext("Name"), "name", set_name);
    entry!(gettext("Topic"), "topic", set_topic);
    let server = chat.account.user_id.split_once(':').map_or("", |u| u.1);
    let hint = fill(
        &gettext("Address, like #room:{server}"),
        &[("server", server)],
    );
    let address = entry!(hint, "address", set_address);
    address.set_input_hints(gtk::InputHints::NO_SPELLCHECK | gtk::InputHints::LOWERCASE);
    let others = further(&gettext("Other Addresses"));
    others.set_visible(may("address"));
    let (weak, d) = (Rc::downgrade(chat), dialog.downgrade());
    others.connect_activated(move |_| {
        if let (Some(chat), Some(d)) = (weak.upgrade(), d.upgrade()) {
            show_addresses(&chat, &d, &address);
        }
    });
    words.add(&others);

    let access = adw::PreferencesGroup::new();
    let encrypted = text(&chat.room(), "encryption") == "encrypted";
    let space = flag(&chat.room(), "space");
    let mut rules = vec![
        ("invite", gettext("Only People Who Are Invited")),
        ("knock", gettext("People Can Ask to Join")),
        ("public", gettext("Anyone")),
    ];
    if flag(settings, "in-space") || text(settings, "join") == "space" {
        rules.insert(1, ("space", gettext("Everyone in Its Space")));
    }
    access.add(&choice(
        &window,
        &proxy,
        &gettext("Who Can Join"),
        &rules,
        &text(settings, "join"),
        may("join"),
        |p, rule| async move { p.set_join(rule).await },
    ));
    if may("guests") {
        let guests = adw::SwitchRow::builder()
            .title(gettext("Let Guests In"))
            .subtitle(gettext("People without a Matrix account"))
            .visible(false)
            .build();
        let (w, p, row) = (window.clone(), proxy.clone(), guests.clone());
        glib::spawn_future_local(async move {
            let ask = p.clone();
            let Ok(on) = run(async move { ask.get_guests().await }).await else {
                return;
            };
            row.set_active(on);
            row.set_visible(true);
            row.connect_active_notify(move |row| {
                let (w, p, on) = (w.clone(), p.clone(), row.is_active());
                glib::spawn_future_local(async move {
                    w.try_call(async move { p.set_guests(on).await }).await;
                });
            });
        });
        access.add(&guests);
    }
    let mut readers = vec![
        ("joined", gettext("Nothing")),
        ("invited", gettext("What Came After Their Invitation")),
        ("members", gettext("Everything")),
    ];
    // Encrypted messages are for the members alone.
    if !encrypted || text(settings, "history") == "world" {
        readers.push(("world", gettext("Everything, Even Without Joining")));
    }
    let reading = choice(
        &window,
        &proxy,
        &gettext("What New Members Can Read"),
        &readers,
        &text(settings, "history"),
        may("history"),
        |p, who| async move { p.set_history(who).await },
    );
    if !space {
        access.add(&reading);
    }
    // The server decides who may do this, so it's only known by trying.
    let listed = adw::SwitchRow::builder()
        .title(gettext("List in Room Directory"))
        .subtitle(gettext(
            "People looking for rooms on your server can find it",
        ))
        .visible(false)
        .build();
    access.add(&listed);
    if may("address") {
        let p = proxy.clone();
        let (w, row) = (window.clone(), listed.clone());
        glib::spawn_future_local(async move {
            let ask = p.clone();
            let Ok(on) = run(async move { ask.is_listed().await }).await else {
                return;
            };
            row.set_active(on);
            row.set_visible(true);
            row.connect_active_notify(move |row| {
                let (w, p, on) = (w.clone(), p.clone(), row.is_active());
                glib::spawn_future_local(async move {
                    w.try_call(async move { p.set_listed(on).await }).await;
                });
            });
        });
    }
    let more = adw::PreferencesGroup::new();
    if may("roles") {
        let row = further(&gettext("What Each Role May Do"));
        let (weak, d, mine) = (
            Rc::downgrade(chat),
            dialog.clone(),
            number(settings, "level"),
        );
        row.connect_activated(move |_| {
            if let Some(chat) = weak.upgrade() {
                show_levels(&chat, &d, mine);
            }
        });
        more.add(&row);
    }
    // A space would lose what's in it.
    if may("upgrade") && !space {
        let row = plain_row(&gettext("Upgrade Room…"));
        row.set_subtitle(&gettext("Your server has a newer version for it"));
        row.set_visible(false);
        let weak = Rc::downgrade(chat);
        let d = dialog.downgrade();
        let public = text(settings, "join") == "public";
        row.connect_activated(move |_| {
            if let (Some(chat), Some(d)) = (weak.upgrade(), d.upgrade()) {
                upgrade(&chat, &d, public);
            }
        });
        more.add(&row);
        let (p, row) = (proxy.clone(), row.clone());
        glib::spawn_future_local(async move {
            let newer = run(async move { p.can_be_newer().await });
            row.set_visible(newer.await.unwrap_or(false));
        });
    }
    let title = if space {
        gettext("Edit Space")
    } else {
        gettext("Edit Room")
    };
    subpage(dialog, &title, &[&top, &words, &access, &more]);
}

/// A row that leads somewhere.
fn further(title: &str) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(title)
        .activatable(true)
        .build();
    row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    row
}

/// The addresses that lead to the room besides the main one, which `main`
/// shows. One can take its place.
fn show_addresses(chat: &Rc<Chat>, dialog: &adw::PreferencesDialog, main: &adw::EntryRow) {
    let (Some(window), Some(proxy)) = (chat.window(), chat.proxy()) else {
        return;
    };
    let server = chat.account.user_id.split_once(':').map_or("", |u| u.1);
    let list = adw::PreferencesGroup::builder()
        .description(gettext(
            "They all lead to this room. Tap one to make it the main address.",
        ))
        .build();
    let add = adw::PreferencesGroup::new();
    let new = adw::EntryRow::builder()
        .title(fill(
            &gettext("Add an Address, like #room:{server}"),
            &[("server", server)],
        ))
        .show_apply_button(true)
        .input_hints(gtk::InputHints::NO_SPELLCHECK | gtk::InputHints::LOWERCASE)
        .build();
    add.add(&new);
    let page = Rc::new(Addresses {
        window,
        proxy,
        list: list.clone(),
        rows: Default::default(),
        main: main.clone(),
    });
    let p = page.clone();
    new.connect_apply(move |new| {
        let address = new.text().trim().to_owned();
        let (page, new, proxy) = (p.clone(), new.clone(), p.proxy.clone());
        glib::spawn_future_local(async move {
            let call = async move { proxy.add_address(&address).await };
            if page.window.try_call(call).await.is_some() {
                new.set_text("");
                page.fill().await;
            }
        });
    });
    let dialog = dialog.clone();
    glib::spawn_future_local(async move {
        // First, or the keyboard would come up for the entry.
        page.fill().await;
        subpage(&dialog, &gettext("Other Addresses"), &[&list, &add]);
    });
}

struct Addresses {
    window: Rc<Window>,
    proxy: RoomProxy<'static>,
    list: adw::PreferencesGroup,
    rows: std::cell::RefCell<Vec<adw::ActionRow>>,
    main: adw::EntryRow,
}

impl Addresses {
    async fn fill(self: &Rc<Self>) {
        let proxy = self.proxy.clone();
        let all = self
            .window
            .try_call(async move { proxy.list_addresses().await });
        let all = all.await.unwrap_or_default();
        for row in self.rows.take() {
            self.list.remove(&row);
        }
        self.list.set_visible(!all.is_empty());
        for address in all {
            let row = self.row(address);
            self.list.add(&row);
            self.rows.borrow_mut().push(row);
        }
    }

    fn row(self: &Rc<Self>, address: String) -> adw::ActionRow {
        let row = adw::ActionRow::builder()
            .title(glib::markup_escape_text(&address))
            .activatable(true)
            .build();
        let remove = gtk::Button::builder()
            .icon_name("window-close-symbolic")
            .tooltip_text(gettext("Remove"))
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        let (this, a) = (Rc::downgrade(self), address.clone());
        remove.connect_clicked(move |_| {
            let Some(this) = this.upgrade() else { return };
            let (proxy, a) = (this.proxy.clone(), a.clone());
            glib::spawn_future_local(async move {
                let call = async move { proxy.remove_address(&a).await };
                if this.window.try_call(call).await.is_some() {
                    this.fill().await;
                }
            });
        });
        row.add_suffix(&remove);
        let this = Rc::downgrade(self);
        row.connect_activated(move |_| {
            let Some(this) = this.upgrade() else { return };
            let (proxy, a) = (this.proxy.clone(), address.clone());
            let shown = address.clone();
            glib::spawn_future_local(async move {
                let call = async move { proxy.set_address(&a).await };
                if this.window.try_call(call).await.is_some() {
                    this.main.set_text(&shown);
                    this.window.toast(&gettext("Main address changed"));
                    this.fill().await;
                }
            });
        });
        row
    }
}

/// What it takes to do things in the room. `mine`: the user's level, over
/// which they can't raise anything, nor lower it from there.
fn show_levels(chat: &Rc<Chat>, dialog: &adw::PreferencesDialog, mine: i64) {
    let (Some(window), Some(proxy)) = (chat.window(), chat.proxy()) else {
        return;
    };
    let space = flag(&chat.room(), "space");
    let dialog = dialog.clone();
    glib::spawn_future_local(async move {
        let p = proxy.clone();
        let levels = window.try_call(async move { p.get_levels().await });
        let Some(levels) = levels.await else { return };
        let group = |title: String, all: &[(&'static str, String)]| {
            let group = adw::PreferencesGroup::builder().title(title).build();
            for (what, name) in all {
                let now = levels.get(*what).copied().unwrap_or(50);
                let row = level_row(&window, &proxy, what, name, now, mine);
                if *what == "notify" {
                    row.set_subtitle(&gettext("With @room"));
                }
                group.add(&row);
            }
            group
        };
        let messages = group(
            gettext("Messages"),
            &[
                ("send", gettext("Send Messages")),
                ("notify", gettext("Notify Everyone")),
                ("pin", gettext("Pin Messages")),
                ("calls", gettext("Make Calls")),
            ],
        );
        // There are none in a space.
        messages.set_visible(!space);
        let people = group(
            gettext("People"),
            &[
                ("invite", gettext("Invite People")),
                ("remove", gettext("Remove People")),
                ("ban", gettext("Ban People")),
                ("delete", gettext("Delete Others’ Messages")),
            ],
        );
        let room = group(
            if space {
                gettext("Space")
            } else {
                gettext("Room")
            },
            &[
                ("about", gettext("Name, Topic and Picture")),
                ("access", gettext("Who Can Join, and Addresses")),
                ("roles", gettext("Roles")),
            ],
        );
        subpage(
            &dialog,
            &gettext("What Each Role May Do"),
            &[&messages, &people, &room],
        );
    });
}

/// Who may do one thing. A level between the roles counts as the next one up.
fn level_row(
    window: &Rc<Window>,
    proxy: &RoomProxy<'static>,
    what: &'static str,
    name: &str,
    now: i64,
    mine: i64,
) -> adw::ComboRow {
    let roles = [0, 50, 100];
    let names = [
        gettext("Everyone"),
        gettext("Moderators"),
        gettext("Admins"),
    ];
    let place = |level: i64| roles.iter().position(|r| level <= *r).unwrap_or(2) as u32;
    // Those above the user's own aren't for them to give.
    let count = roles.iter().filter(|r| **r <= mine || now >= **r).count();
    let names: Vec<&str> = names.iter().take(count).map(String::as_str).collect();
    let row = adw::ComboRow::builder()
        .title(name)
        .model(&gtk::StringList::new(&names))
        .selected(place(now))
        .sensitive(now <= mine)
        .build();
    let current = Rc::new(std::cell::Cell::new(place(now)));
    let (window, proxy) = (window.clone(), proxy.clone());
    row.connect_selected_notify(move |row| {
        let chosen = row.selected();
        let Some(level) = roles.get(chosen as usize).copied() else {
            return;
        };
        let before = current.replace(chosen);
        if chosen == before {
            return;
        }
        let (w, p, row) = (window.clone(), proxy.clone(), row.clone());
        let current = current.clone();
        glib::spawn_future_local(async move {
            let call = async move { p.set_level(what, level).await };
            if w.try_call(call).await.is_none() {
                current.set(before);
                row.set_selected(before);
            }
        });
    });
    row
}

/// Asks, then has a newer room take this one's place, and goes there.
fn upgrade(chat: &Rc<Chat>, dialog: &adw::PreferencesDialog, public: bool) {
    let (Some(window), Some(proxy)) = (chat.window(), chat.proxy()) else {
        return;
    };
    let mut body = gettext(
        "This makes a new room with the same name, settings, and addresses. The messages stay in this one, which nobody can write in any more, with a link to the new one.",
    );
    body.push_str("\n\n");
    body.push_str(&if public {
        gettext("Everyone has to join the new room themselves.")
    } else {
        gettext("Everyone is invited to the new room, and has to accept.")
    });
    body.push_str("\n\n");
    body.push_str(&gettext("This can’t be undone."));
    let ask = adw::AlertDialog::new(Some(&gettext("Upgrade This Room?")), Some(&body));
    ask.add_responses(&[
        ("cancel", &gettext("_Cancel")),
        ("go", &gettext("_Upgrade")),
    ]);
    ask.set_response_appearance("go", adw::ResponseAppearance::Destructive);
    let (account, dialog) = (chat.account.path.clone(), dialog.clone());
    let on = window.window.clone();
    ask.connect_response(Some("go"), move |_, _| {
        let (window, proxy) = (window.clone(), proxy.clone());
        let (account, dialog) = (account.clone(), dialog.clone());
        window.toast(&gettext("Upgrading the room…"));
        glib::spawn_future_local(async move {
            let new = window.try_call(async move { proxy.upgrade().await });
            if let Some(new) = new.await {
                dialog.force_close();
                window.open_when_there(crate::window::key(account.as_str(), &new));
            }
        });
    });
    ask.present(Some(&on));
}

fn choice<Fut>(
    window: &Rc<Window>,
    proxy: &RoomProxy<'static>,
    title: &str,
    all: &[(&'static str, String)],
    now: &str,
    may: bool,
    set: fn(RoomProxy<'static>, &'static str) -> Fut,
) -> adw::ComboRow
where
    Fut: Future<Output = zbus::Result<()>> + Send + 'static,
{
    let keys: Vec<&'static str> = all.iter().map(|(key, _)| *key).collect();
    let names: Vec<&str> = all.iter().map(|(_, name)| name.as_str()).collect();
    // Something Spoon has no name for is better left alone.
    let at = keys.iter().position(|k| *k == now);
    let row = adw::ComboRow::builder()
        .title(title)
        .model(&gtk::StringList::new(&names))
        .sensitive(may && at.is_some())
        .visible(at.is_some())
        .selected(at.unwrap_or(0) as u32)
        .build();
    let (w, p) = (window.clone(), proxy.clone());
    row.connect_selected_notify(move |row| {
        let Some(key) = keys.get(row.selected() as usize) else {
            return;
        };
        let (w, call) = (w.clone(), set(p.clone(), key));
        glib::spawn_future_local(async move {
            w.try_call(call).await;
        });
    });
    row
}

/// Those who ask to be let in, with buttons; hidden when there are none.
pub fn knocking(chat: &Rc<Chat>, group: &adw::PreferencesGroup) {
    let (Some(window), Some(proxy)) = (chat.window(), chat.proxy()) else {
        return;
    };
    let (chat, group) = (chat.clone(), group.clone());
    glib::spawn_future_local(async move {
        let p = proxy.clone();
        let list = window.try_call(async move { p.list_knocking().await });
        let list = list.await.unwrap_or_default();
        group.set_visible(!list.is_empty());
        for member in list {
            let person = Person::member(&member);
            let row = person_row(&chat, &person);
            for (icon, tip, let_in) in [
                ("window-close-symbolic", gettext("Refuse"), false),
                ("object-select-symbolic", gettext("Let In"), true),
            ] {
                let button = gtk::Button::builder()
                    .icon_name(icon)
                    .tooltip_text(tip)
                    .valign(gtk::Align::Center)
                    .css_classes(["flat"])
                    .build();
                let (w, p, id) = (window.clone(), proxy.clone(), person.id.clone());
                let (g, r) = (group.clone(), row.downgrade());
                button.connect_clicked(move |_| {
                    let (w, p, id) = (w.clone(), p.clone(), id.clone());
                    let (g, r) = (g.clone(), r.clone());
                    glib::spawn_future_local(async move {
                        let done = w.try_call(async move {
                            if let_in {
                                p.invite(&id).await
                            } else {
                                p.remove_member(&id, "").await
                            }
                        });
                        if done.await.is_some()
                            && let Some(r) = r.upgrade()
                        {
                            g.remove(&r);
                        }
                    });
                });
                row.add_suffix(&button);
            }
            group.add(&row);
        }
    });
}

fn person_row(chat: &Rc<Chat>, person: &Person) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(glib::markup_escape_text(&person.name))
        .subtitle(glib::markup_escape_text(&person.id))
        .build();
    let avatar = adw::Avatar::new(32, Some(&person.name), true);
    load_avatar(&avatar, &chat.account.proxy, &person.avatar);
    row.add_prefix(&avatar);
    row
}

/// Those who are banned, and a way to forgive them.
pub fn banned(chat: &Rc<Chat>, dialog: &adw::PreferencesDialog) {
    let (Some(window), Some(proxy)) = (chat.window(), chat.proxy()) else {
        return;
    };
    let (chat, dialog) = (chat.clone(), dialog.clone());
    let w = window.clone();
    w.opens("banned", async move {
        let p = proxy.clone();
        let list = window.try_call(async move { p.list_banned().await });
        let Some(list) = list.await else { return };
        let group = adw::PreferencesGroup::new();
        group.set_description(Some(&if list.is_empty() {
            gettext("Nobody is banned from this room.")
        } else {
            gettext("They can’t join this room.")
        }));
        for member in list {
            let person = Person::member(&member);
            let row = person_row(&chat, &person);
            let undo = gtk::Button::builder()
                .label(gettext("Unban"))
                .valign(gtk::Align::Center)
                .build();
            let (w, p) = (window.clone(), proxy.clone());
            let (g, r) = (group.clone(), row.downgrade());
            undo.connect_clicked(move |_| {
                let (w, p, id) = (w.clone(), p.clone(), person.id.clone());
                let (g, r) = (g.clone(), r.clone());
                glib::spawn_future_local(async move {
                    let call = async move { p.set_banned(&id, false, "").await };
                    if w.try_call(call).await.is_some()
                        && let Some(r) = r.upgrade()
                    {
                        g.remove(&r);
                    }
                });
            });
            row.add_suffix(&undo);
            group.add(&row);
        }
        subpage(&dialog, &gettext("Banned People"), &[&group]);
    });
}

/// Asks, with room for a reason, then does it.
fn ask<Fut>(
    window: &Rc<Window>,
    title: &str,
    body: &str,
    button: &str,
    act: impl Fn(String) -> Fut + 'static,
    done: impl Fn() + Clone + 'static,
) where
    Fut: Future<Output = zbus::Result<()>> + Send + 'static,
{
    let ask = adw::AlertDialog::new(Some(title), Some(body));
    let reason = adw::EntryRow::builder().title(gettext("Reason")).build();
    let group = adw::PreferencesGroup::new();
    group.add(&reason);
    ask.set_extra_child(Some(&group));
    ask.add_responses(&[("cancel", &gettext("_Cancel")), ("go", button)]);
    ask.set_response_appearance("go", adw::ResponseAppearance::Destructive);
    let w = window.clone();
    ask.connect_response(Some("go"), move |_, _| {
        let (w, done, call) = (w.clone(), done.clone(), act(reason.text().to_string()));
        glib::spawn_future_local(async move {
            if w.try_call(call).await.is_some() {
                done();
            }
        });
    });
    ask.present(Some(&window.window));
}

pub fn report(chat: &Rc<Chat>) {
    let (Some(window), Some(proxy)) = (chat.window(), chat.proxy()) else {
        return;
    };
    let w = window.clone();
    ask(
        &window,
        &gettext("Report This Room?"),
        &gettext("The people who run your server will be told. The room itself isn’t."),
        &gettext("_Report"),
        move |why| {
            let proxy = proxy.clone();
            async move { proxy.report_room(&why).await }
        },
        move || w.toast(&gettext("Reported")),
    );
}

/// Puts someone out of the room, for good or not.
fn put_out(chat: &Rc<Chat>, person: &Person, ban: bool, done: impl Fn() + Clone + 'static) {
    let (Some(window), Some(proxy)) = (chat.window(), chat.proxy()) else {
        return;
    };
    let who = [("who", person.name.as_str())];
    let (title, body, button) = if ban {
        (
            fill(&gettext("Ban {who}?"), &who),
            gettext("They’re removed from the room and can’t come back until someone allows it."),
            gettext("_Ban"),
        )
    } else {
        (
            fill(&gettext("Remove {who}?"), &who),
            gettext("They can come back if they’re invited, or if anyone can join."),
            gettext("_Remove"),
        )
    };
    let id = person.id.clone();
    ask(
        &window,
        &title,
        &body,
        &button,
        move |why| {
            let (proxy, id) = (proxy.clone(), id.clone());
            async move {
                if ban {
                    proxy.set_banned(&id, true, &why).await
                } else {
                    proxy.remove_member(&id, &why).await
                }
            }
        },
        done,
    );
}

fn delete_messages(window: &Rc<Window>, proxy: &RoomProxy<'static>, person: &Person) {
    let (w, p, id) = (window.clone(), proxy.clone(), person.id.clone());
    ask(
        window,
        &fill(
            &gettext("Delete {who}’s Messages?"),
            &[("who", &person.name)],
        ),
        &gettext(
            "The ones on this device will be deleted for everyone in the room. This can take a while.",
        ),
        &gettext("_Delete"),
        move |why| {
            let (p, id) = (p.clone(), id.clone());
            async move { p.delete_messages_of(&id, &why).await.map(|_| ()) }
        },
        move || w.toast(&gettext("Messages deleted")),
    );
}

/// Adds what the user may do about a member to the dialog about them. `role`
/// is replaced if it can be changed. `done`: after putting them out.
pub fn order(
    chat: &Rc<Chat>,
    person: &Person,
    member: &Dict,
    settings: &Dict,
    group: &adw::PreferencesGroup,
    role: &adw::ActionRow,
    done: impl Fn() + Clone + 'static,
) {
    let (Some(window), Some(proxy)) = (chat.window(), chat.proxy()) else {
        return;
    };
    let myself = person.id == chat.account.user_id;
    let (mine, theirs) = (number(settings, "level"), number(member, "level"));
    // Matrix's rule: only over those below oneself.
    let above = mine > theirs;
    let known = [0, 50, 100];
    if flag(settings, "can-roles")
        && !flag(member, "invited")
        && (above || myself)
        && known.contains(&theirs)
        && role.is_visible()
    {
        let levels: Vec<i64> = known.into_iter().filter(|l| *l <= mine).collect();
        let names: Vec<String> = levels.iter().map(|l| people::level_name(*l)).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let at = levels.iter().position(|l| *l == theirs).unwrap_or(0);
        let row = adw::ComboRow::builder()
            .title(gettext("Role in This Room"))
            .model(&gtk::StringList::new(&names))
            .selected(at as u32)
            .build();
        let (w, id, proxy) = (window.clone(), person.id.clone(), proxy.clone());
        let current = Rc::new(std::cell::Cell::new(at as u32));
        row.connect_selected_notify(move |row| {
            let chosen = row.selected();
            if chosen == current.get() {
                return;
            }
            let Some(level) = levels.get(chosen as usize).copied() else {
                return;
            };
            let (w, id, proxy) = (w.clone(), id.clone(), proxy.clone());
            let (row, current) = (row.clone(), current.clone());
            // One's equals can't be put back in their place, nor oneself.
            let final_ = level >= mine || myself;
            glib::spawn_future_local(async move {
                if final_ && !sure(&w, myself).await {
                    row.set_selected(current.get());
                    return;
                }
                let done = w.try_call(async move { proxy.set_role(&id, level).await });
                if done.await.is_some() {
                    current.set(chosen);
                } else {
                    row.set_selected(current.get());
                }
            });
        });
        role.set_visible(false);
        group.add(&row);
    }
    if myself || !above {
        return;
    }
    if flag(settings, "can-delete") {
        let row = adw::ActionRow::builder()
            .title(gettext("Delete Their Messages…"))
            .activatable(true)
            .css_classes(["error"])
            .build();
        let (w, p, person) = (window.clone(), proxy.clone(), person.clone());
        row.connect_activated(move |_| delete_messages(&w, &p, &person));
        group.add(&row);
    }
    for (may, ban, title) in [
        ("can-remove", false, gettext("Remove From Room…")),
        ("can-ban", true, gettext("Ban From Room…")),
    ] {
        if !flag(settings, may) {
            continue;
        }
        let row = adw::ActionRow::builder()
            .title(title)
            .activatable(true)
            .css_classes(["error"])
            .build();
        let (weak, person, done) = (Rc::downgrade(chat), person.clone(), done.clone());
        row.connect_activated(move |_| {
            if let Some(chat) = weak.upgrade() {
                put_out(&chat, &person, ban, done.clone());
            }
        });
        group.add(&row);
    }
}

/// Asks before a change of role that the user can't take back.
async fn sure(window: &Rc<Window>, myself: bool) -> bool {
    let ask = adw::AlertDialog::new(
        Some(&gettext("Change Role?")),
        Some(&if myself {
            gettext("You won’t be able to give yourself your role back.")
        } else {
            gettext("They’ll have the same rights as you, and you won’t be able to undo it.")
        }),
    );
    ask.add_responses(&[
        ("cancel", &gettext("_Cancel")),
        ("go", &gettext("Change _Role")),
    ]);
    ask.set_response_appearance("go", adw::ResponseAppearance::Destructive);
    ask.choose_future(Some(&window.window)).await == "go"
}
