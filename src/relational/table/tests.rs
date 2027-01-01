use super::*;
use crate::{
    btree::WriteTxn,
    relational::{
        Events, Function, Sequence, Timing, View, add_check, add_column, add_primary_key, catalog,
        change_column, create_index, create_table, create_view, drop_column, encode_row,
        find_table, find_view, rename_column, rename_table, set_default, set_not_null,
    },
    store::{MAIN_BRANCH, MemoryStore},
    test_util::run,
};

/// Definitions as they were stored once. A new version must still read them, so these never
/// change. If definitions get a new field, add one here that has it.
const TABLE: &str = "\
    100303031d038005031e03820203b601032c034200640146756c6c02103636363842463a403e36342c2e462c\
    3a080319030303020303006964010202050106031f0303030300496e743332010b050206031f030303030069\
    6e743136010c05030603230303030100626f6f6c65616e01010306031d0303030b007265616c010303000000\
    000000f83f08032303030304030400646563696d616c0106032efb04020a04032b030300616e795f64656369\
    6d616c010608031d0303031903040074657874010403c3a9042c010603270303030300636861726163746572\
    0107040206031d0303031800626c6f6201050300ff06031d030303030075756964010d060204031d0303006a\
    736f6e010e04031f0303006a736f6e62010f0803270303030303030074696d657374616d7001080400060104\
    031d0303006461746501090603230303030300696e7374616e74010a04030302030300070403880148500e03\
    030323031e0302031a032e032300650142795f54657874020203031003030501030106012b6c6f7765722874\
    6578742908626f6f6c65616e0803030327031a03020066016175746f6d6174696302010301040a0303032903\
    1a03020302006701636f6e73747261696e74020103010307050270540c0327031e0321031e0303030300746f\
    5f706172656e7401020303010202506172656e7403020303030004010502080327031a031d031a00746f5f69\
    7473656c66010103010246756c6c0301030006021f1d4368696c6446756c6c07013e040325032100706f7369\
    74697665016964203e2030";
/// A time series, with a column for the series.
const SERIES_TABLE: &str = "\
    0a03040325039c01031a033400c8000172656164696e677302042c3a363204031d03030074656d7001030803\
    1d0303030203030074696d65010a020601060321030303020064657669636501020208031503030302030300\
    010202050203010303090603040303031a00c900010102010302";
/// A queue, with one column of the user.
const QUEUE_TABLE: &str = "\
    0a0304031d03b001031e032c002c01016a6f627302042e46422c060319030303020069640102020803290303\
    030203030076697369626c655f6174010a02060108032503030302030300617474656d707473010b02030004\
    031d030300626f647901040302030301000b040306030300008793030105";
const VIEW: &str =
    "06031f033f0320004e616d65730153454c45435420746578742046524f4d2066756c6c02011d6e616d65";
const SEQUENCE: &str = "08032b031d031903030046756c6c5f69645f7365710146756c6c0269640305";
/// Two columns and three triggers.
const TRIGGERS: &str = "\
    0a03050317034a031a03c80100701101017402022632040317030300610104080315030303020303000102020502\
    03010301080382013232120317031b030303020303031a0331031c03020042014c6f67020103040205010300064e\
    45572e61203c3e204f4c442e61070217157808060317031b03030061014c6f670401060317031b03030063014c6f\
    670407";
const FUNCTION: &str = "\
    04031b033f004c6f6701424547494e2052455455524e204e45573b20454e44";
const SMALL_TABLE: &str = "\
    0803050317034a031a0070110101740202263204031703030061010408031503030302030300010202050203\
    010301";
/// A column that was added when the table had rows, so it says what those rows have for it.
const ADDED_COLUMN: &str = "\
    0803050317039e01031a0070110101740204264236320403170303006101040803170303030303090062010a\
    06010700604e7f456306080317030303030303006301020307070508031503030302030300010202050203010303";

fn column(name: &str, column_type: Type) -> Column {
    Column {
        name: name.to_owned(),
        column_type,
        size: Size::Any,
        not_null: false,
        default: DefaultValue::default(),
        missing: Value::Null,
        numbering: Numbering::None,
        unknown: UnknownFields::default(),
    }
}

/// A table with everything that a definition can have. It makes no sense as a whole.
fn full_table() -> Table {
    let constant = |value| DefaultValue::Constant(value);
    let digits = |precision, scale| Size::Digits { precision, scale };
    let columns = vec![
        Column {
            not_null: true,
            numbering: Numbering::IfMissing,
            ..column("id", Type::Integer)
        },
        Column {
            numbering: Numbering::Always,
            ..column("Int32", Type::Int32)
        },
        Column {
            numbering: Numbering::Serial,
            ..column("int16", Type::Int16)
        },
        Column {
            default: constant(Value::Boolean(false)),
            ..column("boolean", Type::Boolean)
        },
        Column {
            default: constant(Value::Real(1.5)),
            ..column("real", Type::Real)
        },
        Column {
            size: digits(10, 2),
            default: constant(Value::Decimal(Decimal::new(-1234, 2))),
            ..column("decimal", Type::Decimal)
        },
        column("any_decimal", Type::Decimal),
        Column {
            size: Size::Characters(300),
            default: constant(Value::Text("é".into())),
            ..column("text", Type::Text)
        },
        Column {
            size: Size::Characters(2),
            ..column("character", Type::Character)
        },
        Column {
            default: constant(Value::Blob(vec![0, 255])),
            ..column("blob", Type::Blob)
        },
        Column {
            default: DefaultValue::RandomUuid,
            ..column("uuid", Type::Uuid)
        },
        column("json", Type::Json),
        column("jsonb", Type::Jsonb),
        Column {
            size: Size::Fraction(0),
            default: DefaultValue::Now,
            ..column("timestamp", Type::Timestamp)
        },
        column("date", Type::Date),
        Column {
            size: Size::Fraction(3),
            ..column("instant", Type::Instant)
        },
    ];
    let mut table = Table {
        id: 100,
        name: "Full".into(),
        columns,
        primary_key: vec![0, 7],
        indexes: Vec::new(),
        searches: Vec::new(),
        computed: Vec::new(),
        foreign_keys: vec![
            ForeignKey {
                name: "to_parent".into(),
                columns: vec![1, 2],
                parent: "Parent".into(),
                parent_columns: vec![3, 0],
                on_delete: OnDelete::Cascade,
                on_update: OnDelete::SetNull,
                unknown: UnknownFields::default(),
            },
            ForeignKey {
                name: "to_itself".into(),
                columns: vec![1],
                parent: "Full".into(),
                parent_columns: vec![0],
                on_delete: OnDelete::NoAction,
                on_update: OnDelete::NoAction,
                unknown: UnknownFields::default(),
            },
        ],
        referenced_by: vec!["Child".into(), "Full".into()],
        checks: vec![Check {
            name: "positive".into(),
            condition: "id > 0".into(),
            unknown: UnknownFields::default(),
        }],
        triggers: Vec::new(),
        series: None,
        queue: None,
        unknown: UnknownFields::default(),
    };
    let lower = table.add_computed("lower(text)".into()).unwrap();
    let index = Index {
        id: 101,
        name: "By_Text".into(),
        columns: vec![lower, 3],
        orders: vec![Order::Ascending, Order::Descending],
        unique: true,
        is_automatic: false,
        is_constraint: false,
        condition: Some(Condition::new("boolean".into(), &table).unwrap()),
        unknown: UnknownFields::default(),
    };
    let simple = |id, name: &str, is_automatic: bool| Index {
        id,
        name: name.into(),
        columns: vec![1],
        orders: vec![Order::Ascending],
        unique: !is_automatic,
        is_automatic,
        is_constraint: !is_automatic,
        condition: None,
        unknown: UnknownFields::default(),
    };
    table.indexes = vec![
        index,
        simple(102, "automatic", true),
        simple(103, "constraint", false),
    ];
    table
}

fn small_table() -> Table {
    Table {
        id: 70_000,
        name: "t".into(),
        columns: vec![column("a", Type::Text), Column::hidden_key()],
        primary_key: vec![1],
        indexes: Vec::new(),
        searches: Vec::new(),
        computed: Vec::new(),
        foreign_keys: Vec::new(),
        referenced_by: Vec::new(),
        checks: Vec::new(),
        triggers: Vec::new(),
        series: None,
        queue: None,
        unknown: UnknownFields::default(),
    }
}

/// The small table after `ADD COLUMN b TIMESTAMPTZ DEFAULT now()` and `ADD COLUMN c INT
/// DEFAULT 5`, when it had rows, and then another default for `c`.
fn added_column_table() -> Table {
    let mut table = small_table();
    let mut time = column("b", Type::Instant);
    time.default = DefaultValue::Now;
    time.missing = Value::Instant(Timestamp::stored(1_798_000_000_000_000));
    let mut number = column("c", Type::Integer);
    number.default = Value::Integer(7).into();
    number.missing = Value::Integer(5);
    table.columns.splice(1..1, [time, number]);
    table.primary_key = vec![3];
    table
}

fn series(table: &mut Table) -> &mut Series {
    table.series.as_mut().unwrap()
}

/// A queue of jobs, which holds a message for a minute and lets it be taken 5 times.
fn queue_table() -> Table {
    let own = |name, column_type, default| Column {
        not_null: true,
        default,
        ..column(name, column_type)
    };
    Table {
        id: 300,
        name: "jobs".into(),
        columns: vec![
            own("id", Type::Integer, DefaultValue::default()),
            own("visible_at", Type::Instant, DefaultValue::Now),
            own("attempts", Type::Int32, Value::Integer(0).into()),
            column("body", Type::Text),
        ],
        primary_key: vec![1, 0],
        queue: Some(Queue {
            lease: 60_000_000,
            retry: Some(5),
            unknown: UnknownFields::default(),
        }),
        ..small_table()
    }
}

/// A time series of the readings of devices.
fn series_table() -> Table {
    let not_null = |name, column_type| Column {
        not_null: true,
        ..column(name, column_type)
    };
    let time = Column {
        default: DefaultValue::Now,
        ..not_null("time", Type::Instant)
    };
    Table {
        id: 200,
        name: "readings".into(),
        columns: vec![
            column("temp", Type::Real),
            time,
            not_null("device", Type::Integer),
            Column::hidden_key(),
        ],
        primary_key: vec![3],
        series: Some(Series {
            blocks: 201,
            columns: vec![2],
            time: 1,
            keep: None,
            floor: None,
            unknown: UnknownFields::default(),
        }),
        ..small_table()
    }
}

fn trigger_table() -> Table {
    let events = |insert, update, delete| Events {
        insert,
        update,
        delete,
    };
    let simple = Trigger {
        name: "a".into(),
        function: "Log".into(),
        timing: Timing::After,
        for_each_row: false,
        events: events(true, false, false),
        update_columns: Vec::new(),
        condition: None,
        arguments: Vec::new(),
        is_disabled: false,
        unknown: UnknownFields::default(),
    };
    let full = Trigger {
        name: "B".into(),
        timing: Timing::Before,
        for_each_row: true,
        events: events(false, true, false),
        update_columns: vec![0],
        condition: Some("NEW.a <> OLD.a".into()),
        arguments: vec!["x".into(), String::new()],
        is_disabled: true,
        ..simple.clone()
    };
    let delete = Trigger {
        name: "c".into(),
        events: events(true, true, true),
        ..simple.clone()
    };
    Table {
        triggers: vec![full, simple, delete],
        ..small_table()
    }
}

fn function() -> Function {
    Function {
        name: "Log".into(),
        body: "BEGIN RETURN NEW; END".into(),
        unknown: UnknownFields::default(),
    }
}

fn view() -> View {
    View {
        name: "Names".into(),
        query: "SELECT text FROM full".into(),
        columns: vec!["name".into()],
        unknown: UnknownFields::default(),
    }
}

fn sequence() -> Sequence {
    Sequence {
        name: "Full_id_seq".into(),
        owner: Some(("Full".into(), "id".into())),
        start: 5,
        unknown: UnknownFields::default(),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn from_hex(text: &str) -> Vec<u8> {
    let digits = (0..text.len()).step_by(2).map(|at| &text[at..at + 2]);
    let bytes = digits.map(|digits| u8::from_str_radix(digits, 16).unwrap());
    bytes.collect()
}

#[test]
fn saved_definitions_can_be_read() {
    let read = |text| Table::decode(&from_hex(text)).unwrap();
    assert_eq!(read(TABLE), full_table());
    assert_eq!(read(SMALL_TABLE), small_table());
    assert_eq!(read(ADDED_COLUMN), added_column_table());
    assert_eq!(read(TRIGGERS), trigger_table());
    assert_eq!(read(SERIES_TABLE), series_table());
    assert_eq!(read(QUEUE_TABLE), queue_table());
    assert_eq!(Function::decode(&from_hex(FUNCTION)).unwrap(), function());
    assert_eq!(View::decode(&from_hex(VIEW)).unwrap(), view());
    assert_eq!(Sequence::decode(&from_hex(SEQUENCE)).unwrap(), sequence());
}

/// If this fails, definitions are stored in another way than before. Older versions must
/// then still read them correctly, or refuse them.
#[test]
fn definitions_are_stored_as_before() {
    assert_eq!(hex(&full_table().encode()), TABLE);
    assert_eq!(hex(&small_table().encode()), SMALL_TABLE);
    assert_eq!(hex(&added_column_table().encode()), ADDED_COLUMN);
    assert_eq!(hex(&trigger_table().encode()), TRIGGERS);
    assert_eq!(hex(&series_table().encode()), SERIES_TABLE);
    assert_eq!(hex(&queue_table().encode()), QUEUE_TABLE);
    assert_eq!(hex(&function().encode()), FUNCTION);
    assert_eq!(hex(&view().encode()), VIEW);
    assert_eq!(hex(&sequence().encode()), SEQUENCE);
}

/// Where a table can have unknown fields.
fn places(table: &mut Table) -> [&mut UnknownFields; 5] {
    [
        &mut table.unknown,
        &mut table.columns[1].unknown,
        &mut table.indexes[0].unknown,
        &mut table.foreign_keys[0].unknown,
        &mut table.checks[0].unknown,
    ]
}

#[test]
fn features_of_newer_versions_are_refused_or_kept() {
    let is_refused =
        |error: Error, name: &str| matches!(error, Error::NewerDefinition(found) if found == name);
    for place in 0..5 {
        let mut table = full_table();
        *places(&mut table)[place] = UnknownFields::one(999);
        assert!(is_refused(
            Table::decode(&table.encode()).unwrap_err(),
            "Full"
        ));
        *places(&mut table)[place] = UnknownFields::one(1000);
        assert_eq!(Table::decode(&table.encode()).unwrap(), table);
    }

    let mut table = trigger_table();
    table.triggers[0].unknown = UnknownFields::one(999);
    assert!(is_refused(Table::decode(&table.encode()).unwrap_err(), "t"));
    table.triggers[0].unknown = UnknownFields::one(1000);
    assert_eq!(Table::decode(&table.encode()).unwrap(), table);

    let mut table = series_table();
    series(&mut table).unknown = UnknownFields::one(999);
    let error = Table::decode(&table.encode()).unwrap_err();
    assert!(is_refused(error, "readings"));
    series(&mut table).unknown = UnknownFields::one(1000);
    assert_eq!(Table::decode(&table.encode()).unwrap(), table);

    let mut function = function();
    function.unknown = UnknownFields::one(999);
    let error = Function::decode(&function.encode()).unwrap_err();
    assert!(is_refused(error, "Log"));
    function.unknown = UnknownFields::one(1000);
    assert_eq!(Function::decode(&function.encode()).unwrap(), function);

    let (mut view, mut sequence) = (view(), sequence());
    view.unknown = UnknownFields::one(999);
    assert!(is_refused(
        View::decode(&view.encode()).unwrap_err(),
        "Names"
    ));
    view.unknown = UnknownFields::one(1000);
    assert_eq!(View::decode(&view.encode()).unwrap(), view);
    sequence.unknown = UnknownFields::one(999);
    let error = Sequence::decode(&sequence.encode()).unwrap_err();
    assert!(is_refused(error, "Full_id_seq"));
    sequence.unknown = UnknownFields::one(1000);
    assert_eq!(Sequence::decode(&sequence.encode()).unwrap(), sequence);
}

/// A version that does not know time series must not use such a table as a normal one: it
/// would change and delete rows, and leave the blocks behind when the table is dropped.
#[test]
fn a_time_series_is_a_field_that_older_versions_refuse() {
    let table = series_table();
    let mut fields = Fields::open(&table.encode()).unwrap();
    assert!(fields.take(9).is_some());
    let normal = Table {
        series: None,
        ..table
    };
    let mut others = Fields::open(&normal.encode()).unwrap();
    assert!(others.take(9).is_none());
    for number in 0..9 {
        assert_eq!(fields.take(number), others.take(number), "{number}");
    }
    assert!(fields.finish("").unwrap() == UnknownFields::default());
}

/// A version that does not know queues must not use such a table as a normal one: it would
/// give it indexes and triggers, and change the columns that find its messages.
#[test]
fn a_queue_is_a_field_that_older_versions_refuse() {
    let table = queue_table();
    let mut fields = Fields::open(&table.encode()).unwrap();
    assert!(fields.take(11).is_some());
    let normal = Table {
        queue: None,
        ..table
    };
    let mut others = Fields::open(&normal.encode()).unwrap();
    assert!(others.take(11).is_none());
    for number in 0..11 {
        assert_eq!(fields.take(number), others.take(number), "{number}");
    }
    assert!(fields.finish("").unwrap() == UnknownFields::default());
}

#[test]
fn a_queue_that_makes_no_sense_is_refused() {
    let is_damaged = |table: &Table| {
        let error = Table::decode(&table.encode()).unwrap_err();
        assert!(matches!(error, Error::CorruptRow(_)), "{error}");
    };
    // Its messages are found by the time and the number, in this order.
    for key in [vec![0], vec![1], vec![0, 1], vec![1, 0, 3]] {
        let mut table = queue_table();
        table.primary_key = key;
        is_damaged(&table);
    }
    // Its own columns are where they are, with their names and types.
    for position in 0..3 {
        let mut table = queue_table();
        table.columns[position].name.push('x');
        is_damaged(&table);
        let mut table = queue_table();
        table.columns[position].column_type = Type::Text;
        is_damaged(&table);
    }
    let mut table = queue_table();
    table.columns.swap(0, 2);
    is_damaged(&table);
    let mut table = queue_table();
    table.columns.truncate(2);
    table.primary_key = vec![1, 0];
    is_damaged(&table);
    for (lease, retry) in [
        (0, None),
        (999_999, None),
        (i64::MAX, None),
        (1_000_000, Some(0)),
    ] {
        let mut table = queue_table();
        table.queue = Some(Queue {
            lease,
            retry,
            unknown: UnknownFields::default(),
        });
        is_damaged(&table);
    }
    // A normal table can have columns with these names.
    let mut table = queue_table();
    table.queue = None;
    table.columns[0].name.push('x');
    Table::decode(&table.encode()).unwrap();
}

#[test]
fn a_time_series_that_makes_no_sense_is_refused() {
    let is_damaged = |table: &Table| {
        let error = Table::decode(&table.encode()).unwrap_err();
        assert!(matches!(error, Error::CorruptRow(_)), "{error}");
    };
    for time in [2, 4, 100] {
        let mut table = series_table();
        series(&mut table).time = time;
        is_damaged(&table);
    }
    let mut table = series_table();
    series(&mut table).columns = vec![4];
    is_damaged(&table);
    // Its rows are found by their number only.
    let mut table = series_table();
    table.primary_key = vec![2];
    is_damaged(&table);
    let mut table = series_table();
    table.primary_key = vec![3, 2];
    is_damaged(&table);
}

#[test]
fn definitions_without_numbers_are_refused() {
    // As a table was stored before.
    let list = Value::Blob(encode_row(&[]));
    let mut old = vec![Value::Integer(100), Value::Text("old".into())];
    old.extend(std::iter::repeat_n(list, 5));
    assert!(Table::decode(&encode_row(&old)).is_err());
    old.push(old[2].clone());
    assert!(Table::decode(&encode_row(&old)).is_err());
}

#[test]
fn changes_of_a_table_keep_what_newer_versions_stored() {
    let store = MemoryStore::new();
    let mut txn = run(WriteTxn::begin(&store, MAIN_BRANCH)).unwrap();
    let txn = &mut txn;
    let columns = ["id", "a", "b"].map(|name| column(name, Type::Integer));
    run(create_table(txn, "t", columns.to_vec(), &[])).unwrap();
    let order = Order::Ascending;
    run(create_index(txn, "by_a", "t", &[("a", order)], false)).unwrap();
    let check = Check {
        name: "positive".into(),
        condition: "a > 0".into(),
        unknown: UnknownFields::default(),
    };
    let mut table = run(add_check(txn, "t", check)).unwrap();
    let new = UnknownFields::one(1000);
    table.unknown = new.clone();
    table.columns[1].unknown = new.clone();
    table.indexes[0].unknown = new.clone();
    table.checks[0].unknown = new.clone();
    run(catalog::store(txn, &table)).unwrap();

    run(add_column(txn, "t", column("c", Type::Text))).unwrap();
    run(drop_column(txn, "t", "b", false)).unwrap();
    run(rename_column(txn, "t", "a", "d")).unwrap();
    run(set_not_null(txn, "t", "d", true)).unwrap();
    run(set_default(txn, "t", "d", Some(Value::Integer(1).into()))).unwrap();
    let changed = column("", Type::Real);
    run(change_column(txn, "t", "d", changed, |row| {
        Ok(row[1].clone())
    }))
    .unwrap();
    run(add_primary_key(txn, "t", &["id"])).unwrap();
    run(rename_table(txn, "t", "u")).unwrap();
    let table = run(find_table(txn, "u")).unwrap();
    assert_eq!(table.columns[1].name, "d");
    assert_eq!(table.columns[1].column_type, Type::Real);
    let places = [
        &table.unknown,
        &table.columns[1].unknown,
        &table.indexes[0].unknown,
        &table.checks[0].unknown,
    ];
    assert_eq!(places, [&new; 4]);

    let mut view = view();
    view.unknown = new.clone();
    run(create_view(txn, &view, false)).unwrap();
    view.unknown = UnknownFields::default();
    run(create_view(txn, &view, true)).unwrap();
    assert_eq!(run(find_view(txn, "names")).unwrap().unwrap().unknown, new);
}

/// How long a time series keeps its rows is in its definition, and a table without it is
/// stored as before.
#[test]
fn how_long_rows_are_kept_is_stored() {
    use crate::relational::series::Keep;
    let floor = Timestamp::parse("2026-03-01 12:00:00");
    for (count, unit) in [
        (1, "hour"),
        (30, "days"),
        (2, "weeks"),
        (18, "months"),
        (1000, "years"),
    ] {
        for floor in [None, floor] {
            let mut table = series_table();
            series(&mut table).keep = Keep::new(count, unit);
            assert!(series(&mut table).keep.is_some());
            series(&mut table).floor = floor;
            assert_eq!(Table::decode(&table.encode()).unwrap(), table);
            assert_ne!(hex(&table.encode()), SERIES_TABLE);
        }
    }
    let mut table = series_table();
    series(&mut table).floor = floor;
    assert_eq!(Table::decode(&table.encode()).unwrap(), table);
}
