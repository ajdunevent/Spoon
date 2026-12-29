//! Which emoji and stickers the user uses, and how often: in the account, as the Matrix
//! standard has it, so it's the same on every device. That is for real emoji:
//! those that are pictures are beside it, where other apps don't stumble over
//! them.

use std::cmp::Reverse;
use std::time::Duration;

use matrix_sdk::Client;
use matrix_sdk::ruma::UInt;
use matrix_sdk::ruma::events::AnyGlobalAccountDataEvent;
use matrix_sdk::ruma::events::recent_emoji::{RecentEmoji, RecentEmojiEventContent};
use matrix_sdk::ruma::serde::Raw;
use serde_json::Value;
use spoon_dbus::{LIKED, QUICK};
use tokio::sync::{Mutex, mpsc};
use zbus::zvariant::ObjectPath;

use crate::rooms::{Rooms, RoomsSignals};

const NOW: &str = "m.recent_emoji";
/// Where Element kept them before there was a standard, and some apps do.
const BEFORE: &str = "io.element.recent_emoji";
/// Those that are pictures, in the same form.
const PICTURES: &str = "net.dunevent.Spoon.used_emoji";
const STICKERS: &str = "net.dunevent.Spoon.used_stickers";
/// One change at a time.
static CHANGING: Mutex<()> = Mutex::const_new(());

/// The same with or without being asked to be in color.
fn bare(emoji: &str) -> &str {
    emoji.trim_end_matches('\u{fe0f}')
}

/// Adds those from before, as `[["👍", 3], …]`. What's in both was copied, so
/// the higher number is right.
fn merge(mut all: Vec<RecentEmoji>, before: &Value) -> Vec<RecentEmoji> {
    let before = before["recent_emoji"].as_array().into_iter().flatten();
    for one in before {
        let (Some(emoji), Some(total)) = (one[0].as_str(), one[1].as_u64()) else {
            continue;
        };
        let total = UInt::new_saturating(total);
        match all.iter_mut().find(|e| bare(&e.emoji) == bare(emoji)) {
            Some(known) => known.total = known.total.max(total),
            None => {
                let mut new = RecentEmoji::new(emoji.to_owned());
                new.total = total;
                all.push(new);
            }
        }
    }
    all
}

/// The last used first. `fresh`: as the server has it now.
async fn load(client: &Client, fresh: bool) -> anyhow::Result<RecentEmojiEventContent> {
    let account = client.account();
    let now = match fresh {
        true => account.fetch_account_data_static().await?,
        false => account.account_data::<RecentEmojiEventContent>().await?,
    };
    let now = now.map(|raw| raw.deserialize()).transpose()?;
    let before = match account.account_data_raw(BEFORE.into()).await? {
        Some(raw) => raw.deserialize_as_unchecked()?,
        None => Value::Null,
    };
    let now = now.map(|c| c.recent_emoji).unwrap_or_default();
    Ok(RecentEmojiEventContent::new(merge(now, &before)))
}

/// Pictures of one kind, the last used first.
async fn load_pictures(
    client: &Client,
    kind: &str,
    fresh: bool,
) -> anyhow::Result<RecentEmojiEventContent> {
    let account = client.account();
    let raw = match fresh {
        true => account.fetch_account_data(kind.into()).await?,
        false => account.account_data_raw(kind.into()).await?,
    };
    Ok(match raw {
        Some(raw) => raw.deserialize_as_unchecked()?,
        None => RecentEmojiEventContent::new(Vec::new()),
    })
}

/// All in one, the most used first. A picture goes before what was used as often.
fn rank(pictures: &[RecentEmoji], emoji: &[RecentEmoji]) -> Vec<RecentEmoji> {
    let mut all = [pictures, emoji].concat();
    all.sort_by_key(|e| Reverse(e.total));
    all
}

/// What a picture that's new starts with: enough to be among those that are
/// shown. Others may have been counted for years.
fn start(ranked: &[RecentEmoji]) -> UInt {
    let quick = |e: &&RecentEmoji| QUICK.iter().any(|q| bare(q) == bare(&e.emoji));
    let mut shown = ranked.iter().filter(|e| !quick(e));
    shown.nth(LIKED - 1).map_or(UInt::from(1u8), |e| e.total)
}

/// The most used first.
pub async fn most(client: &Client) -> anyhow::Result<Vec<String>> {
    let pictures = load_pictures(client, PICTURES, false).await?.recent_emoji;
    let emoji = load(client, false).await?.recent_emoji;
    let all = rank(&pictures, &emoji).into_iter();
    Ok(all.map(|e| e.emoji).collect())
}

async fn add_picture(client: &Client, uri: &str) -> anyhow::Result<()> {
    let mut all = load_pictures(client, PICTURES, true).await?;
    let new = !all.recent_emoji.iter().any(|e| e.emoji == uri);
    let from = match new {
        true => {
            let emoji = load(client, true).await?.recent_emoji;
            start(&rank(&all.recent_emoji, &emoji))
        }
        false => UInt::from(1u8),
    };
    all.increment_emoji_total(uri);
    if new && let Some(first) = all.recent_emoji.first_mut() {
        first.total = from;
    }
    save_pictures(client, PICTURES, &all).await
}

async fn save_pictures(
    client: &Client,
    kind: &str,
    all: &RecentEmojiEventContent,
) -> anyhow::Result<()> {
    let raw = Raw::new(all)?.cast_unchecked();
    let account = client.account();
    account.set_account_data_raw(kind.into(), raw).await?;
    Ok(())
}

/// The most used first.
pub async fn stickers(client: &Client) -> anyhow::Result<Vec<String>> {
    let all = load_pictures(client, STICKERS, false).await?.recent_emoji;
    Ok(rank(&all, &[]).into_iter().map(|e| e.emoji).collect())
}

async fn add_sticker(client: &Client, uri: &str) -> anyhow::Result<()> {
    let _guard = CHANGING.lock().await;
    let mut all = load_pictures(client, STICKERS, true).await?;
    all.increment_emoji_total(uri);
    save_pictures(client, STICKERS, &all).await
}

pub async fn add(client: &Client, emoji: &str) -> anyhow::Result<()> {
    let _guard = CHANGING.lock().await;
    if emoji.starts_with("mxc://") {
        return add_picture(client, emoji).await;
    }
    let mut all = load(client, true).await?;
    let known = all.recent_emoji.iter().map(|e| &e.emoji);
    let known = known.cloned().find(|e| bare(e) == bare(emoji));
    all.increment_emoji_total(known.as_deref().unwrap_or(emoji));
    client.account().set_account_data(all).await?;
    Ok(())
}

/// Counts it whenever there's time.
pub fn add_soon(client: &Client, emoji: &str) {
    let (client, emoji) = (client.clone(), emoji.to_owned());
    tokio::spawn(async move {
        if let Err(e) = add(&client, &emoji).await {
            tracing::info!("can't count an emoji: {e:#}");
        }
    });
}

pub fn add_sticker_soon(client: &Client, uri: &str) {
    let (client, uri) = (client.clone(), uri.to_owned());
    tokio::spawn(async move {
        if let Err(e) = add_sticker(&client, &uri).await {
            tracing::info!("can't count a sticker: {e:#}");
        }
    });
}

/// Tells of changes, made here or elsewhere.
pub async fn follow(client: Client, bus: zbus::Connection, path: ObjectPath<'static>) {
    let (tx, mut changes) = mpsc::unbounded_channel();
    let handler = client.add_event_handler(move |raw: Raw<AnyGlobalAccountDataEvent>| {
        let kind = raw.get_field::<String>("type").ok().flatten();
        if matches!(kind.as_deref(), Some(NOW | BEFORE | PICTURES | STICKERS)) {
            let _ = tx.send(());
        }
        std::future::ready(())
    });
    let _guard = client.event_handler_drop_guard(handler);
    while changes.recv().await.is_some() {
        // The store has it only a moment later.
        tokio::time::sleep(Duration::from_millis(500)).await;
        while changes.try_recv().is_ok() {}
        let interface = bus.object_server().interface::<_, Rooms>(&path).await;
        if let Ok(interface) = interface {
            let _ = interface.used_emoji_changed().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn from_before() {
        let mut now = RecentEmojiEventContent::new(Vec::new());
        for emoji in ["❤️", "👀", "👀"] {
            now.increment_emoji_total(emoji);
        }
        let before = json!({ "recent_emoji": [["❤", 5], ["🥄", 2], ["👀", 1], "?", ["x"]] });
        let all = merge(now.recent_emoji, &before);
        let all: Vec<_> = all
            .iter()
            .map(|e| (e.emoji.as_str(), u64::from(e.total)))
            .collect();
        assert_eq!(all, [("👀", 2), ("❤️", 5), ("🥄", 2)]);
        assert!(merge(Vec::new(), &Value::Null).is_empty());
    }
    #[test]
    fn pictures_start_among_the_shown() {
        let used = |all: &[(&str, u32)]| -> Vec<RecentEmoji> {
            let all = all.iter().map(|(emoji, total)| {
                let mut one = RecentEmoji::new((*emoji).to_owned());
                one.total = UInt::from(*total);
                one
            });
            all.collect()
        };
        let mut emoji = used(&[("❤", 90), ("👀", 9), ("🥄", 7), ("🔥", 7), ("🙏", 5)]);
        assert_eq!(start(&rank(&[], &emoji)), UInt::from(1u8));
        emoji.extend(used(&[("😅", 3), ("💯", 2)]));
        let from = start(&rank(&[], &emoji));
        assert_eq!(from, UInt::from(3u8));
        let all = rank(&used(&[("mxc://x/a", 3)]), &emoji);
        let all: Vec<&str> = all.iter().map(|e| e.emoji.as_str()).collect();
        assert_eq!(all, ["❤", "👀", "🥄", "🔥", "🙏", "mxc://x/a", "😅", "💯"]);
    }
}
