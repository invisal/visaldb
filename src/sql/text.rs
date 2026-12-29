//! `||` and the functions for texts, as in PostgreSQL. Positions and lengths count characters.

use std::borrow::Cow;

use crate::{Error, Result, relational::Value};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TextFunction {
    /// `a || b || c`, also for blobs.
    Join,
    /// The same, but without those that are NULL.
    Concat,
    /// The first argument is put between the others.
    ConcatWithSeparator,
    Lower,
    Upper,
    /// Also for blobs.
    Length,
    /// The number of bytes.
    OctetLength,
    /// The first position, counted from 1, and maybe how many characters.
    Substring,
    /// Without the second argument, this removes spaces, and otherwise all characters in it.
    Trim(Side),
    Replace,
    Left,
    Right,
    /// Where the second text is in the first one, or 0.
    Position,
    StartsWith,
    /// The MD5 of the bytes of the text, as 32 hexadecimal digits.
    Md5,
    /// The part with this number, counted from 1, of a text that is split at a separator. A
    /// negative number counts from the end.
    SplitPart,
    /// The text with so many characters: filled at this side with spaces or with another
    /// text, or cut at its end.
    Pad(Side),
    /// Each word with a capital first and small letters after it.
    InitCap,
    Reverse,
    /// The text so many times.
    Repeat,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Side {
    Both,
    Start,
    End,
}

/// What an argument has to be.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Argument {
    Text,
    TextOrBlob,
    Integer,
    /// Becomes a text.
    Any,
}

/// Functions in each other can make a text much longer very quickly, and all of it has to fit
/// into the memory.
const MAX_LENGTH: usize = 256 << 20;

const TOO_LONG: Error = Error::Calculation("the text has more than 256 MB");
const NEGATIVE_LENGTH: Error = Error::Calculation("negative substring length");

impl TextFunction {
    /// Returns what the argument at this position has to be, if there can be so many.
    pub fn arguments(self, count: usize) -> Option<Vec<Argument>> {
        use Argument::{Any, Integer, Text, TextOrBlob};
        use TextFunction as F;

        let (least, all) = match self {
            // Binding checks these on its own.
            F::Join | F::Concat => return (count > 0).then(|| vec![Any; count]),
            F::ConcatWithSeparator => {
                let others = count.checked_sub(1).filter(|others| *others > 0)?;
                return Some([vec![Text], vec![Any; others]].concat());
            }
            F::Lower | F::Upper => (1, vec![Text]),
            F::Length | F::OctetLength => (1, vec![TextOrBlob]),
            F::Substring => (2, vec![Text, Integer, Integer]),
            F::Trim(_) => (1, vec![Text, Text]),
            F::Replace => (3, vec![Text, Text, Text]),
            F::Left | F::Right => (2, vec![Text, Integer]),
            F::Position | F::StartsWith => (2, vec![Text, Text]),
            F::Md5 | F::InitCap | F::Reverse => (1, vec![Text]),
            F::SplitPart => (3, vec![Text, Text, Integer]),
            F::Pad(_) => (2, vec![Text, Integer, Text]),
            F::Repeat => (2, vec![Text, Integer]),
        };
        let fits = (least..=all.len()).contains(&count);
        fits.then(|| all[..count].to_vec())
    }

    /// The arguments must be as in `arguments`, and as texts for `Any`, where only
    /// `Concat` and `ConcatWithSeparator` can also have booleans.
    pub fn call(self, arguments: &[Cow<'_, Value>]) -> Result<Value> {
        let arguments = arguments.iter().map(|each| &**each);
        let arguments: Vec<&Value> = arguments.collect();
        match (self, &arguments[..]) {
            (TextFunction::Concat, all) => return join(all, ""),
            (TextFunction::ConcatWithSeparator, [separator, all @ ..]) => {
                return match separator {
                    Value::Text(separator) => join(all, separator),
                    _ => Ok(Value::Null),
                };
            }
            (_, all) if all.contains(&&Value::Null) => return Ok(Value::Null),
            (TextFunction::Join, all @ [Value::Blob(_), ..]) => {
                let blobs = all.iter().filter_map(|value| match value {
                    Value::Blob(blob) => Some(&blob[..]),
                    _ => None,
                });
                check_length(blobs.clone().map(<[u8]>::len))?;
                return Ok(Value::Blob(blobs.collect::<Vec<_>>().concat()));
            }
            (TextFunction::Join, all) => return join(all, ""),
            (TextFunction::Length | TextFunction::OctetLength, [Value::Blob(blob)]) => {
                return Ok(Value::Integer(blob.len() as i64));
            }
            _ => {}
        }
        let (Some(Value::Text(text)), others) = (arguments.first(), &arguments[1..]) else {
            return Ok(Value::Null);
        };
        let result = match (self, others) {
            (TextFunction::Lower, []) => change(text, str::to_ascii_lowercase, lower),
            (TextFunction::Upper, []) => change(text, str::to_ascii_uppercase, upper),
            (TextFunction::Length, []) => {
                return Ok(Value::Integer(text.chars().count() as i64));
            }
            (TextFunction::OctetLength, []) => return Ok(Value::Integer(text.len() as i64)),
            (TextFunction::Substring, [Value::Integer(start)]) => {
                skip(text, start.saturating_sub(1)).to_owned()
            }
            (TextFunction::Substring, [Value::Integer(start), Value::Integer(length)]) => {
                if *length < 0 {
                    return Err(NEGATIVE_LENGTH);
                }
                // The start can be before the text. The length counts from there.
                let end = start.saturating_add(*length).saturating_sub(1);
                let start = start.saturating_sub(1).max(0);
                take(skip(text, start), end.saturating_sub(start)).to_owned()
            }
            (TextFunction::Trim(side), []) => trim(text, side, |character| character == ' '),
            (TextFunction::Trim(side), [Value::Text(removed)]) => {
                trim(text, side, |character| removed.contains(character))
            }
            (TextFunction::Replace, [Value::Text(from), Value::Text(to)]) => {
                if from.is_empty() || text.len() < from.len() {
                    return Ok(Value::Text(text.clone()));
                }
                if (text.len() / from.len()).saturating_mul(to.len()) > MAX_LENGTH / 2 {
                    let count = text.matches(from.as_str()).count();
                    check_length([text.len(), count.saturating_mul(to.len())].into_iter())?;
                }
                text.replace(from.as_str(), to)
            }
            // A negative number says how many to leave out on the other side.
            (TextFunction::Left, [Value::Integer(count)]) => match count {
                0.. => take(text, *count).to_owned(),
                _ => take(text, length(text).saturating_add(*count)).to_owned(),
            },
            (TextFunction::Right, [Value::Integer(count)]) => match count {
                0.. => skip(text, length(text).saturating_sub(*count)).to_owned(),
                _ => skip(text, count.saturating_neg()).to_owned(),
            },
            (TextFunction::Position, [Value::Text(wanted)]) => {
                let found = text.find(wanted.as_str());
                let position = found.map_or(0, |start| length(&text[..start]) + 1);
                return Ok(Value::Integer(position));
            }
            (TextFunction::StartsWith, [Value::Text(start)]) => {
                return Ok(Value::Boolean(text.starts_with(start.as_str())));
            }
            (TextFunction::Md5, []) => {
                let digits = md5(text.as_bytes()).map(|byte| format!("{byte:02x}"));
                digits.concat()
            }
            (TextFunction::SplitPart, [Value::Text(separator), Value::Integer(number)]) => {
                split_part(text, separator, *number)?.to_owned()
            }
            (TextFunction::Pad(side), [Value::Integer(count)]) => pad(text, *count, " ", side)?,
            (TextFunction::Pad(side), [Value::Integer(count), Value::Text(with)]) => {
                pad(text, *count, with, side)?
            }
            (TextFunction::InitCap, []) => {
                let mut in_word = false;
                let letters = text.chars().map(|letter| {
                    let changed = if in_word {
                        lower(letter)
                    } else {
                        upper(letter)
                    };
                    in_word = letter.is_alphanumeric();
                    changed
                });
                letters.collect()
            }
            (TextFunction::Reverse, []) => text.chars().rev().collect(),
            (TextFunction::Repeat, [Value::Integer(count)]) => {
                let count = usize::try_from(*count).unwrap_or(0);
                check_length([text.len().saturating_mul(count)].into_iter())?;
                text.repeat(count)
            }
            _ => return Ok(Value::Null),
        };
        Ok(Value::Text(result))
    }
}

fn split_part<'t>(text: &'t str, separator: &str, number: i64) -> Result<&'t str> {
    let position = match number {
        0 => return Err(Error::Calculation("the part of split_part must not be 0")),
        number => usize::try_from(number.unsigned_abs() - 1).unwrap_or(usize::MAX),
    };
    // Nothing splits it, so it is its only part.
    if separator.is_empty() {
        return Ok(if position == 0 { text } else { "" });
    }
    let part = match number > 0 {
        true => text.split(separator).nth(position),
        false => text.rsplit(separator).nth(position),
    };
    Ok(part.unwrap_or(""))
}

/// Returns the text with `count` characters. A longer one loses its end, on both sides.
fn pad(text: &str, count: i64, with: &str, side: Side) -> Result<String> {
    let count = count.max(0);
    let missing = count - length(text);
    if missing <= 0 || with.is_empty() {
        return Ok(take(text, count).to_owned());
    }
    // A character has at most 4 bytes.
    check_length(
        [usize::try_from(count)
            .unwrap_or(usize::MAX)
            .saturating_mul(4)]
        .into_iter(),
    )?;
    let filling: String = with.chars().cycle().take(missing as usize).collect();
    Ok(match side {
        Side::Start => filling + text,
        _ => text.to_owned() + &filling,
    })
}

/// MD5, as RFC 1321 describes it.
fn md5(bytes: &[u8]) -> [u8; 16] {
    const SHIFTS: [u32; 16] = [7, 12, 17, 22, 5, 9, 14, 20, 4, 11, 16, 23, 6, 10, 15, 21];
    let mut state: [u32; 4] = [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    let mut message = bytes.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend((bytes.len() as u64).wrapping_mul(8).to_le_bytes());
    for block in message.chunks_exact(64) {
        let word = |index: usize| {
            let bytes = &block[index * 4..index * 4 + 4];
            u32::from_le_bytes(bytes.try_into().expect("4 bytes"))
        };
        let [mut a, mut b, mut c, mut d] = state;
        for step in 0..64 {
            let (mixed, index) = match step / 16 {
                0 => ((b & c) | (!b & d), step),
                1 => ((d & b) | (!d & c), (5 * step + 1) % 16),
                2 => (b ^ c ^ d, (3 * step + 5) % 16),
                _ => (c ^ (b | !d), (7 * step) % 16),
            };
            // The whole part of 2^32 times the sine of the step, counted from 1.
            let constant = (((step + 1) as f64).sin().abs() * 4_294_967_296.0) as u32;
            let sum = a
                .wrapping_add(mixed)
                .wrapping_add(constant)
                .wrapping_add(word(index));
            let shift = SHIFTS[step / 16 * 4 + step % 4];
            (a, d, c) = (d, c, b);
            b = b.wrapping_add(sum.rotate_left(shift));
        }
        let sums = [a, b, c, d];
        for (state, sum) in state.iter_mut().zip(sums) {
            *state = state.wrapping_add(sum);
        }
    }
    let mut result = [0; 16];
    for (bytes, word) in result.chunks_exact_mut(4).zip(state) {
        bytes.copy_from_slice(&word.to_le_bytes());
    }
    result
}

fn length(text: &str) -> i64 {
    text.chars().count() as i64
}

/// Returns the text without its first characters.
fn skip(text: &str, count: i64) -> &str {
    &text[position_of(text, count)..]
}

/// Returns the first characters of a text.
fn take(text: &str, count: i64) -> &str {
    &text[..position_of(text, count)]
}

fn position_of(text: &str, count: i64) -> usize {
    let count = usize::try_from(count.max(0)).unwrap_or(usize::MAX);
    if count >= text.len() {
        return text.len(); // It never has more characters than bytes.
    }
    let mut starts = text.char_indices().map(|(start, _)| start);
    starts.nth(count).unwrap_or(text.len())
}

fn trim(text: &str, side: Side, is_removed: impl Fn(char) -> bool) -> String {
    let mut text = text;
    if side != Side::End {
        text = text.trim_start_matches(&is_removed);
    }
    if side != Side::Start {
        text = text.trim_end_matches(&is_removed);
    }
    text.to_owned()
}

/// Leaves out NULL.
fn join(all: &[&Value], separator: &str) -> Result<Value> {
    let texts = all.iter().filter_map(|value| match value {
        Value::Text(text) => Some(text.as_str()),
        Value::Boolean(true) => Some("t"),
        Value::Boolean(false) => Some("f"),
        _ => None,
    });
    check_length(texts.clone().map(|text| text.len() + separator.len()))?;
    Ok(Value::Text(texts.collect::<Vec<_>>().join(separator)))
}

fn check_length(lengths: impl Iterator<Item = usize>) -> Result<()> {
    let total = lengths.fold(0, usize::saturating_add);
    match total > MAX_LENGTH {
        true => Err(TOO_LONG),
        false => Ok(()),
    }
}

fn change(text: &str, ascii: fn(&str) -> String, one: fn(char) -> char) -> String {
    match text.is_ascii() {
        true => ascii(text),
        false => text.chars().map(one).collect(),
    }
}

/// Returns the character itself if it becomes more than one, as PostgreSQL does.
pub fn lower(character: char) -> char {
    only_one(character, character.to_lowercase())
}

fn upper(character: char) -> char {
    only_one(character, character.to_uppercase())
}

fn only_one(character: char, mut changed: impl Iterator<Item = char>) -> char {
    match (changed.next(), changed.next()) {
        (Some(changed), None) => changed,
        _ => character,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(function: TextFunction, arguments: &[Value]) -> Result<Value> {
        let arguments: Vec<_> = arguments.iter().map(Cow::Borrowed).collect();
        function.call(&arguments)
    }

    fn text(text: &str) -> Value {
        Value::Text(text.to_owned())
    }

    /// The examples of RFC 1321, and lengths around the end of a block.
    #[test]
    fn md5_is_as_its_rfc_says() {
        let cases = [
            ("", "d41d8cd98f00b204e9800998ecf8427e"),
            ("a", "0cc175b9c0f1b6a831c399e269772661"),
            ("abc", "900150983cd24fb0d6963f7d28e17f72"),
            ("message digest", "f96b697d7cb7938d525a2f31aaf161d0"),
            (
                "abcdefghijklmnopqrstuvwxyz",
                "c3fcd3d76192e4007dfb496cca67e13b",
            ),
            (
                "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
                "d174ab98d277d9f5a5611c2c9f419d9f",
            ),
            (
                "12345678901234567890123456789012345678901234567890123456789012345678901234567890",
                "57edf4a22be3c955ac49da2e2107b67a",
            ),
        ];
        for (input, expected) in cases {
            let found = call(TextFunction::Md5, &[text(input)]).unwrap();
            assert_eq!(found, text(expected), "{input:?}");
        }
        assert_eq!(
            call(TextFunction::Md5, &[Value::Null]).unwrap(),
            Value::Null
        );
    }

    /// As PostgreSQL does. `src/sql/tests/like_postgres.rs` has what PostgreSQL 17 answered.
    #[test]
    fn texts_are_split_padded_and_turned() {
        use TextFunction::{InitCap, Pad, Repeat, Reverse, SplitPart};
        let int = Value::Integer;
        let cases = [
            (SplitPart, vec![text("a,b,c"), text(","), int(2)], "b"),
            (SplitPart, vec![text("a,b,c"), text(","), int(-1)], "c"),
            (SplitPart, vec![text("a,b,c"), text(","), int(4)], ""),
            (SplitPart, vec![text("a,b,c"), text(","), int(-4)], ""),
            (SplitPart, vec![text("a--b"), text("--"), int(2)], "b"),
            (SplitPart, vec![text("a,b"), text(""), int(1)], "a,b"),
            (SplitPart, vec![text("a,b"), text(""), int(-1)], "a,b"),
            (SplitPart, vec![text("a,b"), text(""), int(2)], ""),
            (SplitPart, vec![text(",a"), text(","), int(1)], ""),
            (Pad(Side::Start), vec![text("7"), int(3), text("0")], "007"),
            (Pad(Side::Start), vec![text("hi"), int(5)], "   hi"),
            (
                Pad(Side::Start),
                vec![text("hi"), int(7), text("xy")],
                "xyxyxhi",
            ),
            (
                Pad(Side::End),
                vec![text("hi"), int(5), text("xy")],
                "hixyx",
            ),
            (Pad(Side::End), vec![text("hi"), int(4)], "hi  "),
            // A longer text loses its end, on both sides.
            (Pad(Side::Start), vec![text("hello"), int(2)], "he"),
            (Pad(Side::End), vec![text("hello"), int(2)], "he"),
            (Pad(Side::Start), vec![text("hi"), int(0)], ""),
            (Pad(Side::Start), vec![text("hi"), int(-3)], ""),
            (Pad(Side::Start), vec![text("hi"), int(5), text("")], "hi"),
            (Pad(Side::Start), vec![text("é"), int(3), text("ü")], "üüé"),
            (
                InitCap,
                vec![text("hi THOMAS o'neil_x élan")],
                "Hi Thomas O'Neil_X Élan",
            ),
            (InitCap, vec![text("3rd man")], "3rd Man"),
            (Reverse, vec![text("abc é")], "é cba"),
            (Repeat, vec![text("ab"), int(3)], "ababab"),
            (Repeat, vec![text("ab"), int(0)], ""),
            (Repeat, vec![text("ab"), int(-1)], ""),
        ];
        for (function, arguments, expected) in cases {
            let found = call(function, &arguments).unwrap();
            assert_eq!(found, text(expected), "{function:?} {arguments:?}");
        }
        assert!(call(SplitPart, &[text("a"), text(","), int(0)]).is_err());
        assert!(call(Repeat, &[text("ab"), int(i64::MAX)]).is_err());
        assert!(call(Pad(Side::Start), &[text("a"), int(i64::MAX)]).is_err());
        assert_eq!(call(Reverse, &[Value::Null]).unwrap(), Value::Null);
    }
}
