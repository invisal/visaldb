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
            _ => return Ok(Value::Null),
        };
        Ok(Value::Text(result))
    }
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
