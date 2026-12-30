//! The user's own name, picture and sessions, and starting over without the
//! recovery key.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;

use adw::prelude::*;
use adw::{gio, glib, gtk};
use spoon_dbus::Dict;

use crate::client::{self, run};
use crate::i18n::{fill, gettext};
use crate::util::{flag, load_avatar, number, spinner, text};
use crate::window::{Account, Window};
use crate::{prefs, timefmt};

/// A page inside a preferences dialog.
pub fn subpage(dialog: &adw::PreferencesDialog, title: &str, groups: &[&adw::PreferencesGroup]) {
    let page = adw::PreferencesPage::new();
    for group in groups {
        page.add(*group);
    }
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(&page));
    dialog.push_subpage(&adw::NavigationPage::new(&view, title));
}

/// A picture with buttons to choose another one or remove it. `set` gets the
/// new one's path, or "".
pub fn picture<Fut>(
    window: &Rc<Window>,
    account: &Rc<Account>,
    name: &str,
    uri: &str,
    set: impl Fn(String) -> Fut + 'static,
) -> gtk::Widget
where
    Fut: Future<Output = zbus::Result<()>> + Send + 'static,
{
    let avatar = adw::Avatar::new(96, Some(name), true);
    load_avatar(&avatar, &account.proxy, uri);
    let choose = gtk::Button::builder()
        .label(gettext("_Change Picture…"))
        .use_underline(true)
        .css_classes(["pill"])
        .build();
    let remove = gtk::Button::builder()
        .icon_name("user-trash-symbolic")
        .tooltip_text(gettext("Remove Picture"))
        .css_classes(["circular"])
        .valign(gtk::Align::Center)
        .visible(!uri.is_empty())
        .build();
    let buttons = gtk::Box::builder()
        .spacing(12)
        .halign(gtk::Align::Center)
        .build();
    buttons.append(&choose);
    buttons.append(&remove);
    let body = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .build();
    body.append(&avatar);
    body.append(&buttons);
    let set = Rc::new(set);
    {
        let (w, set) = (window.clone(), set.clone());
        let (avatar, remove) = (avatar.clone(), remove.clone());
        choose.connect_clicked(move |button| {
            let (w, set, button) = (w.clone(), set.clone(), button.clone());
            let (avatar, remove) = (avatar.clone(), remove.clone());
            glib::spawn_future_local(async move {
                let filter = gtk::FileFilter::new();
                filter.add_mime_type("image/*");
                let dialog = gtk::FileDialog::builder()
                    .title(gettext("Choose Picture"))
                    .default_filter(&filter)
                    .build();
                let Ok(file) = dialog.open_future(Some(&w.window)).await else {
                    return;
                };
                let Some(path) = file.path() else { return };
                button.set_sensitive(false);
                let call = set(path.to_string_lossy().into_owned());
                if w.try_call(call).await.is_some() {
                    let read = gio::spawn_blocking(move || {
                        crate::util::decode(&std::fs::read(path).ok()?)
                    });
                    let shown = read.await.ok().flatten();
                    avatar.set_custom_image(shown.as_ref());
                    remove.set_visible(true);
                }
                button.set_sensitive(true);
            });
        });
    }
    let w = window.clone();
    remove.connect_clicked(move |button| {
        let (w, call) = (w.clone(), set(String::new()));
        let (avatar, button) = (avatar.clone(), button.clone());
        glib::spawn_future_local(async move {
            if w.try_call(call).await.is_some() {
                avatar.set_custom_image(adw::gdk::Paintable::NONE);
                button.set_visible(false);
            }
        });
    });
    body.upcast()
}

/// A row for a text that's changed when the check mark is pressed.
pub fn field<Fut>(
    window: &Rc<Window>,
    title: &str,
    value: &str,
    set: impl Fn(String) -> Fut + 'static,
) -> adw::EntryRow
where
    Fut: Future<Output = zbus::Result<()>> + Send + 'static,
{
    let row = adw::EntryRow::builder()
        .title(title)
        .text(value)
        .show_apply_button(true)
        .build();
    let w = window.clone();
    row.connect_apply(move |row| {
        let (w, call) = (w.clone(), set(row.text().trim().to_owned()));
        glib::spawn_future_local(async move {
            if w.try_call(call).await.is_some() {
                w.toast(&gettext("Changed"));
            }
        });
    });
    row
}

pub fn show(window: &Rc<Window>, account: &Rc<Account>, dialog: &adw::PreferencesDialog) {
    let (window, account, dialog) = (window.clone(), account.clone(), dialog.clone());
    let w = window.clone();
    w.opens(&format!("profile {}", account.path), async move {
        let proxy = account.proxy.clone();
        let got = window.try_call(async move { proxy.get_profile().await });
        let Some((name, uri)) = got.await else { return };
        let top = adw::PreferencesGroup::new();
        let shown = if name.is_empty() {
            &account.user_id
        } else {
            &name
        };
        let proxy = account.proxy.clone();
        top.add(&picture(&window, &account, shown, &uri, move |path| {
            let proxy = proxy.clone();
            async move { proxy.set_picture(&path).await }
        }));
        let group = adw::PreferencesGroup::builder()
            .description(gettext("Everyone you talk to sees your name and picture."))
            .build();
        let proxy = account.proxy.clone();
        group.add(&field(&window, &gettext("Name"), &name, move |name| {
            let proxy = proxy.clone();
            async move { proxy.set_display_name(&name).await }
        }));
        let id = adw::ActionRow::builder()
            .title(gettext("Matrix ID"))
            .subtitle(glib::markup_escape_text(&account.user_id))
            .subtitle_selectable(true)
            .css_classes(["property"])
            .build();
        group.add(&id);
        subpage(&dialog, &gettext("Profile"), &[&top, &group]);
    });
}

/// The server's own page, for the password and the like.
pub fn manage_account(window: &Rc<Window>, account: &Rc<Account>) {
    let (window, proxy) = (window.clone(), account.proxy.clone());
    let w = window.clone();
    w.opens("manage", async move {
        let page = window.try_call(async move { proxy.get_account_page().await });
        match page.await.as_deref() {
            None => {}
            Some("") => window.toast(&gettext("Your server has no page for this")),
            Some(page) => open_page(&window, page).await,
        }
    });
}

/// Rooms the user has left: a way back, and a way to be rid of them.
pub fn left_rooms(window: &Rc<Window>, account: &Rc<Account>, dialog: &adw::PreferencesDialog) {
    let (window, account, dialog) = (window.clone(), account.clone(), dialog.clone());
    let w = window.clone();
    w.opens(&format!("left {}", account.path), async move {
        let rooms = account.rooms.clone();
        let list = window.try_call(async move { rooms.list_left().await });
        let Some(list) = list.await else { return };
        let group = adw::PreferencesGroup::new();
        group.set_description(Some(&if list.is_empty() {
            gettext("None that this device knows of.")
        } else {
            gettext("Forgetting a room removes it, with its messages, from your account.")
        }));
        for room in &list {
            let (id, name) = (text(room, "id"), text(room, "name"));
            let row = adw::ActionRow::builder()
                .title(glib::markup_escape_text(&name))
                .title_lines(1)
                .build();
            let avatar = adw::Avatar::new(32, Some(&name), true);
            load_avatar(&avatar, &account.proxy, &text(room, "avatar"));
            row.add_prefix(&avatar);
            let back = gtk::Button::builder()
                .label(gettext("Rejoin"))
                .valign(gtk::Align::Center)
                .build();
            let (w, a, d, i) = (window.clone(), account.clone(), dialog.clone(), id.clone());
            back.connect_clicked(move |button| {
                let (w, a, d, id) = (w.clone(), a.clone(), d.clone(), i.clone());
                let button = button.clone();
                button.set_sensitive(false);
                glib::spawn_future_local(async move {
                    let rooms = a.rooms.clone();
                    let joined = w.try_call(async move { rooms.join_room(&id).await });
                    if let Some(id) = joined.await {
                        d.close();
                        w.open_when_there(crate::window::key(a.path.as_str(), &id));
                    }
                    button.set_sensitive(true);
                });
            });
            let forget = gtk::Button::builder()
                .icon_name("user-trash-symbolic")
                .tooltip_text(gettext("Forget"))
                .valign(gtk::Align::Center)
                .css_classes(["flat"])
                .build();
            let (w, a) = (window.clone(), account.clone());
            let (g, r) = (group.downgrade(), row.downgrade());
            forget.connect_clicked(move |_| {
                let (w, rooms, id) = (w.clone(), a.rooms.clone(), id.clone());
                let (g, r) = (g.clone(), r.clone());
                glib::spawn_future_local(async move {
                    let done = w.try_call(async move { rooms.forget_room(&id).await });
                    if done.await.is_some()
                        && let (Some(g), Some(r)) = (g.upgrade(), r.upgrade())
                    {
                        g.remove(&r);
                    }
                });
            });
            row.add_suffix(&back);
            row.add_suffix(&forget);
            group.add(&row);
        }
        subpage(&dialog, &gettext("Rooms You’ve Left"), &[&group]);
    });
}

/// Where the account is signed in.
pub fn sessions(window: &Rc<Window>, account: &Rc<Account>, dialog: &adw::PreferencesDialog) {
    let (window, account, dialog) = (window.clone(), account.clone(), dialog.clone());
    let w = window.clone();
    w.opens(&format!("sessions {}", account.path), async move {
        let proxy = account.proxy.clone();
        let got = window.try_call(async move { proxy.list_sessions().await });
        let Some(list) = got.await else { return };
        let here = adw::PreferencesGroup::builder()
            .title(gettext("This Device"))
            .build();
        let others = adw::PreferencesGroup::builder()
            .title(gettext("Other Sessions"))
            .description(gettext(
                "Sign out the ones you don’t know or no longer use.",
            ))
            .visible(list.iter().any(|s| !flag(s, "current")))
            .build();
        for session in &list {
            let group = if flag(session, "current") {
                &here
            } else {
                &others
            };
            group.add(&session_row(&window, &account, &others, session));
        }
        subpage(&dialog, &gettext("Sessions"), &[&here, &others]);
    });
}

fn session_row(
    window: &Rc<Window>,
    account: &Rc<Account>,
    group: &adw::PreferencesGroup,
    session: &Dict,
) -> adw::ExpanderRow {
    let id = text(session, "id");
    let name = match text(session, "name") {
        n if n.is_empty() => id.clone(),
        n => n,
    };
    let current = flag(session, "current");
    let mut about = vec![];
    let seen = number(session, "seen");
    if !current && seen > 0 {
        let when = timefmt::message(seen);
        about.push(fill(&gettext("Last used {when}"), &[("when", &when)]));
    }
    if !flag(session, "verified") {
        about.push(gettext("Not verified"));
    }
    let row = adw::ExpanderRow::builder()
        .title(glib::markup_escape_text(&name))
        .title_lines(1)
        .subtitle(about.join(" · "))
        .build();
    let icon = if flag(session, "verified") {
        "device-verified-symbolic"
    } else {
        "dialog-warning-symbolic"
    };
    row.add_prefix(&gtk::Image::from_icon_name(icon));
    let (proxy, i, r) = (account.proxy.clone(), id.clone(), row.downgrade());
    row.add_row(&field(window, &gettext("Name"), &name, move |name| {
        if let Some(r) = r.upgrade() {
            r.set_title(&glib::markup_escape_text(&name));
        }
        let (proxy, id) = (proxy.clone(), i.clone());
        async move { proxy.rename_session(&id, &name).await }
    }));
    let property = |title: String, value: &str| {
        adw::ActionRow::builder()
            .title(title)
            .subtitle(glib::markup_escape_text(value))
            .subtitle_selectable(true)
            .css_classes(["property"])
            .build()
    };
    row.add_row(&property(gettext("Session ID"), &id));
    let address = text(session, "address");
    if !address.is_empty() {
        row.add_row(&property(gettext("Network Address"), &address));
    }
    if !current {
        let out = adw::ActionRow::builder()
            .title(gettext("Sign Out…"))
            .activatable(true)
            .css_classes(["error"])
            .build();
        let (w, a) = (window.clone(), account.clone());
        let (g, r) = (group.downgrade(), row.downgrade());
        out.connect_activated(move |_| {
            let (g, r) = (g.clone(), r.clone());
            end_session(&w, &a, &id, &name, move || {
                if let (Some(g), Some(r)) = (g.upgrade(), r.upgrade()) {
                    g.remove(&r);
                }
            });
        });
        row.add_row(&out);
    }
    row
}

/// Signs another session out: on the server's own page, or here with the
/// password.
fn end_session(
    window: &Rc<Window>,
    account: &Rc<Account>,
    id: &str,
    name: &str,
    done: impl Fn() + Clone + 'static,
) {
    let (window, account) = (window.clone(), account.clone());
    let (id, name) = (id.to_owned(), name.to_owned());
    glib::spawn_future_local(async move {
        let (proxy, i) = (account.proxy.clone(), id.clone());
        let page = window.try_call(async move { proxy.get_session_page(&i).await });
        let Some(page) = page.await else { return };
        if !page.is_empty() {
            open_page(&window, &page).await;
            return;
        }
        let title = fill(&gettext("Sign Out {session}?"), &[("session", &name)]);
        let body = gettext("Your account’s password is needed for this.");
        let w = window.clone();
        ask_password(&window, &title, &body, &gettext("_Sign Out"), move |pass| {
            let (w, done, proxy) = (w.clone(), done.clone(), account.proxy.clone());
            let id = id.clone();
            glib::spawn_future_local(async move {
                let call = async move { proxy.end_session(&id, &pass).await };
                if w.try_call(call).await.is_some() {
                    done();
                }
            });
        });
    });
}

async fn open_page(window: &Rc<Window>, page: &str) {
    let opened = gtk::UriLauncher::new(page)
        .launch_future(Some(&window.window))
        .await;
    if let Err(e) = opened {
        window.toast(e.message());
    }
}

fn ask_password(
    window: &Rc<Window>,
    title: &str,
    body: &str,
    button: &str,
    done: impl Fn(String) + 'static,
) {
    let ask = adw::AlertDialog::new(Some(title), Some(body));
    let entry = adw::PasswordEntryRow::builder()
        .title(gettext("Password"))
        .activates_default(true)
        .build();
    let group = adw::PreferencesGroup::new();
    group.add(&entry);
    ask.set_extra_child(Some(&group));
    ask.add_responses(&[("cancel", &gettext("_Cancel")), ("go", button)]);
    ask.set_response_appearance("go", adw::ResponseAppearance::Destructive);
    ask.set_default_response(Some("go"));
    ask.set_response_enabled("go", false);
    let a = ask.downgrade();
    entry.connect_changed(move |e| {
        if let Some(a) = a.upgrade() {
            a.set_response_enabled("go", !e.text().is_empty());
        }
    });
    ask.set_focus(Some(&entry));
    ask.connect_response(Some("go"), move |_, _| done(entry.text().to_string()));
    ask.present(Some(&window.window));
}

/// Asks, then gives the account a new identity and a new recovery key.
pub fn start_over(window: &Rc<Window>, account: &Rc<Account>) {
    let ask = adw::AlertDialog::new(
        Some(&gettext("Start Over Without the Recovery Key?")),
        Some(&gettext(
            "Do this only if you’ve lost the key and have no other device that’s verified. Encrypted messages you can’t read now will be lost, your other devices need to be verified again, and the people who verified you will be told that your identity changed.",
        )),
    );
    ask.add_responses(&[
        ("cancel", &gettext("_Cancel")),
        ("go", &gettext("_Start Over")),
    ]);
    ask.set_response_appearance("go", adw::ResponseAppearance::Destructive);
    let (w, a) = (window.clone(), account.clone());
    ask.connect_response(Some("go"), move |_, _| {
        let (w, a) = (w.clone(), a.clone());
        glib::spawn_future_local(async move {
            let proxy = a.encryption.clone();
            let page = w.try_call(async move { proxy.begin_reset().await }).await;
            let Some(page) = page else { return };
            if page.is_empty() {
                let (w2, a2) = (w.clone(), a.clone());
                ask_password(
                    &w,
                    &gettext("Start Over"),
                    &gettext("Your account’s password is needed for this."),
                    &gettext("_Start Over"),
                    move |pass| finish_reset(&w2, &a2, pass),
                );
            } else {
                open_page(&w, &page).await;
                finish_reset(&w, &a, String::new());
            }
        });
    });
    ask.present(Some(&window.window));
}

/// Waits for the user to approve it on the page, or tries the password.
fn finish_reset(window: &Rc<Window>, account: &Rc<Account>, password: String) {
    let wait = adw::AlertDialog::new(
        Some(&gettext("Starting Over…")),
        Some(&if password.is_empty() {
            gettext("Approve it on the page that opened in your browser, then come back here.")
        } else {
            gettext("This can take a moment.")
        }),
    );
    wait.set_extra_child(Some(&spinner()));
    wait.add_response("cancel", &gettext("_Cancel"));
    let over = Rc::new(Cell::new(false));
    let (o, proxy) = (over.clone(), account.encryption.clone());
    wait.connect_response(None, move |_, _| {
        if !o.get() {
            let proxy = proxy.clone();
            client::finally(async move {
                let _ = proxy.cancel_reset().await;
            });
        }
    });
    wait.present(Some(&window.window));
    let (window, proxy) = (window.clone(), account.encryption.clone());
    let shown = RefCell::new(Some(wait));
    glib::spawn_future_local(async move {
        let done = run(async move { proxy.finish_reset(&password).await }).await;
        let cancelled = shown.borrow().as_ref().is_some_and(|w| !w.is_mapped());
        over.set(true);
        if let Some(wait) = shown.take() {
            wait.force_close();
        }
        match done {
            // Cancelled, but it was too late: the key matters all the same.
            Ok(key) => prefs::show_key(&window, key),
            Err(_) if cancelled => {}
            Err(e) => window.toast(&client::explain(&e)),
        }
    });
}
