//! Who is writing, and how that shows at the end of the conversation.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use adw::prelude::*;
use adw::{glib, gtk};
use spoon_dbus::AccountProxy;

use crate::beside::beside;
use crate::composer::typing_dots;
use crate::i18n::{fill, gettext, ngettext};
use crate::people::Person;
use crate::util::load_avatar;

/// Someone who stopped writing has often just sent it, and the message comes a
/// moment later. This long they still show, for it to take their place.
const HOLD: Duration = Duration::from_secs(3);
const TRANSITION: u32 = 200;
/// The pictures: how large, how far apart, and how many.
const PICTURE: i32 = 32;
const STEP: i32 = 6;
const MAX: usize = 4;

/// Those writing, first come first, by ID.
#[derive(Default)]
pub struct Typers {
    /// As the server had it last.
    told: Vec<String>,
    /// And until when, for those who stopped.
    shown: Vec<(String, Option<Instant>)>,
    /// Their message came before the word that they stopped.
    wrote: HashSet<String>,
}

impl Typers {
    pub fn tell(&mut self, ids: Vec<String>, now: Instant) {
        self.wrote.retain(|id| ids.contains(id));
        for (id, until) in &mut self.shown {
            if ids.contains(id) {
                *until = None;
            } else if until.is_none() {
                *until = Some(now + HOLD);
            }
        }
        for id in &ids {
            if !self.wrote.contains(id) && !self.shown.iter().any(|(s, _)| s == id) {
                self.shown.push((id.clone(), None));
            }
        }
        self.told = ids;
    }

    pub fn told(&self) -> &[String] {
        &self.told
    }

    /// A message of theirs came. Whether they showed as writing.
    pub fn wrote(&mut self, id: &str) -> bool {
        let before = self.shown.len();
        self.shown.retain(|(s, _)| s != id);
        let showed = self.shown.len() < before;
        if showed && self.told.iter().any(|t| t == id) {
            self.wrote.insert(id.to_owned());
        }
        showed
    }

    /// Lets go of those who stopped a while ago. How long until the next one.
    pub fn expire(&mut self, now: Instant) -> Option<Duration> {
        self.shown.retain(|(_, u)| u.is_none_or(|u| u > now));
        let next = self.shown.iter().filter_map(|(_, u)| *u).min();
        next.map(|next| next.saturating_duration_since(now))
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn is_empty(&self) -> bool {
        self.shown.is_empty()
    }

    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.shown.iter().map(|(id, _)| id.as_str())
    }
}

/// The dots in a bubble, where the message will be, and in a room whose.
pub struct TypingRow {
    pub widget: gtk::Revealer,
    content: gtk::Box,
}

impl TypingRow {
    pub fn new() -> Self {
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .css_classes(["message-row"])
            .build();
        // Sliding, so its space opens and closes with it, and not even there
        // once closed.
        let widget = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideUp)
            .transition_duration(TRANSITION)
            .visible(false)
            .child(&content)
            .build();
        widget.connect_child_revealed_notify(|r| {
            if !r.reveals_child() && !r.is_child_revealed() {
                r.set_visible(false);
            }
        });
        Self { widget, content }
    }

    /// In a direct chat, or going on from their own message, there's no name
    /// or picture, just as with the message.
    pub fn show(
        &self,
        people: &[Person],
        direct: bool,
        grouped: bool,
        account: &AccountProxy<'static>,
    ) {
        while let Some(child) = self.content.first_child() {
            self.content.remove(&child);
        }
        self.content.append(&row(people, direct, grouped, account));
        self.widget.set_transition_duration(TRANSITION);
        self.widget.set_visible(true);
        self.widget.set_reveal_child(true);
    }

    pub fn close(&self) {
        self.widget.set_reveal_child(false);
    }

    /// Gone at once: something has its place.
    pub fn give_way(&self) {
        self.widget.set_transition_duration(0);
        self.widget.set_reveal_child(false);
        self.widget.set_visible(false);
    }
}

fn row(
    people: &[Person],
    direct: bool,
    grouped: bool,
    account: &AccountProxy<'static>,
) -> gtk::Box {
    // As tall as a message of one line and its time, so that little moves
    // when that comes.
    let space = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(2)
        .width_request(36)
        .build();
    space.append(&gtk::Label::new(None));
    space.append(&gtk::Label::builder().css_classes(["caption"]).build());
    let dots = typing_dots();
    dots.set_halign(gtk::Align::Center);
    let inside = gtk::Overlay::builder().child(&space).build();
    inside.add_overlay(&dots);
    let bubble = gtk::Box::builder()
        .halign(gtk::Align::Start)
        .css_classes(["bubble", "incoming"])
        .tooltip_text(gettext("Typing…"))
        .build();
    bubble.append(&inside);
    let column = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(2)
        .halign(gtk::Align::Start)
        .build();
    if !direct && !grouped {
        column.append(&names(people));
    }
    column.append(&bubble);
    let row = if direct {
        column
    } else {
        let row = beside(&column, 4, gtk::Align::Start, false);
        if grouped {
            row.prepend(&gtk::Box::builder().width_request(PICTURE).build());
        } else {
            row.prepend(&pictures(people, account));
        }
        row
    };
    row.add_css_class("message");
    row.add_css_class("incoming");
    if !grouped {
        row.set_margin_top(6);
    }
    row
}

/// The first two by name, and how many more there are, which always shows.
fn names(people: &[Person]) -> gtk::Box {
    let (names, more) = match people {
        [] => (String::new(), 0),
        [one] => (one.name.clone(), 0),
        [one, two] => (
            fill(
                &gettext("{who} and {other}"),
                &[("who", &one.name), ("other", &two.name)],
            ),
            0,
        ),
        [one, two, more @ ..] => (format!("{}, {}", one.name, two.name), more.len()),
    };
    let line = gtk::Box::builder().css_classes(["message-sender"]).build();
    line.append(
        &gtk::Label::builder()
            .label(names)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build(),
    );
    if more > 0 {
        let n = u32::try_from(more).unwrap_or(u32::MAX);
        // Translators: after two names.
        let rest = ngettext(", and {n} other", ", and {n} others", n);
        let rest = fill(&rest, &[("n", &n.to_string())]);
        line.append(&gtk::Label::new(Some(&rest)));
    }
    line
}

/// One picture where the message has it. Several in a stack like that of who
/// has read a message, the first in front, no taller than name and bubble.
fn pictures(people: &[Person], account: &AccountProxy<'static>) -> gtk::Widget {
    let picture = |person: &Person| {
        let avatar = adw::Avatar::new(PICTURE, Some(&person.name), true);
        load_avatar(&avatar, account, &person.avatar);
        avatar
    };
    if let [one] = people {
        let avatar = picture(one);
        avatar.set_valign(gtk::Align::Start);
        return avatar.upcast();
    }
    let shown = people.len().min(MAX);
    let stack = gtk::Fixed::builder()
        .width_request(PICTURE)
        .height_request(PICTURE + STEP * (shown as i32 - 1))
        .valign(gtk::Align::End)
        .css_classes(["typers"])
        .build();
    for (i, person) in people.iter().take(shown).enumerate().rev() {
        let y = f64::from(STEP) * (shown - 1 - i) as f64;
        if i == MAX - 1 && people.len() > MAX {
            let rest = gtk::Box::builder()
                .width_request(PICTURE)
                .height_request(PICTURE)
                .css_classes(["readers-more"])
                .build();
            stack.put(&rest, 0.0, y);
            let dots = gtk::Image::builder()
                .icon_name("view-more-horizontal-symbolic")
                .pixel_size(12)
                .build();
            stack.put(&dots, f64::from(PICTURE - 12) / 2.0, y - 2.0);
            continue;
        }
        let avatar = picture(person);
        if i > 0 {
            avatar.add_css_class("under");
        }
        stack.put(&avatar, 0.0, y);
    }
    stack.upcast()
}

/// Calls `f` after `wait`, unless replaced or dropped before.
#[derive(Default)]
pub struct Later(std::rc::Rc<std::cell::RefCell<Option<glib::SourceId>>>);

impl Later {
    pub fn set(&self, wait: Option<Duration>, f: impl FnOnce() + 'static) {
        if let Some(old) = self.0.take() {
            old.remove();
        }
        if let Some(wait) = wait {
            let slot = self.0.clone();
            // A little more, to be past it.
            let wait = wait + Duration::from_millis(5);
            let id = glib::timeout_add_local_once(wait, move || {
                slot.take();
                f();
            });
            self.0.replace(Some(id));
        }
    }
}

impl Drop for Later {
    fn drop(&mut self) {
        if let Some(old) = self.0.take() {
            old.remove();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(typers: &Typers) -> Vec<&str> {
        typers.ids().collect()
    }

    fn some(ids: &[&str]) -> Vec<String> {
        ids.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn shown_until_the_message_is_there() {
        let now = Instant::now();
        let soon = now + Duration::from_secs(1);
        let mut typers = Typers::default();
        typers.tell(some(&["b"]), now);
        typers.tell(some(&["a", "b"]), now);
        assert_eq!(ids(&typers), ["b", "a"], "first come first");

        // Stopping first, then the message.
        typers.tell(some(&["a"]), now);
        assert_eq!(typers.expire(soon), Some(Duration::from_secs(2)));
        assert_eq!(ids(&typers), ["b", "a"]);
        assert!(typers.wrote("b"));
        assert_eq!(ids(&typers), ["a"]);

        // The message first, then stopping.
        assert!(typers.wrote("a"));
        assert!(!typers.wrote("a"));
        typers.tell(some(&["a", "b"]), soon);
        assert_eq!(ids(&typers), ["b"], "not back before they stopped");
        typers.tell(some(&["b"]), soon);
        typers.tell(some(&["b", "a"]), soon);
        assert_eq!(ids(&typers), ["b", "a"], "writing another");

        // No message.
        typers.tell(some(&[]), soon);
        assert_eq!(typers.expire(soon + HOLD), None);
        assert!(typers.is_empty());

        // A pause isn't stopping.
        typers.tell(some(&["a"]), now);
        typers.tell(some(&[]), now);
        typers.tell(some(&["a"]), soon);
        assert_eq!(typers.expire(now + HOLD * 9), None);
        assert_eq!(ids(&typers), ["a"]);
    }
}
