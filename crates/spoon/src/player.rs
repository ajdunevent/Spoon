//! Playing sound and video from memory: nothing is written to the disk.

use std::cell::RefCell;
use std::os::fd::{AsRawFd, OwnedFd};
use std::rc::Rc;

use adw::gtk;
use adw::prelude::*;

use crate::i18n::gettext;
use crate::window::Window;

/// Something to play, from a file that is only in memory.
pub struct Playable {
    pub stream: gtk::MediaFile,
    /// Kept open: it's gone when closed.
    _file: OwnedFd,
}

impl Playable {
    pub fn new(file: zbus::zvariant::OwnedFd) -> Self {
        let file: OwnedFd = file.into();
        // GTK can only play what has a name.
        let name = format!("/proc/self/fd/{}", file.as_raw_fd());
        Self {
            stream: gtk::MediaFile::for_filename(name),
            _file: file,
        }
    }
}

/// A window over this one with a video in it, which stops when it closes.
/// Returns how to start it.
pub fn show_video(
    window: &Rc<Window>,
    name: &str,
    save: impl Fn() + 'static,
) -> impl FnOnce(Playable) + 'static {
    let video = gtk::Video::builder().autoplay(true).vexpand(true).build();
    let header = adw::HeaderBar::new();
    let button = gtk::Button::builder()
        .icon_name("floppy-symbolic")
        .tooltip_text(gettext("Save As…"))
        .build();
    button.connect_clicked(move |_| save());
    header.pack_start(&button);
    let view = adw::ToolbarView::new();
    view.add_top_bar(&header);
    view.set_content(Some(&video));
    let dialog = adw::Dialog::builder()
        .title(name)
        .content_width(1000)
        .content_height(800)
        .child(&view)
        .css_classes(["viewer"])
        .build();
    let playing: Rc<RefCell<Option<Playable>>> = Rc::default();
    let (v, p) = (video.downgrade(), playing.clone());
    dialog.connect_closed(move |_| {
        if let Some(video) = v.upgrade() {
            video.set_media_stream(gtk::MediaStream::NONE);
        }
        if let Some(playable) = p.take() {
            playable.stream.pause();
            playable.stream.clear();
        }
    });
    dialog.present(Some(&window.window));
    move |playable| {
        // Not if it was closed meanwhile.
        if video.is_mapped() {
            video.set_media_stream(Some(&playable.stream));
            playing.replace(Some(playable));
        }
    }
}

/// The same for a file that isn't sent yet.
pub fn show_file(window: &Rc<Window>, name: &str, path: &std::path::Path) {
    let video = gtk::Video::builder().autoplay(true).vexpand(true).build();
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(&video));
    let dialog = adw::Dialog::builder()
        .title(name)
        .content_width(1000)
        .content_height(800)
        .child(&view)
        .css_classes(["viewer"])
        .build();
    let stream = gtk::MediaFile::for_filename(path);
    video.set_media_stream(Some(&stream));
    dialog.connect_closed(move |_| {
        video.set_media_stream(gtk::MediaStream::NONE);
        stream.pause();
        stream.clear();
    });
    dialog.present(Some(&window.window));
}

/// How loud a voice message is along the way.
pub fn waveform(values: Vec<f64>) -> gtk::DrawingArea {
    let area = gtk::DrawingArea::builder()
        .content_width(140)
        .content_height(24)
        .hexpand(true)
        .accessible_role(gtk::AccessibleRole::Img)
        .tooltip_text(gettext("Voice Message"))
        .build();
    area.set_draw_func(move |area, cairo, width, height| {
        let color = area.color();
        cairo.set_source_rgba(
            color.red().into(),
            color.green().into(),
            color.blue().into(),
            0.7,
        );
        let (width, height) = (f64::from(width), f64::from(height));
        // As many as there is room for, each two wide.
        let count = values.len().min((width / 4.0) as usize).max(1);
        let step = width / count as f64;
        cairo.set_line_width(2.0);
        cairo.set_line_cap(gtk::cairo::LineCap::Round);
        for i in 0..count {
            let part = &values[i * values.len() / count..(i + 1) * values.len() / count];
            let loud = part.iter().copied().fold(0.0, f64::max).clamp(0.0, 1.0);
            let half = (loud * (height / 2.0 - 1.0)).max(0.5);
            let x = (i as f64 + 0.5) * step;
            cairo.move_to(x, height / 2.0 - half);
            cairo.line_to(x, height / 2.0 + half);
        }
        let _ = cairo.stroke();
    });
    area
}
