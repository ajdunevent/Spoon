//! Verifying this device, with the recovery key or by comparing emojis with
//! another device; and verifying other people, by comparing emojis with them.

use std::rc::Rc;

use adw::prelude::*;
use adw::{glib, gtk};
use futures_util::StreamExt;
use spoon_dbus::{EncryptionProxy, verification};

use crate::client::{self, run};
use crate::i18n::{fill, gettext};
use crate::people::Person;
use crate::util::spinner;
use crate::window::{Account, Window};

/// Offers the ways to verify this device.
pub fn show(window: &Rc<Window>, account: &Rc<Account>) {
    Dialog::new(window, account, None).choose();
}

/// Asks someone to compare emojis.
pub fn person(window: &Rc<Window>, account: &Rc<Account>, person: &Person) {
    // What this device says about others counts only once it's trusted.
    if !account.verified.get() {
        window.toast(&gettext("Verify this device first"));
        show(window, account);
        return;
    }
    let (window, account, person) = (window.clone(), account.clone(), person.clone());
    let w = window.clone();
    w.once("verify", async move {
        let (proxy, id) = (account.encryption.clone(), person.id.clone());
        let started = async move { proxy.start_verification(&id).await };
        if window.try_call(started).await.is_some() {
            Dialog::new(&window, &account, Some(person.name)).follow();
        }
    });
}

/// Another device asks to be verified, or to verify this one; or someone else
/// asks to verify each other.
pub fn requested(window: &Rc<Window>, account: &Rc<Account>) {
    let (window, account) = (window.clone(), account.clone());
    let w = window.clone();
    w.opens("verify", async move {
        let proxy = account.encryption.clone();
        let partner = async move { proxy.get_verification_partner().await };
        let Some(id) = window.try_call(partner).await else {
            return;
        };
        let who = (!id.is_empty()).then(|| match window.name_of(&account, &id) {
            // Whoever it says it is, this is who it is.
            Some(name) => format!("{name} ({id})"),
            None => id,
        });
        Dialog::new(&window, &account, who).follow();
    });
}

/// The same, but asking the daemon every time.
async fn uncached(proxy: &EncryptionProxy<'static>) -> zbus::Result<EncryptionProxy<'static>> {
    EncryptionProxy::builder(proxy.inner().connection())
        .path(proxy.inner().path().to_owned())?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
}

struct Dialog {
    window: Rc<Window>,
    account: Rc<Account>,
    /// Someone else, not another device of the user's.
    who: Option<String>,
    dialog: adw::Dialog,
    content: adw::Bin,
}

fn button(label: &str, class: &str) -> gtk::Button {
    gtk::Button::builder()
        .label(label)
        .use_underline(true)
        .halign(gtk::Align::Center)
        .css_classes(["pill", class])
        .build()
}

/// A QR code, always dark on white: scanners don't care for themes.
/// `size` is that of each square: the larger, the easier to scan.
fn code_picture(width: u32, squares: &[u8], size: u32) -> gtk::DrawingArea {
    // The empty edge is part of the code.
    const EDGE: u32 = 4;
    let side = width + 2 * EDGE;
    let area = gtk::DrawingArea::builder()
        .content_width((side * size) as i32)
        .content_height((side * size) as i32)
        .halign(gtk::Align::Center)
        .build();
    area.update_property(&[gtk::accessible::Property::Label(&gettext("QR Code"))]);
    let squares = squares.to_vec();
    area.set_draw_func(move |_, cairo, w, h| {
        // Whole pixels, so that the squares have sharp edges.
        let size = (f64::from(w.min(h)) / f64::from(side)).floor().max(1.0);
        let whole = size * f64::from(side);
        let (left, top) = (
            ((f64::from(w) - whole) / 2.0).floor(),
            ((f64::from(h) - whole) / 2.0).floor(),
        );
        cairo.set_source_rgb(1.0, 1.0, 1.0);
        cairo.rectangle(left, top, whole, whole);
        let _ = cairo.fill();
        cairo.set_source_rgb(0.0, 0.0, 0.0);
        for (n, dark) in (0u32..).zip(&squares) {
            if *dark == 1 {
                let (x, y) = (n % width + EDGE, n / width + EDGE);
                cairo.rectangle(
                    left + f64::from(x) * size,
                    top + f64::from(y) * size,
                    size,
                    size,
                );
            }
        }
        let _ = cairo.fill();
    });
    area
}

impl Dialog {
    fn new(window: &Rc<Window>, account: &Rc<Account>, who: Option<String>) -> Rc<Self> {
        let content = adw::Bin::builder()
            .margin_start(12)
            .margin_end(12)
            .margin_bottom(24)
            .build();
        let view = adw::ToolbarView::new();
        view.add_top_bar(&adw::HeaderBar::new());
        view.set_content(Some(
            &gtk::ScrolledWindow::builder()
                .hscrollbar_policy(gtk::PolicyType::Never)
                .propagate_natural_height(true)
                .child(&content)
                .build(),
        ));
        let dialog = adw::Dialog::builder()
            .title(if who.is_some() {
                gettext("Verify Person")
            } else {
                gettext("Verify Device")
            })
            .content_width(460)
            .content_height(480)
            .child(&view)
            .build();
        dialog.present(Some(&window.window));
        Rc::new(Self {
            window: window.clone(),
            account: account.clone(),
            who,
            dialog,
            content,
        })
    }

    /// Like a status page, which would scroll rather than say how tall it is.
    fn page(&self, icon: &str, title: &str, text: &str, child: Option<&gtk::Widget>) {
        let page = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .valign(gtk::Align::Center)
            .build();
        // A code takes the room of an icon.
        page.append(
            &gtk::Image::builder()
                .visible(!icon.is_empty())
                .icon_name(icon)
                .pixel_size(64)
                .css_classes(["dim-label"])
                .build(),
        );
        let label = |text: &str, class: &str| {
            gtk::Label::builder()
                .label(text)
                .wrap(true)
                .justify(gtk::Justification::Center)
                .css_classes([class])
                .build()
        };
        page.append(&label(title, "title-2"));
        page.append(&label(text, "body"));
        if let Some(child) = child {
            child.set_margin_top(6);
            page.append(child);
        }
        self.content.set_child(Some(&page));
    }

    fn choose(self: Rc<Self>) {
        let key = adw::PasswordEntryRow::builder()
            .title(gettext("Recovery key or passphrase"))
            .build();
        let group = adw::PreferencesGroup::new();
        group.add(&key);
        let error = gtk::Label::builder()
            .wrap(true)
            .css_classes(["error"])
            .visible(false)
            .build();
        let unlock = button(&gettext("_Unlock"), "suggested-action");
        unlock.set_sensitive(false);
        let other = button(&gettext("Use _Another Device"), "flat");
        let column = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .build();
        column.append(&group);
        column.append(&error);
        column.append(&unlock);
        let lost = button(&gettext("_Lost Your Key?"), "flat");
        column.append(&other);
        column.append(&lost);
        let this = self.clone();
        lost.connect_clicked(move |_| {
            this.dialog.close();
            crate::profile::start_over(&this.window, &this.account);
        });
        self.page(
            "channel-secure-symbolic",
            &gettext("Read Your Encrypted Messages"),
            &gettext(
                "Your recovery key unlocks earlier messages and shows others that this device is yours. Element calls it the recovery key or security key.",
            ),
            Some(column.upcast_ref()),
        );
        let b = unlock.clone();
        key.connect_changed(move |k| b.set_sensitive(!k.text().trim().is_empty()));
        let b = unlock.clone();
        key.connect_entry_activated(move |_| b.emit_clicked());

        let this = self.clone();
        unlock.connect_clicked(move |unlock| {
            let secret = key.text().to_string();
            let proxy = this.account.encryption.clone();
            unlock.set_sensitive(false);
            let (this, unlock, error) = (this.clone(), unlock.clone(), error.clone());
            glib::spawn_future_local(async move {
                match run(async move { proxy.recover(&secret).await }).await {
                    Ok(()) => this.done(),
                    Err(e) => {
                        error.set_label(&client::explain(&e));
                        error.set_visible(true);
                        unlock.set_sensitive(true);
                    }
                }
            });
        });
        let this = self;
        other.connect_clicked(move |_| {
            let (this, proxy) = (this.clone(), this.account.encryption.clone());
            glib::spawn_future_local(async move {
                let started = async move { proxy.start_verification("").await };
                if this.window.try_call(started).await.is_some() {
                    this.follow();
                }
            });
        });
    }

    fn done(&self) {
        let close = button(&gettext("_Done"), "suggested-action");
        let dialog = self.dialog.clone();
        close.connect_clicked(move |_| {
            dialog.close();
        });
        self.page(
            "device-verified-symbolic",
            &gettext("Verified"),
            &match &self.who {
                Some(who) => fill(
                    &gettext("You’ve checked that {who} is who they say they are."),
                    &[("who", who)],
                ),
                None => gettext("Earlier messages may take a moment to appear."),
            },
            Some(close.upcast_ref()),
        );
        close.grab_focus();
    }

    /// Shows a verification with another device as it goes along.
    fn follow(self: Rc<Self>) {
        let proxy = self.account.encryption.clone();
        // Closing the dialog gives up, unless it's over.
        let p = proxy.clone();
        self.dialog.connect_closed(move |_| {
            let p = p.clone();
            client::runtime().spawn(async move {
                let _ = p.cancel_verification().await;
            });
        });
        let states = client::forward(move || async move {
            // Listening first, then asking how it stands: the stream alone may
            // leave out what has already happened.
            let later = proxy.receive_verification_changed().await;
            let now = uncached(&proxy).await.ok()?.verification().await.ok()?;
            let later = later.filter_map(|c| async move { c.get().await.ok() });
            Some(futures_util::stream::once(async move { now }).chain(later))
        });
        let this = self;
        glib::spawn_future_local(async move {
            let mut shown = String::new();
            while let Ok(state) = states.recv().await {
                if state == shown {
                    continue;
                }
                shown.clone_from(&state);
                match state.as_str() {
                    verification::REQUESTED => this.request(),
                    verification::WAITING => {
                        let s = spinner();
                        s.set_size_request(32, 32);
                        let (title, text) = match &this.who {
                            Some(who) => (
                                fill(&gettext("Waiting for {who}"), &[("who", who)]),
                                gettext(
                                    "Talk to them meanwhile, in person or in a call: you’ll scan a code or compare emoji.",
                                ),
                            ),
                            None => (
                                gettext("Continue on Your Other Device"),
                                gettext("Accept the request there."),
                            ),
                        };
                        this.page("computer-symbolic", &title, &text, Some(&s));
                    }
                    verification::CHOOSE => this.offer().await,
                    verification::SCANNED => this.scanned(),
                    verification::COMPARE => this.compare().await,
                    verification::DONE => {
                        this.done();
                        break;
                    }
                    verification::CANCELLED => {
                        this.page(
                            "dialog-warning-symbolic",
                            &gettext("Not Verified"),
                            &gettext("The verification was cancelled."),
                            None,
                        );
                        break;
                    }
                    _ => {}
                }
            }
        });
    }

    /// A button that calls the daemon.
    fn calls<F, Fut>(self: &Rc<Self>, button: &gtk::Button, call: F)
    where
        F: Fn(EncryptionProxy<'static>) -> Fut + 'static,
        Fut: Future<Output = zbus::Result<()>> + Send + 'static,
    {
        let this = self.clone();
        button.connect_clicked(move |_| {
            let (this, call) = (this.clone(), call(this.account.encryption.clone()));
            glib::spawn_future_local(async move {
                this.window.try_call(call).await;
            });
        });
    }

    fn request(self: &Rc<Self>) {
        let accept = button(&gettext("_Continue"), "suggested-action");
        self.calls(&accept, |p| async move { p.accept_verification().await });
        let (title, text) = match &self.who {
            Some(who) => (
                fill(&gettext("Verify {who}?"), &[("who", who)]),
                gettext(
                    "They want to be sure that nobody is listening in. You’ll scan a code or compare emoji, in person or in a call.",
                ),
            ),
            None => (
                gettext("Verify Your Other Device?"),
                gettext("Continue only if you just asked for this on another of your devices."),
            ),
        };
        self.page(
            "computer-symbolic",
            &title,
            &text,
            Some(accept.upcast_ref()),
        );
    }

    /// Shows the code for the other device to scan, and the other ways.
    async fn offer(self: &Rc<Self>) {
        let proxy = self.account.encryption.clone();
        let asked = run(async move {
            let now = uncached(&proxy).await?;
            zbus::Result::Ok((now.qr().await?, now.can_scan().await?))
        });
        let ((width, squares), can_scan) = asked.await.unwrap_or_default();
        let column = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .build();
        if width > 0 {
            let size = if self.window.is_narrow() { 5 } else { 7 };
            column.append(&code_picture(width, &squares, size));
        }
        if can_scan && crate::capture::has_camera().await {
            let scan = button(&gettext("_Scan With This Device"), "suggested-action");
            let this = self.clone();
            scan.connect_clicked(move |_| {
                let that = this.clone();
                crate::capture::scan(&this.window, move |code| {
                    let (this, proxy) = (that.clone(), that.account.encryption.clone());
                    glib::spawn_future_local(async move {
                        this.window
                            .try_call(async move { proxy.scan(&code).await })
                            .await;
                    });
                });
            });
            column.append(&scan);
        }
        let emoji = button(&gettext("_Compare Emoji Instead"), "flat");
        self.calls(&emoji, |p| async move { p.compare_emojis().await });
        column.append(&emoji);
        let title = match &self.who {
            Some(who) => fill(&gettext("Verify {who}"), &[("who", who)]),
            None => gettext("Verify Your Other Device"),
        };
        let text = match (width > 0, self.who.is_some()) {
            (true, false) => gettext("Scan this code with your other device."),
            (true, true) => gettext("Have them scan this code with their device."),
            (false, _) => gettext("The other device shows a code to scan."),
        };
        self.page("", &title, &text, Some(column.upcast_ref()));
    }

    /// The other device says it scanned the code here.
    fn scanned(self: &Rc<Self>) {
        let yes = button(&gettext("_Yes"), "suggested-action");
        self.calls(&yes, |p| async move { p.confirm_verification(true).await });
        let no = button(&gettext("_No"), "destructive-action");
        self.calls(&no, |p| async move { p.confirm_verification(false).await });
        let buttons = gtk::Box::builder()
            .spacing(12)
            .halign(gtk::Align::Center)
            .build();
        buttons.append(&no);
        buttons.append(&yes);
        self.page(
            "channel-secure-symbolic",
            &gettext("Did the Other Device Scan It?"),
            &gettext("Say yes only if it shows that the scan worked."),
            Some(buttons.upcast_ref()),
        );
    }

    async fn compare(self: &Rc<Self>) {
        let proxy = self.account.encryption.clone();
        // Not the cached ones: they may be a moment behind.
        let emojis = run(async move { uncached(&proxy).await?.emojis().await })
            .await
            .unwrap_or_default();
        let flow = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .max_children_per_line(4)
            .min_children_per_line(3)
            .homogeneous(true)
            .build();
        for (symbol, name) in emojis {
            let cell = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .spacing(4)
                .build();
            cell.append(
                &gtk::Label::builder()
                    .label(symbol)
                    .css_classes(["verify-emoji"])
                    .build(),
            );
            cell.append(
                &gtk::Label::builder()
                    .label(name)
                    .css_classes(["caption"])
                    .build(),
            );
            flow.insert(&cell, -1);
        }
        let yes = button(&gettext("They _Match"), "suggested-action");
        self.calls(&yes, |p| async move { p.confirm_verification(true).await });
        let no = button(&gettext("They _Don’t Match"), "destructive-action");
        self.calls(&no, |p| async move { p.confirm_verification(false).await });
        let buttons = gtk::Box::builder()
            .spacing(12)
            .halign(gtk::Align::Center)
            .build();
        // Too wide for a phone side by side.
        if self.window.is_narrow() {
            buttons.set_orientation(gtk::Orientation::Vertical);
            for button in [&yes, &no] {
                button.set_halign(gtk::Align::Fill);
                buttons.append(button);
            }
        } else {
            buttons.append(&no);
            buttons.append(&yes);
        }
        let column = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(18)
            .build();
        column.append(&flow);
        column.append(&buttons);
        self.page(
            "channel-secure-symbolic",
            &gettext("Compare Emoji"),
            &if self.who.is_some() {
                gettext("Ask what they see. It must be the same ones, in the same order.")
            } else {
                gettext("Check that your other device shows the same ones, in the same order.")
            },
            Some(column.upcast_ref()),
        );
    }
}
