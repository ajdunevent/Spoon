//! The people in a room: what can be done with one, and who they are.

use std::cell::Cell;
use std::rc::Rc;

use adw::prelude::*;
use adw::{gio, glib, gtk};
use spoon_dbus::Dict;

use crate::chat::Chat;
use crate::i18n::{fill, gettext};
use crate::util::{flag, load_avatar, number, text};
use crate::window::{Account, Window, key};
use crate::{manage, verify};

#[derive(Clone, Debug, PartialEq)]
pub struct Person {
    pub id: String,
    pub name: String,
    pub avatar: String,
}

impl Person {
    /// Whoever sent a message.
    pub fn sender(message: &Dict) -> Self {
        Self {
            id: text(message, "sender"),
            name: text(message, "sender-name"),
            avatar: text(message, "sender-avatar"),
        }
    }

    /// The other person in a direct chat.
    pub fn other(room: &Dict) -> Option<Self> {
        let id = text(room, "person");
        (!id.is_empty()).then(|| Self {
            id,
            name: text(room, "name"),
            avatar: text(room, "avatar"),
        })
    }

    pub fn member(member: &Dict) -> Self {
        Self {
            id: text(member, "id"),
            name: text(member, "name"),
            avatar: text(member, "avatar"),
        }
    }
}

/// A ⋮ button with what can be done with a person. `leave`: called before
/// going somewhere else, to get out of the way.
pub fn menu_button(chat: &Rc<Chat>, person: &Person, leave: impl Fn() + 'static) -> gtk::Widget {
    let menu = gio::Menu::new();
    if person.id != chat.account.user_id {
        menu.append(Some(&gettext("_Mention")), Some("person.mention"));
        menu.append(Some(&gettext("_Direct Message")), Some("person.message"));
    }
    menu.append(Some(&gettext("_Info")), Some("person.info"));
    if person.id != chat.account.user_id {
        let apart = gio::Menu::new();
        apart.append(Some(&gettext("I_gnore…")), Some("person.ignore"));
        menu.append_section(None, &apart);
    }
    let button = gtk::MenuButton::builder()
        .icon_name("view-more-symbolic")
        .tooltip_text(gettext("Member Menu"))
        .menu_model(&menu)
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .build();
    let actions = gio::SimpleActionGroup::new();
    let leave = Rc::new(leave);
    type Act = fn(&Rc<Chat>, &Person);
    let all: [(&str, bool, Act); 4] = [
        ("mention", true, |c, p| c.mention(p)),
        ("message", true, direct_message),
        ("info", false, info),
        ("ignore", false, |c, p| confirm_ignore(c, p, || ())),
    ];
    for (name, leaves, act) in all {
        let action = gio::SimpleAction::new(name, None);
        let (weak, person, leave) = (Rc::downgrade(chat), person.clone(), leave.clone());
        action.connect_activate(move |_, _| {
            let Some(chat) = weak.upgrade() else { return };
            if leaves {
                leave();
            }
            act(&chat, &person);
        });
        actions.add_action(&action);
    }
    button.insert_action_group("person", Some(&actions));
    button.upcast()
}

/// Opens the direct chat with someone, starting one if there is none.
pub fn direct_message(chat: &Rc<Chat>, person: &Person) {
    let Some(window) = chat.window() else { return };
    let account = chat.account.clone();
    let id = person.id.clone();
    let w = window.clone();
    w.opens("message", async move {
        let rooms = account.rooms.clone();
        let started = window.try_call(async move { rooms.start_chat(&id).await });
        if let Some(room) = started.await {
            window.open_when_there(key(account.path.as_str(), &room));
        }
    });
}

/// Asks, then hides someone everywhere. `done`: called once it is.
fn confirm_ignore(chat: &Rc<Chat>, person: &Person, done: impl Fn() + Clone + 'static) {
    let Some(window) = chat.window() else { return };
    let ask = adw::AlertDialog::new(
        Some(&fill(&gettext("Ignore {who}?"), &[("who", &person.name)])),
        Some(&gettext(
            "You won’t see their messages in any room, on any of your devices. They aren’t told. You can undo this in Preferences.",
        )),
    );
    ask.add_responses(&[
        ("cancel", &gettext("_Cancel")),
        ("ignore", &gettext("_Ignore")),
    ]);
    ask.set_response_appearance("ignore", adw::ResponseAppearance::Destructive);
    let (w, account, id) = (window.clone(), chat.account.clone(), person.id.clone());
    ask.connect_response(Some("ignore"), move |_, _| {
        let done = done.clone();
        set_ignored(&w, &account, &id, true, done);
    });
    ask.present(Some(&window.window));
}

/// Ignores someone, or stops.
pub fn set_ignored(
    window: &Rc<Window>,
    account: &Rc<Account>,
    id: &str,
    on: bool,
    done: impl FnOnce() + 'static,
) {
    let (window, rooms, id) = (window.clone(), account.rooms.clone(), id.to_owned());
    glib::spawn_future_local(async move {
        let user = id.clone();
        let changed = window.try_call(async move { rooms.set_ignored(&user, on).await });
        if changed.await.is_some() {
            let text = if on {
                gettext("Ignoring {user}")
            } else {
                gettext("No longer ignoring {user}")
            };
            window.toast(&fill(&text, &[("user", &id)]));
            done();
        }
    });
}

/// Who someone is.
pub fn info(chat: &Rc<Chat>, person: &Person) {
    let Some(window) = chat.window() else { return };
    let dialog = adw::Dialog::builder()
        .title(gettext("Info"))
        .content_width(400)
        .build();
    let avatar = adw::Avatar::new(96, Some(&person.name), true);
    load_avatar(&avatar, &chat.account.proxy, &person.avatar);
    let name = gtk::Label::builder()
        .label(&person.name)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .justify(gtk::Justification::Center)
        .css_classes(["title-2"])
        .build();
    let group = adw::PreferencesGroup::new();
    let id = adw::ActionRow::builder()
        .title(gettext("Matrix ID"))
        .subtitle(glib::markup_escape_text(&person.id))
        .css_classes(["property"])
        .build();
    let copy = gtk::Button::builder()
        .icon_name("edit-copy-symbolic")
        .tooltip_text(gettext("Copy"))
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .build();
    let (w, user) = (Rc::downgrade(&window), person.id.clone());
    copy.connect_clicked(move |b| {
        b.clipboard().set_text(&user);
        if let Some(w) = w.upgrade() {
            w.toast(&gettext("Matrix ID copied"));
        }
    });
    id.add_suffix(&copy);
    group.add(&id);
    let property = |title: String| {
        adw::ActionRow::builder()
            .title(title)
            .css_classes(["property"])
            // Room for what's on its way.
            .subtitle("…")
            .build()
    };
    let role = property(gettext("Role in This Room"));
    let verified = property(gettext("Identity"));
    // Already talking with just them: nothing to say about roles, no need to
    // mention them or start a chat.
    let here = text(&chat.room(), "person") == person.id;
    role.set_visible(!here);
    group.add(&role);
    verified.set_visible(person.id != chat.account.user_id);
    let verify = gtk::Button::builder()
        .label(gettext("_Verify…"))
        .use_underline(true)
        .valign(gtk::Align::Center)
        .visible(false)
        .build();
    {
        let (weak, d, person) = (Rc::downgrade(chat), dialog.downgrade(), person.clone());
        verify.connect_clicked(move |_| {
            if let Some(d) = d.upgrade() {
                d.close();
            }
            if let Some(chat) = weak.upgrade()
                && let Some(window) = chat.window()
            {
                chat.close_details();
                verify::person(&window, &chat.account, &person);
            }
        });
    }
    verified.add_suffix(&verify);
    group.add(&verified);
    // What it does depends on whether they are ignored already.
    let ignored = Rc::new(Cell::new(false));
    let ignore = adw::ActionRow::builder()
        .title(gettext("Ignore…"))
        .activatable(true)
        .sensitive(false)
        .visible(person.id != chat.account.user_id)
        .build();
    let show_ignored = {
        let (ignored, ignore) = (ignored.clone(), ignore.clone());
        move |on: bool| {
            ignored.set(on);
            ignore.set_title(&if on {
                gettext("Stop Ignoring")
            } else {
                gettext("Ignore…")
            });
            ignore.set_sensitive(true);
        }
    };
    {
        let (weak, person, show) = (Rc::downgrade(chat), person.clone(), show_ignored.clone());
        ignore.connect_activated(move |_| {
            let Some(chat) = weak.upgrade() else { return };
            let Some(window) = chat.window() else { return };
            let show = show.clone();
            if ignored.get() {
                set_ignored(&window, &chat.account, &person.id, false, move || {
                    show(false)
                });
            } else {
                confirm_ignore(&chat, &person, move || show(true));
            }
        });
    }
    group.add(&ignore);

    let body = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(18)
        .margin_top(6)
        .margin_bottom(24)
        .margin_start(12)
        .margin_end(12)
        .build();
    body.append(&avatar);
    body.append(&name);
    body.append(&group);
    if person.id != chat.account.user_id && !here {
        let buttons = gtk::Box::builder()
            .spacing(12)
            .halign(gtk::Align::Center)
            .build();
        type Act = fn(&Rc<Chat>, &Person);
        let all: [(String, &str, Act); 2] = [
            (gettext("_Mention"), "", |c, p| c.mention(p)),
            (
                gettext("_Direct Message"),
                "suggested-action",
                direct_message,
            ),
        ];
        for (label, class, act) in all {
            let button = gtk::Button::builder()
                .label(label)
                .use_underline(true)
                .css_classes(["pill"])
                .build();
            if !class.is_empty() {
                button.add_css_class(class);
            }
            let (weak, d, person) = (Rc::downgrade(chat), dialog.downgrade(), person.clone());
            button.connect_clicked(move |_| {
                // Whatever is open under this one goes too.
                if let Some(d) = d.upgrade() {
                    d.close();
                }
                if let Some(chat) = weak.upgrade() {
                    chat.close_details();
                    act(&chat, &person);
                }
            });
            buttons.append(&button);
        }
        body.append(&buttons);
    }
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(
        &gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .child(&body)
            .build(),
    ));
    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&view));
    dialog.set_child(Some(&toasts));
    dialog.present(Some(&window.window));

    {
        let (rooms, id) = (chat.account.rooms.clone(), person.id.clone());
        glib::spawn_future_local(async move {
            let list = crate::client::run(async move { rooms.list_ignored().await }).await;
            if let Ok(list) = list {
                show_ignored(list.contains(&id));
            }
        });
    }
    let Some(proxy) = chat.proxy() else { return };
    let (user, chat, person) = (person.id.clone(), chat.clone(), person.clone());
    let dialog = dialog.downgrade();
    glib::spawn_future_local(async move {
        let settings = proxy.clone();
        let member = crate::client::run(async move { proxy.get_member(&user).await }).await;
        let Ok(member) = member else {
            role.set_subtitle(&gettext("Not in this room"));
            verified.set_subtitle(&gettext("Unknown"));
            return;
        };
        let shown = text(&member, "name");
        avatar.set_text(Some(&shown));
        name.set_label(&shown);
        role.set_subtitle(&role_name(&member));
        verify.set_visible(!flag(&member, "verified"));
        verified.set_subtitle(&if flag(&member, "verified") {
            gettext("Verified")
        } else {
            gettext("Not verified")
        });
        let settings = crate::client::run(async move { settings.get_settings().await }).await;
        if let Ok(settings) = settings {
            let c = Rc::downgrade(&chat);
            let done = move || {
                if let Some(d) = dialog.upgrade() {
                    d.close();
                }
                // Its list of members is no longer right.
                if let Some(c) = c.upgrade() {
                    c.close_details();
                }
            };
            manage::order(&chat, &person, &member, &settings, &group, &role, done);
        }
    });
}

fn role_name(member: &Dict) -> String {
    if flag(member, "invited") {
        return gettext("Invited");
    }
    level_name(number(member, "level"))
}

pub fn level_name(level: i64) -> String {
    match level {
        100.. => gettext("Administrator"),
        50.. => gettext("Moderator"),
        _ => gettext("Member"),
    }
}

/// A member's Matrix ID, and their role if it's a special one.
pub fn subtitle(member: &Dict) -> String {
    let id = text(member, "id");
    if !flag(member, "invited") && number(member, "level") < 50 {
        return id;
    }
    fill(
        &gettext("{user} · {role}"),
        &[("user", &id), ("role", &role_name(member))],
    )
}
