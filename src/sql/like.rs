//! LIKE: compares a text with a pattern, in which `%` stands for any text and `_` for any
//! character. After the escape character, both only stand for themselves.

use super::text::lower;
use crate::{Error, Result};

/// How to read a pattern.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Like {
    /// `None` if there is none, as after `ESCAPE ''`.
    pub escape: Option<char>,
    /// ILIKE: upper and lower case are the same.
    pub ignores_case: bool,
}

/// What comes next in a pattern.
enum Part {
    AnyText,
    AnyCharacter,
    Character(char),
    End,
}

/// As in PostgreSQL, this is only an error if the text matches up to there.
const ENDS_WITH_ESCAPE: Error =
    Error::Calculation("a LIKE pattern must not end with the escape character");

impl Like {
    pub fn matches(self, text: &str, pattern: &str) -> Result<bool> {
        let (mut text, mut pattern) = (text, pattern);
        // What is left after the last `%`, and the text at which it was tried. Only this one
        // has to be tried again, as a later start for an earlier `%` finds nothing more.
        let mut retry: Option<(&str, &str)> = None;
        loop {
            let Some(character) = text.chars().next() else {
                // Another start would leave even less text.
                return Ok(pattern
                    .chars()
                    .all(|each| each == '%' && self.escape != Some('%')));
            };
            let (part, rest) = self.next(pattern)?;
            let is_match = match part {
                Part::AnyText => {
                    if rest.is_empty() {
                        return Ok(true);
                    }
                    let Some((start, found)) = self.find_start(text, rest) else {
                        return Ok(false);
                    };
                    (text, pattern) = (&start[found..], &rest[found..]);
                    retry = Some((rest, start));
                    continue;
                }
                Part::AnyCharacter => true,
                Part::Character(wanted) => self.is_same(character, wanted),
                Part::End => false,
            };
            if is_match {
                (text, pattern) = (&text[character.len_utf8()..], rest);
                continue;
            }
            let Some((after, tried)) = retry else {
                return Ok(false);
            };
            let mut others = tried.chars();
            others.next();
            let Some((start, found)) = self.find_start(others.as_str(), after) else {
                return Ok(false);
            };
            (text, pattern) = (&start[found..], &after[found..]);
            retry = Some((after, start));
        }
    }

    /// Returns the next part of a pattern, and what comes after it.
    fn next(self, pattern: &str) -> Result<(Part, &str)> {
        let mut rest = pattern.chars();
        let part = match rest.next() {
            None => Part::End,
            Some(escape) if self.escape == Some(escape) => {
                Part::Character(rest.next().ok_or(ENDS_WITH_ESCAPE)?)
            }
            Some('%') => Part::AnyText,
            Some('_') => Part::AnyCharacter,
            Some(character) => Part::Character(character),
        };
        Ok((part, rest.as_str()))
    }

    /// Returns the text from the first place where the pattern could match, which is faster
    /// than to try them all, and how many bytes of both are the same there.
    ///
    /// It looks for all characters before the next `%` or `_` at once, as a search for a
    /// whole word skips most places after one comparison.
    fn find_start<'t>(self, text: &'t str, pattern: &str) -> Option<(&'t str, usize)> {
        let word = self.word(pattern);
        let start = match self.ignores_case {
            _ if word.is_empty() => return Some((text, 0)),
            false => find(text, word)?,
            // A character that is not ASCII can be the same as one that is, as the sign for
            // Kelvin and `k`. So bytes are only compared if the text has none.
            true if word.is_ascii() && text.is_ascii() => {
                let (text, word) = (text.as_bytes(), word.as_bytes());
                let mut places = text.windows(word.len());
                places.position(|place| place.eq_ignore_ascii_case(word))?
            }
            true => return Some((text, 0)),
        };
        Some((&text[start..], word.len()))
    }

    /// Returns the start of a pattern that only has characters that stand for themselves.
    fn word(self, pattern: &str) -> &str {
        let is_special = |each| each == '%' || each == '_' || self.escape == Some(each);
        &pattern[..pattern.find(is_special).unwrap_or(pattern.len())]
    }

    fn is_same(self, one: char, other: char) -> bool {
        one == other
            || self.ignores_case
                && match one.is_ascii() && other.is_ascii() {
                    true => one.eq_ignore_ascii_case(&other),
                    false => lower(one) == lower(other),
                }
    }

    /// Returns the text with which everything that matches starts, and what must come after
    /// it. Returns `None` if the pattern has a mistake, or if case does not matter.
    pub fn prefix(self, pattern: &str) -> Option<(String, Rest)> {
        if self.ignores_case {
            return None;
        }
        let (mut prefix, mut pattern) = (String::new(), pattern);
        loop {
            let (part, rest) = self.next(pattern).ok()?;
            match part {
                Part::Character(character) => prefix.push(character),
                Part::End => return Some((prefix, Rest::Nothing)),
                Part::AnyText if rest.is_empty() => return Some((prefix, Rest::Anything)),
                Part::AnyText | Part::AnyCharacter => return Some((prefix, Rest::Other)),
            }
            pattern = rest;
        }
    }
}

/// Returns where `word` begins in `text`. For a short text, this is faster than `str::find`,
/// which first prepares the word, each time.
fn find(text: &str, word: &str) -> Option<usize> {
    let first = word.chars().next()?;
    let mut from = 0;
    loop {
        let start = from + text[from..].find(first)?;
        if text[start..].starts_with(word) {
            return Some(start);
        }
        from = start + first.len_utf8();
    }
}

/// What a pattern has after its prefix.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Rest {
    Nothing,
    Anything,
    Other,
}

/// Returns the smallest text that is larger than all that start with `prefix`, if there is
/// one.
pub fn after_prefix(prefix: &str) -> Option<String> {
    let mut after = prefix.to_owned();
    while let Some(last) = after.pop() {
        // Skips the numbers that are no characters.
        if let Some(next) = (last..=char::MAX).nth(1) {
            after.push(next);
            return Some(after);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::Random;

    /// The definition, which can take forever.
    fn slow(like: Like, text: &[char], pattern: &[(char, bool)]) -> bool {
        match pattern {
            [] => text.is_empty(),
            [('%', false), rest @ ..] => {
                (0..=text.len()).any(|start| slow(like, &text[start..], rest))
            }
            [(wanted, is_escaped), rest @ ..] => match text {
                [first, others @ ..] => {
                    let is_any = *wanted == '_' && !is_escaped;
                    (is_any || like.is_same(*first, *wanted)) && slow(like, others, rest)
                }
                [] => false,
            },
        }
    }

    #[test]
    fn random_patterns_match_as_defined() {
        let mut random = Random(1);
        let (mut found, mut words) = (0, 0);
        for _ in 0..200_000 {
            let like = Like {
                escape: [Some('\\'), Some('%'), Some('ខ'), None][random.below(4)],
                ignores_case: random.below(2) == 0,
            };
            let mut some = |all: &[char], most| -> Vec<char> {
                let count = random.below(most);
                (0..count).map(|_| all[random.below(all.len())]).collect()
            };
            let text = some(&['a', 'b', 'B', 'ខ', 'é', 'É', '%', '_', '\\'], 9);
            let pattern = some(&['a', 'b', 'ខ', 'é', '%', '%', '%', '_', '\\'], 8);
            let (mut parts, mut each) = (Vec::new(), pattern.iter());
            let mut is_whole = true;
            while let Some(character) = each.next() {
                parts.push(match like.escape == Some(*character) {
                    true => match each.next() {
                        Some(next) => (*next, true),
                        None => {
                            is_whole = false;
                            break;
                        }
                    },
                    false => (*character, false),
                });
            }
            let as_text = |all: &[char]| all.iter().collect::<String>();
            let (text_, pattern_) = (as_text(&text), as_text(&pattern));
            let result = like.matches(&text_, &pattern_).ok();
            if !is_whole {
                assert_ne!(result, Some(true), "{text_} {pattern_} {like:?}");
                assert_eq!(like.prefix(&pattern_).filter(|p| p.1 != Rest::Other), None);
                continue;
            }
            let expected = slow(like, &text, &parts);
            // How often more than one character is looked for at once.
            let after = pattern_.split_once('%').map_or("", |(_, after)| after);
            words += usize::from(like.escape != Some('%') && like.word(after).chars().count() > 1);
            assert_eq!(result, Some(expected), "{text_} {pattern_} {like:?}");
            found += usize::from(expected);
            if let Some((prefix, rest)) = like.prefix(&pattern_) {
                let end = after_prefix(&prefix);
                let is_inside = text_ >= prefix && end.is_none_or(|end| text_ < end);
                assert_eq!(is_inside, text_.starts_with(&prefix));
                match rest {
                    Rest::Nothing => assert_eq!(expected, text_ == prefix),
                    Rest::Anything => assert_eq!(expected, is_inside),
                    Rest::Other => assert!(is_inside || !expected),
                }
            }
        }
        assert!(found > 15_000, "{found}");
        assert!(words > 10_000, "{words}");
    }

    #[test]
    fn the_text_after_a_prefix_is_the_next_one() {
        for (prefix, after) in [
            ("ab", Some("ac")),
            ("a\u{d7ff}", Some("a\u{e000}")),
            ("a\u{10ffff}\u{10ffff}", Some("b")),
            ("\u{10ffff}", None),
            ("", None),
        ] {
            assert_eq!(after_prefix(prefix).as_deref(), after, "{prefix:?}");
        }
    }
}
