//! The call the user is in: who is there, how they look, and hanging up.
//!
//! Sound and pictures run here (spoon-call); the daemon only says in the room
//! that the user is there, and passes the keys. The call goes on while its
//! page is closed, with a bar under the headerbar to come back by, but
//! not without the window.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use adw::subclass::prelude::*;
use adw::{glib, gtk};
use futures_util::StreamExt;
use gstreamer_app as gst_app;
use spoon_call::{Event, Media, View, gst};
use spoon_dbus::{CallKey, CallPerson, CallProxy, CallServer, Dict};

use crate::capture::{self, CallCamera, Cameras, Frame, Microphone, Microphones, Pick, Upright};
use crate::client::{self, run};
use crate::i18n::{fill, gettext};
use crate::share::{self, Shared};
use crate::util::{flag, load_avatar, room_picture, text};
use crate::window::{Account, Window};

/// How long it rings elsewhere.
const RINGING: Duration = Duration::from_secs(90);
/// How long the last word on a call stays.
const GOODBYE: Duration = Duration::from_secs(2);
/// Between the pictures, and around them.
const GAP: i32 = 6;

mod imp {
    use super::*;

    /// Shares the room out evenly, in as many columns as suit its shape. Beside
    /// those that get the most room, the others only get a strip.
    #[derive(Default)]
    pub struct Even {
        size: Cell<(i32, i32)>,
        /// How much there is for all.
        pub(super) room: Cell<(i32, i32)>,
        /// How many of them, at first, get the most room.
        pub(super) large: Cell<usize>,
        /// The user's own picture needs a place in the strip.
        pub(super) own: Cell<bool>,
        /// Told when they have become larger or smaller.
        pub(super) resized: RefCell<Option<Rc<dyn Fn()>>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Even {
        const NAME: &'static str = "SpoonEven";
        type Type = super::Even;
        type ParentType = gtk::LayoutManager;
    }

    impl ObjectImpl for Even {}

    impl LayoutManagerImpl for Even {
        fn measure(&self, _: &gtk::Widget, _: gtk::Orientation, _: i32) -> (i32, i32, i32, i32) {
            (100, 300, -1, -1)
        }

        fn allocate(&self, widget: &gtk::Widget, width: i32, height: i32, _: i32) {
            let all: Vec<_> =
                std::iter::successors(widget.first_child(), WidgetExt::next_sibling).collect();
            self.room.set((width, height));
            let large = self.large.get().min(all.len());
            let own = self.own.get();
            let places = super::places(large, all.len() - large, own, width, height);
            for (child, (x, y, wide, tall)) in all.iter().zip(&places) {
                // What was large a moment ago may not have shrunk yet.
                let least = |o| child.measure(o, -1).0;
                let w = (*wide).max(least(gtk::Orientation::Horizontal));
                let h = (*tall).max(least(gtk::Orientation::Vertical));
                child.size_allocate(&gtk::Allocation::new(*x, *y, w, h), -1);
            }
            // The last is a person, or the user.
            let Some(&(.., wide, tall)) = places.last() else {
                return;
            };
            if self.size.replace((wide, tall)) != (wide, tall)
                && let Some(resized) = self.resized.borrow().clone()
            {
                // Before the next frame, however many there are.
                let now = glib::Priority::HIGH;
                glib::idle_add_local_full(now, move || {
                    resized();
                    glib::ControlFlow::Break
                });
            }
        }
    }
}

glib::wrapper! {
    pub struct Even(ObjectSubclass<imp::Even>)
        @extends gtk::LayoutManager;
}

type Place = (i32, i32, i32, i32);

/// Where they go: left, top, width and height of each. With `own`, there's one
/// more in the strip, for the user's own picture, in the last corner.
fn places(large: usize, people: usize, own: bool, width: i32, height: i32) -> Vec<Place> {
    let count = |n: usize| i32::try_from(n).unwrap_or(i32::MAX);
    if large == 0 {
        return even(count(people), width, height);
    }
    let strip = count(people + usize::from(own));
    if strip == 0 {
        return even(count(large), width, height);
    }
    // Below when upright, otherwise at the side. There, all is the other way
    // around: "along" is down.
    let upright = height >= width;
    let (along, across) = if upright {
        (width, height)
    } else {
        (height, width)
    };
    // Four to three, three quarters as large in the direction of the strip or
    // the other way.
    let deep = (across / 6).clamp(72, 160);
    let long = if upright { deep * 4 / 3 } else { deep * 3 / 4 };
    let in_row = ((along + GAP) / (long + GAP)).max(1);
    // Many get smaller, rather than more than two rows.
    let rows = ((strip + in_row - 1) / in_row).min(2);
    let in_row = in_row.max((strip + rows - 1) / rows);
    let long = long.min((along - (in_row - 1) * GAP) / in_row).max(1);
    let taken = rows * (deep + GAP);
    let turn = |(x, y, w, h): Place| if upright { (x, y, w, h) } else { (y, x, h, w) };
    let main = (across - taken).max(1);
    let mut all = match upright {
        true => even(count(large), width, main),
        false => even(count(large), main, height),
    };
    for i in 0..strip {
        let (row, place) = (i / in_row, i % in_row);
        let here = in_row.min(strip - row * in_row);
        let free = along - here * long - (here - 1) * GAP;
        let start = if own { free } else { free / 2 };
        all.push(turn((
            start + place * (long + GAP),
            main + GAP + row * (deep + GAP),
            long,
            deep,
        )));
    }
    all
}

/// All as large, in as many columns as suit.
fn even(count: i32, width: i32, height: i32) -> Vec<Place> {
    let columns = columns(count, width, height);
    let (wide, tall) = share(count.max(1), columns, width, height);
    let place = |i| {
        let (row, column) = (i / columns, i % columns);
        // The last row may not be full.
        let here = columns.min(count - row * columns);
        let start = (width - here * wide - (here - 1) * GAP) / 2;
        (
            start + column * (wide + GAP),
            row * (tall + GAP),
            wide,
            tall,
        )
    };
    (0..count).map(place).collect()
}

/// How large each of them is, in this many columns.
fn share(count: i32, columns: i32, width: i32, height: i32) -> (i32, i32) {
    let rows = (count + columns - 1) / columns;
    let part = |room: i32, n: i32| ((room - (n - 1) * GAP) / n).max(1);
    (part(width, columns), part(height, rows))
}

/// The number of columns that leaves each of them the most room for a face.
fn columns(count: i32, width: i32, height: i32) -> i32 {
    let room = |columns: i32| {
        let (w, h) = share(count, columns, width, height);
        w.min(h)
    };
    // The first of several that are as good.
    (1..=count).rev().max_by_key(|c| room(*c)).unwrap_or(1)
}

fn avatar_size(width: i32, height: i32) -> i32 {
    (width.min(height) / 2).clamp(24, 128)
}

/// One of the others, or their screen.
struct Tile {
    widget: gtk::Overlay,
    avatar: adw::Avatar,
    /// Holds the picture, when there is one.
    screen: adw::Bin,
    muted: gtk::Image,
    name: gtk::Label,
}

impl Tile {
    fn new() -> Self {
        let avatar = adw::Avatar::builder()
            .size(64)
            .show_initials(true)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build();
        let screen = adw::Bin::new();
        let muted = gtk::Image::builder()
            .icon_name("microphone-disabled-symbolic")
            .tooltip_text(gettext("Muted"))
            .pixel_size(14)
            .build();
        let name = gtk::Label::builder()
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        let line = gtk::Box::builder()
            .spacing(6)
            .halign(gtk::Align::Start)
            .valign(gtk::Align::End)
            .css_classes(["call-name"])
            .build();
        line.append(&muted);
        line.append(&name);
        let widget = gtk::Overlay::builder()
            .child(&avatar)
            .overflow(gtk::Overflow::Hidden)
            .css_classes(["call-tile"])
            .build();
        widget.add_overlay(&screen);
        widget.add_overlay(&line);
        Self {
            widget,
            avatar,
            screen,
            muted,
            name,
        }
    }
}

pub struct Call {
    window: Weak<Window>,
    account: Rc<Account>,
    /// The room, as the window names it.
    pub key: String,
    id: String,
    name: String,
    /// With one other person, who is being called.
    direct: bool,
    /// The user started it.
    calling: bool,
    began: Instant,

    dialog: adw::Dialog,
    /// Its page shows, rather than the bar.
    open: Cell<bool>,
    title: adw::WindowTitle,
    stack: gtk::Stack,
    status: gtk::Label,
    grid: gtk::Box,
    tiles: RefCell<HashMap<String, Tile>>,
    /// The one the user has tapped, to see it large.
    focused: RefCell<Option<String>>,
    /// What the camera sees, in a corner, in a box of its size.
    own: gtk::Picture,
    corner: gtk::Overlay,
    mute: gtk::ToggleButton,
    /// Beside it: which microphone, when there are several.
    microphone: gtk::MenuButton,
    which_microphone: gtk::gio::SimpleAction,
    /// Turns the camera on and off.
    lens: gtk::Button,
    /// Beside it: which camera, when there are several.
    lenses: gtk::MenuButton,
    which_camera: gtk::gio::SimpleAction,
    share: gtk::Button,
    /// Tells that the screen is shared.
    sharing: gtk::Revealer,

    proxy: RefCell<Option<CallProxy<'static>>>,
    media: RefCell<Option<Arc<spoon_call::Call>>>,
    camera: RefCell<Option<CallCamera>>,
    /// Those there are, once one was on.
    cameras: RefCell<Option<Cameras>>,
    upright: Upright,
    screen: RefCell<Option<Shared>>,
    microphones: RefCell<Option<Microphones>>,
    /// Another than what the system is set to: its source.
    chosen: RefCell<Option<String>>,
    even: Even,
    /// Who is in it, as the room says.
    people: RefCell<Vec<CallPerson>>,
    /// Who can be heard, as the servers say.
    heard: RefCell<Vec<spoon_call::Person>>,
    speaking: RefCell<HashSet<String>>,
    pictures: RefCell<HashMap<String, gtk::Picture>>,
    connected: Cell<bool>,
    /// There was someone else.
    answered: Cell<Option<Instant>>,
    /// The last word on it.
    over: RefCell<Option<String>>,
    awake: Cell<u32>,
}

/// What the daemon says about it.
enum Said {
    Servers(Vec<CallServer>),
    People(Vec<CallPerson>),
    Key(CallKey),
    Declined(String),
    Ended,
}

/// Calls the room, or joins the call there is.
pub fn start(window: &Rc<Window>, account: &Rc<Account>, room: &Dict, key: &str, video: bool) {
    let now = window.call.borrow().clone();
    if let Some(call) = now {
        if call.key == key {
            call.show();
        } else {
            window.toast(&gettext("You’re already in a call"));
        }
        return;
    }
    if let Err(e) = spoon_call::check() {
        glib::g_warning!("spoon", "no calls: {e:#}");
        window.toast(&gettext("Calls don’t work on this system"));
        return;
    }
    let call = Call::new(window, account, room, key);
    window.call.replace(Some(call.clone()));
    window.show_call();
    call.show();
    glib::spawn_future_local(async move { call.join(video).await });
}

/// Answers a call that rings, instead of one the user may be in. `unseen`:
/// without the camera, whatever kind of call it is.
pub fn answer(window: &Rc<Window>, account: &Rc<Account>, room: &Dict, key: &str, unseen: bool) {
    let now = window.call.borrow().clone();
    if let Some(call) = now.filter(|c| c.key != key) {
        call.hang_up();
    }
    let video = flag(room, "ringing-video") && !unseen;
    start(window, account, room, key, video);
}

impl Call {
    fn new(window: &Rc<Window>, account: &Rc<Account>, room: &Dict, key: &str) -> Rc<Self> {
        let name = text(room, "name");
        let hide = gtk::Button::builder()
            .icon_name("go-down-symbolic")
            .tooltip_text(gettext("Back to Chats"))
            .build();
        let title = adw::WindowTitle::new(&name, &gettext("Connecting…"));
        let header = adw::HeaderBar::builder()
            .show_start_title_buttons(false)
            .show_end_title_buttons(false)
            .title_widget(&title)
            .build();
        header.pack_start(&hide);

        // Until someone else is there.
        let avatar = adw::Avatar::new(112, Some(&name), true);
        load_avatar(&avatar, &account.proxy, &room_picture(room));
        let status = gtk::Label::builder()
            .wrap(true)
            .justify(gtk::Justification::Center)
            .css_classes(["title-4"])
            .build();
        let alone = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(18)
            .valign(gtk::Align::Center)
            .margin_start(24)
            .margin_end(24)
            .build();
        alone.append(&avatar);
        alone.append(&status);
        let grid = gtk::Box::builder().hexpand(true).vexpand(true).build();
        let even: Even = glib::Object::new();
        grid.set_layout_manager(Some(even.clone()));
        let stack = gtk::Stack::builder().hexpand(true).vexpand(true).build();
        stack.add_named(&alone, Some("alone"));
        stack.add_named(&grid, Some("grid"));
        let own = gtk::Picture::builder()
            .can_shrink(true)
            .alternative_text(gettext("What your camera sees"))
            .build();
        // By itself, it would be as large as the picture is.
        let corner = gtk::Overlay::builder()
            .child(&gtk::Box::builder().build())
            .halign(gtk::Align::End)
            .valign(gtk::Align::End)
            .can_target(false)
            .overflow(gtk::Overflow::Hidden)
            .css_classes(["call-own"])
            .visible(false)
            .build();
        corner.add_overlay(&own);
        let shown = gtk::Overlay::builder()
            .child(&stack)
            .margin_top(GAP / 2)
            .margin_start(GAP)
            .margin_end(GAP)
            .build();
        shown.add_overlay(&corner);

        let mute = gtk::ToggleButton::builder()
            .icon_name("microphone-sensitivity-high-symbolic")
            .tooltip_text(gettext("Mute"))
            .sensitive(false)
            .build();
        let plain = |icon: &str, tip: &str| {
            gtk::Button::builder()
                .icon_name(icon)
                .tooltip_text(tip)
                .css_classes(["call-button"])
                .hexpand(true)
                .build()
        };
        let lens = plain("camera-disabled-symbolic", &gettext("Turn Camera On"));
        lens.set_sensitive(false);
        let arrow = |tip: &str| {
            gtk::MenuButton::builder()
                .icon_name("pan-up-symbolic")
                .tooltip_text(tip)
                .direction(gtk::ArrowType::Up)
                .css_classes(["call-arrow"])
                .visible(false)
                .build()
        };
        let (microphone, lenses) = (
            arrow(&gettext("Choose Microphone")),
            arrow(&gettext("Choose Camera")),
        );
        // A button and its arrow, as one.
        let both = |button: &gtk::Widget, arrow: &gtk::MenuButton| {
            let both = gtk::Box::builder()
                .hexpand(true)
                .overflow(gtk::Overflow::Hidden)
                .css_classes(["call-both"])
                .build();
            button.add_css_class("call-button");
            button.set_hexpand(true);
            both.append(button);
            both.append(arrow);
            both
        };
        // It says "…-shared", but it's what sharing looks like everywhere.
        let share = plain("screen-shared-symbolic", &gettext("Share Screen"));
        share.set_visible(false);
        let hang_up = plain("call-stop-symbolic", &gettext("Hang Up"));
        hang_up.add_css_class("destructive-action");
        let buttons = gtk::Box::builder()
            .spacing(8)
            .margin_top(4)
            .margin_bottom(18)
            .margin_start(12)
            .margin_end(12)
            .build();
        buttons.append(&both(mute.upcast_ref(), &microphone));
        buttons.append(&both(lens.upcast_ref(), &lenses));
        buttons.append(&share);
        buttons.append(&hang_up);
        let buttons = adw::Clamp::builder()
            .maximum_size(440)
            .tightening_threshold(440)
            .child(&buttons)
            .build();

        let stop_sharing = gtk::Button::builder()
            .label(gettext("_Stop"))
            .use_underline(true)
            .valign(gtk::Align::Center)
            .build();
        let line = gtk::Box::builder()
            .spacing(12)
            .css_classes(["call-sharing"])
            .build();
        line.append(
            &gtk::Label::builder()
                .label(gettext("You’re sharing your screen"))
                .hexpand(true)
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .css_classes(["heading"])
                .build(),
        );
        line.append(&stop_sharing);
        let sharing = gtk::Revealer::builder().child(&line).build();
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        content.append(&sharing);
        content.append(&shown);
        let view = adw::ToolbarView::builder().content(&content).build();
        view.add_top_bar(&header);
        view.add_bottom_bar(&buttons);
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&view));
        let dialog = adw::Dialog::builder()
            .title(&name)
            .content_width(800)
            .content_height(2000)
            .css_classes(["call-view"])
            .child(&toasts)
            .build();

        let which = |name: &str| {
            let kind = Some(glib::VariantTy::INT32);
            gtk::gio::SimpleAction::new_stateful(name, kind, &(-1).to_variant())
        };
        let this = Rc::new(Self {
            window: Rc::downgrade(window),
            account: account.clone(),
            key: key.to_owned(),
            id: text(room, "id"),
            name,
            direct: flag(room, "direct"),
            calling: !room.contains_key("call"),
            began: Instant::now(),
            dialog,
            open: Cell::new(false),
            title,
            stack,
            status,
            grid,
            tiles: RefCell::default(),
            focused: RefCell::default(),
            own,
            corner,
            mute,
            microphone,
            which_microphone: which("microphone"),
            lens,
            lenses,
            which_camera: which("camera"),
            share,
            sharing,
            proxy: RefCell::default(),
            media: RefCell::default(),
            camera: RefCell::default(),
            cameras: RefCell::default(),
            upright: Upright::default(),
            screen: RefCell::default(),
            microphones: RefCell::default(),
            chosen: RefCell::default(),
            even: even.clone(),
            people: RefCell::default(),
            heard: RefCell::default(),
            speaking: RefCell::default(),
            pictures: RefCell::default(),
            connected: Cell::new(false),
            answered: Cell::new(None),
            over: RefCell::default(),
            awake: Cell::new(0),
        });
        let weak = Rc::downgrade(&this);
        let resized = move || {
            if let Some(this) = weak.upgrade() {
                this.resize();
            }
        };
        even.imp().resized.replace(Some(Rc::new(resized)));
        let weak = Rc::downgrade(&this);
        hide.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.dialog.close();
            }
        });
        let weak = Rc::downgrade(&this);
        this.dialog.connect_closed(move |_| {
            if let Some(this) = weak.upgrade() {
                this.open.set(false);
                this.say();
            }
        });
        let weak = Rc::downgrade(&this);
        hang_up.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.hang_up();
            }
        });
        let weak = Rc::downgrade(&this);
        this.mute.connect_toggled(move |button| {
            let (icon, tip) = if button.is_active() {
                ("microphone-disabled-symbolic", gettext("Unmute"))
            } else {
                ("microphone-sensitivity-high-symbolic", gettext("Mute"))
            };
            button.set_icon_name(icon);
            button.set_tooltip_text(Some(&tip));
            let media = weak.upgrade().and_then(|t| t.media.borrow().clone());
            if let Some(media) = media {
                media.set_muted(button.is_active());
            }
        });
        let weak = Rc::downgrade(&this);
        this.lens.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                let on = this.camera.borrow().is_some();
                match on {
                    true => this.stop_camera(),
                    false => this.start_camera(None),
                }
            }
        });
        let weak = Rc::downgrade(&this);
        this.which_camera.connect_activate(move |action, which| {
            let which = which.and_then(|w| w.get::<i32>()).unwrap_or(-1);
            if let Some(this) = weak.upgrade()
                && action.state().and_then(|s| s.get::<i32>()) != Some(which)
                && let Ok(which) = usize::try_from(which)
            {
                this.start_camera(Some(which));
            }
        });
        let weak = Rc::downgrade(&this);
        this.which_microphone
            .connect_activate(move |action, which| {
                let which = which.and_then(|w| w.get::<i32>()).unwrap_or(-1);
                if let Some(this) = weak.upgrade()
                    && action.state().and_then(|s| s.get::<i32>()) != Some(which)
                {
                    let which = usize::try_from(which).ok();
                    let source = which.and_then(|w| this.microphones().get(w).cloned());
                    this.listen_to(source);
                }
            });
        let actions = gtk::gio::SimpleActionGroup::new();
        actions.add_action(&this.which_camera);
        actions.add_action(&this.which_microphone);
        this.dialog.insert_action_group("call", Some(&actions));
        let weak = Rc::downgrade(&this);
        this.share.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                let on = this.screen.borrow().is_some();
                match on {
                    true => this.stop_sharing(),
                    false => this.start_sharing(),
                }
            }
        });
        let weak = Rc::downgrade(&this);
        stop_sharing.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.stop_sharing();
            }
        });
        let weak = Rc::downgrade(&this);
        glib::timeout_add_seconds_local(1, move || {
            let Some(this) = weak.upgrade().filter(|t| t.over.borrow().is_none()) else {
                return glib::ControlFlow::Break;
            };
            let waited = this.began.elapsed() > RINGING;
            if this.rings() && waited && this.answered.get().is_none() {
                this.finish(&gettext("No answer"));
            }
            if let Some(media) = &*this.media.borrow() {
                glib::g_debug!("spoon", "heard: {:.0} dB", media.loudness());
            }
            this.say();
            glib::ControlFlow::Continue
        });
        this.say();
        this
    }

    /// Someone in particular is being waited for.
    fn rings(&self) -> bool {
        self.direct && self.calling
    }

    pub fn show(&self) {
        if let Some(window) = self.window.upgrade()
            && !self.open.replace(true)
        {
            self.dialog.present(Some(&window.window));
            window.show_call();
        }
    }

    async fn join(self: &Rc<Self>, video: bool) {
        let no_microphone = capture::has_microphone().await == Some(false);
        let Ok(bus) = client::bus().await else { return };
        let (rooms, id) = (self.account.rooms.clone(), self.id.clone());
        let joined = run(async move {
            let path = rooms.join_call(&id, video).await?;
            CallProxy::builder(&bus)
                .path(path)?
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await
        });
        let proxy = match joined.await {
            Ok(proxy) => proxy,
            Err(e) => return self.finish(&client::explain(&e)),
        };
        self.proxy.replace(Some(proxy.clone()));
        if self.over.borrow().is_some() {
            // Hung up meanwhile.
            return self.leave();
        }

        // Listening first, then asking: nothing falls in between.
        let p = proxy.clone();
        let said = client::forward(move || async move {
            let servers = p.receive_servers_changed().await.ok()?;
            let people = p.receive_people_changed().await.ok()?;
            let keys = p.receive_new_key().await.ok()?;
            let declined = p.receive_declined().await.ok()?;
            let ended = p.receive_ended().await.ok()?;
            let known = (
                p.get_servers().await.ok()?,
                p.get_people().await.ok()?,
                p.get_keys().await.ok()?,
            );
            let first = known.2.into_iter().map(Said::Key);
            let first = first.chain([Said::People(known.1), Said::Servers(known.0)]);
            let first: Vec<_> = first.collect();
            let later = futures_util::stream::select_all([
                servers
                    .filter_map(
                        |s| async move { Some(Said::Servers(s.args().ok()?.servers().clone())) },
                    )
                    .boxed(),
                people
                    .filter_map(
                        |s| async move { Some(Said::People(s.args().ok()?.people().clone())) },
                    )
                    .boxed(),
                keys.filter_map(|s| async move {
                    let a = s.args().ok()?;
                    let key = (a.identity().to_string(), *a.index(), a.key().clone());
                    Some(Said::Key(key))
                })
                .boxed(),
                declined
                    .filter_map(|s| async move {
                        Some(Said::Declined(s.args().ok()?.who().to_string()))
                    })
                    .boxed(),
                ended.map(|_| Said::Ended).boxed(),
            ]);
            Some(futures_util::stream::iter(first).chain(later))
        });

        let encrypted = {
            let p = proxy.clone();
            let keys = run(async move { p.get_keys().await }).await;
            match keys {
                Ok(keys) => !keys.is_empty(),
                Err(e) => return self.finish(&client::explain(&e)),
            }
        };
        let (tx, events) = async_channel::unbounded::<Event>();
        let media = Media {
            microphone: match no_microphone {
                true => "audiotestsrc is-live=true wave=silence".into(),
                false => capture::audio_source(),
            },
            screen: match gst::ElementFactory::find("gtk4paintablesink") {
                Some(_) => "gtk4paintablesink name=video".into(),
                None => {
                    "video/x-raw,format=RGBA ! appsink name=video max-buffers=1 drop=true".into()
                }
            },
            ..Media::default()
        };
        // The microphone can take its time.
        let made = gtk::gio::spawn_blocking(move || {
            let runtime = client::runtime().handle().clone();
            spoon_call::Call::new(media, encrypted, no_microphone, runtime, move |event| {
                let _ = tx.send_blocking(event);
            })
        });
        let media = match made.await {
            Ok(Ok(media)) => media,
            failed => {
                if let Ok(Err(e)) = failed {
                    glib::g_warning!("spoon", "can't call: {e:#}");
                }
                return self.finish(&gettext("The microphone or the speaker can’t be used"));
            }
        };
        if self.over.borrow().is_some() {
            media.hang_up();
            return;
        }
        self.media.replace(Some(media.clone()));
        if no_microphone {
            self.mute.set_active(true);
            self.toast(&gettext(
                "No microphone was found. The others can’t hear you.",
            ));
        } else {
            self.mute.set_sensitive(true);
            // It may have been muted already.
            media.set_muted(self.mute.is_active());
            self.watch_microphones();
        }

        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(event) = events.recv().await {
                let Some(this) = weak.upgrade() else { break };
                this.happened(event);
            }
        });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let mut servers = HashSet::new();
            while let Ok(said) = said.recv().await {
                let Some(this) = weak.upgrade() else { return };
                this.told(said, &mut servers);
            }
        });

        let camera = capture::has_camera().await;
        self.lens.set_sensitive(camera);
        if !camera {
            self.lens
                .set_tooltip_text(Some(&gettext("No camera was found")));
        }
        if video && camera && self.over.borrow().is_none() {
            self.start_camera(None);
        }
        self.share.set_visible(share::is_possible().await);
    }

    fn toast(&self, text: &str) {
        if let Some(window) = self.window.upgrade() {
            window.toast(text);
        }
    }

    /// Something the daemon said.
    fn told(self: &Rc<Self>, said: Said, servers: &mut HashSet<String>) {
        let Some(media) = self.media.borrow().clone() else {
            return;
        };
        match said {
            Said::Servers(all) => {
                for (name, url, token, own) in &all {
                    if servers.insert(name.clone()) {
                        media.connect(name, url, token, *own);
                    }
                }
                servers.retain(|name| {
                    let stays = all.iter().any(|(n, ..)| n == name);
                    if !stays {
                        media.disconnect(name);
                    }
                    stays
                });
            }
            Said::People(people) => {
                if !people.is_empty() && self.answered.get().is_none() {
                    self.answered.set(Some(Instant::now()));
                }
                let left = people.is_empty();
                self.people.replace(people);
                self.draw();
                if left && self.direct && self.answered.get().is_some() {
                    self.finish(&gettext("Call ended"));
                }
            }
            Said::Key((who, index, key)) => match who.as_str() {
                "" => media.set_own_key(index, &key),
                who => media.set_key(who, index, &key),
            },
            Said::Declined(who) => {
                if self.rings() && self.answered.get().is_none() {
                    self.finish(&gettext("Declined"));
                } else if !self.direct {
                    self.toast(&fill(&gettext("{who} declined"), &[("who", &who)]));
                }
            }
            Said::Ended => self.finish(&gettext("Call ended")),
        }
    }

    /// Something about sound or pictures.
    fn happened(self: &Rc<Self>, event: Event) {
        match event {
            Event::Connected => {
                self.connected.set(true);
                self.say();
            }
            Event::Reconnecting => {
                self.connected.set(false);
                self.say();
            }
            Event::People(people) => {
                self.heard.replace(people);
                self.draw();
            }
            Event::Speaking(who) => {
                self.speaking.replace(who.into_iter().collect());
                self.mark_speaking();
            }
            Event::Picture(name, sink) => {
                let picture = screen(&sink);
                self.pictures.borrow_mut().insert(name, picture);
                self.draw();
            }
            Event::MicrophoneLost => {
                self.chosen.take();
                self.show_microphones();
            }
            Event::Ended(why) => {
                glib::g_warning!("spoon", "the call ended: {why}");
                self.finish(&gettext("The call was interrupted"));
            }
        }
    }

    /// Shows who is there.
    fn draw(self: &Rc<Self>) {
        let people = self.people.borrow();
        let heard = self.heard.borrow();
        let pictures = self.pictures.borrow();
        let mut tiles = self.tiles.borrow_mut();
        let mut there = Vec::new();
        for (user, device, name, avatar, identities) in &*people {
            let as_heard = heard.iter().find(|h| identities.contains(&h.identity));
            let muted = as_heard.is_some_and(|h| h.muted);
            let picture = |of: Option<&String>| of.and_then(|p| pictures.get(p)).cloned();
            let camera = picture(as_heard.and_then(|h| h.camera.as_ref()));
            let shares = picture(as_heard.and_then(|h| h.screen.as_ref()));
            let who = format!("{user} {device}");
            if let Some(shares) = shares {
                let label = fill(&gettext("{who}’s screen"), &[("who", name)]);
                there.push((format!("{who} screen"), label, "", false, Some(shares)));
            }
            there.push((who, name.clone(), avatar.as_str(), muted, camera));
        }
        let count = there.len();
        // Gone, or alone: there's nothing to choose any more.
        let focused = self
            .focused
            .take()
            .filter(|f| count > 1 && there.iter().any(|(key, ..)| key == f));
        self.focused.replace(focused.clone());
        // What was chosen gets the most room, or else the screens. It's first.
        let large = |key: &str| match &focused {
            Some(focused) => key == focused,
            None => key.ends_with(" screen"),
        };
        there.sort_by_key(|(key, ..)| !large(key));
        let first = there.iter().filter(|(key, ..)| large(key)).count();
        self.even.imp().large.set(first);
        let mut before: Option<gtk::Overlay> = None;
        let mut stay = HashSet::new();
        for (key, name, avatar, muted, picture) in there {
            let tile = tiles.entry(key.clone()).or_insert_with(|| {
                let tile = Tile::new();
                let click = gtk::GestureClick::new();
                let (weak, key) = (Rc::downgrade(self), key.clone());
                click.connect_released(move |_, _, _, _| {
                    if let Some(this) = weak.upgrade() {
                        this.focus(&key);
                    }
                });
                tile.widget.add_controller(click);
                load_avatar(&tile.avatar, &self.account.proxy, avatar);
                self.grid.append(&tile.widget);
                tile
            });
            tile.avatar.set_text(Some(&name));
            tile.name.set_label(&name);
            tile.muted.set_visible(muted);
            if let Some(picture) = &picture {
                // Alone, large or a screen, all of it is worth seeing.
                let whole = count == 1 || large(&key) || key.ends_with(" screen");
                picture.set_content_fit(match whole {
                    true => gtk::ContentFit::Contain,
                    false => gtk::ContentFit::Cover,
                });
            }
            tile.avatar.set_visible(picture.is_none());
            if tile.screen.child().as_ref() != picture.as_ref().map(|p| p.upcast_ref()) {
                if let Some(picture) = &picture {
                    // Still in the one that's about to go, perhaps.
                    if let Some(bin) = picture.parent().and_downcast::<adw::Bin>() {
                        bin.set_child(gtk::Widget::NONE);
                    }
                }
                tile.screen.set_child(picture.as_ref());
            }
            self.grid.reorder_child_after(&tile.widget, before.as_ref());
            before = Some(tile.widget.clone());
            stay.insert(key);
        }
        tiles.retain(|key, tile| {
            let stays = stay.contains(key);
            if !stays {
                tile.screen.set_child(gtk::Widget::NONE);
                self.grid.remove(&tile.widget);
            }
            stays
        });
        drop(tiles);
        let page = if count == 0 { "alone" } else { "grid" };
        self.stack.set_visible_child_name(page);
        drop((people, heard, pictures));
        self.resize();
        self.mark_speaking();
        self.stay_awake();
        self.say();
    }

    /// Gives one of them the most room, or takes it back.
    fn focus(self: &Rc<Self>, key: &str) {
        let before = self.focused.take();
        self.focused
            .replace((before.as_deref() != Some(key)).then(|| key.to_owned()));
        self.draw();
        self.even.layout_changed();
    }

    /// Fits the avatars, and the user's own picture, to the room there is.
    fn resize(&self) {
        // Without waiting for them to be drawn there.
        let even = self.even.imp();
        let (width, height) = even.room.get();
        let large = even.large.get();
        let others = self.tiles.borrow().len().saturating_sub(large);
        let places = places(large, others, even.own.get(), width, height);
        let (width, height) = match places.last() {
            Some((.., w, h)) if width > 0 => (*w, *h),
            _ => (0, 0),
        };
        if width > 0 {
            let first = places.first().map(|(.., w, h)| avatar_size(*w, *h));
            let focused = self.focused.borrow();
            for (key, tile) in &*self.tiles.borrow() {
                tile.avatar.set_size(match first {
                    Some(size) if focused.as_ref() == Some(key) => size,
                    _ => avatar_size(width, height),
                });
            }
        }
        // Its place in the strip, or a size of its own over the others.
        let strip = large > 0;
        match strip {
            true => self.corner.add_css_class("in-strip"),
            false => self.corner.remove_css_class("in-strip"),
        }
        self.own.set_content_fit(match strip {
            true => gtk::ContentFit::Cover,
            false => gtk::ContentFit::Contain,
        });
        if strip {
            self.corner.set_size_request(width, height);
        }
    }

    fn mark_speaking(&self) {
        let speaking = self.speaking.borrow();
        let tiles = self.tiles.borrow();
        for (user, device, .., identities) in &*self.people.borrow() {
            if let Some(tile) = tiles.get(&format!("{user} {device}")) {
                match identities.iter().any(|i| speaking.contains(i)) {
                    true => tile.widget.add_css_class("speaking"),
                    false => tile.widget.remove_css_class("speaking"),
                }
            }
        }
    }

    /// How it stands, in a few words.
    pub fn standing(&self) -> String {
        if let Some(over) = &*self.over.borrow() {
            return over.clone();
        }
        match self.answered.get() {
            _ if !self.connected.get() && self.answered.get().is_some() => gettext("Connecting…"),
            Some(since) => capture::elapsed_text(since),
            None if self.proxy.borrow().is_none() => gettext("Connecting…"),
            None if self.rings() => gettext("Calling…"),
            None => gettext("Waiting for others"),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    fn say(&self) {
        let standing = self.standing();
        self.title.set_subtitle(&standing);
        self.status
            .set_label(&match self.people.borrow().is_empty() {
                // Everyone else has left.
                true if self.answered.get().is_some() && self.over.borrow().is_none() => {
                    gettext("Nobody else is here")
                }
                _ => standing,
            });
        if let Some(window) = self.window.upgrade() {
            window.show_call();
        }
    }

    /// The phone may turn its screen off when there's nothing to see, but
    /// must not go to sleep.
    fn stay_awake(&self) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let Some(app) = window.window.application() else {
            return;
        };
        let tiles = self.tiles.borrow();
        let seen = self.camera.borrow().is_some()
            || self.screen.borrow().is_some()
            || tiles.values().any(|t| t.screen.child().is_some());
        let mut kept = gtk::ApplicationInhibitFlags::SUSPEND;
        if seen {
            kept |= gtk::ApplicationInhibitFlags::IDLE;
        }
        let cookie = match self.over.borrow().is_some() {
            true => 0,
            false => app.inhibit(Some(&window.window), kept, Some(&gettext("In a call"))),
        };
        let before = self.awake.replace(cookie);
        if before != 0 {
            app.uninhibit(before);
        }
    }

    /// Turns the camera on: the one that was on before, or this one. Changing
    /// it, the others keep the last picture until there's a new one.
    fn start_camera(self: &Rc<Self>, which: Option<usize>) {
        self.lens.set_sensitive(false);
        self.lenses.set_sensitive(false);
        let this = self.clone();
        glib::spawn_future_local(async move {
            let before = this.camera.take();
            if let Some(before) = before {
                capture::stop(before).await;
            }
            let known = this.cameras.borrow().clone();
            let pick = match (known, which) {
                (Some(cameras), Some(which)) => Pick::This(cameras, which),
                (Some(cameras), None) => Pick::Same(cameras),
                (None, _) => Pick::Any,
            };
            let started = capture::call_camera(pick, &this.upright).await;
            if this.over.borrow().is_some() {
                return;
            }
            let (camera, cameras, frames) = match started {
                Ok(started) => started,
                Err(e) => {
                    this.stop_camera();
                    return this.toast(&e);
                }
            };
            let Some(media) = this.media.borrow().clone() else {
                return;
            };
            if let Err(e) = media.show(View::Camera, camera.pipeline()) {
                glib::g_warning!("spoon", "can't send the camera's picture: {e:#}");
                return this.stop_camera();
            }
            this.camera.replace(Some(camera));
            this.cameras.replace(Some(cameras));
            this.show_camera();
            let weak = Rc::downgrade(&this);
            drop(this);
            while let Ok(frame) = frames.recv().await {
                // One can still be on its way when the camera is off.
                let on = weak.upgrade().filter(|t| t.camera.borrow().is_some());
                let Some(this) = on else { break };
                this.show_own(frame);
            }
        });
    }

    /// The user's own picture, small, in the shape it has.
    fn show_own(&self, frame: Frame) {
        let texture = frame.texture();
        let (width, height) = (texture.width().max(1), texture.height().max(1));
        self.own.set_paintable(Some(&texture));
        // Otherwise it has its place among the others.
        if self.even.imp().large.get() == 0 {
            let longest = 128;
            let (w, h) = if width > height {
                (longest, longest * height / width)
            } else {
                (longest * width / height, longest)
            };
            self.corner.set_size_request(w, h);
        }
        if !self.corner.is_visible() {
            self.corner.set_visible(true);
            self.even.imp().own.set(true);
            self.even.layout_changed();
            self.resize();
        }
    }

    fn hide_own(&self) {
        self.corner.set_visible(false);
        self.even.imp().own.set(false);
        self.even.layout_changed();
    }

    fn stop_camera(&self) {
        if let Some(media) = &*self.media.borrow() {
            media.hide(View::Camera);
        }
        self.camera.take();
        self.hide_own();
        self.show_camera();
    }

    fn show_camera(&self) {
        let on = self.camera.borrow().is_some();
        let (icon, tip) = match on {
            true => ("camera-video-symbolic", gettext("Turn Camera Off")),
            false => ("camera-disabled-symbolic", gettext("Turn Camera On")),
        };
        self.lens.set_icon_name(icon);
        self.lens.set_tooltip_text(Some(&tip));
        self.lens.set_sensitive(true);
        self.lenses.set_sensitive(true);
        if let Some(cameras) = &*self.cameras.borrow() {
            let (names, now) = cameras.names();
            choose(&self.lenses, &self.which_camera, &names, on.then_some(now));
        }
        self.stay_awake();
    }

    fn microphones(&self) -> Vec<Microphone> {
        let known = self.microphones.borrow();
        known.as_ref().map(Microphones::all).unwrap_or_default()
    }

    /// They can come and go in the middle of a call.
    fn watch_microphones(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let (tx, changed) = async_channel::bounded(1);
            let known = Microphones::new(move || {
                let _ = tx.try_send(());
            });
            let known = known.await;
            if let Some(this) = weak.upgrade().filter(|t| t.over.borrow().is_none()) {
                this.microphones.replace(Some(known));
                this.show_microphones();
            }
            while changed.recv().await.is_ok() {
                // Several often change together.
                glib::timeout_future(Duration::from_millis(200)).await;
                let Some(this) = weak.upgrade().filter(|t| t.over.borrow().is_none()) else {
                    break;
                };
                this.show_microphones();
            }
        });
    }

    fn show_microphones(self: &Rc<Self>) {
        let all = self.microphones();
        let chosen = self.chosen.borrow().clone();
        let now = match &chosen {
            Some(chosen) => all.iter().position(|m| m.source == *chosen),
            None => all.iter().position(|m| m.usual),
        };
        let names: Vec<_> = all.iter().map(|m| m.name.clone()).collect();
        choose(&self.microphone, &self.which_microphone, &names, now);
        // It has been unplugged.
        if chosen.is_some() && now.is_none() {
            self.listen_to(None);
        }
    }

    /// To this one until the call is over, or to what the system is set to.
    fn listen_to(self: &Rc<Self>, which: Option<Microphone>) {
        let Some(media) = self.media.borrow().clone() else {
            return;
        };
        let source = which.map(|m| m.source);
        self.chosen.replace(source.clone());
        self.microphone.set_sensitive(false);
        let this = self.clone();
        glib::spawn_future_local(async move {
            let source = source.unwrap_or_else(capture::audio_source);
            let changed = gtk::gio::spawn_blocking(move || media.set_microphone(&source));
            if let Ok(Err(e)) = changed.await {
                glib::g_warning!("spoon", "can't change the microphone: {e:#}");
                this.chosen.take();
                this.toast(&gettext("Couldn’t use that microphone"));
            }
            if this.over.borrow().is_none() {
                this.microphone.set_sensitive(true);
                this.show_microphones();
            }
        });
    }

    /// Lets the user choose something to share, beside the camera.
    fn start_sharing(self: &Rc<Self>) {
        self.share.set_sensitive(false);
        let this = self.clone();
        glib::spawn_future_local(async move {
            let started = share::start().await;
            if this.over.borrow().is_some() {
                return;
            }
            this.share.set_sensitive(true);
            let (shared, ended) = match started {
                Ok(started) => started,
                Err(share::Failed::Cancelled) => return,
                Err(share::Failed::Broken(e)) => {
                    glib::g_warning!("spoon", "can't share the screen: {e}");
                    return this.toast(&gettext("Couldn’t share the screen"));
                }
            };
            let Some(media) = this.media.borrow().clone() else {
                return;
            };
            if let Err(e) = media.show(View::Screen, shared.pipeline()) {
                glib::g_warning!("spoon", "can't send the screen: {e:#}");
                return this.toast(&gettext("Couldn’t share the screen"));
            }
            this.screen.replace(Some(shared));
            this.show_sharing();
            let weak = Rc::downgrade(&this);
            drop(this);
            // Stopped here, it's been told already.
            if ended.await.is_ok()
                && let Some(this) = weak.upgrade()
            {
                this.stop_sharing();
            }
        });
    }

    fn stop_sharing(&self) {
        if let Some(media) = &*self.media.borrow() {
            media.hide(View::Screen);
        }
        self.screen.take();
        self.show_sharing();
    }

    fn show_sharing(&self) {
        let on = self.screen.borrow().is_some();
        self.sharing.set_reveal_child(on);
        self.share.set_tooltip_text(Some(&match on {
            true => gettext("Stop Sharing"),
            false => gettext("Share Screen"),
        }));
        match on {
            true => self.share.add_css_class("lit"),
            false => self.share.remove_css_class("lit"),
        }
        self.stay_awake();
        self.say();
    }

    /// Tells the daemon, even if the window closes now.
    fn leave(&self) {
        if let Some(proxy) = self.proxy.take() {
            client::finally(async move {
                let _ = proxy.leave().await;
            });
        }
    }

    fn stop(&self, why: &str) {
        self.over.replace(Some(why.to_owned()));
        if let Some(media) = self.media.take() {
            media.hang_up();
        }
        self.stop_camera();
        self.stop_sharing();
        self.leave();
        self.stay_awake();
        self.microphones.take();
        let buttons: [&gtk::Widget; 5] = [
            self.mute.upcast_ref(),
            self.microphone.upcast_ref(),
            self.lens.upcast_ref(),
            self.lenses.upcast_ref(),
            self.share.upcast_ref(),
        ];
        for button in buttons {
            button.set_sensitive(false);
        }
    }

    /// Hangs up, and is gone.
    pub fn hang_up(self: &Rc<Self>) {
        if self.over.borrow().is_none() {
            self.stop(&gettext("Call ended"));
        }
        self.dismiss();
    }

    /// It's over, and the user should know why.
    fn finish(self: &Rc<Self>, why: &str) {
        if self.over.borrow().is_some() {
            return;
        }
        self.stop(why);
        self.people.take();
        self.draw();
        let this = self.clone();
        // Longer words take longer to read.
        let time = GOODBYE + Duration::from_millis(40 * why.chars().count() as u64);
        glib::timeout_add_local_once(time, move || this.dismiss());
    }

    fn dismiss(self: &Rc<Self>) {
        self.dialog.force_close();
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let ours = window
            .call
            .borrow()
            .as_ref()
            .is_some_and(|c| Rc::ptr_eq(c, self));
        if ours {
            window.call.take();
            window.show_call();
        }
    }
}

/// Shows what comes out of a sink of [`Media::screen`]'s.
fn screen(sink: &gst::Element) -> gtk::Picture {
    use gst::prelude::*;
    let picture = gtk::Picture::builder().can_shrink(true).build();
    if let Some(sink) = sink.downcast_ref::<gst_app::AppSink>() {
        let (tx, frames) = async_channel::bounded(1);
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    if let Some(frame) = Frame::of(&sample) {
                        // Dropped if the last one isn't drawn yet.
                        let _ = tx.try_send(frame);
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        let weak = picture.downgrade();
        glib::spawn_future_local(async move {
            while let Ok(frame) = frames.recv().await {
                let Some(picture) = weak.upgrade() else { break };
                picture.set_paintable(Some(&frame.texture()));
            }
        });
    } else {
        let paintable = sink.property::<gtk::gdk::Paintable>("paintable");
        picture.set_paintable(Some(&paintable));
    }
    picture
}

/// What an arrow offers, and which one it is now. Alone, there's nothing to
/// choose.
fn choose(
    arrow: &gtk::MenuButton,
    action: &gtk::gio::SimpleAction,
    names: &[String],
    now: Option<usize>,
) {
    let menu = gtk::gio::Menu::new();
    for (i, name) in (0i32..).zip(names) {
        let item = gtk::gio::MenuItem::new(Some(name), None);
        let action = format!("call.{}", action.name());
        item.set_action_and_target_value(Some(&action), Some(&i.to_variant()));
        menu.append_item(&item);
    }
    let now = now.and_then(|n| i32::try_from(n).ok()).unwrap_or(-1);
    action.set_state(&now.to_variant());
    arrow.set_menu_model(Some(&menu));
    arrow.set_visible(names.len() > 1);
}

/// What stands for a call, with a camera or without.
pub fn icon(video: bool) -> &'static str {
    match video {
        true => "camera-video-symbolic",
        false => "call-start-symbolic",
    }
}

/// Under the headerbar: the call that's going on while its page is closed, and
/// one that rings.
pub struct Bars {
    pub widget: gtk::Box,
    now: gtk::Revealer,
    words: gtk::Label,
    ringing: gtk::Revealer,
    avatar: adw::Avatar,
    who: gtk::Label,
    kind: gtk::Label,
    /// Next to that, and on the button.
    kind_icon: gtk::Image,
    answer: gtk::Button,
    /// To a video call: asks whether with the camera.
    answer_how: gtk::MenuButton,
    /// The room that rings.
    pub rings: RefCell<String>,
}

impl Bars {
    pub fn new() -> Self {
        let widget = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        let button = |icon: &str, tip: String, class: &str, action: &str| {
            gtk::Button::builder()
                .icon_name(icon)
                .tooltip_text(tip)
                .valign(gtk::Align::Center)
                .css_classes(["circular", class])
                .action_name(action)
                .build()
        };
        let words = gtk::Label::builder()
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["numeric"])
            .build();
        let inside = gtk::Box::builder()
            .spacing(8)
            .halign(gtk::Align::Center)
            .build();
        inside.append(&gtk::Image::from_icon_name("call-start-symbolic"));
        inside.append(&words);
        let back = gtk::Button::builder()
            .child(&inside)
            .tooltip_text(gettext("Back to the Call"))
            .hexpand(true)
            .css_classes(["flat"])
            .action_name("win.show-call")
            .build();
        let line = gtk::Box::builder()
            .spacing(6)
            .css_classes(["call-bar"])
            .build();
        line.append(&back);
        line.append(&button(
            "call-stop-symbolic",
            gettext("Hang Up"),
            "destructive-action",
            "win.hang-up",
        ));
        let now = gtk::Revealer::builder().child(&line).build();

        let avatar = adw::Avatar::new(40, None, true);
        let label = |class: &str| {
            gtk::Label::builder()
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .css_classes([class])
                .build()
        };
        let (who, kind) = (label("heading"), label("caption"));
        let column = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .valign(gtk::Align::Center)
            .hexpand(true)
            .build();
        column.append(&who);
        let kind_icon = gtk::Image::builder().pixel_size(14).build();
        let below = gtk::Box::builder().spacing(4).build();
        below.append(&kind_icon);
        below.append(&kind);
        column.append(&below);
        let line = gtk::Box::builder()
            .spacing(12)
            .css_classes(["call-bar", "ringing"])
            .build();
        line.append(&avatar);
        line.append(&column);
        let decline = button(
            "call-stop-symbolic",
            gettext("Decline"),
            "destructive-action",
            "win.decline-call",
        );
        let answer = button(
            "call-start-symbolic",
            gettext("Answer"),
            "call-answer",
            "win.answer-call",
        );
        // One above the other, and as large as the button they come from.
        let how = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .build();
        let popover = gtk::Popover::builder()
            .child(&how)
            .css_classes(["call-how"])
            .build();
        for (icon, tip, action) in [
            (
                "microphone-sensitivity-high-symbolic",
                gettext("Voice"),
                "win.answer-unseen",
            ),
            ("camera-video-symbolic", gettext("Video"), "win.answer-call"),
        ] {
            let choice = button(icon, tip, "call-answer", action);
            choice.add_css_class("call-choice");
            let weak = popover.downgrade();
            choice.connect_clicked(move |_| {
                if let Some(popover) = weak.upgrade() {
                    popover.popdown();
                }
            });
            how.append(&choice);
        }
        let answer_how = gtk::MenuButton::builder()
            .icon_name(icon(false))
            .tooltip_text(gettext("Answer"))
            .valign(gtk::Align::Center)
            .css_classes(["circular", "call-answer", "call-choice"])
            .popover(&popover)
            .build();
        for button in [&decline, &answer] {
            button.add_css_class("call-choice");
            line.append(button);
        }
        line.append(&answer_how);
        let ringing = gtk::Revealer::builder().child(&line).build();
        widget.append(&ringing);
        widget.append(&now);
        Self {
            widget,
            now,
            words,
            ringing,
            avatar,
            who,
            kind,
            kind_icon,
            answer,
            answer_how,
            rings: RefCell::default(),
        }
    }

    /// The call that's going on, unless its page shows.
    pub fn show_call(&self, call: Option<&Rc<Call>>) {
        if let Some(call) = call {
            self.words.set_label(&match call.screen.borrow().is_some() {
                // The more so where it isn't seen.
                true => fill(
                    &gettext("{room} · Sharing your screen"),
                    &[("room", call.name())],
                ),
                false => format!("{} · {}", call.name(), call.standing()),
            });
        }
        let hidden = call.is_some_and(|c| !c.open.get());
        self.now.set_reveal_child(hidden);
    }

    /// The room that rings, or `None`.
    pub fn show_ringing(&self, room: Option<(&str, &Rc<Account>, &Dict)>) {
        let key = room.map_or("", |(key, ..)| key);
        if let Some((_, account, room)) = room {
            let (who, name) = (text(room, "ringing"), text(room, "name"));
            let video = flag(room, "ringing-video");
            self.kind_icon.set_icon_name(Some(icon(video)));
            self.answer.set_visible(!video);
            self.answer_how.set_visible(video);
            let kind = match video {
                true => gettext("Video call"),
                false => gettext("Call"),
            };
            self.kind.set_label(&match flag(room, "direct") {
                true => kind,
                false => format!("{kind} · {name}"),
            });
            self.avatar.set_text(Some(&who));
            self.who.set_label(&who);
            if *self.rings.borrow() != key {
                load_avatar(&self.avatar, &account.proxy, &room_picture(room));
            }
        }
        if key.is_empty() {
            self.answer_how.popdown();
        }
        self.rings.replace(key.to_owned());
        self.ringing.set_reveal_child(!key.is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn as_many_columns_as_suit() {
        // A phone, upright.
        let phone = |n| columns(n, 360, 560);
        assert_eq!((phone(1), phone(2), phone(4), phone(6)), (1, 1, 2, 2));
        let screen = |n| columns(n, 1200, 600);
        assert_eq!((screen(1), screen(2), screen(3), screen(4)), (1, 2, 3, 2));
        assert_eq!(share(4, 2, 306, 606), (150, 300));
        // Hardly any room.
        assert!(columns(9, 0, 0) >= 1);
    }

    #[test]
    fn the_large_ones_get_the_most_room() {
        for (width, height) in [(348, 480), (900, 500), (120, 90)] {
            for (people, own) in [(1, false), (1, true), (3, true), (12, true)] {
                let all = places(1, people, own, width, height);
                assert_eq!(all.len(), 1 + people + usize::from(own));
                if width < 200 {
                    continue;
                }
                let area = |p: &Place| p.2 * p.3;
                assert!(area(&all[0]) > width * height / 2, "{all:?}");
                for (x, y, w, h) in &all {
                    assert!(*x >= 0 && *y >= 0 && x + w <= width && y + h <= height);
                }
            }
        }
        // Without one, everyone gets the same.
        let all = places(0, 2, true, 300, 606);
        assert_eq!(all, [(0, 0, 300, 300), (0, 306, 300, 300)]);
        // The user's own picture is in the very corner.
        let (x, y, w, h) = places(1, 1, true, 348, 480)[2];
        assert_eq!((x + w, y + h), (348, 480));
    }
}
