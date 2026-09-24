//! Provides access to the serial console of a running VM. Waiting for text
//! over serial is much cheaper than running OCR against VNC screenshots, so
//! builders should prefer it whenever the guest can direct output to the
//! serial port.

use anyhow::{Result, bail};
use std::{
    io::Read,
    os::unix::net::UnixStream,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tracing::{debug, trace};

/// How long to wait for *any* new serial output before giving up on a stalled
/// guest, in seconds. Overridable via the `GOLDBOOT_IDLE_TIMEOUT` environment
/// variable; falls back to [`DEFAULT_IDLE_TIMEOUT`] when unset or unparseable.
pub const DEFAULT_IDLE_TIMEOUT: u64 = 600;

/// Interval between serial buffer polls.
const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Resolve the idle timeout from the environment, in seconds.
pub fn idle_timeout_secs() -> u64 {
    std::env::var("GOLDBOOT_IDLE_TIMEOUT")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_IDLE_TIMEOUT)
}

/// Represents a connection to the serial console of a running VM. A background
/// thread continuously drains the socket into a buffer so guest output isn't
/// dropped while nobody is waiting on it.
#[derive(Clone)]
pub struct SerialConnection {
    buffer: Arc<Mutex<String>>,
}

impl SerialConnection {
    pub fn connect(socket_path: &Path) -> Result<Self> {
        debug!(socket = ?socket_path, "Connecting to serial console socket");
        let mut stream = UnixStream::connect(socket_path)?;

        let buffer = Arc::new(Mutex::new(String::new()));
        {
            let buffer = buffer.clone();

            // The thread exits once QEMU stops and closes the socket
            std::thread::spawn(move || {
                let mut chunk = [0u8; 4096];
                loop {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let text = String::from_utf8_lossy(&chunk[..n]);
                            trace!("Serial console output: {}", &text);
                            buffer.lock().unwrap().push_str(&text);
                        }
                    }
                }
            });
        }

        Ok(Self { buffer })
    }

    /// Wait for text matching the given regex to appear on the serial console.
    /// The buffer is consumed through the end of the match so subsequent waits
    /// don't re-match old output.
    pub fn wait_for_match(&self, pattern: &str) -> Result<()> {
        let re = regex::Regex::new(pattern)?;
        debug!("Waiting for serial console text matching: {}", pattern);

        let timeout_secs = idle_timeout_secs();
        // Number of consecutive idle polls that make up the timeout.
        let max_idle_polls = (timeout_secs * 1000) / POLL_INTERVAL.as_millis() as u64;

        // Track the buffer size over time because we should exit if the guest
        // produces no output for a really long time.
        let mut running_len = 0;
        let mut running_count = 0u64;
        let mut total_count = 0u64;

        loop {
            {
                let mut buffer = self.buffer.lock().unwrap();
                if let Some(m) = re.find(buffer.as_str()) {
                    debug!(total_count, "Finished serial text wait");
                    let end = m.end();
                    buffer.drain(..end);
                    break;
                }

                if buffer.len() == running_len {
                    if running_count > max_idle_polls {
                        // Include the most recent output to aid debugging
                        let mut start = buffer.len().saturating_sub(512);
                        while !buffer.is_char_boundary(start) {
                            start += 1;
                        }
                        bail!(
                            "No serial console output in {timeout_secs} sec; buffer tail: {:?}",
                            &buffer[start..]
                        );
                    }
                    running_count += 1;
                } else {
                    running_len = buffer.len();
                    running_count = 0;
                }
            }

            total_count += 1;
            std::thread::sleep(POLL_INTERVAL);
        }
        Ok(())
    }
}
