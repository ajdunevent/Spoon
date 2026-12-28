//! One LiveKit server: two connections, to send by and to receive by.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_rtp as gst_rtp;
use gstreamer_rtp::prelude::RTPHeaderExtensionExt;
use gstreamer_sdp as gst_sdp;
use gstreamer_webrtc as gst_webrtc;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;

use crate::frame::{self, Keys, OPEN_SOUND, Packets};
use crate::signal::{self, Ask, Socket, Tell};
use crate::{Call, Event, Person, View, pause};

const OPUS: &str = "application/x-rtp,media=audio,encoding-name=OPUS,clock-rate=48000";
const VP8: &str = "application/x-rtp,media=video,encoding-name=VP8,clock-rate=90000";
const OPUS_PAYLOAD: u8 = 111;
const VP8_PAYLOAD: u8 = 96;
/// How long received sound and picture wait for what comes late, in
/// milliseconds.
pub const PATIENCE: u32 = 120;
/// Tries to connect again before giving up.
const TRIES: u32 = 8;

/// What the names of bins made here start with.
pub const BIN: &str = "server";

/// What a link is asked to do, by the call or by its own connections.
#[derive(Debug)]
pub enum Outgoing {
    Muted(bool),
    /// With the picture's size. Said again with every frame.
    On(View, (u32, u32)),
    Off(View),
    Leave,
    /// An offer to send, or an answer to receive.
    Described(i32, &'static str, String),
    Candidate(i32, Candidate),
    /// One of the connections is up, or beyond help.
    Up,
    Down(&'static str),
}

/// As browsers write it.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Candidate {
    candidate: String,
    #[serde(default)]
    sdp_mid: Option<String>,
    #[serde(default)]
    sdp_m_line_index: Option<u32>,
}

/// A picture as the server knows it: by our name for it, then by its own.
#[derive(Default)]
struct Sent {
    cid: String,
    sid: String,
    on: bool,
}

/// Where the frames of a camera, or the screen, go out.
pub struct Lens {
    source: gst_app::AppSrc,
    packets: Packets,
    began: Instant,
}

impl Lens {
    pub fn send(&mut self, frame: &[u8]) {
        // Ninety thousand a second, wrapping around.
        let time = (self.began.elapsed().as_micros() * 9 / 100) as u32;
        let mut list = gst::BufferList::new();
        let packets = self.packets.cut(frame, time);
        let all = list.get_mut().expect("just made");
        for packet in packets {
            all.add(gst::Buffer::from_mut_slice(packet));
        }
        let _ = self.source.push_buffer_list(list);
    }
}

/// Whose sound or picture arrives in a line of the offer, now. Lines are used
/// again for others.
#[derive(Clone, Debug, Default, PartialEq)]
struct Line {
    /// The sender, as the server numbers them.
    sender: String,
    track: String,
}

#[derive(Default)]
struct Known {
    lines: HashMap<String, Line>,
    /// By the server's number.
    people: HashMap<String, signal::Participant>,
}

pub struct Link {
    call: Weak<Call>,
    name: String,
    send: bool,
    out: mpsc::UnboundedSender<Outgoing>,
    known: Arc<Mutex<Known>>,
}

/// Why a connection ended.
enum End {
    /// As the user wanted.
    Left,
    /// The server says it's over.
    Over(String),
    Lost(String),
}

impl Link {
    pub fn new(
        call: &Arc<Call>,
        name: &str,
        send: bool,
        out: mpsc::UnboundedSender<Outgoing>,
    ) -> Self {
        Self {
            call: Arc::downgrade(call),
            name: name.to_owned(),
            send,
            out,
            known: Arc::default(),
        }
    }

    pub async fn run(
        self,
        mut asked: mpsc::UnboundedReceiver<Outgoing>,
        url: String,
        mut token: String,
    ) {
        let mut failures = 0;
        loop {
            let mut up = false;
            let end = self.session(&mut asked, &url, &mut token, &mut up).await;
            let Some(call) = self.call.upgrade() else {
                return;
            };
            if up {
                failures = 0;
            }
            let why = match end {
                Ok(End::Left) => return,
                Ok(End::Over(why)) => {
                    if self.send {
                        call.end(why);
                    }
                    return;
                }
                Ok(End::Lost(why)) => why,
                Err(e) => format!("{e:#}"),
            };
            tracing::warn!(server = self.name, "call connection lost: {why}");
            failures += 1;
            *self.known.lock().unwrap() = Known::default();
            if failures > TRIES {
                if self.send {
                    call.end(why);
                }
                return;
            }
            if self.send {
                call.tell(Event::Reconnecting);
            }
            drop(call);
            // Meanwhile only leaving matters: the rest is asked for anew.
            let wait = tokio::time::sleep(pause(failures));
            tokio::pin!(wait);
            loop {
                tokio::select! {
                    () = &mut wait => break,
                    asked = asked.recv() => match asked {
                        Some(Outgoing::Leave) | None => return,
                        Some(_) => {}
                    }
                }
            }
        }
    }

    /// Connects, and stays until it ends for whatever reason.
    async fn session(
        &self,
        asked: &mut mpsc::UnboundedReceiver<Outgoing>,
        url: &str,
        token: &mut String,
        up: &mut bool,
    ) -> anyhow::Result<End> {
        let mut socket = Socket::connect(url, token).await?;
        let limit = Duration::from_secs(10);
        let first = tokio::time::timeout(limit, socket.next())
            .await
            .context("the call's server doesn't answer")?;
        let join = match first.context("the call's server hung up")?? {
            Some(Tell::Join(join)) => join,
            Some(Tell::Leave(leave)) => return Ok(End::Over(reason(leave.reason))),
            _ => bail!("the call's server speaks differently"),
        };
        let me = join.me.unwrap_or_default().sid;
        self.update(&me, join.others);
        let call = self.call.upgrade().context("hung up")?;
        let receiver = Connection::new(&call, self, signal::SUBSCRIBER, &join.ice_servers)?;
        let sender = match self.send {
            true => Some(Connection::new(
                &call,
                self,
                signal::PUBLISHER,
                &join.ice_servers,
            )?),
            false => None,
        };
        let every = Duration::from_secs(join.ping_interval.clamp(1, 60) as u64);
        let silence = Duration::from_secs(join.ping_timeout.clamp(5, 120) as u64) + every;
        // Not held on to: letting go of it hangs up.
        drop(call);
        let end = self
            .talk(
                asked,
                socket,
                token,
                up,
                &me,
                (every, silence),
                &receiver,
                &sender,
            )
            .await;
        receiver.close().await;
        if let Some(sender) = sender {
            sender.close().await;
        }
        end
    }

    /// Goes on until the connection ends.
    #[allow(clippy::too_many_arguments)]
    async fn talk(
        &self,
        asked: &mut mpsc::UnboundedReceiver<Outgoing>,
        mut socket: Socket,
        token: &mut String,
        up: &mut bool,
        me: &str,
        (every, silence): (Duration, Duration),
        receiver: &Connection,
        sender: &Option<Connection>,
    ) -> anyhow::Result<End> {
        let call = self.call.upgrade().context("hung up")?;
        let encryption = if call.encrypted { signal::GCM } else { 0 };
        let mut microphone = String::new();
        let mut views = [(); 2].map(|()| Sent::default());
        let mut voice = String::new();
        if let Some(sender) = &sender {
            voice = sender.add_voice(&call)?;
            socket
                .send(Ask::AddTrack(signal::AddTrack {
                    cid: voice.clone(),
                    name: "microphone".into(),
                    kind: signal::SOUND,
                    muted: call.is_muted(),
                    source: signal::MICROPHONE,
                    disable_red: true,
                    encryption,
                    ..Default::default()
                }))
                .await?;
        }
        drop(call);

        let mut pings = tokio::time::interval(every);
        pings.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut heard = Instant::now();
        // Addresses mean nothing to the server before the connection they're
        // for has been described.
        let mut described = HashSet::new();
        let mut early: Vec<signal::Trickle> = Vec::new();
        loop {
            tokio::select! {
                _ = pings.tick() => {
                    if heard.elapsed() > silence {
                        return Ok(End::Lost("the call's server went silent".into()));
                    }
                    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
                    let timestamp = now.map_or(0, |t| t.as_millis() as i64);
                    socket.send(Ask::OldPing(timestamp)).await?;
                    socket.send(Ask::Ping(signal::Ping { timestamp })).await?;
                }
                told = socket.next() => {
                    let Some(told) = told else {
                        return Ok(End::Lost("the call's server hung up".into()));
                    };
                    heard = Instant::now();
                    let Some(told) = told? else { continue };
                    match told {
                        Tell::Offer(offer) => {
                            let lines = lines(&offer.sdp);
                            self.known.lock().unwrap().lines = lines;
                            self.show_people();
                            receiver.offered(&offer.sdp)?;
                        }
                        Tell::Answer(answer) => {
                            if let Some(sender) = &sender {
                                sender.answered(&answer.sdp)?;
                            }
                        }
                        Tell::Trickle(trickle) => {
                            let candidate: Candidate = serde_json::from_str(&trickle.candidate)?;
                            if trickle.target == signal::SUBSCRIBER {
                                receiver.reachable(&candidate);
                            } else if let Some(sender) = &sender {
                                sender.reachable(&candidate);
                            }
                        }
                        Tell::Update(update) => self.update(me, update.participants),
                        Tell::Published(published) => {
                            let sid = published.track.unwrap_or_default().sid;
                            if published.cid == voice {
                                microphone = sid;
                                // It may have changed since it was asked for.
                                let muted = self.call.upgrade().is_some_and(|c| c.is_muted());
                                let sid = microphone.clone();
                                socket.send(Ask::Mute(signal::Mute { sid, muted })).await?;
                            } else if let Some(sent) =
                                views.iter_mut().find(|s| s.cid == published.cid)
                            {
                                sent.sid = sid.clone();
                                if !sent.on {
                                    socket
                                        .send(Ask::Mute(signal::Mute { sid, muted: true }))
                                        .await?;
                                }
                            }
                        }
                        Tell::Speakers(speakers) => self.speakers(speakers.speakers),
                        Tell::Token(new) => *token = new,
                        Tell::Leave(leave) => {
                            return Ok(match leave.action {
                                0 if !leave.can_reconnect => End::Over(reason(leave.reason)),
                                _ => End::Lost("the call's server asked to come again".into()),
                            });
                        }
                        // Being muted by someone else isn't a thing in Matrix.
                        Tell::Join(_) | Tell::Mute(_) => {}
                    }
                }
                asked = asked.recv() => match asked {
                    None | Some(Outgoing::Leave) => {
                        let leave = signal::Leave { reason: 1, ..Default::default() };
                        let _ = socket.send(Ask::Leave(leave)).await;
                        socket.close().await;
                        return Ok(End::Left);
                    }
                    Some(Outgoing::Muted(muted)) => {
                        if !microphone.is_empty() {
                            let sid = microphone.clone();
                            socket.send(Ask::Mute(signal::Mute { sid, muted })).await?;
                        }
                    }
                    Some(Outgoing::On(view, (width, height))) => {
                        let Some(sender) = &sender else { continue };
                        let sent = &mut views[view as usize];
                        if std::mem::replace(&mut sent.on, true) {
                            continue;
                        }
                        if !sent.cid.is_empty() {
                            // Nothing yet if it's still being announced.
                            if !sent.sid.is_empty() {
                                let sid = sent.sid.clone();
                                socket.send(Ask::Mute(signal::Mute { sid, muted: false })).await?;
                            }
                            continue;
                        }
                        let Some(call) = self.call.upgrade() else { continue };
                        sent.cid = sender.add_lens(&call, view)?;
                        let (name, source) = match view {
                            View::Camera => ("camera", signal::CAMERA),
                            View::Screen => ("screen", signal::SCREEN),
                        };
                        socket
                            .send(Ask::AddTrack(signal::AddTrack {
                                cid: sent.cid.clone(),
                                name: name.into(),
                                kind: signal::PICTURE,
                                width,
                                height,
                                source,
                                layers: vec![signal::Layer {
                                    quality: 2,
                                    width,
                                    height,
                                    bitrate: view.bitrate(),
                                }],
                                encryption,
                                ..Default::default()
                            }))
                            .await?;
                    }
                    Some(Outgoing::Off(view)) => {
                        let sent = &mut views[view as usize];
                        sent.on = false;
                        if !sent.sid.is_empty() {
                            let sid = sent.sid.clone();
                            socket.send(Ask::Mute(signal::Mute { sid, muted: true })).await?;
                        }
                    }
                    Some(Outgoing::Described(target, kind, sdp)) => {
                        let description = signal::Description { kind: kind.into(), sdp, id: 0 };
                        let ask = match target {
                            signal::PUBLISHER => Ask::Offer(description),
                            _ => Ask::Answer(description),
                        };
                        socket.send(ask).await?;
                        described.insert(target);
                        for early in early.extract_if(.., |e| e.target == target) {
                            socket.send(Ask::Trickle(early)).await?;
                        }
                    }
                    Some(Outgoing::Candidate(target, candidate)) => {
                        let candidate = serde_json::to_string(&candidate)?;
                        let trickle = signal::Trickle { candidate, target };
                        if described.contains(&target) {
                            socket.send(Ask::Trickle(trickle)).await?;
                        } else {
                            early.push(trickle);
                        }
                    }
                    Some(Outgoing::Up) => {
                        *up = true;
                        if self.send && let Some(call) = self.call.upgrade() {
                            call.tell(Event::Connected);
                        }
                    }
                    Some(Outgoing::Down(which)) => {
                        return Ok(End::Lost(format!("the {which} connection failed")));
                    }
                }
            }
        }
    }

    fn update(&self, me: &str, people: Vec<signal::Participant>) {
        {
            let mut known = self.known.lock().unwrap();
            for person in people {
                if person.state == 3 {
                    known.people.remove(&person.sid);
                } else if person.sid != me {
                    known.people.insert(person.sid.clone(), person);
                }
            }
        }
        self.show_people();
    }

    /// Tells who is there and what of them can be seen.
    fn show_people(&self) {
        let Some(call) = self.call.upgrade() else {
            return;
        };
        let known = self.known.lock().unwrap();
        let mut people: Vec<Person> = known
            .people
            .values()
            .map(|p| {
                let picture = |source: i32| {
                    let track = p
                        .tracks
                        .iter()
                        .find(|t| t.kind == signal::PICTURE && t.source == source && !t.muted)?;
                    let mut lines = known.lines.iter();
                    let (mid, _) = lines.find(|(_, line)| line.track == track.sid)?;
                    Some(format!("{} {mid}", self.name))
                };
                let voice = p.tracks.iter().find(|t| t.source == signal::MICROPHONE);
                Person {
                    identity: p.identity.clone(),
                    muted: voice.is_none_or(|t| t.muted),
                    camera: picture(signal::CAMERA),
                    screen: picture(signal::SCREEN),
                }
            })
            .collect();
        drop(known);
        people.sort_by(|a, b| a.identity.cmp(&b.identity));
        call.set_people(&self.name, people);
    }

    fn speakers(&self, changed: Vec<signal::Speaker>) {
        let Some(call) = self.call.upgrade() else {
            return;
        };
        let known = self.known.lock().unwrap();
        let now = changed.iter().filter(|s| s.active);
        let who = now.filter_map(|s| Some(known.people.get(&s.sid)?.identity.clone()));
        let who = who.collect();
        drop(known);
        call.set_speaking(&self.name, who);
    }
}

fn reason(code: i32) -> String {
    match code {
        2 => "joined again elsewhere",
        4 => "removed from the call",
        5 | 10 => "the call is over",
        _ => "the call's server ended it",
    }
    .to_owned()
}

/// Which of an offer's lines carries whose track.
fn lines(sdp: &str) -> HashMap<String, Line> {
    let mut found = HashMap::new();
    for part in sdp.split("\nm=").skip(1) {
        let value = |key: &str| {
            let mut all = part.lines().filter_map(|l| l.trim_end().strip_prefix(key));
            all.next().map(str::to_owned)
        };
        let (Some(mid), Some(stream)) = (value("a=mid:"), value("a=msid:")) else {
            continue;
        };
        // Out of use: it may keep the name of whoever was there.
        if value("a=inactive").is_some() || value("a=recvonly").is_some() {
            continue;
        }
        // The sender, perhaps with what the tracks belong to; then the track.
        let mut words = stream.split_whitespace();
        let sender = words.next().unwrap_or_default();
        let sender = sender.split('|').next().unwrap_or_default().to_owned();
        let track = words.next().unwrap_or_default().to_owned();
        found.insert(mid, Line { sender, track });
    }
    found
}

/// One of the two connections. It takes everything of its own out of the
/// pipeline when it goes.
struct Connection {
    bin: gst::Bin,
    webrtc: gst::Element,
    out: mpsc::UnboundedSender<Outgoing>,
    pipeline: gst::Pipeline,
    voice: Mutex<Option<(gst::Element, gst::Pad)>>,
    lenses: Mutex<Vec<Arc<Mutex<Option<Lens>>>>>,
    /// What came out to be heard: places in the mixer.
    heard: Arc<Mutex<Vec<gst::Pad>>>,
    mixer: gst::Element,
}

impl Connection {
    fn new(
        call: &Arc<Call>,
        link: &Link,
        target: i32,
        servers: &[signal::IceServer],
    ) -> anyhow::Result<Self> {
        let webrtc = gst::ElementFactory::make("webrtcbin")
            .property_from_str("bundle-policy", "max-bundle")
            .property("latency", PATIENCE)
            .build()
            .context("GStreamer has no webrtcbin")?;
        for server in servers {
            for url in &server.urls {
                add_ice_server(&webrtc, url, &server.username, &server.credential);
            }
        }
        let bin = gst::Bin::with_name(&format!("{BIN}{}", rand()));
        bin.add(&webrtc)?;
        let out = link.out.clone();
        webrtc.connect("on-ice-candidate", false, move |values| {
            let line = values[1].get::<u32>().ok()?;
            let candidate = values[2].get::<String>().ok().filter(|c| !c.is_empty())?;
            let candidate = Candidate {
                candidate,
                sdp_mid: None,
                sdp_m_line_index: Some(line),
            };
            let _ = out.send(Outgoing::Candidate(target, candidate));
            None
        });
        let out = link.out.clone();
        // Only what's sent has to work for the user to be in the call: nobody
        // else may be there yet to receive from.
        let which = if target == signal::PUBLISHER {
            "outgoing"
        } else {
            "incoming"
        };
        webrtc.connect_notify(Some("connection-state"), move |webrtc, _| {
            use gst_webrtc::WebRTCPeerConnectionState as State;
            match webrtc.property::<State>("connection-state") {
                State::Connected if target == signal::PUBLISHER => {
                    let _ = out.send(Outgoing::Up);
                }
                State::Failed => {
                    let _ = out.send(Outgoing::Down(which));
                }
                _ => {}
            }
        });
        // By default it reports, and asks for what's missing, only every five
        // seconds: too long to look at a picture that stands still.
        let sessions = webrtc
            .downcast_ref::<gst::Bin>()
            .and_then(|b| b.by_name("rtpbin"));
        if let Some(sessions) = sessions {
            sessions.connect("on-new-ssrc", false, |values| {
                let sessions = values[0].get::<gst::Element>().ok()?;
                let id = values[1].get::<u32>().ok()?;
                let session = sessions
                    .emit_by_name::<Option<gst::glib::Object>>("get-internal-session", &[&id])?;
                session.set_property("rtcp-min-interval", 300_000_000_u64);
                None
            });
        }
        let heard: Arc<Mutex<Vec<gst::Pad>>> = Arc::default();
        if target == signal::SUBSCRIBER {
            // Of what's offered, only what can be played: sound also comes in
            // a doubled form.
            webrtc.connect("on-new-transceiver", false, |values| {
                let new = values[1].get::<gst_webrtc::WebRTCRTPTransceiver>().ok()?;
                let caps = match new.property::<gst_webrtc::WebRTCKind>("kind") {
                    gst_webrtc::WebRTCKind::Audio => OPUS,
                    gst_webrtc::WebRTCKind::Video => VP8,
                    _ => return None,
                };
                if let Ok(caps) = caps.parse::<gst::Caps>() {
                    new.set_property("codec-preferences", caps);
                }
                if new.has_property("do-nack") {
                    new.set_property("do-nack", true);
                }
                None
            });
            let receiving = Receiving {
                call: Arc::downgrade(call),
                name: link.name.clone(),
                known: link.known.clone(),
                keys: call.keys.clone(),
                screen: call.media.screen.clone(),
                bin: bin.downgrade(),
                mixer: call.mixer.clone(),
                heard: heard.clone(),
            };
            webrtc.connect_pad_added(move |_, pad| {
                if pad.direction() == gst::PadDirection::Src
                    && let Err(e) = receiving.add(pad)
                {
                    tracing::warn!("can't play something in a call: {e:#}");
                }
            });
        } else {
            let out = link.out.clone();
            webrtc.connect("on-negotiation-needed", false, move |values| {
                let webrtc = values[0].get::<gst::Element>().ok()?;
                describe(&webrtc, target, &out);
                None
            });
        }
        call.pipeline.add(&bin)?;
        bin.sync_state_with_parent()?;
        Ok(Self {
            bin,
            webrtc,
            out: link.out.clone(),
            pipeline: call.pipeline.clone(),
            voice: Mutex::default(),
            lenses: Mutex::default(),
            heard,
            mixer: call.mixer.clone(),
        })
    }

    /// Sends the microphone's sound.
    fn add_voice(&self, call: &Arc<Call>) -> anyhow::Result<String> {
        let encoding = gst::parse::bin_from_description(
            &format!(
                "queue max-size-time=500000000 leaky=downstream \
                 ! level post-messages=false audio-level-meta=true ! opusenc name=encoder bitrate=32000 audio-type=voice inband-fec=true \
                   packet-loss-percentage=10 \
                 ! rtpopuspay name=packets pt={OPUS_PAYLOAD} mtu=1200 \
                 ! capsfilter caps=\"{OPUS},payload={OPUS_PAYLOAD}\""
            ),
            true,
        )?;
        // Sent with each packet, for all to read on the way: servers tell by it
        // who is speaking.
        let loudness = gst::ElementFactory::make("rtphdrextclientaudiolevel").build();
        if let Some(loudness) = loudness.ok().and_downcast::<gst_rtp::RTPHeaderExtension>() {
            loudness.set_id(1);
            let packets = encoding.by_name("packets").context("no such part")?;
            packets.emit_by_name::<()>("add-extension", &[&loudness]);
        }
        let coded = encoding.by_name("encoder").context("no such part")?;
        let coded = coded.static_pad("src").context("no such part")?;
        let keys = call.keys.clone();
        change_frames(&coded, move |frame, _| keys.encrypt(frame, OPEN_SOUND));
        self.bin.add(&encoding)?;
        let name = self.send(&encoding.static_pad("src").context("no such part")?)?;
        let sink = encoding.static_pad("sink").context("no such part")?;
        let inlet = gst::GhostPad::with_target(&sink)?;
        inlet.set_active(true)?;
        self.bin.add_pad(&inlet)?;
        encoding.sync_state_with_parent()?;
        let tap = call.voice.request_pad_simple("src_%u").context("no tap")?;
        tap.link(&inlet)?;
        *self.voice.lock().unwrap() = Some((call.voice.clone(), tap));
        Ok(name)
    }

    /// Sends a picture, as it comes. Returns its name.
    fn add_lens(&self, call: &Arc<Call>, view: View) -> anyhow::Result<String> {
        let ssrc = rand();
        let caps: gst::Caps = format!(
            "{VP8},payload={VP8_PAYLOAD},ssrc=(uint){ssrc},rtcp-fb-nack-pli=(boolean)true,rtcp-fb-nack=(boolean)true"
        )
        .parse()?;
        let source = gst_app::AppSrc::builder()
            .caps(&caps)
            .format(gst::Format::Time)
            .is_live(true)
            .do_timestamp(true)
            // By default it can't wait at all, which upsets the timing of the
            // whole call: sound that comes in is too late then.
            .min_latency(0)
            .max_latency(1_000_000_000)
            .max_bytes(2_000_000)
            .leaky_type(gst_app::AppLeakyType::Downstream)
            .build();
        let pad = source.static_pad("src").context("no such part")?;
        // Someone new, or someone who missed something, needs a whole picture.
        let weak = Arc::downgrade(call);
        pad.add_probe(gst::PadProbeType::EVENT_UPSTREAM, move |_, info| {
            if let Some(event) = info.event()
                && event
                    .structure()
                    .is_some_and(|s| s.name() == "GstForceKeyUnit")
                && let Some(call) = weak.upgrade()
            {
                call.whole_picture(view);
            }
            gst::PadProbeReturn::Ok
        });
        self.bin.add(&source)?;
        let name = self.send(&pad)?;
        source.sync_state_with_parent()?;
        *call.lens(view).lock().unwrap() = Some(Lens {
            source,
            packets: Packets::new(VP8_PAYLOAD, ssrc),
            began: Instant::now(),
        });
        self.lenses.lock().unwrap().push(call.lens(view).clone());
        call.whole_picture(view);
        Ok(name)
    }

    /// Returns the name that it has in what's told to the server.
    fn send(&self, from: &gst::Pad) -> anyhow::Result<String> {
        let to = self.webrtc.request_pad_simple("sink_%u");
        let to = to.context("webrtcbin takes no more")?;
        from.link(&to)?;
        let transceiver = to.property::<gst_webrtc::WebRTCRTPTransceiver>("transceiver");
        transceiver.set_property(
            "direction",
            gst_webrtc::WebRTCRTPTransceiverDirection::Sendonly,
        );
        if transceiver.has_property("do-nack") {
            transceiver.set_property("do-nack", true);
        }
        Ok(transceiver.name().into())
    }

    /// Takes an offer of things to receive, and answers.
    fn offered(&self, sdp: &str) -> anyhow::Result<()> {
        let weak = self.webrtc.downgrade();
        let out = self.out.clone();
        let done = gst::Promise::with_change_func(move |_| {
            if let Some(webrtc) = weak.upgrade() {
                describe(&webrtc, signal::SUBSCRIBER, &out);
            }
        });
        self.set_remote(gst_webrtc::WebRTCSDPType::Offer, sdp, Some(&done))
    }

    fn answered(&self, sdp: &str) -> anyhow::Result<()> {
        self.set_remote(gst_webrtc::WebRTCSDPType::Answer, sdp, None)
    }

    fn set_remote(
        &self,
        kind: gst_webrtc::WebRTCSDPType,
        sdp: &str,
        done: Option<&gst::Promise>,
    ) -> anyhow::Result<()> {
        let sdp = gst_sdp::SDPMessage::parse_buffer(sdp.as_bytes())
            .map_err(|_| anyhow!("the call's server makes no sense"))?;
        let description = gst_webrtc::WebRTCSessionDescription::new(kind, sdp);
        self.webrtc
            .emit_by_name::<()>("set-remote-description", &[&description, &done]);
        Ok(())
    }

    fn reachable(&self, candidate: &Candidate) {
        let line = candidate.sdp_m_line_index.unwrap_or(0);
        if !candidate.candidate.is_empty() {
            self.webrtc
                .emit_by_name::<()>("add-ice-candidate", &[&line, &candidate.candidate]);
        }
    }
}

impl Connection {
    /// Takes everything out of the pipeline.
    async fn close(self) {
        let voice = self.voice.lock().unwrap().take();
        for lens in self.lenses.lock().unwrap().drain(..) {
            lens.lock().unwrap().take();
        }
        let heard = std::mem::take(&mut *self.heard.lock().unwrap());
        let (bin, pipeline, mixer) = (self.bin.clone(), self.pipeline.clone(), self.mixer.clone());
        // Stopping waits for its threads.
        let stopping = tokio::task::spawn_blocking(move || {
            if let Some((tee, tap)) = voice {
                if let Some(peer) = tap.peer() {
                    let _ = tap.unlink(&peer);
                }
                tee.release_request_pad(&tap);
            }
            // First: what plays may be waiting for its turn there.
            for place in heard {
                if let Some(peer) = place.peer() {
                    let _ = peer.unlink(&place);
                }
                mixer.release_request_pad(&place);
            }
            if let Err(e) = bin.set_state(gst::State::Null) {
                tracing::warn!("a call's connection doesn't stop: {e}");
            }
            let _ = pipeline.remove(&bin);
        });
        let _ = stopping.await;
    }
}

/// Makes an offer to send by, or an answer to receive by, and passes it on.
fn describe(webrtc: &gst::Element, target: i32, out: &mpsc::UnboundedSender<Outgoing>) {
    let (what, kind) = match target {
        signal::PUBLISHER => ("create-offer", "offer"),
        _ => ("create-answer", "answer"),
    };
    let (weak, out) = (webrtc.downgrade(), out.clone());
    let done = gst::Promise::with_change_func(move |reply| {
        let Some(webrtc) = weak.upgrade() else { return };
        let made = reply.ok().flatten();
        let made = made.and_then(|s| s.get::<gst_webrtc::WebRTCSessionDescription>(kind).ok());
        let Some(made) = made else {
            tracing::warn!("no {kind} was made for a call");
            let _ = out.send(Outgoing::Down("media"));
            return;
        };
        let sdp = made.sdp().as_text().unwrap_or_default();
        // It asks as soon as it's there, before anything is to be sent.
        if target == signal::PUBLISHER && !sdp.contains("\nm=") {
            return;
        }
        // Only then can it take the answer.
        let out = out.clone();
        let set = gst::Promise::with_change_func(move |_| {
            let _ = out.send(Outgoing::Described(target, kind, sdp));
        });
        webrtc.emit_by_name::<()>("set-local-description", &[&made, &set]);
    });
    webrtc.emit_by_name::<()>(what, &[&None::<gst::Structure>, &done]);
}

/// Tells webrtcbin of a server that helps to get through.
fn add_ice_server(webrtc: &gst::Element, url: &str, user: &str, password: &str) {
    let Some((kind, place)) = url.split_once(':') else {
        return;
    };
    match kind {
        "stun" => webrtc.set_property("stun-server", format!("stun://{place}")),
        "turn" | "turns" => {
            let (user, password) = (escaped(user), escaped(password));
            let url = format!("{kind}://{user}:{password}@{place}");
            let _ = webrtc.emit_by_name::<bool>("add-turn-server", &[&url]);
        }
        _ => {}
    }
}

fn escaped(text: &str) -> String {
    let bytes = text.bytes().map(|b| match b {
        b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
            char::from(b).to_string()
        }
        _ => format!("%{b:02X}"),
    });
    bytes.collect()
}

fn rand() -> u32 {
    use aws_lc_rs::rand::SecureRandom;
    let mut bytes = [0; 4];
    let _ = aws_lc_rs::rand::SystemRandom::new().fill(&mut bytes);
    u32::from_be_bytes(bytes)
}

/// Puts something else in place of each frame that leaves by `pad`, or
/// nothing. `change` is also told if something before it is missing.
fn change_frames(
    pad: &gst::Pad,
    change: impl Fn(&[u8], bool) -> Option<Vec<u8>> + Send + Sync + 'static,
) {
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        let Some(buffer) = info.buffer() else {
            return gst::PadProbeReturn::Ok;
        };
        let gap = buffer.flags().contains(gst::BufferFlags::DISCONT);
        let changed = buffer
            .map_readable()
            .ok()
            .and_then(|frame| change(&frame, gap));
        let Some(changed) = changed else {
            return gst::PadProbeReturn::Drop;
        };
        let mut new = gst::Buffer::from_mut_slice(changed);
        let rest = gst::BufferCopyFlags::FLAGS
            | gst::BufferCopyFlags::TIMESTAMPS
            | gst::BufferCopyFlags::META;
        if let Some(new) = new.get_mut() {
            let _ = buffer.copy_into(new, rest, ..);
        }
        info.data = Some(gst::PadProbeData::Buffer(new));
        gst::PadProbeReturn::Ok
    });
}

/// What it takes to play what arrives.
struct Receiving {
    call: Weak<Call>,
    name: String,
    known: Arc<Mutex<Known>>,
    keys: Arc<Keys>,
    screen: String,
    bin: gst::glib::WeakRef<gst::Bin>,
    mixer: gst::Element,
    heard: Arc<Mutex<Vec<gst::Pad>>>,
}

impl Receiving {
    fn add(&self, pad: &gst::Pad) -> anyhow::Result<()> {
        let transceiver = pad.property::<gst_webrtc::WebRTCRTPTransceiver>("transceiver");
        let mid = transceiver.property::<Option<String>>("mid");
        let mid = mid.context("a line without a name")?;
        let bin = self.bin.upgrade().context("hung up")?;
        let caps = pad.current_caps().or_else(|| Some(pad.query_caps(None)));
        let video = caps
            .as_ref()
            .and_then(|c| c.structure(0)?.get::<&str>("media").ok())
            .is_some_and(|media| media == "video");
        let described = if video {
            format!(
                "rtpvp8depay name=depay \
                 ! vp8dec threads=2 \
                 ! queue max-size-buffers=0 max-size-bytes=0 max-size-time=400000000 leaky=downstream \
                 ! videoconvert ! {}",
                self.screen
            )
        } else {
            "rtpopusdepay name=depay ! opusdec plc=true use-inband-fec=true ! audioconvert \
             ! audioresample ! audio/x-raw,rate=48000,channels=2 \
             ! queue max-size-time=200000000 leaky=downstream"
                .to_owned()
        };
        let playing = gst::parse::bin_from_description(&described, true)?;
        let depay = playing.by_name("depay").context("no such part")?;
        let frames = depay.static_pad("src").context("no such part")?;
        self.open(&depay, &frames, mid.clone(), video);
        bin.add(&playing)?;
        if video {
            let element = playing.by_name("video").context("no such part")?;
            if let Some(call) = self.call.upgrade() {
                call.tell(Event::Picture(format!("{} {mid}", self.name), element));
            }
        } else {
            let out = playing.static_pad("src").context("no such part")?;
            let outlet = gst::GhostPad::builder_with_target(&out)?
                .name(format!("heard{mid}"))
                .build();
            outlet.set_active(true)?;
            bin.add_pad(&outlet)?;
            let place = self.mixer.request_pad_simple("sink_%u");
            let place = place.context("no place in the mixer")?;
            outlet.link(&place)?;
            self.heard.lock().unwrap().push(place);
        }
        playing.sync_state_with_parent()?;
        let into = playing.static_pad("sink").context("no such part")?;
        pad.link(&into)?;
        Ok(())
    }

    /// Decrypts frames with the key of whoever's they are at the time.
    fn open(&self, depay: &gst::Element, frames: &gst::Pad, mid: String, video: bool) {
        let (known, keys) = (self.known.clone(), self.keys.clone());
        let read = move |frame: &[u8]| {
            let sender = {
                let known = known.lock().unwrap();
                let line = known.lines.get(&mid)?;
                known.people.get(&line.sender)?.identity.clone()
            };
            let open = match video {
                true => frame::open_picture(frame),
                false => OPEN_SOUND,
            };
            keys.decrypt(&sender, frame, open)
        };
        if !video {
            change_frames(frames, move |frame, _| read(frame));
            return;
        }
        // Pictures build on each other: after a gap, only a whole one will do.
        let gap = Mutex::new((true, None::<Instant>));
        let weak = depay
            .static_pad("sink")
            .map(|p| p.downgrade())
            .unwrap_or_default();
        change_frames(frames, move |frame, missing| {
            let read = read(frame);
            let mut gap = gap.lock().unwrap();
            if read.is_none() || (missing && !frame::stands_alone(frame)) {
                gap.0 = true;
            } else if frame::stands_alone(frame) {
                gap.0 = false;
            }
            if !gap.0 {
                return read;
            }
            if gap
                .1
                .is_none_or(|t| t.elapsed() > Duration::from_millis(700))
            {
                gap.1 = Some(Instant::now());
                drop(gap);
                if let Some(pad) = weak.upgrade() {
                    let ask = gst::Structure::builder("GstForceKeyUnit")
                        .field("all-headers", false)
                        .build();
                    pad.push_event(gst::event::CustomUpstream::new(ask));
                }
            }
            None
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whose_line() {
        let sdp = "v=0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=mid:0\r\n\
                   m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:1\r\na=msid:PA_ann|camera TR_one\r\na=sendonly\r\n\
                   m=video 9 UDP/TLS/RTP/SAVPF 96\r\na=mid:2\r\na=msid:PA_ben TR_two\r\na=inactive\r\n";
        let found = lines(sdp);
        assert_eq!(found.len(), 1);
        let line = &found["1"];
        assert_eq!((&*line.sender, &*line.track), ("PA_ann", "TR_one"));
    }

    #[test]
    fn escapes() {
        assert_eq!(escaped("12:@a/b="), "12%3A%40a%2Fb%3D");
    }
}
