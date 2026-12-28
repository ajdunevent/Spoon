//! What is said to a LiveKit server, and what it says: the part of its
//! protocol that Spoon uses, over a web socket.

use std::sync::Arc;

use anyhow::Context;
use futures_util::{SinkExt, StreamExt};
use prost::Message as _;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};

/// New enough for clean goodbyes, too old to expect data channels.
const PROTOCOL: u32 = 15;

pub const PUBLISHER: i32 = 0;
pub const SUBSCRIBER: i32 = 1;

pub const SOUND: i32 = 0;
pub const PICTURE: i32 = 1;

pub const CAMERA: i32 = 1;
pub const MICROPHONE: i32 = 2;
pub const SCREEN: i32 = 3;

/// Encrypted as in `frame.rs`.
pub const GCM: i32 = 1;

#[derive(Clone, PartialEq, prost::Message)]
pub struct Request {
    #[prost(oneof = "Ask", tags = "1, 2, 3, 4, 5, 7, 8, 14, 16")]
    pub message: Option<Ask>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub enum Ask {
    #[prost(message, tag = "1")]
    Offer(Description),
    #[prost(message, tag = "2")]
    Answer(Description),
    #[prost(message, tag = "3")]
    Trickle(Trickle),
    #[prost(message, tag = "4")]
    AddTrack(AddTrack),
    #[prost(message, tag = "5")]
    Mute(Mute),
    #[prost(message, tag = "7")]
    TrackSettings(TrackSettings),
    #[prost(message, tag = "8")]
    Leave(Leave),
    #[prost(int64, tag = "14")]
    OldPing(i64),
    #[prost(message, tag = "16")]
    Ping(Ping),
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Response {
    #[prost(oneof = "Tell", tags = "1, 2, 3, 4, 5, 6, 8, 9, 10, 16")]
    pub message: Option<Tell>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub enum Tell {
    #[prost(message, tag = "1")]
    Join(Join),
    #[prost(message, tag = "2")]
    Answer(Description),
    #[prost(message, tag = "3")]
    Offer(Description),
    #[prost(message, tag = "4")]
    Trickle(Trickle),
    #[prost(message, tag = "5")]
    Update(Update),
    #[prost(message, tag = "6")]
    Published(Published),
    #[prost(message, tag = "8")]
    Leave(Leave),
    #[prost(message, tag = "9")]
    Mute(Mute),
    #[prost(message, tag = "10")]
    Speakers(Speakers),
    #[prost(string, tag = "16")]
    Token(String),
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Description {
    /// `offer` or `answer`.
    #[prost(string, tag = "1")]
    pub kind: String,
    #[prost(string, tag = "2")]
    pub sdp: String,
    /// To match an answer to its offer; 0 for not saying.
    #[prost(uint32, tag = "3")]
    pub id: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Trickle {
    /// As a browser writes a candidate, in JSON.
    #[prost(string, tag = "1")]
    pub candidate: String,
    #[prost(int32, tag = "2")]
    pub target: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct AddTrack {
    #[prost(string, tag = "1")]
    pub cid: String,
    #[prost(string, tag = "2")]
    pub name: String,
    #[prost(int32, tag = "3")]
    pub kind: i32,
    #[prost(uint32, tag = "4")]
    pub width: u32,
    #[prost(uint32, tag = "5")]
    pub height: u32,
    #[prost(bool, tag = "6")]
    pub muted: bool,
    #[prost(int32, tag = "8")]
    pub source: i32,
    #[prost(message, repeated, tag = "9")]
    pub layers: Vec<Layer>,
    #[prost(bool, tag = "13")]
    pub disable_red: bool,
    #[prost(int32, tag = "14")]
    pub encryption: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Layer {
    #[prost(int32, tag = "1")]
    pub quality: i32,
    #[prost(uint32, tag = "2")]
    pub width: u32,
    #[prost(uint32, tag = "3")]
    pub height: u32,
    #[prost(uint32, tag = "4")]
    pub bitrate: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Mute {
    #[prost(string, tag = "1")]
    pub sid: String,
    #[prost(bool, tag = "2")]
    pub muted: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct TrackSettings {
    #[prost(string, repeated, tag = "1")]
    pub sids: Vec<String>,
    #[prost(uint32, tag = "5")]
    pub width: u32,
    #[prost(uint32, tag = "6")]
    pub height: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Leave {
    #[prost(bool, tag = "1")]
    pub can_reconnect: bool,
    #[prost(int32, tag = "2")]
    pub reason: i32,
    /// 0: leave, 1: resume, 2: start over.
    #[prost(int32, tag = "3")]
    pub action: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Ping {
    #[prost(int64, tag = "1")]
    pub timestamp: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Join {
    #[prost(message, optional, tag = "2")]
    pub me: Option<Participant>,
    #[prost(message, repeated, tag = "3")]
    pub others: Vec<Participant>,
    #[prost(message, repeated, tag = "5")]
    pub ice_servers: Vec<IceServer>,
    /// In seconds.
    #[prost(int32, tag = "10")]
    pub ping_timeout: i32,
    #[prost(int32, tag = "11")]
    pub ping_interval: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Update {
    #[prost(message, repeated, tag = "1")]
    pub participants: Vec<Participant>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Participant {
    #[prost(string, tag = "1")]
    pub sid: String,
    #[prost(string, tag = "2")]
    pub identity: String,
    /// 3 for gone.
    #[prost(int32, tag = "3")]
    pub state: i32,
    #[prost(message, repeated, tag = "4")]
    pub tracks: Vec<Track>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Track {
    #[prost(string, tag = "1")]
    pub sid: String,
    #[prost(int32, tag = "2")]
    pub kind: i32,
    #[prost(bool, tag = "4")]
    pub muted: bool,
    #[prost(uint32, tag = "5")]
    pub width: u32,
    #[prost(uint32, tag = "6")]
    pub height: u32,
    #[prost(int32, tag = "9")]
    pub source: i32,
    #[prost(string, tag = "11")]
    pub mime: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Published {
    #[prost(string, tag = "1")]
    pub cid: String,
    #[prost(message, optional, tag = "2")]
    pub track: Option<Track>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Speakers {
    #[prost(message, repeated, tag = "1")]
    pub speakers: Vec<Speaker>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Speaker {
    #[prost(string, tag = "1")]
    pub sid: String,
    #[prost(bool, tag = "3")]
    pub active: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct IceServer {
    #[prost(string, repeated, tag = "1")]
    pub urls: Vec<String>,
    #[prost(string, tag = "2")]
    pub username: String,
    #[prost(string, tag = "3")]
    pub credential: String,
}

pub struct Socket(WebSocketStream<MaybeTlsStream<TcpStream>>);

impl Socket {
    /// `url`: the server's, as `wss://example.org` or with a path.
    pub async fn connect(url: &str, token: &str) -> anyhow::Result<Self> {
        let base = url.trim_end_matches('/');
        // Some give the address for a browser.
        let base = match base.split_once("://") {
            Some(("https", rest)) => format!("wss://{rest}"),
            Some(("http", rest)) => format!("ws://{rest}"),
            _ => base.to_owned(),
        };
        // A token has only letters, digits, dots, dashes and underscores.
        let address = format!(
            "{base}/rtc?access_token={token}&protocol={PROTOCOL}&sdk=rust&auto_subscribe=1&adaptive_stream=0"
        );
        let connector = address.starts_with("wss:").then(tls).transpose()?;
        let connecting =
            tokio_tungstenite::connect_async_tls_with_config(address, None, true, connector);
        let limit = std::time::Duration::from_secs(15);
        let (socket, _) = tokio::time::timeout(limit, connecting)
            .await
            .context("the call's server doesn't answer")??;
        Ok(Self(socket))
    }

    pub async fn send(&mut self, ask: Ask) -> anyhow::Result<()> {
        let request = Request { message: Some(ask) };
        let bytes = request.encode_to_vec();
        Ok(self.0.send(Message::Binary(bytes.into())).await?)
    }

    /// None once it's closed. `Some(Ok(None))` is something of no use here, or
    /// newer than Spoon knows, but a sign of life: when nothing happens, all
    /// there is are answers to [`Ask::Ping`]. Dropping this halfway loses nothing.
    pub async fn next(&mut self) -> Option<anyhow::Result<Option<Tell>>> {
        loop {
            match self.0.next().await? {
                Ok(Message::Binary(bytes)) => match Response::decode(&*bytes) {
                    Ok(response) => return Some(Ok(response.message)),
                    Err(e) => return Some(Err(e.into())),
                },
                Ok(Message::Close(_)) => return None,
                Ok(_) => {}
                Err(e) => return Some(Err(e.into())),
            }
        }
    }

    pub async fn close(mut self) {
        let limit = std::time::Duration::from_secs(1);
        let _ = tokio::time::timeout(limit, self.0.close(None)).await;
    }
}

fn tls() -> anyhow::Result<Connector> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Connector::Rustls(Arc::new(config)))
}
