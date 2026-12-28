//! What went wrong, in words for the user.

use crate::i18n::{fill, gettext};

/// An error for the caller of a D-Bus method.
pub fn failed(e: impl std::fmt::Display) -> zbus::fdo::Error {
    let whole = format!("{e:#}");
    let said = plain(&whole);
    if said != whole {
        tracing::info!("{whole}");
    }
    zbus::fdo::Error::Failed(said)
}

/// Says what a library's error means. Those have no words for users, and
/// what they are is lost on the way in many places, so this goes by how they
/// are written; anything else stays as it is.
pub fn plain(error: &str) -> String {
    // "[403 / M_FORBIDDEN] You are not invited to this room."
    if let Some((status, code, message)) = answer(error) {
        let message = message.trim();
        return match code {
            "M_LIMIT_EXCEEDED" => {
                gettext("That’s too much at once for the server. Try again in a while.")
            }
            "M_UNKNOWN_TOKEN" | "M_MISSING_TOKEN" => gettext("The server has signed you out"),
            "M_USER_DEACTIVATED" => gettext("This account has been deactivated"),
            "M_TOO_LARGE" => gettext("This is too large for the server"),
            "M_CONSENT_NOT_GIVEN" => gettext("The server wants you to agree to its terms first"),
            "M_UNRECOGNIZED" => gettext("Your server can’t do this"),
            _ if status >= 500 => gettext("The server has a problem. Try again later."),
            _ if message.is_empty() || message.starts_with(['<', '{']) => {
                gettext("The server refused, without saying why")
            }
            _ => fill(
                &gettext("The server says: {message}"),
                &[("message", message)],
            ),
        };
    }
    let has = |parts: &[&str]| parts.iter().any(|part| error.contains(part));
    if has(&["operation timed out", "deadline has elapsed"]) {
        return gettext("The server takes too long to answer");
    }
    if has(&[
        "error sending request",
        "error trying to connect",
        "dns error",
    ]) {
        return gettext("The server can’t be reached. Is there a connection?");
    }
    if has(&[
        "error decoding response body",
        "request or response body error",
    ]) {
        return gettext("The connection broke off");
    }
    error.to_owned()
}

/// A server's answer within an error: its status, code and message.
fn answer(error: &str) -> Option<(u16, &str, &str)> {
    error.match_indices('[').find_map(|(at, _)| {
        let (inside, message) = error[at + 1..].split_once(']')?;
        let (status, code) = inside.split_once(" / ").unwrap_or((inside, ""));
        (status.len() == 3).then_some(())?;
        Some((status.parse().ok()?, code, message))
    })
}

#[cfg(test)]
mod tests {
    use super::plain;

    #[test]
    fn in_plain_words() {
        for (error, wanted) in [
            (
                "could not join: [403 / M_FORBIDDEN] You are not invited to this room.",
                "The server says: You are not invited to this room.",
            ),
            (
                "[502] <non-json bytes>",
                "The server has a problem. Try again later.",
            ),
            (
                "[404] {\"error\":\"no\"}",
                "The server refused, without saying why",
            ),
            (
                "[429 / M_LIMIT_EXCEEDED] Too Many Requests",
                "That’s too much at once for the server. Try again in a while.",
            ),
            (
                "error sending request for url (https://matrix.org/_matrix/client/v3/join/x)",
                "The server can’t be reached. Is there a connection?",
            ),
            (
                "error sending request for url (http://[::1]/): client error (Connect): operation timed out",
                "The server takes too long to answer",
            ),
            ("A name can’t be empty [sic]", "A name can’t be empty [sic]"),
        ] {
            assert_eq!(plain(error), wanted);
        }
    }
}
