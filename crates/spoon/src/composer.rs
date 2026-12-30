//! The message box, the header's title, and the typing dots. From Piopio.

use std::cell::Cell;
use std::rc::Rc;

use adw::prelude::*;
use adw::{gdk, glib, gtk};

use crate::i18n::gettext;
use crate::marks::Marked;

/// Three dots bouncing in turn (see style.css).
pub fn typing_dots() -> gtk::Box {
    let dots = gtk::Box::builder()
        .spacing(4)
        .valign(gtk::Align::Center)
        .build();
    for nth in ["first", "second", "third"] {
        dots.append(
            &gtk::Box::builder()
                .valign(gtk::Align::Center)
                .css_classes(["typing-dot", nth])
                .build(),
        );
    }
    dots
}

/// A picture, a name, and a line under it.
pub struct HeaderTitle {
    pub widget: gtk::Box,
    pub avatar: adw::Avatar,
    /// Which account it's with.
    pub mark: Marked,
    /// The picture, to click for more.
    pub picture: gtk::Button,
    title: gtk::Label,
    subtitle: gtk::Label,
    /// The subtitle, or typing dots in its place.
    under: gtk::Stack,
}

impl HeaderTitle {
    pub fn new() -> Self {
        let avatar = adw::Avatar::new(32, None, true);
        let mark = Marked::new(&avatar);
        let picture = gtk::Button::builder()
            .child(&mark.widget)
            .tooltip_text(gettext("Info"))
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular", "sender-picture"])
            .build();
        let title = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["title"])
            .build();
        let subtitle = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["subtitle"])
            .build();
        let dots = typing_dots();
        dots.set_halign(gtk::Align::Start);
        dots.set_tooltip_text(Some(&gettext("Typing…")));
        dots.add_css_class("typing");
        let under = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .visible(false)
            .build();
        under.add_named(&subtitle, Some("subtitle"));
        under.add_named(&dots, Some("typing"));
        let labels = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .valign(gtk::Align::Center)
            .build();
        labels.append(&title);
        labels.append(&under);
        let widget = gtk::Box::builder()
            .spacing(10)
            .margin_start(4)
            .css_classes(["chat-title"])
            .build();
        widget.append(&picture);
        widget.append(&labels);
        Self {
            widget,
            avatar,
            mark,
            picture,
            title,
            subtitle,
            under,
        }
    }

    pub fn set_title(&self, title: &str) {
        self.title.set_label(title);
        self.avatar.set_text(Some(title));
    }

    pub fn set_subtitle(&self, subtitle: &str) {
        self.subtitle.set_label(subtitle);
        self.update_under();
    }

    pub fn show_typing(&self, on: bool) {
        let name = if on { "typing" } else { "subtitle" };
        if self.under.visible_child_name().as_deref() != Some(name) {
            self.under.set_visible_child_name(name);
        }
        self.update_under();
    }

    /// The line under the name only when there's something on it.
    pub fn update_under(&self) {
        let typing = self.under.visible_child_name().as_deref() == Some("typing");
        self.under
            .set_visible(typing || !self.subtitle.label().is_empty());
    }
}

/// The box to write in: grows with what's written (up to a few lines, then
/// scrolls), Enter sends, or only with Ctrl, and Shift+Enter starts a new line.
#[derive(Clone)]
pub struct Composer {
    pub widget: gtk::Widget,
    pub view: gtk::TextView,
    placeholder: gtk::Label,
    scroller: gtk::ScrolledWindow,
    /// How many lines the box grows to before it scrolls: fewer on a phone.
    max_lines: Rc<Cell<i32>>,
    /// Underlines misspelt words and offers corrections in the context
    /// menu. Kept here so it lives as long as the box.
    _spelling: libspelling::TextBufferAdapter,
}

impl Composer {
    /// Lines before the box scrolls, on a desktop and on a phone.
    const DESKTOP_LINES: i32 = 10;
    const PHONE_LINES: i32 = 6;

    pub fn new() -> Self {
        // A GtkSourceView buffer only because libspelling needs one: no
        // syntax highlighting, and no style scheme so the box keeps the
        // app's own colours.
        let buffer = sourceview5::Buffer::builder()
            .highlight_syntax(false)
            .highlight_matching_brackets(false)
            .build();
        sourceview5::prelude::BufferExt::set_style_scheme(
            &buffer,
            None::<&sourceview5::StyleScheme>,
        );
        let spelling =
            libspelling::TextBufferAdapter::new(&buffer, &libspelling::Checker::default());
        spelling.set_enabled(true);
        let view = sourceview5::View::builder()
            .buffer(&buffer)
            .wrap_mode(gtk::WrapMode::WordChar)
            .accepts_tab(false)
            .input_hints(gtk::InputHints::SPELLCHECK | gtk::InputHints::EMOJI)
            .top_margin(8)
            .bottom_margin(8)
            .left_margin(0)
            .right_margin(6)
            .css_classes(["composer-text"])
            .extra_menu(&spelling.menu_model())
            .build();
        view.insert_action_group("spelling", Some(&spelling));
        let view: gtk::TextView = view.upcast();
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::External)
            .propagate_natural_height(true)
            .hexpand(true)
            .child(&view)
            .build();
        let placeholder = gtk::Label::builder()
            .label(gettext("Message"))
            .xalign(0.0)
            .halign(gtk::Align::Start)
            .valign(gtk::Align::Start)
            .margin_start(1)
            .margin_top(8)
            .can_target(false)
            .css_classes(["dim-label"])
            .build();
        let overlay = gtk::Overlay::builder()
            .child(&scroller)
            .hexpand(true)
            .css_classes(["composer-box"])
            .build();
        overlay.add_overlay(&placeholder);
        let composer = Self {
            widget: overlay.upcast(),
            view,
            placeholder,
            scroller,
            max_lines: Rc::new(Cell::new(Self::DESKTOP_LINES)),
            _spelling: spelling,
        };
        let placeholder = composer.placeholder.clone();
        let weak = (
            composer.view.downgrade(),
            composer.scroller.downgrade(),
            composer.max_lines.clone(),
        );
        let fit_soon = move || {
            let (view, scroller, lines) = weak.clone();
            glib::idle_add_local_once(move || {
                if let (Some(view), Some(scroller)) = (view.upgrade(), scroller.upgrade()) {
                    fit(&view, &scroller, lines.get());
                }
            });
        };
        // A line more, and the text view scrolls to the cursor before there's
        // room for it, and stays like that: too high, with a gap below. While
        // all of it fits there's nothing to scroll.
        let weak = composer.scroller.downgrade();
        composer
            .scroller
            .vadjustment()
            .connect_value_changed(move |place| {
                let fits = weak
                    .upgrade()
                    .is_some_and(|s| s.vscrollbar_policy() == gtk::PolicyType::External);
                if fits && place.value() != 0.0 {
                    place.set_value(0.0);
                }
            });
        // Once it shows, too, with a width to break lines at: a long draft put
        // back before then gets its scrollbar. From Piopio.
        let shown = fit_soon.clone();
        composer.view.connect_map(move |_| shown());
        composer.view.buffer().connect_changed(move |b| {
            placeholder.set_visible(b.char_count() == 0);
            fit_soon();
        });
        composer.set_narrow(false);
        composer
    }

    /// Phone or desktop: how far the box grows before it scrolls.
    pub fn set_narrow(&self, narrow: bool) {
        self.max_lines.set(match narrow {
            true => Self::PHONE_LINES,
            false => Self::DESKTOP_LINES,
        });
        fit(&self.view, &self.scroller, self.max_lines.get());
    }

    pub fn text(&self) -> String {
        let buffer = self.view.buffer();
        buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), false)
            .to_string()
    }

    /// Replaces the text, leaving the cursor at its end.
    pub fn set_text(&self, text: &str) {
        let buffer = self.view.buffer();
        buffer.set_text(text);
        buffer.place_cursor(&buffer.end_iter());
    }

    /// Puts a word where the cursor is, with spaces around it.
    pub fn insert_word(&self, word: &str) {
        let buffer = self.view.buffer();
        buffer.delete_selection(true, true);
        let cursor = buffer.iter_at_mark(&buffer.get_insert());
        let mut before = cursor;
        if before.backward_char() && !before.char().is_whitespace() {
            buffer.insert_at_cursor(" ");
        }
        buffer.insert_at_cursor(word);
        buffer.insert_at_cursor(" ");
    }

    /// Puts something where the cursor is, just so.
    pub fn insert(&self, text: &str) {
        let buffer = self.view.buffer();
        buffer.delete_selection(true, true);
        buffer.insert_at_cursor(text);
    }

    /// What's selected, in characters: from where to where.
    fn selected(&self) -> (usize, usize) {
        let buffer = self.view.buffer();
        let at = |i: &gtk::TextIter| usize::try_from(i.offset()).unwrap_or(0);
        match buffer.selection_bounds() {
            Some((from, to)) => (at(&from), at(&to)),
            None => {
                let cursor = at(&buffer.iter_at_mark(&buffer.get_insert()));
                (cursor, cursor)
            }
        }
    }

    pub fn selected_text(&self) -> String {
        let (from, to) = self.selected();
        self.text().chars().skip(from).take(to - from).collect()
    }

    /// Formats what's selected, or makes a place to write in.
    pub fn format(&self, kind: crate::format::Kind) {
        let (from, to) = self.selected();
        let change = crate::format::change(&self.text(), from, to, kind);
        let buffer = self.view.buffer();
        let iter = |at: usize| buffer.iter_at_offset(i32::try_from(at).unwrap_or(i32::MAX));
        // Undone all at once.
        buffer.begin_user_action();
        let (mut from, mut to) = (iter(change.part.0), iter(change.part.1));
        buffer.delete(&mut from, &mut to);
        buffer.insert(&mut from, &change.text);
        buffer.end_user_action();
        buffer.select_range(&iter(change.select.1), &iter(change.select.0));
        self.view.scroll_mark_onscreen(&buffer.get_insert());
    }

    /// What the empty box says.
    pub fn set_hint(&self, hint: &str) {
        self.placeholder.set_label(hint);
    }

    pub fn grab_focus(&self) {
        self.view.grab_focus();
    }

    pub fn connect_changed(&self, f: impl Fn(&str) + 'static) {
        let this = self.clone();
        self.view.buffer().connect_changed(move |_| f(&this.text()));
    }

    /// Enter (without Shift) sends, or only with Ctrl if `new_line`. `first`
    /// sees the keys before that, and may keep them.
    pub fn connect_activate(
        &self,
        first: impl Fn(gdk::Key) -> bool + 'static,
        new_line: impl Fn() -> bool + 'static,
        f: impl Fn() + 'static,
    ) {
        // While an input method is putting a word together, Enter is its own.
        let composing = Rc::new(Cell::new(false));
        let c = composing.clone();
        self.view
            .connect_preedit_changed(move |_, word| c.set(!word.is_empty()));
        let keys = gtk::EventControllerKey::builder()
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        keys.connect_key_pressed(move |_, key, _, state| {
            let plain = !state.intersects(
                gdk::ModifierType::CONTROL_MASK
                    | gdk::ModifierType::ALT_MASK
                    | gdk::ModifierType::SHIFT_MASK,
            );
            if plain && !composing.get() && first(key) {
                return glib::Propagation::Stop;
            }
            let enter = matches!(key, gdk::Key::Return | gdk::Key::KP_Enter);
            let sends = !state.contains(gdk::ModifierType::SHIFT_MASK)
                && (state.contains(gdk::ModifierType::CONTROL_MASK) || !new_line());
            if enter && !composing.get() && sends {
                f();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        self.view.add_controller(keys);
    }
}

/// Grows the box with the text up to so many lines, then scrolls; no scrollbar
/// until then, since even unused it makes the box taller.
fn fit(view: &gtk::TextView, scroller: &gtk::ScrolledWindow, lines: i32) {
    let (_, line) = view.create_pango_layout(Some("X")).pixel_size();
    let line = if line > 0 { line } else { 20 };
    let most = line * lines + view.top_margin() + view.bottom_margin();
    scroller.set_max_content_height(most);
    // Not on the screen yet: there's no telling where lines break.
    if view.width() == 0 {
        return;
    }
    let (_, natural, ..) = view.measure(gtk::Orientation::Vertical, view.width());
    let policy = match natural > most {
        true => gtk::PolicyType::Automatic,
        false => gtk::PolicyType::External,
    };
    if scroller.vscrollbar_policy() == policy {
        return;
    }
    scroller.set_vscrollbar_policy(policy);
    if natural > most {
        // Once it has grown. A scroll that begins before that keeps the text
        // view from noticing its new height: it goes past the end of the text.
        let place = scroller.vadjustment();
        let frames = Cell::new(0);
        view.add_tick_callback(move |view, _| {
            frames.set(frames.get() + 1);
            let grown = place.page_size() + 1.0 >= f64::from(most);
            if frames.get() < 2 || (!grown && frames.get() < 60) {
                // After pasting, it already scrolls by itself. It looks at
                // its height again once told to.
                if frames.get() > 1 {
                    view.queue_allocate();
                }
                return glib::ControlFlow::Continue;
            }
            view.scroll_mark_onscreen(&view.buffer().get_insert());
            glib::ControlFlow::Break
        });
    } else {
        scroller.vadjustment().set_value(0.0);
    }
}
