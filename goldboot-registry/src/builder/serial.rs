//! Provides access to the serial console of a running VM. Waiting for text
//! over serial is much cheaper than running OCR against VNC screenshots, so
//! builders should prefer it whenever the guest can direct output to the
//! serial port.

use crate::builder::session::BuildSession;
use anyhow::{Result, bail};
use std::{
    io::Read,
    os::unix::net::UnixStream,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tracing::{debug, trace};

/// What a guest writes to its serial console when its install failed, which
/// fails whatever wait the build is in. An installer that isn't told to write it
/// leaves the build waiting until the console has been silent for too long.
pub const INSTALL_FAILED: &str = "goldboot: install failed";

/// Represents a connection to the serial console of a running VM. A background
/// thread continuously drains the socket into a buffer so guest output isn't
/// dropped while nobody is waiting on it. Everything read is also appended to
/// the build session's transcript, which is never consumed.
#[derive(Clone)]
pub struct SerialConnection {
    buffer: Arc<Mutex<String>>,
}

impl SerialConnection {
    pub fn connect(socket_path: &Path, session: Arc<BuildSession>) -> Result<Self> {
        debug!(socket = ?socket_path, "Connecting to serial console socket");
        let mut stream = UnixStream::connect(socket_path)?;

        let buffer = Arc::new(Mutex::new(String::new()));
        {
            let buffer = buffer.clone();

            // The thread exits once QEMU stops and closes the socket
            std::thread::spawn(move || {
                let mut chunk = [0u8; 4096];
                let mut bytes = Vec::new();
                loop {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            bytes.extend_from_slice(&chunk[..n]);
                            // The rest of a character can be yet to arrive
                            let end = match std::str::from_utf8(&bytes) {
                                Err(e) if e.error_len().is_none() => e.valid_up_to(),
                                _ => bytes.len(),
                            };
                            let text = String::from_utf8_lossy(&bytes[..end]);
                            trace!("Serial console output: {}", &text);
                            buffer.lock().unwrap().push_str(&text);
                            session.append_serial(&text);
                            bytes.drain(..end);
                        }
                    }
                }
            });
        }

        Ok(Self { buffer })
    }

    /// Wait for text matching the given regex to appear on the serial console.
    /// The buffer is consumed through the end of the match so subsequent waits
    /// don't re-match old output. Gives up after `timeout`, after `idle` with
    /// no new output, or as soon as the guest writes [`INSTALL_FAILED`], the
    /// build is aborted or its VM is gone.
    pub fn wait_for_match(
        &self,
        pattern: &str,
        timeout: Duration,
        idle: Option<Duration>,
        session: &BuildSession,
    ) -> Result<()> {
        let re = regex::Regex::new(pattern)?;
        debug!("Waiting for serial console text matching: {}", pattern);
        let deadline = Instant::now() + timeout;

        let mut running_len = 0;
        let mut last_output = Instant::now();
        let mut total_count = 0u64;

        loop {
            // Checked first, so what a VM wrote before it went still counts
            let vm = session.check_vm();
            {
                let mut buffer = self.buffer.lock().unwrap();
                if let Some(m) = re.find(buffer.as_str()) {
                    debug!(total_count, "Finished serial text wait");
                    let end = m.end();
                    buffer.drain(..end);
                    break;
                }
                vm?;

                if let Some(start) = buffer.find(INSTALL_FAILED) {
                    // Without what moves the cursor or colors the text
                    let output = regex::Regex::new(r"\x1b(\[[0-9;?]*[A-Za-z]|.)|\r")?
                        .replace_all(tail(&buffer[..start], 1024), "")
                        .into_owned();
                    // A held build can be fixed by hand and wait again
                    buffer.drain(..start + INSTALL_FAILED.len());
                    bail!("The install failed:\n{}", output.trim());
                }

                if buffer.len() != running_len {
                    running_len = buffer.len();
                    last_output = Instant::now();
                } else if let Some(idle) = idle
                    && last_output.elapsed() >= idle
                {
                    // Include the most recent output to aid debugging
                    bail!(
                        "No serial console output in {} sec; buffer tail: {:?}",
                        idle.as_secs(),
                        tail(&buffer, 512)
                    );
                }
            }

            if Instant::now() >= deadline {
                bail!(
                    "timed out after {} sec waiting for serial console text matching '{pattern}'",
                    timeout.as_secs()
                );
            }

            total_count += 1;
            std::thread::sleep(Duration::from_millis(500));
        }
        Ok(())
    }
}

/// The last `len` bytes of a text, or a little less to not split a character.
fn tail(text: &str, len: usize) -> &str {
    let mut start = text.len().saturating_sub(len);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn characters_that_arrive_in_parts_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("serial.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let session = BuildSession::new(false);
        let serial = SerialConnection::connect(&socket, session.clone()).unwrap();
        let (mut guest, _) = listener.accept().unwrap();

        // `…` is three bytes long, and the last one here belongs to no character
        for part in [&b"\xe2"[..], b"\x80", b"\xa6 while evaluating\xff"] {
            guest.write_all(part).unwrap();
            std::thread::sleep(Duration::from_millis(50));
        }
        serial
            .wait_for_match("evaluating.", Duration::from_secs(60), None, &session)
            .unwrap();
        assert_eq!(session.serial(0).0, "… while evaluating\u{fffd}");
    }

    #[test]
    fn a_failed_install_ends_the_wait() {
        let session = BuildSession::new(false);
        let serial = SerialConnection {
            buffer: Arc::new(Mutex::new(format!(
                "old output {}\r\n\x1b[1;31merror:\x1b[0m no package 'htopp'\x1b[K\r\n{INSTALL_FAILED}\r\n",
                "é".repeat(600),
            ))),
        };
        let wait =
            |pattern| serial.wait_for_match(pattern, Duration::from_secs(60), None, &session);

        let error = wait("install complete").unwrap_err().to_string();
        assert!(error.ends_with("é\nerror: no package 'htopp'"), "{error}");
        assert!(!error.contains("old output"), "{error}");

        // A build that was held there and fixed by hand can go on
        serial.buffer.lock().unwrap().push_str("install complete");
        wait("install complete").unwrap();
    }
}
