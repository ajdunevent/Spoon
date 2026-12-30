//! A room's details: topic, notifications, members, inviting.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use adw::{glib, gtk};
use spoon_dbus::{DaemonProxy, Dict};

use crate::chat::Chat;
use crate::client::{self, run};
use crate::i18n::{fill, gettext};
use crate::manage;
use crate::people::{self, Person};
use crate::util::{flag, load_avatar, number, plain_row, text};
use crate::window::{Account, Window, key};

/// Members shown at once: building thousands of rows takes a while.
const MEMBERS: usize = 200;
/// With more members than this, there's a search.
const SEARCH: usize = 12;

/// A space has no conversation to open, so one is held for its details.
pub fn of_space(window: &Rc<Window>, account: &Rc<Account>, space: Dict) {
    let key = key(account.path.as_str(), &text(&space, "id"));
    let (w, account) = (window.clone(), account.clone());
    window.opens(&format!("details {key}"), async move {
        let chat = Chat::new(&w, &account, space, &key, None);
        let (open, opened) = async_channel::bounded(1);
        chat.when_open(move |_| {
            let _ = open.try_send(());
        });
        let _ = opened.recv().await;
        if let Some(dialog) = show(&chat) {
            // It's let go of with the dialog.
            let kept = RefCell::new(Some(chat));
            dialog.connect_closed(move |_| {
                kept.take();
            });
        }
    });
}

pub fn show(chat: &Rc<Chat>) -> Option<adw::PreferencesDialog> {
    let window = chat.window()?;
    let room = chat.room();
    let space = flag(&room, "space");
    let dialog = adw::PreferencesDialog::builder()
        .title(gettext("Details"))
        .build();
    chat.set_details(&dialog);
    let page = adw::PreferencesPage::new();

    let top = adw::PreferencesGroup::new();
    let name = text(&room, "name");
    let avatar = adw::Avatar::new(96, Some(&name), true);
    load_avatar(&avatar, &chat.account.proxy, &text(&room, "avatar"));
    let title = gtk::Label::builder()
        .label(&name)
        .wrap(true)
        .justify(gtk::Justification::Center)
        .css_classes(["title-2"])
        .build();
    let header = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .build();
    header.append(&avatar);
    header.append(&title);
    let topic = text(&room, "topic");
    let mut topic_label = None;
    if !topic.is_empty() {
        let topic = gtk::Label::builder()
            .label(&topic)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .selectable(true)
            .justify(gtk::Justification::Center)
            .css_classes(["dim-label"])
            .build();
        // The dialog's first focus lands here, which would select it all.
        topic.connect_map(|label| {
            let label = label.clone();
            glib::idle_add_local_once(move || label.select_region(0, 0));
        });
        let weak = Rc::downgrade(chat);
        topic.connect_activate_link(move |_, uri| match weak.upgrade() {
            Some(chat) if chat.follow_link(uri) => glib::Propagation::Stop,
            _ => glib::Propagation::Proceed,
        });
        header.append(&topic);
        topic_label = Some(topic);
    }
    top.add(&header);
    page.add(&top);

    let edit = gtk::Button::builder()
        .label(if space {
            gettext("_Edit Space…")
        } else {
            gettext("_Edit Room…")
        })
        .use_underline(true)
        .css_classes(["pill"])
        .halign(gtk::Align::Center)
        .visible(false)
        .build();
    header.append(&edit);

    if window.accounts.borrow().len() > 1 {
        page.add(&own_account(&window, chat));
    }

    // None of it matters where nobody writes.
    let options = adw::PreferencesGroup::builder().visible(!space).build();
    let encrypted = text(&room, "encryption") == "encrypted";
    let encryption = adw::ActionRow::builder()
        .title(if encrypted {
            gettext("Messages are encrypted")
        } else {
            gettext("Messages are not encrypted")
        })
        .build();
    encryption.add_prefix(&gtk::Image::from_icon_name(if encrypted {
        "channel-secure-symbolic"
    } else {
        "channel-insecure-symbolic"
    }));
    if !encrypted && let Some(proxy) = chat.proxy() {
        let turn_on = gtk::Button::builder()
            .label(gettext("_Turn On…"))
            .use_underline(true)
            .valign(gtk::Align::Center)
            .visible(false)
            .build();
        encryption.add_suffix(&turn_on);
        let (d, c) = (dialog.downgrade(), Rc::downgrade(chat));
        turn_on.connect_clicked(move |_| {
            if let Some(chat) = c.upgrade() {
                confirm_encryption(&chat, d.clone());
            }
        });
        glib::spawn_future_local(async move {
            let may = run(async move { proxy.can_encrypt().await }).await;
            turn_on.set_visible(matches!(may, Ok(true)));
        });
    }
    options.add(&encryption);

    let modes = ["default", "all", "mentions", "mute"];
    let names = [
        gettext("Default"),
        gettext("All Messages"),
        gettext("Mentions Only"),
        gettext("Off"),
    ];
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let current = text(&room, "notify");
    let current = modes.iter().position(|m| *m == current).unwrap_or(0);
    let notify = adw::ComboRow::builder()
        .title(gettext("Notifications"))
        .model(&gtk::StringList::new(&names))
        .selected(current as u32)
        .build();
    let id = text(&room, "id");
    {
        let (w, rooms, id) = (window.clone(), chat.account.rooms.clone(), id.clone());
        notify.connect_selected_notify(move |row| {
            let mode = modes[row.selected() as usize % modes.len()];
            let (w, rooms, id) = (w.clone(), rooms.clone(), id.clone());
            glib::spawn_future_local(async move {
                w.try_call(async move { rooms.set_notify(&id, mode).await })
                    .await;
            });
        });
    }
    options.add(&notify);
    let favourite = adw::SwitchRow::builder()
        .title(gettext("Favorite"))
        .subtitle(gettext("Keep at the top of the list"))
        .active(flag(&room, "favourite"))
        .build();
    {
        let (w, rooms, id) = (window.clone(), chat.account.rooms.clone(), id.clone());
        favourite.connect_active_notify(move |row| {
            let on = row.is_active();
            let (w, rooms, id) = (w.clone(), rooms.clone(), id.clone());
            glib::spawn_future_local(async move {
                w.try_call(async move { rooms.set_favourite(&id, on).await })
                    .await;
            });
        });
    }
    options.add(&favourite);
    // Matrix can't tell which rooms are for two people to talk.
    if flag(&room, "direct") || number(&room, "members") == 2 {
        let direct = adw::SwitchRow::builder()
            .title(gettext("Direct Chat"))
            .subtitle(gettext("Show it as a chat with a person, not a room"))
            .active(flag(&room, "direct"))
            .build();
        let (w, rooms, id) = (window.clone(), chat.account.rooms.clone(), id.clone());
        direct.connect_active_notify(move |row| {
            let on = row.is_active();
            let (w, rooms, id) = (w.clone(), rooms.clone(), id.clone());
            glib::spawn_future_local(async move {
                w.try_call(async move { rooms.set_direct(&id, on).await })
                    .await;
            });
        });
        options.add(&direct);
    }
    page.add(&options);
    let privacy = adw::PreferencesGroup::builder().visible(false).build();
    page.add(&privacy);
    if !space {
        show_choices(chat, &options, &privacy);
    }

    let asking = adw::PreferencesGroup::builder()
        .title(gettext("Asking to Join"))
        .visible(false)
        .build();
    page.add(&asking);
    let members = adw::PreferencesGroup::builder()
        .title(gettext("Members"))
        .build();
    let invite = plain_row(&gettext("Invite…"));
    let c = Rc::downgrade(chat);
    invite.connect_activated(move |_| {
        if let Some(chat) = c.upgrade()
            && let (Some(window), Some(proxy)) = (chat.window(), chat.proxy())
        {
            crate::explore::invite(&window, &chat.account, &proxy);
        }
    });
    members.add(&invite);
    page.add(&members);
    let search_group = adw::PreferencesGroup::builder().visible(false).build();
    let search = gtk::SearchEntry::builder()
        .placeholder_text(gettext("Search members"))
        .build();
    search_group.add(&search);
    page.add(&search_group);
    let people = adw::PreferencesGroup::new();
    page.add(&people);
    let last = adw::PreferencesGroup::new();
    let banned = row(&gettext("Banned People"));
    banned.set_visible(false);
    let (c, d) = (Rc::downgrade(chat), dialog.downgrade());
    banned.connect_activated(move |_| {
        if let (Some(chat), Some(dialog)) = (c.upgrade(), d.upgrade()) {
            manage::banned(&chat, &dialog);
        }
    });
    last.add(&banned);
    let emoji = row(&gettext("Emoji and Stickers"));
    emoji.set_visible(false);
    let may_emoji = Rc::new(Cell::new(false));
    let (c, d, may) = (Rc::downgrade(chat), dialog.downgrade(), may_emoji.clone());
    emoji.connect_activated(move |_| {
        if let (Some(chat), Some(dialog)) = (c.upgrade(), d.upgrade()) {
            let (Some(window), may) = (chat.window(), may.get()) else {
                return;
            };
            window.opens("emoji", async move {
                crate::emoji::show_room(&chat, &dialog, may);
            });
        }
    });
    last.add(&emoji);
    if !flag(&room, "direct") {
        let link = plain_row(&if space {
            gettext("Copy Space Link")
        } else {
            gettext("Copy Room Link")
        });
        let (w, rooms, id) = (window.clone(), chat.account.rooms.clone(), id.clone());
        link.connect_activated(move |_| {
            let (w, rooms, id) = (w.clone(), rooms.clone(), id.clone());
            glib::spawn_future_local(async move {
                let link = w.try_call(async move { rooms.get_link(&id).await });
                if let Some(link) = link.await {
                    w.window.clipboard().set_text(&link);
                    w.toast(&gettext("Link copied"));
                }
            });
        });
        last.add(&link);
        let report = plain_row(&if space {
            gettext("Report Space…")
        } else {
            gettext("Report Room…")
        });
        let c = Rc::downgrade(chat);
        report.connect_activated(move |_| {
            if let Some(chat) = c.upgrade() {
                manage::report(&chat);
            }
        });
        last.add(&report);
    }
    page.add(&last);

    dialog.add(&page);
    dialog.present(Some(&window.window));

    let Some(proxy) = chat.proxy() else {
        return Some(dialog);
    };
    let shown = dialog.clone();
    {
        // What the user may do here.
        let (chat, dialog, proxy) = (chat.clone(), dialog.downgrade(), proxy.clone());
        let (invite, proxy2) = (invite.clone(), proxy.clone());
        glib::spawn_future_local(async move {
            let Ok(settings) = run(async move { proxy.get_settings().await }).await else {
                return;
            };
            if let Some(topic) = topic_label {
                topic.set_markup(&text(&settings, "topic-markup"));
            }
            invite.set_visible(flag(&settings, "can-invite"));
            banned.set_visible(flag(&settings, "can-ban"));
            // For the others, if there are any.
            may_emoji.set(flag(&settings, "can-packs"));
            emoji.set_visible(may_emoji.get());
            if !may_emoji.get() {
                let packs = run(async move { proxy2.list_own_packs().await }).await;
                emoji.set_visible(packs.is_ok_and(|p| !p.is_empty()));
            }
            if flag(&settings, "can-invite") {
                manage::knocking(&chat, &asking);
            }
            edit.set_visible(manage::may_edit(&settings));
            let weak = Rc::downgrade(&chat);
            edit.connect_clicked(move |button| {
                let (weak, dialog, button) = (weak.clone(), dialog.clone(), button.clone());
                let Some(proxy) = weak.upgrade().and_then(|c| c.proxy()) else {
                    return;
                };
                button.set_sensitive(false);
                glib::spawn_future_local(async move {
                    // As it is now, not as it was.
                    let settings = run(async move { proxy.get_settings().await }).await;
                    button.set_sensitive(true);
                    if let (Some(chat), Some(dialog), Ok(settings)) =
                        (weak.upgrade(), dialog.upgrade(), settings)
                    {
                        manage::edit(&chat, &dialog, &settings);
                    }
                });
            });
        });
    }
    let weak = Rc::downgrade(chat);
    glib::spawn_future_local(async move {
        let Some(list) = window
            .try_call(async move { proxy.get_members().await })
            .await
        else {
            return;
        };
        members.set_description(Some(&fill(
            &if space {
                gettext("{count} in this space")
            } else {
                gettext("{count} in this room")
            },
            &[("count", &list.len().to_string())],
        )));
        search_group.set_visible(list.len() > SEARCH);
        let shown: RefCell<Vec<gtk::Widget>> = RefCell::default();
        let show = move |wanted: &str| {
            let Some(chat) = weak.upgrade() else { return };
            for row in shown.take() {
                people.remove(&row);
            }
            let wanted = wanted.trim().to_lowercase();
            let mut found = list.iter().filter(|m| {
                text(m, "name").to_lowercase().contains(&wanted)
                    || text(m, "id").to_lowercase().contains(&wanted)
            });
            let mut rows: Vec<gtk::Widget> = found
                .by_ref()
                .take(MEMBERS)
                .map(|m| member_row(&chat, &dialog, m).upcast())
                .collect();
            let more = found.count();
            let note = if rows.is_empty() {
                gettext("Nobody by that name")
            } else if more > 0 {
                fill(
                    &gettext("And {count} more: search to find them"),
                    &[("count", &more.to_string())],
                )
            } else {
                String::new()
            };
            if !note.is_empty() {
                rows.push(
                    adw::ActionRow::builder()
                        .title(note)
                        .css_classes(["dim-label"])
                        .build()
                        .upcast(),
                );
            }
            for row in &rows {
                people.add(row);
            }
            shown.replace(rows);
        };
        show("");
        search.connect_search_changed(move |s| show(&s.text()));
    });
    Some(shown)
}

/// What the user may choose for this conversation alone.
fn show_choices(chat: &Rc<Chat>, options: &adw::PreferencesGroup, privacy: &adw::PreferencesGroup) {
    let (Some(window), Some(proxy)) = (chat.window(), chat.proxy()) else {
        return;
    };
    let (options, privacy) = (options.clone(), privacy.clone());
    glib::spawn_future_local(async move {
        let p = proxy.clone();
        let got = run(async move {
            let daemon = DaemonProxy::new(&client::bus().await?).await?;
            let usual = (daemon.send_typing().await?, daemon.send_receipts().await?);
            zbus::Result::Ok((p.get_choices().await?, usual))
        });
        let Ok((choices, (typing, receipts))) = got.await else {
            return;
        };
        let urgent = adw::SwitchRow::builder()
            .title(gettext("Override Do Not Disturb"))
            .subtitle(gettext("Includes Quiet and Silent modes"))
            .active(flag(&choices, "urgent"))
            .build();
        let (w, p) = (window.clone(), proxy.clone());
        urgent.connect_active_notify(move |row| {
            let (w, p, on) = (w.clone(), p.clone(), row.is_active());
            glib::spawn_future_local(async move {
                w.try_call(async move { p.set_urgent(on).await }).await;
            });
        });
        options.add(&urgent);
        let row = |title: String, subtitle: String, now: String, usual: bool| {
            let usual = if usual {
                gettext("Default (On)")
            } else {
                gettext("Default (Off)")
            };
            let names = [usual, gettext("On"), gettext("Off")];
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            let at = CHOICES.iter().position(|c| *c == now).unwrap_or(0);
            adw::ComboRow::builder()
                .title(title)
                .subtitle(subtitle)
                .model(&gtk::StringList::new(&names))
                .selected(at as u32)
                .build()
        };
        let typing = row(
            gettext("Send Typing Notifications"),
            gettext("Let others see when you’re writing"),
            text(&choices, "typing"),
            typing,
        );
        let receipts = row(
            gettext("Send Read Receipts"),
            gettext("Let others see what you’ve read"),
            text(&choices, "receipts"),
            receipts,
        );
        let (w, p) = (window.clone(), proxy.clone());
        typing.connect_selected_notify(move |row| {
            let choice = CHOICES[row.selected() as usize % CHOICES.len()];
            let (w, p) = (w.clone(), p.clone());
            glib::spawn_future_local(async move {
                w.try_call(async move { p.set_typing_choice(choice).await })
                    .await;
            });
        });
        receipts.connect_selected_notify(move |row| {
            let choice = CHOICES[row.selected() as usize % CHOICES.len()];
            let (w, p) = (window.clone(), proxy.clone());
            glib::spawn_future_local(async move {
                w.try_call(async move { p.set_receipts_choice(choice).await })
                    .await;
            });
        });
        privacy.add(&typing);
        privacy.add(&receipts);
        privacy.set_visible(true);
    });
}

/// As the daemon calls them, in the order they're listed.
const CHOICES: [&str; 3] = ["default", "on", "off"];

/// A row that leads somewhere.
/// Which of the user's accounts this is with.
fn own_account(window: &Window, chat: &Rc<Chat>) -> adw::PreferencesGroup {
    let account = &chat.account;
    let row = adw::ActionRow::builder()
        .title(gettext("Your Account"))
        .subtitle(&account.user_id)
        .use_markup(false)
        .build();
    row.add_prefix(&crate::marks::own_picture(window, account));
    let group = adw::PreferencesGroup::new();
    group.add(&row);
    group
}

/// A row that leads to a page.
fn row(title: &str) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(title)
        .activatable(true)
        .build();
    row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    row
}

/// Asks, then encrypts the room. There's no way back.
pub fn confirm_encryption(chat: &Rc<Chat>, details: glib::WeakRef<adw::PreferencesDialog>) {
    let (Some(window), Some(proxy)) = (chat.window(), chat.proxy()) else {
        return;
    };
    let ask = adw::AlertDialog::new(
        Some(&gettext("Turn On Encryption?")),
        Some(&gettext(
            "This can never be turned off again. Only messages sent from now on will be encrypted. People who join later can’t read what came before they joined, and bots and bridges may stop working.",
        )),
    );
    ask.add_responses(&[
        ("cancel", &gettext("_Cancel")),
        ("encrypt", &gettext("_Turn On")),
    ]);
    ask.set_response_appearance("encrypt", adw::ResponseAppearance::Destructive);
    let w = window.clone();
    ask.connect_response(Some("encrypt"), move |_, _| {
        let (w, proxy, details) = (w.clone(), proxy.clone(), details.clone());
        glib::spawn_future_local(async move {
            let done = w.try_call(async move { proxy.enable_encryption().await });
            if done.await.is_some() {
                w.toast(&gettext("Messages here are now encrypted"));
                // What it says is no longer so.
                if let Some(details) = details.upgrade() {
                    details.close();
                }
            }
        });
    });
    ask.present(Some(&window.window));
}

fn member_row(chat: &Rc<Chat>, dialog: &adw::PreferencesDialog, member: &Dict) -> adw::ActionRow {
    let person = Person::member(member);
    let row = adw::ActionRow::builder()
        .title(glib::markup_escape_text(&person.name))
        .subtitle(glib::markup_escape_text(&people::subtitle(member)))
        .activatable(true)
        .build();
    let avatar = adw::Avatar::new(32, Some(&person.name), true);
    load_avatar(&avatar, &chat.account.proxy, &person.avatar);
    row.add_prefix(&avatar);
    let d = dialog.downgrade();
    row.add_suffix(&people::menu_button(chat, &person, move || {
        if let Some(d) = d.upgrade() {
            d.close();
        }
    }));
    let weak = Rc::downgrade(chat);
    row.connect_activated(move |_| {
        if let Some(chat) = weak.upgrade() {
            people::info(&chat, &person);
        }
    });
    row
}
