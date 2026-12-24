//! The types of PostgreSQL as its catalog has them: by OID, with names and modifiers.

use crate::relational::{Size, Type};

/// A type of PostgreSQL that the catalog lists.
pub struct PgType {
    pub oid: i32,
    /// As in `pg_type`, such as `int4`.
    pub name: &'static str,
    /// As `format_type` writes it, such as `integer`.
    pub shown: &'static str,
    /// Bytes, or -1 if it varies.
    pub length: i16,
    pub category: &'static str,
    /// The type of its arrays, or 0.
    pub array: i32,
    /// For an array, the type of its elements, or 0.
    pub element: i32,
    /// `p` for a type that only functions can have.
    pub kind: &'static str,
}

const fn base(
    oid: i32,
    name: &'static str,
    shown: &'static str,
    length: i16,
    category: &'static str,
    array: i32,
) -> PgType {
    PgType {
        oid,
        name,
        shown,
        length,
        category,
        array,
        element: 0,
        kind: "b",
    }
}

/// What the functions of triggers return.
pub const TRIGGER: i32 = 2279;

/// The types of values here, and those that the catalog itself has. Their OIDs are those of
/// PostgreSQL, which clients know.
pub const BASE_TYPES: &[PgType] = &[
    base(16, "bool", "boolean", 1, "B", 1000),
    base(17, "bytea", "bytea", -1, "U", 1001),
    base(18, "char", "\"char\"", 1, "Z", 1002),
    base(19, "name", "name", 64, "S", 1003),
    base(20, "int8", "bigint", 8, "N", 1016),
    base(21, "int2", "smallint", 2, "N", 1005),
    base(22, "int2vector", "int2vector", -1, "A", 1006),
    base(23, "int4", "integer", 4, "N", 1007),
    base(24, "regproc", "regproc", 4, "N", 1008),
    base(25, "text", "text", -1, "S", 1009),
    base(26, "oid", "oid", 4, "N", 1028),
    base(28, "xid", "xid", 4, "U", 1011),
    base(30, "oidvector", "oidvector", -1, "A", 1013),
    base(114, "json", "json", -1, "U", 199),
    base(194, "pg_node_tree", "pg_node_tree", -1, "Z", 0),
    base(700, "float4", "real", 4, "N", 1021),
    base(701, "float8", "double precision", 8, "N", 1022),
    base(869, "inet", "inet", -1, "I", 1041),
    base(1033, "aclitem", "aclitem", 12, "U", 1034),
    base(1042, "bpchar", "character", -1, "S", 1014),
    base(1043, "varchar", "character varying", -1, "S", 1015),
    base(1082, "date", "date", 4, "D", 1182),
    base(1083, "time", "time without time zone", 8, "D", 1183),
    base(
        1114,
        "timestamp",
        "timestamp without time zone",
        8,
        "D",
        1115,
    ),
    base(
        1184,
        "timestamptz",
        "timestamp with time zone",
        8,
        "D",
        1185,
    ),
    base(1186, "interval", "interval", 16, "T", 1187),
    base(1700, "numeric", "numeric", -1, "N", 1231),
    base(2205, "regclass", "regclass", 4, "N", 2210),
    base(2206, "regtype", "regtype", 4, "N", 2211),
    PgType {
        kind: "p",
        ..base(2277, "anyarray", "anyarray", -1, "P", 0)
    },
    PgType {
        kind: "p",
        ..base(TRIGGER, "trigger", "trigger", 4, "P", 0)
    },
    base(2950, "uuid", "uuid", 16, "U", 2951),
    base(3802, "jsonb", "jsonb", -1, "U", 3807),
];

/// The types of arrays of the base types.
pub fn array_types() -> impl Iterator<Item = PgType> {
    BASE_TYPES
        .iter()
        .filter(|each| each.array != 0)
        .map(|each| PgType {
            oid: each.array,
            name: array_name(each.name),
            shown: each.shown,
            length: -1,
            category: "A",
            array: 0,
            element: each.oid,
            kind: "b",
        })
}

fn array_name(name: &str) -> &'static str {
    // A few dozen, made once each time the catalog is read, which is rare.
    Box::leak(format!("_{name}").into_boxed_str())
}

/// The OID of a type by its name, as `'int'::regtype` finds it: the name in `pg_type`, the one
/// that `format_type` writes, or another that SQL has for it.
pub fn oid_by_name(name: &str) -> Option<i32> {
    let name = name.trim();
    let name = name.strip_prefix("pg_catalog.").unwrap_or(name);
    if let Some(element) = name.strip_suffix("[]") {
        return find(oid_by_name(element)?)
            .map(|found| found.array)
            .filter(|oid| *oid != 0);
    }
    let name = match name
        .strip_prefix('"')
        .and_then(|name| name.strip_suffix('"'))
    {
        // `"char"` is a type of its own.
        Some(quoted) => {
            return BASE_TYPES
                .iter()
                .find(|each| each.name == quoted)
                .map(|each| each.oid);
        }
        None => name.to_ascii_lowercase(),
    };
    let name = match name.as_str() {
        "int" => "int4",
        "boolean" => "bool",
        "char" | "character" => "bpchar",
        "timestamp" | "timestamp without time zone" => "timestamp",
        "time" => "time",
        "decimal" => "numeric",
        "float" => "float8",
        other => other,
    };
    let found = BASE_TYPES.iter().find(|each| {
        each.name == name || (each.oid != 18 && each.oid != 1042 && each.shown == name)
    });
    found.map(|each| each.oid)
}

pub fn find(oid: i32) -> Option<&'static PgType> {
    BASE_TYPES.iter().find(|each| each.oid == oid)
}

/// The OID of the type of a column, and its modifier as `atttypmod` has it.
pub fn of_column(column_type: Type, size: Size) -> (i32, i32) {
    let oid = match column_type {
        Type::Boolean => 16,
        Type::Integer => 20,
        Type::Int32 => 23,
        Type::Int16 => 21,
        Type::Real => 701,
        Type::Decimal => 1700,
        Type::Text if matches!(size, Size::Characters(_)) => 1043,
        Type::Text => 25,
        Type::Character => 1042,
        Type::Blob => 17,
        Type::Timestamp => 1114,
        Type::Date => 1082,
        Type::Uuid => 2950,
        Type::Json => 114,
        Type::Jsonb => 3802,
        Type::Instant => 1184,
    };
    let modifier = match size {
        // As PostgreSQL, which adds the size of the length of a text.
        Size::Characters(most) => most as i32 + 4,
        Size::Digits { precision, scale } => ((precision as i32) << 16 | scale as i32) + 4,
        // The digits after the second, without the 4 of the others.
        Size::Fraction(digits) => digits.into(),
        Size::Any => -1,
    };
    (oid, modifier)
}

/// As `format_type`: the name of a type in SQL, with its modifier.
pub fn format(oid: i32, modifier: Option<i32>) -> String {
    let element = array_types()
        .find(|each| each.oid == oid)
        .map(|each| each.element);
    if let Some(element) = element {
        return format!("{}[]", format(element, modifier));
    }
    let Some(found) = find(oid) else {
        return "???".to_owned();
    };
    if let (1114 | 1184, Some(digits @ 0..=6)) = (oid, modifier) {
        let zone = if oid == 1184 { "with" } else { "without" };
        return format!("timestamp({digits}) {zone} time zone");
    }
    let modifier = modifier.filter(|modifier| *modifier >= 4);
    match (oid, modifier) {
        (1042 | 1043, Some(modifier)) => format!("{}({})", found.shown, modifier - 4),
        (1700, Some(modifier)) => {
            let modifier = modifier - 4;
            format!("numeric({},{})", modifier >> 16, modifier & 0xffff)
        }
        // `CHAR` without a size has one character, as PostgreSQL writes it.
        (1042, None) => "bpchar".to_owned(),
        _ => found.shown.to_owned(),
    }
}

/// How the catalog stores each type of its columns here.
pub fn of_catalog(name: &str) -> Type {
    match name {
        "boolean" => Type::Boolean,
        "bigint" => Type::Integer,
        "integer" | "oid" | "xid" => Type::Int32,
        "smallint" => Type::Int16,
        "real" => Type::Real,
        "bytea" => Type::Blob,
        "timestamp with time zone" => Type::Instant,
        // Names, "char", texts of expressions, and arrays, which are texts as PostgreSQL
        // writes them, such as `{1,2}` or `1 2`. Clients read them like that too.
        _ => Type::Text,
    }
}
