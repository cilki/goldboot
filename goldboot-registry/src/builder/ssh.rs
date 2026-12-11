use anyhow::{Result, bail};
use ssh_key::{Algorithm, LineEnding, PrivateKey};
use ssh2::Session;
use std::{
    io::{BufRead, BufReader, Cursor, Read},
    net::TcpStream,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tracing::{debug, info};

use super::qemu::{GuestConnection, OsCategory};

/// How long to keep trying to reach a VM over SSH.
const SSH_WAIT: Duration = Duration::from_secs(600);

/// How long one connection attempt waits for the SSH handshake.
const HANDSHAKE_TIMEOUT_MS: u32 = 15_000;

/// Return the SSH keypair at the given path, generating it first if it
/// doesn't exist yet.
pub fn load_or_generate_key(key_path: &Path) -> Result<PathBuf> {
    if !key_path.exists() || !key_path.with_extension("pub").exists() {
        if let Some(parent) = key_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        write_key(key_path)?;
    }
    Ok(key_path.to_path_buf())
}

fn write_key(key_path: &Path) -> Result<()> {
    let private_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?;
    std::fs::write(key_path, private_key.to_openssh(LineEnding::LF)?)?;
    // OpenSSH (used by Ansible steps) refuses keys others can read
    std::fs::set_permissions(key_path, std::fs::Permissions::from_mode(0o600))?;
    std::fs::write(
        key_path.with_extension("pub"),
        private_key.public_key().to_openssh()?,
    )?;
    Ok(())
}

/// Represents an SSH session to the SSH server of a running VM.
pub struct SshConnection {
    pub username: String,
    pub private_key: PathBuf,
    pub port: u16,
    pub session: ssh2::Session,
    pub os: OsCategory,
}

impl SshConnection {
    pub fn new(
        username: &str,
        private_key: &Path,
        port: u16,
        os: OsCategory,
    ) -> Result<SshConnection> {
        info!(username, port, "Waiting for SSH");
        let deadline = Instant::now() + SSH_WAIT;
        Ok(loop {
            debug!("Trying SSH: {}@localhost:{}", username, port);

            match Self::connect(username, private_key, port) {
                Ok(session) => {
                    break SshConnection {
                        username: username.to_string(),
                        private_key: private_key.to_path_buf(),
                        port,
                        os,
                        session,
                    };
                }
                Err(error) => {
                    debug!("{}", error);
                    if Instant::now() >= deadline {
                        bail!(
                            "No SSH connection to {username}@localhost:{port} after {}s \
                             (last error: {error}); check the VM's screen and serial console",
                            SSH_WAIT.as_secs()
                        );
                    }
                }
            };

            std::thread::sleep(Duration::from_secs(5));
        })
    }

    fn connect(username: &str, private_key: &Path, port: u16) -> Result<Session> {
        let mut session = ssh2::Session::new()?;
        session.set_tcp_stream(TcpStream::connect(format!("127.0.0.1:{port}"))?);

        // QEMU's port forward accepts connections whether or not anything in
        // the guest listens, so don't wait long for a banner that may never
        // come.
        session.set_timeout(HANDSHAKE_TIMEOUT_MS);
        session.handshake()?;
        session.userauth_pubkey_file(username, None, private_key, None)?;
        session.set_timeout(0);
        debug!("Established SSH connection");
        Ok(session)
    }

    /// Download a file from the VM.
    pub fn download(&self, path: &str) -> Result<Vec<u8>> {
        debug!(path, "Downloading file with scp");
        let (mut channel, stat) = self.session.scp_recv(Path::new(path))?;

        let mut contents = Vec::with_capacity(stat.size().try_into()?);
        (&mut channel)
            .take(stat.size())
            .read_to_end(&mut contents)?;
        if contents.len() as u64 != stat.size() {
            bail!(
                "short scp read for {path}: expected {} bytes, got {}",
                stat.size(),
                contents.len()
            );
        }

        channel.send_eof()?;
        channel.wait_eof()?;
        channel.close()?;
        channel.wait_close()?;

        Ok(contents)
    }
}

impl GuestConnection for SshConnection {
    fn os(&self) -> OsCategory {
        self.os
    }

    fn upload(&self, source: &[u8], dest: &str) -> Result<()> {
        debug!(bytes = source.len(), dest, "Uploading file with scp");
        let mut channel =
            self.session
                .scp_send(Path::new(dest), 0o700, source.len().try_into()?, None)?;
        std::io::copy(&mut Cursor::new(source), &mut channel)?;

        channel.send_eof()?;
        channel.wait_eof()?;
        channel.close()?;
        channel.wait_close()?;

        Ok(())
    }

    fn exec_direct(
        &mut self,
        cmdline: &str,
        env: &[(&str, &str)],
        capture: bool,
    ) -> Result<(i32, Vec<u8>)> {
        let mut channel = self.session.channel_session()?;

        // Set environment
        for (var, val) in env {
            channel.setenv(var, val)?;
        }

        if capture {
            channel.exec(cmdline)?;
            let mut stdout = Vec::new();
            channel.read_to_end(&mut stdout)?;
            channel.wait_close()?;
            return Ok((channel.exit_status()?, stdout));
        }

        // Log stdout and stderr together. Reading only one would leave the
        // other to fill the channel window and stall the command.
        channel.handle_extended_data(ssh2::ExtendedData::Merge)?;
        channel.exec(cmdline)?;

        let mut stdout = BufReader::new(&mut channel);

        loop {
            let mut line = String::new();
            match stdout.read_line(&mut line) {
                Ok(0) => break,
                // TODO part of some span like goldboot::builder::steps::exe
                Ok(_) => debug!(
                    "(step) {}",
                    line.strip_suffix("\r\n")
                        .or(line.strip_suffix("\n"))
                        .unwrap_or(&line)
                ),
                Err(_) => {
                    // The VM is probably rebooting, wait for SSH to come back up
                    info!("SSH disconnected; waiting for it to come back");
                    std::thread::sleep(Duration::from_secs(10));
                    for _ in 0..5 {
                        match Self::connect(&self.username, &self.private_key, self.port) {
                            Ok(session) => {
                                self.session = session;
                                return Ok((0, Vec::new()));
                            }
                            Err(_) => std::thread::sleep(Duration::from_secs(50)),
                        }
                    }
                    bail!("SSH did not come back in a reasonable amount of time");
                }
            }
        }

        channel.wait_close()?;
        Ok((channel.exit_status()?, Vec::new()))
    }

    fn send_shutdown(self, command: &str) -> Result<()> {
        debug!("Sending shutdown command");
        let mut channel = self.session.channel_session()?;
        channel.exec(command)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_key_is_a_private_ed25519_openssh_pair() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let key_path = load_or_generate_key(&dir.path().join("id_ed25519"))?;

        let private_key = PrivateKey::read_openssh_file(&key_path)?;
        assert_eq!(private_key.algorithm(), Algorithm::Ed25519);
        assert_eq!(
            std::fs::metadata(&key_path)?.permissions().mode() & 0o777,
            0o600
        );
        let public_key = ssh_key::PublicKey::read_openssh_file(&key_path.with_extension("pub"))?;
        assert_eq!(&public_key, private_key.public_key());

        // A second call keeps the existing pair
        load_or_generate_key(&key_path)?;
        assert_eq!(PrivateKey::read_openssh_file(&key_path)?, private_key);
        Ok(())
    }
}
