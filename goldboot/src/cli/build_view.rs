//! How followed builds look: their logs scroll by above a status that stays at
//! the bottom of the terminal.

use crate::registry::protocol::{BuildPhase, BuildStatus};
use console::{measure_text_width, style, truncate_str};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use std::{
    io::IsTerminal,
    time::{Duration, Instant},
};

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// How often the spinner moves
const FRAME: Duration = Duration::from_millis(100);

const MAX_BAR_WIDTH: usize = 40;
/// A narrower bar than this is left out
const MIN_BAR_WIDTH: usize = 8;

/// Shows the logs and status of builds. Without a terminal, or in CI, there's
/// no status and the logs are printed as they are.
pub struct BuildView {
    /// Holds the whole status as its message
    bar: Option<ProgressBar>,
    /// The terminal's settings, to restore afterwards
    terminal: Option<libc::termios>,
    start: Instant,
    /// The last status of each build that's running, and when it arrived
    builds: Vec<Option<(BuildStatus, Instant)>>,
}

impl BuildView {
    /// A view of `count` builds, which are referred to by index.
    pub fn new(count: usize) -> Self {
        let interactive = std::io::stdout().is_terminal()
            && std::env::var_os("CI").is_none()
            && std::env::var_os("TERM").is_none_or(|term| term != "dumb");
        Self {
            bar: interactive.then(|| {
                let bar = ProgressBar::with_draw_target(None, ProgressDrawTarget::stdout());
                bar.set_style(ProgressStyle::with_template("{msg}").unwrap());
                bar
            }),
            terminal: interactive.then(hide_typing).flatten(),
            start: Instant::now(),
            builds: vec![None; count],
        }
    }

    /// Print lines of a build's log, each after `label` if there is one.
    pub fn log(&self, label: Option<&str>, lines: &[String]) {
        if lines.is_empty() {
            return;
        }
        let lines: Vec<String> = lines
            .iter()
            .map(|line| match (&self.bar, label) {
                (Some(_), Some(label)) => {
                    format!("{} {}", style(format!("[{label}]")).cyan(), log_line(line))
                }
                (Some(_), None) => log_line(line),
                (None, Some(label)) => format!("[{label}] {line}"),
                (None, None) => line.clone(),
            })
            .collect();
        self.print(&lines.join("\n"));
    }

    /// Print text above the status.
    pub fn print(&self, text: &str) {
        match &self.bar {
            Some(bar) => bar.println(text),
            None => println!("{text}"),
        }
    }

    pub fn update(&mut self, index: usize, status: BuildStatus) {
        self.builds[index] = Some((status, Instant::now()));
        self.draw();
    }

    /// Stop showing the status of a build.
    pub fn remove(&mut self, index: usize) {
        self.builds[index] = None;
        self.draw();
    }

    /// Redraw the status, which moves on by itself between updates.
    pub fn draw(&self) {
        let Some(bar) = &self.bar else { return };
        // The last column is left free, because some terminals wrap there
        let width = (console::Term::stdout().size().1 as usize).saturating_sub(1);
        let frame = (self.start.elapsed().as_millis() / FRAME.as_millis()) as usize;

        let mut lines: Vec<String> = self
            .builds
            .iter()
            .flatten()
            .flat_map(|(status, at)| status_lines(status, at.elapsed().as_secs(), frame, width))
            .collect();
        if !lines.is_empty() {
            let hint = truncate_str("  Ctrl-C to detach and leave it running", width, "…");
            lines.push(style(hint).dim().to_string());
        }
        bar.set_message(lines.join("\n"));
    }

    /// Clear the status away.
    pub fn close(&mut self) {
        if let Some(bar) = &self.bar {
            bar.finish_and_clear();
        }
        if let Some(terminal) = self.terminal.take() {
            // SAFETY: these are the settings tcgetattr gave
            unsafe { libc::tcsetattr(libc::STDOUT_FILENO, libc::TCSANOW, &terminal) };
        }
    }
}

impl Drop for BuildView {
    fn drop(&mut self) {
        self.close();
    }
}

/// Keep the terminal from showing what's typed, including the `^C` of Ctrl-C:
/// it would move the cursor, and leave parts of the status behind. Returns the
/// settings to restore, if they were changed.
fn hide_typing() -> Option<libc::termios> {
    // SAFETY: `original` is only read once tcgetattr has filled it in
    unsafe {
        // Changing the settings from the background would stop the process
        if libc::tcgetpgrp(libc::STDOUT_FILENO) != libc::getpgrp() {
            return None;
        }
        let mut original: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(libc::STDOUT_FILENO, &mut original) != 0 {
            return None;
        }
        let mut changed = original;
        changed.c_lflag &= !libc::ECHO;
        (libc::tcsetattr(libc::STDOUT_FILENO, libc::TCSANOW, &changed) == 0).then_some(original)
    }
}

/// Color a line of a build's log by its level. The output of commands in the
/// VM ends up in the log, so anything that would move the cursor is removed.
fn log_line(line: &str) -> String {
    let line: String = console::strip_ansi_codes(line)
        .replace('\t', "    ")
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let trimmed = line.trim_start();
    let (level, message) = trimmed.split_once(' ').unwrap_or((trimmed, ""));
    let padded = format!("{level:>5}");
    match level {
        "ERROR" => format!("{} {}", style(padded).red().bold(), style(message).red()),
        "WARN" => format!(
            "{} {}",
            style(padded).yellow().bold(),
            style(message).yellow()
        ),
        "INFO" => format!("{} {message}", style(padded).green()),
        "DEBUG" => style(format!("{padded} {message}")).dim().to_string(),
        _ => line,
    }
}

/// The two lines about a running build, whose status is `age` seconds old.
fn status_lines(status: &BuildStatus, age: u64, frame: usize, width: usize) -> [String; 2] {
    let elapsed = status.elapsed.map(|elapsed| elapsed + age);
    let progress = match (elapsed, status.expected_duration) {
        // Never done while it's running: it may take longer this time
        (Some(elapsed), Some(expected)) => {
            Some((elapsed as f64 / expected.max(1) as f64).min(0.99))
        }
        _ => status
            .progress
            .or(status
                .phase_progress
                .filter(|_| status.phase == BuildPhase::Converting))
            .map(|percent| f64::from(percent.min(100)) / 100.0),
    };

    let spinner = SPINNER[frame % SPINNER.len()];
    let mut line = format!(
        "{} {}  {}",
        style(spinner).magenta(),
        style(format!("{}:{}", status.name, status.tag)).bold(),
        status.activity(),
    );
    let percent = progress.map_or(String::new(), |p| {
        format!("  {:>3.0}%", (p * 100.0).floor())
    });
    let bar_width = width
        .saturating_sub(measure_text_width(&line) + 2 + percent.len())
        .min(MAX_BAR_WIDTH);
    if bar_width >= MIN_BAR_WIDTH {
        line += "  ";
        line += &match progress {
            Some(progress) => progress_bar(progress, bar_width),
            None => pulse(frame, bar_width),
        };
    }
    line += &percent;

    let remaining = elapsed
        .zip(status.expected_duration)
        .map(|(elapsed, expected)| match expected.checked_sub(elapsed) {
            Some(left) if left > 0 => format!("~{} left", duration(left)),
            _ => "longer than last time".into(),
        });
    // The most important first, because the last are left out when there's no
    // room for them
    let mut details = String::new();
    for detail in [
        elapsed.map(|elapsed| format!("{} elapsed", duration(elapsed))),
        remaining,
        status.cpu_usage.map(|usage| format!("CPU {usage:.0}%")),
        status
            .cpu_time
            .map(|time| format!("CPU time {}", duration(time))),
    ]
    .into_iter()
    .flatten()
    {
        let separator = if details.is_empty() { "  " } else { " · " };
        if measure_text_width(&details) + measure_text_width(separator) + detail.len() > width {
            break;
        }
        details += separator;
        details += &detail;
    }

    [
        truncate_str(&line, width, "…").into_owned(),
        style(details).cyan().to_string(),
    ]
}

/// A bar filled up to `progress`, from 0 to 1.
fn progress_bar(progress: f64, width: usize) -> String {
    let filled = ((progress * width as f64) as usize).min(width);
    format!(
        "{}{}",
        style("━".repeat(filled)).green(),
        style("─".repeat(width - filled)).dim()
    )
}

/// A bar for progress that can't be told: a piece of it moves back and forth.
fn pulse(frame: usize, width: usize) -> String {
    let piece = width / 4;
    let room = width - piece;
    let position = frame % (2 * room);
    let before = position.min(2 * room - position);
    format!(
        "{}{}{}",
        style("─".repeat(before)).dim(),
        style("━".repeat(piece)).green(),
        style("─".repeat(room - before)).dim()
    )
}

/// Seconds as e.g. `1h 02m 05s`, padded so that the text after it stays put.
fn duration(seconds: u64) -> String {
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}h {minutes:02}m {seconds:02}s")
    } else if minutes > 0 {
        format!("{minutes}m {seconds:02}s")
    } else {
        format!("{seconds}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use console::strip_ansi_codes;

    fn status(extra: &str) -> BuildStatus {
        serde_json::from_str(&format!(
            r#"{{"id": "abc", "name": "alpine", "tag": "v1", "state": "running",
                "command": 12, "hold": null, "error": null,
                "vm": {{"vnc_port": 5901, "ssh_port": 2222, "ssh_private_key": "key"}},
                "phase": "running", "created": 1, "finished": null{extra}}}"#
        ))
        .unwrap()
    }

    fn plain(status: &BuildStatus, age: u64, width: usize) -> [String; 2] {
        status_lines(status, age, 0, width).map(|line| strip_ansi_codes(&line).into_owned())
    }

    const FULL: &str = r#", "cpu_usage": 187.4, "cpu_time": 543, "elapsed": 299,
        "expected_duration": 600, "progress": 49"#;

    #[test]
    fn status_shows_progress_and_usage() {
        let [line, details] = plain(&status(FULL), 1, 100);
        assert!(line.contains("alpine:v1  Running command 12  ━"), "{line}");
        assert!(line.ends_with("─   50%"), "{line}");
        assert_eq!(
            details,
            "  5m 00s elapsed · ~5m 00s left · CPU 187% · CPU time 9m 03s"
        );

        // Running late, but not done
        let [line, details] = plain(&status(FULL), 1000, 100);
        assert!(line.ends_with(" 99%"), "{line}");
        assert!(details.contains("longer than last time"), "{details}");
    }

    #[test]
    fn what_the_registry_does_not_tell_is_left_out() {
        let [line, details] = plain(&status(""), 5, 100);
        assert!(line.contains('━') && !line.contains('%'), "{line}");
        assert_eq!(details, "");

        let [line, _] = plain(&status(r#", "progress": 30"#), 5, 100);
        assert!(line.ends_with(" 30%"), "{line}");
    }

    #[test]
    fn status_fits_the_terminal() {
        for extra in [FULL, ""] {
            for width in 0..120 {
                for frame in [0, 7, 50] {
                    for line in status_lines(&status(extra), 0, frame, width) {
                        assert!(measure_text_width(&line) <= width.max(1), "{width}: {line}");
                    }
                }
            }
        }
    }

    #[test]
    fn log_lines_cannot_move_the_cursor() {
        let line = log_line("DEBUG (step) \u{1b}[2K10%\r20%\tdone");
        assert_eq!(strip_ansi_codes(&line), "DEBUG (step) 10%20%    done");
        assert_eq!(
            strip_ansi_codes(&log_line(" INFO Spawned VM")),
            " INFO Spawned VM"
        );
        assert_eq!(log_line("  something else"), "  something else");
    }
}
