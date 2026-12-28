//! Files that go with the next message: shown above what's being written.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use adw::prelude::*;
use adw::{gdk, gio, glib, gtk};
use spoon_dbus::{DaemonProxy, Dict, RoomsProxy};

use crate::capture::{self, About};
use crate::client::{explain, run};
use crate::i18n::gettext;
use crate::player;
use crate::util;
use crate::viewer;
use crate::window::Window;

/// How high a picture is, alone and beside others.
const HIGH: i32 = 128;
const LOW: i32 = 96;
/// How wide anything else is.
const WIDE: i32 = 260;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Picture,
    Video,
    Sound,
    Other,
}

impl Kind {
    fn of(path: &Path) -> Self {
        let (mime, _) = gio::content_type_guess(Some(path), None::<&[u8]>);
        let mime = gio::content_type_get_mime_type(&mime).unwrap_or_default();
        match mime.split('/').next() {
            Some("image") => Self::Picture,
            Some("video") => Self::Video,
            Some("audio") => Self::Sound,
            _ => Self::Other,
        }
    }
}

/// Whether the daemon has a copy, for when Spoon starts again.
#[derive(Clone, PartialEq)]
enum Copy {
    Soon,
    Kept(String),
    TooLarge,
    /// It's no longer wanted.
    Gone,
}

pub struct Attached {
    path: PathBuf,
    kind: Kind,
    voice: bool,
    /// Its folder is only for it, and goes with it.
    made: bool,
    copy: RefCell<Copy>,
    /// For videos and sound, once it's known.
    about: RefCell<Option<Rc<About>>>,
    picture: RefCell<Option<gdk::Texture>>,
    /// A photo that would get smaller.
    compressible: Cell<bool>,
    /// While a sound can be heard.
    stream: RefCell<Option<gtk::MediaFile>>,
}

impl Attached {
    fn name(&self) -> String {
        let name = self.path.file_name().unwrap_or_default();
        name.to_string_lossy().into_owned()
    }

    /// What it's like, found out now if it isn't known yet.
    async fn look(&self) -> Rc<About> {
        if let Some(known) = self.about.borrow().clone() {
            return known;
        }
        let mut about = match self.kind {
            Kind::Video => capture::look(self.path.clone(), true).await,
            Kind::Sound => capture::look(self.path.clone(), false).await,
            _ => About::default(),
        };
        if self.voice {
            about.voice = true;
            about.waveform = capture::listen(self.path.clone()).await;
        }
        let about = Rc::new(about);
        self.about.replace(Some(about.clone()));
        about
    }

    fn silence(&self) {
        if let Some(stream) = self.stream.take() {
            stream.pause();
            stream.clear();
        }
    }

    /// Removes what was only made for it.
    fn discard(&self) {
        self.silence();
        if let Some(about) = self.about.take() {
            about.discard();
        }
        if self.made
            && let Some(dir) = self.path.parent()
        {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// A folder for one file, which the daemon can see too.
pub fn new_folder() -> std::io::Result<PathBuf> {
    thread_local!(static COUNT: Cell<u32> = const { Cell::new(0) });
    let n = COUNT.replace(COUNT.get() + 1);
    let dir = folder().join(format!("{}-{n}", glib::monotonic_time()));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn folder() -> PathBuf {
    glib::user_cache_dir().join("spoon")
}

/// Removes what was left behind when Spoon last ended.
pub fn clean_up() {
    let _ = std::fs::remove_dir_all(folder());
}

/// The files for one room. They're here for as long as the window is, also
/// while another room is open.
pub struct Files {
    rooms: RoomsProxy<'static>,
    room: String,
    window: Weak<Window>,
    all: RefCell<Vec<Rc<Attached>>>,
    /// The daemon was asked for those from before.
    asked: Cell<bool>,
    changed: RefCell<Option<Box<dyn Fn()>>>,
}

impl Files {
    pub fn new(window: &Rc<Window>, rooms: &RoomsProxy<'static>, room: &str) -> Rc<Self> {
        Rc::new(Self {
            rooms: rooms.clone(),
            room: room.to_owned(),
            window: Rc::downgrade(window),
            all: RefCell::default(),
            asked: Cell::new(false),
            changed: RefCell::default(),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.all.borrow().is_empty()
    }

    /// Whom to tell.
    pub fn connect_changed(&self, changed: impl Fn() + 'static) {
        self.changed.replace(Some(Box::new(changed)));
    }

    fn changed(&self) {
        if let Some(changed) = &*self.changed.borrow() {
            changed();
        }
    }

    /// `made`: only for sending, so it's removed afterwards, with its folder.
    pub fn add(self: &Rc<Self>, path: PathBuf, made: bool) {
        let kind = Kind::of(&path);
        let voice = made && kind == Kind::Sound;
        self.push(path, made, voice, Copy::Soon);
    }

    fn push(self: &Rc<Self>, path: PathBuf, made: bool, voice: bool, copy: Copy) {
        let file = Rc::new(Attached {
            kind: Kind::of(&path),
            path,
            voice,
            made,
            copy: RefCell::new(copy.clone()),
            about: RefCell::default(),
            picture: RefCell::default(),
            compressible: Cell::default(),
            stream: RefCell::default(),
        });
        self.all.borrow_mut().push(file.clone());
        self.changed();
        if copy == Copy::Soon {
            self.keep(&file);
        }
        if file.kind == Kind::Picture {
            self.look_at_size(&file);
        }
        let this = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let shown = match file.kind {
                Kind::Picture => Some(file.path.clone()),
                Kind::Video => file.look().await.poster.as_ref().map(|p| p.path.clone()),
                Kind::Sound => {
                    file.look().await;
                    None
                }
                Kind::Other => return,
            };
            if let Some(path) = shown {
                let read = gio::spawn_blocking(move || util::decode(&std::fs::read(path).ok()?));
                file.picture.replace(read.await.ok().flatten());
            }
            if let Some(this) = this.upgrade() {
                this.changed();
            }
        });
    }

    /// Finds out whether it could be smaller.
    fn look_at_size(self: &Rc<Self>, file: &Rc<Attached>) {
        let (weak, file, rooms) = (Rc::downgrade(self), file.clone(), self.rooms.clone());
        glib::spawn_future_local(async move {
            let path = file.path.to_string_lossy().into_owned();
            let can = run(async move { rooms.can_compress(&path).await }).await;
            if can.is_ok_and(|can| can) {
                file.compressible.set(true);
                if let Some(this) = weak.upgrade() {
                    this.changed();
                }
            }
        });
    }

    /// Has the daemon make a copy.
    fn keep(self: &Rc<Self>, file: &Rc<Attached>) {
        let (this, file) = (self.clone(), file.clone());
        glib::spawn_future_local(async move {
            let (rooms, room) = (this.rooms.clone(), this.room.clone());
            let (path, voice) = (file.path.to_string_lossy().into_owned(), file.voice);
            let kept = run(async move { rooms.attach_file(&room, &path, voice).await }).await;
            let gone = *file.copy.borrow() == Copy::Gone;
            match kept {
                Ok(id) if gone => this.forget(id),
                Ok(id) if id.is_empty() => {
                    file.copy.replace(Copy::TooLarge);
                    this.changed();
                }
                Ok(id) => {
                    file.copy.replace(Copy::Kept(id));
                }
                Err(e) => {
                    // It can't be sent, either.
                    if let Some(window) = this.window.upgrade().filter(|_| !gone) {
                        window.toast(&explain(&e));
                    }
                    this.remove(&file);
                }
            }
        });
    }

    fn forget(&self, id: String) {
        if !id.is_empty() {
            let (rooms, room) = (self.rooms.clone(), self.room.clone());
            crate::client::finally(async move {
                let _ = rooms.forget_attached(&room, &id).await;
            });
        }
    }

    fn remove(&self, file: &Rc<Attached>) {
        self.all.borrow_mut().retain(|f| !Rc::ptr_eq(f, file));
        if let Copy::Kept(id) = file.copy.replace(Copy::Gone) {
            self.forget(id);
        }
        file.discard();
        self.changed();
    }

    /// Gets those from before Spoon was started.
    pub fn restore(self: &Rc<Self>) {
        if self.asked.replace(true) {
            return;
        }
        let this = self.clone();
        glib::spawn_future_local(async move {
            let (rooms, room) = (this.rooms.clone(), this.room.clone());
            let Ok(all) = run(async move { rooms.list_attached(&room).await }).await else {
                return;
            };
            for (id, name, voice) in all {
                let mine = |f: &Rc<Attached>| *f.copy.borrow() == Copy::Kept(id.clone());
                if this.all.borrow().iter().any(mine) {
                    continue;
                }
                let Ok(dir) = new_folder() else { return };
                let path = dir.join(&name);
                let (rooms, room, id2) = (this.rooms.clone(), this.room.clone(), id.clone());
                let to = path.to_string_lossy().into_owned();
                let done = run(async move { rooms.restore_attached(&room, &id2, &to).await });
                match done.await {
                    Ok(()) => this.push(path, true, voice, Copy::Kept(id)),
                    Err(e) => {
                        glib::g_warning!("spoon", "can't restore a file: {}", explain(&e));
                        let _ = std::fs::remove_dir_all(dir);
                    }
                }
            }
        });
    }

    /// Takes them all, to send them.
    pub fn take(&self) -> Vec<Rc<Attached>> {
        let all = self.all.take();
        all.iter().for_each(|f| f.silence());
        self.changed();
        all
    }

    /// Those that couldn't be sent.
    pub fn put_back(&self, files: &[Rc<Attached>]) {
        self.all.borrow_mut().splice(0..0, files.iter().cloned());
        self.changed();
    }

    /// Where a file is, and what it's like.
    pub async fn ready(&self, file: &Rc<Attached>, compress: bool) -> (String, Dict) {
        let mut about = file.look().await.to_dict();
        if compress && file.compressible.get() {
            about.insert("compress".to_owned(), true.into());
        }
        // The original may have gone meanwhile.
        if !file.path.exists()
            && let Copy::Kept(id) = file.copy.borrow().clone()
            && let Ok(dir) = new_folder()
        {
            let path = dir.join(file.name()).to_string_lossy().into_owned();
            let (rooms, room, to) = (self.rooms.clone(), self.room.clone(), path.clone());
            let done = run(async move { rooms.restore_attached(&room, &id, &to).await });
            if done.await.is_ok() {
                return (path, about);
            }
        }
        (file.path.to_string_lossy().into_owned(), about)
    }

    /// Once it's on its way.
    pub fn sent(&self, file: &Rc<Attached>) {
        self.remove(file);
    }

    /// The window closes. Copies stay with the daemon.
    pub fn close(&self) {
        for file in self.all.borrow().iter() {
            if matches!(*file.copy.borrow(), Copy::Kept(_)) {
                file.discard();
            }
        }
    }
}

/// Shows the files, in the message box.
pub struct Strip {
    pub widget: gtk::ScrolledWindow,
    row: gtk::Box,
    /// How they'll be sent: goes above the box.
    pub note: gtk::Label,
    /// Goes below it.
    pub compress: gtk::CheckButton,
}

impl Strip {
    pub fn new() -> Self {
        let row = gtk::Box::builder().spacing(8).build();
        let widget = gtk::ScrolledWindow::builder()
            .vscrollbar_policy(gtk::PolicyType::Never)
            .hscrollbar_policy(gtk::PolicyType::External)
            .child(&row)
            .margin_top(4)
            .margin_bottom(4)
            .margin_start(4)
            .margin_end(4)
            .visible(false)
            .build();
        let note = gtk::Label::builder()
            .wrap(true)
            .xalign(0.0)
            .margin_top(8)
            .margin_start(12)
            .margin_end(12)
            .visible(false)
            .css_classes(["caption", "dim-label"])
            .build();
        let compress = gtk::CheckButton::builder()
            .label(gettext("Compress photos"))
            .halign(gtk::Align::Start)
            .margin_start(8)
            .margin_bottom(6)
            .visible(false)
            .build();
        Self {
            widget,
            row,
            note,
            compress,
        }
    }

    /// Whether to make photos smaller. The choice is kept.
    pub fn follow(&self, window: &Rc<Window>) {
        self.compress.set_active(window.compress.get());
        let window = Rc::downgrade(window);
        self.compress.connect_toggled(move |check| {
            let on = check.is_active();
            if let Some(window) = window.upgrade() {
                window.compress.set(on);
            }
            crate::client::finally(async move {
                if let Ok(bus) = crate::client::bus().await
                    && let Ok(daemon) = DaemonProxy::new(&bus).await
                {
                    let _ = daemon.set_compress_photos(on).await;
                }
            });
        });
    }

    /// `text`: something is written, too.
    pub fn show_note(&self, files: &Files, text: bool) {
        // Not while something else is being written.
        if !self.widget.get_visible() {
            self.note.set_visible(false);
            return;
        }
        let all = files.all.borrow();
        let mut lines = Vec::new();
        if all.len() > 1 {
            lines.push(match text {
                true => gettext("Files will be sent individually, with your text on the first."),
                false => gettext("Files will be sent individually."),
            });
        }
        if all.iter().any(|f| *f.copy.borrow() == Copy::TooLarge) {
            lines.push(gettext("Too big to keep if you close Spoon."));
        }
        self.note.set_label(&lines.join("\n"));
        self.note.set_visible(!lines.is_empty());
    }

    /// `hidden`: something else is being written, for now.
    pub fn show(&self, files: &Rc<Files>, text: bool, hidden: bool) {
        while let Some(child) = self.row.first_child() {
            self.row.remove(&child);
        }
        let all = files.all.borrow().clone();
        for file in &all {
            self.row.append(&tile(files, file, all.len() == 1));
        }
        let large = all.iter().any(|f| f.compressible.get());
        self.compress.set_visible(large && !hidden);
        self.widget.set_visible(!all.is_empty() && !hidden);
        self.show_note(files, text);
    }
}

fn tile(files: &Rc<Files>, file: &Rc<Attached>, alone: bool) -> gtk::Widget {
    let remove = gtk::Button::builder()
        .icon_name("window-close-symbolic")
        .tooltip_text(gettext("Remove"))
        .css_classes(["circular"])
        .build();
    let (weak, f) = (Rc::downgrade(files), file.clone());
    remove.connect_clicked(move |_| {
        if let Some(files) = weak.upgrade() {
            files.remove(&f);
        }
    });
    if let Some(texture) = &*file.picture.borrow() {
        let high = if alone { HIGH } else { LOW };
        let (w, h) = (f64::from(texture.width()), f64::from(texture.height()));
        // As it is, but not very narrow or wide.
        let wide = match alone {
            true => (f64::from(high) * w / h.max(1.0)).clamp(72.0, 260.0) as i32,
            false => LOW,
        };
        let picture = gtk::Picture::builder()
            .paintable(texture)
            .content_fit(gtk::ContentFit::Cover)
            .alternative_text(file.name())
            .can_shrink(true)
            .build();
        // Or it would take as much as the picture has.
        let clamp = adw::Clamp::builder()
            .maximum_size(wide)
            .tightening_threshold(wide)
            .child(&picture)
            .build();
        // To look at it closely, or to play it.
        let look = gtk::Button::builder()
            .child(&clamp)
            .css_classes(["flat", "picture"])
            .build();
        let (weak, f) = (files.window.clone(), file.clone());
        look.connect_clicked(move |_| {
            let Some(window) = weak.upgrade() else { return };
            match f.kind {
                Kind::Video => player::show_file(&window, &f.name(), &f.path),
                _ => viewer::show_file(&window, &f.name(), &f.path),
            }
        });
        let frame = gtk::Overlay::builder()
            .child(&look)
            .width_request(wide)
            .height_request(high)
            .halign(gtk::Align::Start)
            .overflow(gtk::Overflow::Hidden)
            .tooltip_text(file.name())
            .css_classes(["attached-picture"])
            .build();
        if file.kind == Kind::Video {
            let play = gtk::Image::builder()
                .icon_name("media-playback-start-symbolic")
                .halign(gtk::Align::Center)
                .valign(gtk::Align::Center)
                .can_target(false)
                .css_classes(["play"])
                .build();
            frame.add_overlay(&play);
        }
        remove.add_css_class("osd");
        remove.add_css_class("attached-remove");
        remove.set_halign(gtk::Align::End);
        remove.set_valign(gtk::Align::Start);
        frame.add_overlay(&remove);
        return frame.upcast();
    }
    let line = gtk::Box::builder()
        .spacing(8)
        .width_request(WIDE)
        .valign(gtk::Align::Center)
        .css_classes(["attached-file"])
        .build();
    let label = |text: &str, classes: &[&str]| {
        gtk::Label::builder()
            .label(text)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .css_classes(classes.to_vec())
            .build()
    };
    let middle = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .valign(gtk::Align::Center)
        .hexpand(true)
        .build();
    let about = file.about.borrow().clone();
    if file.kind == Kind::Sound {
        line.append(&play_sound(file));
        let length = about.as_ref().map_or(0, |a| a.duration);
        let length = util::length(i64::try_from(length).unwrap_or(0));
        match about.as_ref().filter(|a| !a.waveform.is_empty()) {
            Some(about) => middle.append(&player::waveform(about.waveform.clone())),
            None => middle.append(&label(&file.name(), &[])),
        }
        middle.append(&label(&length, &["caption", "dim-label", "numeric"]));
    } else {
        line.append(&gtk::Image::from_icon_name(match file.kind {
            Kind::Picture => "image-x-generic-symbolic",
            Kind::Video => "video-x-generic-symbolic",
            _ => "text-x-generic-symbolic",
        }));
        middle.append(&label(&file.name(), &[]));
        let size = std::fs::metadata(&file.path).map_or(0, |m| m.len());
        let size = util::size(i64::try_from(size).unwrap_or(0));
        middle.append(&label(&size, &["caption", "dim-label"]));
    }
    line.append(&middle);
    remove.add_css_class("flat");
    remove.set_valign(gtk::Align::Center);
    line.append(&remove);
    line.upcast()
}

fn play_sound(file: &Rc<Attached>) -> gtk::Button {
    let button = gtk::Button::builder()
        .icon_name("media-playback-start-symbolic")
        .tooltip_text(gettext("Play"))
        .valign(gtk::Align::Center)
        .css_classes(["circular", "suggested-action"])
        .build();
    let follow = |stream: &gtk::MediaFile, button: &gtk::Button| {
        let button = button.downgrade();
        let show = move |stream: &gtk::MediaFile| {
            if let Some(button) = button.upgrade() {
                let (icon, tip) = match stream.is_playing() {
                    true => ("media-playback-pause-symbolic", gettext("Pause")),
                    false => ("media-playback-start-symbolic", gettext("Play")),
                };
                button.set_icon_name(icon);
                button.set_tooltip_text(Some(&tip));
            }
        };
        show(stream);
        stream.connect_playing_notify(show);
    };
    if let Some(stream) = &*file.stream.borrow() {
        follow(stream, &button);
    }
    let file = file.clone();
    button.connect_clicked(move |button| {
        let known = file.stream.borrow().clone();
        let stream = known.unwrap_or_else(|| {
            let stream = gtk::MediaFile::for_filename(&file.path);
            follow(&stream, button);
            file.stream.replace(Some(stream.clone()));
            stream
        });
        stream.set_playing(!stream.is_playing());
    });
    button
}
