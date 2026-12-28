use anyhow::{Result, bail};
use ssh_key::{Algorithm, LineEnding, PrivateKey};
use ssh2::Session;
use std::{
    io::{Cursor, Read},
    net::TcpStream,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
};
use tracing::{debug, info};

use super::{
    qemu::{GuestConnection, LineLog, OsCategory, wait_until_back, wait_until_up},
    session::BuildSession,
};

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
    /// The build the VM is for
    pub build: Arc<BuildSession>,
}

impl SshConnection {
    pub fn new(
        username: &str,
        private_key: &Path,
        port: u16,
        os: OsCategory,
        build: Arc<BuildSession>,
    ) -> Result<SshConnection> {
        info!(username, port, "Waiting for SSH");
        let session = wait_until_up(
            &build,
            &format!("No SSH connection to {username}@localhost:{port}"),
            || Self::connect(username, private_key, port),
        )?;
        Ok(SshConnection {
            username: username.to_string(),
            private_key: private_key.to_path_buf(),
            port,
            os,
            session,
            build,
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

        let mut log = LineLog::default();
        let mut buf = [0u8; 4096];
        loop {
            match channel.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => log.push(&buf[..n]),
                Err(_) => {
                    log.flush();
                    self.session = wait_until_back(&self.build, "SSH", || {
                        Self::connect(&self.username, &self.private_key, self.port)
                    })?;
                    return Ok((0, Vec::new()));
                }
            }
        }
        log.flush();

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

    /// Runs the client against an OpenSSH server on this machine. Needs
    /// `sshd` on the PATH, and logs in as the user running the test.
    #[test]
    #[ignore = "runs sshd"]
    fn ssh_round_trip() -> Result<()> {
        use std::{
            process::Command,
            time::{Duration, Instant},
        };

        let dir = tempfile::tempdir()?;
        let key = load_or_generate_key(&dir.path().join("id_ed25519"))?;
        let host_key = load_or_generate_key(&dir.path().join("host_key"))?;
        let user = String::from_utf8(Command::new("id").arg("-un").output()?.stdout)?;

        // sshd only runs when it's started by its full path
        let sshd = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|dir| dir.join("sshd"))
            .find(|path| path.exists())
            .expect("no sshd on the PATH");
        let port = portpicker::pick_unused_port().expect("no free port");

        /// Stops sshd when the test ends, failed assertions included.
        struct Sshd(std::process::Child);
        impl Drop for Sshd {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let _sshd = Sshd(
            Command::new(sshd)
                .args(["-D", "-e", "-f", "/dev/null", "-p", &port.to_string()])
                .args(["-o", "ListenAddress=127.0.0.1", "-o", "PidFile=none"])
                .args(["-o", "StrictModes=no", "-o", "AcceptEnv=GB_*"])
                .arg("-h")
                .arg(&host_key)
                .arg("-o")
                .arg(format!(
                    "AuthorizedKeysFile={}",
                    key.with_extension("pub").display()
                ))
                .stderr(std::process::Stdio::null())
                .spawn()?,
        );

        let mut conn = SshConnection::new(
            user.trim(),
            &key,
            port,
            OsCategory::Linux,
            BuildSession::new(false),
        )?;

        assert_eq!(conn.exec("exit 3")?, 3);
        conn.run("true")?;
        assert!(conn.run("false").is_err());
        assert_eq!(
            conn.exec_capture("echo \"quoted 'out'\"; echo err >&2")?,
            "quoted 'out'"
        );
        assert_eq!(
            conn.exec_env("test \"$GB_TEST\" = 'a b'", vec![("GB_TEST", "a b")])?,
            0
        );
        // Output that isn't UTF-8 doesn't look like a dropped connection
        let start = Instant::now();
        assert_eq!(conn.exec("printf 'caf\\351\\n'; exit 4")?, 4);
        assert!(start.elapsed() < Duration::from_secs(5));

        let file = dir.path().join("file");
        let file = file.to_str().unwrap();
        let content: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
        conn.upload(&content, file)?;
        assert_eq!(conn.download(file)?, content);
        assert_eq!(std::fs::metadata(file)?.permissions().mode() & 0o777, 0o700);
        Ok(())
    }
}
