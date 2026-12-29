//! Text with small pictures in it, emoji that aren't in any font, and with
//! the people it mentions picked out.

use std::cell::{Cell, RefCell};

use adw::prelude::*;
use adw::subclass::prelude::*;
use adw::{gdk, glib, gtk};
use gtk::{graphene, pango};
use spoon_dbus::AccountProxy;

use crate::text::PLACE;
use crate::util;

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Rich {
        pub(super) label: RefCell<Option<gtk::Label>>,
        /// Where in the text each one is, in bytes.
        pub(super) places: RefCell<Vec<i32>>,
        pub(super) pictures: RefCell<Vec<Option<gdk::Texture>>>,
        pub(super) size: Cell<f32>,
        /// Where in the text people are mentioned, in bytes.
        pub(super) mentions: RefCell<Vec<(usize, usize)>>,
        pub(super) own: Cell<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Rich {
        const NAME: &'static str = "SpoonRich";
        type Type = super::Rich;
        type ParentType = gtk::Widget;

        fn class_init(class: &mut Self::Class) {
            class.set_layout_manager_type::<gtk::BinLayout>();
        }
    }

    impl ObjectImpl for Rich {
        fn dispose(&self) {
            if let Some(label) = self.label.take() {
                label.unparent();
            }
        }
    }

    impl WidgetImpl for Rich {
        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let label = self.label.borrow();
            let Some(label) = &*label else { return };
            let (x, y) = label.layout_offsets();
            let layout = label.layout();
            let start = graphene::Point::new(x as f32, y as f32);
            let Some(start) = label.compute_point(&*self.obj(), &start) else {
                return;
            };
            self.highlight(snapshot, &layout, &start);
            self.parent_snapshot(snapshot);
            let size = self.size.get();
            let pictures = self.pictures.borrow();
            for (place, picture) in self.places.borrow().iter().zip(&*pictures) {
                let Some(picture) = picture else { continue };
                let at = layout.index_to_pos(*place);
                let unit = pango::SCALE as f32;
                // All of it, in the middle of its place.
                let (w, h) = (picture.width() as f32, picture.height() as f32);
                let scale = size / w.max(h).max(1.0);
                let (w, h) = (w * scale, h * scale);
                // The line can be higher than the picture.
                let line = at.height() as f32 / unit;
                let area = graphene::Rect::new(
                    start.x() + at.x() as f32 / unit + (at.width() as f32 / unit - w) / 2.0,
                    start.y() + at.y() as f32 / unit + (line - h) / 2.0,
                    w,
                    h,
                );
                snapshot.append_scaled_texture(picture, gtk::gsk::ScalingFilter::Trilinear, &area);
            }
        }
    }

    impl Rich {
        /// Behind the mentions, on each line they're on: Pango's own
        /// backgrounds have square corners.
        fn highlight(&self, to: &gtk::Snapshot, layout: &pango::Layout, start: &graphene::Point) {
            let mentions = self.mentions.borrow();
            if mentions.is_empty() {
                return;
            }
            let color = highlight_color(self.own.get());
            let unit = pango::SCALE as f32;
            let mut lines = layout.iter();
            loop {
                if let Some(line) = lines.line_readonly() {
                    let first = line.start_index();
                    let last = first + line.length();
                    let (_, all) = lines.line_extents();
                    for (from, end) in mentions.iter() {
                        let (from, end) = (*from as i32, *end as i32);
                        let (from, end) = (from.max(first), end.min(last));
                        if from >= end {
                            continue;
                        }
                        for part in line.x_ranges(from, end).chunks_exact(2) {
                            let area = graphene::Rect::new(
                                start.x() + part[0] as f32 / unit - PAD,
                                start.y() + all.y() as f32 / unit,
                                (part[1] - part[0]) as f32 / unit + 2.0 * PAD,
                                all.height() as f32 / unit,
                            );
                            to.push_rounded_clip(&gtk::gsk::RoundedRect::from_rect(area, ROUND));
                            to.append_color(&color, &area);
                            to.pop();
                        }
                    }
                }
                if !lines.next_line() {
                    break;
                }
            }
        }
    }
}

/// A long word that has to be broken is broken as it is: a hyphen would look
/// like a part of an address or of code.
pub fn no_hyphens() -> pango::AttrInt {
    pango::AttrInt::new_insert_hyphens(false)
}

/// How far a highlight goes past the name, and how round it is.
const PAD: f32 = 2.0;
const ROUND: f32 = 4.0;

/// The accent color, as strong as it takes to stand out on the message.
fn highlight_color(own: bool) -> gdk::RGBA {
    let style = adw::StyleManager::default();
    #[cfg(feature = "gnome-51")]
    let accent = style.accent_color_rgba();
    #[cfg(not(feature = "gnome-51"))]
    let accent = gdk::RGBA::new(0.21, 0.52, 0.89, 1.0);
    accent.with_alpha(match (style.is_dark(), own) {
        (true, _) => 0.6,
        (false, true) => 0.4,
        (false, false) => 0.3,
    })
}

glib::wrapper! {
    /// A label, the pictures over it, and the highlights under it.
    pub struct Rich(ObjectSubclass<imp::Rich>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Rich {
    /// Has `mentions` stand out, in a message of the user's own or not.
    pub fn highlight(&self, mentions: Vec<(usize, usize)>, own: bool) {
        self.imp().mentions.replace(mentions);
        self.imp().own.set(own);
        self.queue_draw();
    }

    /// `emoji`: the URI and name of the picture for each [`PLACE`] in the
    /// label, `size` pixels high.
    pub fn new(
        label: &gtk::Label,
        emoji: &[(String, String)],
        size: i32,
        account: &AccountProxy<'static>,
    ) -> Self {
        let rich: Self = glib::Object::new();
        let this = rich.imp();
        let text = label.text();
        let places: Vec<i32> = text
            .match_indices(PLACE)
            .filter_map(|(i, _)| i32::try_from(i).ok())
            .collect();
        // Room for them, and a little beside.
        let unit = pango::SCALE;
        let room = pango::Rectangle::new(0, -size * unit * 4 / 5, (size + 2) * unit, size * unit);
        let all = pango::AttrList::new();
        for place in &places {
            let mut shape = pango::AttrShape::new(&room, &room);
            shape.set_start_index(*place as u32);
            shape.set_end_index((*place as usize + PLACE.len_utf8()) as u32);
            all.insert(shape);
        }
        if !places.is_empty() {
            all.insert(no_hyphens());
            label.set_attributes(Some(&all));
        }
        label.set_parent(&rich);
        this.pictures.replace(vec![None; places.len()]);
        this.places.replace(places);
        this.size.set(size as f32);
        this.label.replace(Some(label.clone()));
        // What a screen reader says, and what a mouse finds out.
        let names: Vec<_> = emoji.iter().map(|(_, name)| name.as_str()).collect();
        if !names.is_empty() {
            rich.update_property(&[gtk::accessible::Property::Description(&names.join(" "))]);
        }
        for (i, (uri, _)) in emoji.iter().enumerate() {
            let weak = rich.downgrade();
            util::load_picture(account, uri, move |picture| {
                if let Some(rich) = weak.upgrade() {
                    if let Some(place) = rich.imp().pictures.borrow_mut().get_mut(i) {
                        *place = picture;
                    }
                    rich.queue_draw();
                }
            });
        }
        rich
    }
}
