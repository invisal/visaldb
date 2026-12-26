//! Measures the encoder of time series alone, on the readings of `series.rs`: how many
//! bytes a row takes in blocks, and how fast rows are encoded and decoded. Nothing is
//! stored. Run it with `cargo run --release --bin blocks`, optionally followed by the
//! number of rows. See `docs/timeseries`.
//!
//! The rows are taken 128,000 at a time, as a seal would take them, sorted by device and
//! time, and cut into blocks of 8,000.

use std::time::{Duration, Instant};

use visaldb::series::{Column, Values, decode, encode};

const DEVICES: i64 = 1_000;
const STEP: i64 = 10;
const SEAL: usize = 128_000;
const BLOCK: usize = 8_000;
const START: i64 = 1_767_225_600;
const NAMES: [&str; 5] = ["device_id", "time", "temp", "humidity", "is_open"];

/// `(device, time in microseconds, temp, humidity, is_open)`
type Row = (i64, i64, f64, f64, bool);

fn main() {
    let rows = std::env::args().nth(1);
    let rows: usize = rows.map_or(10_000_000, |n| n.parse().expect("number of rows"));
    let mut devices: Vec<Device> = (0..DEVICES).map(Device::new).collect();
    let mut sizes = [0usize; 5];
    let (mut encoding, mut decoding) = (Duration::ZERO, Duration::ZERO);
    let (mut done, mut moment, mut blocks) = (0, 0, 0);
    while done < rows {
        // In the order of arrival: all devices of one moment, then the next moment.
        let mut seal: Vec<Row> = Vec::with_capacity(SEAL);
        while seal.len() < SEAL.min(rows - done) {
            let time = (START + moment * STEP) * 1_000_000;
            for device in &mut devices {
                device.step();
                let temp = device.temp as f64 / 10.0;
                seal.push((
                    device.id,
                    time,
                    temp,
                    device.humidity as f64,
                    device.is_open,
                ));
            }
            moment += 1;
        }
        done += seal.len();
        seal.sort_by_key(|row| (row.0, row.1));
        for block in seal.chunks(BLOCK) {
            blocks += 1;
            let starts: Vec<usize> = (0..block.len())
                .filter(|row| *row == 0 || block[*row].0 != block[*row - 1].0)
                .collect();
            let column = |values| Column {
                values,
                nulls: Vec::new(),
            };
            let columns = [
                column(Values::Integers(block.iter().map(|row| row.0).collect())),
                column(Values::Integers(block.iter().map(|row| row.1).collect())),
                column(Values::Reals(block.iter().map(|row| row.2).collect())),
                column(Values::Reals(block.iter().map(|row| row.3).collect())),
                column(Values::Booleans(block.iter().map(|row| row.4).collect())),
            ];
            let started = Instant::now();
            let encoded = columns.each_ref().map(|column| encode(column, &starts));
            encoding += started.elapsed();
            let started = Instant::now();
            let decoded = encoded.each_ref().map(|bytes| decode(bytes).unwrap());
            decoding += started.elapsed();
            assert!(decoded == columns);
            for (size, bytes) in sizes.iter_mut().zip(&encoded) {
                *size += bytes.len();
            }
        }
    }
    println!("{done} rows of {DEVICES} devices in {blocks} blocks\n");
    for (name, size) in NAMES.iter().zip(sizes) {
        println!(
            "{name:<12}{:>8.3} bytes for each row",
            size as f64 / done as f64
        );
    }
    let all: usize = sizes.iter().sum();
    println!(
        "{:<12}{:>8.3} bytes for each row",
        "all",
        all as f64 / done as f64
    );
    let rate = |time: Duration| done as f64 / time.as_secs_f64() / 1e6;
    println!(
        "\nencoding    {:>8.1} million rows per second",
        rate(encoding)
    );
    println!(
        "decoding    {:>8.1} million rows per second",
        rate(decoding)
    );
}

/// As in `series.rs`.
struct Device {
    id: i64,
    random: u64,
    /// In tenths of a degree.
    temp: i64,
    humidity: i64,
    is_open: bool,
}

impl Device {
    fn new(id: i64) -> Self {
        let mut device = Self {
            id,
            random: 0x9E37_79B9_7F4A_7C15 ^ (id as u64 + 1).wrapping_mul(0xBF58_476D_1CE4_E5B9),
            temp: 0,
            humidity: 0,
            is_open: false,
        };
        device.temp = 150 + (device.next() % 100) as i64;
        device.humidity = 30 + (device.next() % 40) as i64;
        device
    }

    fn next(&mut self) -> u64 {
        self.random ^= self.random << 13;
        self.random ^= self.random >> 7;
        self.random ^= self.random << 17;
        self.random
    }

    fn step(&mut self) {
        let random = self.next();
        match random % 10 {
            0 => self.temp += 1,
            1 => self.temp -= 1,
            _ => {}
        }
        match (random >> 8) % 30 {
            0 => self.humidity = (self.humidity + 1).min(100),
            1 => self.humidity = (self.humidity - 1).max(0),
            _ => {}
        }
        if (random >> 16).is_multiple_of(500) {
            self.is_open = !self.is_open;
        }
    }
}
