//! A message made of several parts, below each other: paragraphs, lists,
//! quotes and code.

use adw::gtk;
use adw::prelude::*;
use spoon_dbus::Part;

use crate::beside::beside;
use crate::pan;

/// Between parts, and between the lines of a list.
const APART: i32 = 9;
const CLOSE: i32 = 4;
/// How far a list in a list is moved in.
const STEP: i32 = 20;

/// `words`: makes the text of a part from its markup. True for code.
pub fn show(parts: &[Part], mut words: impl FnMut(&str, bool) -> gtk::Widget) -> gtk::Widget {
    let stack = || {
        gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build()
    };
    // The message, and the quotes that are open, one in another.
    let mut open = vec![stack()];
    // The bullets and numbers of each list, all as wide as the widest.
    let mut marks: Vec<gtk::SizeGroup> = Vec::new();
    let mut before: Option<&Part> = None;
    for part in parts {
        let (kind, lists, quotes, mark, markup) = part;
        let (lists, quotes) = (*lists as usize, *quotes as usize);
        let same = before.map_or(0, |b| b.2 as usize).min(quotes);
        let in_list = before.is_some_and(|b| b.1 > 0 && b.2 == part.2) && lists > 0;
        let mut gap = match before {
            None => 0,
            Some(_) if in_list => CLOSE,
            Some(_) => APART,
        };
        open.truncate(same + 1);
        while open.len() <= quotes {
            let quote = stack();
            quote.add_css_class("quoted");
            quote.set_margin_top(std::mem::take(&mut gap));
            if let Some(around) = open.last() {
                around.append(&quote);
            }
            open.push(quote);
        }
        if !in_list {
            marks.clear();
        }
        marks.truncate(lists);
        while marks.len() < lists {
            marks.push(gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal));
        }
        let content: gtk::Widget = match kind.as_str() {
            "code" => code(&words(&format!("<tt>{markup}</tt>"), true)),
            "line" => gtk::Separator::new(gtk::Orientation::Horizontal).upcast(),
            _ => words(markup, false),
        };
        let row: gtk::Widget = match marks.last() {
            Some(group) => {
                let mark = gtk::Label::builder()
                    .label(mark)
                    .xalign(1.0)
                    .valign(gtk::Align::Start)
                    .margin_start(4 + STEP * (lists as i32 - 1))
                    .build();
                group.add_widget(&mark);
                let row = beside(&content, 7, gtk::Align::Start, true);
                row.prepend(&mark);
                row.upcast()
            }
            None => content,
        };
        row.set_margin_top(gap);
        if let Some(around) = open.last() {
            around.append(&row);
        }
        before = Some(part);
    }
    open.swap_remove(0).upcast()
}

/// Code keeps its lines, and scrolls sideways if they're long.
fn code(text: &gtk::Widget) -> gtk::Widget {
    text.set_margin_start(9);
    text.set_margin_end(9);
    text.set_margin_top(7);
    text.set_margin_bottom(7);
    let scroller = gtk::ScrolledWindow::builder()
        .vscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_width(true)
        .propagate_natural_height(true)
        .child(text)
        .css_classes(["code"])
        .build();
    pan::steady(&scroller, gtk::Orientation::Horizontal);
    scroller.upcast()
}
