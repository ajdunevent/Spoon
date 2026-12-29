//! Signing in, starting and joining chats, About, and quitting.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use adw::prelude::*;
use adw::{glib, gtk};
use spoon_dbus::{DaemonProxy, Dict};

use crate::client::{self, run};
use crate::explore;
use crate::i18n::{fill, gettext};
use crate::util::{load_avatar, spinner, text};
use crate::window::{Account, Window, key};

/// A dialog with a form, a place for an error, and a button.
struct Form {
    dialog: adw::Dialog,
    group: adw::PreferencesGroup,
    error: gtk::Label,
    spinner: gtk::Widget,
    button: gtk::Button,
}

impl Form {
    fn new(title: &str, description: &str, button: &str) -> Self {
        let group = adw::PreferencesGroup::builder()
            .description(description)
            .build();
        let error = gtk::Label::builder()
            .wrap(true)
            .css_classes(["error"])
            .visible(false)
            .build();
        let button = gtk::Button::builder()
            .label(button)
            .use_underline(true)
            .css_classes(["pill", "suggested-action"])
            .halign(gtk::Align::Center)
            .build();
        let spinner = spinner();
        spinner.set_visible(false);
        let body = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(18)
            .margin_top(12)
            .margin_bottom(24)
            .margin_start(12)
            .margin_end(12)
            .build();
        body.append(&group);
        body.append(&error);
        body.append(&spinner);
        body.append(&button);
        let view = adw::ToolbarView::new();
        view.add_top_bar(&adw::HeaderBar::new());
        view.set_content(Some(&adw::Clamp::builder().child(&body).build()));
        let dialog = adw::Dialog::builder()
            .title(title)
            .content_width(420)
            .child(&view)
            .build();
        Self {
            dialog,
            group,
            error,
            spinner,
            button,
        }
    }

    fn busy(&self, busy: bool) {
        self.spinner.set_visible(busy);
        self.button.set_sensitive(!busy);
        self.group.set_sensitive(!busy);
        if busy {
            self.error.set_visible(false);
        }
    }

    fn fail(&self, why: &str) {
        self.busy(false);
        self.error.set_label(why);
        self.error.set_visible(true);
    }

    /// Which account it's for, when there are several.
    fn account_chooser(&self, window: &Window) -> impl Fn() -> Option<Rc<Account>> + 'static {
        let accounts = window.accounts_in_order();
        let names: Vec<&str> = accounts.iter().map(|a| a.user_id.as_str()).collect();
        let row = adw::ComboRow::builder()
            .title(gettext("Account"))
            .model(&gtk::StringList::new(&names))
            .visible(accounts.len() > 1)
            .build();
        self.group.add(&row);
        move || accounts.get(row.selected() as usize).cloned()
    }
}

fn entry(title: &str) -> adw::EntryRow {
    adw::EntryRow::builder()
        .title(title)
        .input_hints(gtk::InputHints::NO_SPELLCHECK | gtk::InputHints::LOWERCASE)
        .build()
}

/// Enter in a row presses the button.
fn submits(row: &impl IsA<adw::EntryRow>, form: &Form) {
    let button = form.button.clone();
    row.as_ref().connect_entry_activated(move |_| {
        if button.is_sensitive() {
            button.emit_clicked();
        }
    });
}

/// Signs in: with the browser if the server can, with a password otherwise.
pub fn add_account(window: &Rc<Window>) {
    let form = Rc::new(Form::new(
        &gettext("Sign In"),
        &gettext("The server your Matrix account is on. You’ll sign in with your browser."),
        &gettext("_Continue"),
    ));
    let server = entry(&gettext("Server"));
    server.set_text("matrix.org");
    form.group.add(&server);
    submits(&server, &form);
    // An attempt under way, given up when the dialog closes.
    let login: Rc<RefCell<Option<String>>> = Rc::default();
    let going = login.clone();
    form.dialog.connect_closed(move |_| {
        if let Some(id) = going.take() {
            client::runtime().spawn(async move {
                if let Ok(bus) = client::bus().await
                    && let Ok(daemon) = DaemonProxy::new(&bus).await
                {
                    let _ = daemon.cancel_login(&id).await;
                }
            });
        }
    });
    let (w, f) = (window.clone(), form.clone());
    form.button.connect_clicked(move |_| {
        let name = server.text().trim().to_owned();
        if name.is_empty() {
            return;
        }
        f.busy(true);
        let (w, f, login) = (w.clone(), f.clone(), login.clone());
        glib::spawn_future_local(async move {
            match browser_login(&w, &f, &login, &name).await {
                Ok(()) => {}
                Err(zbus::Error::MethodError(error, _, _))
                    if error.as_str().ends_with(".NotSupported") =>
                {
                    f.dialog.close();
                    password_login(&w, &name);
                }
                Err(e) => f.fail(&client::explain(&e)),
            }
        });
    });
    form.dialog.present(Some(&window.window));
}

async fn browser_login(
    window: &Rc<Window>,
    form: &Rc<Form>,
    login: &Rc<RefCell<Option<String>>>,
    server: &str,
) -> zbus::Result<()> {
    let bus = client::bus().await?;
    let server = server.to_owned();
    let (daemon, id, url) = run(async move {
        let daemon = DaemonProxy::new(&bus).await?;
        let (id, url) = daemon.begin_login(&server).await?;
        zbus::Result::Ok((daemon, id, url))
    })
    .await?;
    login.replace(Some(id.clone()));
    let finished =
        client::forward(move || async move { daemon.receive_login_finished().await.ok() });
    open_page(window, &url);

    // Something to press if the browser didn't come up.
    form.group
        .set_description(Some(&gettext("Finish signing in with your browser.")));
    let again = gtk::Button::builder()
        .label(gettext("Open the Page Again"))
        .halign(gtk::Align::Center)
        .css_classes(["pill"])
        .build();
    let w = Rc::downgrade(window);
    again.connect_clicked(move |_| {
        if let Some(w) = w.upgrade() {
            open_page(&w, &url);
        }
    });
    let place = form.button.parent().and_downcast::<gtk::Box>();
    if let Some(place) = &place {
        place.append(&again);
        form.button.set_visible(false);
    }

    let mut result = Err(zbus::Error::Failure(gettext("The service has stopped")));
    while let Ok(signal) = finished.recv().await {
        let Ok(args) = signal.args() else { continue };
        if args.id == id {
            result = if args.error.is_empty() {
                Ok(args.account.clone())
            } else {
                Err(zbus::Error::Failure(args.error.clone()))
            };
            break;
        }
    }
    login.take();
    if let Some(place) = &place {
        place.remove(&again);
        form.button.set_visible(true);
    }
    let path = result?;
    form.dialog.close();
    window.window.present();
    window.add_account(path).await;
    window.ask_for_background();
    Ok(())
}

fn open_page(window: &Rc<Window>, url: &str) {
    let window = window.clone();
    let launcher = gtk::UriLauncher::new(url);
    glib::spawn_future_local(async move {
        if let Err(e) = launcher.launch_future(Some(&window.window)).await {
            window.toast(e.message());
        }
    });
}

/// For servers that only take passwords.
fn password_login(window: &Rc<Window>, server: &str) {
    let form = Rc::new(Form::new(
        &gettext("Sign In"),
        &gettext("This server signs you in with a password."),
        &gettext("_Sign In"),
    ));
    let user = entry(&gettext("Matrix ID, like @you:example.org"));
    if server.starts_with('@') {
        user.set_text(server);
    }
    let password = adw::PasswordEntryRow::builder()
        .title(gettext("Password"))
        .build();
    form.group.add(&user);
    form.group.add(&password);
    submits(&password, &form);
    let (w, f) = (window.clone(), form.clone());
    let url = server.contains("://").then(|| server.to_owned());
    form.button.connect_clicked(move |_| {
        f.busy(true);
        let (w, f, url) = (w.clone(), f.clone(), url.clone());
        let (user, password) = (user.text().to_string(), password.text().to_string());
        glib::spawn_future_local(async move {
            let added = async {
                let bus = client::bus().await?;
                run(async move {
                    let mut options = HashMap::new();
                    if let Some(url) = &url {
                        options.insert("homeserver", url.as_str().into());
                    }
                    DaemonProxy::new(&bus)
                        .await?
                        .add_account(&user, &password, options)
                        .await
                })
                .await
            };
            match added.await {
                Ok(path) => {
                    f.dialog.close();
                    w.add_account(path).await;
                    w.ask_for_background();
                }
                Err(e) => f.fail(&client::explain(&e)),
            }
        });
    });
    form.dialog.present(Some(&window.window));
}

/// Finishes a form that ends in a room: calls the daemon and opens the room.
fn opens_room<F, Fut>(window: &Rc<Window>, form: &Rc<Form>, call: F)
where
    F: Fn() -> Option<(Rc<Account>, Fut)> + 'static,
    Fut: Future<Output = zbus::Result<String>> + Send + 'static,
{
    let (w, f) = (window.clone(), form.clone());
    form.button.connect_clicked(move |_| {
        let Some((account, call)) = call() else {
            return;
        };
        f.busy(true);
        let (w, f) = (w.clone(), f.clone());
        glib::spawn_future_local(async move {
            match run(call).await {
                Ok(room) => {
                    f.dialog.close();
                    w.open_when_there(key(account.path.as_str(), &room));
                }
                Err(e) => f.fail(&client::explain(&e)),
            }
        });
    });
    form.dialog.present(Some(&window.window));
}

/// False, with a word about it, when nobody is signed in.
fn signed_in(window: &Rc<Window>) -> bool {
    let any = !window.accounts.borrow().is_empty();
    if !any {
        add_account(window);
    }
    any
}

/// `with`: whom to suggest, by their ID.
pub fn new_chat(window: &Rc<Window>, with: &str) {
    if signed_in(window) {
        explore::new_chat(window, with);
    }
}

/// `space`: where to put it, with its account.
pub fn new_room(window: &Rc<Window>, space: Option<(Rc<Account>, Dict)>) {
    if !signed_in(window) {
        return;
    }
    let form = Rc::new(Form::new(&gettext("New Room"), "", &gettext("_Create")));
    let name = adw::EntryRow::builder().title(gettext("Name")).build();
    let topic = adw::EntryRow::builder()
        .title(gettext("Topic (Optional)"))
        .build();
    let who = [
        gettext("Only People You Invite"),
        gettext("Anyone Can Find and Join It"),
        gettext("Everyone in the Space"),
    ];
    let who: Vec<&str> = who.iter().map(String::as_str).collect();
    let join = adw::ComboRow::builder()
        .title(gettext("Who Can Join"))
        .model(&gtk::StringList::new(match space {
            Some(_) => &who,
            None => &who[..2],
        }))
        .selected(if space.is_some() { 2 } else { 0 })
        .build();
    let address = adw::EntryRow::builder()
        .title(gettext("Address, like tea for #tea"))
        .input_hints(gtk::InputHints::NO_SPELLCHECK | gtk::InputHints::LOWERCASE)
        .visible(false)
        .build();
    let encrypted = adw::SwitchRow::builder()
        .title(gettext("Encrypted"))
        .subtitle(gettext("Can’t be turned off later"))
        .active(true)
        .build();
    form.group.add(&name);
    form.group.add(&topic);
    form.group.add(&join);
    form.group.add(&address);
    form.group.add(&encrypted);
    let (a, e) = (address.clone(), encrypted.clone());
    join.connect_selected_notify(move |join| {
        let public = join.selected() == 1;
        a.set_visible(public);
        // Pointless where anyone can come in and read.
        e.set_active(!public);
    });
    submits(&name, &form);
    let (account, space): (Box<dyn Fn() -> Option<Rc<Account>>>, _) = match space {
        Some((account, space)) => (Box::new(move || Some(account.clone())), text(&space, "id")),
        None => (Box::new(form.account_chooser(window)), String::new()),
    };
    let f = Rc::downgrade(&form);
    opens_room(window, &form, move || {
        let account = account()?;
        let public = join.selected() == 1;
        let members = join.selected() == 2;
        let alias = address.text().trim().to_owned();
        if public && alias.is_empty() {
            if let Some(form) = f.upgrade() {
                form.fail(&gettext("People need an address to find the room by."));
            }
            address.grab_focus();
            return None;
        }
        let alias = if public { alias } else { String::new() };
        let (name, topic) = (name.text().to_string(), topic.text().to_string());
        let encrypted = encrypted.is_active();
        let (rooms, space) = (account.rooms.clone(), space.clone());
        Some((account, async move {
            rooms
                .create_room(&name, &topic, &alias, encrypted, vec![], &space, members)
                .await
        }))
    });
}

pub fn new_space(window: &Rc<Window>) {
    if !signed_in(window) {
        return;
    }
    let form = Rc::new(Form::new(
        &gettext("New Space"),
        &gettext("A space holds rooms that belong together, and the people in them."),
        &gettext("_Create"),
    ));
    let name = adw::EntryRow::builder().title(gettext("Name")).build();
    let topic = adw::EntryRow::builder()
        .title(gettext("Topic (Optional)"))
        .build();
    let who = [
        gettext("Only People You Invite"),
        gettext("Anyone Can Find and Join It"),
    ];
    let who: Vec<&str> = who.iter().map(String::as_str).collect();
    let join = adw::ComboRow::builder()
        .title(gettext("Who Can Join"))
        .model(&gtk::StringList::new(&who))
        .build();
    let address = adw::EntryRow::builder()
        .title(gettext("Address, like tea for #tea"))
        .input_hints(gtk::InputHints::NO_SPELLCHECK | gtk::InputHints::LOWERCASE)
        .visible(false)
        .build();
    form.group.add(&name);
    form.group.add(&topic);
    form.group.add(&join);
    form.group.add(&address);
    let a = address.clone();
    join.connect_selected_notify(move |join| a.set_visible(join.selected() == 1));
    submits(&name, &form);
    let account = form.account_chooser(window);
    let f = Rc::downgrade(&form);
    opens_room(window, &form, move || {
        let account = account()?;
        let fail = |why: String, row: &adw::EntryRow| {
            if let Some(form) = f.upgrade() {
                form.fail(&why);
            }
            row.grab_focus();
        };
        let title = name.text().trim().to_owned();
        if title.is_empty() {
            fail(gettext("The space needs a name."), &name);
            return None;
        }
        let public = join.selected() == 1;
        let alias = match public {
            true => address.text().trim().to_owned(),
            false => String::new(),
        };
        if public && alias.is_empty() {
            let why = gettext("People need an address to find the space by.");
            fail(why, &address);
            return None;
        }
        let topic = topic.text().to_string();
        let rooms = account.rooms.clone();
        Some((account, async move {
            rooms.create_space(&title, &topic, &alias).await
        }))
    });
}

/// `address`: which room to look at, or "" to look for one.
pub fn join_room(window: &Rc<Window>, address: &str) {
    if signed_in(window) {
        explore::join_room(window, address);
    }
}

/// Lets the user choose one of the account's rooms.
pub fn choose_room(
    window: &Rc<Window>,
    account: &Rc<Account>,
    title: &str,
    chosen: impl Fn(&Dict) + 'static,
) {
    let rooms = Rc::new(window.rooms_of(account));
    let search = gtk::SearchEntry::builder()
        .placeholder_text(gettext("Search"))
        .margin_start(12)
        .margin_end(12)
        .margin_bottom(6)
        .build();
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .valign(gtk::Align::Start)
        .margin_top(6)
        .margin_bottom(18)
        .margin_start(12)
        .margin_end(12)
        .build();
    for room in rooms.iter() {
        let name = text(room, "name");
        let row = adw::ActionRow::builder()
            .title(glib::markup_escape_text(&name))
            .title_lines(1)
            .activatable(true)
            .build();
        let avatar = adw::Avatar::new(32, Some(&name), true);
        load_avatar(&avatar, &account.proxy, &text(room, "avatar"));
        row.add_prefix(&avatar);
        list.append(&row);
    }
    list.set_placeholder(Some(
        &gtk::Label::builder()
            .label(gettext("No Results"))
            .margin_top(18)
            .margin_bottom(18)
            .css_classes(["dim-label"])
            .build(),
    ));
    let (s, r) = (search.clone(), rooms.clone());
    list.set_filter_func(move |row| {
        let wanted = s.text().trim().to_lowercase();
        r.get(row.index() as usize)
            .is_none_or(|room| text(room, "name").to_lowercase().contains(&wanted))
    });
    let l = list.clone();
    search.connect_search_changed(move |_| l.invalidate_filter());
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.add_top_bar(&search);
    view.set_content(Some(
        &gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&list)
            .build(),
    ));
    let dialog = adw::Dialog::builder()
        .title(title)
        .content_width(400)
        .content_height(560)
        .child(&view)
        .build();
    let d = dialog.downgrade();
    list.connect_row_activated(move |_, row| {
        if let Some(room) = rooms.get(row.index() as usize) {
            chosen(room);
        }
        if let Some(d) = d.upgrade() {
            d.close();
        }
    });
    dialog.present(Some(&window.window));
}

/// Asks first.
pub fn leave_room(window: &Rc<Window>, account: &Account, room: &Dict) {
    let ask = adw::AlertDialog::new(
        Some(&fill(
            &gettext("Leave {room}?"),
            &[("room", &text(room, "name"))],
        )),
        Some(&gettext("You may need a new invitation to come back.")),
    );
    ask.add_responses(&[
        ("cancel", &gettext("_Cancel")),
        ("leave", &gettext("_Leave")),
    ]);
    ask.set_response_appearance("leave", adw::ResponseAppearance::Destructive);
    let (w, rooms, id) = (window.clone(), account.rooms.clone(), text(room, "id"));
    ask.connect_response(Some("leave"), move |_, _| {
        let (w, rooms, id) = (w.clone(), rooms.clone(), id.clone());
        glib::spawn_future_local(async move {
            w.try_call(async move { rooms.leave_room(&id).await }).await;
        });
    });
    ask.present(Some(&window.window));
}

/// Ends the service too, so no more messages arrive.
pub fn quit_fully(window: &Rc<Window>) {
    let window = window.clone();
    glib::spawn_future_local(async move {
        let ask = async {
            let bus = client::bus().await?;
            run(async move { DaemonProxy::new(&bus).await?.warn_on_quit().await }).await
        };
        if ask.await.unwrap_or(true) {
            ask_before_quitting(&window);
        } else {
            quit_now(&window).await;
        }
    });
}

async fn quit_now(window: &Rc<Window>) {
    if let Ok(bus) = client::bus().await {
        let _ = run(async move { DaemonProxy::new(&bus).await?.quit().await }).await;
    }
    if let Some(app) = window.window.application() {
        app.quit();
    }
}

fn ask_before_quitting(window: &Rc<Window>) {
    let ask = adw::AlertDialog::new(
        Some(&gettext("Quit Spoon?")),
        Some(&gettext(
            "You won’t be notified of new messages until you open Spoon again. To keep getting them, close the window instead.",
        )),
    );
    let again = gtk::CheckButton::builder()
        .label(gettext("_Don’t show this again"))
        .use_underline(true)
        .halign(gtk::Align::Center)
        .build();
    ask.set_extra_child(Some(&again));
    ask.add_responses(&[("cancel", &gettext("_Cancel")), ("quit", &gettext("_Quit"))]);
    ask.set_response_appearance("quit", adw::ResponseAppearance::Destructive);
    ask.set_default_response(Some("cancel"));
    let w = Rc::downgrade(window);
    ask.connect_response(Some("quit"), move |_, _| {
        let Some(w) = w.upgrade() else { return };
        let stop_asking = again.is_active();
        glib::spawn_future_local(async move {
            if stop_asking && let Ok(bus) = client::bus().await {
                let _ =
                    run(async move { DaemonProxy::new(&bus).await?.set_warn_on_quit(false).await })
                        .await;
            }
            quit_now(&w).await;
        });
    });
    ask.present(Some(&window.window));
}

/// Every key that does something: its action, "" if a widget sees to it.
pub fn keys() -> Vec<(&'static str, &'static str, String)> {
    vec![
        ("app.new-chat", "<Control>n", gettext("New Chat")),
        ("app.join-room", "<Control>j", gettext("Join Room")),
        ("win.search", "<Control>k", gettext("Search Chats")),
        ("win.find", "<Control>f", gettext("Search Conversation")),
        ("win.previous-room", "<Alt>Up", gettext("Previous Chat")),
        ("win.next-room", "<Alt>Down", gettext("Next Chat")),
        (
            "win.previous-unread",
            "<Alt><Shift>Up",
            gettext("Previous Unread Chat"),
        ),
        (
            "win.next-unread",
            "<Alt><Shift>Down",
            gettext("Next Unread Chat"),
        ),
        ("", "Up", gettext("Edit Your Last Message")),
        ("app.preferences", "<Control>comma", gettext("Preferences")),
        (
            "app.shortcuts",
            "<Control>question",
            gettext("Keyboard Shortcuts"),
        ),
        ("window.close", "<Control>w", gettext("Close Window")),
        ("app.quit", "<Control>q", gettext("Quit")),
    ]
}

pub fn shortcuts(window: &Rc<Window>) {
    let group = adw::PreferencesGroup::new();
    for (_, key, title) in keys() {
        let label = gtk::accelerator_parse(key)
            .map(|(key, state)| gtk::accelerator_get_label(key, state))
            .unwrap_or_default();
        let row = adw::ActionRow::builder().title(title).build();
        row.add_suffix(
            &gtk::Label::builder()
                .label(label)
                .css_classes(["dim-label"])
                .build(),
        );
        group.add(&row);
    }
    let page = adw::PreferencesPage::new();
    page.add(&group);
    let dialog = adw::PreferencesDialog::builder()
        .title(gettext("Keyboard Shortcuts"))
        .build();
    dialog.add(&page);
    dialog.present(Some(&window.window));
}

pub fn about(window: &Rc<Window>) {
    let about = adw::AboutDialog::builder()
        .application_name("Spoon")
        .application_icon(spoon_dbus::APP_ID)
        .developer_name("Spoon contributors")
        .copyright("© 2026 Spoon contributors")
        .version(env!("CARGO_PKG_VERSION"))
        .license_type(gtk::License::Gpl30)
        .website("https://dev.dunevent.net/aj/Spoon")
        .issue_url("https://dev.dunevent.net/aj/Spoon/issues")
        .comments(gettext("Chat over Matrix."))
        .build();
    about.add_link(&gettext("_Donate"), "https://dunevent.net/donate");
    about.present(Some(&window.window));
}
