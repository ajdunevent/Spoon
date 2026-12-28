//! Calls for Spoon: sound and picture through LiveKit servers, as Matrix's
//! calls go, with GStreamer's webrtcbin.
//!
//! It lives in the window's process, like the camera and the recorder: a call
//! only exists while someone is looking at it. What's said about the call in
//! the room (who is in it, and the keys) goes through the daemon.
//!
//! Everyone sends to a server of their own choosing, so there can be several
//! at once: one to send to, the others only to hear those who send there.

mod frame;
mod link;
mod signal;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, anyhow};
pub use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use frame::Keys;
use link::{Link, Outgoing};

/// Where sound and picture come from and go to, as GStreamer describes them.
#[derive(Clone, Debug)]
pub struct Media {
    pub microphone: String,
    pub speaker: String,
    /// What shows someone else's picture; named "video" in its bin.
    pub screen: String,
}

impl Default for Media {
    fn default() -> Self {
        Self {
            microphone: "autoaudiosrc".into(),
            speaker: "autoaudiosink".into(),
            screen: "gtk4paintablesink".into(),
        }
    }
}

/// Someone in the call, or one of their devices.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Person {
    /// `@user:example.org:DEVICE` to LiveKit.
    pub identity: String,
    pub muted: bool,
    /// Which [`Event::Picture`] shows their camera, while it's on.
    pub camera: Option<String>,
    /// The same for their screen.
    pub screen: Option<String>,
}

#[derive(Clone, Debug)]
pub enum Event {
    /// Sound and picture can go both ways.
    Connected,
    /// The connection is lost, and being made again.
    Reconnecting,
    /// Who else is in the call now.
    People(Vec<Person>),
    /// Who is speaking now, by identity.
    Speaking(Vec<String>),
    /// Something to show a picture with: [`Media::screen`]'s element.
    Picture(String, gst::Element),
    /// The call is over: it was hung up elsewhere, or can't go on, and why.
    Ended(String),
    /// The one from [`Call::set_microphone`] failed, and it's the first again.
    MicrophoneLost,
}

type Handler = Arc<dyn Fn(Event) + Send + Sync>;

/// A server's connection: how to ask it for something, and its end.
type Running = (mpsc::UnboundedSender<Outgoing>, JoinHandle<()>);

/// What the user can show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    Camera,
    Screen,
}

impl View {
    fn bitrate(self) -> u32 {
        match self {
            Self::Camera => 900_000,
            Self::Screen => 1_500_000,
        }
    }
}

/// One of those, on its way.
#[derive(Default)]
struct Shot {
    pipeline: Mutex<Option<gst::Pipeline>>,
    /// Where its frames go, once a server wants them.
    lens: Arc<Mutex<Option<link::Lens>>>,
    /// Someone waits for a picture that stands alone.
    wanted: AtomicBool,
}

pub struct Call {
    media: Media,
    pub(crate) keys: Arc<Keys>,
    encrypted: bool,
    events: Handler,
    runtime: tokio::runtime::Handle,
    pub(crate) pipeline: gst::Pipeline,
    /// The source of the user's own sound, replaced when it's another one,
    /// and whether it's still the first.
    microphone: Mutex<(gst::Element, bool)>,
    /// What comes after it, for whoever sends it on.
    pub(crate) voice: gst::Element,
    volume: gst::Element,
    /// Everyone's sound together.
    pub(crate) mixer: gst::Element,
    muted: AtomicBool,
    links: Mutex<BTreeMap<String, Running>>,
    /// Who is on which server.
    people: Mutex<BTreeMap<String, Vec<Person>>>,
    speaking: Mutex<BTreeMap<String, Vec<String>>>,
    /// What's heard, in decibels.
    loudness: Mutex<f64>,
    /// The camera and the screen.
    shots: [Shot; 2],
    ended: AtomicBool,
    hung_up: AtomicBool,
}

/// Whether the parts of GStreamer that calls need are there.
pub fn check() -> anyhow::Result<()> {
    gst::init()?;
    for element in [
        "webrtcbin",
        "nicesrc",
        "dtlssrtpenc",
        "srtpenc",
        "opusenc",
        "opusdec",
        "rtpopuspay",
        "vp8enc",
        "vp8dec",
    ] {
        if gst::ElementFactory::find(element).is_none() {
            return Err(anyhow!("GStreamer has no {element}"));
        }
    }
    Ok(())
}

/// How late others' sound may be, in nanoseconds: waiting for what comes out of
/// order, and decoding. The mixer has to know before there is any.
const LATE: u64 = (link::PATIENCE as u64 + 80) * 1_000_000;

fn there_is(element: &str) -> bool {
    gst::ElementFactory::find(element).is_some()
}

/// Names for the echo canceller's two halves, which find each other by them.
static CALLS: AtomicU64 = AtomicU64::new(0);

const MICROPHONE: &str = "microphone";

/// A microphone, by itself.
fn source(described: &str) -> anyhow::Result<gst::Element> {
    let bin = gst::parse::bin_from_description_with_name(described, true, MICROPHONE)?;
    Ok(bin.upcast())
}

fn plug(pipeline: &gst::Pipeline, source: &gst::Element) -> anyhow::Result<()> {
    pipeline.add(source)?;
    let own = pipeline.by_name("own").context("no such part")?;
    Ok(source.link(&own)?)
}

impl Call {
    /// Starts the microphone and the speaker. [`Call::connect`] does the
    /// rest. `events` is called on other threads.
    pub fn new(
        media: Media,
        encrypted: bool,
        muted: bool,
        runtime: tokio::runtime::Handle,
        events: impl Fn(Event) + Send + Sync + 'static,
    ) -> anyhow::Result<Arc<Self>> {
        check()?;
        // Without this, those on the other end hear themselves.
        let echo = there_is("webrtcdsp") && there_is("webrtcechoprobe");
        let name = format!("echo{}", CALLS.fetch_add(1, Ordering::Relaxed));
        let (cancel, probe) = if echo {
            let form = "audioconvert ! audioresample ! audio/x-raw,format=S16LE,rate=48000,channels=1,layout=interleaved";
            (
                format!("! {form} ! webrtcdsp probe={name}"),
                format!("! {form} ! webrtcechoprobe name={name}"),
            )
        } else {
            tracing::warn!("no echo cancellation: GStreamer has no webrtcdsp");
            Default::default()
        };
        let described = format!(
            "queue name=own max-size-time=500000000 leaky=downstream ! audioconvert ! audioresample \
             ! audio/x-raw,rate=48000,channels=1 {cancel} ! volume name=volume \
             ! tee name=voice allow-not-linked=true \
             audiotestsrc name=silence is-live=true wave=silence ! audio/x-raw,rate=48000,channels=2 \
             ! audiomixer name=mixer min-upstream-latency={LATE} ! audioconvert ! audioresample \
             ! level name=loudness interval=100000000 {probe} ! queue ! audioconvert \
             ! audioresample ! {}",
            media.speaker
        );
        let pipeline = gst::parse::launch(&described)
            .context("can't use the microphone or the speaker")?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("not a pipeline"))?;
        let part = |name: &str| pipeline.by_name(name).context("no such part");
        let (volume, voice, mixer) = (part("volume")?, part("voice")?, part("mixer")?);
        volume.set_property("mute", muted);
        // One that fails says that nothing more will come, but another may.
        let entry = part("own")?.static_pad("sink").context("no such part")?;
        entry.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, |_, info| {
            match info.event().map(|e| e.type_()) {
                Some(gst::EventType::Eos) => {
                    // It's gone, rather than dropped: GStreamer would let go
                    // of it twice.
                    info.data = None;
                    gst::PadProbeReturn::Handled
                }
                _ => gst::PadProbeReturn::Ok,
            }
        });
        // The mixer isn't to wait for those who send nothing yet. But when nobody
        // has, it stops for good: so not before there's the silence.
        let silence = part("silence")?.static_pad("src").context("no such part")?;
        let (waiting, begun) = (mixer.downgrade(), AtomicBool::new(false));
        silence.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            // The one before has arrived.
            if begun.swap(true, Ordering::SeqCst) {
                if let Some(mixer) = waiting.upgrade() {
                    mixer.set_property("ignore-inactive-pads", true);
                }
                return gst::PadProbeReturn::Remove;
            }
            gst::PadProbeReturn::Ok
        });
        let microphone = source(&media.microphone)
            .and_then(|m| plug(&pipeline, &m).map(|()| m))
            .context("can't use the microphone or the speaker")?;

        let call = Arc::new(Self {
            media,
            keys: Arc::new(Keys::new(encrypted)),
            encrypted,
            events: Arc::new(events),
            runtime,
            pipeline,
            microphone: Mutex::new((microphone, true)),
            voice,
            volume,
            mixer,
            muted: AtomicBool::new(muted),
            links: Mutex::default(),
            people: Mutex::default(),
            speaking: Mutex::default(),
            loudness: Mutex::new(f64::NEG_INFINITY),
            shots: Default::default(),
            ended: AtomicBool::new(false),
            hung_up: AtomicBool::new(false),
        });
        let bus = call.pipeline.bus().context("a pipeline has a bus")?;
        let weak = Arc::downgrade(&call);
        bus.set_sync_handler(move |_, message| {
            if let Some(call) = weak.upgrade() {
                call.heard(message);
            }
            gst::BusSyncReply::Drop
        });
        call.pipeline
            .set_state(gst::State::Playing)
            .context("can't use the microphone or the speaker")?;
        Ok(call)
    }

    /// What the pipeline has to say, on one of its own threads.
    fn heard(self: &Arc<Self>, message: &gst::Message) {
        match message.view() {
            gst::MessageView::Error(e) => {
                let from = message.src().map(|s| s.path_string().to_string());
                tracing::warn!(?from, "call: {} ({:?})", e.error(), e.debug());
                // A server's part can fail by itself, and is made again.
                let within = |name: &str| {
                    let mut at = message.src().cloned();
                    while let Some(object) = at {
                        if object.name().starts_with(name) {
                            return true;
                        }
                        at = object.parent();
                    }
                    false
                };
                if within(link::BIN) {
                    return;
                }
                if within(MICROPHONE) {
                    // Being changed just now, that's taken care of there.
                    let Ok(now) = self.microphone.try_lock() else {
                        return;
                    };
                    if !now.1 {
                        let call = self.clone();
                        self.runtime.spawn_blocking(move || {
                            let now = call.microphone.lock().unwrap();
                            // It may have complained twice.
                            if now.1 {
                                return;
                            }
                            match call.change_microphone(now, &call.media.microphone) {
                                Ok(()) => call.tell(Event::MicrophoneLost),
                                Err(e) => call.end(e.to_string()),
                            }
                        });
                        return;
                    }
                }
                self.end(e.error().to_string());
            }
            gst::MessageView::Element(e) => {
                let level = e.structure().filter(|s| s.name() == "level");
                let peaks = level.and_then(|s| s.get::<gst::glib::ValueArray>("rms").ok());
                if let Some(peak) = peaks.and_then(|p| p.first()?.get::<f64>().ok()) {
                    *self.loudness.lock().unwrap() = peak;
                }
            }
            gst::MessageView::Latency(_) => {
                let pipeline = self.pipeline.clone();
                self.runtime.spawn_blocking(move || {
                    let _ = pipeline.recalculate_latency();
                });
            }
            _ => {}
        }
    }

    pub(crate) fn tell(&self, event: Event) {
        if !self.ended.load(Ordering::SeqCst) {
            (self.events)(event);
        }
    }

    pub(crate) fn end(&self, why: String) {
        if !self.ended.swap(true, Ordering::SeqCst) {
            (self.events)(Event::Ended(why));
        }
    }

    /// Joins at a server, `name` being whatever tells it from others.
    /// `send`: the user's own, to send to; the others are only listened to.
    pub fn connect(self: &Arc<Self>, name: &str, url: &str, token: &str, send: bool) {
        let mut links = self.links.lock().unwrap();
        if links.contains_key(name) {
            return;
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let link = Link::new(self, name, send, tx.clone());
        let running = self
            .runtime
            .spawn(link.run(rx, url.to_owned(), token.to_owned()));
        links.insert(name.to_owned(), (tx, running));
    }

    /// Leaves a server where nobody is left.
    pub fn disconnect(&self, name: &str) {
        if let Some((link, _)) = self.links.lock().unwrap().remove(name) {
            let _ = link.send(Outgoing::Leave);
        }
        self.set_people(name, Vec::new());
    }

    /// The key that the user's own sound and picture go with from now on.
    pub fn set_own_key(&self, index: u8, key: &[u8]) {
        self.keys.set_own(index, key);
    }

    pub fn set_key(&self, identity: &str, index: u8, key: &[u8]) {
        self.keys.set(identity, index, key);
    }

    /// How loud what others say is just now, in decibels below the loudest.
    pub fn loudness(&self) -> f64 {
        *self.loudness.lock().unwrap()
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::SeqCst)
    }

    /// Muted, silence is sent, and others see it.
    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::SeqCst);
        self.volume.set_property("mute", muted);
        for (link, _) in self.links.lock().unwrap().values() {
            let _ = link.send(Outgoing::Muted(muted));
        }
    }

    /// Listens to another microphone, described as in [`Media`]. If that one
    /// can't be used, it's the first again. Takes a moment.
    pub fn set_microphone(&self, described: &str) -> anyhow::Result<()> {
        self.change_microphone(self.microphone.lock().unwrap(), described)
    }

    fn change_microphone(
        &self,
        mut now: MutexGuard<'_, (gst::Element, bool)>,
        described: &str,
    ) -> anyhow::Result<()> {
        if self.hung_up.load(Ordering::SeqCst) {
            return Ok(());
        }
        let next = source(described)?;
        // Stopped while there's still somewhere for its sound to go: without
        // that it would fail. It's let go of first, as some devices are only
        // for one at a time.
        let unplug = |old: &gst::Element| {
            let _ = old.set_state(gst::State::Null);
            let _ = self.pipeline.remove(old);
        };
        let start = |new: &gst::Element| {
            plug(&self.pipeline, new)?;
            new.sync_state_with_parent()
                .context("can't use the microphone")
        };
        unplug(&now.0);
        let started = start(&next);
        *now = (next, described == self.media.microphone);
        if let Err(e) = started {
            unplug(&now.0);
            *now = (source(&self.media.microphone)?, true);
            start(&now.0)?;
            return Err(e);
        }
        Ok(())
    }

    /// Sends what a camera sees, or the screen, from its own pipeline: it
    /// comes and goes, and must not take the call with it. That has to be
    /// running, with [`branch`] in it. The caller stops it.
    pub fn show(self: &Arc<Self>, view: View, from: &gst::Pipeline) -> anyhow::Result<()> {
        self.forget(view);
        let out = coded(from).context("no such part")?;
        let shot = &self.shots[view as usize];
        *shot.pipeline.lock().unwrap() = Some(from.clone());
        // The first one that's sent has to stand alone.
        shot.wanted.store(true, Ordering::SeqCst);
        let weak = Arc::downgrade(self);
        out.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let Some(call) = weak.upgrade() else {
                        return Ok(gst::FlowSuccess::Ok);
                    };
                    let shot = &call.shots[view as usize];
                    if shot.wanted.swap(false, Ordering::SeqCst)
                        && let Some(from) = &*shot.pipeline.lock().unwrap()
                    {
                        fresh(from);
                    }
                    call.picture_taken(view, &sample);
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        Ok(())
    }

    /// No longer sends it.
    pub fn hide(&self, view: View) {
        if self.forget(view) {
            for (link, _) in self.links.lock().unwrap().values() {
                let _ = link.send(Outgoing::Off(view));
            }
        }
    }

    fn forget(&self, view: View) -> bool {
        let before = self.shots[view as usize].pipeline.lock().unwrap().take();
        if let Some(out) = before.as_ref().and_then(coded) {
            out.set_callbacks(gst_app::AppSinkCallbacks::builder().build());
        }
        before.is_some()
    }

    pub(crate) fn lens(&self, view: View) -> &Arc<Mutex<Option<link::Lens>>> {
        &self.shots[view as usize].lens
    }

    /// Asks the encoder for a picture that stands alone.
    pub(crate) fn whole_picture(&self, view: View) {
        self.shots[view as usize]
            .wanted
            .store(true, Ordering::SeqCst);
    }

    /// Sends a frame on its way.
    fn picture_taken(&self, view: View, sample: &gst::Sample) {
        let Some(buffer) = sample.buffer() else {
            return;
        };
        let size = sample.caps().and_then(|caps| {
            let s = caps.structure(0)?;
            Some((
                u32::try_from(s.get::<i32>("width").ok()?).ok()?,
                u32::try_from(s.get::<i32>("height").ok()?).ok()?,
            ))
        });
        // Those that join later, or come back, are told of it too.
        for (link, _) in self.links.lock().unwrap().values() {
            let _ = link.send(Outgoing::On(view, size.unwrap_or_default()));
        }
        let Ok(frame) = buffer.map_readable() else {
            return;
        };
        let Some(frame) = self.keys.encrypt(&frame, frame::open_picture(&frame)) else {
            return;
        };
        if let Some(lens) = &mut *self.lens(view).lock().unwrap() {
            lens.send(&frame);
        }
    }

    /// Puts together who is there from all servers.
    pub(crate) fn set_people(&self, link: &str, people: Vec<Person>) {
        let all = {
            let mut links = self.people.lock().unwrap();
            if people.is_empty() {
                links.remove(link);
            } else {
                links.insert(link.to_owned(), people);
            }
            links.values().flatten().cloned().collect()
        };
        self.tell(Event::People(all));
    }

    pub(crate) fn set_speaking(&self, link: &str, who: Vec<String>) {
        let all = {
            let mut links = self.speaking.lock().unwrap();
            links.insert(link.to_owned(), who);
            links.values().flatten().cloned().collect()
        };
        self.tell(Event::Speaking(all));
    }

    /// Leaves, and lets go of the microphone and the camera.
    pub fn hang_up(&self) {
        if self.hung_up.swap(true, Ordering::SeqCst) {
            return;
        }
        self.ended.store(true, Ordering::SeqCst);
        self.hide(View::Camera);
        self.hide(View::Screen);
        let links = std::mem::take(&mut *self.links.lock().unwrap());
        for (link, _) in links.values() {
            let _ = link.send(Outgoing::Leave);
        }
        // Nothing more is to be heard or said while they say goodbye.
        self.volume.set_property("mute", true);
        let pipeline = self.pipeline.clone();
        self.runtime.spawn(async move {
            for (_, running) in links.into_values() {
                let _ = running.await;
            }
            // It waits for threads of its own.
            let stopping = tokio::task::spawn_blocking(move || {
                let _ = pipeline.set_state(gst::State::Null);
            });
            let _ = stopping.await;
        });
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        self.hang_up();
    }
}

fn fresh(pipeline: &gst::Pipeline) {
    if let Some(encoder) = pipeline.by_name("encoder")
        && let Some(pad) = encoder.static_pad("src")
    {
        let request = gst::Structure::builder("GstForceKeyUnit")
            .field("all-headers", true)
            .build();
        pad.send_event(gst::event::CustomUpstream::new(request));
    }
}

/// Where the frames come out, for [`Call::show`].
fn coded(camera: &gst::Pipeline) -> Option<gst_app::AppSink> {
    camera.by_name("coded").and_downcast()
}

/// What to put behind a `tee` of a camera's picture, or the screen's, for its
/// frames to be sent.
pub fn branch(tee: &str, view: View) -> String {
    // A phone has to do this while it shows everyone else. Of a screen, there's
    // text to read, but it seldom moves.
    let (side, rate, still) = match view {
        View::Camera => (960, 24, ""),
        View::Screen => (1920, 10, "static-threshold=100 max-quantizer=40"),
    };
    format!(
        "{tee}. ! queue max-size-buffers=2 leaky=downstream ! videoscale \
         ! videorate max-rate={rate} drop-only=true ! videoconvert \
         ! video/x-raw,format=I420,width=(int)[16,{side}],height=(int)[16,{side}],framerate=(fraction)[0/1,{rate}/1],pixel-aspect-ratio=1/1 \
         ! vp8enc name=encoder deadline=1 cpu-used=8 threads=4 target-bitrate={} end-usage=cbr {still} \
           keyframe-max-dist=240 lag-in-frames=0 \
         ! appsink name=coded sync=false max-buffers=4 drop=true",
        view.bitrate()
    )
}

/// How long to wait before the `n`th try to connect again.
pub(crate) fn pause(n: u32) -> Duration {
    Duration::from_millis(500 << n.min(4))
}
