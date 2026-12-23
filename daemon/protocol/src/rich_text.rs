// Text with its formatting as it crosses between the machines: the plain
// text, and next to it the same as HTML and RTF, if the app it was copied in
// offered those. See PROTOCOL.md's clipboard section for the wire format
// (`TXT`/`RTF`/`HTM` fragments), which is the same in both directions.
//
// Windows' HTML isn't plain HTML but "CF_HTML": a few header lines with byte
// offsets, then a document in which two comments mark the copied part.

use std::io::{Read, Write};

use flate2::Compression;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;

use crate::mwb_protocol::{CLIPBOARD_SEP, utf16le_bytes};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RichText {
    pub text: String,
    /// A whole HTML document, not Windows' CF_HTML.
    pub html: Option<String>,
    /// RTF, always plain ASCII.
    pub rtf: Option<String>,
}

/// Formatting is left out when the text takes more than this with it,
/// compressed: it's sent between the packages that carry the input, so it
/// has to be quick. (The plain text itself always goes.)
const MAX_WITH_FORMATTING: usize = 256 * 1024;
/// Nor is more formatting than this even compressed, which takes a while.
const MAX_FORMATTING: usize = 8 * 1024 * 1024;
/// Text longer than this (in bytes) isn't worth reading the formatting of:
/// there's hardly a chance that it fits.
pub const MAX_TEXT_WITH_FORMATTING: usize = 1024 * 1024;
/// Windows sends at most 20 million characters; more is a broken stream.
const MAX_INFLATED: u64 = 64 * 1024 * 1024;

const START_FRAGMENT: &str = "<!--StartFragment-->";
const END_FRAGMENT: &str = "<!--EndFragment-->";

/// What `RichText::encode` gives.
pub struct Encoded {
    /// Of the ClipboardText packages.
    pub payload: Vec<u8>,
    /// For the log: how much text it is, and which formatting went along.
    pub summary: String,
}

/// Collects up to `limit` bytes, and fails on more.
struct Capped {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for Capped {
    fn write(&mut self, more: &[u8]) -> std::io::Result<usize> {
        if self.bytes.len() + more.len() > self.limit {
            return Err(std::io::Error::other("over the limit"));
        }
        self.bytes.extend_from_slice(more);
        Ok(more.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl RichText {
    /// Without formatting.
    pub fn plain(text: impl Into<String>) -> Self {
        Self { text: text.into(), ..Self::default() }
    }

    /// As it goes to Windows. If it's too big with all its formatting, then
    /// without the RTF, or without any.
    pub fn encode(&self) -> Encoded {
        let plain = self.pack(None, None, usize::MAX).expect("no limit to go over");
        let small = |s: &&String| s.len() <= MAX_FORMATTING;
        // Text that's too big on its own won't fit with more.
        let fits = plain.len() < MAX_WITH_FORMATTING;
        let html = self.html.as_ref().filter(small).filter(|_| fits).map(|html| cf_html(html));
        let rtf = self.rtf.as_ref().filter(small).filter(|_| fits);
        for (rtf, html) in [(rtf.map(String::as_str), html.as_deref()), (None, html.as_deref())] {
            if (rtf.is_some() || html.is_some())
                && let Some(payload) = self.pack(rtf, html, MAX_WITH_FORMATTING)
            {
                return Encoded { payload, summary: summary(&self.text, html.is_some(), rtf.is_some()) };
            }
        }
        Encoded { payload: plain, summary: summary(&self.text, false, false) }
    }

    /// `None` if it takes more than `limit` bytes.
    fn pack(&self, rtf: Option<&str>, html: Option<&str>, limit: usize) -> Option<Vec<u8>> {
        let mut encoder = DeflateEncoder::new(Capped { bytes: Vec::new(), limit }, Compression::default());
        // In the order real MWB uses.
        for (tag, content) in [("TXT", Some(self.text.as_str())), ("RTF", rtf), ("HTM", html)] {
            if let Some(content) = content {
                for part in [tag, content, CLIPBOARD_SEP] {
                    encoder.write_all(&utf16le_bytes(part)).ok()?;
                }
            }
        }
        Some(encoder.finish().ok()?.bytes)
    }

    /// What Windows sent. Some of its copies (seen from a browser) are only
    /// HTML: the text is taken from that then. The error says what was in
    /// it, never the content itself.
    pub fn decode(payload: &[u8]) -> Result<Self, String> {
        let mut inflated = Vec::new();
        DeflateDecoder::new(payload).take(MAX_INFLATED).read_to_end(&mut inflated).map_err(|e| format!("it doesn't inflate: {e}"))?;
        let utf16: Vec<u16> = inflated.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
        let decoded = String::from_utf16_lossy(&utf16);
        let part = |tag: &str| {
            decoded.split(CLIPBOARD_SEP).find_map(|part| part.strip_prefix(tag)).map(|s| s.trim_end_matches('\0')).filter(|s| !s.is_empty())
        };
        let html = part("HTM");
        let Some(text) = part("TXT").map(str::to_string).or_else(|| html.map(|html| html_to_plain_text(&fragment_of(html)))) else {
            let shape: Vec<String> = decoded
                .split(CLIPBOARD_SEP)
                .map(|part| {
                    let head: Vec<String> = part.chars().take(4).map(|c| format!("{:04x}", c as u32)).collect();
                    format!("[len={} head={}]", part.chars().count(), head.join(" "))
                })
                .collect();
            return Err(format!("no text or HTML in it: {} bytes, parts {}", inflated.len(), shape.join(" ")));
        };
        Ok(Self { text, html: html.map(html_document), rtf: part("RTF").filter(|rtf| rtf.trim_start().starts_with("{\\rtf")).map(ascii_rtf) })
    }

    /// For the log: how much of it there is.
    pub fn summary(&self) -> String {
        summary(&self.text, self.html.is_some(), self.rtf.is_some())
    }
}

fn summary(text: &str, html: bool, rtf: bool) -> String {
    let with = match (html, rtf) {
        (true, true) => " (with HTML and RTF)",
        (true, false) => " (with HTML)",
        (false, true) => " (with RTF)",
        (false, false) => "",
    };
    format!("{} chars of text{with}", text.chars().count())
}

/// `rtf` with anything outside ASCII written as RTF's own `\u` escapes:
/// RTF is bytes in some code page, which it doesn't keep on the way. Each in
/// a group that says the `?` stands in for it, whatever the text around it
/// has set.
pub fn ascii_rtf(rtf: &str) -> String {
    let mut out = String::with_capacity(rtf.len());
    for c in rtf.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            out.push_str("{\\uc1");
            for unit in c.encode_utf16(&mut [0; 2]) {
                out.push_str(&format!("\\u{}?", *unit as i16));
            }
            out.push('}');
        }
    }
    out
}

/// The name of the tag that `lower` (lowercase HTML) starts with, `""` if
/// it doesn't start with an opening tag.
fn tag_name(lower: &str) -> &str {
    let Some(rest) = lower.strip_prefix('<') else { return "" };
    if !rest.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return "";
    }
    &rest[..rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == ':' || c == '-')).unwrap_or(rest.len())]
}

/// Where the tag starting at `start` ends, just past its `>`, which isn't
/// one inside a quoted attribute.
fn tag_end(html: &str, start: usize) -> Option<usize> {
    let mut quote = None;
    let mut last = b' ';
    for (i, &b) in html.as_bytes()[start..].iter().enumerate() {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'>' => return Some(start + i + 1),
            None if last == b'=' && (b == b'"' || b == b'\'') => quote = Some(b),
            None => {}
        }
        if !b.is_ascii_whitespace() {
            last = b;
        }
    }
    // A quote that's never closed.
    html[start..].find('>').map(|i| start + i + 1)
}

/// Where the first opening tag `name` starts and ends in `lower` (lowercase
/// HTML), from `from` on. Not in a comment, a script or a style sheet.
fn find_tag(lower: &str, name: &str, from: usize) -> Option<(usize, usize)> {
    let mut at = from;
    loop {
        let start = at + lower[at..].find('<')?;
        if lower[start..].starts_with("<!--") {
            at = start + lower[start..].find("-->")? + 3;
            continue;
        }
        let found = tag_name(&lower[start..]);
        if found.is_empty() {
            at = start + 1;
            continue;
        }
        let end = tag_end(lower, start)?;
        if found == name {
            return Some((start, end));
        }
        at = match found {
            "script" | "style" => end + lower[end..].find(&format!("</{found}"))?,
            _ => end,
        };
    }
}

/// HTML from this machine's clipboard as Windows' CF_HTML. A whole document
/// keeps its head (Word and Excel style by it), with its body as the copied
/// part.
fn cf_html(html: &str) -> String {
    let html = html.trim_matches('\0').replace(START_FRAGMENT, "").replace(END_FRAGMENT, "");
    let lower = html.to_ascii_lowercase();
    let body = find_tag(&lower, "body", 0).map(|(_, start)| (start, lower.rfind("</body").filter(|end| *end >= start).unwrap_or(html.len())));
    let (before, fragment, after) = match body {
        Some((start, end)) => (html[..start].to_string(), &html[start..end], html[end..].to_string()),
        // A piece of a document, which gets a body of its own.
        None => ("<html><body>".to_string(), html.as_str(), "</body></html>".to_string()),
    };
    // Byte offsets, in fields of a fixed width, so the header's length is
    // known up front.
    let header = |start_html: usize, end_html: usize, start: usize, end: usize| {
        format!("Version:0.9\r\nStartHTML:{start_html:010}\r\nEndHTML:{end_html:010}\r\nStartFragment:{start:010}\r\nEndFragment:{end:010}\r\n")
    };
    let start_html = header(0, 0, 0, 0).len();
    let start = start_html + before.len() + START_FRAGMENT.len();
    let end = start + fragment.len();
    let end_html = end + END_FRAGMENT.len() + after.len();
    format!("{}{before}{START_FRAGMENT}{fragment}{END_FRAGMENT}{after}", header(start_html, end_html, start, end))
}

/// The copied part of a CF_HTML block, going by its comments: the offsets
/// count bytes of Windows' own buffer, which came here as something else.
fn fragment_of(cf_html: &str) -> String {
    let fragment = match (cf_html.find(START_FRAGMENT), cf_html.find(END_FRAGMENT)) {
        (Some(a), Some(b)) if a + START_FRAGMENT.len() <= b => &cf_html[a + START_FRAGMENT.len()..b],
        _ => cf_html.find('<').map_or(cf_html, |i| &cf_html[i..]),
    };
    // Excel's starts inside the table, whose own tag has its borders.
    let start = fragment.trim_start().get(..10).unwrap_or(fragment.trim_start()).to_ascii_lowercase();
    if !["col", "colgroup", "thead", "tbody", "tr", "td", "th"].contains(&tag_name(&start)) {
        return fragment.to_string();
    }
    let before = &cf_html[..cf_html.find(START_FRAGMENT).unwrap_or(0)];
    let lower = before.to_ascii_lowercase();
    let mut table = "<table>";
    let mut at = 0;
    while let Some((start, end)) = find_tag(&lower, "table", at) {
        table = &before[start..end];
        at = end;
    }
    format!("{table}{fragment}</table>")
}

/// A CF_HTML block as an HTML document: the copied part, with the original's
/// style sheets, and marked as UTF-8, which it's in here whatever its own
/// head said.
fn html_document(cf_html: &str) -> String {
    let lower = cf_html.to_ascii_lowercase();
    let head_end = [lower.find(&START_FRAGMENT.to_ascii_lowercase()), find_tag(&lower, "body", 0).map(|(start, _)| start)].into_iter().flatten().min().unwrap_or(0);
    let mut styles = String::new();
    let mut at = 0;
    while let Some((start, _)) = find_tag(&lower[..head_end], "style", at) {
        let Some(end) = lower[start..head_end].find("</style>").map(|i| start + i + "</style>".len()) else { break };
        styles.push_str(&cf_html[start..end]);
        at = end;
    }
    let fragment = fragment_of(cf_html);
    format!("<html><head><meta http-equiv=\"content-type\" content=\"text/html; charset=utf-8\">{styles}</head><body>{fragment}</body></html>")
}

/// The text of a piece of HTML, for a copy that came without any: line
/// breaks where blocks and rows end, tabs between table cells, whitespace
/// and entities as a browser shows them. Not a real HTML parser.
pub fn html_to_plain_text(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut out = String::new();
    let mut pre = 0;
    // Where the current table row starts in `out`, and whether it has a
    // cell already.
    let mut row = (0, false);
    let mut at = 0;
    while at < html.len() {
        let lt = html[at..].find('<').map_or(html.len(), |i| at + i);
        push_text(&mut out, &decode_entities(&html[at..lt]), pre > 0);
        if lt == html.len() {
            break;
        }
        if lower[lt..].starts_with("<!--") {
            at = lower[lt..].find("-->").map_or(html.len(), |i| lt + i + 3);
            continue;
        }
        // A `<` that doesn't start a tag is one that wasn't escaped.
        if !lower[lt + 1..].starts_with(|c: char| c.is_ascii_alphabetic() || c == '/' || c == '!' || c == '?') {
            push_text(&mut out, "<", pre > 0);
            at = lt + 1;
            continue;
        }
        let Some(end) = tag_end(&lower, lt) else { break };
        let tag = &lower[lt + 1..end - 1];
        let closing = tag.starts_with('/');
        let name = tag.trim_start_matches('/').split(|c: char| c.is_whitespace() || c == '/').next().unwrap_or("");
        at = end;
        match name {
            // Not shown.
            "style" | "script" | "head" | "title" if !closing => {
                at = lower[at..].find(&format!("</{name}")).map_or(html.len(), |i| at + i);
            }
            "br" => out.push('\n'),
            "pre" => {
                pre = if closing { pre - 1_i32 } else { pre + 1 }.max(0);
                end_line(&mut out);
            }
            // One at the start of a cell doesn't start a line.
            "p" | "div" | "li" | "ul" | "ol" | "blockquote" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" if out.ends_with('\t') => {}
            "p" | "div" | "li" | "ul" | "ol" | "tr" | "table" | "blockquote" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                end_line(&mut out);
                if name == "tr" && !closing {
                    row = (out.len(), false);
                }
            }
            "td" | "th" if !closing => {
                if row.1 {
                    // Of a paragraph in the cell before.
                    if out.len() > row.0 && out.ends_with('\n') {
                        out.pop();
                    }
                    out.push('\t');
                }
                row.1 = true;
            }
            _ => {}
        }
    }
    let mut lines: Vec<&str> = Vec::new();
    for line in out.lines().map(|line| line.trim_end_matches(' ')) {
        if !(line.is_empty() && lines.last().is_none_or(|l| l.is_empty())) {
            lines.push(line);
        }
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

fn end_line(out: &mut String) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

/// Adds text the way HTML shows it: any run of whitespace is one space, and
/// none at the start of a line, unless it's preformatted.
fn push_text(out: &mut String, text: &str, preformatted: bool) {
    if preformatted {
        out.push_str(text);
        return;
    }
    for c in text.chars() {
        if !matches!(c, ' ' | '\t' | '\r' | '\n') {
            // A no-break space (`&nbsp;`) is a real one, but nobody wants it
            // in plain text.
            out.push(if c == '\u{a0}' { ' ' } else { c });
        } else if !(out.is_empty() || out.ends_with([' ', '\n', '\t'])) {
            out.push(' ');
        }
    }
}

/// `&amp;`, `&#8211;`, `&#x2013;` and the like as the characters they stand
/// for. One that isn't known stays as it is.
fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        // Only looked for as far as the longest one goes.
        let decoded = rest.bytes().take(11).position(|b| b == b';').filter(|end| *end >= 2).and_then(|end| Some((entity(&rest[1..end])?, end + 1)));
        match decoded {
            Some((c, len)) => {
                out.push(c);
                rest = &rest[len..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Characters 0x80 to 0x9F, with a space for the unused ones.
const WINDOWS_1252: &str = "€ ‚ƒ„…†‡ˆ‰Š‹Œ Ž  ‘’“”•–—˜™š›œ žŸ";

fn entity(name: &str) -> Option<char> {
    if let Some(number) = name.strip_prefix('#') {
        let code = match number.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => number.parse().ok()?,
        };
        // These are Windows' own characters, whatever Unicode says.
        if let Some(c) = code.checked_sub(0x80).and_then(|i| WINDOWS_1252.chars().nth(i as usize)).filter(|c| *c != ' ') {
            return Some(c);
        }
        return char::from_u32(code).filter(|c| *c != '\0');
    }
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{a0}',
        "ndash" => '–',
        "mdash" => '—',
        "hellip" => '…',
        "lsquo" => '‘',
        "rsquo" => '’',
        "ldquo" => '“',
        "rdquo" => '”',
        "bdquo" => '„',
        "sbquo" => '‚',
        "laquo" => '«',
        "raquo" => '»',
        "bull" => '•',
        "middot" => '·',
        "copy" => '©',
        "reg" => '®',
        "trade" => '™',
        "deg" => '°',
        "euro" => '€',
        "times" => '×',
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The value of a CF_HTML header line.
    fn offset(cf: &str, name: &str) -> usize {
        cf.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(':')).unwrap().parse().unwrap()
    }

    #[test]
    fn formatting_makes_the_round_trip() {
        let copied = RichText {
            text: "Živjo & svet".into(),
            html: Some("<b>Živjo</b> &amp; svet".into()),
            rtf: Some("{\\rtf1 \\b \\u381?ivjo}".into()),
        };
        let got = RichText::decode(&copied.encode().payload).unwrap();
        assert_eq!(got.text, copied.text);
        assert_eq!(got.rtf, copied.rtf);
        assert!(got.html.unwrap().contains("<body><b>Živjo</b> &amp; svet</body>"));
        // Windows sends its whole buffer: zeros after the end don't matter.
        let mut padded = RichText::plain("a").encode().payload;
        padded.extend([0; 100]);
        assert_eq!(RichText::decode(&padded), Ok(RichText::plain("a")));
    }

    #[test]
    fn cf_html_offsets_count_bytes() {
        for html in ["<i>čšž</i>", "<!DOCTYPE html><HTML><head><style>p {color: red}</style></head><BODY class=\"č\"><p>čšž</p></BODY></HTML>", "<body>open"] {
            let cf = cf_html(html);
            let bytes = cf.as_bytes();
            let (start, end) = (offset(&cf, "StartFragment"), offset(&cf, "EndFragment"));
            assert!(cf[..start].ends_with(START_FRAGMENT) && cf[end..].starts_with(END_FRAGMENT), "{cf}");
            assert_eq!(offset(&cf, "EndHTML"), bytes.len());
            assert!(cf[offset(&cf, "StartHTML")..].starts_with('<'));
            assert_eq!(cf.matches(START_FRAGMENT).count(), 1);
        }
        let cf = cf_html("<html><head><style>p {}</style></head><body><p>x</p></body></html>");
        assert_eq!(&cf[offset(&cf, "StartFragment")..offset(&cf, "EndFragment")], "<p>x</p>");
        assert!(cf.contains("<style>p {}</style>"));
        // What only looks like the body, or its end, isn't.
        for before in ["<!-- <body> -->", "<script>var s = '<body>'</script>", "<style>/* <body> */</style>", "<bodyguard>"] {
            for tag in ["<body>", "<BODY data-x=\"a>b\" title='>'>", "<body title=it's>"] {
                let cf = cf_html(&format!("<html>{before}{tag}čšž</body></html>"));
                assert_eq!(&cf[offset(&cf, "StartFragment")..offset(&cf, "EndFragment")], "čšž", "{before} {tag}");
            }
        }
    }

    #[test]
    fn the_log_says_which_formatting_went_along() {
        let copied = RichText { text: "x".into(), html: Some("<b>x</b>".into()), rtf: Some("y".repeat(MAX_FORMATTING + 1)) };
        assert_eq!(copied.encode().summary, "1 chars of text (with HTML)");
        assert_eq!(RichText::plain("x").encode().summary, "1 chars of text");
    }

    #[test]
    fn odd_html_neither_panics_nor_takes_forever() {
        let started = std::time::Instant::now();
        for piece in ["&", "&a=1", "<", "<!--", "<a b=\"", "<a b='>", "<style>", "<body", "č&č", "</", "<td>", "<table>", "&#99999999;"] {
            let html = piece.repeat(200_000 / piece.len());
            html_to_plain_text(&html);
            html_document(&html);
            cf_html(&html);
        }
        // Quadratic takes minutes in a debug build.
        assert!(started.elapsed().as_secs() < 20, "{:?}", started.elapsed());
    }

    #[test]
    fn formatting_that_is_too_big_is_left_out() {
        use rand::RngExt;
        let mut rng = rand::rng();
        // Hex digits of noise, which hardly compress.
        let noise: String = (0..700_000).map(|_| char::from_digit(rng.random_range(0..16), 16).unwrap()).collect();
        let mut copied = RichText { text: "x".into(), html: Some("<b>x</b>".into()), rtf: Some(format!("{{\\rtf1 {noise}}}")) };
        let got = RichText::decode(&copied.encode().payload).unwrap();
        assert!(got.html.is_some() && got.rtf.is_none());
        copied.html = Some(noise);
        let got = RichText::decode(&copied.encode().payload).unwrap();
        assert_eq!(got, RichText::plain("x"));
    }

    #[test]
    fn excel_rows_get_their_table_and_styles_back() {
        let from_excel = "Version:1.0\r\nStartHTML:0000000105\r\n\r\n<html><head><meta http-equiv=Content-Type content=\"text/html; charset=windows-1250\"><style><!-- .xl65 {color:red} --></style></head>\
                          <body><table>x</table><table border=0 style=\"a>b\"><!--StartFragment--> <col width=64><tr><td class=xl65>1</td></tr><!--EndFragment--></table></body></html>";
        let html = html_document(from_excel);
        assert!(html.contains("<body><table border=0 style=\"a>b\"> <col width=64><tr>") && html.contains("</tr></table></body>"), "{html}");
        assert!(html.contains(".xl65") && !html.contains("1250"));
    }

    #[test]
    fn a_copy_with_only_html_gets_its_text() {
        let payload = RichText::default().pack(None, Some(&cf_html("<p>One</p><p>Two</p>")), usize::MAX).unwrap();
        assert_eq!(RichText::decode(&payload).unwrap().text, "One\nTwo");
        assert!(RichText::decode(&RichText::default().encode().payload).is_err());
        assert!(RichText::decode(b"not deflate").is_err());
    }

    #[test]
    fn html_reads_as_a_browser_shows_it() {
        assert_eq!(html_to_plain_text("<style>p { a > b }</style><p>One\r\n  two</p><!-- a > b --><p>three<br>four</p>"), "One two\nthree\nfour");
        assert_eq!(html_to_plain_text("<table><tr><td>a</td><td>b</td></tr><tr><td>c</td><td>d</td></tr></table>"), "a\tb\nc\td");
        assert_eq!(html_to_plain_text("<table><tr><td>x</td></tr><tr><td></td><td>b</td><td></td></tr></table>"), "x\n\tb\t");
        assert_eq!(html_to_plain_text("<table><tr><td><p>a</p></td><td><p>b</p></td></tr></table>c"), "a\tb\nc");
        assert_eq!(html_to_plain_text("a&#150;b&#x80;"), "a–b€");
        assert_eq!(html_to_plain_text("<pre>fn a() {\n    b\n}</pre>"), "fn a() {\n    b\n}");
        assert_eq!(html_to_plain_text("1 &lt; 2 &amp;amp; 3 &#8211; &#x10D;&nbsp;&unknown; &"), "1 < 2 &amp; 3 – č &unknown; &");
        assert_eq!(html_to_plain_text("a < b"), "a < b");
        assert_eq!(html_to_plain_text("<b>Živjo</b> svet"), "Živjo svet");
    }

    #[test]
    fn rtf_stays_ascii() {
        assert_eq!(ascii_rtf("{\\rtf1 č\u{1F600}}"), "{\\rtf1 {\\uc1\\u269?}{\\uc1\\u-10179?\\u-8704?}}");
    }
}
