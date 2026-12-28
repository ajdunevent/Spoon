//! Files that are attached to a message that isn't sent yet. They're kept as
//! long as its text is, even if the originals go: encrypted, beside the
//! account's database, which has the keys.

use std::collections::HashSet;
use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};

use matrix_sdk::{Client, Room};
use matrix_sdk_base::crypto::{AttachmentDecryptor, AttachmentEncryptor, MediaEncryptionInfo};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::secrets::{hex, random};

/// Nothing larger is kept.
const MOST: u64 = 1_000_000_000;

static CHANGING: Mutex<()> = Mutex::const_new(());

#[derive(Serialize, Deserialize)]
pub struct Attached {
    pub id: String,
    pub name: String,
    /// Someone speaking, recorded here.
    pub voice: bool,
    keys: MediaEncryptionInfo,
}

fn key(room: &Room) -> Vec<u8> {
    format!("net.dunevent.Spoon.attached {}", room.room_id()).into_bytes()
}

/// Those of a room, in the order they came.
pub async fn list(room: &Room) -> Vec<Attached> {
    let client = room.client();
    let known = client.state_store().get_custom_value(&key(room)).await;
    let known = known.ok().flatten();
    known
        .and_then(|k| serde_json::from_slice(&k).ok())
        .unwrap_or_default()
}

async fn write(room: &Room, all: &[Attached]) -> anyhow::Result<()> {
    let client = room.client();
    let store = client.state_store();
    if all.is_empty() {
        store.remove_custom_value(&key(room)).await?;
    } else {
        let all = serde_json::to_vec(all)?;
        store.set_custom_value(&key(room), all).await?;
    }
    Ok(())
}

/// Copies a file. Returns the ID to ask for it with, or "" if it's too large.
pub async fn keep(room: &Room, dir: &Path, path: &Path, voice: bool) -> anyhow::Result<String> {
    if tokio::fs::metadata(path).await?.len() > MOST {
        return Ok(String::new());
    }
    let name = path.file_name().unwrap_or_default();
    let name = name.to_string_lossy().into_owned();
    let id = hex(&random::<16>()?);
    let (from, to) = (path.to_owned(), dir.join(&id));
    // A little at a time: it may be larger than the memory.
    let copied = tokio::task::spawn_blocking(move || {
        let copy = || -> anyhow::Result<MediaEncryptionInfo> {
            if let Some(dir) = to.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let mut from = BufReader::new(std::fs::File::open(from)?);
            let mut from = AttachmentEncryptor::new(&mut from);
            let mut out = BufWriter::new(std::fs::File::create(&to)?);
            std::io::copy(&mut from, &mut out)?;
            out.into_inner()?.sync_all()?;
            Ok(from.finish())
        };
        copy().inspect_err(|_| {
            let _ = std::fs::remove_file(&to);
        })
    });
    let keys = copied.await??;
    let _guard = CHANGING.lock().await;
    let mut all = list(room).await;
    all.push(Attached {
        id: id.clone(),
        name,
        voice,
        keys,
    });
    write(room, &all).await?;
    Ok(id)
}

/// Writes one of them to a path, as it was.
pub async fn restore(room: &Room, dir: &Path, id: &str, to: &Path) -> anyhow::Result<()> {
    let found = list(room).await.into_iter().find(|a| a.id == id);
    let found = found.ok_or_else(|| anyhow::anyhow!("no such file"))?;
    let (from, to) = (dir.join(&found.id), to.to_owned());
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let mut from = BufReader::new(std::fs::File::open(from)?);
        let mut from = AttachmentDecryptor::new(&mut from, found.keys)?;
        let mut out = std::fs::File::create(&to)?;
        // What's wrong with it shows only at the end.
        std::io::copy(&mut from, &mut out).inspect_err(|_| {
            let _ = std::fs::remove_file(&to);
        })?;
        Ok(())
    })
    .await?
}

pub async fn forget(room: &Room, dir: &Path, id: &str) -> anyhow::Result<()> {
    let _guard = CHANGING.lock().await;
    let mut all = list(room).await;
    let before = all.len();
    all.retain(|a| a.id != id);
    if all.len() == before {
        return Ok(());
    }
    write(room, &all).await?;
    tokio::fs::remove_file(dir.join(id)).await?;
    Ok(())
}

/// Removes files that nothing refers to: of rooms that are gone, or not
/// finished before Spoon ended.
pub async fn tidy(client: Client, dir: PathBuf) {
    let _guard = CHANGING.lock().await;
    let Ok(mut files) = tokio::fs::read_dir(&dir).await else {
        return;
    };
    let mut known = HashSet::new();
    for room in client.rooms() {
        known.extend(list(&room).await.into_iter().map(|a| a.id));
    }
    while let Ok(Some(file)) = files.next_entry().await {
        if !known.contains(&*file.file_name().to_string_lossy()) {
            let _ = tokio::fs::remove_file(file.path()).await;
        }
    }
}
