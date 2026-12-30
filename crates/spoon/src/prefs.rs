//! Preferences: running in the background, and the accounts.

use std::rc::Rc;

use adw::prelude::*;
use adw::{gdk, glib, gtk};
use spoon_dbus::marks::{COLORS, ICONS, alike};
use spoon_dbus::{DaemonProxy, state};

use crate::client;
use crate::i18n::{fill, gettext};
use crate::util::plain_row;
use crate::window::{Account, Window};
use crate::{background, emoji, keys, marks, people, profile, verify};

pub fn show(window: &Rc<Window>) {
    let window = window.clone();
    let w = window.clone();
    w.opens("preferences", async move {
        let Ok(bus) = client::bus().await else { return };
        let got = window
            .try_call(async move {
                let daemon = DaemonProxy::new(&bus).await?;
                let values = (
                    daemon.run_in_background().await?,
                    daemon.start_at_login().await?,
                    daemon.open_at_newest().await?,
                    [
                        daemon.hide_images().await?,
                        daemon.warn_on_quit().await?,
                        daemon.hide_content().await?,
                        daemon.hide_images_in_public().await?,
                        daemon.markdown().await?,
                        daemon.enter_new_line().await?,
                    ],
                    [
                        daemon.send_typing().await?,
                        daemon.send_receipts().await?,
                        daemon.clean_photos().await?,
                        daemon.hide_invite_pictures().await?,
                    ],
                );
                Ok((daemon, values))
            })
            .await;
        if let Some((daemon, values)) = got {
            build(&window, daemon, values);
        }
    });
}

/// In the background, at login, newest first; hide images, warn on quitting,
/// hide what notifications say, hide images in public rooms, Markdown, new
/// lines with Enter; and the four for privacy.
type Values = (bool, bool, bool, [bool; 6], [bool; 4]);

fn build(
    window: &Rc<Window>,
    daemon: DaemonProxy<'static>,
    (run_bg, login, newest, [hide, warn, discreet, hide_public, markdown, new_line], privacy): Values,
) {
    let dialog = adw::PreferencesDialog::builder()
        .title(gettext("Preferences"))
        .build();
    let page = adw::PreferencesPage::new();

    let accounts = adw::PreferencesGroup::builder()
        .title(gettext("Accounts"))
        .build();
    let add = gtk::Button::builder()
        .icon_name("list-add-symbolic")
        .tooltip_text(gettext("Add Account"))
        .css_classes(["flat"])
        .build();
    let (w, d) = (window.clone(), dialog.clone());
    add.connect_clicked(move |_| {
        d.close();
        crate::dialogs::add_account(&w);
    });
    accounts.set_header_suffix(Some(&add));
    for account in &*window.accounts.borrow() {
        accounts.add(&account_row(window, &dialog, account));
    }
    if window.several() {
        accounts.add(&mark_style(window, &daemon));
    }
    if window.accounts.borrow().is_empty() {
        accounts.set_description(Some(&gettext("Nobody is signed in.")));
    }
    page.add(&accounts);

    let conversations = adw::PreferencesGroup::builder()
        .title(gettext("Conversations"))
        .build();
    let choices = [gettext("Last Read"), gettext("Newest")];
    let choices: Vec<&str> = choices.iter().map(String::as_str).collect();
    let open_to = adw::ComboRow::builder()
        .title(gettext("Open Conversations To"))
        .subtitle(gettext("Which message to start at"))
        .model(&gtk::StringList::new(&choices))
        .selected(u32::from(newest))
        .build();
    let (w, d) = (window.clone(), daemon.clone());
    open_to.connect_selected_notify(move |row| {
        let newest = row.selected() == 1;
        let (w, d) = (w.clone(), d.clone());
        glib::spawn_future_local(async move {
            w.try_call(async move { d.set_open_at_newest(newest).await })
                .await;
        });
    });
    conversations.add(&open_to);
    let choices = [
        gettext("Always"),
        gettext("In Private Rooms"),
        gettext("When Clicked"),
    ];
    let choices: Vec<&str> = choices.iter().map(String::as_str).collect();
    let images = adw::ComboRow::builder()
        .title(gettext("Show Images"))
        .model(&gtk::StringList::new(&choices))
        .selected(if hide { 2 } else { u32::from(hide_public) })
        .build();
    let (w, d) = (window.clone(), daemon.clone());
    images.connect_selected_notify(move |row| {
        let (all, public) = (row.selected() == 2, row.selected() == 1);
        w.hide_images.set(all);
        w.hide_images_in_public.set(public);
        w.redraw_pictures();
        let (w, d) = (w.clone(), d.clone());
        glib::spawn_future_local(async move {
            w.try_call(async move {
                d.set_hide_images(all).await?;
                d.set_hide_images_in_public(public).await
            })
            .await;
        });
    });
    conversations.add(&images);
    const WHEN: [&str; 3] = ["never", "unencrypted", "always"];
    let choices = [
        gettext("Never"),
        gettext("In Unencrypted Rooms"),
        gettext("Always"),
    ];
    let choices: Vec<&str> = choices.iter().map(String::as_str).collect();
    let now = window.link_previews.borrow().clone();
    let links = adw::ComboRow::builder()
        .title(gettext("Preview Links"))
        .subtitle(gettext(
            "Your server looks the pages up, so it learns which links you see",
        ))
        .model(&gtk::StringList::new(&choices))
        .selected(WHEN.iter().position(|w| *w == now).unwrap_or(0) as u32)
        .build();
    let (w, d) = (window.clone(), daemon.clone());
    links.connect_selected_notify(move |row| {
        let when = WHEN[row.selected().min(2) as usize];
        w.link_previews.replace(when.to_owned());
        w.redraw_links();
        let (w, d) = (w.clone(), d.clone());
        glib::spawn_future_local(async move {
            w.try_call(async move { d.set_link_previews(when).await })
                .await;
        });
    });
    conversations.add(&links);
    let choices = [gettext("Send"), gettext("New Line")];
    let choices: Vec<&str> = choices.iter().map(String::as_str).collect();
    let enter = adw::ComboRow::builder()
        .title(gettext("Enter Key"))
        .model(&gtk::StringList::new(&choices))
        .selected(u32::from(new_line))
        .build();
    let (w, d) = (window.clone(), daemon.clone());
    enter.connect_selected_notify(move |row| {
        let on = row.selected() == 1;
        w.enter_new_line.set(on);
        let (w, d) = (w.clone(), d.clone());
        glib::spawn_future_local(async move {
            w.try_call(async move { d.set_enter_new_line(on).await })
                .await;
        });
    });
    conversations.add(&enter);
    let w = Rc::downgrade(window);
    let d = daemon.clone();
    conversations.add(&switch(
        window,
        &gettext("Format With Markdown"),
        // It's shown as markup.
        &gettext("Turns **text** into <b>text</b> when you send it"),
        markdown,
        move |on| {
            let d = d.clone();
            if let Some(window) = w.upgrade() {
                window.markdown.set(on);
            }
            async move { d.set_markdown(on).await }
        },
    ));
    let d = daemon.clone();
    conversations.add(&switch(
        window,
        &gettext("Show Messages in Notifications"),
        &gettext("Otherwise only who they’re from"),
        !discreet,
        move |on| {
            let d = d.clone();
            async move { d.set_hide_content(!on).await }
        },
    ));
    page.add(&conversations);
    page.add(&privacy_group(window, &daemon, privacy));

    let group = adw::PreferencesGroup::builder()
        .title(gettext("Background"))
        .build();
    let background = adw::SwitchRow::builder()
        .title(gettext("Run in Background"))
        .subtitle(gettext("Receive messages with the window closed"))
        .active(run_bg)
        .build();
    let at_login = adw::SwitchRow::builder()
        .title(gettext("Start at Login"))
        .active(login)
        .sensitive(run_bg)
        .build();
    group.add(&background);
    group.add(&at_login);
    let d = daemon.clone();
    group.add(&switch(
        window,
        &gettext("Show Warning When Quitting"),
        &gettext("Quitting stops messages from arriving"),
        warn,
        move |on| {
            let d = d.clone();
            async move { d.set_warn_on_quit(on).await }
        },
    ));
    page.add(&group);
    dialog.add(&page);

    let (w, d, l) = (window.clone(), daemon.clone(), at_login.clone());
    background.connect_active_notify(move |row| {
        let on = row.is_active();
        l.set_sensitive(on);
        let (w, d, login) = (w.clone(), d.clone(), l.is_active());
        glib::spawn_future_local(async move {
            w.try_call(async move { d.set_run_in_background(on).await })
                .await;
            background::ask(&w, on, login);
        });
    });
    let (w, b) = (window.clone(), background.clone());
    at_login.connect_active_notify(move |row| {
        let on = row.is_active();
        let (w, d, bg) = (w.clone(), daemon.clone(), b.is_active());
        glib::spawn_future_local(async move {
            w.try_call(async move { d.set_start_at_login(on).await })
                .await;
            background::ask(&w, bg, on);
        });
    });
    dialog.present(Some(&window.window));
}

/// A switch for a setting that the daemon keeps.
fn switch<Fut>(
    window: &Rc<Window>,
    title: &str,
    subtitle: &str,
    on: bool,
    set: impl Fn(bool) -> Fut + 'static,
) -> adw::SwitchRow
where
    Fut: Future<Output = zbus::Result<()>> + Send + 'static,
{
    let row = adw::SwitchRow::builder()
        .title(title)
        .subtitle(subtitle)
        .active(on)
        .build();
    let w = window.clone();
    row.connect_active_notify(move |row| {
        let (w, call) = (w.clone(), set(row.is_active()));
        glib::spawn_future_local(async move {
            w.try_call(call).await;
        });
    });
    row
}

/// What others get to know.
fn privacy_group(
    window: &Rc<Window>,
    daemon: &DaemonProxy<'static>,
    [typing, receipts, photos, invites]: [bool; 4],
) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder()
        .title(gettext("Privacy"))
        .build();
    let d = daemon.clone();
    group.add(&switch(
        window,
        &gettext("Send Typing Notifications"),
        &gettext("Let others see when you’re writing"),
        typing,
        move |on| {
            let d = d.clone();
            async move { d.set_send_typing(on).await }
        },
    ));
    let d = daemon.clone();
    group.add(&switch(
        window,
        &gettext("Send Read Receipts"),
        &gettext("Let others see what you’ve read"),
        receipts,
        move |on| {
            let d = d.clone();
            async move { d.set_send_receipts(on).await }
        },
    ));
    let d = daemon.clone();
    group.add(&switch(
        window,
        &gettext("Remove Details From Photos"),
        &gettext("Send photos and videos without where, when, and how they were taken"),
        photos,
        move |on| {
            let d = d.clone();
            async move { d.set_clean_photos(on).await }
        },
    ));
    let (d, w) = (daemon.clone(), window.clone());
    group.add(&switch(
        window,
        &gettext("Hide Pictures on Invitations"),
        &gettext("Anyone can send one, with any picture"),
        invites,
        move |on| {
            crate::util::HIDE_INVITE_PICTURES.set(on);
            w.redraw_invitations();
            let d = d.clone();
            async move { d.set_hide_invite_pictures(on).await }
        },
    ));
    group
}

fn account_row(
    window: &Rc<Window>,
    dialog: &adw::PreferencesDialog,
    account: &Rc<Account>,
) -> adw::ActionRow {
    let status = match account.state.borrow().as_str() {
        state::CONNECTED => gettext("Connected"),
        state::CONNECTING => gettext("Connecting…"),
        state::OFFLINE => gettext("Offline"),
        state::SIGNED_OUT => gettext("Signed out by the server"),
        _ => account.error.borrow().clone(),
    };
    let row = action(&glib::markup_escape_text(&account.user_id));
    row.set_subtitle(&glib::markup_escape_text(&status));
    row.add_prefix(&marks::own_picture(window, account));
    let (w, a, d) = (window.clone(), account.clone(), dialog.downgrade());
    row.connect_activated(move |_| {
        if let Some(d) = d.upgrade() {
            show_account(&w, &a, &d);
        }
    });
    row
}

/// How chats show which account they're from.
fn mark_style(window: &Rc<Window>, daemon: &DaemonProxy<'static>) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(gettext("Mark Chats With"))
        .subtitle(gettext("Shows which account they’re from"))
        .build();
    let ring = gtk::ToggleButton::builder().label(gettext("Ring")).build();
    let badge = gtk::ToggleButton::builder()
        .label(gettext("Badge"))
        .group(&ring)
        .build();
    ring.set_active(!window.badges.get());
    badge.set_active(window.badges.get());
    let both = gtk::Box::builder()
        .valign(gtk::Align::Center)
        .css_classes(["linked"])
        .build();
    both.append(&ring);
    both.append(&badge);
    row.add_suffix(&both);
    let (w, d) = (window.clone(), daemon.clone());
    badge.connect_toggled(move |badge| {
        let on = badge.is_active();
        w.badges.set(on);
        w.show_marks();
        let (w, d) = (w.clone(), d.clone());
        glib::spawn_future_local(async move {
            let style = if on { "badge" } else { "ring" };
            w.try_call(async move { d.set_mark_style(style).await })
                .await;
        });
    });
    row
}

/// What marks an account's chats: a color, and for badges an icon.
fn mark_group(window: &Rc<Window>, account: &Rc<Account>) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder()
        .title(gettext("Mark on Chats"))
        .build();
    let part = |title: String, grid: &gtk::Grid| {
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(10)
            .margin_top(12)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .build();
        content.append(&gtk::Label::builder().label(title).xalign(0.0).build());
        content.append(grid);
        group.add(
            &adw::PreferencesRow::builder()
                .activatable(false)
                .focusable(false)
                .child(&content)
                .build(),
        );
    };
    let grid = |spacing| {
        gtk::Grid::builder()
            .column_homogeneous(true)
            .row_spacing(spacing)
            .build()
    };
    let (colors, icons) = (grid(10), grid(4));
    show_colors(window, account, &colors);
    part(gettext("Color"), &colors);
    if window.badges.get() {
        show_icons(window, account, &icons);
        part(gettext("Icon"), &icons);
    }
    group
}

/// How many go side by side.
const MARKS: i32 = 5;

fn show_colors(window: &Rc<Window>, account: &Rc<Account>, grid: &gtk::Grid) {
    while let Some(child) = grid.first_child() {
        grid.remove(&child);
    }
    let others: Vec<String> = window
        .accounts
        .borrow()
        .iter()
        .filter(|a| a.path != account.path)
        .map(|a| a.color.borrow().clone())
        .collect();
    let now = account.color.borrow().clone();
    let set = {
        let (window, account, grid) = (window.clone(), account.clone(), grid.downgrade());
        Rc::new(move |color: String| {
            let (window, account, grid) = (window.clone(), account.clone(), grid.clone());
            glib::spawn_future_local(async move {
                let (proxy, new) = (account.proxy.clone(), color.clone());
                let done = window.try_call(async move { proxy.set_color(&new).await });
                if done.await.is_none() {
                    return;
                }
                account.color.replace(color);
                window.show_marks();
                if let Some(grid) = grid.upgrade() {
                    show_colors(&window, &account, &grid);
                }
            });
        })
    };
    let swatch = |color: &str, at: i32| {
        let button = gtk::Button::builder()
            .halign(gtk::Align::Center)
            .css_classes(["swatch"])
            .build();
        if !color.is_empty() {
            button.add_css_class(&marks::swatch_class(color));
        }
        grid.attach(&button, at % MARKS, at / MARKS, 1, 1);
        button
    };
    let names = [
        gettext("Blue"),
        gettext("Green"),
        gettext("Orange"),
        gettext("Purple"),
        gettext("Yellow"),
        gettext("Teal"),
        gettext("Pink"),
        gettext("Red"),
        gettext("Slate"),
    ];
    let mut at = 0;
    for (color, name) in COLORS.into_iter().zip(names) {
        let button = swatch(color, at);
        button.set_tooltip_text(Some(&name));
        at += 1;
        if color == now {
            button.set_icon_name("object-select-symbolic");
        } else if others.iter().any(|o| alike(o, color)) {
            button.add_css_class("taken");
            button.set_sensitive(false);
            button.set_tooltip_text(Some(&gettext("Used by another account")));
        } else {
            let set = set.clone();
            button.connect_clicked(move |_| set(color.to_owned()));
        }
    }
    // Any other, which shows here once it's chosen.
    let own = !COLORS.contains(&&*now);
    let more = swatch(if own { &now } else { "" }, at);
    more.set_icon_name(if own {
        "object-select-symbolic"
    } else {
        "list-add-symbolic"
    });
    more.set_tooltip_text(Some(&gettext("Another Color…")));
    let w = window.clone();
    more.connect_clicked(move |_| {
        let (w, set, now) = (w.clone(), set.clone(), now.clone());
        glib::spawn_future_local(async move {
            let dialog = gtk::ColorDialog::builder()
                .title(gettext("Choose Color"))
                .with_alpha(false)
                .build();
            let now = gdk::RGBA::parse(&now).ok();
            let chosen = dialog.choose_rgba_future(Some(&w.window), now.as_ref());
            if let Ok(color) = chosen.await {
                let part = |p: f32| (p.clamp(0.0, 1.0) * 255.0).round() as u8;
                let (r, g, b) = (part(color.red()), part(color.green()), part(color.blue()));
                set(format!("#{r:02x}{g:02x}{b:02x}"));
            }
        });
    });
}

fn show_icons(window: &Rc<Window>, account: &Rc<Account>, grid: &gtk::Grid) {
    while let Some(child) = grid.first_child() {
        grid.remove(&child);
    }
    let accounts = window.accounts.borrow().clone();
    let others: Vec<String> = accounts
        .iter()
        .filter(|a| a.path != account.path)
        .map(|a| a.icon.borrow().clone())
        .collect();
    for (at, icon) in (0..).zip(ICONS) {
        let button = gtk::Button::builder()
            .icon_name(marks::icon(icon))
            .halign(gtk::Align::Center)
            .css_classes(["flat", "account-icon"])
            .build();
        grid.attach(&button, at % MARKS, at / MARKS, 1, 1);
        if *account.icon.borrow() == icon {
            button.add_css_class("chosen");
            continue;
        }
        if others.iter().any(|o| o == icon) {
            button.add_css_class("taken");
            button.set_sensitive(false);
            button.set_tooltip_text(Some(&gettext("Used by another account")));
            continue;
        }
        let (window, account, grid) = (window.clone(), account.clone(), grid.downgrade());
        button.connect_clicked(move |_| {
            let (window, account, grid) = (window.clone(), account.clone(), grid.clone());
            glib::spawn_future_local(async move {
                let proxy = account.proxy.clone();
                let done = window.try_call(async move { proxy.set_icon(icon).await });
                if done.await.is_none() {
                    return;
                }
                account.icon.replace(icon.to_owned());
                window.show_marks();
                if let Some(grid) = grid.upgrade() {
                    show_icons(&window, &account, &grid);
                }
            });
        });
    }
}

/// All there is to set about one account.
fn show_account(window: &Rc<Window>, account: &Rc<Account>, dialog: &adw::PreferencesDialog) {
    let group = |title: String| adw::PreferencesGroup::builder().title(title).build();
    let page = |title: String, show: fn(&Rc<Window>, &Rc<Account>, &adw::PreferencesDialog)| {
        let row = action(&title);
        let (w, a, d) = (window.clone(), account.clone(), dialog.downgrade());
        row.connect_activated(move |_| {
            if let Some(d) = d.upgrade() {
                show(&w, &a, &d);
            }
        });
        row
    };
    // These ask in a window of their own.
    let closing = |title: String, show: fn(&Rc<Window>, &Rc<Account>)| {
        let row = plain_row(&title);
        let (w, a, d) = (window.clone(), account.clone(), dialog.downgrade());
        row.connect_activated(move |_| {
            if let Some(d) = d.upgrade() {
                d.close();
            }
            show(&w, &a);
        });
        row
    };

    let own = group(gettext("Account"));
    own.add(&page(gettext("Profile"), profile::show));
    let manage = plain_row(&gettext("Manage Account…"));
    // On the server's web site.
    manage.add_suffix(&gtk::Image::from_icon_name("adw-external-link-symbolic"));
    let (w, a) = (window.clone(), account.clone());
    manage.connect_activated(move |_| profile::manage_account(&w, &a));
    own.add(&manage);
    own.add(&closing(gettext("Sign Out…"), confirm_sign_out));

    let chats = group(gettext("Chats"));
    chats.add(&page(gettext("Notifications"), show_notifications));
    chats.add(&page(gettext("Emoji and Stickers"), |w, a, d| {
        let (window, a, d) = (w.clone(), a.clone(), d.clone());
        w.opens("emoji", async move { emoji::show(&window, &a, &d) });
    }));
    chats.add(&page(gettext("Ignored People"), show_ignored));
    chats.add(&page(gettext("Rooms You’ve Left"), profile::left_rooms));

    let security = group(gettext("Security"));
    if account.verified.get() {
        let verified = adw::ActionRow::builder()
            .title(gettext("This device is verified"))
            .build();
        verified.add_prefix(&gtk::Image::from_icon_name("device-verified-symbolic"));
        security.add(&verified);
    } else {
        security.add(&closing(gettext("Verify This Device…"), |w, a| {
            verify::show(w, a);
        }));
    }
    security.add(&verified_only(window, account, dialog));
    security.add(&page(gettext("Sessions"), profile::sessions));
    match account.recovery.borrow().as_str() {
        "" => {}
        "disabled" if account.verified.get() => {
            security.add(&closing(gettext("Set Up Recovery…"), set_up_recovery));
        }
        "disabled" => {}
        _ => security.add(&closing(
            gettext("Lost Your Recovery Key?"),
            profile::start_over,
        )),
    }
    security.add(&page(gettext("Encryption Keys"), |w, a, d| {
        let (window, a, d) = (w.clone(), a.clone(), d.clone());
        w.opens("keys", async move { keys::show(&window, &a, &d) });
    }));
    let mut groups = vec![&own, &chats, &security];
    let mark = mark_group(window, account);
    if window.several() {
        groups.insert(0, &mark);
    }
    profile::subpage(dialog, &account.user_id, &groups);
}

/// Whether devices that nobody has verified are left out. Letting them in is
/// asked about.
fn verified_only(
    window: &Rc<Window>,
    account: &Rc<Account>,
    dialog: &adw::PreferencesDialog,
) -> adw::SwitchRow {
    let row = adw::SwitchRow::builder()
        .title(gettext("Send to Verified Devices Only"))
        .subtitle(gettext(
            "Unverified devices can’t read your encrypted messages",
        ))
        .active(account.verified_only.get())
        .build();
    let (w, a, d) = (window.clone(), account.clone(), dialog.downgrade());
    row.connect_active_notify(move |row| {
        let on = row.is_active();
        if on == a.verified_only.get() {
            return;
        }
        // A click doesn't focus a switch. Once the question is gone, the page
        // would scroll to what had the focus before.
        row.grab_focus();
        let (w, a, row) = (w.clone(), a.clone(), row.clone());
        let set = move |on| {
            let window = w.clone();
            window.once("verified only", async move {
                w.set_verified_only(&a, on).await;
                row.set_active(a.verified_only.get());
            });
        };
        if on {
            set(true);
            return;
        }
        let ask = adw::AlertDialog::new(
            Some(&gettext("Include Unverified Devices?")),
            Some(&gettext(
                "Accounts on unverified devices may not be who they claim. Including them can allow unintended recipients to read your encrypted messages. If you accept this risk, please select Continue.",
            )),
        );
        ask.add_responses(&[
            ("cancel", &gettext("_Cancel")),
            ("continue", &gettext("C_ontinue")),
        ]);
        ask.set_response_appearance("continue", adw::ResponseAppearance::Destructive);
        ask.set_default_response(Some("cancel"));
        ask.set_close_response("cancel");
        let d = d.upgrade();
        ask.choose(d.as_ref(), gtk::gio::Cancellable::NONE, move |answer| {
            set(answer != "continue");
        });
    });
    row
}

/// What notifies on all the user's devices, and words that do like a mention,
/// with ways to add and remove them.
fn show_notifications(window: &Rc<Window>, account: &Rc<Account>, dialog: &adw::PreferencesDialog) {
    let (window, account, dialog) = (window.clone(), account.clone(), dialog.clone());
    let w = window.clone();
    w.opens(&format!("notifications {}", account.path), async move {
        let proxy = account.proxy.clone();
        let got = window.try_call(async move {
            Ok((
                proxy.get_notify().await?,
                proxy.get_notify_level().await?,
                proxy.list_keywords().await?,
            ))
        });
        let Some((on, level, list)) = got.await else {
            return;
        };
        let general = adw::PreferencesGroup::builder()
            .description(gettext("These apply to all your devices."))
            .build();
        let proxy = account.proxy.clone();
        let enabled = switch(
            &window,
            &gettext("Notifications"),
            &gettext("Otherwise, no room notifies you"),
            on,
            move |on| {
                let proxy = proxy.clone();
                async move { proxy.set_notify(on).await }
            },
        );
        let levels = ["all", "direct", "mentions"];
        let names = [
            gettext("All Messages"),
            gettext("Direct Chats and Mentions"),
            gettext("Mentions Only"),
        ];
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let which = adw::ComboRow::builder()
            .title(gettext("Default for Rooms"))
            .subtitle(gettext("Each room can have its own in its details"))
            .model(&gtk::StringList::new(&names))
            .selected(levels.iter().position(|l| *l == level).unwrap_or(0) as u32)
            .sensitive(on)
            .build();
        let row = which.clone();
        enabled.connect_active_notify(move |e| row.set_sensitive(e.is_active()));
        let (w, a) = (window.clone(), account.clone());
        which.connect_selected_notify(move |row| {
            let level = levels[row.selected() as usize % levels.len()];
            let (w, proxy) = (w.clone(), a.proxy.clone());
            glib::spawn_future_local(async move {
                w.try_call(async move { proxy.set_notify_level(level).await })
                    .await;
            });
        });
        general.add(&enabled);
        general.add(&which);
        let group = adw::PreferencesGroup::builder()
            .title(gettext("Words That Notify You"))
            .description(gettext(
                "Messages with these words notify you like a mention does.",
            ))
            .build();
        let add = adw::EntryRow::builder()
            .title(gettext("Add a Word"))
            .show_apply_button(true)
            .build();
        group.add(&add);
        for word in list {
            group.add(&word_row(&window, &account, &group, &word));
        }
        let (w, a, g) = (window.clone(), account.clone(), group.downgrade());
        add.connect_apply(move |add| {
            let word = add.text().trim().to_owned();
            if word.is_empty() {
                return;
            }
            let (w, a, g, add) = (w.clone(), a.clone(), g.clone(), add.clone());
            glib::spawn_future_local(async move {
                let (proxy, new) = (a.proxy.clone(), word.clone());
                let done = w.try_call(async move { proxy.set_keyword(&new, true).await });
                if done.await.is_some()
                    && let Some(g) = g.upgrade()
                {
                    add.set_text("");
                    g.add(&word_row(&w, &a, &g, &word));
                }
            });
        });
        profile::subpage(&dialog, &gettext("Notifications"), &[&general, &group]);
    });
}

fn word_row(
    window: &Rc<Window>,
    account: &Rc<Account>,
    group: &adw::PreferencesGroup,
    word: &str,
) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(glib::markup_escape_text(word))
        .build();
    let remove = gtk::Button::builder()
        .icon_name("user-trash-symbolic")
        .tooltip_text(gettext("Remove"))
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .build();
    let (w, proxy, word) = (window.clone(), account.proxy.clone(), word.to_owned());
    let (g, r) = (group.downgrade(), row.downgrade());
    remove.connect_clicked(move |_| {
        let (w, proxy, word) = (w.clone(), proxy.clone(), word.clone());
        let (g, r) = (g.clone(), r.clone());
        glib::spawn_future_local(async move {
            let done = w.try_call(async move { proxy.set_keyword(&word, false).await });
            if done.await.is_some()
                && let (Some(g), Some(r)) = (g.upgrade(), r.upgrade())
            {
                g.remove(&r);
            }
        });
    });
    row.add_suffix(&remove);
    row
}

/// Those the user ignores, and a way to stop.
fn show_ignored(window: &Rc<Window>, account: &Rc<Account>, dialog: &adw::PreferencesDialog) {
    let (window, account, dialog) = (window.clone(), account.clone(), dialog.clone());
    let w = window.clone();
    w.opens(&format!("ignored {}", account.path), async move {
        let rooms = account.rooms.clone();
        let list = window.try_call(async move { rooms.list_ignored().await });
        let Some(list) = list.await else { return };
        let group = adw::PreferencesGroup::builder()
            .description(if list.is_empty() {
                gettext("You aren’t ignoring anyone.")
            } else {
                gettext("You don’t see their messages in any room.")
            })
            .build();
        for id in list {
            let row = adw::ActionRow::builder()
                .title(glib::markup_escape_text(&id))
                .build();
            let stop = gtk::Button::builder()
                .label(gettext("Stop Ignoring"))
                .valign(gtk::Align::Center)
                .build();
            let (w, a, g, r) = (
                window.clone(),
                account.clone(),
                group.clone(),
                row.downgrade(),
            );
            stop.connect_clicked(move |_| {
                let (g, r) = (g.clone(), r.clone());
                people::set_ignored(&w, &a, &id, false, move || {
                    if let Some(r) = r.upgrade() {
                        g.remove(&r);
                    }
                });
            });
            row.add_suffix(&stop);
            group.add(&row);
        }
        let page = adw::PreferencesPage::new();
        page.add(&group);
        let view = adw::ToolbarView::new();
        view.add_top_bar(&adw::HeaderBar::new());
        view.set_content(Some(&page));
        dialog.push_subpage(&adw::NavigationPage::new(&view, &gettext("Ignored People")));
    });
}

fn confirm_sign_out(window: &Rc<Window>, account: &Rc<Account>) {
    let mut body = gettext("This deletes the account’s messages from this device.");
    if account.recovery.borrow().as_str() != "enabled" {
        body.push(' ');
        body.push_str(&gettext(
            "Recovery isn’t set up here: if this is your only device, your encrypted messages will be lost.",
        ));
    }
    let ask = adw::AlertDialog::new(
        Some(&fill(
            &gettext("Sign Out of {account}?"),
            &[("account", &account.user_id)],
        )),
        Some(&body),
    );
    ask.add_responses(&[
        ("cancel", &gettext("_Cancel")),
        ("out", &gettext("_Sign Out")),
    ]);
    ask.set_response_appearance("out", adw::ResponseAppearance::Destructive);
    let (w, a) = (window.clone(), account.clone());
    ask.connect_response(Some("out"), move |_, _| {
        let (w, a) = (w.clone(), a.clone());
        glib::spawn_future_local(async move { w.remove_account(&a).await });
    });
    ask.present(Some(&window.window));
}

fn set_up_recovery(window: &Rc<Window>, account: &Rc<Account>) {
    let (window, proxy) = (window.clone(), account.encryption.clone());
    let w = window.clone();
    w.once("recovery", async move {
        window.toast(&gettext("Making a recovery key…"));
        let Some(key) = window
            .try_call(async move { proxy.enable_recovery().await })
            .await
        else {
            return;
        };
        show_key(&window, key);
    });
}

pub fn show_key(window: &Rc<Window>, key: String) {
    let ask = adw::AlertDialog::new(
        Some(&gettext("Save Your Recovery Key")),
        Some(&gettext(
            "Keep it somewhere safe, like a password manager. With it you can read your encrypted messages on a new device. It won’t be shown again.",
        )),
    );
    let label = gtk::Label::builder()
        .label(&key)
        .selectable(true)
        .wrap(true)
        .justify(gtk::Justification::Center)
        .css_classes(["recovery-key"])
        .build();
    ask.set_extra_child(Some(&label));
    ask.add_responses(&[
        ("copy", &gettext("_Copy and Close")),
        ("done", &gettext("I _Saved It")),
    ]);
    ask.set_response_appearance("done", adw::ResponseAppearance::Suggested);
    let w = window.clone();
    ask.connect_response(None, move |_, response| match response {
        "done" => {}
        "copy" => {
            w.window.clipboard().set_text(&key);
            w.toast(&gettext("Recovery key copied"));
        }
        // Not lost to a stray key press.
        _ => {
            let (w, key) = (w.clone(), key.clone());
            glib::idle_add_local_once(move || show_key(&w, key));
        }
    });
    ask.present(Some(&window.window));
}

/// A row that leads to a page.
fn action(title: &str) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(title)
        .activatable(true)
        .build();
    row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    row
}
