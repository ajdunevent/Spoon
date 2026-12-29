//! Takes the hidden parts out of pictures and videos before they're sent:
//! where and when they were taken, with what, by whom.
//!
//! What they look like doesn't change: which way up a picture goes is kept, as
//! are its colours, and nothing is compressed again unless the user wants it.

use std::io::Cursor;

use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};
use matrix_sdk::attachment::Thumbnail;
use matrix_sdk::ruma::UInt;

/// Removes what a file says about its making. Returns which way up it goes
/// (1 to 8, as Exif counts), and whether every part was understood.
pub fn clean(bytes: &mut Vec<u8>) -> (u16, bool) {
    if bytes.starts_with(&[0xff, 0xd8]) {
        jpeg(bytes)
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        png(bytes)
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        webp(bytes)
    } else if bytes.get(4..8) == Some(b"ftyp") {
        // HEIC and AVIF pictures, MP4 and QuickTime videos. They're full of
        // offsets, so what goes is blanked rather than cut out. The turn is
        // recorded elsewhere in them.
        blank_exif(bytes);
        blank_xmp(bytes);
        let end = bytes.len();
        (1, blank_boxes(bytes, 0, end, 0))
    } else {
        // Such as GIF, which has no place for these.
        (1, true)
    }
}

/// A JPEG that stands for a video.
pub fn poster(data: Vec<u8>) -> Option<Thumbnail> {
    let sides = imagesize::blob_size(&data).ok()?;
    Some(Thumbnail {
        size: UInt::try_from(data.len()).ok()?,
        width: UInt::try_from(sides.width).ok()?,
        height: UInt::try_from(sides.height).ok()?,
        content_type: mime::IMAGE_JPEG,
        data,
    })
}

/// The longest side of a photo that was made smaller: plenty for a phone or
/// laptop. From Piopio.
const COMPRESSED: u32 = 2048;
/// The most memory to take for a picture. A small file can say it's enormous.
const BUDGET: u64 = 512 << 20;
/// Smaller files stay as they are.
const LARGE: usize = 1_000_000;

/// A large photo made smaller to send: a JPEG, or a PNG if it's see-through
/// anywhere. None if it isn't large, moves, or wouldn't get smaller.
pub fn compress(bytes: &[u8]) -> Option<(Vec<u8>, mime::Mime)> {
    if bytes.len() <= LARGE {
        return None;
    }
    let reader = ImageReader::new(Cursor::new(bytes));
    let reader = reader.with_guessed_format().ok()?;
    match reader.format()? {
        ImageFormat::Jpeg => {}
        ImageFormat::Png if !bytes.windows(4).any(|w| w == b"acTL") => {}
        // Its header says whether it moves.
        ImageFormat::WebP if &bytes[12..16] != b"VP8X" || bytes[20] & 2 == 0 => {}
        _ => return None,
    }
    let mut decoder = reader.into_decoder().ok()?;
    if decoder.total_bytes() > BUDGET {
        return None;
    }
    let turn = decoder.orientation().ok()?;
    let mut picture = DynamicImage::from_decoder(decoder).ok()?;
    picture.apply_orientation(turn);
    if picture.width().max(picture.height()) > COMPRESSED {
        let filter = image::imageops::FilterType::Triangle;
        picture = picture.resize(COMPRESSED, COMPRESSED, filter);
    }
    let clear = picture.color().has_alpha() && picture.to_rgba8().pixels().any(|p| p[3] < 255);
    let mut out = Vec::new();
    let kind = if clear {
        let to = &mut Cursor::new(&mut out);
        picture.write_to(to, ImageFormat::Png).ok()?;
        mime::IMAGE_PNG
    } else {
        let encoder = JpegEncoder::new_with_quality(&mut out, 85);
        picture.to_rgb8().write_with_encoder(encoder).ok()?;
        mime::IMAGE_JPEG
    };
    (out.len() < bytes.len()).then_some((out, kind))
}

/// The longest and shortest side of a small version, as clients commonly
/// make them.
const SMALL: (u32, u32) = (800, 600);

/// A small version of a picture, for an encrypted room: the server can't make
/// one there. None if it wouldn't help, or the picture isn't understood.
pub fn small(bytes: &[u8]) -> Option<Thumbnail> {
    let reader = ImageReader::new(Cursor::new(bytes));
    let reader = reader.with_guessed_format().ok()?;
    let clear = reader.format() != Some(ImageFormat::Jpeg);
    let mut decoder = reader.into_decoder().ok()?;
    let turn = decoder.orientation().ok()?;
    if decoder.total_bytes() > BUDGET {
        return None;
    }
    let (w, h) = decoder.dimensions();
    let most = if w > h { SMALL } else { (SMALL.1, SMALL.0) };
    if w <= most.0 && h <= most.1 {
        return None;
    }
    let mut picture = DynamicImage::from_decoder(decoder).ok()?;
    picture = picture.thumbnail(most.0, most.1);
    picture.apply_orientation(turn);
    let mut data = Vec::new();
    // Only what may be see-through needs the larger format.
    let content_type = if clear && picture.color().has_alpha() {
        let to = &mut Cursor::new(&mut data);
        picture.write_to(to, ImageFormat::Png).ok()?;
        mime::IMAGE_PNG
    } else {
        let encoder = JpegEncoder::new_with_quality(&mut data, 80);
        picture.to_rgb8().write_with_encoder(encoder).ok()?;
        mime::IMAGE_JPEG
    };
    if data.len() >= bytes.len() {
        return None;
    }
    Some(Thumbnail {
        size: UInt::try_from(data.len()).ok()?,
        width: picture.width().into(),
        height: picture.height().into(),
        content_type,
        data,
    })
}

fn be32(b: &[u8], at: usize) -> Option<usize> {
    let bytes = b.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(bytes.try_into().ok()?) as usize)
}

/// Which way up a picture goes, from its Exif data (without a header).
fn orientation(tiff: &[u8]) -> Option<u16> {
    let little = match tiff.get(..4)? {
        [b'I', b'I', 42, 0] => true,
        [b'M', b'M', 0, 42] => false,
        _ => return None,
    };
    let n16 = |at: usize| {
        let b: [u8; 2] = tiff.get(at..at.checked_add(2)?)?.try_into().ok()?;
        Some(if little {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        })
    };
    let b: [u8; 4] = tiff.get(4..8)?.try_into().ok()?;
    let start = if little {
        u32::from_le_bytes(b)
    } else {
        u32::from_be_bytes(b)
    } as usize;
    let count = usize::from(n16(start)?);
    (0..count)
        .map(|i| start + 2 + i * 12)
        .find(|at| n16(*at) == Some(0x0112))
        .and_then(|at| n16(at + 8))
        .filter(|turn| (1..=8).contains(turn))
}

/// Exif data that says only which way up a picture goes.
fn only_orientation(turn: u16) -> Vec<u8> {
    let mut tiff = b"MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01".to_vec();
    tiff.extend(turn.to_be_bytes());
    tiff.extend([0; 6]);
    tiff
}

fn jpeg(bytes: &mut Vec<u8>) -> (u16, bool) {
    let mut out = vec![0xff, 0xd8];
    let mut turn = 1;
    let mut at = 2;
    let unknown = |turn| (turn, false);
    // The parts before the first scan.
    let mut kept: Vec<u8> = Vec::new();
    loop {
        // Padding is allowed between them.
        while bytes.get(at) == Some(&0xff) && bytes.get(at + 1) == Some(&0xff) {
            at += 1;
        }
        let (Some(0xff), Some(&marker)) = (bytes.get(at), bytes.get(at + 1)) else {
            return unknown(turn);
        };
        let Some(len) = bytes
            .get(at + 2..at + 4)
            .map(|b| usize::from(u16::from_be_bytes([b[0], b[1]])))
        else {
            return unknown(turn);
        };
        let end = at + 2 + len;
        let Some(part) = bytes.get(at..end).filter(|_| len >= 2) else {
            return unknown(turn);
        };
        let data = &part[4..];
        match marker {
            // The picture itself starts.
            0xda => break,
            0xe1 => {
                if let Some(t) = data.strip_prefix(b"Exif\0\0").and_then(orientation) {
                    turn = t;
                }
            }
            // Colour profiles stay; lists of further pictures don't, as those
            // go too.
            0xe2 if data.starts_with(b"ICC_PROFILE\0") => kept.extend(part),
            // JFIF, and Adobe's note on how colours are stored.
            0xe0 if data.starts_with(b"JFIF\0") => kept.extend(part),
            0xee if data.starts_with(b"Adobe") => kept.extend(part),
            0xe0..=0xef | 0xfe => {}
            _ => kept.extend(part),
        }
        at = end;
    }
    if turn != 1 {
        let tiff = only_orientation(turn);
        out.extend([0xff, 0xe1]);
        out.extend(((tiff.len() + 8) as u16).to_be_bytes());
        out.extend(b"Exif\0\0");
        out.extend(tiff);
    }
    out.extend(kept);
    // The scans, up to the end of the picture. Phones put more behind it: a
    // second picture, or a video, with its own data.
    let mut end = at;
    while let Some(i) = bytes[end..].iter().position(|b| *b == 0xff) {
        end += i + 1;
        match bytes.get(end) {
            Some(0xd9) => {
                out.extend(&bytes[at..=end]);
                *bytes = out;
                return (turn, true);
            }
            // Between scans there are parts that may hold any byte.
            Some(0x01..=0xcf | 0xda..=0xfe) => {
                let Some(len) = bytes.get(end + 1..end + 3) else {
                    break;
                };
                end += 1 + usize::from(u16::from_be_bytes([len[0], len[1]]));
                if end > bytes.len() {
                    break;
                }
            }
            _ => {}
        }
    }
    // It was cut short, but may still show.
    out.extend(&bytes[at..]);
    *bytes = out;
    (turn, true)
}

fn png(bytes: &mut Vec<u8>) -> (u16, bool) {
    let mut out = bytes[..8].to_vec();
    let mut turn = 1;
    let mut at = 8;
    while at < bytes.len() {
        let Some(part) = be32(bytes, at).and_then(|len| bytes.get(at..at.checked_add(len + 12)?))
        else {
            return (turn, false);
        };
        let (kind, data) = (&part[4..8], &part[8..part.len() - 4]);
        match kind {
            b"eXIf" => {
                turn = orientation(data).unwrap_or(1);
                if turn != 1 {
                    let tiff = only_orientation(turn);
                    let mut chunk = b"eXIf".to_vec();
                    chunk.extend(&tiff);
                    out.extend((tiff.len() as u32).to_be_bytes());
                    out.extend(&chunk);
                    out.extend(crc32(&chunk).to_be_bytes());
                }
            }
            b"tEXt" | b"zTXt" | b"iTXt" | b"tIME" => {}
            _ => out.extend(part),
        }
        at += part.len();
        if kind == b"IEND" {
            break;
        }
    }
    *bytes = out;
    (turn, true)
}

fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0, |mut crc, byte| {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
        crc
    })
}

fn webp(bytes: &mut Vec<u8>) -> (u16, bool) {
    let mut out = bytes[..12].to_vec();
    let mut turn = 1;
    let mut at = 12;
    while at + 8 <= bytes.len() {
        let len = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        let Some(part) = bytes.get(at..at.saturating_add(8 + len)) else {
            return (turn, false);
        };
        let start = out.len();
        match &part[..4] {
            b"EXIF" => {
                let data = &part[8..];
                let tiff = data.strip_prefix(b"Exif\0\0").unwrap_or(data);
                turn = orientation(tiff).unwrap_or(1);
                if turn != 1 {
                    let tiff = only_orientation(turn);
                    out.extend(b"EXIF");
                    out.extend((tiff.len() as u32).to_le_bytes());
                    out.extend(tiff);
                }
            }
            b"XMP " => {}
            _ => out.extend(part),
        }
        if out.len() % 2 == 1 {
            out.push(0);
        }
        // What the file says it has.
        if &part[..4] == b"VP8X" && len > 0 {
            out[start + 8] &= !(0x08 | 0x04);
        }
        at += 8 + len + len % 2;
    }
    if turn != 1 && out.get(12..16) == Some(b"VP8X") {
        out[20] |= 0x08;
    }
    let size = (out.len() - 8) as u32;
    out[4..8].copy_from_slice(&size.to_le_bytes());
    *bytes = out;
    (turn, true)
}

fn find(bytes: &[u8], what: &[u8], from: usize) -> Option<usize> {
    let rest = bytes.get(from..)?;
    rest.windows(what.len())
        .position(|w| w == what)
        .map(|i| i + from)
}

/// Blanks every value in Exif data, wherever it is in a file.
fn blank_exif(bytes: &mut [u8]) {
    let mut from = 0;
    while let Some(at) = find(bytes, b"Exif\0\0", from) {
        let start = at + 6;
        from = start;
        let Some(tiff) = bytes.get_mut(start..) else {
            return;
        };
        if matches!(tiff.get(..4), Some(b"II\x2a\0" | b"MM\0\x2a")) {
            blank_ifds(tiff);
        }
    }
}

/// Empties the lists that Exif data is made of, and what they point at.
fn blank_ifds(tiff: &mut [u8]) {
    let little = tiff[0] == b'I';
    let n = |t: &[u8], at: usize, len: usize| -> Option<usize> {
        let b = t.get(at..at.checked_add(len)?)?;
        let add = |sum: usize, b: &u8| (sum << 8) | usize::from(*b);
        Some(if little {
            b.iter().rev().fold(0, add)
        } else {
            b.iter().fold(0, add)
        })
    };
    let mut lists = vec![n(tiff, 4, 4).unwrap_or(0)];
    let mut seen = Vec::new();
    while let Some(start) = lists.pop() {
        if start < 8 || seen.contains(&start) || seen.len() > 16 {
            continue;
        }
        seen.push(start);
        let Some(count) = n(tiff, start, 2) else {
            continue;
        };
        let mut thumbnail = (0, 0);
        for i in 0..count {
            let at = start + 2 + i * 12;
            let (Some(tag), Some(kind), Some(many), Some(value)) = (
                n(tiff, at, 2),
                n(tiff, at + 2, 2),
                n(tiff, at + 4, 4),
                n(tiff, at + 8, 4),
            ) else {
                break;
            };
            match tag {
                // Further lists: Exif, GPS, interoperability.
                0x8769 | 0x8825 | 0xa005 => lists.push(value),
                0x0201 => thumbnail.0 = value,
                0x0202 => thumbnail.1 = value,
                _ => {}
            }
            let width = match kind {
                3 | 8 => 2,
                4 | 9 | 11 => 4,
                5 | 10 | 12 => 8,
                _ => 1,
            };
            let len = many.saturating_mul(width);
            if len > 4
                && let Some(data) = tiff.get_mut(value..value.saturating_add(len))
            {
                data.fill(0);
            }
        }
        if let Some(data) = tiff.get_mut(thumbnail.0..thumbnail.0.saturating_add(thumbnail.1))
            && thumbnail.0 >= 8
        {
            data.fill(0);
        }
        if let Some(next) = n(tiff, start + 2 + count * 12, 4) {
            lists.push(next);
        }
    }
    // Last: they had to be read until now.
    for start in seen {
        let count = n(tiff, start, 2).unwrap_or(0);
        let end = (start + 2 + count * 12 + 4).min(tiff.len());
        if start < end {
            tiff[start..end].fill(0);
        }
    }
}

fn blank_xmp(bytes: &mut [u8]) {
    let mut from = 0;
    while let Some(start) = find(bytes, b"<x:xmpmeta", from) {
        let end = find(bytes, b"</x:xmpmeta>", start).map_or(bytes.len(), |e| e + 12);
        bytes[start..end].fill(b' ');
        from = end;
    }
}

/// Turns the boxes with a video's notes into free space. False if the boxes
/// don't add up.
fn blank_boxes(bytes: &mut [u8], from: usize, to: usize, depth: u32) -> bool {
    let mut at = from;
    while at + 8 <= to {
        let Some(mut len) = be32(bytes, at) else {
            return false;
        };
        let mut head = 8;
        if len == 1 {
            let (Some(high), Some(low)) = (be32(bytes, at + 8), be32(bytes, at + 12)) else {
                return false;
            };
            len = (high << 32) | low;
            head = 16;
        } else if len == 0 {
            len = to - at;
        }
        let Some(end) = at.checked_add(len).filter(|end| *end <= to && len >= head) else {
            return false;
        };
        let kind: [u8; 4] = bytes[at + 4..at + 8].try_into().unwrap();
        match &kind {
            // `meta` at the top is what a HEIC picture is made of.
            b"udta" | b"uuid" => blank(bytes, at, head, end),
            b"meta" if depth > 0 => blank(bytes, at, head, end),
            b"moov" | b"trak" | b"mdia" => {
                if !blank_boxes(bytes, at + head, end, depth + 1) {
                    return false;
                }
            }
            // When it was made and changed.
            b"mvhd" | b"tkhd" | b"mdhd" => {
                let long = bytes.get(at + head) == Some(&1);
                let times = at + head + 4;
                let len = if long { 16 } else { 8 };
                if let Some(times) = bytes.get_mut(times..(times + len).min(end)) {
                    times.fill(0);
                }
            }
            _ => {}
        }
        at = end;
    }
    true
}

fn blank(bytes: &mut [u8], at: usize, head: usize, end: usize) {
    bytes[at + 4..at + 8].copy_from_slice(b"free");
    bytes[at + head..end].fill(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exif data with a turn, a camera and a place.
    fn exif(turn: u16) -> Vec<u8> {
        let mut t = b"II\x2a\0\x08\0\0\0".to_vec();
        let entry = |t: &mut Vec<u8>, tag: u16, kind: u16, many: u32, value: u32| {
            t.extend(tag.to_le_bytes());
            t.extend(kind.to_le_bytes());
            t.extend(many.to_le_bytes());
            t.extend(value.to_le_bytes());
        };
        t.extend(3u16.to_le_bytes());
        entry(&mut t, 0x010f, 2, 10, 50);
        entry(&mut t, 0x0112, 3, 1, turn.into());
        entry(&mut t, 0x8825, 4, 1, 60);
        t.extend([0; 4]);
        assert_eq!(t.len(), 50);
        t.extend(b"SpyCam 3k\0");
        t.extend(1u16.to_le_bytes());
        entry(&mut t, 2, 5, 3, 78);
        t.extend([0; 4]);
        assert_eq!(t.len(), 78);
        t.extend(b"51-degrees-north-here-ok");
        t
    }

    fn has(bytes: &[u8], what: &str) -> bool {
        find(bytes, what.as_bytes(), 0).is_some()
    }

    fn secret(bytes: &[u8]) -> bool {
        ["SpyCam", "51-degrees", "secret"]
            .iter()
            .any(|s| has(bytes, s))
    }

    fn segment(marker: u8, data: &[u8]) -> Vec<u8> {
        let mut part = vec![0xff, marker];
        part.extend(((data.len() + 2) as u16).to_be_bytes());
        part.extend(data);
        part
    }

    #[test]
    fn large_photos_get_smaller() {
        // Noise, so that it's large.
        let mut seed = 1u32;
        let noise = image::RgbImage::from_fn(2400, 1200, |_, _| {
            image::Rgb([0; 3].map(|_: u8| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 24) as u8
            }))
        });
        let mut large = Vec::new();
        let to = &mut Cursor::new(&mut large);
        noise.write_to(to, ImageFormat::Png).unwrap();
        let (small, kind) = compress(&large).unwrap();
        assert!(small.len() < large.len() && kind == mime::IMAGE_JPEG);
        let sides = imagesize::blob_size(&small).unwrap();
        assert_eq!((sides.width, sides.height), (2048, 1024));
        assert!(compress(&large[..500_000]).is_none());
        assert!(compress(&vec![b'x'; 2_000_000]).is_none());
    }

    #[test]
    fn small_versions() {
        let picture = DynamicImage::new_rgb8(1600, 400);
        let mut bytes = Vec::new();
        let to = &mut Cursor::new(&mut bytes);
        picture.write_to(to, ImageFormat::Jpeg).unwrap();
        let small = small(&bytes).unwrap();
        assert_eq!((small.width, small.height), (800u32.into(), 200u32.into()));
        assert_eq!(small.content_type, mime::IMAGE_JPEG);
        assert_eq!(u64::from(small.size), small.data.len() as u64);
        // Small already.
        assert!(super::small(include_bytes!("../tests/common/square.png")).is_none());
        assert!(super::small(b"not a picture").is_none());
    }

    #[test]
    fn jpeg_keeps_its_turn_and_colours() {
        let mut data = b"Exif\0\0".to_vec();
        data.extend(exif(6));
        let mut picture = vec![0xff, 0xd8];
        picture.extend(segment(0xe0, b"JFIF\0rest"));
        picture.extend(segment(0xe1, &data));
        picture.extend(segment(0xe1, b"http://ns.adobe.com/xap/1.0/\0secret"));
        picture.extend(segment(0xe2, b"ICC_PROFILE\0colours"));
        picture.extend(segment(0xe2, b"MPF\0secret"));
        picture.extend(segment(0xed, b"Photoshop 3.0\0secret"));
        picture.extend(segment(0xfe, b"secret"));
        picture.extend(segment(0xdb, b"tables"));
        picture.extend(segment(0xda, b"head"));
        picture.extend(b"scan\xff\0data\xff\xd0more");
        picture.extend(segment(0xc4, b"\xff\xd9 between"));
        picture.extend(segment(0xda, b"head"));
        picture.extend(b"last\xff\xd9");
        let mut whole = picture.clone();
        whole.extend(b"\xff\xd8 a second picture with a secret");
        assert_eq!(clean(&mut whole), (6, true));
        assert!(!secret(&whole));
        for kept in ["JFIF", "colours", "tables", "scan", "between"] {
            assert!(has(&whole, kept), "{kept}");
        }
        assert!(whole.ends_with(b"last\xff\xd9"));
        // Again, it's the same: the turn is still there.
        let once = whole.clone();
        assert_eq!(clean(&mut whole), (6, true));
        assert_eq!(whole, once);
    }

    #[test]
    fn png_loses_its_notes() {
        let chunk = |kind: &[u8; 4], data: &[u8]| {
            let mut c = kind.to_vec();
            c.extend(data);
            let mut out = (data.len() as u32).to_be_bytes().to_vec();
            out.extend(&c);
            out.extend(crc32(&c).to_be_bytes());
            out
        };
        assert_eq!(crc32(b"IEND"), 0xae42_6082);
        let mut picture = b"\x89PNG\r\n\x1a\n".to_vec();
        picture.extend(chunk(b"IHDR", b"head"));
        picture.extend(chunk(b"eXIf", &exif(3)));
        picture.extend(chunk(b"tEXt", b"secret"));
        picture.extend(chunk(b"IDAT", b"pixels"));
        picture.extend(chunk(b"IEND", b""));
        assert_eq!(clean(&mut picture), (3, true));
        assert!(!secret(&picture));
        assert!(has(&picture, "pixels") && has(&picture, "IHDR"));
        assert_eq!(clean(&mut picture), (3, true));
    }

    #[test]
    fn webp_loses_its_notes() {
        let chunk = |kind: &[u8; 4], data: &[u8]| {
            let mut c = kind.to_vec();
            c.extend((data.len() as u32).to_le_bytes());
            c.extend(data);
            c.extend(vec![0; data.len() % 2]);
            c
        };
        let mut picture = b"RIFF\0\0\0\0WEBP".to_vec();
        picture.extend(chunk(b"VP8X", &[0x0c, 0, 0, 0, 1, 0, 0, 1, 0, 0]));
        picture.extend(chunk(b"VP8 ", b"pixel"));
        picture.extend(chunk(b"EXIF", &exif(1)));
        picture.extend(chunk(b"XMP ", b"secret"));
        assert_eq!(clean(&mut picture), (1, true));
        assert!(!secret(&picture));
        assert!(has(&picture, "pixel"));
        assert_eq!(picture[20], 0);
        assert_eq!(
            picture[4..8],
            ((picture.len() - 8) as u32).to_le_bytes(),
            "the size it says"
        );
    }

    #[test]
    fn videos_and_heic_stay_the_same_length() {
        let make = |kind: &[u8; 4], data: &[u8]| {
            let mut b = ((data.len() + 8) as u32).to_be_bytes().to_vec();
            b.extend(kind);
            b.extend(data);
            b
        };
        let notes = make(b"udta", &make(b"\xa9xyz", b"secret"));
        let mut inside = make(b"mvhd", b"\0\0\0\0MADEEDIT rest");
        inside.extend(make(b"meta", b"secret"));
        inside.extend(notes);
        let mut exif_data = b"\0\0\0\x06Exif\0\0".to_vec();
        exif_data.extend(exif(6));
        let mut file = make(b"ftyp", b"heic");
        file.extend(make(b"meta", b"what it is made of"));
        file.extend(make(b"moov", &inside));
        file.extend(make(b"mdat", &exif_data));
        file.extend(make(b"mdat", b"<x:xmpmeta>secret</x:xmpmeta>pixels"));
        let len = file.len();
        assert_eq!(clean(&mut file), (1, true));
        assert_eq!(file.len(), len);
        assert!(!secret(&file) && !has(&file, "MADE"));
        assert!(has(&file, "what it is made of") && has(&file, "pixels") && has(&file, " rest"));
    }

    #[test]
    fn broken_files_are_no_trouble() {
        let mut data = b"Exif\0\0".to_vec();
        data.extend(exif(6));
        let mut whole = vec![0xff, 0xd8];
        whole.extend(segment(0xe1, &data));
        whole.extend(segment(0xda, b"head"));
        whole.extend(b"scan\xff\xd9");
        let mut video = b"\0\0\0\x08ftyp\0\0\0\x40moov".to_vec();
        video.extend(&data);
        for file in [whole, video] {
            for cut in 0..file.len() {
                clean(&mut file[..cut].to_vec());
            }
            for i in 0..file.len() {
                for value in [0, 0x7f, 0xff] {
                    let mut bad = file.clone();
                    bad[i] = value;
                    clean(&mut bad);
                }
            }
        }
    }
}
