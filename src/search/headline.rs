//! A part of a document with the words of a query marked, as `ts_headline` returns it.
//!
//! The part is chosen as PostgreSQL does it: the shortest piece that matches the query
//! and has the most of its words, made longer until it has enough words and does not end
//! with a short one. Without a match, it is the start of the document.

use super::{Config, query::Query, vector::Vector, words::words};
use crate::{Error, Result};

/// What `ts_headline` can be told, with the defaults of PostgreSQL.
#[derive(Clone, Debug, PartialEq)]
pub struct Options {
    /// Written before and after each word of the query.
    start: String,
    stop: String,
    max_words: usize,
    min_words: usize,
    /// A part does not start or end with a word of so many letters or fewer, unless it is
    /// one of the query.
    short_word: usize,
    /// The whole document, and not a part.
    highlight_all: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            start: "<b>".to_owned(),
            stop: "</b>".to_owned(),
            max_words: 35,
            min_words: 15,
            short_word: 3,
            highlight_all: false,
        }
    }
}

impl Options {
    /// Reads options such as `StartSel=<b>, MaxWords = 10, StopSel="</b>"`.
    pub fn parse(text: &str) -> Result<Self> {
        let invalid = |reason: String| Error::InvalidQuery(reason);
        let mut options = Self::default();
        let mut rest = text.trim_start();
        while !rest.is_empty() {
            let (name, after) = rest.split_once('=').ok_or_else(|| {
                invalid(format!(
                    "the options {text:?} of ts_headline need a value after a name"
                ))
            })?;
            let after = after.trim_start();
            let (value, after) = match after.strip_prefix('"') {
                Some(quoted) => quoted.split_once('"').ok_or_else(|| {
                    invalid(format!(
                        "the options {text:?} of ts_headline have a quote that is not closed"
                    ))
                })?,
                // Without quotes, the spaces around it are not a part of it.
                None => {
                    let (value, after) = after.split_once(',').unwrap_or((after, ""));
                    (value.trim_end(), after)
                }
            };
            rest = after.trim_start().trim_start_matches(',').trim_start();
            let number = || -> Result<usize> {
                let reason = || {
                    invalid(format!(
                        "{} of ts_headline needs a number, not {value:?}",
                        name.trim()
                    ))
                };
                value.trim().parse().map_err(|_| reason())
            };
            match name.trim().to_ascii_lowercase().as_str() {
                "startsel" => options.start = value.to_owned(),
                "stopsel" => options.stop = value.to_owned(),
                "maxwords" => options.max_words = number()?,
                "minwords" => options.min_words = number()?,
                "shortword" => options.short_word = number()?,
                "highlightall" => {
                    options.highlight_all = match value.trim().to_ascii_lowercase().as_str() {
                        "true" | "t" | "on" | "yes" | "y" | "1" => true,
                        "false" | "f" | "off" | "no" | "n" | "0" => false,
                        _ => {
                            let reason = format!(
                                "HighlightAll of ts_headline needs true or false, not {value:?}"
                            );
                            return Err(invalid(reason));
                        }
                    }
                }
                "maxfragments" if number()? == 0 => {}
                "maxfragments" | "fragmentdelimiter" => {
                    let reason = "ts_headline with several fragments";
                    return Err(Error::Unsupported(reason.into()));
                }
                name => {
                    let reason = format!("ts_headline has no option {name:?}");
                    return Err(invalid(reason));
                }
            }
        }
        if !options.highlight_all {
            if options.min_words >= options.max_words {
                return Err(invalid(
                    "MinWords of ts_headline must be less than MaxWords".into(),
                ));
            }
            if options.min_words == 0 {
                return Err(invalid(
                    "MinWords of ts_headline must be more than 0".into(),
                ));
            }
        }
        Ok(options)
    }
}

/// A word of the document, or what is between two of them.
struct Token<'t> {
    text: &'t str,
    /// The term of a word, if it has one, and its position among the words.
    word: Option<(Option<String>, u32)>,
    /// The query looks for this word.
    is_wanted: bool,
}

impl Token<'_> {
    fn is_word(&self) -> bool {
        self.word.is_some()
    }

    /// Returns whether a part should not end here.
    fn is_bad_end(&self, options: &Options) -> bool {
        let is_short = self.text.chars().count() <= options.short_word;
        (!self.is_word() || is_short) && !self.is_wanted
    }
}

/// Returns a part of the document, or all of it, with the words of the query marked.
pub fn headline(
    config: Config,
    document: &str,
    query: Option<&Query>,
    options: &Options,
) -> String {
    let wanted = query.map(Query::terms).unwrap_or_default();
    let mut tokens = Vec::new();
    let (mut end, mut count) = (0, 0);
    for (start, word) in words(document) {
        if start > end {
            tokens.push(Token {
                text: &document[end..start],
                word: None,
                is_wanted: false,
            });
        }
        count += 1;
        let term = config.term(word);
        let is_wanted = term.as_ref().is_some_and(|term| {
            wanted.iter().any(|each| match each.is_prefix {
                true => term.starts_with(&each.text),
                false => *term == each.text,
            })
        });
        tokens.push(Token {
            text: word,
            word: Some((term, count)),
            is_wanted,
        });
        end = start + word.len();
    }
    if end < document.len() {
        tokens.push(Token {
            text: &document[end..],
            word: None,
            is_wanted: false,
        });
    }

    let (first, last) = match options.highlight_all {
        true => (0, tokens.len()),
        false => best_part(&tokens, query, options),
    };
    let mut result = String::new();
    for token in &tokens[first..last] {
        if token.is_wanted {
            result += &options.start;
            result += token.text;
            result += &options.stop;
        } else {
            result += token.text;
        }
    }
    result
}

/// Returns the tokens to show: the first, and the one after the last.
fn best_part(tokens: &[Token<'_>], query: Option<&Query>, options: &Options) -> (usize, usize) {
    // How far apart the two ends of a piece that matches can be.
    let max_cover = (options.max_words * 10).max(100);
    // The part, how many wanted words it has, and whether it ends well.
    let mut best: Option<((usize, usize), usize, bool)> = None;
    let mut start = 0;
    while let Some(query) = query
        && let Some((from, to)) = next_cover(tokens, query, max_cover, start)
    {
        let (first, last, wanted) = stretched(tokens, from, to, options);
        let ends_well = !tokens[last].is_bad_end(options);
        let is_better = match &best {
            None => true,
            Some((_, most, best_ends_well)) => {
                wanted > *most || wanted == *most && ends_well && !best_ends_well
            }
        };
        if is_better {
            best = Some(((first, last + 1), wanted, ends_well));
        }
        start = from + 1;
    }
    if let Some((part, ..)) = best {
        return part;
    }
    // Nothing matches, so this is the start of the document.
    let mut words = 0;
    let mut end = 0;
    while end < tokens.len() && words < options.min_words {
        words += usize::from(tokens[end].is_word());
        end += 1;
    }
    (0, end)
}

/// Returns the first shortest piece from `start` on that matches the query. Both of its ends
/// are words of the query.
fn next_cover(
    tokens: &[Token<'_>],
    query: &Query,
    max_cover: usize,
    start: usize,
) -> Option<(usize, usize)> {
    for from in start..tokens.len() {
        if !tokens[from].is_wanted {
            continue;
        }
        let mut vector = Vector::default();
        for (to, token) in tokens.iter().enumerate().skip(from) {
            if to - from >= max_cover {
                break;
            }
            let Some((Some(term), position)) = &token.word else {
                continue;
            };
            vector.add(term, *position);
            if token.is_wanted && query.matches(&vector) {
                return Some((from, to));
            }
        }
    }
    None
}

/// Makes a piece longer, or shorter, until it has the right number of words. Returns its
/// first and last token, and how many wanted words it has.
fn stretched(
    tokens: &[Token<'_>],
    from: usize,
    to: usize,
    options: &Options,
) -> (usize, usize, usize) {
    let (mut words, mut wanted) = (0, 0);
    let (mut first, mut last) = (from, from);
    let mut next = from;
    while next <= to && words < options.max_words {
        words += usize::from(tokens[next].is_word());
        wanted += usize::from(tokens[next].is_wanted);
        last = next;
        next += 1;
    }
    if words < options.max_words {
        // Forward, until it has enough words and a good end.
        let mut at = next - 1;
        while at < tokens.len() && words < options.max_words {
            if at > to {
                words += usize::from(tokens[at].is_word());
                wanted += usize::from(tokens[at].is_wanted);
            }
            last = at;
            if !tokens[at].is_bad_end(options) && words >= options.min_words {
                break;
            }
            at += 1;
        }
        if words < options.min_words {
            // The document ended, so backward.
            let mut at = from;
            while at > 0 {
                at -= 1;
                words += usize::from(tokens[at].is_word());
                wanted += usize::from(tokens[at].is_wanted);
                first = at;
                if words >= options.max_words {
                    break;
                }
                if !tokens[at].is_bad_end(options) && words >= options.min_words {
                    break;
                }
            }
        }
    } else {
        // It is as long as it may be, so it can only lose a bad end.
        let mut at = (next - 1).min(to);
        while words > options.min_words && tokens[at].is_bad_end(options) && at > from {
            words -= usize::from(tokens[at].is_word());
            wanted -= usize::from(tokens[at].is_wanted);
            at -= 1;
            last = at;
        }
    }
    (first, last, wanted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headline_of(document: &str, query: &str, options: &str) -> String {
        let query = Query::of(Config::English, query).unwrap();
        let options = Options::parse(options).unwrap();
        headline(Config::English, document, query.as_ref(), &options)
    }

    // The expected texts in these tests are what PostgreSQL 17 returns.

    #[test]
    fn the_words_of_the_query_are_marked() {
        let cat = "The fat cat sat on the mat.";
        assert_eq!(
            headline_of(cat, "cat", ""),
            "The fat <b>cat</b> sat on the mat."
        );
        assert_eq!(headline_of(cat, "dog", ""), cat);
        assert_eq!(headline_of(cat, "", ""), cat);
        assert_eq!(
            headline_of(
                "The fat cat sat on the mat. Cats are fat!",
                "cat & fat",
                "StartSel=[, StopSel=], HighlightAll=true"
            ),
            "The [fat] [cat] sat on the mat. [Cats] are [fat]!"
        );
        assert_eq!(headline_of("", "cat", ""), "");
    }

    #[test]
    fn a_long_document_is_cut_around_the_match() {
        let search = "The most common type of search is to find all documents containing given \
            query terms and return them in order of their similarity to the query.";
        assert_eq!(
            headline_of(search, "query & similarity", ""),
            "containing given <b>query</b> terms and return them in order of their \
             <b>similarity</b> to the <b>query</b>."
        );
        let ten = "one two three four five six seven eight nine ten ".repeat(5);
        assert_eq!(
            headline_of(&format!("{ten}cat {ten}"), "cat", ""),
            "<b>cat</b> one two three four five six seven eight nine ten one two three four"
        );
        assert_eq!(
            headline_of(&ten, "cat", ""),
            "one two three four five six seven eight nine ten one two three four five"
        );
        assert_eq!(
            headline_of(&format!("cat {ten}"), "cat", "MaxWords=5, MinWords=2"),
            "<b>cat</b> one two three"
        );
    }

    #[test]
    fn options_are_read() {
        let options = Options::parse(" startsel = << , STOPSEL=\">> \",ShortWord=0 ").unwrap();
        assert_eq!(
            (options.start.as_str(), options.stop.as_str()),
            ("<<", ">> ")
        );
        assert_eq!(options.short_word, 0);
        let options =
            Options::parse("StartSel=\"a, b\", StopSel = >> , MinWords=3,MaxWords=4").unwrap();
        assert_eq!(options.start, "a, b");
        assert_eq!(options.stop, ">>");
        assert_eq!((options.min_words, options.max_words), (3, 4));
        for wrong in [
            "MaxWords",
            "MaxWords=x",
            "Colour=red",
            "MinWords=50",
            "MinWords=0",
            "HighlightAll=maybe",
        ] {
            assert!(Options::parse(wrong).is_err(), "{wrong}");
        }
        assert!(matches!(
            Options::parse("MaxFragments=2"),
            Err(Error::Unsupported(_))
        ));
        assert!(Options::parse("MaxFragments=0").is_ok());
    }
}
