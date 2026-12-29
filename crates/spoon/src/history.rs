//! The scrolling list of messages, which keeps still.
//!
//! In an ordinary scrolled box, a message added or growing above what's on
//! screen pushes everything down, and putting the scroll position right
//! afterwards comes a frame too late: the text jumps, and jumps back. This
//! widget lays its rows out around one that is on screen instead. That row
//! keeps its place; whatever changes above it makes room upwards.
//!
//! Scroll positions here have no fixed start. When older messages come in, the
//! range grows at its lower end (below zero, usually) and the current position
//! keeps its number, so a scroll or a fling under way isn't disturbed either.

use std::cell::{Cell, RefCell};

use adw::prelude::*;
use adw::subclass::prelude::*;
use adw::{glib, gtk};

/// Rows take the whole width up to this, and in a wider window two thirds of
/// it, in the middle.
const FULL_WIDTH: i32 = 860;
/// This close to the end counts as having seen the last message.
const NEAR: f64 = 80.0;
/// How long a message takes to come in smoothly, in milliseconds.
const EASE: u32 = 200;

/// How wide the conversation is in a window with this much room.
pub fn content_width(room: i32) -> i32 {
    room.min((room * 2 / 3).max(FULL_WIDTH))
}

struct Row {
    widget: gtk::Widget,
    /// Where it was put last, in scroll positions. None for a new one.
    placed: Option<(f64, f64)>,
}

mod imp {
    use super::*;

    type Callback = RefCell<Option<Box<dyn Fn()>>>;

    #[derive(Default)]
    pub struct History {
        pub(super) rows: RefCell<Vec<Row>>,
        pub(super) hadjustment: RefCell<Option<gtk::Adjustment>>,
        pub(super) vadjustment: RefCell<Option<gtk::Adjustment>>,
        handler: RefCell<Option<glib::SignalHandlerId>>,
        /// Staying at the end as messages arrive.
        pub(super) stuck: Cell<bool>,
        /// The end of the list isn't the end of the conversation: messages
        /// coming in after it mustn't be followed.
        pub(super) partial: Cell<bool>,
        /// A row to show, and how far down the page.
        pub(super) target: RefCell<Option<(gtk::Widget, f64)>>,
        /// Changing the scroll position ourselves.
        pub(super) placing: Cell<bool>,
        /// Below the last row, without being one: whoever is writing.
        pub(super) foot: RefCell<Option<gtk::Widget>>,
        pub(super) foot_tall: Cell<f64>,
        /// How tall it all was.
        total: Cell<f64>,
        /// How much higher it will be than it shows yet.
        lag: Cell<f64>,
        /// What's new is to come in smoothly.
        pub(super) ease: Cell<bool>,
        easing: RefCell<Option<adw::TimedAnimation>>,
        width: Cell<i32>,
        pub(super) scrolled: Callback,
        pub(super) resized: Callback,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for History {
        const NAME: &'static str = "SpoonHistory";
        type Type = super::History;
        type ParentType = gtk::Widget;
        type Interfaces = (gtk::Scrollable,);
    }

    impl ObjectImpl for History {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPERTIES: std::sync::OnceLock<Vec<glib::ParamSpec>> =
                std::sync::OnceLock::new();
            PROPERTIES.get_or_init(|| {
                [
                    "hadjustment",
                    "vadjustment",
                    "hscroll-policy",
                    "vscroll-policy",
                ]
                .map(glib::ParamSpecOverride::for_interface::<gtk::Scrollable>)
                .to_vec()
            })
        }

        fn set_property(&self, _: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
            match pspec.name() {
                "hadjustment" => {
                    self.hadjustment.replace(value.get().unwrap());
                }
                "vadjustment" => self.set_vadjustment(value.get().unwrap()),
                _ => {}
            }
        }

        fn property(&self, _: usize, pspec: &glib::ParamSpec) -> glib::Value {
            match pspec.name() {
                "hadjustment" => self.hadjustment.borrow().to_value(),
                "vadjustment" => self.vadjustment.borrow().to_value(),
                _ => gtk::ScrollablePolicy::Minimum.to_value(),
            }
        }

        fn constructed(&self) {
            self.parent_constructed();
            self.stuck.set(true);
            self.obj().set_overflow(gtk::Overflow::Hidden);
        }

        fn dispose(&self) {
            self.set_vadjustment(None);
            for row in self.rows.take() {
                row.widget.unparent();
            }
            if let Some(foot) = self.foot.take() {
                foot.unparent();
            }
        }
    }

    impl ScrollableImpl for History {}

    impl WidgetImpl for History {
        fn request_mode(&self) -> gtk::SizeRequestMode {
            gtk::SizeRequestMode::ConstantSize
        }

        fn measure(&self, orientation: gtk::Orientation, _: i32) -> (i32, i32, i32, i32) {
            match orientation {
                gtk::Orientation::Horizontal => (0, 400, -1, -1),
                _ => (0, 200, -1, -1),
            }
        }

        fn size_allocate(&self, width: i32, height: i32, _: i32) {
            self.place(width, height);
            if self.width.replace(width) != width {
                let weak = self.obj().downgrade();
                glib::idle_add_local_once(move || {
                    if let Some(this) = weak.upgrade()
                        && let Some(f) = &*this.imp().resized.borrow()
                    {
                        f();
                    }
                });
            }
        }

        /// Moving with the keyboard to a row out of sight brings it in.
        fn set_focus_child(&self, child: Option<&gtk::Widget>) {
            self.parent_set_focus_child(child);
            let Some(adj) = self.vadjustment.borrow().clone() else {
                return;
            };
            let placed = child.and_then(|child| {
                let rows = self.rows.borrow();
                rows.iter().find(|r| r.widget == *child)?.placed
            });
            let Some((top, tall)) = placed else { return };
            if top + tall <= adj.value() {
                adj.set_value(top);
            } else if top >= adj.value() + adj.page_size() {
                adj.set_value(top + tall - adj.page_size());
            }
        }
    }

    impl History {
        fn set_vadjustment(&self, new: Option<gtk::Adjustment>) {
            let old = self.vadjustment.replace(new.clone());
            if let (Some(old), Some(handler)) = (old, self.handler.take()) {
                old.disconnect(handler);
            }
            if let Some(adj) = new {
                let weak = self.obj().downgrade();
                let handler = adj.connect_value_changed(move |adj| {
                    let Some(this) = weak.upgrade() else { return };
                    let imp = this.imp();
                    if imp.placing.get() {
                        return;
                    }
                    let at_end = adj.upper() - adj.page_size() - adj.value() < 1.0;
                    imp.stuck.set(at_end && !imp.partial.get());
                    this.queue_allocate();
                    if let Some(f) = &*imp.scrolled.borrow() {
                        f();
                    }
                });
                self.handler.replace(Some(handler));
            }
            self.obj().queue_allocate();
        }

        /// The row that keeps its place: the lowest one wholly on screen,
        /// since what's still loading comes in at the top. Its position in
        /// the list, and where its bottom edge is.
        fn anchor(&self, value: f64, page: f64) -> Option<(usize, f64)> {
            let rows = self.rows.borrow();
            let placed = rows
                .iter()
                .enumerate()
                .filter_map(|(i, r)| r.placed.map(|(top, tall)| (i, top, top + tall)))
                .filter(|(_, top, bottom)| bottom > top);
            let mut best: Option<(f64, usize, f64)> = None;
            for (i, top, bottom) in placed {
                // How far it is from being wholly visible.
                let out = (value - top).max(0.0) + (bottom - value - page).max(0.0);
                if best.is_none_or(|(least, ..)| out <= least) {
                    best = Some((out, i, bottom));
                }
            }
            best.map(|(_, i, bottom)| (i, bottom))
        }

        /// Shows it all where it was, and moves it to where it should be.
        fn ease_in(&self, by: f64) {
            self.lag.set(by);
            let weak = self.obj().downgrade();
            // Not in the middle of laying out.
            glib::idle_add_local_once(move || {
                let Some(this) = weak.upgrade() else { return };
                let weak = this.downgrade();
                let move_to = adw::CallbackAnimationTarget::new(move |lag| {
                    if let Some(this) = weak.upgrade() {
                        this.imp().lag.set(lag);
                        this.queue_allocate();
                    }
                });
                let easing = adw::TimedAnimation::new(&this, by, 0.0, EASE, move_to);
                easing.play();
                if let Some(old) = this.imp().easing.replace(Some(easing)) {
                    old.pause();
                }
            });
        }

        fn place(&self, width: i32, height: i32) {
            let Some(adj) = self.vadjustment.borrow().clone() else {
                return;
            };
            let page = f64::from(height);
            let row_width = content_width(width);
            let left = (width - row_width) / 2;
            // Against the size it had: a keyboard sliding in, say, takes room
            // from the bottom.
            let anchor = self.anchor(adj.value(), adj.page_size());
            let mut rows = self.rows.borrow_mut();
            let target = match page > 1.0 {
                true => self.target.take(),
                false => None,
            };
            let mut target_top = None;

            let mut total = 0.0;
            let mut bottom = 0.0;
            let mut talls = Vec::with_capacity(rows.len());
            for (i, row) in rows.iter().enumerate() {
                let (min_width, ..) = row.widget.measure(gtk::Orientation::Horizontal, -1);
                let (_, tall, ..) = row
                    .widget
                    .measure(gtk::Orientation::Vertical, row_width.max(min_width));
                if target.as_ref().is_some_and(|(w, _)| *w == row.widget) {
                    target_top = Some(total);
                }
                talls.push((tall, row_width.max(min_width)));
                total += f64::from(tall);
                if anchor.is_some_and(|(a, _)| a == i) {
                    bottom = total;
                }
            }
            let foot = self.foot.borrow();
            let foot = foot.as_ref().filter(|f| f.is_visible());
            let foot_tall = foot.map_or(0, |f| f.measure(gtk::Orientation::Vertical, row_width).1);
            self.foot_tall.set(f64::from(foot_tall));
            total += f64::from(foot_tall);
            let more = total - self.total.replace(total);
            let fits = total <= page;
            let start = match anchor {
                Some((_, was)) if !self.stuck.get() && !fits && target_top.is_none() => {
                    was - bottom
                }
                _ => adj.lower(),
            };
            let end = start + total.max(page);
            let value = if let (Some(top), Some((_, down))) = (target_top, target) {
                let value = (start + top - page * down).clamp(start, end - page);
                self.stuck.set(value >= end - page && !self.partial.get());
                value
            } else if self.stuck.get() || fits {
                end - page
            } else {
                adj.value().clamp(start, end - page)
            };
            self.placing.set(true);
            adj.configure(value, start, end, page * 0.1, page * 0.9, page);
            if let Some(h) = &*self.hadjustment.borrow() {
                let w = f64::from(width);
                h.configure(0.0, 0.0, w, w * 0.1, w * 0.9, w);
            }
            self.placing.set(false);
            let ease = self.ease.take() && (self.stuck.get() || fits);
            if ease && more != 0.0 && more.abs() < page {
                self.ease_in(self.lag.get() + more);
            }
            let lag = self.lag.get();

            // Few messages sit at the bottom, by the box to write in.
            let mut top = start + (page - total).max(0.0);
            for (row, (tall, row_width)) in rows.iter_mut().zip(talls) {
                let y = top - value + lag;
                let tall_f = f64::from(tall);
                row.placed = Some((top, tall_f));
                // A little beyond the edges, ready to be scrolled to.
                let near = y + tall_f > -page && y < 2.0 * page;
                row.widget.set_child_visible(near);
                if near {
                    let at = gtk::gdk::Rectangle::new(left, y.round() as i32, row_width, tall);
                    row.widget.size_allocate(&at, -1);
                }
                top += tall_f;
            }
            if let Some(foot) = foot {
                let y = (top - value + lag).round() as i32;
                let at = gtk::gdk::Rectangle::new(left, y, row_width, foot_tall);
                foot.size_allocate(&at, -1);
            }
        }
    }
}

glib::wrapper! {
    pub struct History(ObjectSubclass<imp::History>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::Scrollable;
}

impl Default for History {
    fn default() -> Self {
        glib::Object::builder()
            .property("css-classes", ["chat-history"].to_value())
            .build()
    }
}

impl History {
    /// At `at`, takes `gone` rows out and puts these in. A row that is in both
    /// stays where it is, with its focus and selection.
    pub fn splice(&self, at: usize, gone: usize, new: &[gtk::Box]) {
        let mut rows = self.imp().rows.borrow_mut();
        let mut before = at
            .checked_sub(1)
            .and_then(|i| rows.get(i))
            .map(|r| r.widget.clone());
        let mut old: Vec<Row> = rows.splice(at..at + gone, []).collect();
        for (i, row) in new.iter().enumerate() {
            let widget: gtk::Widget = row.clone().upcast();
            let kept = old.iter().position(|r| r.widget == widget);
            let placed = kept.and_then(|k| old.swap_remove(k).placed);
            if widget.parent().is_none() || widget.prev_sibling() != before {
                widget.insert_after(self, before.as_ref());
            }
            before = Some(widget.clone());
            rows.insert(at + i, Row { widget, placed });
        }
        drop(rows);
        for row in old {
            row.widget.unparent();
        }
        self.queue_resize();
        // Its own size never changes, so nothing else would ask for this.
        self.queue_allocate();
    }

    fn vadj(&self) -> gtk::Adjustment {
        self.imp().vadjustment.borrow().clone().unwrap_or_default()
    }

    /// The last message is on screen, or nearly.
    pub fn near_end(&self) -> bool {
        let adj = self.vadj();
        // What's to be shown decides that.
        if self.imp().target.borrow().is_some() {
            return false;
        }
        self.imp().stuck.get() || adj.upper() - adj.page_size() - adj.value() < NEAR
    }

    /// At most a third of a screen away from the end: some wheels scroll at a
    /// touch, which isn't going anywhere.
    pub fn about_at_end(&self) -> bool {
        let adj = self.vadj();
        let left = adj.upper() - adj.page_size() - adj.value();
        self.near_end() || (self.imp().target.borrow().is_none() && left < adj.page_size() / 3.0)
    }

    /// Something to show below the last row.
    pub fn set_foot(&self, foot: &impl IsA<gtk::Widget>) {
        let foot = foot.clone().upcast();
        foot.insert_before(self, gtk::Widget::NONE);
        self.imp().foot.replace(Some(foot));
    }

    /// What's there, or would be, is on screen for the most part.
    pub fn sees_foot(&self) -> bool {
        let adj = self.vadj();
        let left = adj.upper() - adj.page_size() - adj.value();
        let stuck = self.imp().stuck.get();
        self.imp().target.borrow().is_none()
            && (stuck || left < (self.imp().foot_tall.get() / 2.0).max(16.0))
    }

    /// The change just made comes in smoothly, if it's at the end.
    pub fn ease(&self) {
        self.imp().ease.set(true);
        self.queue_allocate();
    }

    /// How many screens there are above this one.
    pub fn pages_above(&self) -> f64 {
        let adj = self.vadj();
        (adj.value() - adj.lower()) / adj.page_size().max(1.0)
    }

    /// How many screens there are below this one.
    pub fn pages_below(&self) -> f64 {
        let adj = self.vadj();
        (adj.upper() - adj.page_size() - adj.value()) / adj.page_size().max(1.0)
    }

    /// The position of the last row that is wholly on screen.
    pub fn last_visible(&self) -> Option<usize> {
        if self.imp().target.borrow().is_some() {
            return None;
        }
        let adj = self.vadj();
        let end = adj.value() + adj.page_size() + 1.0;
        let rows = self.imp().rows.borrow();
        rows.iter()
            .rposition(|r| r.placed.is_some_and(|(top, tall)| top + tall <= end))
    }

    /// The position of the first row less than a screen above this one.
    pub fn first_near(&self) -> usize {
        let adj = self.vadj();
        let start = adj.value() - adj.page_size();
        let rows = self.imp().rows.borrow();
        rows.iter()
            .position(|r| r.placed.is_some_and(|(top, tall)| top + tall > start))
            .unwrap_or(0)
    }

    /// Whether the list ends before the conversation does.
    pub fn set_partial(&self, partial: bool) {
        self.imp().partial.set(partial);
        if partial {
            self.imp().stuck.set(false);
        }
    }

    pub fn scroll_to_end(&self) {
        self.stop();
        self.imp().target.take();
        self.imp().stuck.set(true);
        self.queue_allocate();
    }

    /// Ends a flick that's still gliding, which would go on from where it was.
    fn stop(&self) {
        let around = self.ancestor(gtk::ScrolledWindow::static_type());
        if let Some(around) = around.and_downcast::<gtk::ScrolledWindow>() {
            around.set_kinetic_scrolling(false);
            around.set_kinetic_scrolling(true);
        }
    }

    /// Shows a row, with some room above it.
    pub fn scroll_to(&self, row: &gtk::Box) {
        self.stop();
        let row = row.clone().upcast();
        self.imp().target.replace(Some((row, 0.25)));
        self.queue_allocate();
    }

    /// The user scrolled.
    pub fn connect_scrolled(&self, f: impl Fn() + 'static) {
        self.imp().scrolled.replace(Some(Box::new(f)));
    }

    /// The width is different.
    pub fn connect_resized(&self, f: impl Fn() + 'static) {
        self.imp().resized.replace(Some(Box::new(f)));
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn settle() {
        let until = Instant::now() + Duration::from_millis(120);
        while Instant::now() < until {
            glib::MainContext::default().iteration(false);
        }
    }

    fn row(tall: i32) -> gtk::Box {
        gtk::Box::builder().height_request(tall).build()
    }

    #[test]
    fn two_thirds_of_a_wide_window() {
        assert_eq!(content_width(400), 400);
        assert_eq!(content_width(1000), 860);
        assert_eq!(content_width(2400), 1600);
    }

    /// Needs a display: `xvfb-run cargo test -p spoon`. Skipped without one.
    #[test]
    fn what_is_on_screen_keeps_still() {
        let _turn = crate::util::one_at_a_time();
        if gtk::init().is_err() {
            eprintln!("no display; skipping");
            return;
        }
        crate::panel::test_drawn();
        crate::beside::tests::as_wide_as_there_is_room();
        let history = History::default();
        let scroller = gtk::ScrolledWindow::builder().child(&history).build();
        let window = gtk::Window::builder()
            .default_width(400)
            .default_height(500)
            .child(&scroller)
            .build();
        window.present();
        let mut rows: Vec<gtk::Box> = (0..40).map(|i| row(30 + i % 7 * 10)).collect();
        history.splice(0, 0, &rows);
        settle();
        let adj = scroller.vadjustment();
        let at_end = |adj: &gtk::Adjustment| adj.upper() - adj.page_size() - adj.value();
        assert_eq!(at_end(&adj), 0.0, "starts at the end");

        // At the end, new messages keep it there.
        rows.push(row(90));
        history.splice(40, 0, &rows[40..]);
        settle();
        assert_eq!(at_end(&adj), 0.0);

        // A small step away from the end isn't undone.
        adj.set_value(adj.value() - 5.0);
        settle();
        assert_eq!(at_end(&adj), 5.0);

        adj.set_value(adj.value() - 900.0);
        settle();
        let y = |r: &gtk::Box| {
            r.compute_point(&history, &gtk::graphene::Point::zero())
                .unwrap()
                .y()
        };
        let seen: Vec<gtk::Box> = rows
            .iter()
            .filter(|r| r.is_child_visible() && y(r) >= 0.0)
            .filter(|r| y(r) + r.height() as f32 <= history.height() as f32)
            .cloned()
            .collect();
        assert!(seen.len() > 3);
        let places = |rows: &[gtk::Box]| rows.iter().map(y).collect::<Vec<_>>();
        let (before, value) = (places(&seen), adj.value());

        // Older messages, many times over, while something else changes above.
        for i in 0..10 {
            let older: Vec<gtk::Box> = (0..15).map(|n| row(20 + (n * i) % 60)).collect();
            history.splice(0, 0, &older);
            rows[1].set_height_request(40 + i * 25);
            rows.splice(0..0, older);
            settle();
            assert_eq!(places(&seen), before, "after batch {i}");
            assert_eq!(adj.value(), value, "a fling would go on undisturbed");
        }
        // Newer ones, below.
        let newer = row(70);
        history.splice(rows.len(), 0, std::slice::from_ref(&newer));
        rows.push(newer);
        settle();
        assert_eq!(places(&seen), before);
        // The lowest one goes away: the one above it takes over.
        let last = seen.last().unwrap();
        let index = rows.iter().position(|r| r == last).unwrap();
        history.splice(index, 1, &[]);
        rows.remove(index);
        rows[2].set_height_request(300);
        settle();
        let rest = seen.len() - 1;
        assert_eq!(places(&seen[..rest]), before[..rest]);

        // A row can be asked for before it was ever laid out.
        let (wanted, more) = (row(50), row(2000));
        history.splice(rows.len(), 0, &[wanted.clone(), more.clone()]);
        history.set_partial(true);
        history.scroll_to(&wanted);
        assert!(!history.near_end());
        settle();
        assert_eq!(y(&wanted), history.height() as f32 / 4.0);
        assert_eq!(history.last_visible(), Some(rows.len()));
        // At the end of what's only a part, what comes after isn't followed.
        adj.set_value(1e9);
        settle();
        let place = y(&more);
        history.splice(rows.len() + 2, 0, &[row(100)]);
        settle();
        assert_eq!(y(&more), place);
        assert!(history.pages_below() > 0.0);

        // Something below the last row pushes nothing away further up, and
        // what takes its place at the end starts from there.
        let foot = row(40);
        foot.set_visible(false);
        history.set_foot(&foot);
        settle();
        let place = y(&more);
        foot.set_visible(true);
        settle();
        assert_eq!(y(&more), place);
        history.set_partial(false);
        history.scroll_to_end();
        settle();
        let end = history.height() as f32;
        assert_eq!(y(&foot) + 40.0, end);
        assert!(history.sees_foot());
        let last = row(60);
        let at = history.imp().rows.borrow().len();
        history.splice(at, 0, std::slice::from_ref(&last));
        foot.set_visible(false);
        history.ease();
        let until = Instant::now() + Duration::from_millis(400);
        while Instant::now() < until {
            settle();
        }
        assert_eq!(y(&last) + 60.0, end);
        assert_eq!(history.imp().foot_tall.get(), 0.0);

        // All the way up there is a first row, at the top.
        for _ in 0..3 {
            adj.set_value(f64::NEG_INFINITY.max(-1e9));
            settle();
        }
        assert_eq!(y(&rows[0]), 0.0);
        window.destroy();
    }
}
