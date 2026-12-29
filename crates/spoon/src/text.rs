//! What a message's markup needs before it's shown: covers over spoilers, and
//! a look at where its links really go.

use adw::glib;
use adw::prelude::*;
use sourceview5::prelude::*;
use spoon_dbus::{CODE_END, CODE_START, COVER_END, COVER_START, EMOJI_END, EMOJI_START};

use crate::util::matrix_link;

/// What a click on a cover activates, followed by its number.
pub const COVER_LINK: &str = "spoon-cover:";

/// Draws covers over the parts for which `open` says no; clicking one
/// activates [`COVER_LINK`].
///
/// `n`: how many covers there were before, which counts on.
pub fn cover(markup: &str, n: &mut usize, open: impl Fn(usize) -> bool) -> String {
    if !markup.contains(COVER_START) {
        return markup.to_owned();
    }
    let mut out = String::new();
    let mut rest = markup;
    while let Some((before, after)) = rest.split_once(COVER_START) {
        out.push_str(before);
        let (inside, next) = after.split_once(COVER_END).unwrap_or((after, ""));
        if open(*n) {
            out.push_str(inside);
        } else {
            out.push_str(&format!(
                "<a href=\"{COVER_LINK}{n}\">{}</a>",
                blocks(&emoji(inside).0)
            ));
        }
        *n += 1;
        rest = next;
    }
    out.push_str(rest);
    out
}

/// Where an emoji that's a picture goes: a character that stands for things.
pub const PLACE: char = '\u{FFFC}';

/// Leaves only [`PLACE`] of each emoji that's a picture. Returns their URIs
/// and names as well, in order.
pub fn emoji(markup: &str) -> (String, Vec<(String, String)>) {
    let mut found = Vec::new();
    if !markup.contains(EMOJI_START) {
        return (markup.to_owned(), found);
    }
    let mut out = String::new();
    let mut rest = markup;
    let written = |s: &str| s.replace(PLACE, "");
    while let Some((before, after)) = rest.split_once(EMOJI_START) {
        out.push_str(&written(before));
        let (inside, next) = after.split_once(EMOJI_END).unwrap_or((after, ""));
        let (uri, name) = inside.split_once('\n').unwrap_or((inside, ""));
        out.push(PLACE);
        found.push((uri.replace("&amp;", "&"), name.to_owned()));
        rest = next;
    }
    out.push_str(&written(rest));
    (out, found)
}

/// The links to people in it, as text in `color` rather than like links, and
/// where they are in the text that shows, in bytes.
pub fn people(markup: &str, color: &str) -> (String, Vec<(usize, usize)>) {
    let mut out = String::new();
    let mut found = Vec::new();
    let mut rest = markup;
    let mut at = 0;
    while let Some((before, after)) = rest.split_once("<a href=\"") {
        let Some((uri, link)) = after.split_once("\">") else {
            break;
        };
        let (inside, next) = link.split_once("</a>").unwrap_or((link, ""));
        out.push_str(before);
        at += shown_len(before);
        let to = matrix_link(&uri.replace("&amp;", "&"));
        let person = to.is_some_and(|(who, message)| who.starts_with('@') && message.is_none());
        let end = at + shown_len(inside);
        if person && end > at {
            found.push((at, end));
            out.push_str(&format!(
                "<a href=\"{uri}\"><span underline=\"none\" {color}>{inside}</span></a>"
            ));
        } else {
            out.push_str(&format!("<a href=\"{uri}\">{inside}</a>"));
        }
        at = end;
        rest = next;
    }
    out.push_str(rest);
    (out, found)
}

/// How many bytes of text a piece of markup makes.
fn shown_len(markup: &str) -> usize {
    let mut len = 0;
    let mut rest = markup;
    while let Some(at) = rest.find(['<', '&']) {
        len += at;
        let (tag, end) = (rest[at..].starts_with('<'), &rest[at + 1..]);
        let Some((name, next)) = end.split_once(if tag { '>' } else { ';' }) else {
            return len;
        };
        if !tag {
            len += match name.strip_prefix('#') {
                None => 1,
                Some(n) => {
                    let n = match n.strip_prefix('x') {
                        Some(hex) => u32::from_str_radix(hex, 16),
                        None => n.parse(),
                    };
                    n.ok().and_then(char::from_u32).map_or(0, char::len_utf8)
                }
            };
        }
        rest = next;
    }
    len + rest.len()
}

/// Where a text says `@room`, in bytes.
pub fn everyone(text: &str) -> Vec<(usize, usize)> {
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    text.match_indices("@room")
        .map(|(at, all)| (at, at + all.len()))
        .filter(|(at, end)| {
            !word(text[..*at].chars().next_back()) && !word(text[*end..].chars().next())
        })
        .collect()
}

/// Colors the code in blocks that say their language, for a light or dark
/// window.
pub fn color(markup: &str, dark: bool) -> String {
    if !markup.contains(CODE_START) {
        return markup.to_owned();
    }
    let mut out = String::new();
    let mut rest = markup;
    while let Some((before, after)) = rest.split_once(CODE_START) {
        out.push_str(before);
        let (block, next) = after.split_once(CODE_END).unwrap_or((after, ""));
        let (language, code) = block.split_once('\n').unwrap_or(("", block));
        // Code ends in a new line, which a bubble needn't.
        let code = code.trim_end_matches('\n');
        out.push_str(&highlight(language, code, dark).unwrap_or_else(|| code.to_owned()));
        rest = next;
    }
    out.push_str(rest);
    out
}

/// Longer code than this is left as it is: it takes a while.
const CODE_LIMIT: usize = 20_000;

/// The code with colors, or None if there's no telling which.
fn highlight(language: &str, markup: &str, dark: bool) -> Option<String> {
    // With tags in it, it's more than code.
    if markup.len() > CODE_LIMIT || markup.contains('<') {
        return None;
    }
    let code = adw::gtk::pango::parse_markup(markup, '\0').ok()?.1;
    let languages = sourceview5::LanguageManager::default();
    let language = match language.to_ascii_lowercase().as_str() {
        // What people call them.
        "bash" | "shell" | "console" | "zsh" => "sh",
        "py" => "python3",
        "python" => "python3",
        "rs" => "rust",
        "c++" => "cpp",
        "c#" | "cs" | "csharp" => "c-sharp",
        "javascript" => "js",
        "ts" => "typescript",
        "yml" => "yaml",
        "md" => "markdown",
        "rb" => "ruby",
        "golang" => "go",
        "patch" => "diff",
        other => other,
    }
    .to_owned();
    let language = languages.language(&language)?;
    let schemes = sourceview5::StyleSchemeManager::default();
    let scheme = schemes.scheme(if dark { "Adwaita-dark" } else { "Adwaita" })?;
    let buffer = sourceview5::Buffer::with_language(&language);
    buffer.set_style_scheme(Some(&scheme));
    buffer.set_highlight_matching_brackets(false);
    buffer.set_text(&code);
    let (mut at, end) = buffer.bounds();
    buffer.ensure_highlight(&at, &end);
    let mut out = String::new();
    while at < end {
        let mut next = at;
        if !next.forward_to_tag_toggle(None::<&adw::gtk::TextTag>) {
            next = end;
        }
        let mut attributes = String::new();
        for tag in at.tags() {
            // The later ones win, as in a text view.
            if tag.is_foreground_set()
                && let Some(c) = tag.foreground_rgba()
            {
                let part = |v: f32| (v * 255.0).round() as u8;
                let (r, g, b) = (part(c.red()), part(c.green()), part(c.blue()));
                attributes = format!(" foreground=\"#{r:02x}{g:02x}{b:02x}\"");
            }
        }
        let text = glib::markup_escape_text(&buffer.text(&at, &next, true));
        if attributes.is_empty() {
            out.push_str(&text);
        } else {
            out.push_str(&format!("<span{attributes}>{text}</span>"));
        }
        at = next;
    }
    Some(out)
}

/// As long as the text, saying nothing, and breaking into lines like it.
fn blocks(markup: &str) -> String {
    let mut out = String::new();
    let (mut tag, mut entity) = (false, false);
    for c in markup.chars() {
        match c {
            '<' => tag = true,
            '>' if tag => tag = false,
            _ if tag => {}
            '&' => entity = true,
            ';' if entity => {
                entity = false;
                out.push('█');
            }
            _ if entity => {}
            c if c.is_whitespace() => out.push(' '),
            _ => out.push('█'),
        }
    }
    // Something to click.
    if out.trim().is_empty() {
        out.push('█');
    }
    out
}

/// The host an address leads to, if it reads like an address.
fn host(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() || text.contains(char::is_whitespace) {
        return None;
    }
    let rest = text
        .split_once("://")
        .map_or(text, |(_, rest)| rest)
        .split(['/', '?', '#'])
        .next()?;
    let host = rest.rsplit('@').next()?.split(':').next()?;
    let name = host.strip_prefix("www.").unwrap_or(host).to_lowercase();
    let end = name.rsplit('.').next()?;
    // Like "example.org", not "e.g." or "v1.2".
    let fits = name.contains('.')
        && !name.starts_with('.')
        && end.len() > 1
        && end.chars().all(|c| c.is_alphabetic());
    fits.then_some(name)
}

/// If the link to `uri` reads like an address on another site: that text.
pub fn disguised(markup: &str, uri: &str) -> Option<String> {
    let real = host(uri)?;
    let open = format!("<a href=\"{}\">", glib::markup_escape_text(uri));
    let mut rest = markup;
    while let Some((_, after)) = rest.split_once(&open) {
        let (inside, next) = after.split_once("</a>").unwrap_or((after, ""));
        let mut shown = String::new();
        let mut tag = false;
        for c in inside.chars() {
            match c {
                '<' => tag = true,
                '>' => tag = false,
                c if !tag => shown.push(c),
                _ => {}
            }
        }
        let shown = shown.replace("&amp;", "&");
        if host(&shown).is_some_and(|h| h != real) {
            return Some(shown);
        }
        rest = next;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn people_and_everyone() {
        let ann = "https://matrix.to/#/@ann:b.org";
        let markup = format!(
            "<b>é &amp; &#39;</b> <a href=\"{ann}\">@Ann &lt;3</a>, \
             <a href=\"https://b.org\">b</a> <a href=\"matrix:u/ben:b.org\"><i>Ben</i></a>!"
        );
        let (out, found) = people(&markup, "alpha=\"80%\"");
        let plain = out
            .replace("<a href", "<span face")
            .replace("</a>", "</span>");
        let text = adw::gtk::pango::parse_markup(&plain, '\0');
        let text = text.unwrap().1;
        let found: Vec<&str> = found.iter().map(|(a, b)| &text[*a..*b]).collect();
        assert_eq!(found, ["@Ann <3", "Ben"]);
        assert!(out.contains("<a href=\"https://b.org\">b</a>"));
        assert!(people("no one", "").1.is_empty());
        assert_eq!(everyone("@room, me@room and @roomy"), [(0, 5)]);
    }

    #[test]
    fn covers_say_nothing() {
        let markup =
            format!("a {COVER_START}<b>x &amp;</b> y{COVER_END} b {COVER_START}z{COVER_END}");
        assert_eq!(
            cover(&markup, &mut 0, |n| n == 1),
            "a <a href=\"spoon-cover:0\">█ █ █</a> b z"
        );
        assert_eq!(cover("plain", &mut 0, |_| false), "plain");
    }

    #[test]
    fn emoji_that_are_pictures() {
        let cat = format!("{EMOJI_START}mxc://a.b/c\n:cat:{EMOJI_END}");
        let (markup, found) = emoji(&format!("<b>hi {PLACE}{cat}</b>{cat}!"));
        assert_eq!(markup, format!("<b>hi {PLACE}</b>{PLACE}!"));
        assert_eq!(found.len(), 2);
        assert_eq!(found[0], ("mxc://a.b/c".into(), ":cat:".into()));
        // Covered up, it looks like any other character.
        let covered = format!("{COVER_START}{cat}{COVER_END}");
        assert!(!cover(&covered, &mut 0, |_| false).contains("mxc"));
    }

    #[test]
    fn links_that_say_something_else() {
        let link = |to: &str, shown: &str| {
            let markup = format!("see <a href=\"{to}\">{shown}</a>");
            disguised(&markup, to)
        };
        assert_eq!(
            link("https://evil.example/x", "https://<b>good.example</b>").as_deref(),
            Some("https://good.example")
        );
        assert_eq!(
            link("https://evil.example", "good.example").as_deref(),
            Some("good.example")
        );
        for (to, shown) in [
            ("https://good.example/a", "https://good.example/a"),
            ("https://www.good.example/a", "good.example"),
            ("https://good.example", "this page"),
            ("https://good.example", "v1.2"),
            ("https://good.example", "e.g."),
        ] {
            assert_eq!(link(to, shown), None, "{shown}");
        }
        // The user name in front is no host.
        assert!(link("https://good.example@evil.example", "https://good.example").is_some());
    }
}
