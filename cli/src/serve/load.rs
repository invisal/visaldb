//! How busy the computer is, and how much of that is this server, for the charts of the admin
//! pages. Only on Linux, which has it in files under `/proc`; elsewhere there is nothing.
//!
//! In a container, the CPU is still that of the whole computer, with its other containers.

use std::{
    collections::VecDeque,
    fs,
    time::{Duration, SystemTime},
};

use serde_json::{Value, json};

/// How often it is measured. The history keeps each minute.
pub const EVERY: Duration = Duration::from_secs(5);

/// A day.
const MOST_MINUTES: usize = 24 * 60;

/// What Linux counted since the computer started. All in the same unit of time, so that they can
/// be compared without knowing it.
#[derive(Clone, Copy)]
struct CpuTime {
    /// Of this server.
    own: u64,
    /// Of everything, this server too.
    busy: u64,
    /// With the time in which there was nothing to do.
    all: u64,
}

/// In percent of all cores together.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Cpu {
    own: f64,
    other: f64,
}

/// In bytes.
#[derive(Clone, Copy, Default)]
struct Memory {
    /// What this server allocated, without the file of the program, which Linux can drop.
    own: u64,
    computer_used: u64,
    computer_total: u64,
}

impl Memory {
    /// What all other programs use, and the system.
    fn other(&self) -> u64 {
        self.computer_used.saturating_sub(self.own)
    }
}

/// What only goes up. A minute has how much it went up in it, so nothing between two
/// measurements is missed.
#[derive(Clone, Copy, Default)]
pub struct Counts {
    /// Of the memory cache.
    pub hits: u64,
    pub misses: u64,
    pub queries: u64,
    pub rows_read: u64,
    pub rows_written: u64,
    /// Of the disk cache, so what had to come from S3.
    pub disk_misses: u64,
}

impl Counts {
    fn combine(self, other: Self, with: impl Fn(u64, u64) -> u64) -> Self {
        Self {
            hits: with(self.hits, other.hits),
            misses: with(self.misses, other.misses),
            queries: with(self.queries, other.queries),
            rows_read: with(self.rows_read, other.rows_read),
            rows_written: with(self.rows_written, other.rows_written),
            disk_misses: with(self.disk_misses, other.disk_misses),
        }
    }
}

struct Minute {
    /// Since 1970.
    number: u64,
    /// Both from one moment, the busiest: the highest of each could be more than 100% together.
    cpu: Cpu,
    /// Both from one moment too, when the computer used the most.
    memory: Memory,
    counts: Counts,
}

/// The last day, in memory only: it starts again with the server.
pub struct History {
    minutes: VecDeque<Minute>,
    last_time: CpuTime,
    cpu: Cpu,
    memory: Memory,
    counts: Counts,
}

impl History {
    /// `None` where it cannot be measured.
    pub fn start(counts: Counts) -> Option<Self> {
        Some(Self {
            minutes: VecDeque::new(),
            last_time: read_cpu()?,
            cpu: Cpu {
                own: 0.0,
                other: 0.0,
            },
            memory: read_memory()?,
            counts,
        })
    }

    pub fn measure(&mut self, counts: Counts) {
        let (Some(time), Some(memory)) = (read_cpu(), read_memory()) else {
            return;
        };
        let Some(cpu) = cpu_between(self.last_time, time) else {
            return;
        };
        self.last_time = time;
        self.cpu = cpu;
        self.memory = memory;
        let more = counts.combine(self.counts, u64::saturating_sub);
        self.counts = counts;
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        self.add(now.unwrap_or_default().as_secs() / 60, cpu, memory, more);
    }

    fn add(&mut self, number: u64, cpu: Cpu, memory: Memory, more: Counts) {
        match self.minutes.back_mut() {
            // Also when the clock was set back, so that the minutes stay in order.
            Some(minute) if number <= minute.number => {
                if cpu.own + cpu.other > minute.cpu.own + minute.cpu.other {
                    minute.cpu = cpu;
                }
                if memory.computer_used > minute.memory.computer_used {
                    minute.memory = memory;
                }
                minute.counts = minute.counts.combine(more, |a, b| a + b);
            }
            _ => {
                if self.minutes.len() == MOST_MINUTES {
                    self.minutes.pop_front();
                }
                self.minutes.push_back(Minute {
                    number,
                    cpu,
                    memory,
                    counts: more,
                });
            }
        }
    }

    /// What it is now, and the minutes from `since`, in milliseconds since 1970. The last minute
    /// can still change.
    pub fn describe(&self, since: u64) -> Value {
        let percent = |value: f64| (value * 10.0).round() / 10.0;
        let minutes = self.minutes.iter();
        let minutes = minutes.filter(|minute| minute.number * 60_000 >= since);
        let minutes = minutes.map(|minute| {
            json!([
                minute.number * 60_000,
                percent(minute.cpu.own),
                percent(minute.cpu.other),
                minute.memory.own,
                minute.memory.other(),
                minute.counts.hits,
                minute.counts.misses,
                minute.counts.queries,
                minute.counts.rows_read,
                minute.counts.rows_written,
                minute.counts.disk_misses,
            ])
        });
        json!({
            "cpu": { "own": percent(self.cpu.own), "other": percent(self.cpu.other) },
            "memory": {
                "own": self.memory.own,
                "other": self.memory.other(),
                "total": self.memory.computer_total,
            },
            "minutes": minutes.collect::<Vec<_>>(),
        })
    }
}

/// `None` if no time has passed.
fn cpu_between(before: CpuTime, after: CpuTime) -> Option<Cpu> {
    let all = after.all.checked_sub(before.all).filter(|all| *all > 0)? as f64;
    let busy = after.busy.saturating_sub(before.busy) as f64;
    // The two files are not read at the same moment, so this can be a little more than all.
    let own = after.own.saturating_sub(before.own) as f64;
    let own = own.min(all);
    Some(Cpu {
        own: own / all * 100.0,
        other: (busy.min(all) - own).max(0.0) / all * 100.0,
    })
}

fn read_cpu() -> Option<CpuTime> {
    let (busy, all) = parse_stat(&fs::read_to_string("/proc/stat").ok()?)?;
    let own = parse_own_stat(&fs::read_to_string("/proc/self/stat").ok()?)?;
    Some(CpuTime { own, busy, all })
}

/// The busy time and all time of the first line, which is all cores together.
fn parse_stat(text: &str) -> Option<(u64, u64)> {
    let line = text.lines().next()?.strip_prefix("cpu ")?;
    // user, nice, system, idle, iowait, irq, softirq and steal. What comes after is in user
    // already.
    let times: Vec<u64> = line
        .split_whitespace()
        .take(8)
        .map(|time| time.parse().ok())
        .collect::<Option<_>>()?;
    let idle = times.get(3)? + times.get(4)?;
    let all = times.iter().sum::<u64>();
    Some((all - idle, all))
}

/// The time in the program and in the system for it, of all threads.
fn parse_own_stat(text: &str) -> Option<u64> {
    // The second field is the name in parentheses, which can have spaces and parentheses.
    let (_, fields) = text.rsplit_once(')')?;
    let mut fields = fields.split_whitespace().skip(11);
    let mut next = || fields.next()?.parse::<u64>().ok();
    Some(next()? + next()?)
}

fn read_memory() -> Option<Memory> {
    let own = parse_kilobytes(&fs::read_to_string("/proc/self/status").ok()?, "RssAnon:")?;
    let computer = fs::read_to_string("/proc/meminfo").ok()?;
    let total = parse_kilobytes(&computer, "MemTotal:")?;
    // Not what is free: Linux uses that to keep files, and gives it back when it is needed.
    let available = parse_kilobytes(&computer, "MemAvailable:")?;
    Some(Memory {
        own,
        computer_used: total.saturating_sub(available),
        computer_total: total,
    })
}

/// The bytes of a line such as `MemTotal:  16000000 kB`.
fn parse_kilobytes(text: &str, name: &str) -> Option<u64> {
    let value = text.lines().find_map(|line| line.strip_prefix(name))?;
    let value = value.trim().strip_suffix(" kB")?;
    Some(value.parse::<u64>().ok()? * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty() -> History {
        History {
            minutes: VecDeque::new(),
            last_time: CpuTime {
                own: 0,
                busy: 0,
                all: 0,
            },
            cpu: Cpu {
                own: 0.0,
                other: 0.0,
            },
            memory: Memory::default(),
            counts: Counts::default(),
        }
    }

    #[test]
    fn reads_the_files_of_linux() {
        let stat = "cpu  100 5 50 800 20 3 2 20 7 0\ncpu0 1 1 1 1 1 1 1 1 0 0\n";
        assert_eq!(parse_stat(stat), Some((180, 1000)));
        let own = "42 (a (b) c) S 1 42 42 0 -1 4194304 900 0 3 0 70 30 0 0 20 0 9 0 1 2 3";
        assert_eq!(parse_own_stat(own), Some(100));
        let status = "VmRSS:\t   37644 kB\nRssAnon:\t    4808 kB\n";
        assert_eq!(parse_kilobytes(status, "RssAnon:"), Some(4808 * 1024));
        assert_eq!(parse_kilobytes(status, "RssFile:"), None);
    }

    #[test]
    fn cpu_is_a_share_of_all_cores() {
        let time = |own, busy, all| CpuTime { own, busy, all };
        let cpu = cpu_between(time(10, 100, 1000), time(30, 150, 1200));
        assert_eq!(
            cpu,
            Some(Cpu {
                own: 10.0,
                other: 15.0
            })
        );
        assert_eq!(cpu_between(time(1, 1, 5), time(2, 2, 5)), None);
        // This server was measured a moment later than the computer.
        let cpu = cpu_between(time(0, 0, 0), time(12, 10, 10)).unwrap();
        assert_eq!((cpu.own, cpu.other), (100.0, 0.0));
    }

    #[test]
    fn a_minute_keeps_its_busiest_moment_and_all_of_its_counts() {
        let mut history = empty();
        let mut add = |number, own, other, (memory_own, computer_used), rows_read| {
            let more = Counts {
                hits: 2,
                misses: 1,
                queries: 1,
                rows_read,
                ..Counts::default()
            };
            let memory = Memory {
                own: memory_own,
                computer_used,
                computer_total: 1000,
            };
            history.add(number, Cpu { own, other }, memory, more);
        };
        add(7, 60.0, 5.0, (300, 400), 10);
        add(7, 10.0, 80.0, (100, 700), 20);
        add(7, 1.0, 1.0, (200, 500), 0);
        // The clock was set back.
        add(3, 0.0, 0.0, (50, 60), 5);
        add(8, 2.0, 0.04, (40, 90), 1);
        let last = json!([480_000, 2.0, 0.0, 40, 50, 2, 1, 1, 1, 0, 0]);
        assert_eq!(
            history.describe(0)["minutes"],
            json!([[420_000, 10.0, 80.0, 100, 600, 8, 4, 4, 35, 0, 0], last])
        );
        assert_eq!(history.describe(480_000)["minutes"], json!([last]));
    }

    #[test]
    fn a_day_is_kept() {
        let mut history = empty();
        for number in 0..2000 {
            let cpu = Cpu {
                own: 0.0,
                other: 0.0,
            };
            history.add(number, cpu, Memory::default(), Counts::default());
        }
        assert_eq!(history.minutes.len(), MOST_MINUTES);
        assert_eq!(history.minutes[0].number, 2000 - MOST_MINUTES as u64);
    }
}
