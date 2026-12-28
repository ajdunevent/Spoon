//! Offers names and emoji while writing: people after "@", emoji after ":".

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use adw::{gdk, glib, gtk};

use crate::i18n::gettext;
use crate::people::Person;

/// How many to offer.
const MOST: usize = 6;

/// Stands for everyone in the room, among the people mentioned.
pub const EVERYONE: &str = "@room";

#[derive(Clone)]
pub enum Choice {
    Person(Person),
    Everyone,
    /// It, and its name.
    Emoji(&'static str, &'static str),
    Picture(Picture),
}

/// An emoji that's a picture.
#[derive(Clone, Debug, PartialEq)]
pub struct Picture {
    /// Without colons.
    pub name: String,
    pub uri: String,
    /// What it's from.
    pub pack: String,
}

/// What's being written where the cursor is.
#[derive(Debug, PartialEq)]
enum Word {
    Person(String),
    Emoji(String),
    /// A whole name of an emoji, with both colons.
    WholeEmoji(String),
}

fn word(text: &str) -> Option<Word> {
    let word = text.rsplit(char::is_whitespace).next()?;
    // Also right after an opening bracket or quote.
    let word = word.trim_start_matches(['(', '[', '"', '“', '\'']);
    if let Some(name) = word.strip_prefix('@') {
        return Some(Word::Person(name.to_lowercase()));
    }
    let name = word.strip_prefix(':')?;
    let fits = |n: &str| {
        n.len() >= 2
            && n.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+'))
    };
    if let Some(whole) = name.strip_suffix(':') {
        return fits(whole).then(|| Word::WholeEmoji(whole.to_owned()));
    }
    fits(name).then(|| Word::Emoji(name.to_owned()))
}

/// How well a person fits: lower is better, None is not at all.
fn fit(person: &Person, wanted: &str) -> Option<u8> {
    let name = person.name.to_lowercase();
    let id = person.id.trim_start_matches('@').to_lowercase();
    if name.starts_with(wanted) {
        Some(0)
    } else if name
        .split(|c: char| !c.is_alphanumeric())
        .any(|part| part.starts_with(wanted))
    {
        Some(1)
    } else if id.starts_with(wanted) {
        Some(2)
    } else if wanted.chars().count() > 1 && name.contains(wanted) {
        Some(3)
    } else {
        None
    }
}

/// The user's own first, then those of the room, then the others. Where two
/// have the same name, both are there.
fn all_emoji(wanted: &str, pictures: &[Picture]) -> Vec<Choice> {
    let wanted = wanted.to_lowercase();
    let mut found: Vec<&Picture> = Vec::new();
    for picture in pictures {
        let known = |p: &&Picture| p.name == picture.name && p.uri == picture.uri;
        if picture.name.to_lowercase().contains(&wanted) && !found.iter().any(known) {
            found.push(picture);
        }
    }
    found.sort_by_key(|p| !p.name.to_lowercase().starts_with(&wanted));
    let found = found.into_iter().cloned().map(Choice::Picture);
    found.chain(emoji(&wanted)).take(MOST).collect()
}

fn emoji(wanted: &str) -> Vec<Choice> {
    let mut found: Vec<(bool, usize, Choice)> = Vec::new();
    for emoji in emojis::iter() {
        let best = emoji
            .shortcodes()
            .filter(|code| code.contains(wanted))
            .min_by_key(|code| (!code.starts_with(wanted), code.len()));
        if let Some(code) = best {
            let choice = Choice::Emoji(emoji.as_str(), code);
            found.push((!code.starts_with(wanted), code.len(), choice));
        }
    }
    found.sort_by_key(|(inside, len, _)| (*inside, *len));
    found.into_iter().take(MOST).map(|(_, _, c)| c).collect()
}

/// Those in the conversation, the latest to say something first.
type People = Box<dyn Fn() -> Vec<Person>>;
type Avatar = Box<dyn Fn(&adw::Avatar, &str)>;
type Pictures = Box<dyn Fn() -> Vec<Picture>>;
type Show = Box<dyn Fn(&gtk::Image, &str)>;

/// Where what's offered comes from.
pub struct Sources {
    pub people: People,
    /// Whether to offer that.
    pub everyone: Rc<Cell<bool>>,
    pub avatar: Avatar,
    pub pictures: Pictures,
    pub picture: Show,
}

pub struct Completer {
    view: gtk::TextView,
    popover: gtk::Popover,
    list: gtk::ListBox,
    choices: RefCell<Vec<Choice>>,
    from: Sources,
    /// Called with what's written for someone or something that was chosen, and
    /// what it stands for.
    chosen: Box<dyn Fn(&str, &str)>,
    /// The same, for what was only written, so that it says less.
    meant: Box<dyn Fn(&str, &str)>,
    /// While this writes something itself.
    busy: Cell<bool>,
}

impl Completer {
    pub fn new(
        view: &gtk::TextView,
        from: Sources,
        chosen: Box<dyn Fn(&str, &str)>,
        meant: Box<dyn Fn(&str, &str)>,
    ) -> Rc<Self> {
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::Browse)
            .css_classes(["navigation-sidebar", "completions"])
            .build();
        // It never takes the focus: the user goes on writing.
        let popover = gtk::Popover::builder()
            .child(&list)
            .autohide(false)
            .has_arrow(false)
            .can_focus(false)
            .position(gtk::PositionType::Top)
            .css_classes(["completer"])
            .build();
        popover.set_parent(view);
        let p = popover.clone();
        view.connect_destroy(move |_| p.unparent());
        let this = Rc::new(Self {
            view: view.clone(),
            popover,
            list,
            choices: RefCell::default(),
            from,
            chosen,
            meant,
            busy: Cell::new(false),
        });
        let weak = Rc::downgrade(&this);
        // As soon as it's touched: with a finger, the text loses the focus
        // before a click would be complete.
        let click = gtk::GestureClick::builder()
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        click.connect_pressed(move |gesture, _, _, y| {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            let Some(this) = weak.upgrade() else { return };
            if let Some(row) = this.list.row_at_y(y as i32) {
                this.choose(row.index() as usize);
            }
        });
        this.list.add_controller(click);
        let weak = Rc::downgrade(&this);
        view.buffer().connect_cursor_position_notify(move |_| {
            // Once the text around it has changed, too.
            let weak = weak.clone();
            glib::idle_add_local_once(move || {
                if let Some(this) = weak.upgrade() {
                    this.update();
                }
            });
        });
        let weak = Rc::downgrade(&this);
        let focus = gtk::EventControllerFocus::new();
        focus.connect_leave(move |_| {
            let weak = weak.clone();
            glib::timeout_add_local_once(Duration::from_millis(250), move || {
                if let Some(this) = weak.upgrade().filter(|t| !t.view.has_focus()) {
                    this.popover.popdown();
                }
            });
        });
        view.add_controller(focus);
        this
    }

    fn before_cursor(&self) -> (gtk::TextIter, String) {
        let buffer = self.view.buffer();
        let cursor = buffer.iter_at_mark(&buffer.get_insert());
        let mut start = cursor;
        start.set_line_offset(0);
        (cursor, buffer.text(&start, &cursor, true).to_string())
    }

    fn update(&self) {
        if self.busy.get() || !self.view.has_focus() || self.view.buffer().has_selection() {
            self.popover.popdown();
            return;
        }
        let (cursor, before) = self.before_cursor();
        let choices = match word(&before) {
            Some(Word::Person(wanted)) => self.fitting(&wanted),
            Some(Word::Emoji(wanted)) => all_emoji(&wanted, &(self.from.pictures)()),
            Some(Word::WholeEmoji(name)) => {
                let pictures = (self.from.pictures)();
                if let Some(picture) = pictures.iter().find(|p| p.name == name) {
                    (self.meant)(&format!(":{name}:"), &picture.uri);
                } else if let Some(emoji) = emojis::get_by_shortcode(&name.to_lowercase()) {
                    self.write(name.chars().count() + 2, emoji.as_str());
                }
                Vec::new()
            }
            None => Vec::new(),
        };
        if choices.is_empty() {
            self.choices.take();
            self.popover.popdown();
            return;
        }
        while let Some(row) = self.list.row_at_index(0) {
            self.list.remove(&row);
        }
        for choice in &choices {
            let name = |c: &Choice| match c {
                Choice::Picture(p) => Some(p.name.clone()),
                _ => None,
            };
            let same = |c: &&Choice| name(c).is_some() && name(c) == name(choice);
            let twice = choices.iter().filter(same).count() > 1;
            self.list.append(&self.row(choice, twice));
        }
        self.list.select_row(self.list.row_at_index(0).as_ref());
        self.choices.replace(choices);
        let place = self.view.iter_location(&cursor);
        let (x, y) =
            self.view
                .buffer_to_window_coords(gtk::TextWindowType::Widget, place.x(), place.y());
        self.popover
            .set_pointing_to(Some(&gdk::Rectangle::new(x, y, 1, place.height())));
        self.popover.popup();
    }

    fn fitting(&self, wanted: &str) -> Vec<Choice> {
        let mut found: Vec<(u8, Choice)> = (self.from.people)()
            .into_iter()
            .filter_map(|p| Some((fit(&p, wanted)?, Choice::Person(p))))
            .collect();
        // Keeps their order where they fit as well.
        found.sort_by_key(|(fit, _)| *fit);
        let mut found: Vec<Choice> = found.into_iter().map(|(_, c)| c).collect();
        if self.from.everyone.get() && !wanted.is_empty() && "room".starts_with(wanted) {
            found.insert(0, Choice::Everyone);
        }
        found.truncate(MOST);
        found
    }

    /// `twice`: there's another one with this name.
    fn row(&self, choice: &Choice, twice: bool) -> gtk::ListBoxRow {
        let line = gtk::Box::builder().spacing(8).build();
        let label = |text: &str, classes: &[&str]| {
            gtk::Label::builder()
                .label(text)
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .css_classes(classes.to_vec())
                .build()
        };
        match choice {
            Choice::Person(person) => {
                let avatar = adw::Avatar::new(24, Some(&person.name), true);
                (self.from.avatar)(&avatar, &person.avatar);
                line.append(&avatar);
                line.append(&label(&person.name, &[]));
                let id = label(&person.id, &["dim-label", "caption"]);
                id.set_max_width_chars(24);
                line.append(&id);
            }
            Choice::Everyone => {
                line.append(&gtk::Image::from_icon_name("system-users-symbolic"));
                line.append(&label(EVERYONE, &[]));
                line.append(&label(
                    &gettext("Notify everyone here"),
                    &["dim-label", "caption"],
                ));
            }
            Choice::Emoji(emoji, name) => {
                line.append(&label(emoji, &[]));
                line.append(&label(&format!(":{name}:"), &["dim-label"]));
            }
            Choice::Picture(picture) => {
                let image = gtk::Image::builder().pixel_size(24).build();
                (self.from.picture)(&image, &picture.uri);
                line.append(&image);
                line.append(&label(&format!(":{}:", picture.name), &["dim-label"]));
                if twice {
                    let pack = label(&picture.pack, &["dim-label", "caption"]);
                    pack.set_max_width_chars(16);
                    line.append(&pack);
                }
            }
        }
        gtk::ListBoxRow::builder()
            .child(&line)
            .can_focus(false)
            .build()
    }

    /// Takes a key for the list. False if it isn't for it.
    pub fn key(&self, key: gdk::Key) -> bool {
        if !self.popover.is_visible() || self.choices.borrow().is_empty() {
            return false;
        }
        let at = self.list.selected_row().map_or(0, |r| r.index());
        let count = self.choices.borrow().len() as i32;
        match key {
            gdk::Key::Up | gdk::Key::Down => {
                let step = if key == gdk::Key::Up { count - 1 } else { 1 };
                let next = self.list.row_at_index((at + step) % count);
                self.list.select_row(next.as_ref());
            }
            gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::Tab => self.choose(at as usize),
            gdk::Key::Escape => {
                self.choices.take();
                self.popover.popdown();
            }
            _ => return false,
        }
        true
    }

    fn choose(&self, index: usize) {
        let Some(choice) = self.choices.borrow().get(index).cloned() else {
            return;
        };
        let (_, before) = self.before_cursor();
        // What was written of it goes.
        let len = match word(&before) {
            Some(Word::Person(w) | Word::Emoji(w)) => w.chars().count() + 1,
            _ => 0,
        };
        match choice {
            Choice::Person(person) => {
                let shown = format!("@{}", person.name.trim_start_matches('@'));
                self.write(len, &format!("{shown} "));
                (self.chosen)(&shown, &person.id);
            }
            Choice::Everyone => {
                self.write(len, &format!("{EVERYONE} "));
                (self.chosen)(EVERYONE, EVERYONE);
            }
            Choice::Emoji(emoji, _) => self.write(len, emoji),
            Choice::Picture(picture) => {
                let shown = format!(":{}:", picture.name);
                self.write(len, &format!("{shown} "));
                (self.chosen)(&shown, &picture.uri);
            }
        }
        self.choices.take();
        self.popover.popdown();
        self.view.grab_focus();
    }

    /// Replaces that many characters before the cursor.
    fn write(&self, len: usize, text: &str) {
        self.busy.set(true);
        let buffer = self.view.buffer();
        let mut end = buffer.iter_at_mark(&buffer.get_insert());
        let mut start = end;
        start.backward_chars(len as i32);
        buffer.begin_user_action();
        buffer.delete(&mut start, &mut end);
        buffer.insert(&mut start, text);
        buffer.end_user_action();
        self.busy.set(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_being_written() {
        let person = |w: &str| Some(Word::Person(w.into()));
        assert_eq!(word("hi @An"), person("an"));
        assert_eq!(word("(@"), person(""));
        assert_eq!(word("mail me@home"), None);
        assert_eq!(word("@An said"), None);
        assert_eq!(word("so :smi"), Some(Word::Emoji("smi".into())));
        assert_eq!(word("so :Cat"), Some(Word::Emoji("Cat".into())));
        assert_eq!(word(":+1:"), Some(Word::WholeEmoji("+1".into())));
        for no in [":", ":)", ":D", "at 10:30", "http://a.b", ""] {
            assert_eq!(word(no), None, "{no}");
        }
    }

    #[test]
    fn the_best_come_first() {
        let person = |name: &str, id: &str| Person {
            id: id.into(),
            name: name.into(),
            avatar: String::new(),
        };
        assert_eq!(fit(&person("Anna Berg", "@x:y"), "an"), Some(0));
        assert_eq!(fit(&person("Anna Berg", "@x:y"), "be"), Some(1));
        assert_eq!(fit(&person("Anna Berg", "@kim:y"), "ki"), Some(2));
        assert_eq!(fit(&person("Anna Berg", "@x:y"), "nn"), Some(3));
        assert_eq!(fit(&person("Anna Berg", "@x:y"), "n"), None);
        let Some(Choice::Emoji(found, _)) = emoji("spoon").into_iter().next() else {
            panic!("no spoon");
        };
        assert_eq!(found, "🥄");
    }

    #[test]
    fn pictures_come_before() {
        let picture = |name: &str, uri: &str, pack: &str| Picture {
            name: name.into(),
            uri: uri.into(),
            pack: pack.into(),
        };
        let all = [
            picture("my_spoon", "mxc://a/1", "Mine"),
            picture("Spoon", "mxc://a/2", "Mine"),
            picture("Spoon", "mxc://a/3", "Room"),
            picture("Spoon", "mxc://a/2", "Room"),
        ];
        let found = all_emoji("spo", &all);
        let uris: Vec<_> = found
            .iter()
            .map(|c| match c {
                Choice::Picture(p) => p.uri.as_str(),
                Choice::Emoji(emoji, _) => emoji,
                _ => "",
            })
            .collect();
        assert_eq!(uris[..4], ["mxc://a/2", "mxc://a/3", "mxc://a/1", "🥄"]);
    }
}
