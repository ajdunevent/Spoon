//! Emoji and stickers that are pictures. As the Matrix standard has it, they
//! come in packs, which belong to rooms; the user can have one at hand
//! everywhere.

use matrix_sdk::ruma::events::room::image_pack::ImagePackImage;
use matrix_sdk::ruma::events::sticker::StickerEventContent;
use matrix_sdk::ruma::{OwnedMxcUri, OwnedRoomId};
use matrix_sdk::{Client, Room, RoomState};
use matrix_sdk_ui::image_packs::{ImagePack, available_image_packs, room_image_packs};
use matrix_sdk_ui::spaces::SpaceService;
use spoon_dbus::Pack;

use crate::{own, rules};

fn told(pack: ImagePack, client: &Client) -> Pack {
    let (emoji, stickers) = (pack.is_emoticon_pack(), pack.is_sticker_pack());
    let room = client.get_room(&pack.room_id);
    // Its room's, if it has no other.
    let name = pack.content.pack.display_name.unwrap_or_else(|| {
        let name = room.and_then(|r| r.cached_display_name());
        name.map(|n| n.to_string()).unwrap_or_default()
    });
    let pictures = pack.content.images.into_iter();
    Pack {
        room: pack.room_id.to_string(),
        key: pack.state_key,
        name,
        emoji,
        stickers,
        everywhere: pack.is_enabled_globally,
        pictures: pictures
            .filter(|(code, image)| is_code(code) && image.url.is_valid())
            .map(|(code, image)| (code, image.url.to_string()))
            .collect(),
    }
}

/// What the standard allows as a name.
pub fn is_code(code: &str) -> bool {
    let fine = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    (1..=100).contains(&code.len()) && code.chars().all(fine)
}

/// Those to choose from in a room, the first ones first: the user's own, the
/// ones they have everywhere, the room's, and its spaces'.
pub async fn at_hand(room: &Room) -> anyhow::Result<Vec<Pack>> {
    let client = room.client();
    let mine = own::Own::load(&client, false).await?;
    let spaces = SpaceService::new(client.clone()).await;
    let packs = available_image_packs(room, &spaces).await?;
    let packs = packs.into_iter().map(|p| told(p, &client));
    let mut all: Vec<_> = packs.filter(|p| !mine.is(p)).collect();
    all.insert(0, mine.told());
    all.retain(|p| !p.pictures.is_empty());
    Ok(all)
}

/// The ones in all rooms and spaces that the user is in.
pub async fn all(client: &Client) -> anyhow::Result<Vec<Pack>> {
    let mut all = Vec::new();
    for room in client.rooms() {
        if room.state() == RoomState::Joined {
            let packs = room_image_packs(&room).await?;
            all.extend(packs.into_iter().map(|p| told(p, client)));
        }
    }
    let mine = own::Own::load(client, false).await?;
    all.retain(|p| !p.pictures.is_empty() && !mine.is(p));
    all.sort_by_key(|p| p.name.to_lowercase());
    Ok(all)
}

/// The ones that belong to a room itself, without the user's own.
pub async fn of(room: &Room) -> anyhow::Result<Vec<Pack>> {
    let client = room.client();
    let me = client.user_id().map(ToString::to_string);
    let packs = room_image_packs(room).await?.into_iter();
    let packs = packs.map(|p| told(p, &client));
    Ok(packs
        .filter(|p| !p.pictures.is_empty() && Some(&p.key) != me.as_ref())
        .collect())
}

/// Adds the picture at `path` to a room's pack, which is made if there's none.
/// Returns its name, as [`own::add`] does.
pub async fn add(room: &Room, key: &str, code: &str, path: &str) -> anyhow::Result<String> {
    let image = own::upload(&room.client(), code, path).await?;
    let _guard = own::CHANGING.lock().await;
    let mut pack = rules::said(room, own::KIND, key).await?;
    let mut all = own::images(&pack);
    let code = own::free(&all, code);
    all.insert(code.clone(), image);
    own::put_images(&mut pack, &all);
    own::write_place(room, key, &pack).await?;
    Ok(code)
}

pub async fn remove(room: &Room, key: &str, code: &str) -> anyhow::Result<()> {
    let _guard = own::CHANGING.lock().await;
    let mut pack = rules::said(room, own::KIND, key).await?;
    let mut all = own::images(&pack);
    all.remove(code);
    own::put_images(&mut pack, &all);
    own::write_place(room, key, &pack).await
}

/// Has a pack at hand in every room, or only where it belongs.
pub async fn everywhere(
    client: &Client,
    room: &OwnedRoomId,
    key: &str,
    on: bool,
) -> anyhow::Result<()> {
    let account = client.account();
    Ok(account
        .set_image_pack_enabled_globally(room, key, on)
        .await?)
}

/// A picture from one of the packs at hand, as a sticker.
pub async fn sticker(room: &Room, uri: &str) -> anyhow::Result<StickerEventContent> {
    let client = room.client();
    let wanted: OwnedMxcUri = uri.into();
    let mine = own::Own::load(&client, false).await?.images();
    let mine = mine
        .into_iter()
        .filter_map(|(code, image)| Some((code, serde_json::from_value(image).ok()?)));
    let mine: Vec<(String, ImagePackImage)> = mine.collect();
    let spaces = SpaceService::new(client).await;
    let packs = available_image_packs(room, &spaces).await?;
    let found = packs
        .into_iter()
        .filter(ImagePack::is_sticker_pack)
        .flat_map(|p| p.content.images)
        .chain(mine)
        .find(|(_, image)| image.url == wanted);
    let (code, image) = found.ok_or_else(|| anyhow::anyhow!("no such sticker"))?;
    Ok(StickerEventContent::new(
        image.body.unwrap_or(code),
        image.info.unwrap_or_default(),
        image.url,
    ))
}

/// Pictures in a message, by the text that stands for each: characters that
/// say nothing take its place while the rest becomes HTML.
pub struct Inline<'a>(Vec<(&'a str, &'a str)>);

/// Private to this: none of the marks in messages.
const FIRST: u32 = 0xF1000;

impl<'a> Inline<'a> {
    /// `all`: like (":cat:", "mxc://example.org/abc").
    pub fn new(all: impl Iterator<Item = (&'a str, &'a str)>) -> Self {
        let real = |(shown, uri): &(&str, &str)| {
            let code = shown.strip_prefix(':').and_then(|s| s.strip_suffix(':'));
            code.is_some_and(is_code) && <&matrix_sdk::ruma::MxcUri>::from(*uri).is_valid()
        };
        Self(all.filter(real).take(100).collect())
    }

    fn place(i: usize) -> Option<char> {
        char::from_u32(FIRST + u32::try_from(i).ok()?)
    }

    pub fn put_away(&self, body: &str) -> String {
        let strange = |c: char| (FIRST..FIRST + 100).contains(&(c as u32));
        let mut out = body.replace(strange, "");
        for (i, (shown, _)) in self.0.iter().enumerate() {
            if let Some(place) = Self::place(i) {
                out = out.replace(shown, &place.to_string());
            }
        }
        out
    }

    /// Whether any is in this text.
    pub fn is_in(&self, away: &str) -> bool {
        away.contains(|c: char| (FIRST..FIRST + 100).contains(&(c as u32)))
    }

    /// Puts them into HTML, but not into code.
    pub fn bring_back(&self, html: &str) -> String {
        let mut out = String::with_capacity(html.len());
        let (mut code, mut tag) = (0usize, false);
        for (at, c) in html.char_indices() {
            if c == '<' {
                tag = true;
                let rest = &html[at..];
                if rest.starts_with("<code") {
                    code += 1;
                } else if rest.starts_with("</code") {
                    code = code.saturating_sub(1);
                }
            }
            let found = (c as u32)
                .checked_sub(FIRST)
                .and_then(|i| self.0.get(i as usize));
            match found {
                Some((shown, uri)) if !tag && code == 0 => {
                    let name = shown.trim_matches(':');
                    let uri = crate::markup::escape(uri);
                    out.push_str(&format!(
                        "<img data-mx-emoticon src=\"{uri}\" alt=\"{name}\" title=\"{name}\" height=\"32\" />"
                    ));
                }
                Some((shown, _)) => out.push_str(shown),
                None => out.push(c),
            }
            if c == '>' {
                tag = false;
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(is_code("cat_2-B") && is_code("a"));
        assert!(!is_code("") && !is_code("a b") && !is_code("a:b") && !is_code("é"));
        assert!(!is_code(&"a".repeat(101)));
    }

    #[test]
    fn pictures_in_messages() {
        let pairs = [
            (":cat:", "mxc://a.b/c"),
            (":cat_x:", "mxc://a.b/d"),
            ("cat", "mxc://a.b/e"),
            (":dog:", "https://a.b/c"),
        ];
        let inline = Inline::new(pairs.into_iter());
        let away = inline.put_away("*:cat:* `:cat:` :cat_x: :dog:");
        assert!(inline.is_in(&away) && !away.contains(":cat"));
        let html = format!("<em>{0}</em> <code>{0}</code>", Inline::place(0).unwrap());
        let cat =
            "<img data-mx-emoticon src=\"mxc://a.b/c\" alt=\"cat\" title=\"cat\" height=\"32\" />";
        assert_eq!(
            inline.bring_back(&html),
            format!("<em>{cat}</em> <code>:cat:</code>")
        );
    }
}
