//! Small things every part of the window needs.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Read;

use adw::prelude::*;
use adw::{gdk, gio, glib, gtk};
use spoon_dbus::{AccountProxy, Dict};

use crate::client::run;

pub fn text(dict: &Dict, key: &str) -> String {
    dict.get(key)
        .and_then(|v| v.downcast_ref::<String>().ok())
        .unwrap_or_default()
}

pub fn flag(dict: &Dict, key: &str) -> bool {
    dict.get(key)
        .and_then(|v| v.downcast_ref().ok())
        .unwrap_or_default()
}

pub fn number(dict: &Dict, key: &str) -> i64 {
    let Some(value) = dict.get(key) else { return 0 };
    if let Ok(n) = value.downcast_ref::<u64>() {
        return i64::try_from(n).unwrap_or(i64::MAX);
    }
    if let Ok(n) = value.downcast_ref::<u32>() {
        return n.into();
    }
    value.downcast_ref().unwrap_or_default()
}

/// A loading spinner: libadwaita's on GNOME 51, GTK's on older systems.
pub fn spinner() -> gtk::Widget {
    #[cfg(feature = "gnome-51")]
    return adw::Spinner::new().upcast();
    #[cfg(not(feature = "gnome-51"))]
    return gtk::Spinner::builder().spinning(true).build().upcast();
}

/// Reads a file the daemon handed over.
pub fn read(fd: zbus::zvariant::OwnedFd) -> std::io::Result<Vec<u8>> {
    let fd: std::os::fd::OwnedFd = fd.into();
    let mut bytes = Vec::new();
    std::fs::File::from(fd).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The picture in a file's bytes, read away from the window's thread.
pub async fn texture(bytes: Vec<u8>) -> Option<gdk::Texture> {
    gio::spawn_blocking(move || decode(&bytes)).await.ok()?
}

/// The most memory a picture may take: enough for a photo of 128 megapixels.
const BUDGET: u64 = 512 << 20;
/// And a small one, or each frame of one that moves.
pub const SMALL_BUDGET: u64 = 64 << 20;

/// Whether the picture takes no more than `budget`. A tiny file can say it's
/// enormous, and whoever reads it sets aside as much, so ask this first.
pub fn fits(bytes: &[u8], budget: u64) -> bool {
    use image::ImageFormat::{Gif, Jpeg, Png, WebP};
    let Ok(kind @ (Gif | Jpeg | Png | WebP)) = image::guess_format(bytes) else {
        // For the helper, which is apart from this and has its own limits.
        return true;
    };
    let reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), kind);
    let size = reader.into_dimensions();
    size.is_ok_and(|(w, h)| u64::from(w) * u64::from(h) * 4 <= budget)
}

/// GTK reads PNG and JPEG itself. For others, in a Flatpak, it needs a helper
/// that doesn't start everywhere, so those that can be are read here.
pub fn decode(bytes: &[u8]) -> Option<gdk::Texture> {
    use image::ImageFormat::{Gif, WebP};
    if !fits(bytes, BUDGET) {
        return None;
    }
    let kind = image::guess_format(bytes).ok();
    if matches!(kind, Some(Gif | WebP))
        && let Some(picture) = decode_here(bytes)
    {
        return Some(picture);
    }
    gdk::Texture::from_bytes(&glib::Bytes::from(bytes)).ok()
}

fn decode_here(bytes: &[u8]) -> Option<gdk::Texture> {
    use image::{DynamicImage, ImageDecoder, ImageReader};
    let reader = ImageReader::new(std::io::Cursor::new(bytes));
    let mut decoder = reader.with_guessed_format().ok()?.into_decoder().ok()?;
    let turn = decoder.orientation().ok()?;
    let mut picture = DynamicImage::from_decoder(decoder).ok()?;
    picture.apply_orientation(turn);
    let picture = picture.into_rgba8();
    let (width, height) = picture.dimensions();
    let texture = gdk::MemoryTexture::new(
        i32::try_from(width).ok()?,
        i32::try_from(height).ok()?,
        gdk::MemoryFormat::R8g8b8a8,
        &glib::Bytes::from_owned(picture.into_raw()),
        width as usize * 4,
    );
    Some(texture.upcast())
}

thread_local! {
    /// Pictures of people and rooms by URI; None for ones that don't load.
    static AVATARS: RefCell<HashMap<String, Option<gdk::Texture>>> = RefCell::default();
}

/// Shows the picture at `uri` ("" for none) once it's there.
pub fn load_avatar(avatar: &adw::Avatar, account: &AccountProxy<'static>, uri: &str) {
    // A widget may be given another picture before this one arrives.
    avatar.set_widget_name(uri);
    if uri.is_empty() {
        avatar.set_custom_image(gdk::Paintable::NONE);
        return;
    }
    let (weak, wanted) = (avatar.downgrade(), uri.to_owned());
    load_picture(account, uri, move |picture| {
        if let Some(avatar) = weak.upgrade().filter(|a| a.widget_name() == wanted) {
            avatar.set_custom_image(picture.as_ref());
        }
    });
}

/// Gets the small picture at `uri`, at once if it's known.
pub fn load_picture(
    account: &AccountProxy<'static>,
    uri: &str,
    show: impl FnOnce(Option<gdk::Texture>) + 'static,
) {
    if let Some(known) = AVATARS.with_borrow(|a| a.get(uri).cloned()) {
        return show(known);
    }
    let (account, uri) = (account.clone(), uri.to_owned());
    glib::spawn_future_local(async move {
        let wanted = uri.clone();
        let bytes = run(async move {
            let fd = account.get_avatar(&wanted).await.ok()?;
            read(fd).ok()
        })
        .await;
        let picture = match bytes {
            Some(bytes) if fits(&bytes, SMALL_BUDGET) => texture(bytes).await,
            _ => None,
        };
        AVATARS.with_borrow_mut(|a| a.insert(uri, picture.clone()));
        show(picture);
    });
}

thread_local! {
    /// Invitations come without pictures: anyone can send one.
    pub static HIDE_INVITE_PICTURES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A row that does something at once, or asks first: no arrow, as it doesn't
/// lead to a page.
pub fn plain_row(title: &str) -> adw::ActionRow {
    adw::ActionRow::builder()
        .title(title)
        .activatable(true)
        .build()
}

/// Changes a text in a dictionary.
pub fn put_text(dict: &mut Dict, key: &str, value: &str) {
    let value = zbus::zvariant::Value::from(value);
    if let Ok(value) = value.try_into() {
        dict.insert(key.to_owned(), value);
    }
}

/// A room's picture, or none for an invitation if the user wants it so.
pub fn room_picture(room: &Dict) -> String {
    if HIDE_INVITE_PICTURES.get() && text(room, "membership") == "invited" {
        String::new()
    } else {
        text(room, "avatar")
    }
}

/// A size in words.
pub fn size(bytes: i64) -> String {
    glib::format_size(u64::try_from(bytes).unwrap_or(0)).to_string()
}

/// Who or what a link leads to in Matrix (`@user:…`, `#room:…` or `!room…`),
/// and the message there, if it's to one. None for other links.
pub fn matrix_link(uri: &str) -> Option<(String, Option<String>)> {
    let read = |part: &str| {
        glib::Uri::unescape_string(part, None::<&str>)
            .map(|t| t.to_string())
            .unwrap_or_default()
    };
    if let Some(target) = uri.strip_prefix("https://matrix.to/#/") {
        let mut parts = target.split('?').next()?.split('/').map(read);
        let target = parts.next().filter(|t| t.starts_with(['@', '#', '!']))?;
        return Some((target, parts.next().filter(|m| m.starts_with('$'))));
    }
    let mut parts = uri.strip_prefix("matrix:")?.split('?').next()?.split('/');
    let sigil = match parts.next()? {
        "u" | "user" => '@',
        "r" | "room" => '#',
        "roomid" => '!',
        _ => return None,
    };
    let target = parts.next().map(read).filter(|t| !t.is_empty())?;
    let message = match parts.next() {
        Some("e" | "event") => parts.next().map(|m| format!("${}", read(m))),
        _ => None,
    };
    Some((format!("{sigil}{target}"), message))
}

/// How long something plays, from milliseconds: 0:07, 1:02:03.
pub fn length(milliseconds: i64) -> String {
    let all = (milliseconds + 500) / 1000;
    let (hours, minutes, seconds) = (all / 3600, all / 60 % 60, all % 60);
    match hours {
        0 => format!("{minutes}:{seconds:02}"),
        _ => format!("{hours}:{minutes:02}:{seconds:02}"),
    }
}

/// The rooms in a space.
pub fn children(space: &Dict) -> Vec<String> {
    space
        .get("children")
        .and_then(|v| v.try_clone().ok()?.try_into().ok())
        .unwrap_or_default()
}

/// For tests: GTK and GStreamer hang when they start at the same moment, on
/// different threads. The app starts one after the other.
#[cfg(test)]
pub fn one_at_a_time() -> std::sync::MutexGuard<'static, ()> {
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    TURN.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::matrix_link;

    #[test]
    fn pictures_that_say_they_are_enormous() {
        use image::ImageFormat::{Gif, Jpeg, Png, WebP};
        for kind in [Gif, Jpeg, Png, WebP] {
            let mut file = std::io::Cursor::new(Vec::new());
            let picture = image::RgbaImage::new(16, 16);
            let picture = image::DynamicImage::from(picture);
            match kind {
                Jpeg => picture.to_rgb8().write_to(&mut file, kind).unwrap(),
                _ => picture.write_to(&mut file, kind).unwrap(),
            }
            let mut file = file.into_inner();
            assert!(super::fits(&file, super::SMALL_BUDGET), "{kind:?}");
            let n = 16_000_u16;
            match kind {
                Gif => {
                    file[6..8].copy_from_slice(&n.to_le_bytes());
                    file[8..10].copy_from_slice(&n.to_le_bytes());
                }
                Jpeg => {
                    let at = file.windows(2).position(|w| w == [0xff, 0xc0]).unwrap();
                    file[at + 5..at + 7].copy_from_slice(&n.to_be_bytes());
                    file[at + 7..at + 9].copy_from_slice(&n.to_be_bytes());
                }
                // Its checksum doesn't fit any more, which is no better.
                Png => {
                    file[18..20].copy_from_slice(&n.to_be_bytes());
                    file[22..24].copy_from_slice(&n.to_be_bytes());
                }
                _ => {
                    // Lossless: 14 bits each, less one.
                    let size = u32::from(n - 1) | u32::from(n - 1) << 14 | 1 << 28;
                    file[21..25].copy_from_slice(&size.to_le_bytes());
                }
            }
            assert!(!super::fits(&file, super::BUDGET), "{kind:?}");
            assert!(super::decode(&file).is_none(), "{kind:?}");
        }
        assert!(super::fits(b"<svg/>", 0), "others aren't known here");
    }

    #[test]
    fn links_into_matrix() {
        let link = |uri| {
            let (target, message) = matrix_link(uri)?;
            Some(format!("{target} {}", message.unwrap_or_default()))
        };
        for (uri, to) in [
            ("https://matrix.to/#/@a:b.org", "@a:b.org "),
            ("https://matrix.to/#/%23a%3Ab.org?via=c", "#a:b.org "),
            ("https://matrix.to/#/!x/$y?via=c", "!x $y"),
            ("matrix:u/a:b.org?action=chat", "@a:b.org "),
            ("matrix:r/a:b.org/e/y", "#a:b.org $y"),
            ("matrix:roomid/x?via=c", "!x "),
        ] {
            assert_eq!(link(uri).as_deref(), Some(to), "{uri}");
        }
        for uri in ["https://example.org", "https://matrix.to/", "matrix:x/y"] {
            assert_eq!(link(uri), None, "{uri}");
        }
    }
}
