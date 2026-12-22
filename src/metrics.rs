//! CPU, memory and frame counts. Reads `/proc`, so everything is zero outside Linux.

use std::{
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use crate::{
    api::AppState,
    log::{megabytes, percent, uptime},
};

/// Frames sent, and frames a playing track had nothing ready for.
pub static FRAMES_SENT: AtomicU64 = AtomicU64::new(0);
pub static FRAMES_NULLED: AtomicU64 = AtomicU64::new(0);
/// Frames we had to encode. The rest went out as their original packets.
pub static FRAMES_ENCODED: AtomicU64 = AtomicU64::new(0);

pub fn count_frame(audio: bool) {
    if audio { &FRAMES_SENT } else { &FRAMES_NULLED }.fetch_add(1, Relaxed);
}

const QUIET_EVERY: Duration = Duration::from_secs(60);
/// USER_HZ and the page size, the same on everything we run on.
const TICKS_PER_SECOND: f64 = 100.0;
const PAGE: u64 = 4096;

#[derive(Debug, Clone)]
pub struct Sample {
    pub at: Duration,
    pub process_ticks: u64,
    pub threads: u64,
    /// Resident, in bytes.
    pub memory: u64,
    /// (busy, total) for all cores together, then for each one.
    pub cpus: Vec<(u64, u64)>,
    pub sent: u64,
    pub nulled: u64,
    pub encoded: u64,
}

/// CPU ticks, threads and resident pages from `/proc/self/stat`.
pub fn parse_self_stat(text: &str) -> Option<(u64, u64, u64)> {
    // the name can contain spaces and brackets, so start after the last bracket
    let numbers: Vec<&str> = text.rsplit_once(')')?.1.split_whitespace().collect();
    let number = |at: usize| numbers.get(at)?.parse::<u64>().ok();
    // counting from the state: utime 12, stime 13, threads 18, rss 22
    Some((number(11)? + number(12)?, number(17)?, number(21)?))
}

/// (busy, total) for each `cpu` line of `/proc/stat`.
pub fn parse_stat(text: &str) -> Vec<(u64, u64)> {
    let cpus = text.lines().filter(|line| line.starts_with("cpu"));
    let times =
        cpus.map(|line| line.split_whitespace().skip(1).filter_map(|n| n.parse::<u64>().ok()).collect::<Vec<_>>());
    // user nice system idle iowait irq softirq steal
    let busy_and_total = times.filter(|times| times.len() >= 5).map(|times| {
        let total: u64 = times.iter().take(8).sum();
        (total - times[3] - times[4], total)
    });
    busy_and_total.collect()
}

impl Sample {
    pub fn take() -> Sample {
        static STARTED: OnceLock<Instant> = OnceLock::new();
        let read = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
        let (process_ticks, threads, pages) = parse_self_stat(&read("/proc/self/stat")).unwrap_or_default();
        Sample {
            at: STARTED.get_or_init(Instant::now).elapsed(),
            process_ticks,
            threads,
            memory: pages * PAGE,
            cpus: parse_stat(&read("/proc/stat")),
            sent: FRAMES_SENT.load(Relaxed),
            nulled: FRAMES_NULLED.load(Relaxed),
            encoded: FRAMES_ENCODED.load(Relaxed),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Usage {
    /// In cores, so 2.0 is two full cores.
    pub process: f64,
    /// All cores, including other processes.
    pub machine: f64,
    pub busiest_core: f64,
    pub cores: usize,
    pub threads: u64,
    pub memory: u64,
    pub sent_per_minute: u64,
    pub nulled_per_minute: u64,
    pub encoded_per_minute: u64,
}

impl Usage {
    pub fn between(before: &Sample, after: &Sample) -> Usage {
        let seconds = after.at.saturating_sub(before.at).as_secs_f64();
        let share = |(busy, total): (u64, u64), (busy_before, total_before): (u64, u64)| match total
            .saturating_sub(total_before)
        {
            0 => 0.0,
            total => busy.saturating_sub(busy_before) as f64 / total as f64,
        };
        let shares: Vec<f64> =
            after.cpus.iter().zip(&before.cpus).map(|(after, before)| share(*after, *before)).collect();
        let per_minute = |after: u64, before: u64| match seconds > 0.0 {
            true => (after.saturating_sub(before) as f64 * 60.0 / seconds).round() as u64,
            false => 0,
        };
        Usage {
            process: match seconds > 0.0 {
                true => after.process_ticks.saturating_sub(before.process_ticks) as f64 / TICKS_PER_SECOND / seconds,
                false => 0.0,
            },
            machine: shares.first().copied().unwrap_or(0.0),
            busiest_core: shares.iter().skip(1).copied().fold(0.0, f64::max),
            cores: after.cpus.len().saturating_sub(1),
            threads: after.threads,
            memory: after.memory,
            sent_per_minute: per_minute(after.sent, before.sent),
            nulled_per_minute: per_minute(after.nulled, before.nulled),
            encoded_per_minute: per_minute(after.encoded, before.encoded),
        }
    }
}

#[derive(Default)]
pub struct Metrics(Mutex<Option<Usage>>);

impl Metrics {
    pub fn latest(&self) -> Option<Usage> {
        crate::lock(&self.0).clone()
    }
}

/// With `None` nothing is logged, but `/v4/stats` still gets a sample every minute.
pub fn watch(state: Arc<AppState>, every: Option<Duration>) {
    tokio::spawn(async move {
        let mut before = Sample::take();
        loop {
            tokio::time::sleep(every.unwrap_or(QUIET_EVERY)).await;
            let after = Sample::take();
            let usage = Usage::between(&before, &after);
            before = after;
            *crate::lock(&state.metrics.0) = Some(usage.clone());
            if every.is_none() {
                continue;
            }
            let (players, playing) = state.sessions.player_counts();
            let pings = state.sessions.pings();
            tracing::info!(
                players,
                playing,
                ping_ms = pings.map(|(average, _)| average),
                max_ping_ms = pings.map(|(_, highest)| highest),
                cpu = %percent(usage.process),
                machine = %percent(usage.machine),
                busiest_core = %percent(usage.busiest_core),
                cores = usage.cores,
                threads = usage.threads,
                memory = %megabytes(usage.memory),
                frames_per_min = usage.sent_per_minute,
                nulled_per_min = usage.nulled_per_minute,
                encoded_per_min = usage.encoded_per_minute,
                uptime = %uptime(state.started.elapsed().as_secs()),
                "stats"
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    // a name with spaces and brackets, 150 + 50 ticks, 18 threads, 6000 pages
    const SELF_STAT: &str = "4242 (ja de) x) S 1 4242 4242 0 -1 4194560 900 0 2 0 150 50 0 0 20 0 18 0 5000 300000000 6000 18446744073709551615 1 1 0 0 0 0 0 0 0 0 0 0 17 3 0 0 0 0 0";
    const STAT: &str = "cpu  1000 0 500 8000 500 0 0 0 0 0\ncpu0 900 0 100 800 200 0 0 0 0 0\ncpu1 100 0 400 7200 300 0 0 0 0 0\nintr 12345 0 0\nctxt 99\n";

    #[test]
    fn the_process_line_gives_cpu_time_threads_and_memory() {
        assert_eq!(parse_self_stat(SELF_STAT), Some((200, 18, 6000)));
        assert_eq!(parse_self_stat(""), None);
        assert_eq!(parse_self_stat("1 (x) S 1 2"), None);
    }

    #[test]
    fn the_machine_lines_give_busy_and_total_time_for_all_cores_and_each() {
        // idle and iowait don't count as busy
        assert_eq!(parse_stat(STAT), [(1500, 10000), (1000, 2000), (500, 8000)]);
        assert_eq!(parse_stat(""), []);
    }

    fn sample(seconds: u64, process_ticks: u64, cpus: &[(u64, u64)], sent: u64, nulled: u64) -> Sample {
        Sample {
            at: Duration::from_secs(seconds),
            process_ticks,
            threads: 18,
            memory: 6000 * 4096,
            cpus: cpus.to_vec(),
            sent,
            nulled,
            encoded: sent / 10,
        }
    }

    #[test]
    fn usage_is_what_changed_between_two_samples() {
        let before = sample(100, 200, &[(1500, 10000), (1000, 2000), (500, 8000)], 1000, 10);
        // 30 s later: 1.5 s of CPU, core 0 half busy, core 1 at a tenth
        let after = sample(130, 350, &[(3300, 16000), (2500, 5000), (800, 11000)], 4000, 25);
        let usage = Usage::between(&before, &after);
        assert!((usage.process - 0.05).abs() < 1e-9, "a twentieth of one core: {}", usage.process);
        assert!((usage.machine - 0.3).abs() < 1e-9, "{}", usage.machine);
        assert!((usage.busiest_core - 0.5).abs() < 1e-9, "{}", usage.busiest_core);
        assert_eq!((usage.cores, usage.threads, usage.memory), (2, 18, 6000 * 4096));
        assert_eq!((usage.sent_per_minute, usage.nulled_per_minute), (6000, 30));
        assert_eq!(usage.encoded_per_minute, 600);
    }

    #[test]
    fn a_machine_that_tells_nothing_gives_zeros_not_a_panic() {
        let nothing = sample(0, 0, &[], 0, 0);
        let usage = Usage::between(&nothing, &nothing);
        assert_eq!((usage.process, usage.machine, usage.busiest_core, usage.cores), (0.0, 0.0, 0.0, 0));
    }

    #[test]
    fn frames_are_counted() {
        let before = (FRAMES_SENT.load(Relaxed), FRAMES_NULLED.load(Relaxed));
        count_frame(true);
        count_frame(false);
        count_frame(true);
        assert!(FRAMES_SENT.load(Relaxed) > before.0 + 1);
        assert!(FRAMES_NULLED.load(Relaxed) > before.1);
    }
}
