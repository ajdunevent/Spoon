//! Markdown for what's being written, for those who don't know it by heart.

use crate::i18n::gettext;

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    /// Goes around a part of the text.
    Around(&'static str),
    /// Goes before each line.
    Lines(&'static str),
    Numbers,
    Block,
}

/// What there is, by the name of its action, and how the menu shows it: the
/// way it's written.
pub fn all() -> Vec<(&'static str, String, Kind)> {
    let around =
        |mark: &'static str, name: String| (format!("{mark}{name}{mark}"), Kind::Around(mark));
    let lines = |mark: &'static str, name: String| (format!("{mark}{name}"), Kind::Lines(mark));
    let of = |action, (label, kind)| (action, label, kind);
    vec![
        of("italics", around("*", gettext("Italics"))),
        of("bold", around("**", gettext("Bold"))),
        of("strikethrough", around("~", gettext("Strikethrough"))),
        of("spoiler", around("||", gettext("Spoiler"))),
        of("code", around("`", gettext("Code"))),
        of(
            "block",
            (format!("```{}```", gettext("Code Block")), Kind::Block),
        ),
        of("quote", lines("> ", gettext("Quote"))),
        of("list", lines("- ", gettext("List"))),
        of(
            "numbers",
            (format!("1. {}", gettext("Numbered List")), Kind::Numbers),
        ),
    ]
}

/// A change to a text, all in characters: what to put in place of which part,
/// and what's selected then.
#[derive(Debug, PartialEq)]
pub struct Change {
    pub part: (usize, usize),
    pub text: String,
    pub select: (usize, usize),
}

/// Formats what's selected in `text`, from `from` to `to`, or makes a place
/// to write in.
pub fn change(text: &str, from: usize, to: usize, kind: Kind) -> Change {
    let all: Vec<char> = text.chars().collect();
    let (mut from, mut to) = (from.min(all.len()), to.min(all.len()));
    let line_start = |at: usize| {
        all[..at]
            .iter()
            .rposition(|c| *c == '\n')
            .map_or(0, |n| n + 1)
    };
    let line_end = |at: usize| {
        all[at..]
            .iter()
            .position(|c| *c == '\n')
            .map_or(all.len(), |n| at + n)
    };
    if let Kind::Around(mark) = kind {
        // With a space on the inside it wouldn't count.
        while from < to && all[from].is_whitespace() {
            from += 1;
        }
        while from < to && all[to - 1].is_whitespace() {
            to -= 1;
        }
        let inside: String = all[from..to].iter().collect();
        let start = from + mark.chars().count();
        return Change {
            part: (from, to),
            text: format!("{mark}{inside}{mark}"),
            select: (start, start + to - from),
        };
    }
    // Whole lines, but not the one after a line that's selected to its end.
    let cursor = (from == to).then_some(from);
    if to > from && all[to - 1] == '\n' {
        to -= 1;
    }
    from = line_start(from);
    to = line_end(to);
    let inside: String = all[from..to].iter().collect();
    // A line right after it would be taken for a part of it.
    let after = match all.get(to + 1) {
        Some(c) if *c != '\n' && kind != Kind::Block => "\n",
        _ => "",
    };
    if kind == Kind::Block {
        let len = inside.chars().count();
        let start = cursor.map_or(from + 4, |at| at + 4);
        return Change {
            part: (from, to),
            text: format!("```\n{inside}\n```"),
            select: (start, cursor.map_or(from + 4 + len, |at| at + 4)),
        };
    }
    let mut count = 0;
    let lines: Vec<String> = inside
        .split('\n')
        .map(|line| {
            if line.trim().is_empty() && inside.contains('\n') && kind != Kind::Lines("> ") {
                return line.to_owned();
            }
            count += 1;
            match kind {
                Kind::Numbers => format!("{count}. {line}"),
                Kind::Lines(mark) => format!("{mark}{line}"),
                _ => line.to_owned(),
            }
        })
        .collect();
    let new = lines.join("\n");
    let len = new.chars().count();
    // Where it was in the line, or behind it all.
    let grown = len - inside.chars().count();
    let at = cursor.map_or(from + len, |at| at + grown);
    Change {
        part: (from, to),
        text: format!("{new}{after}"),
        select: (at, at),
    }
}

/// The address someone means, if it can be one.
pub fn address(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() || text.contains(char::is_whitespace) {
        return None;
    }
    const SCHEMES: [&str; 8] = [
        "https:", "http:", "mailto:", "matrix:", "tel:", "xmpp:", "ftp:", "geo:",
    ];
    let small = text.to_lowercase();
    if let Some(scheme) = SCHEMES.iter().find(|s| small.starts_with(**s)) {
        let rest = small[scheme.len()..].trim_start_matches('/');
        return (!rest.is_empty()).then(|| text.to_owned());
    }
    let host = text.split(['/', '?', '#']).next()?;
    let dotted = |name: &str| {
        let mut parts = name.split('.');
        name.contains('.') && parts.all(|p| !p.is_empty())
    };
    match host.split_once('@') {
        Some((who, at)) if !who.is_empty() && dotted(at) && host == text => {
            Some(format!("mailto:{text}"))
        }
        None if dotted(host.split(':').next()?) => Some(format!("https://{text}")),
        _ => None,
    }
}

/// The link in Markdown, or just the address if it's to show as that.
pub fn link(shown: &str, address: &str) -> String {
    let shown = shown.split_whitespace().collect::<Vec<_>>().join(" ");
    let address = address
        .replace('(', "%28")
        .replace(')', "%29")
        .replace('<', "%3C")
        .replace('>', "%3E");
    if shown.is_empty() {
        return address;
    }
    let shown = shown.replace('[', "\\[").replace(']', "\\]");
    format!("[{shown}]({address})")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `[` and `]` are around what's selected, before and after.
    fn check(before: &str, kind: Kind, after: &str) {
        let read = |marked: &str| {
            let from = marked.chars().position(|c| c == '[').unwrap();
            let to = marked.chars().position(|c| c == ']').unwrap() - 1;
            (marked.replace(['[', ']'], ""), from, to)
        };
        let (text, from, to) = read(before);
        let change = change(&text, from, to, kind);
        let (start, end) = change.part;
        let part = |a: usize, b: usize| text.chars().skip(a).take(b - a).collect::<String>();
        let new = part(0, start) + &change.text + &part(end, text.chars().count());
        assert_eq!(
            (new, change.select.0, change.select.1),
            read(after),
            "{before}"
        );
    }

    #[test]
    fn formatting() {
        check("é [ab ]c", Kind::Around("**"), "é **[ab]** c");
        check("a []", Kind::Around("*"), "a *[]*");
        check("a\nb[]c\nd", Kind::Lines("> "), "a\n> b[]c\n\nd");
        check("[]", Kind::Lines("- "), "- []");
        check("x\n[a\n\nb\n]y", Kind::Numbers, "x\n1. a\n\n2. b[]\n\ny");
        check("a\n[b\nc]", Kind::Block, "a\n```\n[b\nc]\n```");
        check("[]", Kind::Block, "```\n[]\n```");
    }

    #[test]
    fn links() {
        assert_eq!(address(" b.org/x "), Some("https://b.org/x".into()));
        assert_eq!(address("a@b.org"), Some("mailto:a@b.org".into()));
        assert_eq!(address("HTTPS://b.org"), Some("HTTPS://b.org".into()));
        for not in [
            "",
            "https://",
            "b",
            "b org",
            "javascript:x",
            "b..org",
            "@a.b",
        ] {
            assert_eq!(address(not), None, "{not}");
        }
        assert_eq!(
            link("a [b]\nc", "https://b.org/(x)"),
            "[a \\[b\\] c](https://b.org/%28x%29)"
        );
        assert_eq!(link(" ", "https://b.org"), "https://b.org");
    }
}
