//! Scrolling by touch that begins a bit sideways.
//!
//! GTK decides whether a finger scrolls by its very first movement, however
//! small: a pixel sideways, as when it lands, and the whole touch doesn't. Text
//! that can be selected then takes it. Here the finger has to go some way
//! first, as far as GTK asks for before anything moves.

use std::cell::Cell;

use adw::gtk;
use adw::prelude::*;

/// For a list that only scrolls along `along`.
pub fn steady(scroller: &gtk::ScrolledWindow, along: gtk::Orientation) {
    let all = scroller.observe_controllers();
    let all: Vec<gtk::GestureDrag> = (0..all.n_items())
        .filter_map(|i| all.item(i).and_downcast())
        .collect();
    let (pans, drags): (Vec<_>, Vec<_>) = all.into_iter().partition(|g| g.is::<gtk::GesturePan>());
    let ([pan], [drag]) = (pans.as_slice(), drags.as_slice()) else {
        return;
    };
    // When it gives up, so do those in its group: the one that scrolls.
    pan.ungroup();
    let mine = gtk::GestureDrag::builder()
        .propagation_phase(gtk::PropagationPhase::Capture)
        .touch_only(true)
        .build();
    let decided = std::rc::Rc::new(Cell::new(false));
    let d = decided.clone();
    mine.connect_drag_begin(move |_, _, _| d.set(false));
    // Sees each movement before GTK's own.
    mine.connect_drag_update(move |g, x, y| {
        let start = g
            .widget()
            .map_or(8, |w| w.settings().gtk_dnd_drag_threshold());
        // Not after GTK's own, by however little.
        if decided.get() || x.abs().max(y.abs()) < f64::from(start) {
            return;
        }
        decided.set(true);
        let (to, across) = match along {
            gtk::Orientation::Vertical => (y.abs(), x.abs()),
            _ => (x.abs(), y.abs()),
        };
        // As GTK tells them apart.
        if across > to * 2.0 {
            g.set_state(gtk::EventSequenceState::Denied);
        }
    });
    scroller.add_controller(mine.clone());
    mine.group_with(drag);
}

/// What was selected before the finger turned out to scroll isn't.
pub fn tidy(label: &gtk::Label) {
    let all = label.observe_controllers();
    for i in 0..all.n_items() {
        let Some(drag) = all.item(i).and_downcast::<gtk::GestureDrag>() else {
            continue;
        };
        let label = label.downgrade();
        drag.connect_cancel(move |_, _| {
            if let Some(label) = label.upgrade() {
                label.select_region(0, 0);
            }
        });
    }
}
