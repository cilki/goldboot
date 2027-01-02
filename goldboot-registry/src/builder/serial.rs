//! Provides access to the serial console of a running VM. Waiting for text
//! over serial is much cheaper than running OCR against VNC screenshots, so
//! builders should prefer it whenever the guest can direct output to the
//! serial port.

use crate::builder::session::BuildSession;
use anyhow::{Result, bail};
use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tracing::{debug, trace};

/// Represents a connection to the serial console of a running VM. A background
/// thread continuously drains the socket into a buffer so guest output isn't
/// dropped while nobody is waiting on it. Everything read is also appended to
/// the build session's transcript, which is never consumed.
#[derive(Clone)]
pub struct SerialConnection {
    buffer: Arc<Mutex<String>>,
    stream: Arc<UnixStream>,
}

impl SerialConnection {
    pub fn connect(socket_path: &Path, session: Arc<BuildSession>) -> Result<Self> {
        debug!(socket = ?socket_path, "Connecting to serial console socket");
        let stream = Arc::new(UnixStream::connect(socket_path)?);

        let buffer = Arc::new(Mutex::new(String::new()));
        {
            let buffer = buffer.clone();
            let stream = stream.clone();

            // The thread exits once QEMU stops and closes the socket
            std::thread::spawn(move || {
                let mut chunk = [0u8; 4096];
                loop {
                    match (&*stream).read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let text = String::from_utf8_lossy(&chunk[..n]);
                            trace!("Serial console output: {}", &text);
                            buffer.lock().unwrap().push_str(&text);
                            session.append_serial(&text);
                        }
                    }
                }
            });
        }

        Ok(Self { buffer, stream })
    }

    /// Whether the guest wrote the given text since the last match.
    pub fn contains(&self, text: &str) -> bool {
        self.buffer.lock().unwrap().contains(text)
    }

    /// Type a line of text on the serial console.
    pub fn enter(&self, text: &str) -> Result<()> {
        (&*self.stream).write_all(format!("{text}\n").as_bytes())?;
        Ok(())
    }

    /// Wait for text matching the given regex to appear on the serial console.
    /// The buffer is consumed through the end of the match so subsequent waits
    /// don't re-match old output. Gives up after `timeout`, after `idle` with
    /// no new output, or as soon as the build is aborted or its VM is gone.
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

                if buffer.len() != running_len {
                    running_len = buffer.len();
                    last_output = Instant::now();
                } else if let Some(idle) = idle
                    && last_output.elapsed() >= idle
                {
                    // Include the most recent output to aid debugging
                    let mut start = buffer.len().saturating_sub(512);
                    while !buffer.is_char_boundary(start) {
                        start += 1;
                    }
                    bail!(
                        "No serial console output in {} sec; buffer tail: {:?}",
                        idle.as_secs(),
                        &buffer[start..]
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        os::unix::net::UnixListener,
    };

    #[test]
    fn questions_on_the_console_are_answered() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let socket = dir.path().join("serial.sock");
        let listener = UnixListener::bind(&socket)?;
        let serial = SerialConnection::connect(&socket, BuildSession::new(false))?;
        let (mut guest, _) = listener.accept()?;

        assert!(!serial.contains("passphrase for"));
        guest.write_all(b"Please enter passphrase for disk (root): ")?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while !serial.contains("passphrase for") {
            assert!(Instant::now() < deadline, "the question never came");
            std::thread::sleep(Duration::from_millis(10));
        }

        serial.enter("it's \"secret\"")?;
        let mut answer = String::new();
        BufReader::new(guest).read_line(&mut answer)?;
        assert_eq!(answer, "it's \"secret\"\n");
        Ok(())
    }
}
