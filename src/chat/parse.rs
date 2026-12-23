//! Splits messages into commands and arguments.

/// Splits a message into a lowercase command and its argument. Outside of private messages it must begin with either
/// the prefix or name of the bot. An empty prefix means that there is none, so only the name will do.
pub fn parse_command(message: &str, name: &str, prefix: &str, private: bool) -> Option<(String, String)> {
    let message = message.trim();
    let prefixed = || message.strip_prefix(prefix).filter(|_| !prefix.is_empty());
    let rest = cut_name(message, name)
        .or_else(prefixed)
        .or(private.then_some(message))?;

    let mut words = rest.split_whitespace();
    let command = words.next()?.to_lowercase();
    Some((command, words.collect::<Vec<_>>().join(" ")))
}

/// Removes `name` from the beginning of a message, unless it's merely the beginning of another word.
fn cut_name<'a>(message: &'a str, name: &str) -> Option<&'a str> {
    if name.is_empty() {
        return None;
    }
    let rest = message.strip_prefix(name)?;
    if !rest.is_empty() && !rest.starts_with([' ', '\t', '\n', ':', ',']) {
        return None;
    }
    Some(rest.trim_start_matches([':', ',']))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_commands() {
        let cases = [
            (
                "MusicButt command argument",
                "MusicButt",
                false,
                Some(("command", "argument")),
            ),
            ("MusicButt command", "MusicButt", false, Some(("command", ""))),
            ("MusicButt: command", "MusicButt", false, Some(("command", ""))),
            ("MusicButt, command", "MusicButt", false, Some(("command", ""))),
            (
                "MusicButt   command  a   b",
                "MusicButt",
                false,
                Some(("command", "a b")),
            ),
            ("MusicButt", "MusicButt", false, None),
            (
                "Music Butt command argument",
                "Music Butt",
                false,
                Some(("command", "argument")),
            ),
            ("Both play fine", "Bot", false, None),
            ("!command argument", "MusicButt", false, Some(("command", "argument"))),
            (
                " ! COMMAND Argument ",
                "MusicButt",
                false,
                Some(("command", "Argument")),
            ),
            ("!", "MusicButt", false, None),
            ("", "MusicButt", false, None),
            ("command argument", "MusicButt", false, None),
            ("command argument", "MusicButt", true, Some(("command", "argument"))),
            ("!command", "MusicButt", true, Some(("command", ""))),
            ("", "MusicButt", true, None),
            // While disconnected we don't have a name
            ("command", "", false, None),
            ("!command", "", false, Some(("command", ""))),
        ];
        for (message, name, private, expected) in cases {
            let expected = expected.map(|(command, argument)| (command.to_owned(), argument.to_owned()));
            assert_eq!(
                parse_command(message, name, "!", private),
                expected,
                "{message:?} (private: {private})"
            );
        }
    }

    #[test]
    fn empty_prefix_requires_the_name() {
        assert_eq!(parse_command("stop it", "Bot", "", false), None);
        assert_eq!(
            parse_command("Bot stop", "Bot", "", false),
            Some(("stop".into(), String::new()))
        );
        assert_eq!(
            parse_command("stop", "Bot", "", true),
            Some(("stop".into(), String::new()))
        );
    }
}
