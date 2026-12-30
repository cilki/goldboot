//! CPU usage of build VMs, read from `/proc`.

use anyhow::Result;
use nix::{
    errno::Errno,
    sys::wait::{Id, WaitPidFlag, waitid},
    unistd::Pid,
};
use procfs::{
    Current, Uptime,
    process::{Process, Stat},
    ticks_per_second,
};
use std::time::{Duration, Instant};

/// Samples closer together than this are too noisy to report; the previous
/// figure is returned instead.
const MIN_INTERVAL: Duration = Duration::from_millis(500);

fn read_stat(pid: u32) -> Result<Stat> {
    Ok(Process::new(pid as i32)?.stat()?)
}

fn cpu_seconds(stat: &Stat) -> f64 {
    (stat.utime + stat.stime) as f64 / ticks_per_second() as f64
}

/// CPU time the given process has used so far. Still known once the process
/// has exited, until it's reaped.
pub fn cpu_time(pid: u32) -> Result<Duration> {
    Ok(Duration::from_secs_f64(cpu_seconds(&read_stat(pid)?)))
}

/// Wait for a child process to exit, but leave it to be reaped, so that
/// [`cpu_time`] can still tell what it used.
pub fn wait_without_reaping(pid: u32) -> Result<()> {
    let pid = Pid::from_raw(pid as i32);
    loop {
        match waitid(Id::Pid(pid), WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT) {
            Err(Errno::EINTR) => continue,
            result => return Ok(result.map(drop)?),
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
    cpu_seconds: f64,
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
        let used = cpu_seconds(&stat);
        let (used_since, elapsed) = match &self.last {
            Some(last) if last.pid == pid => {
                (used - last.cpu_seconds, (now - last.at).as_secs_f64())
            }
            _ => {
                let started = stat.starttime as f64 / ticks_per_second() as f64;
                (used, Uptime::current()?.uptime - started)
            }
        };
        let usage = if elapsed > 0.0 {
            (used_since / elapsed * 100.0) as f32
        } else {
            0.0
        };

        self.last = Some(Sample {
            pid,
            at: now,
            cpu_seconds: used,
            usage,
        });
        Ok(usage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
