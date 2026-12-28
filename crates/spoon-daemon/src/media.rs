//! Files and pictures, handed to the window as file descriptors: decrypted
//! content only ever exists in memory.

use std::io::{Seek, Write};

use matrix_sdk::Client;
use matrix_sdk::media::{MediaFormat, MediaRequestParameters, MediaThumbnailSettings};
use matrix_sdk::ruma::events::room::MediaSource;
use matrix_sdk::ruma::media::Method;
use matrix_sdk::ruma::{OwnedMxcUri, UInt};
use rustix::fs::{MemfdFlags, memfd_create};

use crate::i18n::{fill, gettext};

/// An anonymous file holding `bytes`, at its start.
pub fn memory_file(bytes: &[u8]) -> anyhow::Result<zbus::zvariant::OwnedFd> {
    let fd = memfd_create("spoon-media", MemfdFlags::CLOEXEC)?;
    let mut file = std::fs::File::from(fd);
    file.write_all(bytes)?;
    file.rewind()?;
    let fd: std::os::fd::OwnedFd = file.into();
    Ok(fd.into())
}

/// Fails, with what to tell the user, if the server won't take a file.
pub async fn check_size(client: &Client, path: &std::path::Path) -> anyhow::Result<()> {
    let limit = client.load_or_fetch_max_upload_size().await;
    let limit = limit.map_or(u64::MAX, u64::from);
    let size = tokio::fs::metadata(path).await?.len();
    anyhow::ensure!(
        size <= limit,
        fill(
            &gettext("This is too large: your server takes files up to {size} MB"),
            &[("size", &(limit / 1_000_000).to_string())],
        )
    );
    Ok(())
}

/// Reads a picture to show for a person or a room, without its hidden parts.
pub async fn picture_file(path: &str) -> anyhow::Result<(mime::Mime, Vec<u8>)> {
    let kind = mime_guess::from_path(path).first_or_octet_stream();
    anyhow::ensure!(kind.type_() == mime::IMAGE, gettext("Not a picture"));
    let mut bytes = tokio::fs::read(path).await?;
    crate::photo::clean(&mut bytes);
    Ok((kind, bytes))
}

/// Downloads a file, or takes it from the encrypted cache.
pub async fn fetch(client: &Client, source: MediaSource) -> anyhow::Result<Vec<u8>> {
    let request = MediaRequestParameters {
        source,
        format: MediaFormat::File,
    };
    Ok(client.media().get_media_content(&request, true).await?)
}

/// A small square picture, for a notification. None unless it's one that every
/// portal takes: they refuse the whole notification otherwise.
pub async fn fetch_icon(client: &Client, uri: &str) -> Option<Vec<u8>> {
    if uri.is_empty() {
        return None;
    }
    let request = MediaRequestParameters {
        source: MediaSource::Plain(uri.into()),
        format: MediaFormat::Thumbnail(MediaThumbnailSettings::with_method(
            Method::Crop,
            UInt::from(96u32),
            UInt::from(96u32),
        )),
    };
    let bytes = client
        .media()
        .get_media_content(&request, true)
        .await
        .ok()?;
    let known = matches!(
        imagesize::image_type(&bytes).ok()?,
        imagesize::ImageType::Png | imagesize::ImageType::Jpeg
    );
    let size = imagesize::blob_size(&bytes).ok()?;
    (known && size.width == size.height && size.width <= 512).then_some(bytes)
}

/// A picture the server scaled to fit `width` by `height`.
pub async fn fetch_scaled(
    client: &Client,
    uri: OwnedMxcUri,
    width: u32,
    height: u32,
) -> anyhow::Result<Vec<u8>> {
    let request = MediaRequestParameters {
        source: MediaSource::Plain(uri),
        format: MediaFormat::Thumbnail(MediaThumbnailSettings::new(
            UInt::from(width),
            UInt::from(height),
        )),
    };
    Ok(client.media().get_media_content(&request, true).await?)
}
