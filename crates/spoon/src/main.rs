//! The Spoon window: shows what the daemon knows and sends the user's actions
//! to it.
//!
//! It holds no connections of its own. Closing it ends this process and frees
//! its memory; the daemon keeps running.

mod attach;
mod background;
mod beside;
mod call;
mod capture;
mod chat;
mod client;
mod codes;
mod complete;
mod composer;
mod details;
mod dialogs;
mod drawer;
mod emoji;
mod explore;
mod find;
mod format;
mod history;
#[path = "../../spoon-daemon/src/i18n.rs"]
mod i18n;
mod keys;
mod link;
mod location;
mod manage;
mod marks;
mod moving;
mod panel;
mod parts;
mod people;
mod player;
mod plus;
mod poll;
mod prefs;
mod profile;
mod rich;
mod share;
mod text;
mod timefmt;
mod typing;
mod util;
mod verify;
mod viewer;
mod window;

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use adw::{gio, glib};
use spoon_dbus::APP_ID;

fn main() -> glib::ExitCode {
    i18n::init();
    // The D-Bus runtime starts before GTK so its thread is ready for the first call.
    let _ = client::runtime();
    gio::resources_register_include!("spoon.gresource").expect("the window's resources");
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_OPEN)
        .build();
    let window: Rc<RefCell<Option<Rc<window::Window>>>> = Rc::default();

    // Every entry point makes the window first if there is none yet,
    // including actions invoked by a notification.
    let ensure = {
        let window = window.clone();
        move |app: &adw::Application| -> Rc<window::Window> {
            if let Some(w) = window.borrow().as_ref() {
                return w.clone();
            }
            let w = window::Window::new(app);
            let slot = window.clone();
            w.window.connect_destroy(move |_| {
                slot.borrow_mut().take();
            });
            *window.borrow_mut() = Some(w.clone());
            w
        }
    };

    app.connect_startup(|_| {
        attach::clean_up();
        timefmt::init();
        // Spellchecking in the message box.
        sourceview5::init();
        libspelling::init();
    });
    app.connect_activate({
        let ensure = ensure.clone();
        move |app| ensure(app).window.present()
    });
    // Links to rooms and people, from other apps.
    app.connect_open({
        let ensure = ensure.clone();
        move |app, files, _| {
            let w = ensure(app);
            w.window.present();
            for file in files {
                w.follow_link(&file.uri());
            }
        }
    });

    type Show = fn(&Rc<window::Window>);
    let actions: [(&str, Show); 9] = [
        ("new-chat", |w| dialogs::new_chat(w, "")),
        ("new-room", |w| dialogs::new_room(w, None)),
        ("new-space", dialogs::new_space),
        ("join-room", |w| dialogs::join_room(w, "")),
        ("add-account", dialogs::add_account),
        ("preferences", prefs::show),
        ("shortcuts", dialogs::shortcuts),
        ("about", dialogs::about),
        ("quit-fully", dialogs::quit_fully),
    ];
    for (name, show) in actions {
        let action = gio::SimpleAction::new(name, None);
        let (app2, ensure) = (app.downgrade(), ensure.clone());
        action.connect_activate(move |_, _| {
            let Some(app) = app2.upgrade() else { return };
            let w = ensure(&app);
            w.window.present();
            show(&w);
        });
        app.add_action(&action);
    }
    // From a notification: an account's path and a room's ID.
    let open = gio::SimpleAction::new(
        "open-room",
        Some(&<(String, String)>::static_variant_type()),
    );
    {
        let (app2, ensure) = (app.downgrade(), ensure.clone());
        open.connect_activate(move |_, target| {
            let Some(app) = app2.upgrade() else { return };
            let w = ensure(&app);
            w.window.present();
            if let Some((account, room)) = target.and_then(|t| t.get::<(String, String)>()) {
                w.open_when_there(window::key(&account, &room));
            }
        });
    }
    app.add_action(&open);
    for (name, unseen) in [("answer-call", false), ("answer-unseen", true)] {
        let answer = gio::SimpleAction::new(name, Some(&<(String, String)>::static_variant_type()));
        let (app2, ensure) = (app.downgrade(), ensure.clone());
        answer.connect_activate(move |_, target| {
            let Some(app) = app2.upgrade() else { return };
            let w = ensure(&app);
            w.window.present();
            if let Some((account, room)) = target.and_then(|t| t.get::<(String, String)>()) {
                w.answer(&window::key(&account, &room), unseen);
            }
        });
        app.add_action(&answer);
    }
    // From a notification too, but there's no need for a window.
    let decline = gio::SimpleAction::new(
        "decline-call",
        Some(&<(String, String)>::static_variant_type()),
    );
    decline.connect_activate(|_, target| {
        let target = target.and_then(|t| t.get::<(String, String)>());
        if let Some((account, room)) = target {
            client::finally(async move {
                if let Err(e) = client::decline_call(&account, &room).await {
                    eprintln!("couldn't decline a call: {e}");
                }
            });
        }
    });
    app.add_action(&decline);
    let read = gio::SimpleAction::new(
        "mark-read",
        Some(&<(String, String)>::static_variant_type()),
    );
    read.connect_activate(|_, target| {
        let target = target.and_then(|t| t.get::<(String, String)>());
        if let Some((account, room)) = target {
            client::finally(async move {
                if let Err(e) = client::mark_read(&account, &room).await {
                    eprintln!("couldn't mark {room} as read: {e}");
                }
            });
        }
    });
    app.add_action(&read);
    let quit = gio::SimpleAction::new("quit", None);
    {
        let app = app.downgrade();
        quit.connect_activate(move |_, _| {
            if let Some(app) = app.upgrade() {
                app.quit();
            }
        });
    }
    app.add_action(&quit);
    for (action, key, _) in dialogs::keys() {
        if !action.is_empty() {
            app.set_accels_for_action(action, &[key]);
        }
    }
    app.connect_shutdown(move |_| {
        // Bound first: closing may want the slot itself.
        let open = window.borrow_mut().take();
        if let Some(open) = open {
            open.closing();
        }
    });
    let code = app.run();
    client::finish();
    code
}
