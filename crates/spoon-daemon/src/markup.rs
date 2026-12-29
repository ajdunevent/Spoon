//! Message text as Pango markup, made from Matrix HTML or plain text.
//!
//! Nothing from the message gets into the markup unescaped, and only a fixed
//! set of tags comes out, so a message can't do more than look like text.

use linkify::{LinkFinder, LinkKind};
use ruma::html::matrix::MatrixElement;
use ruma::html::{Html, NodeRef, SanitizerConfig};

/// Around text its sender covered up. They're for private use, so no text has
/// a meaning for them; what comes in loses them.
use spoon_dbus::Part;
pub use spoon_dbus::{CODE_END, CODE_START, COVER_END, COVER_START, EMOJI_END, EMOJI_START};

pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            // Pango refuses control characters.
            c if c.is_control() && c != '\n' && c != '\t' => {}
            COVER_START | COVER_END | CODE_START | CODE_END | EMOJI_START | EMOJI_END => {}
            c => out.push(c),
        }
    }
    out
}

/// Plain text, with links that can be clicked.
pub fn from_plain(text: &str) -> String {
    let mut out = String::new();
    for span in LinkFinder::new().spans(text) {
        let shown = escape(span.as_str());
        match span.kind() {
            Some(LinkKind::Url) => {
                out.push_str(&format!("<a href=\"{shown}\">{shown}</a>"));
            }
            Some(LinkKind::Email) => {
                out.push_str(&format!("<a href=\"mailto:{shown}\">{shown}</a>"));
            }
            _ => out.push_str(&shown),
        }
    }
    out
}

pub fn from_html(html: &str) -> String {
    let html = Html::parse(html);
    // Also limits how deep it goes, which the recursion below relies on.
    html.sanitize_with(&SanitizerConfig::compat().remove_reply_fallback());
    let mut writer = Writer::default();
    for node in html.children() {
        writer.node(&node);
    }
    writer.out.trim().to_owned()
}

/// The parts of a message that go below each other. None if it's all one text.
pub fn parts(html: &str) -> Vec<Part> {
    let html = Html::parse(html);
    html.sanitize_with(&SanitizerConfig::compat().remove_reply_fallback());
    let mut parts = Parts::default();
    for node in html.children() {
        parts.node(&node);
    }
    parts.end();
    match parts.all.as_slice() {
        [(kind, 0, 0, _, _)] if kind == "text" => Vec::new(),
        _ => parts.all,
    }
}

#[derive(Default)]
struct Parts {
    all: Vec<Part>,
    /// What's being written.
    text: Writer,
    /// Numbers for ordered lists, None for bullets.
    lists: Vec<Option<i64>>,
    quotes: u32,
    /// The bullet or number that the next part gets.
    mark: String,
}

impl Parts {
    fn add(&mut self, kind: &str, markup: String) {
        let lists = u32::try_from(self.lists.len()).unwrap_or(0);
        let mark = std::mem::take(&mut self.mark);
        self.all
            .push((kind.to_owned(), lists, self.quotes, mark, markup));
    }

    /// What's written so far is a part.
    fn end(&mut self) {
        let text = std::mem::take(&mut self.text).out.trim().to_owned();
        if !text.is_empty() {
            self.add("text", text);
        }
    }

    fn children(&mut self, node: &NodeRef) {
        self.end();
        for child in node.children() {
            self.node(&child);
        }
        self.end();
    }

    fn list(&mut self, first: Option<i64>, node: &NodeRef) {
        self.end();
        self.lists.push(first);
        self.children(node);
        self.lists.pop();
    }

    fn node(&mut self, node: &NodeRef) {
        let element = node.as_element().map(|e| e.to_matrix().element);
        match element {
            Some(MatrixElement::P | MatrixElement::Div(_)) => self.children(node),
            Some(MatrixElement::H(_)) => {
                self.end();
                self.text.wrap("<b>", "</b>", node);
                self.end();
            }
            Some(MatrixElement::Blockquote) => {
                self.end();
                self.quotes += 1;
                self.children(node);
                self.quotes -= 1;
            }
            Some(MatrixElement::Hr) => {
                self.end();
                self.add("line", String::new());
            }
            Some(MatrixElement::Ul) => self.list(None, node),
            Some(MatrixElement::Ol(list)) => self.list(Some(list.start.unwrap_or(1)), node),
            Some(MatrixElement::Li) if !self.lists.is_empty() => {
                self.end();
                self.mark = match self.lists.last_mut() {
                    Some(Some(n)) => {
                        let mark = format!("{n}.");
                        *n = n.saturating_add(1);
                        mark
                    }
                    _ => "•".to_owned(),
                };
                self.children(node);
                if !self.mark.is_empty() {
                    // It has nothing in it.
                    self.add("text", String::new());
                }
            }
            Some(MatrixElement::Pre) => {
                self.end();
                let mut code = Writer {
                    in_pre: true,
                    ..Writer::default()
                };
                code.children(node);
                let code = code.out.trim_end_matches('\n');
                let code = match language(node) {
                    Some(l) => format!("{CODE_START}{}\n{code}{CODE_END}", escape(&l)),
                    None => code.to_owned(),
                };
                self.add("code", code);
            }
            // Any of those within a word or a table is only text there.
            _ => self.text.node(node),
        }
    }
}

/// One line's worth of text from markup, without what's covered up. None if
/// nothing is.
pub fn covered(html: &str) -> Option<String> {
    let markup = from_html(html);
    if !markup.contains(COVER_START) {
        return None;
    }
    let mut out = String::new();
    let (mut hidden, mut tag, mut uri) = (false, false, false);
    for c in markup.chars() {
        match c {
            EMOJI_START => uri = true,
            '\n' if uri => uri = false,
            _ if uri => {}
            EMOJI_END => {}
            COVER_START => {
                hidden = true;
                out.push_str("▒▒▒");
            }
            COVER_END => hidden = false,
            '<' => tag = true,
            '>' => tag = false,
            c if !hidden && !tag => out.push(c),
            _ => {}
        }
    }
    let plain = out
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&");
    Some(plain)
}

/// The language of the code in a block, if its sender said.
fn language(pre: &NodeRef) -> Option<String> {
    let code = pre.children().find_map(|n| {
        let matrix = n.as_element()?.to_matrix().element;
        match matrix {
            MatrixElement::Code(code) => code.language,
            _ => None,
        }
    })?;
    let language = code.to_string();
    let fine = |c: char| c.is_ascii_alphanumeric() || "+-#._".contains(c);
    (!language.is_empty() && language.chars().all(fine)).then_some(language)
}

#[derive(Default)]
struct Writer {
    out: String,
    in_link: bool,
    in_pre: bool,
    in_cover: bool,
    /// Numbers for ordered lists, None for bullets.
    lists: Vec<Option<i64>>,
    /// How long it was after the last bullet: what's next goes beside that.
    bullet: usize,
}

impl Writer {
    /// What's written so far, up to the last text: tags after it don't count.
    fn written(&self) -> &str {
        let mut rest = self.out.as_str();
        while rest.len() > self.bullet && rest.ends_with('>') && !rest.ends_with("/a>") {
            let Some(start) = rest.rfind('<') else { break };
            rest = &rest[..start];
        }
        rest
    }

    fn at_line_start(&self) -> bool {
        let rest = self.written();
        let bullet = self.bullet > 0 && rest.len() == self.bullet;
        bullet || rest.is_empty() || rest.ends_with('\n')
    }

    /// Starts a new line unless at the start of one.
    fn line(&mut self) {
        while self.out.len() > self.bullet && self.out.ends_with(' ') {
            self.out.pop();
        }
        if !self.at_line_start() {
            self.out.push('\n');
        }
    }

    fn children(&mut self, node: &NodeRef) {
        for child in node.children() {
            self.node(&child);
        }
    }

    fn wrap(&mut self, open: &str, close: &str, node: &NodeRef) {
        self.out.push_str(open);
        self.children(node);
        self.out.push_str(close);
    }

    fn block(&mut self, open: &str, close: &str, node: &NodeRef) {
        self.line();
        self.out.push_str(open);
        let start = self.out.len();
        self.children(node);
        // The last line's end is for what comes after.
        let kept = self.out.trim_end_matches('\n').len().max(start);
        self.out.truncate(kept);
        self.out.push_str(close);
        self.line();
    }

    fn text(&mut self, text: &str) {
        if self.in_pre {
            self.out.push_str(&escape(text));
            return;
        }
        // As browsers do: any run of white space is one space, and none
        // starts a line.
        let mut collapsed = String::new();
        let mut space = self.at_line_start() || self.written().ends_with(' ');
        for c in text.chars() {
            if c.is_ascii_whitespace() {
                if !space {
                    collapsed.push(' ');
                }
                space = true;
            } else {
                collapsed.push(c);
                space = false;
            }
        }
        if self.in_link {
            self.out.push_str(&escape(&collapsed));
        } else {
            self.out.push_str(&from_plain(&collapsed));
        }
    }

    fn node(&mut self, node: &NodeRef) {
        if let Some(text) = node.as_text() {
            self.text(&text.borrow());
            return;
        }
        let Some(element) = node.as_element() else {
            return;
        };
        match element.to_matrix().element {
            MatrixElement::B | MatrixElement::Strong => self.wrap("<b>", "</b>", node),
            MatrixElement::I | MatrixElement::Em => self.wrap("<i>", "</i>", node),
            MatrixElement::U => self.wrap("<u>", "</u>", node),
            MatrixElement::Del | MatrixElement::S => self.wrap("<s>", "</s>", node),
            MatrixElement::Sup => self.wrap("<sup>", "</sup>", node),
            MatrixElement::Sub => self.wrap("<sub>", "</sub>", node),
            // The block around it says so already.
            MatrixElement::Code(_) if self.in_pre => self.children(node),
            MatrixElement::Code(_) => self.wrap("<tt>", "</tt>", node),
            MatrixElement::Pre => {
                let outer = std::mem::replace(&mut self.in_pre, true);
                match language(node) {
                    Some(language) if !self.in_cover => {
                        let open = format!("<tt>{CODE_START}{}\n", escape(&language));
                        self.block(&open, &format!("{CODE_END}</tt>"), node);
                    }
                    _ => self.block("<tt>", "</tt>", node),
                }
                self.in_pre = outer;
            }
            MatrixElement::H(_) => self.block("<b>", "</b>", node),
            MatrixElement::Blockquote => self.block("<i>", "</i>", node),
            MatrixElement::Br => self.out.push('\n'),
            MatrixElement::Hr => {
                self.line();
                self.out.push_str("―――\n");
            }
            MatrixElement::P | MatrixElement::Div(_) => self.block("", "", node),
            MatrixElement::Ul => {
                self.lists.push(None);
                self.block("", "", node);
                self.lists.pop();
            }
            MatrixElement::Ol(list) => {
                self.lists.push(Some(list.start.unwrap_or(1)));
                self.block("", "", node);
                self.lists.pop();
            }
            MatrixElement::Li => {
                if self.bullet > 0 && self.out.len() == self.bullet {
                    self.out.push('\n');
                }
                self.line();
                for _ in 1..self.lists.len() {
                    self.out.push_str("    ");
                }
                let bullet = match self.lists.last_mut() {
                    Some(Some(n)) => {
                        let bullet = format!("{n}.\u{a0}");
                        *n = n.saturating_add(1);
                        bullet
                    }
                    _ => "•\u{a0}".to_owned(),
                };
                // Not left behind when a long word goes to the next line.
                self.out.push_str(&bullet);
                self.bullet = self.out.len();
                self.children(node);
                if self.out.len() == self.bullet {
                    self.out.push('\n');
                }
                self.bullet = 0;
            }
            MatrixElement::A(anchor) if !self.in_link && anchor.href.is_some() => {
                let href = element
                    .attrs
                    .borrow()
                    .iter()
                    .find(|a| &*a.name.local == "href")
                    .map(|a| a.value.to_string())
                    .unwrap_or_default();
                self.in_link = true;
                self.wrap(&format!("<a href=\"{}\">", escape(&href)), "</a>", node);
                self.in_link = false;
            }
            MatrixElement::Span(span) if span.spoiler.is_some() && !self.in_cover => {
                let why = span.spoiler.map(|s| s.to_string()).unwrap_or_default();
                if !why.trim().is_empty() {
                    self.text(&format!("{} ", why.trim()));
                }
                self.in_cover = true;
                self.wrap(&COVER_START.to_string(), &COVER_END.to_string(), node);
                self.in_cover = false;
            }
            // Such as an emoji of the sender's own.
            MatrixElement::Img(image) => {
                let emoji = element
                    .attrs
                    .borrow()
                    .iter()
                    .any(|a| &*a.name.local == "data-mx-emoticon");
                let name = image.alt.or(image.title).map(|n| n.replace('\n', " "));
                let name = escape(name.as_deref().unwrap_or_default());
                match image.src {
                    Some(uri) if emoji && uri.is_valid() => {
                        let uri = escape(uri.as_str());
                        self.out
                            .push_str(&format!("{EMOJI_START}{uri}\n{name}{EMOJI_END}"));
                    }
                    _ => self.out.push_str(&name),
                }
            }
            MatrixElement::Tr => self.block("", "", node),
            MatrixElement::Td | MatrixElement::Th => {
                self.children(node);
                self.out.push('\t');
            }
            _ => self.children(node),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_escaped_and_linked() {
        assert_eq!(from_plain("a < b & c"), "a &lt; b &amp; c");
        assert_eq!(
            from_plain("see https://example.org/?a=1&b=2."),
            "see <a href=\"https://example.org/?a=1&amp;b=2\">https://example.org/?a=1&amp;b=2</a>."
        );
    }

    #[test]
    fn code_says_its_language() {
        assert_eq!(
            from_html(
                "<p>So:</p><pre><code class=\"language-rust\">let a = &amp;b;\n</code></pre>"
            ),
            format!("So:\n<tt>{CODE_START}rust\nlet a = &amp;b;{CODE_END}</tt>")
        );
    }

    #[test]
    fn html_becomes_markup() {
        assert_eq!(
            from_html("<p>a <strong>b</strong></p><p>c</p>"),
            "a <b>b</b>\nc"
        );
        assert_eq!(
            from_html("x<ul><li>one</li><li>two</li></ul>y"),
            "x\n•\u{a0}one\n•\u{a0}two\ny"
        );
        assert_eq!(
            from_html("<ol start=\"3\"><li>a</li><li>b</li></ol>"),
            "3.\u{a0}a\n4.\u{a0}b"
        );
        assert_eq!(
            from_html("<pre><code>a\n  b &lt;</code></pre>"),
            "<tt>a\n  b &lt;</tt>"
        );
        assert_eq!(
            from_html("<a href=\"https://matrix.to/#/@a:b.org\">A</a>, hi"),
            "<a href=\"https://matrix.to/#/@a:b.org\">A</a>, hi"
        );
    }

    #[test]
    fn lines_and_spaces() {
        let shown = |html: &str| from_html(html).replace('\u{a0}', "_");
        // As Markdown is turned into HTML: with line breaks between blocks.
        assert_eq!(
            shown("<p>a</p>\n<pre><code>b\n</code></pre>\n<p>c</p>\n"),
            "a\n<tt>b</tt>\nc"
        );
        assert_eq!(
            shown("<blockquote>\n<p>a</p>\n</blockquote>\n<h1>b</h1>"),
            "<i>a</i>\n<b>b</b>"
        );
        assert_eq!(shown("a <b> b</b> c"), "a <b>b</b> c");
        // Blocks in a list, empty ones, and lists in lists.
        assert_eq!(
            shown(
                "<ul>\n<li>\n<p>a</p>\n</li>\n<li></li>\n<li><ul><li><b>c</b></li></ul></li>\n</ul>\n<h1>d</h1>"
            ),
            "•_a\n•_\n•_\n    •_<b>c</b>\n<b>d</b>"
        );
        assert_eq!(
            shown("<pre><code class=\"language-c\"></code></pre>"),
            format!("<tt>{CODE_START}c\n{CODE_END}</tt>")
        );
    }

    #[test]
    fn in_parts() {
        let shown = |html: &str| -> Vec<String> {
            let parts = parts(html).into_iter();
            parts
                .map(|(kind, lists, quotes, mark, text)| {
                    format!("{kind} {lists} {quotes} {mark} {text}")
                })
                .collect()
        };
        assert!(shown("a <b>b</b><br>c").is_empty());
        assert!(shown("<p>a</p>\n").is_empty());
        assert_eq!(
            shown(
                "<h1>a</h1>\n<ul>\n<li>b\n<ol start=\"9\"><li><p>c</p><p>d</p></li></ol></li>\n\
                 <li></li>\n</ul>\n<blockquote>\n<p>e</p>\n<ul><li>f</li></ul></blockquote><hr>g"
            ),
            [
                "text 0 0  <b>a</b>",
                "text 1 0 • b",
                "text 2 0 9. c",
                "text 2 0  d",
                "text 1 0 • ",
                "text 0 1  e",
                "text 1 1 • f",
                "line 0 0  ",
                "text 0 0  g",
            ]
        );
        assert_eq!(
            shown("<pre><code class=\"language-c\">a &lt;\n  b\n</code></pre><pre>c</pre>"),
            [
                format!("code 0 0  {CODE_START}c\na &lt;\n  b{CODE_END}"),
                "code 0 0  c".to_owned()
            ]
        );
        // Where a block can't be a part of its own, it's as before.
        assert!(shown("<b><p>a</p><p>b</p></b>").is_empty());
    }

    #[test]
    fn covers_and_emoji() {
        let html = "It was <span data-mx-spoiler=\"the end\">the <b>butler</b> &amp; co</span>!";
        assert_eq!(
            from_html(html),
            format!("It was the end {COVER_START}the <b>butler</b> &amp; co{COVER_END}!")
        );
        assert_eq!(covered(html).unwrap(), "It was the end ▒▒▒!");
        assert_eq!(covered("<b>plain</b>"), None);
        // Nobody else gets to write them.
        assert_eq!(from_plain(&format!("a{COVER_START}b")), "ab");
        let emoji = "hi <img data-mx-emoticon src=\"mxc://a.b/c\" alt=\":cat:\"> there";
        assert_eq!(
            from_html(emoji),
            format!("hi {EMOJI_START}mxc://a.b/c\n:cat:{EMOJI_END} there")
        );
        assert_eq!(
            covered(&format!("{emoji} <span data-mx-spoiler>x</span>")).unwrap(),
            "hi :cat: there ▒▒▒"
        );
        // Any other picture is only its name, and so is one from elsewhere.
        let other = "<img src=\"mxc://a.b/c\" alt=\"cat\">";
        assert_eq!(from_html(other), "cat");
        let elsewhere = "<img data-mx-emoticon src=\"https://a.b/c\" alt=\"cat\">";
        assert!(!from_html(elsewhere).contains(EMOJI_START));
    }

    #[test]
    fn hostile_html_is_only_text() {
        assert_eq!(
            from_html("<a href=\"javascript:alert(1)\">x</a><script>alert(1)</script>"),
            "xalert(1)"
        );
        assert_eq!(
            from_html("<b>&lt;span size='999999'&gt;"),
            "<b>&lt;span size=&#39;999999&#39;&gt;</b>"
        );
        assert_eq!(from_html("<mx-reply>old</mx-reply>new"), "new");
        let deep = "<b>".repeat(5000) + "x";
        // Too deep is left out; the plain text is shown instead.
        assert_eq!(from_html(&deep).replace("<b>", "").replace("</b>", ""), "");
    }
}
