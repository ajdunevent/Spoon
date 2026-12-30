//! Timeline items as the dictionaries described in spoon-dbus.

use matrix_sdk::ruma::events::poll::start::PollKind;
use matrix_sdk::ruma::events::room::MediaSource;
use matrix_sdk::ruma::events::room::message::{FormattedBody, MessageFormat, MessageType};
use matrix_sdk::ruma::events::sticker::StickerMediaSource;
use matrix_sdk::ruma::{EventId, OwnedTransactionId, OwnedUserId, UserId};
use matrix_sdk_base::crypto::types::events::UtdCause;
use matrix_sdk_base::store::QueueWedgeError;
use matrix_sdk_ui::timeline::{
    AnyOtherStateEventContentChange, EncryptedMessage, EventSendState, EventTimelineItem,
    MembershipChange, MsgLikeKind, PollResult, Profile, TimelineDetails, TimelineEventItemId,
    TimelineEventShieldState, TimelineEventShieldStateCode, TimelineItem, TimelineItemContent,
    TimelineItemKind, VirtualTimelineItem,
};
use spoon_dbus::Dict;
use zbus::zvariant::Value;

use crate::i18n::{fill, gettext};
use crate::markup;

/// Why a message wasn't sent, in words.
fn why_not_sent(error: &QueueWedgeError) -> String {
    let names = |users: &mut dyn Iterator<Item = &OwnedUserId>| {
        let names: Vec<&str> = users.map(|u| u.as_str()).collect();
        names.join(", ")
    };
    match error {
        QueueWedgeError::InsecureDevices { user_device_map } => fill(
            &gettext("{users} uses a device that isn’t verified"),
            &[("users", &names(&mut user_device_map.keys()))],
        ),
        QueueWedgeError::IdentityViolations { users } => fill(
            &gettext("The identity of {users}, whom you had verified, has changed"),
            &[("users", &names(&mut users.iter()))],
        ),
        QueueWedgeError::CrossVerificationRequired => {
            gettext("This device needs to be verified first")
        }
        QueueWedgeError::ExpiredAccessToken => gettext("The server has signed you out"),
        QueueWedgeError::MissingMediaContent => gettext("The file is no longer there"),
        QueueWedgeError::InvalidMimeType { .. } => gettext("The server can’t take this file"),
        QueueWedgeError::GenericApiError { msg } => crate::problem::plain(msg),
    }
}

pub fn put<'v>(dict: &mut Dict, key: &str, value: impl Into<Value<'v>>) {
    let value = value.into().try_into().expect("no file descriptors");
    dict.insert(key.to_owned(), value);
}

/// The string form of an item's ID: event IDs start with "$", others don't.
fn id_text(id: &TimelineEventItemId) -> String {
    match id {
        TimelineEventItemId::EventId(id) => id.to_string(),
        TimelineEventItemId::TransactionId(id) => format!("local:{id}"),
    }
}

pub fn parse_id(text: &str) -> Option<TimelineEventItemId> {
    if let Some(id) = text.strip_prefix("local:") {
        return Some(TimelineEventItemId::TransactionId(
            OwnedTransactionId::from(id),
        ));
    }
    EventId::parse(text).ok().map(TimelineEventItemId::EventId)
}

pub fn profile_name(user: &UserId, profile: &TimelineDetails<Profile>) -> String {
    match profile {
        TimelineDetails::Ready(Profile {
            display_name: Some(name),
            display_name_ambiguous,
            ..
        }) if !name.trim().is_empty() => {
            if *display_name_ambiguous {
                format!("{name} ({user})")
            } else {
                name.clone()
            }
        }
        _ => user.localpart().to_owned(),
    }
}

pub fn profile_avatar(profile: &TimelineDetails<Profile>) -> String {
    match profile {
        TimelineDetails::Ready(Profile {
            avatar_url: Some(url),
            ..
        }) => url.to_string(),
        _ => String::new(),
    }
}

/// A file that comes with a message.
pub struct File {
    pub source: MediaSource,
    pub thumbnail: Option<MediaSource>,
    pub name: String,
    pub mime: String,
    pub size: u64,
    pub width: u32,
    pub height: u32,
    /// In milliseconds.
    pub duration: u32,
}

pub fn file(content: &TimelineItemContent) -> Option<File> {
    let number = |n: Option<matrix_sdk::ruma::UInt>| n.map_or(0, u64::from);
    let side = |n: Option<matrix_sdk::ruma::UInt>| {
        n.and_then(|n| u32::try_from(u64::from(n)).ok())
            .unwrap_or(0)
    };
    if let Some(sticker) = content.as_sticker() {
        let sticker = sticker.content();
        let StickerMediaSource::Plain(uri) = &sticker.source else {
            return None;
        };
        return Some(File {
            source: MediaSource::Plain(uri.clone()),
            thumbnail: None,
            name: sticker.body.clone(),
            mime: sticker.info.mimetype.clone().unwrap_or_default(),
            size: number(sticker.info.size),
            width: side(sticker.info.width),
            height: side(sticker.info.height),
            duration: 0,
        });
    }
    macro_rules! file {
        ($m:expr, $thumbnail:expr, $width:expr, $height:expr) => {{
            let info = $m.info.as_deref();
            Some(File {
                source: $m.source.clone(),
                thumbnail: info.and_then($thumbnail),
                name: $m.filename().to_owned(),
                mime: info.and_then(|i| i.mimetype.clone()).unwrap_or_default(),
                size: number(info.and_then(|i| i.size)),
                width: side(info.and_then($width)),
                height: side(info.and_then($height)),
                duration: 0,
            })
        }};
    }
    let long = |d: Option<std::time::Duration>| {
        d.and_then(|d| u32::try_from(d.as_millis()).ok())
            .unwrap_or(0)
    };
    let mut file = match content.as_message()?.msgtype() {
        MessageType::Image(m) => {
            file!(m, |i| i.thumbnail_source.clone(), |i| i.width, |i| i.height)
        }
        MessageType::Video(m) => {
            file!(m, |i| i.thumbnail_source.clone(), |i| i.width, |i| i.height)
        }
        MessageType::File(m) => file!(m, |i| i.thumbnail_source.clone(), |_| None, |_| None),
        MessageType::Audio(m) => file!(m, |_| None, |_| None, |_| None),
        _ => None,
    }?;
    file.duration = match content.as_message()?.msgtype() {
        MessageType::Video(m) => long(m.info.as_ref().and_then(|i| i.duration)),
        MessageType::Audio(m) => long(m.info.as_ref().and_then(|i| i.duration)),
        _ => 0,
    };
    Some(file)
}

/// What a text or a caption is made of, if that's more than one part.
fn parts(content: &TimelineItemContent) -> Vec<spoon_dbus::Part> {
    let formatted = content.as_message().and_then(|m| match m.msgtype() {
        MessageType::Text(m) => m.formatted.as_ref(),
        MessageType::Notice(m) => m.formatted.as_ref(),
        MessageType::Image(m) => m.formatted_caption(),
        MessageType::Video(m) => m.formatted_caption(),
        MessageType::Audio(m) => m.formatted_caption(),
        MessageType::File(m) => m.formatted_caption(),
        _ => None,
    });
    match formatted {
        Some(f) if f.format == MessageFormat::Html => markup::parts(&f.body),
        _ => Vec::new(),
    }
}

/// What a message is, its plain text and its markup.
fn text(content: &TimelineItemContent) -> Option<(&'static str, String, String)> {
    let plain = |kind, body: String| {
        let markup = markup::from_plain(&body);
        Some((kind, body, markup))
    };
    let formatted = |kind, body: &str, formatted: Option<&FormattedBody>| {
        let markup = match formatted {
            Some(f) if f.format == MessageFormat::Html => markup::from_html(&f.body),
            _ => String::new(),
        };
        let markup = if markup.is_empty() {
            markup::from_plain(body)
        } else {
            markup
        };
        Some((kind, body.to_owned(), markup))
    };
    match &content.as_msglike()?.kind {
        MsgLikeKind::Message(message) => match message.msgtype() {
            MessageType::Text(m) => formatted("text", &m.body, m.formatted.as_ref()),
            MessageType::Notice(m) => formatted("notice", &m.body, m.formatted.as_ref()),
            MessageType::Emote(m) => formatted("emote", &m.body, m.formatted.as_ref()),
            MessageType::Image(m) => formatted(
                "image",
                m.caption().unwrap_or_default(),
                m.formatted_caption(),
            ),
            MessageType::Video(m) => formatted(
                "video",
                m.caption().unwrap_or_default(),
                m.formatted_caption(),
            ),
            MessageType::Audio(m) => formatted(
                "audio",
                m.caption().unwrap_or_default(),
                m.formatted_caption(),
            ),
            MessageType::File(m) => formatted(
                "file",
                m.caption().unwrap_or_default(),
                m.formatted_caption(),
            ),
            MessageType::Location(m) => plain("location", m.body.clone()),
            // Its text is for apps that don't know what it is.
            MessageType::VerificationRequest(_) => plain("other", gettext("Verification request")),
            other => plain("other", other.body().to_owned()),
        },
        MsgLikeKind::Sticker(_) => plain("sticker", String::new()),
        MsgLikeKind::Poll(poll) => plain(
            "poll",
            fill(
                &gettext("Poll: {question}"),
                &[("question", &poll.results().question)],
            ),
        ),
        MsgLikeKind::Redacted => plain("deleted", gettext("Message deleted")),
        MsgLikeKind::UnableToDecrypt(message) => plain("undecryptable", undecryptable(message)),
        MsgLikeKind::Other(_) | MsgLikeKind::LiveLocation(_) => {
            plain("other", gettext("Unsupported message"))
        }
    }
}

/// Why a message can't be read, and whether waiting helps.
fn undecryptable(message: &EncryptedMessage) -> String {
    let EncryptedMessage::MegolmV1AesSha2 { cause, .. } = message else {
        return gettext("Can’t decrypt this message");
    };
    match cause {
        UtdCause::SentBeforeWeJoined => gettext("Sent before you joined, so you can’t read it"),
        UtdCause::VerificationViolation => {
            gettext("Can’t be trusted: the sender’s verified identity has changed")
        }
        UtdCause::UnsignedDevice | UtdCause::UnknownDevice => {
            gettext("Sent from a device its owner hasn’t verified")
        }
        UtdCause::HistoricalMessageAndBackupIsDisabled => {
            gettext("Sent before you signed in here, and there’s no backup to read it from")
        }
        UtdCause::HistoricalMessageAndDeviceIsUnverified => {
            gettext("Verify this device to read this message")
        }
        UtdCause::WithheldForUnverifiedOrInsecureDevice => {
            gettext("The sender only lets verified devices read this")
        }
        UtdCause::WithheldBySender => gettext("The sender’s app didn’t let this device read this"),
        UtdCause::Malformed => gettext("This message is damaged"),
        // The key may still come.
        UtdCause::Unknown => gettext("Waiting for the key to this message…"),
    }
}

/// What a change to who is here comes to, for counting it with others.
fn change(content: &TimelineItemContent) -> &'static str {
    match content {
        TimelineItemContent::MembershipChange(change) => match change.change() {
            Some(MembershipChange::Joined | MembershipChange::InvitationAccepted) => "joined",
            Some(MembershipChange::Left) => "left",
            Some(MembershipChange::Invited) => "invited",
            Some(MembershipChange::InvitationRejected) => "declined",
            _ => "",
        },
        TimelineItemContent::ProfileChange(change) if change.displayname_change().is_some() => {
            "renamed"
        }
        _ => "",
    }
}

/// The text of a message, as someone else reads it over a shoulder: without
/// what's covered up.
fn covered(content: &TimelineItemContent) -> Option<String> {
    let html = match content.as_message()?.msgtype() {
        MessageType::Text(m) => m.formatted.as_ref(),
        MessageType::Notice(m) => m.formatted.as_ref(),
        MessageType::Emote(m) => m.formatted.as_ref(),
        MessageType::Image(m) => m.formatted_caption(),
        MessageType::Video(m) => m.formatted_caption(),
        MessageType::Audio(m) => m.formatted_caption(),
        MessageType::File(m) => m.formatted_caption(),
        _ => None,
    }?;
    // Seldom there, and worth no parsing when it isn't.
    if !html.body.contains("data-mx-spoiler") {
        return None;
    }
    markup::covered(&html.body)
}

/// What happened, for things that aren't messages. None for what isn't worth
/// showing.
fn event_text(sender: &str, content: &TimelineItemContent) -> Option<String> {
    let who = [("who", sender)];
    match content {
        TimelineItemContent::MembershipChange(change) => {
            use MembershipChange::*;
            let whom = change
                .display_name()
                .unwrap_or_else(|| change.user_id().localpart().to_owned());
            let names = [("who", sender), ("whom", whom.as_str())];
            let text = match change.change()? {
                Joined | InvitationAccepted => gettext("{whom} joined"),
                Left => gettext("{whom} left"),
                Banned | KickedAndBanned => gettext("{who} banned {whom}"),
                Unbanned => gettext("{who} unbanned {whom}"),
                Kicked => gettext("{who} removed {whom}"),
                Invited => gettext("{who} invited {whom}"),
                InvitationRejected => gettext("{whom} declined the invitation"),
                InvitationRevoked => gettext("{who} took back the invitation for {whom}"),
                Knocked => gettext("{whom} asks to join"),
                KnockAccepted => gettext("{who} let {whom} in"),
                KnockRetracted => gettext("{whom} no longer asks to join"),
                KnockDenied => gettext("{who} refused {whom}"),
                None | Error | NotImplemented => return Option::None,
            };
            Some(fill(&text, &names))
        }
        TimelineItemContent::ProfileChange(change) => {
            let name = change.displayname_change()?;
            let old = name.old.clone().unwrap_or_else(|| sender.to_owned());
            Some(match &name.new {
                Some(new) => fill(
                    &gettext("{old} is now called {new}"),
                    &[("old", &old), ("new", new)],
                ),
                None => fill(&gettext("{old} removed their name"), &[("old", &old)]),
            })
        }
        TimelineItemContent::OtherState(state) => {
            use AnyOtherStateEventContentChange as C;
            let text = match state.content() {
                C::RoomCreate(_) => gettext("{who} created this room"),
                C::RoomEncryption(_) => gettext("{who} turned on encryption"),
                C::RoomName(_) => gettext("{who} changed the room’s name"),
                C::RoomTopic(_) => gettext("{who} changed the topic"),
                C::RoomAvatar(_) => gettext("{who} changed the room’s picture"),
                C::RoomTombstone(_) => gettext("{who} replaced this room with a new one"),
                C::RoomPinnedEvents(_) => gettext("{who} changed the pinned messages"),
                _ => return None,
            };
            Some(fill(&text, &who))
        }
        TimelineItemContent::CallInvite | TimelineItemContent::RtcNotification { .. } => {
            Some(fill(&gettext("{who} started a call"), &who))
        }
        _ => None,
    }
}

/// One line about a message, for lists, quotes and notifications.
pub fn preview(sender: &str, content: &TimelineItemContent) -> String {
    let Some((kind, body, _)) = text(content) else {
        return event_text(sender, content).unwrap_or_default();
    };
    let line = if kind == "location" {
        gettext("Location")
    } else if body.is_empty() {
        match kind {
            "image" => gettext("Picture"),
            "video" => gettext("Video"),
            "audio" => gettext("Audio"),
            "sticker" => gettext("Sticker"),
            _ => file(content).map_or_else(|| gettext("File"), |f| f.name),
        }
    } else {
        covered(content).unwrap_or(body)
    };
    let mut words = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((end, _)) = words.char_indices().nth(200) {
        words.truncate(end);
        words.push('…');
    }
    words
}

/// Whether this is where the room began to be encrypted.
pub fn starts_encryption(event: &EventTimelineItem) -> bool {
    matches!(
        event.content(),
        TimelineItemContent::OtherState(state)
            if matches!(state.content(), AnyOtherStateEventContentChange::RoomEncryption(_))
    )
}

/// Whether the SDK warns that this wasn't encrypted, as it does for all there
/// was before the room was.
pub fn in_clear(event: &EventTimelineItem) -> bool {
    matches!(
        event.get_shield(false),
        TimelineEventShieldState::Red {
            code: TimelineEventShieldStateCode::SentInClear
        }
    )
}

/// Whether it's from a device that its owner hasn't verified.
fn unverified(event: &EventTimelineItem) -> bool {
    matches!(
        event.get_shield(false),
        TimelineEventShieldState::Red {
            code: TimelineEventShieldStateCode::UnsignedDevice
        }
    )
}

fn shield(event: &EventTimelineItem) -> String {
    use TimelineEventShieldStateCode as Code;
    let code = match event.get_shield(false) {
        TimelineEventShieldState::Red { code } => code,
        // Grey ones are about old backups, and mean nothing to act on.
        _ => return String::new(),
    };
    match code {
        Code::SentInClear => gettext("Not encrypted"),
        Code::UnknownDevice => gettext("Encrypted by an unknown or deleted device"),
        // Said in words: see `unverified`.
        Code::UnsignedDevice => String::new(),
        Code::UnverifiedIdentity => gettext("Encrypted by someone you haven’t verified"),
        Code::VerificationViolation => gettext("The sender’s verified identity has changed"),
        Code::MismatchedSender => gettext("The sender doesn’t match who encrypted this"),
        Code::AuthenticityNotGuaranteed => gettext("This device can’t check who encrypted this"),
    }
}

fn put_poll(dict: &mut Dict, poll: PollResult, me: &UserId) {
    let ended = poll.end_time.is_some();
    let hidden = poll.kind == PollKind::Undisclosed && !ended;
    let mut voters: Vec<&OwnedUserId> = poll.votes.values().flatten().collect();
    voters.sort();
    voters.dedup();
    let answers: Vec<(String, String, u32, bool)> = poll
        .answers
        .iter()
        .map(|answer| {
            let votes = poll.votes.get(&answer.id).map_or(&[][..], Vec::as_slice);
            let count = if hidden { 0 } else { votes.len() as u32 };
            let mine = votes.iter().any(|v| v == me);
            (answer.id.clone(), answer.text.clone(), count, mine)
        })
        .collect();
    put(dict, "poll-question", poll.question.as_str());
    put(dict, "poll-answers", answers);
    put(dict, "poll-voters", voters.len() as u32);
    put(
        dict,
        "poll-choices",
        poll.max_selections.clamp(1, 20) as u32,
    );
    put(dict, "poll-hidden", hidden);
    put(dict, "poll-ended", ended);
    put(dict, "edited", poll.has_been_edited);
}

/// None for an item the window has no use for.
pub fn to_dict(item: &TimelineItem, me: &UserId) -> Dict {
    let mut dict = Dict::new();
    put(&mut dict, "key", item.unique_id().0.as_str());
    let event = match item.kind() {
        TimelineItemKind::Event(event) => event,
        TimelineItemKind::Virtual(VirtualTimelineItem::DateDivider(time)) => {
            put(&mut dict, "kind", "day");
            put(&mut dict, "time", u64::from(time.0));
            return dict;
        }
        TimelineItemKind::Virtual(VirtualTimelineItem::ReadMarker) => {
            put(&mut dict, "kind", "new");
            return dict;
        }
        TimelineItemKind::Virtual(VirtualTimelineItem::TimelineStart) => {
            put(&mut dict, "kind", "start");
            return dict;
        }
    };
    let content = event.content();
    let name = profile_name(event.sender(), event.sender_profile());
    put(&mut dict, "time", u64::from(event.timestamp().0));
    put(&mut dict, "id", id_text(&event.identifier()));
    put(&mut dict, "sender", event.sender().as_str());
    put(
        &mut dict,
        "sender-avatar",
        profile_avatar(event.sender_profile()),
    );
    put(&mut dict, "own", event.is_own());

    let Some((kind, body, markup)) = text(content) else {
        put(&mut dict, "kind", "event");
        put(
            &mut dict,
            "body",
            event_text(&name, content).unwrap_or_default(),
        );
        put(&mut dict, "change", change(content));
        put(&mut dict, "sender-name", name);
        return dict;
    };
    put(&mut dict, "kind", "message");
    put(&mut dict, "sender-name", name);
    put(&mut dict, "type", kind);
    put(&mut dict, "body", body);
    put(&mut dict, "markup", markup);
    let parts = parts(content);
    if !parts.is_empty() {
        put(&mut dict, "parts", parts);
    }
    let (state, error) = match event.send_state() {
        None | Some(EventSendState::Sent { .. }) => ("sent", String::new()),
        Some(EventSendState::NotSentYet { progress }) => {
            // In steps: each one is drawn.
            if let Some(p) = progress
                .as_ref()
                .map(|p| p.progress)
                .filter(|p| p.total > 0)
            {
                let percent = p.current.min(p.total) * 20 / p.total * 5;
                put(&mut dict, "progress", percent as u32);
            }
            ("sending", String::new())
        }
        // The queue tries again by itself once the server is back.
        Some(EventSendState::SendingFailed {
            is_recoverable: true,
            ..
        }) => ("sending", String::new()),
        Some(EventSendState::SendingFailed { error, .. }) => {
            ("failed", why_not_sent(&QueueWedgeError::from(&**error)))
        }
    };
    put(&mut dict, "state", state);
    put(&mut dict, "error", error);
    let edited = content.as_message().is_some_and(|m| m.is_edited());
    put(&mut dict, "edited", edited);
    put(
        &mut dict,
        "editable",
        event.is_editable()
            && matches!(
                kind,
                "text" | "emote" | "image" | "video" | "audio" | "file"
            ),
    );
    if let Some(MessageType::Location(place)) = content.as_message().map(|m| m.msgtype()) {
        put(&mut dict, "geo", place.geo_uri.as_str());
    }
    if let Some(MsgLikeKind::Poll(poll)) = content.as_msglike().map(|m| &m.kind) {
        put_poll(&mut dict, poll.results(), me);
    }
    if let Some(message) = content.as_msglike() {
        if let Some(root) = &message.thread_root {
            put(&mut dict, "thread", root.as_str());
        }
        if let Some(thread) = &message.thread_summary {
            put(&mut dict, "replies", thread.num_replies);
        }
    }
    if let Some(MessageType::Audio(sound)) = content.as_message().map(|m| m.msgtype()) {
        put(&mut dict, "voice", sound.voice.is_some());
        let waveform = sound.audio.as_ref().map(|a| a.waveform.as_slice());
        let waveform = waveform.unwrap_or_default().iter().take(200);
        let waveform: Vec<f64> = waveform
            .map(|v| f64::from(u16::try_from(v.get()).unwrap_or(0)) / 1024.0)
            .collect();
        put(&mut dict, "waveform", waveform);
    }
    // A reply to the user counts as one, even if it doesn't say so.
    let to_me = content.in_reply_to().is_some_and(
        |reply| matches!(&reply.event, TimelineDetails::Ready(original) if original.sender == me),
    );
    let mention = event.is_highlighted() || (to_me && !event.is_own());
    put(&mut dict, "mention", mention);
    let mentions = content.as_message().and_then(|m| m.mentions());
    put(&mut dict, "everyone", mentions.is_some_and(|m| m.room));
    // Including who sent it: that's as far as they have read, too.
    let mut readers: Vec<_> = event
        .read_receipts()
        .iter()
        .filter(|(user, _)| *user != me)
        .collect();
    readers.sort_by_key(|(user, receipt)| (std::cmp::Reverse(receipt.ts), user.as_str()));
    let readers: Vec<(String, u64)> = readers
        .into_iter()
        .map(|(user, receipt)| (user.to_string(), receipt.ts.map_or(0, |t| t.0.into())))
        .collect();
    put(&mut dict, "readers", readers);
    let reactions: Vec<(String, u32, bool)> = event
        .reactions()
        .iter()
        .map(|(emoji, by): (_, &_)| {
            let ours = by.keys().any(|u| u == me);
            (emoji.clone(), by.len() as u32, ours)
        })
        .collect();
    put(&mut dict, "reactions", reactions);
    let reacted: Vec<Vec<String>> = event
        .reactions()
        .iter()
        .map(|(_, by): (_, &_)| by.keys().map(ToString::to_string).collect())
        .collect();
    put(&mut dict, "reacted", reacted);
    put(&mut dict, "shield", shield(event));
    put(&mut dict, "unverified", unverified(event));

    let (mut to, mut to_sender, mut to_body): (String, String, String) = Default::default();
    if let Some(reply) = content.in_reply_to() {
        to = reply.event_id.to_string();
        if let TimelineDetails::Ready(original) = &reply.event {
            to_sender = profile_name(&original.sender, &original.sender_profile);
            to_body = preview(&to_sender, &original.content);
        }
    }
    put(&mut dict, "reply-to", to);
    put(&mut dict, "reply-sender", to_sender);
    put(&mut dict, "reply-body", to_body);

    if let Some(file) = file(content) {
        put(&mut dict, "filename", file.name);
        put(&mut dict, "thumbnail", file.thumbnail.is_some());
        put(&mut dict, "mime", file.mime);
        put(&mut dict, "size", file.size);
        put(&mut dict, "width", file.width);
        put(&mut dict, "height", file.height);
        put(&mut dict, "duration", file.duration);
    }
    dict
}
