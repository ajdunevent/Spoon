//! Lays out something large, like a message, with small things beside it.
//!
//! A horizontal [`gtk::Box`] would do, but it is slow around text that wraps:
//! it searches for the best way to share its width, trying the text at many
//! widths, and with one box in another each of those tries as many. Here the
//! small things get the width they like and the large one what remains.

use std::cell::{Cell, RefCell};

use adw::prelude::*;
use adw::subclass::prelude::*;
use adw::{glib, gtk};

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Beside {
        pub(super) main: RefCell<glib::WeakRef<gtk::Widget>>,
        pub(super) spacing: Cell<i32>,
        /// All of it to the end rather than to the start.
        pub(super) at_end: Cell<bool>,
        /// The large one takes all the room there is, needed or not.
        pub(super) fill: Cell<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Beside {
        const NAME: &'static str = "SpoonBeside";
        type Type = super::Beside;
        type ParentType = gtk::LayoutManager;
    }

    impl ObjectImpl for Beside {}

    impl Beside {
        /// How wide each one is, in order, with this much room in all.
        fn share(&self, widget: &gtk::Widget, room: i32) -> Vec<(gtk::Widget, i32)> {
            let main = self.main.borrow().upgrade();
            let mut all: Vec<_> = children(widget)
                .map(|child| {
                    let (min, natural, ..) = child.measure(gtk::Orientation::Horizontal, -1);
                    (child, min, natural)
                })
                .collect();
            let gaps = self.spacing.get() * (all.len() as i32 - 1).max(0);
            let small: i32 = all
                .iter()
                .filter(|(child, ..)| Some(child) != main.as_ref())
                .map(|(.., natural)| natural)
                .sum();
            let left = room - gaps - small;
            for (child, min, width) in &mut all {
                if Some(&*child) == main.as_ref() {
                    *width = match self.fill.get() {
                        true => left,
                        false => left.min(*width),
                    }
                    .max(*min);
                }
            }
            all.into_iter().map(|(child, _, w)| (child, w)).collect()
        }
    }

    impl LayoutManagerImpl for Beside {
        fn request_mode(&self, _: &gtk::Widget) -> gtk::SizeRequestMode {
            gtk::SizeRequestMode::HeightForWidth
        }

        fn measure(
            &self,
            widget: &gtk::Widget,
            orientation: gtk::Orientation,
            for_size: i32,
        ) -> (i32, i32, i32, i32) {
            if orientation == gtk::Orientation::Horizontal {
                let main = self.main.borrow().upgrade();
                let (mut min, mut natural) = (0, 0);
                for (i, child) in children(widget).enumerate() {
                    let (least, likes, ..) = child.measure(orientation, -1);
                    let gap = if i > 0 { self.spacing.get() } else { 0 };
                    natural += likes + gap;
                    // The small ones don't give way.
                    min += gap
                        + if Some(&child) == main.as_ref() {
                            least
                        } else {
                            likes
                        };
                }
                return (min, natural, -1, -1);
            }
            let room = match for_size {
                -1 => self.measure(widget, gtk::Orientation::Horizontal, -1).1,
                room => room,
            };
            let tall = self
                .share(widget, room)
                .into_iter()
                .map(|(child, width)| child.measure(orientation, width))
                .fold((0, 0), |tall, (min, natural, ..)| {
                    (tall.0.max(min), tall.1.max(natural))
                });
            (tall.0, tall.1, -1, -1)
        }

        fn allocate(&self, widget: &gtk::Widget, width: i32, height: i32, _: i32) {
            let all = self.share(widget, width);
            let gaps = self.spacing.get() * (all.len() as i32 - 1).max(0);
            let used = all.iter().map(|(_, w)| w).sum::<i32>() + gaps;
            let mut x = match self.at_end.get() {
                true => width - used,
                false => 0,
            };
            let mirrored = widget.direction() == gtk::TextDirection::Rtl;
            for (child, wide) in all {
                let at = if mirrored { width - x - wide } else { x };
                child.size_allocate(&gtk::Allocation::new(at, 0, wide, height), -1);
                x += wide + self.spacing.get();
            }
        }
    }

    fn children(widget: &gtk::Widget) -> impl Iterator<Item = gtk::Widget> {
        std::iter::successors(widget.first_child(), WidgetExt::next_sibling)
            .filter(WidgetExt::should_layout)
    }
}

glib::wrapper! {
    pub struct Beside(ObjectSubclass<imp::Beside>)
        @extends gtk::LayoutManager;
}

/// A box in which `main` gets what the others leave it, up to what it needs,
/// or all of it with `fill`. It and the others are added like to any box.
pub fn beside(
    main: &impl IsA<gtk::Widget>,
    spacing: i32,
    align: gtk::Align,
    fill: bool,
) -> gtk::Box {
    let layout: Beside = glib::Object::new();
    layout.imp().main.borrow().set(Some(main.upcast_ref()));
    layout.imp().spacing.set(spacing);
    layout.imp().at_end.set(align == gtk::Align::End);
    layout.imp().fill.set(fill);
    let all = gtk::Box::builder().build();
    all.set_layout_manager(Some(layout));
    all.append(main);
    all
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Called by the other test with a window: GTK wants them all in one thread.
    pub fn as_wide_as_there_is_room() {
        let small = || {
            gtk::Box::builder()
                .width_request(30)
                .height_request(10)
                .build()
        };
        let text = gtk::Label::builder()
            .label("words ".repeat(60))
            .wrap(true)
            .build();
        let all = beside(&text, 4, gtk::Align::End, false);
        all.prepend(&small());
        all.append(&small());
        let window = gtk::Window::builder().child(&all).build();
        window.set_default_size(300, 400);
        window.present();
        let context = glib::MainContext::default();
        while all.width() == 0 || context.pending() {
            context.iteration(true);
        }
        assert_eq!(text.width(), all.width() - 68);
        let one_line = gtk::Label::new(Some("words")).measure(gtk::Orientation::Vertical, -1);
        assert!(all.measure(gtk::Orientation::Vertical, all.width()).1 > one_line.1 * 4);
        // Less of it stays together, at the end.
        text.set_label("word");
        while text.width() > 100 {
            context.iteration(true);
        }
        let last = all.last_child().unwrap();
        let x = last.compute_bounds(&all).unwrap().x();
        assert_eq!(x as i32, all.width() - 30);
        window.destroy();
    }
}
