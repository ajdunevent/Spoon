//! Pictures that move: GIFs, and some WebPs and PNGs.

use std::io::Cursor;
use std::time::Duration;

use adw::prelude::*;
use adw::{gdk, glib, gtk};
use image::AnimationDecoder;
use image::codecs::{gif::GifDecoder, png::PngDecoder, webp::WebPDecoder};

use crate::util::{SMALL_BUDGET, fits};

/// Larger ones stay still in a conversation: it's a lot to fetch and to do.
pub const LIMIT: i64 = 15_000_000;

/// Whether a file of this type may move.
pub fn may(mime: &str) -> bool {
    ["image/gif", "image/webp", "image/apng", "image/png"].contains(&mime)
}

struct Frame {
    width: i32,
    height: i32,
    data: Vec<u8>,
    time: Duration,
}

/// The frames, one after another, as they're asked for.
fn frames(bytes: &[u8]) -> Option<image::Frames<'_>> {
    if !fits(bytes, SMALL_BUDGET) {
        return None;
    }
    let read = Cursor::new(bytes);
    match image::guess_format(bytes).ok()? {
        image::ImageFormat::Gif => Some(GifDecoder::new(read).ok()?.into_frames()),
        image::ImageFormat::WebP => {
            let picture = WebPDecoder::new(read).ok()?;
            picture.has_animation().then(|| picture.into_frames())
        }
        image::ImageFormat::Png => {
            let picture = PngDecoder::new(read).ok()?;
            let moves = picture.is_apng().ok()?;
            moves.then(|| Some(picture.apng().ok()?.into_frames()))?
        }
        _ => None,
    }
}

/// Shows it moving. False if it doesn't move, or the user wants nothing to.
/// It stops while out of sight, and ends with the widget.
pub fn play(picture: &gtk::Picture, bytes: &[u8]) -> bool {
    let calm = gtk::Settings::default().is_some_and(|s| !s.is_gtk_enable_animations());
    if calm || frames(bytes).is_none() {
        return false;
    }
    // A few at a time: all of them can take more memory than a phone has.
    let (tx, rx) = async_channel::bounded::<Frame>(2);
    let bytes = bytes.to_vec();
    std::thread::spawn(move || {
        loop {
            let mut count = 0;
            for frame in frames(&bytes).into_iter().flatten() {
                let Ok(frame) = frame else { break };
                let time = Duration::from(frame.delay());
                let data = frame.into_buffer();
                let frame = Frame {
                    width: data.width() as i32,
                    height: data.height() as i32,
                    data: data.into_raw(),
                    // As browsers do with those that give none.
                    time: if time < Duration::from_millis(20) {
                        Duration::from_millis(100)
                    } else {
                        time
                    },
                };
                if tx.send_blocking(frame).is_err() {
                    return;
                }
                count += 1;
            }
            if count < 2 {
                return;
            }
        }
    });
    let weak = picture.downgrade();
    glib::spawn_future_local(async move {
        while let Ok(frame) = rx.recv().await {
            loop {
                match weak.upgrade() {
                    None => return,
                    Some(p) if p.is_mapped() || p.paintable().is_none() => break,
                    Some(_) => {}
                }
                glib::timeout_future(Duration::from_millis(300)).await;
            }
            let Some(picture) = weak.upgrade() else {
                return;
            };
            let stride = frame.width as usize * 4;
            picture.set_paintable(Some(&gdk::MemoryTexture::new(
                frame.width,
                frame.height,
                gdk::MemoryFormat::R8g8b8a8,
                &glib::Bytes::from_owned(frame.data),
                stride,
            )));
            drop(picture);
            glib::timeout_future(frame.time).await;
        }
    });
    true
}

#[cfg(test)]
mod tests {
    use super::frames;

    #[test]
    fn what_moves() {
        let mut gif = Vec::new();
        {
            let mut to = image::codecs::gif::GifEncoder::new(&mut gif);
            for shade in [0, 128, 255] {
                let one = image::RgbaImage::from_pixel(4, 4, image::Rgba([shade, 0, 0, 255]));
                to.encode_frame(image::Frame::new(one)).unwrap();
            }
        }
        assert_eq!(frames(&gif).unwrap().count(), 3);
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(4, 4)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        assert!(frames(png.get_ref()).is_none(), "a PNG that doesn't move");
        assert!(frames(b"nothing").is_none());
    }
}
