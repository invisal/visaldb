//! JSON as text. `Json` is the text of the client, and `Jsonb` has the form that PostgreSQL
//! gives a JSONB, so that both databases return the same.
//!
//! In a `Jsonb`, the names of an object are sorted by their length and then by their bytes.
//! If a name was there twice, only the last one is left. Numbers have no exponent, but all
//! their digits. There is one space after each `:` and `,`.

use std::{fmt::Write, ops::Range};

use super::Value;

/// How deeply arrays and objects can be nested. Reading them needs some stack for each.
const MAX_DEPTH: usize = 1000;
/// The most digits of a number, before and after the point, as in PostgreSQL.
const MAX_WHOLE: i64 = 131_072;
const MAX_SCALE: i64 = 16_383;
/// The most zeros that exponents can add to one value, as `1e100000` is short.
const MAX_ZEROS: usize = 1 << 20;

/// A valid JSON text, as it was written.
#[derive(Clone, Debug, PartialEq)]
pub struct Json(String);

/// A JSON text in the form that is the same for the same content, except for zeros at the
/// end of numbers.
#[derive(Clone, Debug, PartialEq)]
pub struct Jsonb(String);

impl Json {
    pub fn parse(text: impl Into<String>) -> Option<Self> {
        let text = text.into();
        let mut reader = Reader::new(&text);
        reader.skip_value(0)?;
        reader.is_at_end().then_some(Self(text))
    }

    /// For a text that was checked when it was stored.
    pub(super) fn stored(text: String) -> Self {
        Self(text)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns a member of an object or an array.
    pub fn get(&self, key: &Value) -> Option<Self> {
        find(&self.0, key).map(|found| Self(found.to_owned()))
    }
}

impl Jsonb {
    /// Also refuses `\u0000` and half of a pair such as `\ud83d`, as no text can have them.
    pub fn parse(text: &str) -> Option<Self> {
        let mut writer = Writer {
            reader: Reader::new(text),
            text: String::with_capacity(text.len()),
            zeros: MAX_ZEROS,
        };
        writer.value(0)?;
        writer.reader.is_at_end().then_some(Self(writer.text))
    }

    /// For a text that was checked when it was stored.
    pub(super) fn stored(text: String) -> Self {
        Self(text)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns a member of an object or an array. As in PostgreSQL, any other value is like
    /// an array that has only this value.
    pub fn get(&self, key: &Value) -> Option<Self> {
        if matches!(key, Value::Integer(0 | -1)) && !self.0.starts_with(['{', '[']) {
            return Some(self.clone());
        }
        find(&self.0, key).map(|found| Self(found.to_owned()))
    }
}

impl From<Jsonb> for Json {
    fn from(value: Jsonb) -> Self {
        Self(value.0)
    }
}

/// Returns the content of a string without its quotes, and otherwise the JSON text. `None`
/// if the string has something that no text can have.
pub fn json_as_text(json: &str) -> Option<String> {
    match json.trim_ascii() {
        text if text.starts_with('"') => unescape(text),
        text => Some(text.to_owned()),
    }
}

/// Returns the member of an object with a name, or of an array with a position, which counts
/// from the end if it is negative.
fn find<'t>(json: &'t str, key: &Value) -> Option<&'t str> {
    let mut reader = Reader::new(json);
    match (key, reader.peek()?) {
        (Value::Text(name), b'{') => {
            let mut found = None;
            reader.members(b'}', |reader| {
                // This is `None` for a name that no text can be equal to.
                let member = unescape(reader.name()?);
                let value = reader.raw_value(0)?;
                if member.as_ref() == Some(name) {
                    found = Some(value);
                }
                Some(())
            })?;
            found
        }
        (Value::Integer(position), b'[') => {
            let mut skipped = *position;
            if skipped < 0 {
                let mut counter = Reader::new(json);
                counter.members(b']', |reader| {
                    skipped += 1;
                    reader.skip_value(0)
                })?;
            }
            // Now the position from the start, or still negative if there are too few.
            let mut found = None;
            reader.members(b']', |reader| {
                let value = reader.raw_value(0)?;
                if skipped == 0 {
                    found = Some(value);
                }
                skipped = skipped.saturating_sub(1);
                Some(())
            })?;
            found
        }
        _ => None,
    }
}

/// Reads JSON. All functions return `None` if the text is not valid.
struct Reader<'t> {
    text: &'t str,
    position: usize,
}

impl<'t> Reader<'t> {
    fn new(text: &'t str) -> Self {
        Self { text, position: 0 }
    }

    /// Returns the next byte that is not a space.
    fn peek(&mut self) -> Option<u8> {
        let rest = &self.text.as_bytes()[self.position..];
        let is_space = |byte: &u8| matches!(byte, b' ' | b'\t' | b'\n' | b'\r');
        self.position += rest.iter().take_while(|byte| is_space(byte)).count();
        self.byte()
    }

    fn byte(&self) -> Option<u8> {
        self.text.as_bytes().get(self.position).copied()
    }

    fn take(&mut self, wanted: u8) -> Option<()> {
        (self.peek()? == wanted).then(|| self.position += 1)
    }

    fn is_at_end(&mut self) -> bool {
        self.peek().is_none()
    }

    /// Reads an array or an object with everything in it. `read` is called for each member.
    fn members(&mut self, end: u8, mut read: impl FnMut(&mut Self) -> Option<()>) -> Option<()> {
        self.position += 1;
        if self.peek()? == end {
            self.position += 1;
            return Some(());
        }
        loop {
            read(self)?;
            match self.peek()? {
                b',' => self.position += 1,
                byte if byte == end => {
                    self.position += 1;
                    return Some(());
                }
                _ => return None,
            }
        }
    }

    /// Reads the name of a member and the `:`. The name still has its quotes.
    fn name(&mut self) -> Option<&'t str> {
        if self.peek()? != b'"' {
            return None;
        }
        let name = self.scalar()?;
        self.take(b':')?;
        Some(name)
    }

    fn raw_value(&mut self, depth: usize) -> Option<&'t str> {
        self.peek()?;
        let start = self.position;
        self.skip_value(depth)?;
        Some(&self.text[start..self.position])
    }

    fn skip_value(&mut self, depth: usize) -> Option<()> {
        if depth > MAX_DEPTH {
            return None;
        }
        match self.peek()? {
            b'{' => self.members(b'}', |reader| {
                reader.name()?;
                reader.skip_value(depth + 1)
            }),
            b'[' => self.members(b']', |reader| reader.skip_value(depth + 1)),
            _ => self.scalar().map(|_| ()),
        }
    }

    /// Reads a string, a number, or `true`, `false` and `null`. The caller used `peek`.
    fn scalar(&mut self) -> Option<&'t str> {
        let start = self.position;
        match self.byte()? {
            b'"' => self.string()?,
            b'-' | b'0'..=b'9' => self.number()?,
            _ => {
                let rest = &self.text.as_bytes()[start..];
                let words = ["true", "false", "null"];
                let mut words = words.iter();
                let word = words.find(|word| rest.starts_with(word.as_bytes()))?;
                self.position += word.len();
            }
        }
        Some(&self.text[start..self.position])
    }

    fn string(&mut self) -> Option<()> {
        self.position += 1;
        loop {
            let byte = self.byte()?;
            self.position += 1;
            match byte {
                b'"' => return Some(()),
                b'\\' => {
                    let escaped = self.byte()?;
                    self.position += 1;
                    match escaped {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {}
                        b'u' => {
                            for _ in 0..4 {
                                self.byte().filter(u8::is_ascii_hexdigit)?;
                                self.position += 1;
                            }
                        }
                        _ => return None,
                    }
                }
                0..0x20 => return None,
                _ => {}
            }
        }
    }

    fn number(&mut self) -> Option<()> {
        if self.byte()? == b'-' {
            self.position += 1;
        }
        match self.byte()? {
            b'0' => self.position += 1,
            _ => self.digits()?,
        }
        if self.byte() == Some(b'.') {
            self.position += 1;
            self.digits()?;
        }
        if matches!(self.byte(), Some(b'e' | b'E')) {
            self.position += 1;
            if matches!(self.byte(), Some(b'+' | b'-')) {
                self.position += 1;
            }
            self.digits()?;
        }
        Some(())
    }

    /// Reads at least one digit.
    fn digits(&mut self) -> Option<()> {
        let rest = &self.text.as_bytes()[self.position..];
        let count = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
        self.position += count;
        (count > 0).then_some(())
    }
}

/// Reads JSON and writes it as a `Jsonb`.
struct Writer<'t> {
    reader: Reader<'t>,
    text: String,
    /// How many zeros the exponents can still add.
    zeros: usize,
}

impl Writer<'_> {
    fn value(&mut self, depth: usize) -> Option<()> {
        if depth > MAX_DEPTH {
            return None;
        }
        match self.reader.peek()? {
            b'{' => self.object(depth),
            b'[' => {
                self.text.push('[');
                self.members(b']', |writer| writer.value(depth + 1))?;
                self.text.push(']');
                Some(())
            }
            b'"' => {
                let value = unescape(self.reader.scalar()?)?;
                escape(&mut self.text, &value);
                Some(())
            }
            b'-' | b'0'..=b'9' => {
                let number = self.reader.scalar()?;
                self.number(number)
            }
            _ => {
                self.text.push_str(self.reader.scalar()?);
                Some(())
            }
        }
    }

    /// Like `Reader::members`, and writes the commas.
    fn members(&mut self, end: u8, mut each: impl FnMut(&mut Self) -> Option<()>) -> Option<()> {
        self.reader.position += 1;
        if self.reader.peek()? == end {
            self.reader.position += 1;
            return Some(());
        }
        loop {
            each(self)?;
            match self.reader.peek()? {
                b',' => {
                    self.reader.position += 1;
                    self.text.push_str(", ");
                }
                byte if byte == end => {
                    self.reader.position += 1;
                    return Some(());
                }
                _ => return None,
            }
        }
    }

    fn object(&mut self, depth: usize) -> Option<()> {
        self.text.push('{');
        let start = self.text.len();
        // The names, and where they are in the text with their values.
        let mut members: Vec<(String, Range<usize>)> = Vec::new();
        self.members(b'}', |writer| {
            let name = unescape(writer.reader.name()?)?;
            let start = writer.text.len();
            escape(&mut writer.text, &name);
            writer.text.push_str(": ");
            writer.value(depth + 1)?;
            members.push((name, start..writer.text.len()));
            Some(())
        })?;
        let is_sorted = |pair: &[(String, _)]| {
            let (one, other) = (&pair[0].0, &pair[1].0);
            (one.len(), one) < (other.len(), other)
        };
        if !members.windows(2).all(is_sorted) {
            // Those with the same name stay in their order.
            members.sort_by(|(one, _), (other, _)| (one.len(), one).cmp(&(other.len(), other)));
            let unsorted = self.text.split_off(start);
            for (position, (name, range)) in members.iter().enumerate() {
                if members
                    .get(position + 1)
                    .is_some_and(|next| next.0 == *name)
                {
                    continue;
                }
                if self.text.len() > start {
                    self.text.push_str(", ");
                }
                let range = range.start - start..range.end - start;
                self.text.push_str(&unsorted[range]);
            }
        }
        self.text.push('}');
        Some(())
    }

    /// Writes a number without an exponent. As in PostgreSQL, `1.50e1` is `15.0`.
    fn number(&mut self, number: &str) -> Option<()> {
        let (sign, number) = match number.strip_prefix('-') {
            Some(number) => ("-", number),
            None => ("", number),
        };
        let (number, exponent) = match number.split_once(['e', 'E']) {
            Some((number, exponent)) => (number, exponent.parse::<i32>().ok()?.into()),
            None => (number, 0_i64),
        };
        let (whole, part) = number.split_once('.').unwrap_or((number, ""));
        let digits = [whole, part].concat();
        let is_zero = digits.bytes().all(|digit| digit == b'0');
        if !is_zero {
            self.text.push_str(sign);
        }

        let count = digits.len() as i64;
        // Where the point is in the digits. It can also be before or after all of them.
        let point = whole.len() as i64 + exponent;
        let scale = (part.len() as i64 - exponent).max(0);
        let first = digits.bytes().take_while(|digit| *digit == b'0').count() as i64;
        if point - first > MAX_WHOLE && !is_zero || scale > MAX_SCALE {
            return None;
        }
        let split = point.clamp(0, count) as usize;
        let before = digits[..split].trim_start_matches('0');
        if is_zero || point <= first {
            self.text.push('0');
        } else {
            self.text.push_str(before);
            self.zeros((point - count).max(0))?;
        }
        if scale > 0 {
            self.text.push('.');
            let zeros = (-point).clamp(0, scale);
            self.zeros(zeros)?;
            self.text.push_str(&digits[split..]);
        }
        Some(())
    }

    fn zeros(&mut self, count: i64) -> Option<()> {
        let count = usize::try_from(count).ok()?;
        self.zeros = self.zeros.checked_sub(count)?;
        self.text.extend(std::iter::repeat_n('0', count));
        Some(())
    }
}

/// Returns the content of a valid string with quotes, or `None` if no text can have it.
fn unescape(string: &str) -> Option<String> {
    let mut rest = &string[1..string.len() - 1];
    let mut text = String::with_capacity(rest.len());
    while let Some(position) = rest.find('\\') {
        text.push_str(&rest[..position]);
        let escaped = rest.as_bytes()[position + 1];
        rest = &rest[position + 2..];
        text.push(match escaped {
            b'b' => '\x08',
            b'f' => '\x0c',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => {
                let mut unit = take_unit(&mut rest)?;
                if (0xd800..0xdc00).contains(&unit) {
                    // Characters above U+FFFF are written as two halves.
                    rest = rest.strip_prefix("\\u")?;
                    let low = take_unit(&mut rest)?;
                    if !(0xdc00..0xe000).contains(&low) {
                        return None;
                    }
                    unit = 0x10000 + ((unit - 0xd800) << 10) + (low - 0xdc00);
                }
                char::from_u32(unit).filter(|found| *found != '\0')?
            }
            other => char::from(other),
        });
    }
    text.push_str(rest);
    Some(text)
}

fn take_unit(rest: &mut &str) -> Option<u32> {
    let (digits, after) = rest.split_at_checked(4)?;
    *rest = after;
    u32::from_str_radix(digits, 16).ok()
}

/// Adds the text as a string with quotes.
fn escape(json: &mut String, text: &str) {
    json.push('"');
    for part in text.split_inclusive(|c: char| c < ' ' || c == '"' || c == '\\') {
        let last = part.as_bytes()[part.len() - 1];
        let short = match last {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            b'\n' => "\\n",
            b'\r' => "\\r",
            b'\t' => "\\t",
            0x08 => "\\b",
            0x0c => "\\f",
            0..0x20 => "",
            _ => {
                json.push_str(part);
                continue;
            }
        };
        json.push_str(&part[..part.len() - 1]);
        json.push_str(short);
        if short.is_empty() {
            let _ = write!(json, "\\u{last:04x}");
        }
    }
    json.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jsonb_has_the_form_of_postgres() {
        for (text, expected) in [
            (" { } ", "{}"),
            ("[]", "[]"),
            ("[1,\ttrue , null\n,\"a\"]", "[1, true, null, \"a\"]"),
            (
                r#"{"bb":1,"a":{"y":[ ],"x":{}},"c":2,"":3}"#,
                r#"{"": 3, "a": {"x": {}, "y": []}, "c": 2, "bb": 1}"#,
            ),
            (r#"{"a":1,"b":2,"a":3}"#, r#"{"a": 3, "b": 2}"#),
            (r#"{"a":1,"\u0061":3}"#, r#"{"a": 3}"#),
            (
                r#""\u00e9\ud83d\ude00\/\n\u0001\"\\""#,
                r#""é😀/\n\u0001\"\\""#,
            ),
            ("1.10", "1.10"),
            (
                "123456789012345678901234567890.5",
                "123456789012345678901234567890.5",
            ),
            ("-0", "0"),
            ("-0.0", "0.0"),
            ("1e2", "100"),
            ("1.50E1", "15.0"),
            ("1.5e3", "1500"),
            ("-12e-3", "-0.012"),
            ("0.001e2", "0.1"),
            ("0.001e3", "1"),
            ("0.05e3", "50"),
            ("0e5", "0"),
            ("0e-5", "0.00000"),
            ("12.5e-1", "1.25"),
        ] {
            let found = Jsonb::parse(text).unwrap_or_else(|| panic!("{text}"));
            assert_eq!(found.as_str(), expected, "{text}");
            assert_eq!(Jsonb::parse(expected), Some(found), "{text}");
            assert_eq!(Json::parse(text).unwrap().as_str(), text);
        }
        for text in [
            "\"\\u0000\"",
            "\"\\ud83d\"",
            "\"\\ude00\"",
            "1e200000",
            "1e-20000",
        ] {
            assert_eq!(Jsonb::parse(text), None, "{text}");
            assert!(Json::parse(text).is_some(), "{text}");
        }
        // A short text cannot become a very long one.
        let numbers = vec!["1e131000"; 100].join(",");
        assert_eq!(Jsonb::parse(&format!("[{numbers}]")), None);
    }

    #[test]
    fn invalid_texts_are_refused() {
        for text in [
            "",
            " ",
            "{",
            "[",
            "[1",
            "[1,]",
            "[,1]",
            "[1 2]",
            "{\"a\"}",
            "{\"a\":}",
            "{a:1}",
            "{\"a\":1,}",
            "{1:2}",
            "01",
            "1.",
            ".5",
            "+1",
            "-",
            "1e",
            "1e+",
            "1a",
            "tru",
            "True",
            "nullx",
            "\"a",
            "\"\\x\"",
            "\"\\u12g4\"",
            "\"\n\"",
            "'a'",
            "1 1",
            "[1}",
            "\u{a0}1",
            "NaN",
        ] {
            assert_eq!(Json::parse(text), None, "{text}");
            assert_eq!(Jsonb::parse(text), None, "{text}");
        }
    }

    #[test]
    fn the_depth_is_limited() {
        let nested = |depth| "[".repeat(depth) + &"]".repeat(depth);
        for (text, is_valid) in [(nested(1000), true), (nested(1_000_000), false)] {
            assert_eq!(Json::parse(text.as_str()).is_some(), is_valid);
            assert_eq!(Jsonb::parse(&text).is_some(), is_valid);
        }
    }

    #[test]
    fn members_can_be_found() {
        let text = r#" {"a" : [1, {"b":2} , "x\ty"], "n":null, "a\"b":"q", "n2":1, "n2":2} "#;
        let name = |name: &str| Value::Text(name.into());
        let (json, jsonb) = (Json::parse(text).unwrap(), Jsonb::parse(text).unwrap());
        for (key, in_json, in_jsonb) in [
            (
                name("a"),
                Some(r#"[1, {"b":2} , "x\ty"]"#),
                Some(r#"[1, {"b": 2}, "x\ty"]"#),
            ),
            (name("n"), Some("null"), Some("null")),
            (name("a\"b"), Some("\"q\""), Some("\"q\"")),
            (name("n2"), Some("2"), Some("2")),
            (name("b"), None, None),
            (Value::Integer(0), None, None),
            (Value::Null, None, None),
        ] {
            let found = json.get(&key);
            assert_eq!(found.as_ref().map(Json::as_str), in_json, "{key:?}");
            let found = jsonb.get(&key);
            assert_eq!(found.as_ref().map(Jsonb::as_str), in_jsonb, "{key:?}");
        }
        let list = jsonb.get(&name("a")).unwrap();
        for (position, expected) in [
            (0, Some("1")),
            (2, Some("\"x\\ty\"")),
            (3, None),
            (-1, Some("\"x\\ty\"")),
            (-3, Some("1")),
            (-4, None),
            (i64::MAX, None),
            (i64::MIN, None),
        ] {
            let found = list.get(&Value::Integer(position));
            assert_eq!(found.as_ref().map(Jsonb::as_str), expected, "{position}");
        }
        for (position, is_found) in [(0, true), (-1, true), (1, false)] {
            let key = Value::Integer(position);
            assert_eq!(Jsonb::parse("5").unwrap().get(&key).is_some(), is_found);
            assert_eq!(Json::parse("5").unwrap().get(&key), None);
        }
        assert_eq!(json_as_text("\"x\\ty\"").as_deref(), Some("x\ty"));
        assert_eq!(json_as_text("\"\\u0000\""), None);
    }
}
