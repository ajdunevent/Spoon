//! Encrypting and decrypting whole frames of sound and picture, as LiveKit
//! and Element Call do it, and cutting pictures into packets.
//!
//! A frame's first bytes stay readable: the server between the callers needs
//! them to tell which pictures can stand alone. The rest is AES-128-GCM, with
//! those first bytes authenticated too. Behind it come the nonce, its length
//! and the number of the key.

use std::collections::HashMap;
use std::sync::Mutex;

use aws_lc_rs::aead::{AES_128_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use aws_lc_rs::hkdf::{HKDF_SHA256, KeyType, Salt};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};

/// What each sender's key is derived with.
const SALT: &[u8] = b"LKFrameEncryptionKey";
/// The last two bytes: the nonce's length, and the key's number.
const TRAILER: usize = NONCE_LEN + 2;

struct Aes128;

impl KeyType for Aes128 {
    fn len(&self) -> usize {
        16
    }
}

fn derive(secret: &[u8]) -> Option<LessSafeKey> {
    let secret = Salt::new(HKDF_SHA256, SALT).extract(secret);
    let mut key = [0; 16];
    secret
        .expand(&[&[0; 128]], Aes128)
        .and_then(|okm| okm.fill(&mut key))
        .ok()?;
    Some(LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &key).ok()?))
}

/// Everyone's keys. Without `encrypted`, frames go as they are.
pub struct Keys {
    encrypted: bool,
    random: SystemRandom,
    own: Mutex<Option<(u8, LessSafeKey)>>,
    others: Mutex<HashMap<String, HashMap<u8, LessSafeKey>>>,
}

impl Keys {
    pub fn new(encrypted: bool) -> Self {
        Self {
            encrypted,
            random: SystemRandom::new(),
            own: Mutex::default(),
            others: Mutex::default(),
        }
    }

    pub fn set_own(&self, index: u8, secret: &[u8]) {
        *self.own.lock().unwrap() = derive(secret).map(|key| (index, key));
    }

    pub fn set(&self, sender: &str, index: u8, secret: &[u8]) {
        if let Some(key) = derive(secret) {
            let mut others = self.others.lock().unwrap();
            others
                .entry(sender.to_owned())
                .or_default()
                .insert(index, key);
        }
    }

    /// None if there's no key yet: then nothing may be sent.
    /// `open`: how many bytes stay readable.
    pub fn encrypt(&self, frame: &[u8], open: usize) -> Option<Vec<u8>> {
        if !self.encrypted || frame.is_empty() {
            return Some(frame.to_vec());
        }
        let own = self.own.lock().unwrap();
        let (index, key) = own.as_ref()?;
        let (head, body) = frame.split_at(open.min(frame.len()));
        let mut nonce = [0; NONCE_LEN];
        self.random.fill(&mut nonce).ok()?;
        let mut out = Vec::with_capacity(frame.len() + 16 + TRAILER);
        out.extend_from_slice(head);
        out.extend_from_slice(body);
        let tag = key
            .seal_in_place_separate_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(head),
                &mut out[head.len()..],
            )
            .ok()?;
        out.extend_from_slice(tag.as_ref());
        out.extend_from_slice(&nonce);
        out.push(NONCE_LEN as u8);
        out.push(*index);
        Some(out)
    }

    /// None if it can't be read: a key is missing or wrong, or it isn't
    /// encrypted where it should be.
    pub fn decrypt(&self, sender: &str, frame: &[u8], open: usize) -> Option<Vec<u8>> {
        if !self.encrypted || frame.is_empty() {
            return Some(frame.to_vec());
        }
        let end = frame.len().checked_sub(TRAILER)?;
        if end < open || usize::from(frame[frame.len() - 2]) != NONCE_LEN {
            return None;
        }
        let index = frame[frame.len() - 1];
        let nonce = Nonce::try_assume_unique_for_key(&frame[end..end + NONCE_LEN]).ok()?;
        let others = self.others.lock().unwrap();
        let key = others.get(sender)?.get(&index)?;
        let head = &frame[..open];
        let mut body = frame[open..end].to_vec();
        let length = key
            .open_in_place(nonce, Aad::from(head), &mut body)
            .ok()?
            .len();
        body.truncate(length);
        let mut out = head.to_vec();
        out.append(&mut body);
        Some(out)
    }
}

/// How much of an Opus frame stays readable.
pub const OPEN_SOUND: usize = 1;

/// Whether a VP8 picture can be shown without those before it.
pub fn stands_alone(frame: &[u8]) -> bool {
    frame.first().is_some_and(|b| b & 1 == 0)
}

/// How much of a VP8 frame stays readable.
pub fn open_picture(frame: &[u8]) -> usize {
    if stands_alone(frame) { 10 } else { 3 }
}

/// Cuts VP8 frames into RTP packets. GStreamer's own payloader reads more of
/// a frame than is left open.
pub struct Packets {
    pub payload: u8,
    pub ssrc: u32,
    sequence: u16,
    picture: u16,
}

/// How much of a frame fits a packet, with room for what is added on the way.
const PIECE: usize = 1100;

impl Packets {
    pub fn new(payload: u8, ssrc: u32) -> Self {
        Self {
            payload,
            ssrc,
            // Anything will do, and it's no secret.
            sequence: ssrc as u16 & 0x7fff,
            picture: (ssrc >> 16) as u16 & 0x7fff,
        }
    }

    pub fn cut(&mut self, frame: &[u8], timestamp: u32) -> Vec<Vec<u8>> {
        let picture = 0x8000 | self.picture;
        self.picture = (self.picture + 1) & 0x7fff;
        let count = frame.len().div_ceil(PIECE);
        let pieces = frame.chunks(PIECE).enumerate();
        pieces
            .map(|(i, piece)| {
                let mut packet = Vec::with_capacity(16 + piece.len());
                packet.push(0x80);
                let last = i + 1 == count;
                packet.push(self.payload | if last { 0x80 } else { 0 });
                packet.extend_from_slice(&self.sequence.to_be_bytes());
                self.sequence = self.sequence.wrapping_add(1);
                packet.extend_from_slice(&timestamp.to_be_bytes());
                packet.extend_from_slice(&self.ssrc.to_be_bytes());
                // More follows; the first one starts the picture.
                packet.push(if i == 0 { 0x90 } else { 0x80 });
                // Only the picture's number.
                packet.push(0x80);
                packet.extend_from_slice(&picture.to_be_bytes());
                packet.extend_from_slice(piece);
                packet
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let (ann, ben) = (Keys::new(true), Keys::new(true));
        let frame: Vec<u8> = (0..200).collect();
        assert_eq!(ann.encrypt(&frame, 1), None);
        ann.set_own(3, &[7; 32]);
        let sent = ann.encrypt(&frame, 1).unwrap();
        assert_eq!(sent[0], frame[0]);
        assert_ne!(&sent[1..200], &frame[1..]);
        assert_eq!(ben.decrypt("ann", &sent, 1), None);
        ben.set("ann", 3, &[8; 32]);
        assert_eq!(ben.decrypt("ann", &sent, 1), None);
        ben.set("ann", 3, &[7; 32]);
        assert_eq!(ben.decrypt("ann", &sent, 1).as_deref(), Some(&*frame));
        // Not from someone else, not changed, and not in the open.
        assert_eq!(ben.decrypt("eve", &sent, 1), None);
        let mut changed = sent.clone();
        changed[0] ^= 1;
        assert_eq!(ben.decrypt("ann", &changed, 1), None);
        assert_eq!(ben.decrypt("ann", &frame, 1), None);
        assert_eq!(ben.decrypt("ann", &[1, 2], 1), None);
    }

    /// Made by a browser's own cryptography, with the calls that LiveKit's
    /// library makes.
    #[test]
    fn from_a_browser() {
        let sent = SAMPLE;
        let keys = Keys::new(true);
        let secret: Vec<u8> = (0..32).collect();
        keys.set("web", 5, &secret);
        let frame = keys.decrypt("web", sent, 10).unwrap();
        assert_eq!(frame, (100..160).collect::<Vec<u8>>());
    }

    const SAMPLE: &[u8] = &[
        100, 101, 102, 103, 104, 105, 106, 107, 108, 109, 9, 57, 167, 7, 232, 26, 177, 133, 213,
        176, 212, 87, 90, 239, 221, 167, 123, 169, 198, 96, 237, 214, 102, 133, 99, 125, 240, 72,
        108, 153, 200, 203, 135, 91, 73, 7, 65, 170, 67, 185, 244, 88, 209, 124, 1, 69, 221, 113,
        102, 82, 80, 174, 207, 17, 247, 93, 11, 214, 179, 196, 164, 22, 212, 143, 136, 159, 200,
        201, 202, 203, 204, 205, 206, 207, 208, 209, 210, 211, 12, 5,
    ];

    #[test]
    fn packets() {
        let mut packets = Packets::new(96, 0x1234_5678);
        let cut = packets.cut(&[9; 2500], 77);
        assert_eq!(cut.len(), 3);
        assert_eq!(cut[0][12] & 0x10, 0x10);
        assert_eq!(cut[1][12] & 0x10, 0);
        assert_eq!(cut[1][1] & 0x80, 0);
        assert_eq!(cut[2][1] & 0x80, 0x80);
        assert_eq!(cut.iter().map(|p| p.len() - 16).sum::<usize>(), 2500);
        assert_eq!(cut[0][14..16], cut[2][14..16]);
        assert_ne!(packets.cut(&[9; 5], 78)[0][14..16], cut[0][14..16]);
    }
}
