//! Conversion between plain text and HTML.

use std::sync::LazyLock;

use regex::Regex;

/// Undoes the formatting applied by Mumble clients, which for example turn URLs into links.
pub fn to_plain_text(message: &str) -> String {
    static TAGS: LazyLock<Regex> = LazyLock::new(|| Regex::new("<[^>]*>").expect("valid pattern"));
    html_escape::decode_html_entities(&TAGS.replace_all(message, "")).into_owned()
}

/// Escapes text for use in elements and quoted attributes. Characters which aren't allowed in XML are removed, as
/// Murmur would otherwise refuse messages with images.
pub fn escape(text: &str) -> String {
    let allowed: String = text.chars().filter(|&c| is_xml_char(c)).collect();
    html_escape::encode_quoted_attribute(&allowed).into_owned()
}

fn is_xml_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..)
}

/// Limits text to `max` characters, the last of which is an ellipsis if there was more.
pub fn truncate(text: &str, max: usize) -> String {
    if text.chars().nth(max).is_none() {
        return text.to_owned();
    }
    text.chars().take(max.saturating_sub(1)).chain(['…']).collect()
}

/// The length as Murmur counts it: in UTF-16 code units, so never less than the number of characters.
pub fn length(html: &str) -> usize {
    html.encode_utf16().count()
}
