//! Taking a photo, recording a video or a voice message, to send.
//!
//! Cameras on Linux phones come in several kinds, and no one GStreamer
//! source works everywhere, so the first that starts is used:
//!   - `droidcamsrc`, where installed: Halium phones (the FLX1 and FLX1s
//!     among them) reach the Android camera through it.
//!   - The desktop's camera portal, through PipeWire (`pipewiresrc`): the
//!     sandboxed way, needing no device access.
//!   - `libcamerasrc`, then `v4l2src`, for the camera device directly.
//!
//! SPOON_CAMERA_SOURCE and SPOON_AUDIO_SOURCE (a GStreamer source
//! description) take their place, for hardware none of these suits; several
//! cameras are separated by "||".
//!
//! Where there's more than one camera (the front and back of a phone), the
//! camera can be switched, in calls too. From Piopio.
//!
//! Pipelines start and stop on worker threads, as cameras can take
//! seconds to answer; GTK is only touched on the window's thread.

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use adw::prelude::*;
use adw::{gdk, glib, gtk};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;

use crate::client::run;
use crate::codes::Gray;
use crate::i18n::{fill, gettext};
use crate::window::Window;

/// Longest side of the preview.
const PREVIEW_WIDTH: u32 = 640;
/// Longest side and frames per second of a recorded video.
const VIDEO_SIDE: u32 = 1280;
/// How long a camera or microphone gets to start.
const START_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Photo,
    Video,
    /// Looks for a code; see [`scan`].
    Code,
    /// For a call; see [`call_camera`].
    Call,
}

/// A frame of the preview, as RGBA.
pub struct Frame {
    width: u32,
    height: u32,
    stride: usize,
    data: Vec<u8>,
}

/// A file to be made here.
#[derive(Clone)]
pub struct Outgoing {
    pub path: std::path::PathBuf,
}

impl Outgoing {
    /// Removes it, with its folder.
    fn discard(&self) {
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// A new file named for when it's made, as `<what>-YYYYMMDD-HHMMSS.<ext>`,
/// in a folder of its own that the daemon can see too.
fn new_temporary(what: &str, ext: &str) -> Outgoing {
    let stamp = glib::DateTime::now_local()
        .and_then(|d| d.format("%Y%m%d-%H%M%S"))
        .map(|s| s.to_string())
        .unwrap_or_default();
    let dir = crate::attach::new_folder().unwrap_or_default();
    Outgoing {
        path: dir.join(format!("{what}-{stamp}.{ext}")),
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    gtk::gio::spawn_blocking(f).await.ok()
}

/// The microphone the system is set to. `SPOON_AUDIO_SOURCE` takes its place;
/// there can be several, as "name>>description", separated by "||".
pub fn audio_source() -> String {
    pretend_microphones().map_or("autoaudiosrc".into(), |all| all[0].source.clone())
}

fn pretend_microphones() -> Option<Vec<Microphone>> {
    let all = std::env::var("SPOON_AUDIO_SOURCE").ok()?;
    let one = |(i, s): (usize, &str)| {
        let (name, source) = s.split_once(">>").unwrap_or(("Microphone", s));
        Microphone {
            name: name.trim().to_owned(),
            source: source.trim().to_owned(),
            usual: i == 0,
        }
    };
    Some(all.split("||").enumerate().map(one).collect())
}

/// One to choose in a call.
#[derive(Clone, Debug, PartialEq)]
pub struct Microphone {
    pub name: String,
    pub source: String,
    /// It's what the system is set to.
    pub usual: bool,
}

/// Knows which microphones there are, as they come and go.
pub struct Microphones(Option<gst::DeviceProvider>);

impl Microphones {
    /// `changed` is called when there are others, on another thread.
    pub async fn new(changed: impl Fn() + Send + Sync + 'static) -> Self {
        if pretend_microphones().is_some() {
            return Self(None);
        }
        let provider = blocking(move || {
            gst::init().ok()?;
            let provider = gst::DeviceProviderFactory::by_name("pulsedeviceprovider")?;
            provider.bus().set_sync_handler(move |_, _| {
                changed();
                gst::BusSyncReply::Drop
            });
            provider.start().ok()?;
            Some(provider)
        });
        Self(provider.await.flatten())
    }

    pub fn all(&self) -> Vec<Microphone> {
        if let Some(pretend) = pretend_microphones() {
            return pretend;
        }
        let Some(provider) = &self.0 else {
            return Vec::new();
        };
        let mut all: Vec<_> = provider
            .devices()
            .iter()
            .filter(|d| gst::prelude::DeviceExt::has_classes(*d, "Audio/Source"))
            .filter_map(microphone)
            .collect();
        all.sort_by(|a, b| a.name.cmp(&b.name).then(a.source.cmp(&b.source)));
        all
    }
}

impl Drop for Microphones {
    fn drop(&mut self) {
        if let Some(provider) = self.0.take() {
            std::thread::spawn(move || provider.stop());
        }
    }
}

fn microphone(device: &gst::Device) -> Option<Microphone> {
    use gst::prelude::DeviceExt;
    let said = device.properties();
    let said = |key: &str| said.as_ref().and_then(|s| s.get::<String>(key).ok());
    // What a speaker plays can be listened to as well, but isn't one.
    if said("device.class").as_deref() == Some("monitor") {
        return None;
    }
    let element = device.create_element(None).ok()?;
    element.find_property("device")?;
    let target = element.property::<Option<String>>("device")?;
    let usual = device.properties().and_then(|s| s.get("is-default").ok());
    Some(Microphone {
        name: device.display_name().into(),
        source: format!("pulsesrc device=\"{}\"", target.replace('"', "")),
        usual: usual.unwrap_or(false),
    })
}

/// One way to reach a camera, as a GStreamer source description.
#[derive(Clone, Debug)]
enum Source {
    Plain(String),
    /// Through the camera portal's PipeWire connection, of which each try
    /// needs its own copy (`pipewiresrc` takes it over): one camera of
    /// those it offers, or whichever it picks, asked for a size.
    Portal {
        target: Option<String>,
        size: &'static str,
    },
}

impl Source {
    /// The description, with a fresh copy of the portal's connection
    /// where it needs one.
    fn describe(&self, portal: Option<&std::os::fd::OwnedFd>) -> Option<String> {
        match self {
            Source::Plain(s) => Some(s.clone()),
            Source::Portal { target, size } => {
                use std::os::fd::IntoRawFd;
                let fd = portal?.try_clone().ok()?.into_raw_fd();
                let target = target
                    .as_ref()
                    .map(|t| format!(" target-object=\"{}\"", t.replace('"', "")))
                    .unwrap_or_default();
                Some(format!(
                    "pipewiresrc fd={fd}{target} always-copy=true{size}"
                ))
            }
        }
    }
}

/// One camera: the sources that reach it, best first.
#[derive(Clone, Debug)]
struct Camera {
    sources: Vec<Source>,
    /// It looks at the user, as far as is known.
    front: bool,
}

/// The cameras, grouped by how they're reached, best way first. Only one
/// way is used, the first in which a camera starts; switching cameras
/// moves among that way's cameras, as the others may reach the same ones.
fn camera_ways(portal: Option<&std::os::fd::OwnedFd>) -> Vec<Vec<Camera>> {
    let plain = |s: String| Camera {
        sources: vec![Source::Plain(s)],
        front: false,
    };
    // Several, for hardware with more than one camera that none of these
    // suits, are separated by "||"; "front:" is before one that looks at the
    // user.
    if let Ok(s) = std::env::var("SPOON_CAMERA_SOURCE") {
        let camera = |c: &str| match c.trim().strip_prefix("front:") {
            Some(c) => Camera {
                front: true,
                ..plain(c.trim().to_owned())
            },
            None => plain(c.trim().to_owned()),
        };
        return vec![s.split("||").map(camera).collect()];
    }
    let has = |name: &str| gst::ElementFactory::find(name).is_some();
    let mut ways = Vec::new();
    if has("droidcamsrc") {
        // The back camera and the front one. It needs its output spelled
        // out, or it fails to negotiate.
        ways.push(
            (0..2)
                .map(|device| Camera {
                    sources: [(1280, 720), (640, 480)]
                        .into_iter()
                        .map(|(w, h)| {
                            Source::Plain(format!(
                                "droidcamsrc mode=2 camera-device={device} \
                                 ! video/x-raw,format=NV21,width={w},height={h},framerate=30/1"
                            ))
                        })
                        .collect(),
                    front: device == 1,
                })
                .collect(),
        );
    }
    if has("pipewiresrc") {
        // The desktop's camera portal: how a Flatpak reaches the camera on
        // FuriOS (Sanctum's way), needing no device access. Each camera it
        // offers, where they can be listed; else whichever it picks.
        if let Some(fd) = portal {
            let sizes = |target: Option<String>, front: bool| Camera {
                sources: [EXACT, MODEST, ""]
                    .into_iter()
                    .map(|size| Source::Portal {
                        target: target.clone(),
                        size,
                    })
                    .collect(),
                front,
            };
            let targets = portal_cameras(fd);
            tracing_log(&format!("camera portal: {} cameras listed", targets.len()));
            ways.push(if targets.is_empty() {
                vec![sizes(None, false)]
            } else {
                targets
                    .into_iter()
                    .map(|(target, front)| sizes(Some(target), front))
                    .collect()
            });
        }
        // PipeWire without the portal, where the sandbox reaches it.
        ways.push(vec![plain("pipewiresrc always-copy=true".into())]);
    }
    if has("libcamerasrc") {
        ways.push(vec![plain("libcamerasrc".into())]);
    }
    // Each device that captures, not only the first: on phones that's
    // often an encoder or decoder, the camera further on.
    if has("v4l2src") {
        let devices: Vec<Camera> = v4l2_cameras()
            .into_iter()
            .map(|d| plain(format!("v4l2src device={}", d.display())))
            .collect();
        if !devices.is_empty() {
            ways.push(devices);
        }
    }
    ways
}

/// The cameras the portal offers, as `pipewiresrc` targets, and whether they
/// look at the user, listed by
/// PipeWire's GStreamer device provider over the portal's connection.
fn portal_cameras(portal: &std::os::fd::OwnedFd) -> Vec<(String, bool)> {
    use std::os::fd::IntoRawFd;
    let Some(provider) = gst::DeviceProviderFactory::by_name("pipewiredeviceprovider") else {
        return Vec::new();
    };
    if provider.find_property("fd").is_none() {
        return Vec::new();
    }
    let Ok(copy) = portal.try_clone() else {
        return Vec::new();
    };
    provider.set_property("fd", copy.into_raw_fd());
    provider
        .devices()
        .into_iter()
        .filter(|d| gst::prelude::DeviceExt::has_classes(d, "Video/Source"))
        .filter_map(|d| {
            let element = gst::prelude::DeviceExt::create_element(&d, None).ok()?;
            let said = gst::prelude::DeviceExt::properties(&d);
            let place = said.and_then(|s| s.get::<String>("api.libcamera.location").ok());
            let front = place.as_deref() == Some("front");
            let target = ["target-object", "path"].into_iter().find_map(|name| {
                element.find_property(name)?;
                element
                    .property::<Option<String>>(name)
                    .filter(|t| !t.is_empty())
            })?;
            Some((target, front))
        })
        .collect()
}

/// Asked of the portal's camera first: whole sizes cameras commonly have.
/// GNOME 51's `pipewiresrc` passes a size on to PipeWire only when both
/// sides of it are given; offered no size, the FuriOS camera never answers.
const EXACT: &str = " ! capsfilter caps=\"video/x-raw,width=1280,height=720;\
     video/x-raw,width=1920,height=1080;video/x-raw,width=1280,height=960;\
     video/x-raw,width=1440,height=1080;video/x-raw,width=640,height=480\"";

/// Then any size in a modest range: some cameras offer only huge sizes by
/// default, some nothing in this range (then any size is taken).
const MODEST: &str = " ! video/x-raw,width=[320,1280],height=[240,1280]";

/// What a camera does besides the preview.
fn tail(mode: Mode) -> String {
    match mode {
        Mode::Code => String::new(),
        Mode::Call => spoon_call::branch("t", spoon_call::View::Camera),
        Mode::Photo => "t. ! queue leaky=downstream max-size-buffers=1 ! videoconvert \
             ! video/x-raw,format=RGB ! appsink name=still max-buffers=1 drop=true sync=false"
            .into(),
        // For the [`Recorder`], which outlives it.
        Mode::Video => format!(
            "t. ! queue leaky=downstream max-size-buffers=2 ! videorate max-rate=30 drop-only=true \
             ! videoscale ! videoconvert \
             ! video/x-raw,format=I420,width=[1,{VIDEO_SIDE}],height=[1,{VIDEO_SIDE}],pixel-aspect-ratio=1/1 \
             ! appsink name=film max-buffers=2 drop=true sync=false"
        ),
    }
}

type Portal = Arc<Option<std::os::fd::OwnedFd>>;

/// A running pipeline, stopped (on a worker thread) when dropped.
pub struct Running {
    pub pipeline: gst::Pipeline,
    /// The camera portal's PipeWire connection, open while it runs.
    _portal: Portal,
}

impl Drop for Running {
    fn drop(&mut self) {
        let pipeline = self.pipeline.clone();
        std::thread::spawn(move || {
            let _ = pipeline.set_state(gst::State::Null);
        });
    }
}

/// The desktop camera portal's PipeWire connection, once access is
/// granted (the portal remembers). Its IsCameraPresent isn't asked first:
/// on FuriOS it says no although the camera works through it.
async fn portal_camera() -> Option<std::os::fd::OwnedFd> {
    // Long enough to answer its question; not forever when none is asked.
    match tokio::time::timeout(PORTAL_TIMEOUT, ask_portal()).await {
        Ok(fd) => fd,
        Err(_) => {
            tracing_log("camera portal: no answer; going on without it");
            None
        }
    }
}

/// How long the camera portal gets, its question to the user included.
const PORTAL_TIMEOUT: Duration = Duration::from_secs(45);

async fn ask_portal() -> Option<std::os::fd::OwnedFd> {
    tracing_log("camera portal: asking for access");
    let camera = ashpd::desktop::camera::Camera::new().await.ok()?;
    let request = camera.request_access(Default::default()).await;
    match request.and_then(|r| r.response()) {
        Ok(()) => {}
        Err(e) => {
            tracing_log(&format!("camera portal: {e}"));
            return None;
        }
    }
    tracing_log("camera portal: access granted");
    match camera.open_pipe_wire_remote(Default::default()).await {
        Ok(fd) => Some(fd),
        Err(e) => {
            tracing_log(&format!("camera portal: {e}"));
            None
        }
    }
}

/// Whether this device has a camera Spoon could use, without asking for
/// it or starting it: the Android camera source (Halium phones), a camera
/// device that captures (not one that only encodes or decodes), or one
/// the desktop's camera portal knows.
pub async fn has_camera() -> bool {
    if std::env::var("SPOON_CAMERA_SOURCE").is_ok() {
        return true;
    }
    let local = blocking(|| {
        if gst::init().is_err() {
            return (false, false);
        }
        let has = |n: &str| gst::ElementFactory::find(n).is_some();
        let device = (has("v4l2src") || has("libcamerasrc")) && v4l2_camera_present();
        (has("droidcamsrc") || device, has("pipewiresrc"))
    })
    .await;
    match local {
        Some((true, _)) => true,
        Some((false, true)) => {
            run(async {
                match ashpd::desktop::camera::Camera::new().await {
                    Ok(c) => c.is_present().await.unwrap_or(false),
                    Err(_) => false,
                }
            })
            .await
        }
        _ => false,
    }
}

/// Whether this device has a microphone, without opening it: Some(false)
/// only when the sound system lists none (its "monitors", which record
/// what's playing, don't count); None when that can't be told.
pub async fn has_microphone() -> Option<bool> {
    if std::env::var("SPOON_AUDIO_SOURCE").is_ok() {
        return Some(true);
    }
    blocking(|| {
        gst::init().ok()?;
        let monitor = gst::DeviceMonitor::new();
        monitor.add_filter(Some("Audio/Source"), None);
        // No sound system to ask.
        monitor.start().ok()?;
        let devices = monitor.devices();
        monitor.stop();
        if monitor.providers().is_empty() {
            return None;
        }
        Some(devices.iter().any(|d| !is_monitor(d)))
    })
    .await
    .flatten()
}

fn is_monitor(device: &gst::Device) -> bool {
    let props = gst::prelude::DeviceExt::properties(device);
    let prop = |k: &str| {
        props
            .as_ref()
            .and_then(|p| p.get::<String>(k).ok())
            .unwrap_or_default()
    };
    prop("device.class") == "monitor"
        || prop("media.class").starts_with("Audio/Sink")
        || gst::prelude::DeviceExt::display_name(device).starts_with("Monitor of")
}

/// Whether a `/dev/video*` device captures pictures (VIDIOC_QUERYCAP), as
/// opposed to the encoders, decoders and scalers phones have too.
fn v4l2_camera_present() -> bool {
    !v4l2_cameras().is_empty()
}

/// The `/dev/video*` devices that capture pictures, in order.
fn v4l2_cameras() -> Vec<std::path::PathBuf> {
    #[repr(C)]
    struct Capability {
        driver: [u8; 16],
        card: [u8; 32],
        bus_info: [u8; 32],
        version: u32,
        capabilities: u32,
        device_caps: u32,
        reserved: [u32; 3],
    }
    const QUERYCAP: libc::c_ulong = 0x8068_5600;
    const CAPTURE: u32 = 0x0000_0001;
    const CAPTURE_MPLANE: u32 = 0x0000_1000;
    const M2M: u32 = 0x0000_8000;
    const M2M_MPLANE: u32 = 0x0000_4000;
    const DEVICE_CAPS: u32 = 0x8000_0000;
    let Ok(dir) = std::fs::read_dir("/dev") else {
        return Vec::new();
    };
    let mut found: Vec<_> = dir
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with("video"))
        .filter(|e| {
            use std::os::fd::AsRawFd;
            use std::os::unix::fs::OpenOptionsExt;
            let Ok(f) = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(e.path())
            else {
                return false;
            };
            // SAFETY: a zeroed v4l2_capability is valid, and the ioctl
            // fills at most its size.
            let mut cap: Capability = unsafe { std::mem::zeroed() };
            let ok = unsafe { libc::ioctl(f.as_raw_fd(), QUERYCAP as _, &mut cap) } == 0;
            let caps = if cap.capabilities & DEVICE_CAPS != 0 {
                cap.device_caps
            } else {
                cap.capabilities
            };
            ok && caps & (CAPTURE | CAPTURE_MPLANE) != 0 && caps & (M2M | M2M_MPLANE) == 0
        })
        .map(|e| e.path())
        .collect();
    // video2 before video10.
    found.sort_by_key(|p| {
        p.file_name()
            .and_then(|n| {
                n.to_string_lossy()
                    .trim_start_matches("video")
                    .parse::<u32>()
                    .ok()
            })
            .unwrap_or(u32::MAX)
    });
    found
}

/// What went wrong, said plainly; GStreamer's own words ("Element failed
/// to change its state") mean nothing to most people.
fn plain(error: &str) -> String {
    let e = error.to_lowercase();
    if e.contains("busy") || e.contains("in use") {
        gettext("The camera is being used by another app.")
    } else if e.contains("permission") || e.contains("not allowed") || e.contains("denied") {
        gettext("Spoon isn’t allowed to use the camera.")
    } else if e.contains("no such")
        || e.contains("cannot identify")
        || e.contains("not found")
        || e.contains("no camera")
    {
        gettext("No camera was found.")
    } else if e.contains("answer") || e.contains("timed out") {
        gettext("The camera didn’t respond.")
    } else {
        gettext("The camera couldn’t be started.")
    }
}

/// The first error a pipeline reported, which says more than the state
/// change that failed because of it.
fn bus_error(pipeline: &gst::Pipeline) -> Option<String> {
    let bus = pipeline.bus()?;
    let msg = bus.timed_pop_filtered(
        gst::ClockTime::from_mseconds(200),
        &[gst::MessageType::Error],
    )?;
    match msg.view() {
        gst::MessageView::Error(e) => Some(match e.debug() {
            Some(d) => format!("{} ({d})", e.error()),
            None => e.error().to_string(),
        }),
        _ => None,
    }
}

/// Which camera is in use: its way of being reached, and its place there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Chosen {
    way: usize,
    camera: usize,
}

/// The cameras there are, how to reach them, and the one in use.
#[derive(Clone)]
pub struct Cameras {
    ways: Arc<Vec<Vec<Camera>>>,
    portal: Portal,
    chosen: Chosen,
}

impl Cameras {
    fn way(&self) -> &[Camera] {
        self.ways.get(self.chosen.way).map_or(&[], Vec::as_slice)
    }

    /// Whether there's another one to switch to.
    pub fn several(&self) -> bool {
        self.way().len() > 1
    }

    /// What to call them, and which one is in use.
    pub fn names(&self) -> (Vec<String>, usize) {
        (names(self.way()), self.chosen.camera)
    }
}

/// Where a phone's cameras look, if that's known. Otherwise, numbers.
fn names(cameras: &[Camera]) -> Vec<String> {
    let fronts = cameras.iter().filter(|c| c.front).count();
    let sides = fronts == 1 && cameras.len() == 2;
    let name = |(i, camera): (usize, &Camera)| match camera.front {
        true if sides => gettext("Front Camera"),
        false if sides => gettext("Back Camera"),
        _ => fill(&gettext("Camera {n}"), &[("n", &(i + 1).to_string())]),
    };
    cameras.iter().enumerate().map(name).collect()
}

/// Which camera to start.
pub enum Pick {
    /// The first that works.
    Any,
    /// The one in use before, or another.
    Same(Cameras),
    /// The one after that. If it finds no other, that one again.
    Next(Cameras),
    /// This one of them.
    This(Cameras, usize),
}

/// The cameras to try, in order: at first every one, those that look at the
/// user before others with `front`; then only those reached the same way as
/// `from`, beginning `steps` after it.
fn try_order(ways: &[Vec<Camera>], from: Option<(Chosen, usize)>, front: bool) -> Vec<Chosen> {
    if let Some((from, steps)) = from {
        let count = ways.get(from.way).map_or(0, Vec::len);
        let nth = |i| Chosen {
            way: from.way,
            camera: (from.camera + steps + i) % count,
        };
        return (0..count).map(nth).collect();
    }
    let mut all = Vec::new();
    for (way, cameras) in ways.iter().enumerate() {
        let mut order: Vec<usize> = (0..cameras.len()).collect();
        order.sort_by_key(|i| front && !cameras[*i].front);
        all.extend(order.into_iter().map(|camera| Chosen { way, camera }));
    }
    all
}

/// Finds the cameras, unless that's done, and starts one.
async fn start(
    mode: Mode,
    pick: Pick,
    frames: async_channel::Sender<Frame>,
) -> Result<(Running, Cameras), String> {
    begin_steps();
    let known = match pick {
        Pick::Any => None,
        Pick::Same(cameras) => Some((cameras, 0)),
        Pick::Next(cameras) => Some((cameras, 1)),
        Pick::This(cameras, i) => {
            let steps = i + cameras.way().len() - cameras.chosen.camera;
            Some((cameras, steps))
        }
    };
    let portal = match &known {
        Some((cameras, _)) => cameras.portal.clone(),
        None => Arc::new(camera_portal().await),
    };
    let started = blocking(move || {
        gst::init().map_err(|e| format!("GStreamer can't start: {e}"))?;
        let (ways, order) = match known {
            Some((cameras, steps)) => {
                let order = try_order(&cameras.ways, Some((cameras.chosen, steps)), false);
                (cameras.ways, order)
            }
            None => {
                let ways = camera_ways((*portal).as_ref());
                // Callers want to be seen.
                let order = try_order(&ways, None, mode == Mode::Call);
                (Arc::new(ways), order)
            }
        };
        let (running, chosen) = start_camera(mode, &ways, &order, portal.clone(), frames)?;
        let cameras = Cameras {
            ways,
            portal,
            chosen,
        };
        Ok((running, cameras))
    });
    started.await.unwrap_or_else(|| Err("stopped".into()))
}

/// Starts the first camera that works, in `order`, sending preview frames
/// to `frames`.
fn start_camera(
    mode: Mode,
    ways: &[Vec<Camera>],
    order: &[Chosen],
    portal: Portal,
    frames: async_channel::Sender<Frame>,
) -> Result<(Running, Chosen), String> {
    tracing_log(&format!(
        "portal connection: {}; cameras to try: {}",
        if portal.is_some() { "yes" } else { "no" },
        order.len()
    ));
    if order.is_empty() {
        return Err("no camera source is installed or allowed".into());
    }
    let mut last = String::new();
    for &chosen in order {
        let Some(camera) = ways.get(chosen.way).and_then(|w| w.get(chosen.camera)) else {
            continue;
        };
        for source in &camera.sources {
            let Some(source) = source.describe((*portal).as_ref()) else {
                continue;
            };
            let crop = match mode {
                Mode::Code => "videocrop name=middle ! ",
                _ => "",
            };
            let description = format!(
                "{source} ! videoconvert ! videoflip name=rotate method=none ! videoconvert ! {crop}tee name=t \
                 t. ! queue leaky=downstream max-size-buffers=2 ! videoscale ! videoconvert \
                 ! video/x-raw,format=RGBA,width=[1,{PREVIEW_WIDTH}],height=[1,{PREVIEW_WIDTH}],pixel-aspect-ratio=1/1 \
                 ! appsink name=preview max-buffers=1 drop=true sync=false \
                 {}",
                tail(mode)
            );
            tracing_log(&format!("camera: trying {source}"));
            // On a thread of its own, with a deadline: a source can block in a
            // state change for good (PipeWire's can), which shouldn't keep the
            // others from being tried. One that answers too late is stopped.
            let (tx, rx) = std::sync::mpsc::channel();
            let frames2 = frames.clone();
            std::thread::spawn(move || {
                let result = try_start(&description, frames2);
                if let Err(std::sync::mpsc::SendError(Ok(late))) = tx.send(result) {
                    let _ = late.set_state(gst::State::Null);
                }
            });
            let result = rx
                .recv_timeout(START_TIMEOUT + Duration::from_secs(5))
                .unwrap_or_else(|_| Err("it was stuck starting".into()));
            match result {
                Ok(pipeline) => {
                    tracing_log(&format!("camera: {source}"));
                    return Ok((
                        Running {
                            pipeline,
                            _portal: portal,
                        },
                        chosen,
                    ));
                }
                Err(e) => {
                    tracing_log(&format!("camera {source} didn't start: {e}"));
                    last = e;
                }
            }
        }
    }
    Err(last)
}

/// In the system log (journalctl), for telling which camera was used or
/// why none started.
fn tracing_log(text: &str) {
    glib::g_message!("spoon", "{text}");
    let since = STEPS_SINCE.get_or_init(Instant::now).elapsed();
    if let Ok(mut steps) = STEPS.lock() {
        steps.push(format!("{:>7.2}s {text}", since.as_secs_f64()));
    }
}

/// What the camera's last start did, step by step, for the failure
/// page's Copy Details: telling what went wrong on hardware that isn't
/// here to test.
static STEPS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
static STEPS_SINCE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// Starts a fresh record of steps.
fn begin_steps() {
    if let Ok(mut steps) = STEPS.lock() {
        steps.clear();
    }
    tracing_log(&format!(
        "starting the camera; Spoon {}",
        env!("CARGO_PKG_VERSION")
    ));
}

fn steps_text() -> String {
    STEPS.lock().map(|s| s.join("\n")).unwrap_or_default()
}

/// Plays a pipeline of someone else's, with a "preview" to tell that it works.
pub async fn play(
    description: String,
    portal: Option<std::os::fd::OwnedFd>,
) -> Result<Running, String> {
    let started = blocking(move || {
        gst::init().map_err(|e| e.to_string())?;
        let (frames, _) = async_channel::bounded(1);
        let pipeline = try_start(&description, frames)?;
        Ok(Running {
            pipeline,
            _portal: Arc::new(portal),
        })
    });
    started.await.unwrap_or_else(|| Err("stopped".into()))
}

/// Builds and plays one pipeline, waiting for its first preview frame.
fn try_start(
    description: &str,
    frames: async_channel::Sender<Frame>,
) -> Result<gst::Pipeline, String> {
    let pipeline = gst::parse::launch(description)
        .map_err(|e| e.to_string())?
        .downcast::<gst::Pipeline>()
        .map_err(|_| "not a pipeline".to_string())?;
    if let Some(crop) = pipeline.by_name("middle") {
        keep_middle(&crop);
    }
    let started = Arc::new(AtomicBool::new(false));
    if let Some(sink) = pipeline
        .by_name("preview")
        .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
    {
        let started = started.clone();
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    started.store(true, Ordering::SeqCst);
                    if let Some(frame) = frame_of(&sample) {
                        // Dropped if the window hasn't drawn the last one.
                        let _ = frames.try_send(frame);
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
    }
    // Stopped in the background: stopping can block too.
    let fail = |pipeline: &gst::Pipeline, e: String| {
        let pipeline = pipeline.clone();
        std::thread::spawn(move || {
            let _ = pipeline.set_state(gst::State::Null);
        });
        Err(e)
    };
    if let Err(e) = pipeline.set_state(gst::State::Playing) {
        let why = bus_error(&pipeline).unwrap_or_else(|| e.to_string());
        return fail(&pipeline, why);
    }
    let bus = pipeline.bus().expect("a pipeline has a bus");
    let begun = Instant::now();
    while !started.load(Ordering::SeqCst) {
        if begun.elapsed() > START_TIMEOUT {
            return fail(&pipeline, "it didn't answer".into());
        }
        if let Some(msg) = bus.timed_pop_filtered(
            gst::ClockTime::from_mseconds(100),
            &[gst::MessageType::Error],
        ) && let gst::MessageView::Error(e) = msg.view()
        {
            return fail(&pipeline, e.error().to_string());
        }
    }
    Ok(pipeline)
}

/// Leaves only the middle half of the picture, which then shows at twice the
/// size: phones' cameras can't focus up close, and a code is large enough this
/// way from where they can. From Barkeep and Sanctum.
fn keep_middle(crop: &gst::Element) {
    let Some(pad) = crop.static_pad("sink") else {
        return;
    };
    let crop = crop.downgrade();
    // The size is known once the camera says it, and again if it turns.
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        if let (Some(crop), Some(gst::EventView::Caps(caps))) =
            (crop.upgrade(), info.event().map(|e| e.view()))
            && let Ok(video) = gst_video::VideoInfo::from_caps(caps.caps())
        {
            // Even, or the colors would be out of place.
            let quarter = |side: u32| (side / 4) as i32 & !1;
            let (x, y) = (quarter(video.width()), quarter(video.height()));
            crop.set_properties(&[("left", &x), ("right", &x), ("top", &y), ("bottom", &y)]);
        }
        gst::PadProbeReturn::Ok
    });
}

fn frame_of(sample: &gst::Sample) -> Option<Frame> {
    let info = gst_video::VideoInfo::from_caps(sample.caps()?).ok()?;
    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(sample.buffer()?, &info).ok()?;
    Some(Frame {
        width: frame.width(),
        height: frame.height(),
        stride: frame.plane_stride()[0] as usize,
        data: frame.plane_data(0).ok()?.to_vec(),
    })
}

/// What a video or a sound is like, for those it's sent to.
#[derive(Default)]
pub struct About {
    pub width: u64,
    pub height: u64,
    /// In milliseconds.
    pub duration: u64,
    /// Someone speaking, rather than a file.
    pub voice: bool,
    /// How loud it is along the way, 0 to 1.
    pub waveform: Vec<f64>,
    /// A JPEG of a moment near its beginning, next to other files made here.
    pub poster: Option<Outgoing>,
}

impl About {
    pub fn to_dict(&self) -> spoon_dbus::Dict {
        let mut dict = spoon_dbus::Dict::new();
        let mut put = |key: &str, value: zbus::zvariant::Value<'_>| {
            if let Ok(value) = value.try_into() {
                dict.insert(key.to_owned(), value);
            }
        };
        if self.width > 0 && self.height > 0 {
            put("width", self.width.into());
            put("height", self.height.into());
        }
        if self.duration > 0 {
            put("duration", self.duration.into());
        }
        if self.voice {
            put("voice", true.into());
            put("waveform", self.waveform.clone().into());
        }
        if let Some(poster) = &self.poster {
            put("poster", poster.path.to_string_lossy().into_owned().into());
        }
        dict
    }

    /// Once it's sent.
    pub fn discard(&self) {
        if let Some(poster) = &self.poster {
            poster.discard();
        }
    }
}

/// How many bars a recording is drawn with.
const BARS: usize = 60;

/// Looks into a video or a sound. Without an answer, it's sent as it is.
pub async fn look(path: std::path::PathBuf, video: bool) -> About {
    let looked = blocking(move || look_into(&path, video)).await;
    looked
        .unwrap_or_else(|| Err("stopped".into()))
        .unwrap_or_else(|e| {
            glib::g_message!("spoon", "nothing is known about this file: {e}");
            About::default()
        })
}

/// Opens a file, ready to be read: pictures or, from its sound, numbers.
fn open_file(path: &std::path::Path, video: bool) -> Result<(Running, gst_app::AppSink), String> {
    gst::init().map_err(|e| e.to_string())?;
    let uri = glib::filename_to_uri(path, None).map_err(|e| e.to_string())?;
    // As it's meant to be seen: phones turn a video only by a note in it.
    let rest = if video {
        "videoconvert ! videoflip video-direction=auto ! videoconvert ! video/x-raw,format=RGB,pixel-aspect-ratio=1/1"
    } else {
        "audioconvert ! audioresample ! audio/x-raw,format=S16LE,channels=1,rate=8000"
    };
    let pipeline = gst::parse::launch(&format!(
        "uridecodebin name=in ! {rest} ! appsink name=still max-buffers=1 sync=false"
    ))
    .map_err(|e| e.to_string())?
    .downcast::<gst::Pipeline>()
    .map_err(|_| "not a pipeline")?;
    if let Some(source) = pipeline.by_name("in") {
        source.set_property("uri", uri.as_str());
    }
    let running = Running {
        pipeline: pipeline.clone(),
        _portal: Portal::default(),
    };
    let _ = pipeline.set_state(gst::State::Paused);
    let (done, ..) = pipeline.state(gst::ClockTime::from_seconds(5));
    if done.is_err() || pipeline.current_state() != gst::State::Paused {
        return Err(bus_error(&pipeline).unwrap_or_else(|| "it takes too long".into()));
    }
    let sink = pipeline
        .by_name("still")
        .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
        .ok_or("no sink")?;
    Ok((running, sink))
}

fn look_into(path: &std::path::Path, video: bool) -> Result<About, String> {
    let (running, sink) = open_file(path, video)?;
    let pipeline = &running.pipeline;
    let mut about = About {
        duration: pipeline
            .query_duration::<gst::ClockTime>()
            .map_or(0, gst::ClockTime::mseconds),
        ..Default::default()
    };
    if video {
        // Many begin in black.
        if about.duration > 2000 {
            let into = gst::ClockTime::from_seconds(1);
            let flags = gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE;
            if pipeline.seek_simple(flags, into).is_ok() {
                let _ = pipeline.state(gst::ClockTime::from_seconds(5));
            }
        }
        let sample = sink.pull_preroll().map_err(|e| e.to_string())?;
        let picture = still(&sample)?;
        (about.width, about.height) = (picture.width().into(), picture.height().into());
        let small = if picture.width() > 800 || picture.height() > 800 {
            image::DynamicImage::from(picture)
                .thumbnail(800, 800)
                .into()
        } else {
            picture
        };
        let poster = new_temporary("poster", "jpg");
        save_jpeg(&small, &poster.path, 80)?;
        about.poster = Some(poster);
    }
    drop(running);
    Ok(about)
}

/// How loud a recording is along the way.
pub async fn listen(path: std::path::PathBuf) -> Vec<f64> {
    let heard = blocking(move || loudness(&path)).await;
    heard.and_then(Result::ok).unwrap_or_default()
}

fn loudness(path: &std::path::Path) -> Result<Vec<f64>, String> {
    let (running, sink) = open_file(path, false)?;
    let _ = running.pipeline.set_state(gst::State::Playing);
    // The loudest in each twentieth of a second.
    let mut peaks: Vec<f64> = Vec::new();
    let (mut peak, mut count) = (0u16, 0);
    while let Ok(sample) = sink.pull_sample() {
        let buffer = sample.buffer().ok_or("no buffer")?;
        let data = buffer.map_readable().map_err(|e| e.to_string())?;
        for value in data.as_slice().chunks_exact(2) {
            peak = peak.max(i16::from_le_bytes([value[0], value[1]]).unsigned_abs());
            count += 1;
            if count == 400 {
                peaks.push(f64::from(peak) / 32768.0);
                (peak, count) = (0, 0);
            }
        }
    }
    drop(running);
    Ok(bars(&peaks))
}

/// As many as fit in a message, the loudest one full.
fn bars(peaks: &[f64]) -> Vec<f64> {
    let count = peaks.len().min(BARS);
    let loudest = peaks.iter().copied().fold(0.01, f64::max);
    (0..count)
        .map(|i| {
            let part = &peaks[i * peaks.len() / count..(i + 1) * peaks.len() / count];
            part.iter().copied().fold(0.0, f64::max) / loudest
        })
        .collect()
}

fn save_jpeg(picture: &image::RgbImage, to: &std::path::Path, quality: u8) -> Result<(), String> {
    let file = std::fs::File::create(to).map_err(|e| e.to_string())?;
    let mut out = std::io::BufWriter::new(file);
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
    picture
        .write_with_encoder(encoder)
        .map_err(|e| e.to_string())
}

/// The latest full-size frame, saved as a JPEG.
fn save_still(pipeline: &gst::Pipeline, to: &std::path::Path) -> Result<(), String> {
    let sink = pipeline
        .by_name("still")
        .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
        .ok_or("no still")?;
    let sample = sink
        .try_pull_sample(gst::ClockTime::from_seconds(2))
        .ok_or("the camera sent no picture")?;
    save_jpeg(&still(&sample)?, to, 92)
}

/// An RGB frame as a picture.
fn still(sample: &gst::Sample) -> Result<image::RgbImage, String> {
    let info = gst_video::VideoInfo::from_caps(sample.caps().ok_or("no caps")?)
        .map_err(|e| e.to_string())?;
    let buffer = sample.buffer().ok_or("no buffer")?;
    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info)
        .map_err(|e| e.to_string())?;
    let (w, h) = (frame.width(), frame.height());
    let stride = frame.plane_stride()[0] as usize;
    let data = frame.plane_data(0).map_err(|e| e.to_string())?;
    let mut rgb = Vec::with_capacity((w * h * 3) as usize);
    for row in 0..h as usize {
        rgb.extend_from_slice(&data[row * stride..row * stride + w as usize * 3]);
    }
    image::RgbImage::from_raw(w, h, rgb).ok_or_else(|| "bad frame".into())
}

/// Records a video. It stands apart from the cameras, so that one can take
/// another's place halfway: meanwhile the sound goes on, and the last picture
/// stays.
struct Recorder {
    running: Running,
    film: gst_app::AppSrc,
    state: std::sync::Mutex<Recording>,
}

#[derive(Default)]
struct Recording {
    /// When it began, by the pipeline's clock; not while it isn't recording.
    from: Option<gst::ClockTime>,
    /// What came last.
    last: Option<(gst::Caps, gst::Buffer)>,
    /// And when it went into the file.
    at: Option<gst::ClockTime>,
}

/// After this long without a picture, the last one goes in once more: the
/// sound can't be written far ahead of the picture.
const STILL: gst::ClockTime = gst::ClockTime::from_mseconds(250);

impl Recorder {
    /// Gets everything ready, the microphone on already: that can take a
    /// moment, and the first word would be lost.
    fn new(file: &str, sound: bool) -> Result<Arc<Self>, String> {
        gst::init().map_err(|e| e.to_string())?;
        let sound = match sound {
            true => format!(
                "{} ! queue ! valve name=audio-valve drop=true ! audioconvert ! audioresample \
                 ! opusenc ! queue max-size-time=5000000000 max-size-buffers=0 ! mux.",
                audio_source()
            ),
            false => String::new(),
        };
        // One size from beginning to end: another camera's picture is made to
        // fit, with bars beside it.
        let described = format!(
            "appsrc name=film is-live=true format=time ! queue ! videoscale add-borders=true \
             ! capsfilter name=size ! videoconvert \
             ! vp8enc deadline=1 cpu-used=8 threads=4 target-bitrate=2000000 keyframe-max-dist=60 \
             ! queue ! webmmux name=mux ! filesink name=out async=false location=\"{file}\" {sound}"
        );
        let pipeline = gst::parse::launch(&described)
            .map_err(|e| e.to_string())?
            .downcast::<gst::Pipeline>()
            .map_err(|_| "not a pipeline".to_string())?;
        let film = pipeline.by_name("film").and_downcast();
        let film = film.ok_or("no such part")?;
        let recorder = Arc::new(Self {
            running: Running {
                pipeline: pipeline.clone(),
                _portal: Portal::default(),
            },
            film,
            state: Default::default(),
        });
        pipeline
            .set_state(gst::State::Playing)
            .map_err(|e| bus_error(&pipeline).unwrap_or_else(|| e.to_string()))?;
        Ok(recorder)
    }

    /// Takes the picture from this camera from now on.
    fn watch(self: &Arc<Self>, camera: &Running) {
        let sink = camera.pipeline.by_name("film");
        let Some(sink) = sink.and_downcast::<gst_app::AppSink>() else {
            return;
        };
        let weak = Arc::downgrade(self);
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    if let (Some(this), Some(caps), Some(buffer)) =
                        (weak.upgrade(), sample.caps_owned(), sample.buffer())
                    {
                        // Its own copy: the camera wants its memory back.
                        if let Ok(buffer) = buffer.copy_deep() {
                            this.picture(caps, buffer);
                        }
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
    }

    fn picture(&self, caps: gst::Caps, buffer: gst::Buffer) {
        let mut state = self.state.lock().unwrap();
        state.last = Some((caps, buffer));
        self.write(&mut state);
    }

    /// Puts the last picture into the file, as of now.
    fn write(&self, state: &mut Recording) {
        let Recording {
            from: Some(from),
            last: Some((caps, buffer)),
            at,
        } = state
        else {
            return;
        };
        let now = self.running.pipeline.current_running_time();
        let Some(now) = now.and_then(|n| n.checked_sub(*from)) else {
            return;
        };
        if at.is_some_and(|at| now <= at) {
            return;
        }
        *at = Some(now);
        let mut buffer = buffer.copy();
        {
            let buffer = buffer.make_mut();
            buffer.set_pts(now);
            buffer.set_dts(gst::ClockTime::NONE);
            buffer.set_duration(gst::ClockTime::NONE);
        }
        let sample = gst::Sample::builder().buffer(&buffer).caps(caps).build();
        let _ = self.film.push_sample(&sample);
    }

    fn is_recording(&self) -> bool {
        self.state.lock().unwrap().from.is_some()
    }

    /// Records from now on, in the size that the picture has now.
    fn begin(self: &Arc<Self>) {
        let pipeline = &self.running.pipeline;
        let Some(start) = pipeline.current_running_time() else {
            return;
        };
        {
            let mut state = self.state.lock().unwrap();
            let size = state.last.as_ref().and_then(|(caps, _)| {
                let caps = caps.structure(0)?;
                Some((
                    caps.get::<i32>("width").ok()?,
                    caps.get::<i32>("height").ok()?,
                ))
            });
            if let (Some((width, height)), Some(filter)) = (size, pipeline.by_name("size")) {
                let caps = gst::Caps::builder("video/x-raw")
                    .field("width", width)
                    .field("height", height)
                    .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
                    .build();
                filter.set_property("caps", caps);
            }
            state.from = Some(start);
            self.write(&mut state);
        }
        if let Some(valve) = pipeline.by_name("audio-valve") {
            // Its times are counted from now, so the file starts at the start.
            if let Some(pad) = valve.static_pad("src") {
                pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                    if let Some(gst::PadProbeData::Buffer(buffer)) = &mut info.data {
                        let Some(pts) = buffer.pts() else {
                            return gst::PadProbeReturn::Ok;
                        };
                        if pts < start {
                            return gst::PadProbeReturn::Drop;
                        }
                        let b = buffer.make_mut();
                        b.set_pts(pts - start);
                        if let Some(dts) = b.dts() {
                            b.set_dts(dts.saturating_sub(start));
                        }
                    }
                    gst::PadProbeReturn::Ok
                });
            }
            valve.set_property("drop", false);
        }
        let weak = Arc::downgrade(self);
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_millis(50));
                let Some(this) = weak.upgrade() else { return };
                let mut state = this.state.lock().unwrap();
                let Some(from) = state.from else { return };
                let now = this.running.pipeline.current_running_time();
                let now = now.and_then(|n| n.checked_sub(from));
                if now > state.at.map(|at| at + STILL) {
                    this.write(&mut state);
                }
            }
        });
    }

    /// Ends it, and waits until the file is complete.
    fn end(&self) -> Result<(), String> {
        {
            let mut state = self.state.lock().unwrap();
            self.write(&mut state);
            state.from = None;
        }
        finish(&self.running.pipeline, || {
            let _ = self.film.end_of_stream();
        })
    }
}

/// Ends a recording: the end goes through, so the file is complete.
///
/// The sound's end is put in after its valve, rather than sent to the
/// microphone, which may hold on to it. `end` does the same for the rest. Done
/// once the file has it.
fn finish(pipeline: &gst::Pipeline, end: impl Fn()) -> Result<(), String> {
    let out = pipeline
        .by_name("out")
        .and_then(|o| o.static_pad("sink"))
        .ok_or("no recording")?;
    let (tx, rx) = std::sync::mpsc::channel();
    out.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        if let Some(gst::PadProbeData::Event(e)) = &info.data
            && e.type_() == gst::EventType::Eos
        {
            let _ = tx.send(());
            return gst::PadProbeReturn::Remove;
        }
        gst::PadProbeReturn::Ok
    });
    end();
    if let Some(valve) = pipeline.by_name("audio-valve") {
        // Nothing more after the end.
        valve.set_property("drop", true);
        if let Some(next) = valve.static_pad("src").and_then(|p| p.peer()) {
            next.send_event(gst::event::Eos::new());
        }
    }
    let bus = pipeline.bus().expect("a pipeline has a bus");
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if rx.recv_timeout(Duration::from_millis(100)).is_ok() {
            return Ok(());
        }
        if let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error])
            && let gst::MessageView::Error(e) = msg.view()
        {
            return Err(e.error().to_string());
        }
    }
    Err("the recording didn't finish".into())
}

/// How far to turn the picture, from the iio-sensor-proxy orientation, so
/// it stays upright as the device turns.
fn turn_for(orientation: &str) -> &'static str {
    match orientation {
        "left-up" => "clockwise",
        "right-up" => "counterclockwise",
        "bottom-up" => "rotate-180",
        _ => "none",
    }
}

/// Keeps the picture upright as the phone turns, whichever camera it's from.
#[derive(Clone, Default)]
pub struct Upright {
    /// What turns it.
    rotate: Rc<std::cell::RefCell<glib::WeakRef<gst::Element>>>,
    /// How it was turned last, for the next camera.
    turn: Rc<std::cell::Cell<Option<&'static str>>>,
    following: Rc<std::cell::Cell<bool>>,
    /// Not any more: a recording can't turn halfway.
    locked: Rc<std::cell::Cell<bool>>,
}

impl Upright {
    fn take(&self, running: &Running) {
        let Some(rotate) = running.pipeline.by_name("rotate") else {
            return;
        };
        self.rotate.borrow().set(Some(&rotate));
        self.apply();
        if !self.following.get() {
            follow_orientation(self);
        }
    }

    fn apply(&self) {
        if let (Some(rotate), Some(turn)) = (self.rotate.borrow().upgrade(), self.turn.get()) {
            rotate.set_property_from_str("method", turn);
        }
    }

    /// Whether there's a camera on.
    fn wanted(&self) -> bool {
        let rotate = self.rotate.borrow().upgrade();
        rotate.is_some_and(|r| r.current_state() > gst::State::Null)
    }
}

/// Follows the device's orientation (where it has a sensor) while there's a
/// camera on.
fn follow_orientation(upright: &Upright) {
    let proxy = gtk::gio::DBusProxy::for_bus_sync(
        gtk::gio::BusType::System,
        gtk::gio::DBusProxyFlags::DO_NOT_AUTO_START,
        None,
        "net.hadess.SensorProxy",
        "/net/hadess/SensorProxy",
        "net.hadess.SensorProxy",
        gtk::gio::Cancellable::NONE,
    );
    let Ok(proxy) = proxy else { return };
    if proxy
        .cached_property("HasAccelerometer")
        .and_then(|v| v.get::<bool>())
        != Some(true)
    {
        return;
    }
    let claimed = proxy.call_sync(
        "ClaimAccelerometer",
        None,
        gtk::gio::DBusCallFlags::NONE,
        1000,
        gtk::gio::Cancellable::NONE,
    );
    if claimed.is_err() {
        return;
    }
    upright.following.set(true);
    let apply = {
        let upright = upright.clone();
        move |proxy: &gtk::gio::DBusProxy| {
            if let Some(o) = proxy
                .cached_property("AccelerometerOrientation")
                .and_then(|v| v.str().map(str::to_owned))
            {
                upright.turn.set(Some(turn_for(&o)));
                upright.apply();
            }
        }
    };
    apply(&proxy);
    let locked = upright.locked.clone();
    let handler = proxy.connect_local("g-properties-changed", false, {
        let apply = apply.clone();
        move |args| {
            if !locked.get()
                && let Some(proxy) = args[0].get::<gtk::gio::DBusProxy>().ok()
            {
                apply(&proxy);
            }
            None
        }
    });
    // Released when the camera goes. Another may take its place before that:
    // the sensor is this process's, not a camera's.
    let upright = upright.clone();
    let mut handler = Some(handler);
    glib::timeout_add_local(Duration::from_millis(500), move || {
        if upright.wanted() {
            return glib::ControlFlow::Continue;
        }
        upright.following.set(false);
        if let Some(h) = handler.take() {
            proxy.disconnect(h);
        }
        let _ = proxy.call_sync(
            "ReleaseAccelerometer",
            None,
            gtk::gio::DBusCallFlags::NONE,
            1000,
            gtk::gio::Cancellable::NONE,
        );
        glib::ControlFlow::Break
    });
}

pub fn elapsed_text(since: Instant) -> String {
    let s = since.elapsed().as_secs();
    format!("{}:{:02}", s / 60, s % 60)
}

/// Opens the camera to take a photo or record a video, then offers what
/// was made for sending.
pub fn camera(window: &Rc<Window>, mode: Mode, send: impl Fn(Outgoing) + 'static) {
    open_camera(window, mode, send, |_| {});
}

/// Opens the camera until it sees a QR code, then gives what that says.
pub fn scan(window: &Rc<Window>, found: impl Fn(Vec<u8>) + 'static) {
    open_camera(window, Mode::Code, |_| {}, found);
}

/// The portal's connection to the camera, if that's the way to it. It asks the
/// user, the first time.
async fn camera_portal() -> Option<std::os::fd::OwnedFd> {
    // Not needed where the phone's own camera source is there.
    let has = |n: &str| gst::init().is_ok() && gst::ElementFactory::find(n).is_some();
    if std::env::var("SPOON_CAMERA_SOURCE").is_ok() || has("droidcamsrc") || !has("pipewiresrc") {
        return None;
    }
    run(async { portal_camera().await }).await
}

/// The camera, for a call. It stops when this is dropped.
pub struct CallCamera(Running);

impl CallCamera {
    pub fn pipeline(&self) -> &gst::Pipeline {
        &self.0.pipeline
    }
}

/// Starts a camera for a call, to send what it sees and to show it here.
/// Otherwise, says what's wrong.
pub async fn call_camera(
    pick: Pick,
    upright: &Upright,
) -> Result<(CallCamera, Cameras, async_channel::Receiver<Frame>), String> {
    let (frames, shown) = async_channel::bounded::<Frame>(1);
    let started = start(Mode::Call, pick, frames).await;
    let (running, cameras) = started.map_err(|e| {
        glib::g_warning!("spoon", "no camera: {e}");
        plain(&e)
    })?;
    upright.take(&running);
    Ok((CallCamera(running), cameras, shown))
}

/// Stops a camera, and waits until it's off: a phone can't run two at once.
pub async fn stop(camera: CallCamera) {
    halt(camera.0).await;
}

async fn halt(running: Running) {
    blocking(move || {
        let _ = running.pipeline.set_state(gst::State::Null);
    })
    .await;
}

impl Frame {
    pub fn texture(self) -> gdk::MemoryTexture {
        gdk::MemoryTexture::new(
            self.width as i32,
            self.height as i32,
            gdk::MemoryFormat::R8g8b8a8,
            &glib::Bytes::from_owned(self.data),
            self.stride,
        )
    }

    /// From a sink that gives RGBA.
    pub fn of(sample: &gst::Sample) -> Option<Self> {
        frame_of(sample)
    }
}

fn open_camera(
    window: &Rc<Window>,
    mode: Mode,
    send: impl Fn(Outgoing) + 'static,
    found: impl Fn(Vec<u8>) + 'static,
) {
    let title = match mode {
        Mode::Photo => gettext("Take Photo"),
        Mode::Video => gettext("Record Video"),
        Mode::Code | Mode::Call => gettext("Scan Code"),
    };
    let starting = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .valign(gtk::Align::Center)
        .build();
    starting.append(&{
        let spinner = crate::util::spinner();
        spinner.set_size_request(32, 32);
        spinner
    });
    starting.append(
        &gtk::Label::builder()
            .label(gettext("Starting the camera…"))
            .css_classes(["dim-label"])
            .build(),
    );
    // What was tried, to copy for whoever looks into it.
    let details = gtk::Button::builder()
        .label(gettext("_Copy Details"))
        .use_underline(true)
        .halign(gtk::Align::Center)
        .css_classes(["pill"])
        .build();
    details.connect_clicked(|b| {
        b.clipboard().set_text(&steps_text());
        b.set_label(&gettext("Copied"));
    });
    let failed = adw::StatusPage::builder()
        .icon_name("camera-disabled-symbolic")
        .title(gettext("Camera Unavailable"))
        .child(&details)
        .build();
    let picture = gtk::Picture::builder()
        .content_fit(gtk::ContentFit::Contain)
        .can_shrink(true)
        .vexpand(true)
        .build();
    let shutter = gtk::Button::builder()
        .icon_name(match mode {
            Mode::Photo => "camera-photo-symbolic",
            Mode::Video | Mode::Code | Mode::Call => "media-record-symbolic",
        })
        .tooltip_text(match mode {
            Mode::Photo => gettext("Take Photo"),
            Mode::Video | Mode::Code | Mode::Call => gettext("Start Recording"),
        })
        .halign(gtk::Align::Center)
        .valign(gtk::Align::End)
        .margin_bottom(18)
        .css_classes(["circular", "shutter"])
        .build();
    shutter.set_visible(mode != Mode::Code);
    if mode == Mode::Video {
        shutter.add_css_class("recording");
    }
    let clock = gtk::Label::builder()
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Start)
        .margin_top(12)
        .visible(false)
        .css_classes(["osd", "capture-clock", "numeric"])
        .build();
    let live = gtk::Overlay::builder()
        .child(&picture)
        .css_classes(["camera-view"])
        .build();
    live.add_overlay(&shutter);
    live.add_overlay(&clock);
    // Shown once there's another camera to switch to.
    let switch = gtk::Button::builder()
        .icon_name("camera-switch-symbolic")
        .tooltip_text(gettext("Switch Camera"))
        .halign(gtk::Align::End)
        .valign(gtk::Align::End)
        .margin_bottom(26)
        .margin_end(24)
        .visible(false)
        .css_classes(["circular", "osd", "camera-switch"])
        .build();
    live.add_overlay(&switch);
    let stack = gtk::Stack::new();
    stack.add_named(&starting, Some("starting"));
    stack.add_named(&live, Some("live"));
    stack.add_named(&failed, Some("failed"));
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(&stack));
    let dialog = adw::Dialog::builder()
        .title(title)
        .content_width(480)
        .content_height(600)
        .child(&view)
        .build();
    dialog.present(Some(&window.window));

    let file = match mode {
        Mode::Photo => new_temporary("photo", "jpg"),
        Mode::Video | Mode::Code | Mode::Call => new_temporary("video", "webm"),
    };
    let running: Rc<std::cell::RefCell<Option<Running>>> = Rc::default();
    let upright = Upright::default();
    let cameras: Rc<std::cell::RefCell<Option<Cameras>>> = Rc::default();
    let send = Rc::new(send);
    let (frames_tx, frames_rx) = async_channel::bounded::<Frame>(1);

    // Closed by hand or once done: the camera stops, and a file not sent
    // goes.
    let kept = Rc::new(std::cell::Cell::new(false));
    {
        let (running, file, kept) = (running.clone(), file.clone(), kept.clone());
        dialog.connect_closed(move |_| {
            running.borrow_mut().take();
            if !kept.get() {
                let file = file.clone();
                std::thread::spawn(move || {
                    // After the pipeline lets go of it.
                    std::thread::sleep(Duration::from_secs(1));
                    file.discard();
                });
            }
        });
    }

    // Draws the preview.
    {
        let (picture, d) = (picture.downgrade(), dialog.downgrade());
        // One look for a code at a time, away from the window's thread.
        let (codes_tx, codes_rx) = async_channel::bounded::<Option<Vec<u8>>>(1);
        let looking = Rc::new(std::cell::Cell::new(false));
        let l = looking.clone();
        glib::spawn_future_local(async move {
            while let Ok(code) = codes_rx.recv().await {
                l.set(false);
                if let Some(code) = code {
                    if let Some(d) = d.upgrade() {
                        d.close();
                        found(code);
                    }
                    break;
                }
            }
        });
        glib::spawn_future_local(async move {
            let mut harder = false;
            while let Ok(f) = frames_rx.recv().await {
                if mode == Mode::Code && !looking.replace(true) {
                    let (data, codes) = (f.data.clone(), codes_tx.clone());
                    // For codes too small or too blurred to read otherwise.
                    harder = !harder;
                    std::thread::spawn(move || {
                        let mut gray = Gray::from_rgba(f.width, f.height, f.stride, &data);
                        if harder {
                            gray = gray.enlarged().sharpened();
                        }
                        let code = gray.read();
                        let _ = codes.send_blocking(code);
                    });
                }
                let Some(picture) = picture.upgrade() else {
                    break;
                };
                picture.set_paintable(Some(&f.texture()));
            }
        });
    }

    // Starts the camera, or switches to the next one.
    let recorder: Rc<std::cell::RefCell<Option<Arc<Recorder>>>> = Rc::default();
    let begin = {
        let weak = dialog.downgrade();
        let (running, stack, failed, upright) = (
            running.clone(),
            stack.downgrade(),
            failed.downgrade(),
            upright.clone(),
        );
        let (switch, shutter) = (switch.downgrade(), shutter.downgrade());
        let recorder = recorder.clone();
        move || {
            let (weak, frames) = (weak.clone(), frames_tx.clone());
            let recorder = recorder.borrow().clone();
            let recording = recorder.as_ref().is_some_and(|r| r.is_recording());
            let (running, cameras, upright) = (running.clone(), cameras.clone(), upright.clone());
            let (stack, failed) = (stack.clone(), failed.clone());
            let (switch, shutter) = (switch.clone(), shutter.clone());
            glib::spawn_future_local(async move {
                let ready = |on: bool| {
                    if let (Some(switch), Some(shutter)) = (switch.upgrade(), shutter.upgrade()) {
                        switch.set_sensitive(on);
                        // A recording can be ended at any time.
                        if !recording {
                            shutter.set_sensitive(on);
                        }
                    }
                };
                ready(false);
                let before = running.borrow_mut().take();
                if let Some(before) = before {
                    halt(before).await;
                }
                let known = cameras.borrow().clone();
                let pick = known.map_or(Pick::Any, Pick::Next);
                let started = start(mode, pick, frames).await;
                let (Some(_dialog), Some(stack)) = (weak.upgrade(), stack.upgrade()) else {
                    // Closed meanwhile: `started` stops as it's dropped.
                    return;
                };
                match started {
                    Ok((r, found)) => {
                        upright.take(&r);
                        if let Some(recorder) = &recorder {
                            recorder.watch(&r);
                        }
                        *running.borrow_mut() = Some(r);
                        if let Some(switch) = switch.upgrade() {
                            switch.set_visible(found.several());
                        }
                        *cameras.borrow_mut() = Some(found);
                        ready(true);
                        stack.set_visible_child_name("live");
                    }
                    Err(e) => {
                        // The details are for the log, not the page.
                        glib::g_warning!("spoon", "no camera: {e}");
                        if recording && let Some(shutter) = shutter.upgrade() {
                            // What there is, is kept.
                            shutter.emit_clicked();
                            return;
                        }
                        if let Some(failed) = failed.upgrade() {
                            failed.set_description(Some(&glib::markup_escape_text(&plain(&e))));
                        }
                        stack.set_visible_child_name("failed");
                    }
                }
            });
        }
    };
    switch.connect_clicked({
        let begin = begin.clone();
        move |_| begin()
    });
    if mode == Mode::Video {
        let path = file.path.to_string_lossy().replace('"', "\\\"");
        let (recorder, stack, failed) = (recorder.clone(), stack.downgrade(), failed.downgrade());
        let weak = dialog.downgrade();
        glib::spawn_future_local(async move {
            let sound = has_microphone().await != Some(false);
            let made = blocking(move || {
                Recorder::new(&path, sound).or_else(|e| {
                    // The picture alone is better than nothing.
                    tracing_log(&format!("recording without sound: {e}"));
                    Recorder::new(&path, false)
                })
            });
            let made = made.await.unwrap_or_else(|| Err("stopped".into()));
            if weak.upgrade().is_none() {
                return;
            }
            match made {
                Ok(made) => {
                    recorder.replace(Some(made));
                    begin();
                }
                Err(e) => {
                    glib::g_warning!("spoon", "can't record: {e}");
                    if let (Some(stack), Some(failed)) = (stack.upgrade(), failed.upgrade()) {
                        failed.set_description(Some(&plain(&e)));
                        stack.set_visible_child_name("failed");
                    }
                }
            }
        });
    } else {
        begin();
    }

    // Takes the photo, or starts and stops recording.
    let since: Rc<std::cell::Cell<Option<Instant>>> = Rc::default();
    let weak = dialog.downgrade();
    // The microphone goes off along with the camera.
    dialog.connect_closed({
        let recorder = recorder.clone();
        move |_| {
            recorder.borrow_mut().take();
        }
    });
    let window_weak = Rc::downgrade(window);
    shutter.connect_clicked(move |shutter| {
        let win = window_weak.clone();
        let recorder = recorder.borrow().clone();
        let (file, send, kept, weak) = (file.clone(), send.clone(), kept.clone(), weak.clone());
        match (mode, since.get()) {
            (Mode::Code | Mode::Call, _) => {}
            (Mode::Photo, _) => {
                let pipeline = running.borrow().as_ref().map(|r| r.pipeline.clone());
                let Some(pipeline) = pipeline else { return };
                shutter.set_sensitive(false);
                let path = file.path.clone();
                let shutter = shutter.downgrade();
                glib::spawn_future_local(async move {
                    let saved = blocking(move || save_still(&pipeline, &path))
                        .await
                        .unwrap_or_else(|| Err("stopped".into()));
                    done(saved, &weak, &kept, file, &send, &win);
                    if let Some(s) = shutter.upgrade() {
                        s.set_sensitive(true);
                    }
                });
            }
            (Mode::Video, None) => {
                upright.locked.set(true);
                let Some(recorder) = recorder else { return };
                recorder.begin();
                since.set(Some(Instant::now()));
                shutter.set_icon_name("media-playback-stop-symbolic");
                shutter.set_tooltip_text(Some(&gettext("Stop Recording")));
                clock.set_label("0:00");
                clock.set_visible(true);
                let (clock, since) = (clock.downgrade(), since.clone());
                glib::timeout_add_local(Duration::from_millis(250), move || {
                    match (clock.upgrade(), since.get()) {
                        (Some(clock), Some(at)) => {
                            clock.set_label(&elapsed_text(at));
                            glib::ControlFlow::Continue
                        }
                        _ => glib::ControlFlow::Break,
                    }
                });
            }
            (Mode::Video, Some(_)) => {
                let Some(recorder) = recorder else { return };
                since.set(None);
                shutter.set_sensitive(false);
                clock.set_label(&gettext("Saving…"));
                glib::spawn_future_local(async move {
                    let finished = blocking(move || recorder.end())
                        .await
                        .unwrap_or_else(|| Err("stopped".into()));
                    done(finished, &weak, &kept, file, &send, &win);
                });
            }
        }
    });
}

/// Hands over what was made, closing the dialog; or says what went wrong.
fn done(
    result: Result<(), String>,
    dialog: &glib::WeakRef<adw::Dialog>,
    kept: &std::cell::Cell<bool>,
    file: Outgoing,
    send: &Rc<impl Fn(Outgoing) + 'static>,
    window: &std::rc::Weak<Window>,
) {
    let Some(d) = dialog.upgrade() else { return };
    if result.is_ok() {
        kept.set(true);
    }
    d.close();
    match result {
        Ok(()) => send(file),
        Err(e) => {
            glib::g_warning!("spoon", "not saved: {e}");
            if let Some(w) = window.upgrade() {
                w.toast(&gettext("Couldn’t save the recording"));
            }
        }
    }
}

fn voice_pipeline(source: &str, file: &str) -> String {
    format!(
        "{source} ! queue ! valve name=audio-valve ! audioconvert ! audioresample \
         ! level name=level interval=100000000 post-messages=true \
         ! opusenc bitrate=32000 ! oggmux ! filesink name=out location=\"{file}\""
    )
}

/// Records a voice message, then offers it for sending.
pub fn voice(window: &Rc<Window>, send: impl Fn(Outgoing) + 'static) {
    let icon = gtk::Image::builder()
        .icon_name("audio-input-microphone-symbolic")
        .pixel_size(64)
        .css_classes(["dim-label"])
        .build();
    let clock = gtk::Label::builder()
        .label(gettext("Starting…"))
        .css_classes(["title-1", "numeric"])
        .build();
    let level = gtk::LevelBar::builder()
        .min_value(0.0)
        .max_value(1.0)
        .width_request(200)
        .halign(gtk::Align::Center)
        .build();
    let cancel = gtk::Button::builder()
        .label(gettext("_Cancel"))
        .use_underline(true)
        .css_classes(["pill"])
        .build();
    let stop = gtk::Button::builder()
        .label(gettext("_Done"))
        .use_underline(true)
        .sensitive(false)
        .css_classes(["pill", "suggested-action"])
        .build();
    let buttons = gtk::Box::builder()
        .spacing(12)
        .halign(gtk::Align::Center)
        .homogeneous(true)
        .build();
    buttons.append(&cancel);
    buttons.append(&stop);
    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(18)
        .margin_top(12)
        .margin_bottom(24)
        .margin_start(24)
        .margin_end(24)
        .build();
    content.append(&icon);
    content.append(&clock);
    content.append(&level);
    content.append(&buttons);
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(&content));
    let dialog = adw::Dialog::builder()
        .title(gettext("Record Audio"))
        .content_width(360)
        .child(&view)
        .build();
    dialog.present(Some(&window.window));

    let file = new_temporary("recording", "oga");
    let running: Rc<std::cell::RefCell<Option<Running>>> = Rc::default();
    let kept = Rc::new(std::cell::Cell::new(false));
    {
        let (running, file, kept) = (running.clone(), file.clone(), kept.clone());
        dialog.connect_closed(move |_| {
            running.borrow_mut().take();
            if !kept.get() {
                let file = file.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(1));
                    file.discard();
                });
            }
        });
    }
    {
        let weak = dialog.downgrade();
        cancel.connect_clicked(move |_| {
            if let Some(d) = weak.upgrade() {
                d.close();
            }
        });
    }

    let path = file.path.to_string_lossy().replace('"', "\\\"");
    let description = voice_pipeline(&audio_source(), &path);
    let weak = dialog.downgrade();
    let window_weak = Rc::downgrade(window);
    let (running2, stop2) = (running.clone(), stop.clone());
    glib::spawn_future_local(async move {
        let started = blocking(move || -> Result<gst::Pipeline, String> {
            gst::init().map_err(|e| e.to_string())?;
            let pipeline = gst::parse::launch(&description)
                .map_err(|e| e.to_string())?
                .downcast::<gst::Pipeline>()
                .map_err(|_| "not a pipeline".to_string())?;
            pipeline
                .set_state(gst::State::Playing)
                .map_err(|e| e.to_string())?;
            Ok(pipeline)
        })
        .await
        .unwrap_or_else(|| Err("stopped".into()));
        let Some(dialog) = weak.upgrade() else {
            if let Ok(p) = started {
                drop(Running {
                    pipeline: p,
                    _portal: Portal::default(),
                });
            }
            return;
        };
        let pipeline = match started {
            Ok(p) => p,
            Err(e) => {
                glib::g_warning!("spoon", "no microphone: {e}");
                clock.set_label(&gettext("No Microphone"));
                clock.remove_css_class("title-1");
                clock.add_css_class("title-2");
                level.set_visible(false);
                return;
            }
        };
        let since = Instant::now();
        clock.set_label("0:00");
        stop2.set_sensitive(true);
        // The level, and errors, as they come.
        let bus = pipeline.bus().expect("a pipeline has a bus");
        let (level_w, clock_w) = (level.downgrade(), clock.downgrade());
        let watch = bus.add_watch_local(move |_, msg| {
            match msg.view() {
                gst::MessageView::Element(e) => {
                    if let Some(s) = e.structure()
                        && s.name() == "level"
                        && let Some(level) = level_w.upgrade()
                        && let Ok(rms) = s.get::<glib::ValueArray>("rms")
                    {
                        let db = rms
                            .iter()
                            .filter_map(|v| v.get::<f64>().ok())
                            .fold(f64::MIN, f64::max);
                        // -60 dB and below shows as nothing.
                        level.set_value(((db + 60.0) / 60.0).clamp(0.0, 1.0));
                    }
                }
                gst::MessageView::Error(e) => {
                    glib::g_warning!("spoon", "recording stopped: {}", e.error());
                    if let Some(c) = clock_w.upgrade() {
                        c.set_label(&gettext("Recording Stopped"));
                    }
                }
                _ => {}
            }
            glib::ControlFlow::Continue
        });
        let watch = Rc::new(std::cell::RefCell::new(watch.ok()));
        {
            let clock = clock.downgrade();
            glib::timeout_add_local(Duration::from_millis(250), move || match clock.upgrade() {
                Some(c) if c.label().contains(':') => {
                    c.set_label(&elapsed_text(since));
                    glib::ControlFlow::Continue
                }
                _ => glib::ControlFlow::Break,
            });
        }
        *running2.borrow_mut() = Some(Running {
            pipeline: pipeline.clone(),
            _portal: Portal::default(),
        });
        let send = Rc::new(send);
        let dialog_w = dialog.downgrade();
        let window_weak = window_weak.clone();
        stop2.connect_clicked(move |stop| {
            let win = window_weak.clone();
            stop.set_sensitive(false);
            watch.borrow_mut().take();
            let (pipeline, file, kept, send, dialog_w) = (
                pipeline.clone(),
                file.clone(),
                kept.clone(),
                send.clone(),
                dialog_w.clone(),
            );
            glib::spawn_future_local(async move {
                let finished = blocking(move || finish(&pipeline, || {}))
                    .await
                    .unwrap_or_else(|| Err("stopped".into()));
                done(finished, &dialog_w, &kept, file, &send, &win);
            });
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A voice message ends, though the microphone goes on.
    #[test]
    fn voice_messages_finish() {
        let _turn = crate::util::one_at_a_time();
        let has = |e: &str| gst::init().is_ok() && gst::ElementFactory::find(e).is_some();
        if !(has("opusenc") && has("oggmux") && has("audiotestsrc")) {
            eprintln!("GStreamer plugins missing; skipping");
            return;
        }
        let file = std::env::temp_dir().join(format!("spoon-voice-{}.oga", std::process::id()));
        let described = voice_pipeline("audiotestsrc is-live=true", &file.display().to_string());
        let pipeline = gst::parse::launch(&described).unwrap();
        let pipeline = pipeline.downcast::<gst::Pipeline>().unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(Duration::from_secs(1));
        finish(&pipeline, || {}).unwrap();
        pipeline.set_state(gst::State::Null).unwrap();
        assert!(look_into(&file, false).unwrap().duration > 500);
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn which_camera_is_next() {
        let camera = |front| Camera {
            sources: Vec::new(),
            front,
        };
        let ways = [vec![camera(false), camera(true)], vec![camera(false)]];
        let order = |from, front| -> Vec<(usize, usize)> {
            let order = try_order(&ways, from, front);
            order.into_iter().map(|c| (c.way, c.camera)).collect()
        };
        assert_eq!(order(None, false), [(0, 0), (0, 1), (1, 0)]);
        assert_eq!(order(None, true), [(0, 1), (0, 0), (1, 0)]);
        let sides = |fronts: &[bool]| {
            let cameras: Vec<_> = fronts.iter().map(|f| camera(*f)).collect();
            names(&cameras)
        };
        assert_eq!(sides(&[false, true]), ["Back Camera", "Front Camera"]);
        assert_eq!(sides(&[false, false]), ["Camera 1", "Camera 2"]);
        // Back to the same one if the other doesn't start.
        let from = Chosen { way: 0, camera: 1 };
        assert_eq!(order(Some((from, 1)), false), [(0, 0), (0, 1)]);
        assert_eq!(order(Some((from, 0)), false), [(0, 1), (0, 0)]);
    }

    /// A recording goes on while one camera takes another's place, and its
    /// file is complete without any of them ending.
    #[test]
    fn recording_finishes_without_the_sources() {
        let _turn = crate::util::one_at_a_time();
        if gst::init().is_err()
            || [
                "vp8enc",
                "webmmux",
                "opusenc",
                "videotestsrc",
                "audiotestsrc",
            ]
            .iter()
            .any(|e| gst::ElementFactory::find(e).is_none())
        {
            eprintln!("GStreamer plugins missing; skipping");
            return;
        }
        let dir = std::env::temp_dir().join(format!("spoon-rec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("clip.webm");
        // SAFETY: tests in this module don't read the environment otherwise.
        unsafe { std::env::set_var("SPOON_AUDIO_SOURCE", "audiotestsrc is-live=true") };
        let camera = |width: i32, height: i32| {
            let described = format!(
                "videotestsrc is-live=true ! video/x-raw,width={width},height={height},framerate=30/1 \
                 ! videoconvert ! tee name=t {}",
                tail(Mode::Video)
            );
            let pipeline = gst::parse::launch(&described).unwrap();
            let pipeline = pipeline.downcast::<gst::Pipeline>().unwrap();
            pipeline.set_state(gst::State::Playing).unwrap();
            Running {
                pipeline,
                _portal: Portal::default(),
            }
        };
        let recorder = Recorder::new(&file.display().to_string(), true).unwrap();
        let first = camera(640, 480);
        recorder.watch(&first);
        std::thread::sleep(Duration::from_millis(500));
        recorder.begin();
        std::thread::sleep(Duration::from_secs(1));
        // For a while, there's none, and then one of another shape.
        drop(first);
        std::thread::sleep(Duration::from_millis(1500));
        let second = camera(360, 480);
        recorder.watch(&second);
        std::thread::sleep(Duration::from_secs(1));
        let started = Instant::now();
        recorder.end().unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(recorder);
        let size = std::fs::metadata(&file).unwrap().len();
        assert!(size > 10_000, "only {size} bytes");
        let about = look_into(&file, true).unwrap();
        assert_eq!((about.width, about.height), (640, 480));
        assert!((3000..6000).contains(&about.duration), "{}", about.duration);
        let poster = &about.poster.as_ref().unwrap().path;
        assert!(std::fs::metadata(poster).unwrap().len() > 1000);
        about.discard();
        assert!(!poster.exists());
        assert!(look_into(&file, false).unwrap().duration > 1000);
        let heard = loudness(&file).unwrap();
        assert!((10..=BARS).contains(&heard.len()), "{}", heard.len());
        assert!(heard.iter().any(|v| *v > 0.9));
        assert_eq!(bars(&[0.1, 0.5, 0.25]), [0.2, 1.0, 0.5]);
        assert_eq!(bars(&vec![0.5; 1000]).len(), BARS);
        assert!(bars(&[]).is_empty());
        assert!(look_into(&dir.join("nothing.webm"), true).is_err());
        if std::env::var_os("SPOON_KEEP_CLIP").is_none() {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn turning_with_the_device() {
        let _turn = crate::util::one_at_a_time();
        assert_eq!(turn_for("normal"), "none");
        assert_eq!(turn_for("left-up"), "clockwise");
        assert_eq!(turn_for("right-up"), "counterclockwise");
        assert_eq!(turn_for("bottom-up"), "rotate-180");
        assert_eq!(turn_for("undefined"), "none");
    }

    #[test]
    fn plain_errors() {
        let _turn = crate::util::one_at_a_time();
        assert_eq!(
            plain("Element failed to change its state"),
            "The camera couldn’t be started."
        );
        assert_eq!(
            plain("Could not open device '/dev/video0': Device or resource busy"),
            "The camera is being used by another app."
        );
        assert_eq!(
            plain("Cannot identify device '/dev/video9'. (No such file or directory)"),
            "No camera was found."
        );
        assert_eq!(
            plain("no camera source is installed"),
            "No camera was found."
        );
        assert_eq!(
            plain("Permission denied"),
            "Spoon isn’t allowed to use the camera."
        );
    }

    #[test]
    fn clock() {
        let _turn = crate::util::one_at_a_time();
        let at = Instant::now() - Duration::from_secs(75);
        assert_eq!(elapsed_text(at), "1:15");
    }
}
