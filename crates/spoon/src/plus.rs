//! What the "+" beside the message box opens: a grid of what can be added.
//! Some of it unfolds into more, between its two rows.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::gtk;
use adw::prelude::*;
use gettextrs::gettext;

use crate::format;

/// How long the "+" takes to become an arrow, in milliseconds.
const TURN: u32 = 220;

/// What can be used now.
#[derive(Clone, Copy, PartialEq)]
pub struct Offers {
    pub camera: bool,
    pub microphone: bool,
    pub markdown: bool,
    pub new_line: bool,
}

/// One row, or several of what unfolds, and whether each is there.
type Cells = Vec<(gtk::Widget, fn(Offers) -> bool)>;

pub struct Plus {
    rows: Vec<(gtk::Grid, Cells)>,
    unfold: Vec<gtk::ToggleButton>,
    offers: Cell<Option<Offers>>,
}

impl Plus {
    pub fn new(button: &gtk::MenuButton) -> Rc<Self> {
        let popover = gtk::Popover::builder().css_classes(["plus"]).build();
        let always: fn(Offers) -> bool = |_| true;
        let one = |icon: &str, label: &str, more: &str, action: &str| {
            let button = gtk::Button::builder()
                .child(&inside(icon, label))
                .tooltip_text(more)
                .css_classes(["flat"])
                .build();
            let (popover, action) = (popover.downgrade(), format!("attach.{action}"));
            button.connect_clicked(move |button| {
                if let Some(popover) = popover.upgrade() {
                    popover.popdown();
                }
                let _ = button.activate_action(&action, None);
            });
            button.upcast::<gtk::Widget>()
        };
        let parent = |icon: &str, label: &str| {
            let button = gtk::ToggleButton::builder()
                .child(&inside(icon, label))
                .tooltip_text(label)
                .css_classes(["flat"])
                .build();
            button.update_state(&[gtk::accessible::State::Expanded(Some(false))]);
            button
        };
        let formatting = parent("format-text-rich-symbolic", &gettext("Format"));
        let capture = parent("capture-symbolic", &gettext("Capture"));

        // What's used most is at the bottom, next to the thumb.
        let top: Cells = vec![
            (formatting.clone().upcast(), |o| o.markdown),
            (
                one(
                    "chain-link-symbolic",
                    &gettext("Link"),
                    &gettext("Add Link"),
                    "link",
                ),
                |o| o.markdown,
            ),
            (
                one(
                    "poll-symbolic",
                    &gettext("Poll"),
                    &gettext("Create Poll"),
                    "poll",
                ),
                always,
            ),
            (
                one(
                    "mark-location-symbolic",
                    &gettext("Location"),
                    &gettext("Send Location"),
                    "location",
                ),
                always,
            ),
        ];
        let bottom: Cells = vec![
            (
                one(
                    "mail-attachment-symbolic",
                    &gettext("File"),
                    &gettext("Choose File"),
                    "file",
                ),
                always,
            ),
            (capture.clone().upcast(), |o| o.camera || o.microphone),
            (
                one(
                    "face-smile-symbolic",
                    &gettext("Emoji"),
                    &gettext("Emoji and Stickers"),
                    "emoji",
                ),
                always,
            ),
            (
                // For keyboards on the screen, which have no Shift+Enter.
                one(
                    "new-line-symbolic",
                    &gettext("New Line"),
                    &gettext("New Line"),
                    "new-line",
                ),
                |o| o.new_line,
            ),
        ];
        let formats: Cells = format::all()
            .into_iter()
            .map(|(action, typed, _)| {
                let (icon, label) = short(action);
                (one(icon, &label, &typed, action), always)
            })
            .collect();
        let captures: Cells = vec![
            (
                one(
                    "camera-photo-symbolic",
                    &gettext("Photo"),
                    &gettext("Take Photo"),
                    "photo",
                ),
                |o| o.camera,
            ),
            (
                one(
                    "camera-video-symbolic",
                    &gettext("Video"),
                    &gettext("Record Video"),
                    "video",
                ),
                |o| o.camera,
            ),
            (
                one(
                    "audio-input-microphone-symbolic",
                    &gettext("Audio"),
                    &gettext("Record Audio"),
                    "audio",
                ),
                |o| o.microphone,
            ),
        ];

        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        let mut rows = Vec::new();
        let mut row = |cells: Cells| {
            let grid = gtk::Grid::builder()
                .column_homogeneous(true)
                .css_classes(["message-actions", "plus-row"])
                .build();
            rows.push((grid.clone(), cells));
            grid
        };
        content.append(&row(top));
        let unfold = vec![formatting, capture];
        let mut folds = Vec::new();
        for cells in [formats, captures] {
            let grid = row(cells);
            grid.add_css_class("unfolded");
            let fold = gtk::Revealer::builder()
                .child(&grid)
                .transition_type(gtk::RevealerTransitionType::SlideDown)
                .build();
            content.append(&fold);
            folds.push(fold);
        }
        content.append(&row(bottom));
        for (i, parent) in unfold.iter().enumerate() {
            let (fold, other) = (folds[i].clone(), unfold[1 - i].downgrade());
            parent.connect_toggled(move |parent| {
                let open = parent.is_active();
                fold.set_reveal_child(open);
                parent.update_state(&[gtk::accessible::State::Expanded(Some(open))]);
                // One at a time.
                if open && let Some(other) = other.upgrade() {
                    other.set_active(false);
                }
            });
        }
        popover.set_child(Some(&content));

        let this = Rc::new(Self {
            rows,
            unfold,
            offers: Cell::default(),
        });
        let weak = Rc::downgrade(&this);
        popover.connect_closed(move |_| {
            if let Some(this) = weak.upgrade() {
                this.unfold.iter().for_each(|p| p.set_active(false));
            }
        });
        button.set_popover(Some(&popover));
        turn(button);
        this
    }

    /// Shows what there is, without holes.
    pub fn offer(&self, offers: Offers) {
        if self.offers.replace(Some(offers)) == Some(offers) {
            return;
        }
        let mut rows: Vec<Vec<&gtk::Widget>> = Vec::new();
        for (grid, cells) in &self.rows {
            while let Some(child) = grid.first_child() {
                grid.remove(&child);
            }
            let there = cells.iter().filter(|(_, there)| there(offers));
            rows.push(there.map(|(cell, _)| cell).collect());
        }
        if let [top, .., bottom] = &mut rows[..] {
            let columns = even(top, bottom);
            for ((grid, _), cells) in self.rows.iter().zip(&rows) {
                for (i, cell) in cells.iter().enumerate() {
                    grid.attach(*cell, (i % columns) as i32, (i / columns) as i32, 1, 1);
                }
                // All are as wide, however few there are.
                for column in cells.len()..columns {
                    grid.attach(&gtk::Box::default(), column as i32, 0, 1, 1);
                }
            }
        }
        for (parent, there) in self
            .unfold
            .iter()
            .zip([offers.markdown, offers.camera || offers.microphone])
        {
            if !there {
                parent.set_active(false);
            }
        }
    }
}

/// Rather three and three than four and two: Poll or Emoji, the third of the
/// four, goes to the other row. Returns how many are beside each other.
fn even<T>(top: &mut Vec<T>, bottom: &mut Vec<T>) -> usize {
    match (top.len(), bottom.len()) {
        (4, 2) => bottom.push(top.remove(2)),
        (2, 4) => top.push(bottom.remove(2)),
        _ => {}
    }
    top.len().max(bottom.len())
}

/// The icon and a word for a kind of formatting.
fn short(action: &str) -> (&'static str, String) {
    match action {
        "italics" => ("format-text-italic-symbolic", gettext("Italics")),
        "bold" => ("format-text-bold-symbolic", gettext("Bold")),
        "strikethrough" => ("format-text-strikethrough-symbolic", gettext("Strike")),
        "spoiler" => ("view-conceal-symbolic", gettext("Spoiler")),
        "code" => ("code-symbolic", gettext("Code")),
        "block" => ("utilities-terminal-symbolic", gettext("Block")),
        "quote" => ("format-indent-more-symbolic", gettext("Quote")),
        "list" => ("view-list-bullet-symbolic", gettext("List")),
        _ => ("view-list-ordered-symbolic", gettext("Numbers")),
    }
}

fn inside(icon: &str, label: &str) -> gtk::Box {
    let inside = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(3)
        .valign(gtk::Align::Center)
        .build();
    inside.append(&gtk::Image::from_icon_name(icon));
    inside.append(
        &gtk::Label::builder()
            .label(label)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .max_width_chars(11)
            .build(),
    );
    inside
}

/// The two lines of the "+" fold into an arrow while the menu is open.
fn turn(button: &gtk::MenuButton) {
    // From 0, the "+", to 1.
    let part = Rc::new(Cell::new(0.0));
    let sign = gtk::DrawingArea::builder()
        .content_width(16)
        .content_height(16)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .build();
    let p = part.clone();
    sign.set_draw_func(move |sign, cr, _, _| {
        let color = sign.color();
        cr.set_source_rgba(
            color.red().into(),
            color.green().into(),
            color.blue().into(),
            color.alpha().into(),
        );
        cr.set_line_width(2.0);
        cr.set_line_cap(gtk::cairo::LineCap::Round);
        let between = |from: f64, to: f64| from + (to - from) * p.get();
        // The one across becomes the left half, the other the right one.
        for ends in [
            [((2.0, 8.0), (2.5, 10.8)), ((14.0, 8.0), (8.0, 5.3))],
            [((8.0, 2.0), (8.0, 5.3)), ((8.0, 14.0), (13.5, 10.8))],
        ] {
            for ((x, y), (to_x, to_y)) in ends {
                cr.line_to(between(x, to_x), between(y, to_y));
            }
            let _ = cr.stroke();
        }
    });
    button.set_child(Some(&sign));
    let target = adw::CallbackAnimationTarget::new({
        let (part, sign) = (part.clone(), sign.downgrade());
        move |value| {
            part.set(value);
            if let Some(sign) = sign.upgrade() {
                sign.queue_draw();
            }
        }
    });
    let going: RefCell<Option<adw::TimedAnimation>> = RefCell::default();
    let sign = sign.downgrade();
    button.connect_active_notify(move |button| {
        let Some(sign) = sign.upgrade() else { return };
        if let Some(before) = going.take() {
            before.pause();
        }
        let to = if button.is_active() { 1.0 } else { 0.0 };
        let animation = adw::TimedAnimation::builder()
            .widget(&sign)
            .value_from(part.get())
            .value_to(to)
            .duration(TURN)
            .target(&target)
            .build();
        animation.play();
        going.replace(Some(animation));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evens_out() {
        let check = |top: &[&str], bottom: &[&str]| {
            let (mut top, mut bottom) = (top.to_vec(), bottom.to_vec());
            let columns = even(&mut top, &mut bottom);
            (top.join(" "), bottom.join(" "), columns)
        };
        let is = |top: &str, bottom: &str, columns| (top.to_owned(), bottom.to_owned(), columns);
        let all = ["Format", "Link", "Poll", "Location"];
        let few = ["Poll", "Location"];
        assert_eq!(
            check(&all, &["File", "Emoji"]),
            is("Format Link Location", "File Emoji Poll", 3)
        );
        assert_eq!(
            check(&few, &["File", "Capture", "Emoji", "New Line"]),
            is("Poll Location Emoji", "File Capture New Line", 3)
        );
        // Nothing to even out.
        assert_eq!(check(&all, &["File", "Capture", "Emoji"]).2, 4);
        assert_eq!(check(&few, &["File", "Capture", "Emoji"]).2, 3);
        assert_eq!(
            check(&few, &["File", "Emoji"]),
            is("Poll Location", "File Emoji", 2)
        );
    }
}
