use std::collections::BTreeSet;

use super::*;
use crate::test_util::{Random, for_long};

/// A column of a random kind, with values that are sometimes easy to encode and sometimes
/// not, and the rows at which a series begins.
fn random_column(random: &mut Random) -> (Column, Vec<usize>) {
    let rows = match random.below(4) {
        0 => random.below(3),
        1 => 127 + random.below(3),
        _ => random.below(700),
    };
    let nulls = match random.below(3) {
        0 => Vec::new(),
        1 => (0..rows).map(|_| random.below(10) == 0).collect(),
        _ => (0..rows).map(|_| random.below(10) != 0).collect(),
    };
    let present = match nulls.is_empty() {
        true => rows,
        false => nulls.iter().filter(|is_null| !**is_null).count(),
    };
    // How the values change from one to the next.
    let way = random.below(4);
    let mut number = random.next() as i64 >> random.below(64);
    let mut next_number = |random: &mut Random| {
        match way {
            0 => {}
            1 => number = number.wrapping_add(10_000_000),
            2 => number = number.wrapping_add(random.below(7) as i64 - 3),
            _ => number = random.next() as i64 >> random.below(64),
        }
        number
    };
    let values = match random.below(4) {
        0 => Values::Integers((0..present).map(|_| next_number(random)).collect()),
        1 => {
            let scale = [1.0, 10.0, 1000.0, 3.0][random.below(4)];
            let mut real = |random: &mut Random| match random.below(50) {
                0 => f64::from_bits(random.next()),
                1 => -0.0,
                _ => (next_number(random) % 100_000) as f64 / scale,
            };
            Values::Reals((0..present).map(|_| real(random)).collect())
        }
        2 => Values::Booleans(
            (0..present)
                .map(|_| way == 0 || random.below(9) == 0)
                .collect(),
        ),
        _ => {
            let words = 1 + random.below(40);
            let text = |random: &mut Random| match way {
                0 => b"same".to_vec(),
                1 => format!("word {}", random.below(words)).into_bytes(),
                _ => random.bytes(30),
            };
            Values::Bytes((0..present).map(|_| text(random)).collect())
        }
    };
    let mut starts: Vec<usize> = (0..rows).filter(|_| random.below(60) == 0).collect();
    if random.below(2) == 0 && rows > 0 {
        starts.insert(0, 0);
        starts.dedup();
    }
    (Column { values, nulls }, starts)
}

/// Returns the kind and the encoding of each column, to see what was tested.
fn columns_come_back(mut random: Random, count: usize) -> BTreeSet<(u8, u8)> {
    let mut seen = BTreeSet::new();
    for _ in 0..count {
        let (column, starts) = random_column(&mut random);
        let bytes = encode(&column, &starts);
        assert_eq!(decode(&bytes).unwrap(), column, "starts {starts:?}");
        assert_eq!(
            encode(&column, &starts),
            bytes,
            "the same column gave other bytes"
        );
        seen.insert((bytes[0], encoding_of(&bytes)));
    }
    seen
}

/// The byte after the rows that are NULL.
fn encoding_of(bytes: &[u8]) -> u8 {
    let mut reader = Reader(&bytes[1..]);
    let rows = reader.count(MAX_ROWS).unwrap();
    if reader.u8().unwrap() == 1 {
        reader.take(rows.div_ceil(8)).unwrap();
    }
    reader.u8().unwrap()
}

#[test]
fn random_columns_come_back() {
    let mut seen = BTreeSet::new();
    for seed in 0..8 {
        seen.extend(columns_come_back(Random(seed + 1), 400));
    }
    // A random test is worth what it reaches: every encoding of every kind.
    let all = [(INTEGERS, 4), (REALS, 4), (BOOLEANS, 2), (BYTES, 3)];
    let all = all
        .into_iter()
        .flat_map(|(kind, count)| (0..count).map(move |e| (kind, e)));
    assert_eq!(seen, all.collect());
}

#[test]
#[ignore = "runs for as long as VISALDB_SIM_MINUTES says"]
fn random_columns_come_back_with_new_seeds() {
    for_long(|seed| {
        columns_come_back(Random::from_seed(seed), 400);
    });
}

#[test]
fn every_kind_keeps_its_rows_that_are_null() {
    let nulls = vec![true, false, true, true, false, false, true];
    for values in [
        Values::Integers(vec![1, 2, 3]),
        Values::Reals(vec![1.5, f64::NAN, -0.0]),
        Values::Booleans(vec![true, false, true]),
        Values::Bytes(vec![b"a".to_vec(), Vec::new(), b"ccc".to_vec()]),
    ] {
        let column = Column {
            values,
            nulls: nulls.clone(),
        };
        assert_eq!(column.rows(), 7);
        // Rows 0 and 2 are NULL, so both starts are at the first value.
        let bytes = encode(&column, &[0, 2, 5]);
        assert_eq!(decode(&bytes).unwrap(), column);
    }
    let all_null = Column {
        values: Values::Integers(Vec::new()),
        nulls: vec![true; 9],
    };
    assert_eq!(decode(&encode(&all_null, &[0, 4])).unwrap(), all_null);
    let empty = Column {
        values: Values::Reals(Vec::new()),
        nulls: Vec::new(),
    };
    assert_eq!(decode(&encode(&empty, &[])).unwrap(), empty);
}

#[test]
fn a_changed_bit_is_found() {
    let mut random = Random(3);
    for _ in 0..40 {
        let (column, starts) = random_column(&mut random);
        let bytes = encode(&column, &starts);
        for position in 0..bytes.len() {
            let mut damaged = bytes.clone();
            damaged[position] ^= 1 << random.below(8);
            assert!(
                decode(&damaged).is_err(),
                "byte {position} of {}",
                bytes.len()
            );
        }
        for length in 0..bytes.len() {
            assert!(decode(&bytes[..length]).is_err(), "cut to {length} bytes");
        }
    }
}

/// The checksum finds damage that happens by itself. But the decoder must also be safe
/// when the bytes are wrong and the checksum fits them: it may return an error or another
/// column, and must not panic or ask for much memory.
fn damage_with_a_right_checksum(mut random: Random, count: usize) {
    for _ in 0..count {
        let (column, starts) = random_column(&mut random);
        let mut bytes = encode(&column, &starts);
        let content = bytes.len() - 4;
        for _ in 0..1 + random.below(3) {
            match random.below(4) {
                0 => bytes[random.below(content)] = random.next() as u8,
                1 => bytes[random.below(content)] ^= 1 << random.below(8),
                2 => bytes[random.below(content)] = [0, 1, 0x7F, 0x80, 0xFF][random.below(5)],
                _ => {
                    let at = random.below(content);
                    bytes.insert(at, random.next() as u8);
                }
            }
        }
        let content = bytes.len() - 4;
        bytes.truncate(content - random.below(2).min(content - 1));
        let checksum = crc32fast::hash(&bytes).to_le_bytes();
        bytes.extend_from_slice(&checksum);
        if let Ok(column) = decode(&bytes) {
            // What it returns is a column that can be encoded.
            assert_eq!(decode(&encode(&column, &[])).unwrap(), column);
        }
    }
}

#[test]
fn damage_with_a_right_checksum_is_safe() {
    for seed in 0..8 {
        damage_with_a_right_checksum(Random(seed + 100), 2000);
    }
}

#[test]
#[ignore = "runs for as long as VISALDB_SIM_MINUTES says"]
fn damage_with_a_right_checksum_is_safe_with_new_seeds() {
    for_long(|seed| damage_with_a_right_checksum(Random::from_seed(seed), 2000));
}

#[test]
fn a_few_bytes_cannot_ask_for_much_memory() {
    let with_checksum = |mut bytes: Vec<u8>| {
        let checksum = crc32fast::hash(&bytes).to_le_bytes();
        bytes.extend_from_slice(&checksum);
        bytes
    };
    // More rows than the limit, all with the same number.
    let mut bytes = vec![INTEGERS];
    write_varint(&mut bytes, u64::MAX);
    bytes.extend_from_slice(&[0, 1, 0]);
    assert!(decode(&with_checksum(bytes)).is_err());
    // A million times the same long text.
    let mut bytes = vec![BYTES];
    write_varint(&mut bytes, MAX_ROWS as u64);
    bytes.extend_from_slice(&[0, CONSTANT]);
    write_varint(&mut bytes, 1000);
    bytes.extend_from_slice(&[b'x'; 1000]);
    assert!(decode(&with_checksum(bytes)).is_err());
}

#[test]
fn texts_use_a_dictionary_when_it_helps() {
    let text = |values: Vec<String>| Column {
        values: Values::Bytes(values.into_iter().map(String::into_bytes).collect()),
        nulls: Vec::new(),
    };
    let encoding = |bytes: &[u8]| bytes[4];
    let countries = text(
        (0..8000)
            .map(|i| ["DE", "FR", "KH", "US"][i * 7 % 4].into())
            .collect(),
    );
    let bytes = encode(&countries, &[0]);
    assert_eq!(encoding(&bytes), DICTIONARY);
    assert!(bytes.len() < 8000 / 4 + 200, "{} bytes", bytes.len());
    let same = text(vec!["sensor".into(); 8000]);
    let bytes = encode(&same, &[0]);
    assert_eq!(encoding(&bytes), CONSTANT);
    assert!(bytes.len() < 20);
    let unique = text((0..8000).map(|i| format!("/session/{i}")).collect());
    assert_eq!(encoding(&encode(&unique, &[0])), PLAIN);
    for column in [countries, same, unique] {
        assert_eq!(decode(&encode(&column, &[0])).unwrap(), column);
    }
}

/// The readings of `bench/src/bin/series.rs`: 8,000 rows of 62 devices, sorted by device
/// and time.
#[test]
fn readings_take_few_bytes() {
    let mut random = Random(11);
    let (devices, each) = (62, 129);
    let (mut device_ids, mut times, mut temps, mut humidities, mut open) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut starts = Vec::new();
    for device in 0..devices {
        starts.push(device_ids.len());
        let (mut temp, mut humidity, mut is_open) = (200i64, 40i64, false);
        for moment in 0..each {
            temp += [0, 0, 0, 0, 0, 0, 0, 0, 1, -1][random.below(10)];
            humidity += if random.below(30) == 0 { 1 } else { 0 };
            is_open ^= random.below(500) == 0;
            device_ids.push(1000 + device as i64);
            times.push(1_767_225_600_000_000 + moment as i64 * 10_000_000);
            temps.push(temp as f64 / 10.0);
            humidities.push(humidity as f64);
            open.push(is_open);
        }
    }
    let rows = device_ids.len();
    let size = |values: Values| {
        let column = Column {
            values,
            nulls: Vec::new(),
        };
        let bytes = encode(&column, &starts);
        assert_eq!(decode(&bytes).unwrap(), column);
        bytes.len()
    };
    let sizes = [
        size(Values::Integers(device_ids)),
        size(Values::Integers(times)),
        size(Values::Reals(temps)),
        size(Values::Reals(humidities)),
        size(Values::Booleans(open)),
    ];
    let limits = [rows / 20, rows / 12, rows / 3, rows / 4, rows / 8 + 16];
    for (size, limit) in sizes.iter().zip(limits) {
        assert!(*size <= limit, "{sizes:?} bytes for {rows} rows");
    }
    assert!(
        sizes.iter().sum::<usize>() < rows,
        "{sizes:?} bytes for {rows} rows"
    );
}
