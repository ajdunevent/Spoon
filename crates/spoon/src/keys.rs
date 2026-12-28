//! The keys to encrypted messages, in a file: saved from here, or loaded from
//! one that Spoon, Element or another app made.

use std::rc::Rc;

use adw::prelude::*;
use adw::{gio, glib, gtk};

use crate::client::{explain, run};
use crate::i18n::{fill, gettext, ngettext};
use crate::util;
use crate::window::{Account, Window};

pub fn show(window: &Rc<Window>, account: &Rc<Account>, dialog: &adw::PreferencesDialog) {
    let page = adw::PreferencesPage::new();
    page.add(&saving(window, account));
    page.add(&loading(window, account));
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(&page));
    dialog.push_subpage(&adw::NavigationPage::new(
        &view,
        &gettext("Encryption Keys"),
    ));
}

fn button(group: &adw::PreferencesGroup, label: &str) -> gtk::Button {
    let button = gtk::Button::builder()
        .label(label)
        .use_underline(true)
        .halign(gtk::Align::Center)
        .margin_top(18)
        .css_classes(["pill"])
        .build();
    group.add(&button);
    button
}

fn saving(window: &Rc<Window>, account: &Rc<Account>) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder()
        .title(gettext("Save to a File"))
        .description(gettext(
            "An extra copy of the keys to your encrypted messages, in case you lose the recovery key. It has the keys up to now, not later ones. Anyone with the file and its passphrase can read those messages.",
        ))
        .build();
    let entry = |title: String| {
        let entry = adw::PasswordEntryRow::builder().title(title).build();
        group.add(&entry);
        entry
    };
    let first = entry(gettext("New Passphrase"));
    let again = entry(gettext("Passphrase Again"));
    let save = button(&group, &gettext("_Save Keys…"));
    save.set_sensitive(false);
    let check = {
        let (first, again, save) = (first.downgrade(), again.downgrade(), save.downgrade());
        move |_: &adw::PasswordEntryRow| {
            let (Some(first), Some(again), Some(save)) =
                (first.upgrade(), again.upgrade(), save.upgrade())
            else {
                return;
            };
            let (one, two) = (first.text(), again.text());
            save.set_sensitive(!one.is_empty() && one == two);
            // While it's being typed, it isn't wrong yet.
            match one.starts_with(two.as_str()) {
                true => again.remove_css_class("error"),
                false => again.add_css_class("error"),
            }
        }
    };
    first.connect_changed(check.clone());
    again.connect_changed(check);
    let (w, a) = (window.clone(), account.clone());
    save.connect_clicked(move |button| {
        let (w, a, button) = (w.clone(), a.clone(), button.clone());
        let (first, again) = (first.clone(), again.clone());
        glib::spawn_future_local(async move {
            let files = gtk::FileDialog::builder()
                .title(gettext("Save Encryption Keys"))
                .initial_name("spoon-keys.txt")
                .build();
            let Ok(file) = files.save_future(Some(&w.window)).await else {
                return;
            };
            button.set_sensitive(false);
            w.toast(&gettext("Saving the keys…"));
            let (proxy, passphrase) = (a.encryption.clone(), first.text().to_string());
            let made = w.try_call(async move { proxy.export_keys(&passphrase).await });
            if let Some((bytes, count)) = made
                .await
                .and_then(|(fd, count)| Some((util::read(fd).ok()?, count)))
            {
                if count == 0 {
                    return w.toast(&gettext("There are no encryption keys to save yet"));
                }
                let flags =
                    gio::FileCreateFlags::PRIVATE | gio::FileCreateFlags::REPLACE_DESTINATION;
                match file
                    .replace_contents_future(bytes, None, false, flags)
                    .await
                {
                    Ok(_) => {
                        w.toast(&fill(
                            &ngettext("{count} key saved", "{count} keys saved", count),
                            &[("count", &count.to_string())],
                        ));
                        first.set_text("");
                        again.set_text("");
                        return;
                    }
                    Err((_, e)) => w.toast(e.message()),
                }
            }
            button.set_sensitive(true);
        });
    });
    group
}

fn loading(window: &Rc<Window>, account: &Rc<Account>) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder()
        .title(gettext("Load From a File"))
        .description(gettext(
            "Unlocks messages that this device can’t read yet. Files from Element and other Matrix apps work too.",
        ))
        .build();
    let load = button(&group, &gettext("_Choose File…"));
    let (w, a) = (window.clone(), account.clone());
    load.connect_clicked(move |_| {
        let (w, a) = (w.clone(), a.clone());
        glib::spawn_future_local(async move {
            let files = gtk::FileDialog::builder()
                .title(gettext("Load Encryption Keys"))
                .build();
            let Ok(file) = files.open_future(Some(&w.window)).await else {
                return;
            };
            if let Some(path) = file.path() {
                load_from(&w, &a, path.to_string_lossy().into_owned()).await;
            }
        });
    });
    group
}

async fn load_from(window: &Rc<Window>, account: &Rc<Account>, path: String) {
    let mut wrong = None;
    while let Some(passphrase) = ask(window, wrong.take()).await {
        window.toast(&gettext("Loading the keys…"));
        let (proxy, path) = (account.encryption.clone(), path.clone());
        let done = run(async move { proxy.import_keys(&path, &passphrase).await });
        match done.await {
            Ok((0, _)) => {
                return window.toast(&gettext("This device already had all of these keys"));
            }
            Ok((new, _)) => {
                return window.toast(&fill(
                    &ngettext("{count} new key loaded", "{count} new keys loaded", new),
                    &[("count", &new.to_string())],
                ));
            }
            Err(e) => wrong = Some(explain(&e)),
        }
    }
}

/// The file's passphrase. None if the user has changed their mind.
async fn ask(window: &Rc<Window>, wrong: Option<String>) -> Option<String> {
    let body = wrong.unwrap_or_else(|| gettext("The one it was saved with."));
    let ask = adw::AlertDialog::new(Some(&gettext("Passphrase of the File")), Some(&body));
    let entry = adw::PasswordEntryRow::builder()
        .title(gettext("Passphrase"))
        .activates_default(true)
        .build();
    let group = adw::PreferencesGroup::new();
    group.add(&entry);
    ask.set_extra_child(Some(&group));
    ask.add_responses(&[
        ("cancel", &gettext("_Cancel")),
        ("load", &gettext("_Load Keys")),
    ]);
    ask.set_response_appearance("load", adw::ResponseAppearance::Suggested);
    ask.set_default_response(Some("load"));
    ask.set_response_enabled("load", false);
    let a = ask.downgrade();
    entry.connect_changed(move |e| {
        if let Some(a) = a.upgrade() {
            a.set_response_enabled("load", !e.text().is_empty());
        }
    });
    ask.set_focus(Some(&entry));
    let answer = ask.choose_future(Some(&window.window)).await;
    (answer == "load").then(|| entry.text().to_string())
}
