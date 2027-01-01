//! The names of types, as for a column or in a cast: `int`, `varchar(20)`, `numeric(10, 2)`,
//! `timestamp with time zone`, `double precision`, `int[]`.

use super::Parser;
use super::tree::DataType;
use crate::Result;
use crate::sql::token::{Symbol, Token};

impl Parser<'_> {
    pub fn data_type(&mut self) -> Result<DataType> {
        let start = self.at;
        let mut data_type = self.plain_type()?;
        loop {
            let mut has_size = false;
            if self.take_symbol(Symbol::LBracket) {
                if let Some(Token::Number(_)) = self.peek() {
                    self.at += 1;
                    has_size = true;
                }
                self.expect_symbol(Symbol::RBracket)?;
            } else if !self.take("ARRAY") {
                break;
            }
            data_type = DataType {
                name: String::new(),
                quoted: false,
                schema: None,
                modifiers: Vec::new(),
                with_zone: None,
                element: Some(Box::new(data_type)),
                has_size,
                text: String::new(),
            };
        }
        data_type.text = self.text(start, self.at).to_owned();
        Ok(data_type)
    }

    /// A type that is no array.
    fn plain_type(&mut self) -> Result<DataType> {
        let start = self.at;
        let mut path = self.path("a type")?;
        let name = path.pop().expect("a path is never empty");
        let mut data_type = DataType {
            name: name.value,
            quoted: name.quoted,
            schema: path.pop().map(|schema| schema.value),
            modifiers: Vec::new(),
            with_zone: None,
            element: None,
            has_size: false,
            text: String::new(),
        };
        if !path.is_empty() {
            self.at = start;
            return self.expected("a type");
        }
        if !data_type.quoted {
            let second = match data_type.name.as_str() {
                "double" => "PRECISION",
                "character" | "char" => "VARYING",
                _ => "",
            };
            if !second.is_empty() && self.is_nth(0, second) {
                self.at += 1;
                data_type.name = format!("{} {}", data_type.name, second.to_ascii_lowercase());
            }
        }
        // `INTERVAL DAY` is another type than `INTERVAL`.
        const FIELDS: [&str; 6] = ["YEAR", "MONTH", "DAY", "HOUR", "MINUTE", "SECOND"];
        if data_type.name == "interval"
            && !data_type.quoted
            && let Some(field) = FIELDS.iter().find(|field| self.is_nth(0, field))
        {
            self.at += 1;
            data_type.name = format!("interval {}", field.to_ascii_lowercase());
        }
        if self.take_symbol(Symbol::LParen) {
            data_type.modifiers = self.list(|parser| {
                let start = parser.at;
                while !parser.is_symbol(Symbol::Comma) && !parser.is_symbol(Symbol::RParen) {
                    if parser.next().is_none() {
                        return parser.expected(")");
                    }
                }
                Ok(parser.text(start, parser.at).to_owned())
            })?;
            self.expect_symbol(Symbol::RParen)?;
        }
        if !data_type.quoted && ["timestamp", "time"].contains(&data_type.name.as_str()) {
            if self.take_all(&["WITH", "TIME", "ZONE"]) {
                data_type.with_zone = Some(true);
            } else if self.take_all(&["WITHOUT", "TIME", "ZONE"]) {
                data_type.with_zone = Some(false);
            }
        }
        data_type.text = self.text(start, self.at).to_owned();
        Ok(data_type)
    }
}
