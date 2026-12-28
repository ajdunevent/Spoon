//! Which of the user's accounts a chat is from, with several of them: a ring
//! in the account's color around the chat's picture, or a badge on it.

use std::cell::RefCell;
use std::fmt::Write;
use std::rc::Rc;

use adw::prelude::*;
use adw::{gdk, glib, gtk};
use spoon_dbus::marks;

use crate::client::run;
use crate::util::load_avatar;
use crate::window::{Account, Window};

/// A picture that can have a mark.
pub struct Marked {
    pub widget: gtk::Overlay,
    badge: gtk::Image,
    /// The class it has for the color.
    color: RefCell<String>,
}

/// `#3584e4`, as part of a style class.
fn class(color: &str) -> String {
    format!("color-{}", color.trim_start_matches('#'))
}

pub fn icon(name: &str) -> String {
    format!("account-{name}-symbolic")
}

impl Marked {
    pub fn new(avatar: &adw::Avatar) -> Self {
        let badge = gtk::Image::builder()
            .halign(gtk::Align::End)
            .valign(gtk::Align::End)
            .visible(false)
            .css_classes(["mark-badge"])
            .build();
        if avatar.size() < 40 {
            badge.add_css_class("small");
        }
        let widget = gtk::Overlay::builder()
            .child(avatar)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .css_classes(["marked"])
            .build();
        widget.add_overlay(&badge);
        Self {
            widget,
            badge,
            color: RefCell::default(),
        }
    }

    /// Shows whose it is, or nothing.
    pub fn show(&self, account: Option<&Account>, badges: bool) {
        let before = self.color.take();
        if !before.is_empty() {
            self.widget.remove_css_class(&before);
        }
        let ring = account.is_some() && !badges;
        match ring {
            true => self.widget.add_css_class("ring"),
            false => self.widget.remove_css_class("ring"),
        }
        self.badge.set_visible(account.is_some() && badges);
        if let Some(account) = account {
            let color = class(&account.color.borrow());
            self.widget.add_css_class(&color);
            self.color.replace(color);
            self.badge
                .set_icon_name(Some(&icon(&account.icon.borrow())));
        }
    }
}

/// The user's own picture, with the account's mark if there are several.
pub fn own_picture(window: &Window, account: &Rc<Account>) -> gtk::Widget {
    let avatar = adw::Avatar::new(32, Some(account.user_id.trim_start_matches('@')), true);
    let marked = Marked::new(&avatar);
    marked.show(window.several().then_some(account), window.badges.get());
    let proxy = account.proxy.clone();
    glib::spawn_future_local(async move {
        let known = proxy.clone();
        if let Ok((name, uri)) = run(async move { known.get_profile().await }).await {
            if !name.is_empty() {
                avatar.set_text(Some(&name));
            }
            load_avatar(&avatar, &proxy, &uri);
        }
    });
    marked.widget.upcast()
}

thread_local! {
    static STYLE: gtk::CssProvider = {
        let provider = gtk::CssProvider::new();
        if let Some(display) = gdk::Display::default() {
            let priority = gtk::STYLE_PROVIDER_PRIORITY_APPLICATION;
            gtk::style_context_add_provider_for_display(&display, &provider, priority);
        }
        provider
    };
}

/// Has a style for each color that's offered or in use.
pub fn style(accounts: &[Rc<Account>]) {
    let mut css = String::new();
    let own = accounts.iter().map(|a| a.color.borrow().clone());
    for color in marks::COLORS.map(str::to_owned).into_iter().chain(own) {
        let class = class(&color);
        let on = match marks::is_dark(&color) {
            true => "white",
            false => "black",
        };
        let _ = write!(
            css,
            ".marked.ring.{class} {{ outline-color: {color}; }}
             .marked.{class} .mark-badge {{ background-color: {color}; color: {on}; }}
             button.swatch.{class} {{ background-color: {color}; color: {on}; }}"
        );
    }
    STYLE.with(|style| style.load_from_string(&css));
}

pub fn swatch_class(color: &str) -> String {
    class(color)
}
