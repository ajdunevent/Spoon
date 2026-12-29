//! What a link in a message leads to, shown beneath it.

use std::cell::RefCell;
use std::collections::HashMap;

use adw::prelude::*;
use adw::{glib, gtk};
use spoon_dbus::{AccountProxy, COVER_START, Dict};

use crate::client::run;
use crate::util::{self, read, text, texture};

thread_local! {
    /// What was found before, or None for nothing.
    static KNOWN: RefCell<HashMap<String, Option<Dict>>> = RefCell::default();
}

/// The first web page that a message links to. None if it hides something.
pub fn first(markup: &str) -> Option<String> {
    if markup.contains(COVER_START) {
        return None;
    }
    markup.split("<a href=\"").skip(1).find_map(|rest| {
        let uri = rest.split_once('"')?.0.replace("&amp;", "&");
        let web = uri.starts_with("https://") || uri.starts_with("http://");
        (web && crate::util::matrix_link(&uri).is_none()).then_some(uri)
    })
}

/// Puts what it leads to after the text once that's known. `open`: when it's clicked.
pub fn preview(
    text: &gtk::Widget,
    account: &AccountProxy<'static>,
    uri: String,
    open: impl Fn(&str) + 'static,
) {
    if let Some(known) = KNOWN.with_borrow(|k| k.get(&uri).map(|d| d.as_ref().map(clone))) {
        if let Some(found) = known {
            fill(text, account, &found, uri, open);
        }
        return;
    }
    let (weak, account) = (text.downgrade(), account.clone());
    glib::spawn_future_local(async move {
        let (a, u) = (account.clone(), uri.clone());
        let found = run(async move { a.get_link_preview(&u).await }).await;
        let found = found.ok().filter(|f| !util::text(f, "title").is_empty());
        KNOWN.with_borrow_mut(|k| k.insert(uri.clone(), found.as_ref().map(clone)));
        if let (Some(text), Some(found)) = (weak.upgrade(), found) {
            fill(&text, &account, &found, uri, open);
        }
    });
}

fn clone(dict: &Dict) -> Dict {
    crate::window::CloneDict::clone_dict(dict)
}

fn fill(
    after: &gtk::Widget,
    account: &AccountProxy<'static>,
    found: &Dict,
    uri: String,
    open: impl Fn(&str) + 'static,
) {
    let Some(bubble) = after.parent().and_downcast::<gtk::Box>() else {
        return;
    };
    let label = |text: &str, lines: i32, class: &str| {
        gtk::Label::builder()
            .label(text.split_whitespace().collect::<Vec<_>>().join(" "))
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .lines(lines)
            .max_width_chars(36)
            .xalign(0.0)
            .css_classes([class])
            .build()
    };
    let texts = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(2)
        .valign(gtk::Align::Center)
        .build();
    // Where it really goes, whatever the page calls itself.
    let host = glib::Uri::parse(&uri, glib::UriFlags::NONE).ok();
    let host = host.and_then(|u| u.host()).unwrap_or_default();
    texts.append(&label(&text(found, "title"), 2, "caption-heading"));
    let about = text(found, "description");
    if !about.is_empty() {
        texts.append(&label(&about, 2, "caption"));
    }
    let site = label(host.trim_start_matches("www."), 1, "caption");
    site.add_css_class("dim-label");
    texts.append(&site);
    let all = crate::beside::beside(&texts, 10, gtk::Align::Start, true);
    let picture = text(found, "picture");
    if !picture.is_empty() {
        let shown = gtk::Image::builder()
            .pixel_size(56)
            .valign(gtk::Align::Center)
            .overflow(gtk::Overflow::Hidden)
            .css_classes(["link-picture"])
            .build();
        all.prepend(&shown);
        let (weak, account) = (shown.downgrade(), account.clone());
        glib::spawn_future_local(async move {
            let bytes =
                run(async move { read(account.get_avatar(&picture).await.ok()?).ok() }).await;
            let picture = match bytes {
                Some(bytes) => texture(bytes).await,
                None => None,
            };
            let Some(shown) = weak.upgrade() else { return };
            match picture {
                Some(picture) => shown.set_paintable(Some(&picture)),
                None => shown.set_visible(false),
            }
        });
    }
    let button = gtk::Button::builder()
        .child(&all)
        .hexpand(true)
        .tooltip_text(&uri)
        .css_classes(["link-preview"])
        .build();
    button.connect_clicked(move |_| open(&uri));
    bubble.insert_child_after(&button, Some(after));
}

#[cfg(test)]
mod tests {
    use super::first;

    #[test]
    fn the_first_web_page() {
        let link = |uri: &str| format!("See <a href=\"{uri}\">this</a> ");
        assert_eq!(first("No links"), None);
        let page = "https://example.org/a?b=1&amp;c=2";
        let both = link("https://matrix.to/#/@a:b.c") + &link(page);
        assert_eq!(first(&both).unwrap(), "https://example.org/a?b=1&c=2");
        assert_eq!(first(&link("mailto:a@b.c")), None);
        let hidden = format!("{}{}", spoon_dbus::COVER_START, link(page));
        assert_eq!(first(&hidden), None);
    }
}
