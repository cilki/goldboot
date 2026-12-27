//! CPU usage of build VMs, read from `/proc`.

use anyhow::{Context, Result, anyhow};
use std::time::{Duration, Instant};

/// Samples closer together than this are too noisy to report; the previous
/// figure is returned instead.
const MIN_INTERVAL: Duration = Duration::from_millis(500);

fn clock_ticks_per_second() -> f64 {
    // SAFETY: sysconf has no preconditions
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if ticks > 0 { ticks as f64 } else { 100.0 }
}

/// CPU time a process has used so far, and when it started, both in clock
/// ticks (the latter since boot).
struct ProcStat {
    cpu_ticks: u64,
    start_ticks: u64,
}

fn read_stat(pid: u32) -> Result<ProcStat> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .with_context(|| format!("read /proc/{pid}/stat"))?;
    parse_stat(&stat)
}

fn parse_stat(stat: &str) -> Result<ProcStat> {
    // The command name (field 2) is parenthesized and may hold spaces or
    // parentheses, so count fields from the last ')'. Field 3 (state) is the
    // first after it.
    let rest = &stat[stat.rfind(')').ok_or_else(|| anyhow!("malformed stat"))? + 1..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let field = |n: usize| -> Result<u64> {
        fields
            .get(n - 3)
            .ok_or_else(|| anyhow!("stat has no field {n}"))?
            .parse()
            .with_context(|| format!("stat field {n}"))
    };
    Ok(ProcStat {
        // utime + stime
        cpu_ticks: field(14)? + field(15)?,
        start_ticks: field(22)?,
    })
}

fn uptime() -> Result<f64> {
    let uptime = std::fs::read_to_string("/proc/uptime")?;
    uptime
        .split_whitespace()
        .next()
        .ok_or_else(|| anyhow!("empty /proc/uptime"))?
        .parse()
        .context("parse /proc/uptime")
}

/// CPU time the given process has used so far. Still known once the process
/// has exited, until it's reaped.
pub fn cpu_time(pid: u32) -> Result<Duration> {
    let ticks = read_stat(pid)?.cpu_ticks;
    Ok(Duration::from_secs_f64(
        ticks as f64 / clock_ticks_per_second(),
    ))
}

/// Wait for a child process to exit, but leave it to be reaped, so that
/// [`cpu_time`] can still tell what it used.
pub fn wait_without_reaping(pid: u32) -> std::io::Result<()> {
    loop {
        // SAFETY: `info` is a valid place for waitid to write to
        let result = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if result == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Tracks the CPU usage of one process across calls to [`CpuSampler::sample`].
#[derive(Default)]
pub struct CpuSampler {
    last: Option<Sample>,
}

struct Sample {
    pid: u32,
    at: Instant,
    cpu_ticks: u64,
    usage: f32,
}

impl CpuSampler {
    /// The CPU usage of the given process, in percent of one host CPU (so a
    /// VM keeping two vCPUs busy reads 200), since the previous sample. The
    /// first sample of a process averages over its whole life.
    pub fn sample(&mut self, pid: u32) -> Result<f32> {
        let now = Instant::now();
        if let Some(last) = &self.last
            && last.pid == pid
            && now - last.at < MIN_INTERVAL
        {
            return Ok(last.usage);
        }

        let stat = read_stat(pid)?;
        let hz = clock_ticks_per_second();
        let usage = match &self.last {
            Some(last) if last.pid == pid => {
                let ticks = stat.cpu_ticks.saturating_sub(last.cpu_ticks) as f64;
                ticks / hz / (now - last.at).as_secs_f64()
            }
            _ => {
                let alive = uptime()? - stat.start_ticks as f64 / hz;
                if alive > 0.0 {
                    stat.cpu_ticks as f64 / hz / alive
                } else {
                    0.0
                }
            }
        };
        let usage = (usage * 100.0) as f32;

        self.last = Some(Sample {
            pid,
            at: now,
            cpu_ticks: stat.cpu_ticks,
            usage,
        });
        Ok(usage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_fields_are_counted_from_the_end_of_the_name() {
        let stat = "4242 (qemu (x) 1) S 1 4242 4242 0 -1 4194560 100 0 0 0 \
                    700 300 0 0 20 0 3 0 123456 0 0";
        let stat = parse_stat(stat).unwrap();
        assert_eq!(stat.cpu_ticks, 1000);
        assert_eq!(stat.start_ticks, 123456);

        assert!(parse_stat("4242 qemu S 1").is_err());
        assert!(parse_stat("4242 (qemu) S 1 2").is_err());
    }

    #[test]
    fn cpu_time_outlives_the_process_until_it_is_reaped() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "i=0; while [ $i -lt 300000 ]; do i=$((i+1)); done"])
            .spawn()
            .unwrap();
        wait_without_reaping(child.id()).unwrap();
        assert!(cpu_time(child.id()).unwrap() > Duration::ZERO);

        assert!(child.wait().unwrap().success());
        assert!(cpu_time(child.id()).is_err());
    }

    #[test]
    fn samples_track_a_busy_process() {
        let pid = std::process::id();
        let mut sampler = CpuSampler::default();

        let busy = |duration: Duration| {
            let start = Instant::now();
            let mut x = 0u64;
            while start.elapsed() < duration {
                x = std::hint::black_box(x.wrapping_add(1));
            }
        };

        busy(Duration::from_millis(200));
        let first = sampler.sample(pid).unwrap();
        assert!(first >= 0.0, "{first}");

        // Too soon for a new sample
        assert_eq!(sampler.sample(pid).unwrap(), first);

        // Spinning for the whole interval keeps (at least) one CPU busy
        busy(MIN_INTERVAL + Duration::from_millis(300));
        let second = sampler.sample(pid).unwrap();
        assert!(second > 50.0, "{second}");

        assert!(sampler.sample(u32::MAX).is_err());
    }
}
