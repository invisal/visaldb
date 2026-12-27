//! Splits a text into words.
//!
//! The words are those of the Unicode rules for word boundaries (UAX #29), which know
//! letters with marks, and numbers such as `3.14`. Two things are different, both as in
//! PostgreSQL: an apostrophe and an underscore end a word, so "don't" is "don" and "t", and
//! `first_name` is found by "name".
//!
//! A script without spaces between words gets no better words here than those rules give
//! it: one for each sign of Chinese, Japanese, Thai or Khmer.

use unicode_segmentation::UnicodeSegmentation;

/// Returns each word with the position of its first byte in the text.
pub fn words(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let words = text.unicode_word_indices();
    words.flat_map(|(start, word)| {
        let ends = |letter: char| matches!(letter, '_' | '\'' | '\u{2019}');
        let mut offset = start;
        word.split_inclusive(ends).filter_map(move |piece| {
            let own = offset;
            offset += piece.len();
            let piece = piece.trim_end_matches(ends);
            piece
                .contains(char::is_alphanumeric)
                .then_some((own, piece))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::words;

    fn split(text: &str) -> Vec<&str> {
        words(text).map(|(_, word)| word).collect()
    }

    #[test]
    fn a_text_is_split_into_its_words() {
        assert_eq!(split("The Fat Rats!"), ["The", "Fat", "Rats"]);
        assert_eq!(split("up-to-date"), ["up", "to", "date"]);
        assert_eq!(
            split("pi is 3.14, or 1,000"),
            ["pi", "is", "3.14", "or", "1,000"]
        );
        assert_eq!(split("  ... --- "), [""; 0]);
        assert_eq!(split(""), [""; 0]);
    }

    #[test]
    fn apostrophes_and_underscores_end_a_word() {
        assert_eq!(split("don't"), ["don", "t"]);
        assert_eq!(split("l\u{2019}homme"), ["l", "homme"]);
        assert_eq!(split("first_name __x__"), ["first", "name", "x"]);
        assert_eq!(split("'quoted'"), ["quoted"]);
    }

    #[test]
    fn words_come_with_where_they_start() {
        let found: Vec<_> = words("a caf\u{e9}_bar's x").collect();
        assert_eq!(
            found,
            [(0, "a"), (2, "caf\u{e9}"), (8, "bar"), (12, "s"), (14, "x")]
        );
    }

    #[test]
    fn letters_with_marks_stay_in_their_word() {
        // An "e" and the mark for an accent, and a word of Hindi with vowel signs.
        assert_eq!(split("cafe\u{301} ok"), ["cafe\u{301}", "ok"]);
        assert_eq!(
            split("\u{939}\u{93f}\u{928}\u{94d}\u{926}\u{940} x").len(),
            2
        );
    }
}
