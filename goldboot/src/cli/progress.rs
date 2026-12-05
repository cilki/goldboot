use std::{
    collections::VecDeque,
    io::{IsTerminal, Read, Write},
    sync::Mutex,
    time::{Duration, Instant},
};

/// A progress bar for an upload of `len` bytes, for use with `ProgressReader`.
pub fn upload_bar(len: u64) -> indicatif::ProgressBar {
    let progress = indicatif::ProgressBar::new(len);
    progress.set_style(
        indicatif::ProgressStyle::default_bar()
            .template("{spinner:.magenta} [{elapsed_precise}] [{wide_bar:.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec}, {eta})")
            .unwrap()
            .progress_chars("=>-"),
    );
    progress.enable_steady_tick(Duration::from_millis(50));
    progress
}

/// A pass over an image's clusters that reports its progress cluster by
/// cluster.
#[derive(Clone, Copy)]
pub enum ClusterPass {
    /// `ImageHandle::write`: `None` when a dirty cluster is read,
    /// `Some(true)` once it is written, `Some(false)` for a clean cluster
    Write,
    /// `ImageHandle::verify_with`: `None` when a cluster is read,
    /// `Some(matched)` once it is hashed
    Verify,
}

/// A progress callback for a pass over `total_clusters` clusters of
/// `block_size` bytes. It keeps one status line redrawn in place on a
/// terminal, and logs it every 30 seconds otherwise.
pub fn cluster_progress(
    pass: ClusterPass,
    total_clusters: usize,
    block_size: u64,
) -> impl Fn(usize, Option<bool>) {
    /// Window of the rolling speed
    const WINDOW: Duration = Duration::from_secs(1);

    struct State {
        clusters_done: usize,
        read_bytes: u64,
        write_bytes: u64,
        mismatches: usize,
        /// (when, bytes) of recent writes (or reads when verifying)
        samples: VecDeque<(Instant, u64)>,
        last_log: Instant,
    }

    let tty = std::io::stderr().is_terminal();
    let start = Instant::now();
    let state = Mutex::new(State {
        clusters_done: 0,
        read_bytes: 0,
        write_bytes: 0,
        mismatches: 0,
        samples: VecDeque::new(),
        last_log: start,
    });

    move |_idx, event| {
        let mut s = state.lock().unwrap();
        match (pass, event) {
            (ClusterPass::Write, None) => s.read_bytes += block_size,
            (ClusterPass::Write, Some(true)) => {
                s.write_bytes += block_size;
                s.samples.push_back((Instant::now(), block_size));
                s.clusters_done += 1;
            }
            (ClusterPass::Write, Some(false)) => {
                s.read_bytes += block_size;
                s.clusters_done += 1;
            }
            (ClusterPass::Verify, None) => {
                s.read_bytes += block_size;
                s.samples.push_back((Instant::now(), block_size));
            }
            (ClusterPass::Verify, Some(matched)) => {
                s.clusters_done += 1;
                if !matched {
                    s.mismatches += 1;
                }
            }
        }

        let done = s.clusters_done >= total_clusters;
        if !(done || tty || s.last_log.elapsed() >= Duration::from_secs(30)) {
            return;
        }

        let read_speed = s.read_bytes as f64 / start.elapsed().as_secs_f64().max(0.001);
        let cutoff = Instant::now() - WINDOW;
        while s.samples.front().is_some_and(|(t, _)| *t < cutoff) {
            s.samples.pop_front();
        }
        let window_speed =
            s.samples.iter().map(|(_, b)| b).sum::<u64>() as f64 / WINDOW.as_secs_f64();

        let (label, line) = match pass {
            ClusterPass::Write => (
                "deploy",
                format!(
                    "Read: {}/s  Write: {}/s  Written: {}",
                    fmt_bytes(read_speed),
                    fmt_bytes(window_speed),
                    fmt_bytes_precise(s.write_bytes as f64),
                ),
            ),
            ClusterPass::Verify => (
                "drift",
                format!(
                    "Read: {}/s  Read total: {}  Mismatches: {}",
                    fmt_bytes(if window_speed > 0.0 {
                        window_speed
                    } else {
                        read_speed
                    }),
                    fmt_bytes_precise(s.read_bytes as f64),
                    s.mismatches,
                ),
            ),
        };

        if !tty {
            eprintln!("{label}: {line}");
            s.last_log = Instant::now();
        } else if done {
            eprintln!("\r{line}    ");
        } else {
            eprint!("\r{line}    ");
            let _ = std::io::stderr().flush();
        }
    }
}

/// A `Read` wrapper that advances an indicatif progress bar as bytes are read.
/// Used to show upload progress when streaming a file to `reqwest`.
pub struct ProgressReader<R: Read> {
    inner: R,
    progress: indicatif::ProgressBar,
}

impl<R: Read> ProgressReader<R> {
    pub fn new(inner: R, bar: indicatif::ProgressBar) -> Self {
        Self {
            inner,
            progress: bar,
        }
    }
}

impl<R: Read> Read for ProgressReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.progress.inc(n as u64);
        Ok(n)
    }
}

pub fn show_progress() -> bool {
    std::io::stdout().is_terminal() && std::env::var("CI").is_err()
}

fn fmt_bytes(bytes: f64) -> String {
    use byte_unit::{Byte, UnitType};
    let unit = Byte::from_u64(bytes as u64).get_appropriate_unit(UnitType::Binary);
    format!("{:>4.0} {}", unit.get_value(), unit.get_unit())
}

fn fmt_bytes_precise(bytes: f64) -> String {
    use byte_unit::{Byte, UnitType};
    let unit = Byte::from_u64(bytes as u64).get_appropriate_unit(UnitType::Binary);
    format!("{:.2} {}", unit.get_value(), unit.get_unit())
}
