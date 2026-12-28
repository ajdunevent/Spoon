//! Two people in a call on a real server. Needs `livekit-server --dev`, whose
//! address is in SPOON_TEST_LIVEKIT; without that, nothing is tested.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use spoon_call::gst::prelude::*;
use spoon_call::{Call, Event, Media, View, gst};

/// As the server's settings for development have it.
fn token(identity: &str, room: &str) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let now = now.unwrap().as_secs();
    let part = |text: String| BASE64_URL_SAFE_NO_PAD.encode(text);
    let head = part(r#"{"alg":"HS256","typ":"JWT"}"#.into());
    let body = part(format!(
        r#"{{"iss":"devkey","sub":"{identity}","nbf":{},"exp":{},"video":{{"room":"{room}","roomJoin":true,"canPublish":true,"canSubscribe":true}}}}"#,
        now - 10,
        now + 600
    ));
    let key = aws_lc_rs::hmac::Key::new(aws_lc_rs::hmac::HMAC_SHA256, b"secret");
    let signed = aws_lc_rs::hmac::sign(&key, format!("{head}.{body}").as_bytes());
    format!(
        "{head}.{body}.{}",
        BASE64_URL_SAFE_NO_PAD.encode(signed.as_ref())
    )
}

#[derive(Default)]
struct Seen {
    events: Vec<Event>,
    /// Pictures that came through.
    pictures: usize,
}

struct Camera(gst::Pipeline);

impl Drop for Camera {
    fn drop(&mut self) {
        self.0.set_state(gst::State::Null).unwrap();
    }
}

struct Side {
    call: Arc<Call>,
    seen: Arc<Mutex<Seen>>,
}

fn side(url: &str, room: &str, name: &str, encrypted: bool) -> Side {
    let seen: Arc<Mutex<Seen>> = Arc::default();
    let (s, n) = (seen.clone(), name.to_owned());
    let media = Media {
        // Of the same pitch, two could cancel each other out.
        microphone: format!(
            "audiotestsrc is-live=true wave=sine volume=0.5 freq={}",
            300 + 90 * (usize::from(name.as_bytes()[0]) % 7)
        ),
        speaker: "fakesink sync=true".into(),
        screen: "fakesink name=video sync=true signal-handoffs=true".into(),
    };
    let handle = tokio::runtime::Handle::current();
    let call = Call::new(media, encrypted, false, handle, move |event| {
        if let Event::Picture(_, sink) = &event {
            let s = s.clone();
            sink.connect("handoff", false, move |values| {
                let buffer = values[1].get::<gst::Buffer>().unwrap();
                assert!(buffer.size() > 1000);
                s.lock().unwrap().pictures += 1;
                None
            });
        }
        tracing::debug!("{n}: {event:?}");
        s.lock().unwrap().events.push(event);
    })
    .unwrap();
    call.connect("here", url, &token(name, room), true);
    Side { call, seen }
}

async fn wait(what: &str, limit: u64, is: impl Fn() -> bool) {
    let since = Instant::now();
    while !is() {
        assert!(since.elapsed() < Duration::from_secs(limit), "no {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    eprintln!("{what}: {:?}", since.elapsed());
}

impl Side {
    fn people(&self) -> Vec<spoon_call::Person> {
        let seen = self.seen.lock().unwrap();
        let mut all = seen.events.iter().rev();
        all.find_map(|e| match e {
            Event::People(p) => Some(p.clone()),
            _ => None,
        })
        .unwrap_or_default()
    }

    fn connected(&self) -> bool {
        let seen = self.seen.lock().unwrap();
        seen.events.iter().any(|e| matches!(e, Event::Connected))
    }

    fn pictures(&self) -> usize {
        self.seen.lock().unwrap().pictures
    }

    fn speaking(&self) -> HashSet<String> {
        let seen = self.seen.lock().unwrap();
        let mut all = seen.events.iter().rev();
        all.find_map(|e| match e {
            Event::Speaking(p) => Some(p.iter().cloned().collect()),
            _ => None,
        })
        .unwrap_or_default()
    }

    fn camera(&self) -> Camera {
        self.show(View::Camera)
    }

    fn show(&self, view: View) -> Camera {
        let source = "videotestsrc is-live=true pattern=ball ! video/x-raw,width=640,height=480,framerate=30/1";
        let described = format!("{source} ! tee name=t {}", spoon_call::branch("t", view));
        let pipeline = gst::parse::launch(&described).unwrap();
        let pipeline = pipeline.downcast::<gst::Pipeline>().unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        self.call.show(view, &pipeline).unwrap();
        Camera(pipeline)
    }

    /// How loud what's heard is just now.
    fn loudness(&self) -> f64 {
        self.call.loudness()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sound_and_picture() {
    let _ = tracing_subscriber::fmt::try_init();
    let Ok(url) = std::env::var("SPOON_TEST_LIVEKIT") else {
        return;
    };
    for encrypted in [false, true] {
        let room = format!("room{encrypted}{}", std::process::id());
        let ann = side(&url, &room, "ann", encrypted);
        let ben = side(&url, &room, "ben", encrypted);
        wait("connection", 15, || ann.connected() && ben.connected()).await;
        wait("each other", 5, || {
            ann.people().len() == 1 && ben.people().len() == 1
        })
        .await;
        assert_eq!(ann.people()[0].identity, "ben");
        if encrypted {
            tokio::time::sleep(Duration::from_secs(2)).await;
            assert!(ann.loudness() < -80.0, "heard without a key");
            for (me, name, other, secret) in [(&ann, "ann", &ben, 1), (&ben, "ben", &ann, 2)] {
                me.call.set_own_key(0, &[secret; 32]);
                other.call.set_key(name, 0, &[secret; 32]);
            }
        }
        wait("sound", 10, || {
            ann.loudness() > -20.0 && ben.loudness() > -20.0
        })
        .await;
        wait("speaking", 5, || ann.speaking().contains("ben")).await;

        // Only one of them has a camera on, and then off and on again.
        let first = ann.camera();
        wait("picture", 15, || ben.pictures() > 20).await;
        assert!(ben.people()[0].camera.is_some());
        assert_eq!(ann.pictures(), 0);
        ann.call.hide(View::Camera);
        drop(first);
        wait("no picture", 5, || ben.people()[0].camera.is_none()).await;
        let before = ben.pictures();
        let _second = ann.camera();
        wait("picture again", 10, || {
            ben.people()[0].camera.is_some() && ben.pictures() > before + 20
        })
        .await;

        // The screen beside it, as something of its own.
        let screen = ann.show(View::Screen);
        wait("screen", 15, || {
            let ann = &ben.people()[0];
            ann.screen.is_some() && ann.camera.is_some() && ann.screen != ann.camera
        })
        .await;
        let before = ben.pictures();
        wait("both", 10, || ben.pictures() > before + 40).await;
        ann.call.hide(View::Screen);
        drop(screen);
        wait("only the camera", 5, || {
            let ann = &ben.people()[0];
            ann.screen.is_none() && ann.camera.is_some()
        })
        .await;

        ann.call.set_muted(true);
        wait("muted", 5, || {
            ben.people()[0].muted && ben.loudness() < -80.0
        })
        .await;
        ann.call.set_muted(false);
        wait("not muted", 5, || {
            !ben.people()[0].muted && ben.loudness() > -20.0
        })
        .await;

        // Another microphone, one that fails, and the first again after that.
        let silent = "audiotestsrc is-live=true wave=silence";
        ann.call.set_microphone(silent).unwrap();
        wait("another microphone", 5, || ben.loudness() < -80.0).await;
        assert!(!ben.people()[0].muted);
        assert!(
            ann.call
                .set_microphone("filesrc location=/nowhere")
                .is_err()
        );
        wait("the first microphone", 5, || ben.loudness() > -20.0).await;

        // One that breaks down later.
        let brief = "audiotestsrc is-live=true wave=silence ! identity error-after=100";
        ann.call.set_microphone(brief).unwrap();
        wait("a broken one", 10, || {
            let seen = ann.seen.lock().unwrap();
            let lost = |e: &Event| matches!(e, Event::MicrophoneLost);
            seen.events.iter().any(lost)
        })
        .await;
        wait("the first once more", 5, || ben.loudness() > -20.0).await;

        // As long as asked for, nothing gets lost.
        let long = std::env::var("SPOON_TEST_LONG").ok();
        for _ in 0..long.and_then(|l| l.parse().ok()).unwrap_or(1) {
            tokio::time::sleep(Duration::from_secs(1)).await;
            for side in [&ann, &ben] {
                let seen = side.seen.lock().unwrap();
                let lost = |e: &Event| matches!(e, Event::Reconnecting);
                assert!(!seen.events.iter().any(lost), "lost the connection");
            }
        }

        // Someone who comes later gets sound and picture too.
        let cat = side(&url, &room, "cat", encrypted);
        if encrypted {
            cat.call.set_own_key(0, &[3; 32]);
            cat.call.set_key("ann", 0, &[1; 32]);
            cat.call.set_key("ben", 0, &[2; 32]);
        }
        wait("third", 15, || {
            cat.pictures() > 20 && cat.people().len() == 2
        })
        .await;
        wait("third's sound", 5, || cat.loudness() > -20.0).await;
        let since = Instant::now();
        cat.call.hang_up();
        // It's called where the window is drawn.
        assert!(
            since.elapsed() < Duration::from_millis(50),
            "{:?}",
            since.elapsed()
        );
        wait("third gone", 5, || ann.people().len() == 1).await;

        // A new key, as when someone has left.
        if encrypted {
            ben.call.set_key("ann", 1, &[9; 32]);
            ann.call.set_own_key(1, &[9; 32]);
            let before = ben.pictures();
            wait("picture with a new key", 5, || ben.pictures() > before + 40).await;
        }
        ben.call.hang_up();
        wait("alone", 5, || ann.people().is_empty()).await;
        ann.call.hang_up();
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}
