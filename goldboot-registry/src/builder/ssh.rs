use anyhow::{Result, bail};
use goldboot_image::ImageArch;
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

use super::qemu::OsCategory;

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

/// Download and extract sshdog.
pub fn download_sshdog(arch: ImageArch, os_category: OsCategory) -> Result<Vec<u8>> {
    // TODO embed binaries?
    let url = format!(
        "https://github.com/fossable/sshdog/releases/download/v0.2.1/sshdog_0.2.1_{}_{}.tar.gz",
        os_category, arch,
    )
    .to_lowercase();

    debug!(url, "Downloading sshdog");
    let response = reqwest::blocking::get(url)?;
    if !response.status().is_success() {
        bail!("Failed to download");
    }
    let uncompressed = flate2::read::GzDecoder::new(response);
    let mut archive = tar::Archive::new(uncompressed);

    for entry in archive.entries()? {
        let mut entry = entry?;

        if entry.path()?.file_stem().unwrap().to_string_lossy() == "sshdog" {
            let mut content = Vec::new();
            entry.read_to_end(&mut content)?;
            return Ok(content);
        }
    }

    bail!("Executable not found in archive");
}

/// Represents an SSH session to a running VM.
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

    /// Send the shutdown command to the VM. Builders shut down through
    /// [`QemuProcess::shutdown`](super::qemu::QemuProcess::shutdown), which
    /// also wipes free space and takes the final screenshot first.
    pub fn send_shutdown(self, command: &str) -> Result<()> {
        debug!("Sending shutdown command");
        let mut channel = self.session.channel_session()?;
        channel.exec(command)?;
        Ok(())
    }

    /// Wipe free space which reduces final image size.
    pub fn wipe_free(&mut self) -> Result<()> {
        debug!("Wiping free space");

        match self.os {
            OsCategory::Darwin => todo!(),
            OsCategory::Linux => {
                self.exec("sh -c 'cat /dev/zero >/zero 2>/dev/null; rm -f /zero'")?;
            }
            // Windows has no quick way to zero free space (cipher /w makes
            // three passes), so leave it be
            OsCategory::Windows => {}
        };
        Ok(())
    }

    pub fn upload_exec(&mut self, source: &[u8], env: Vec<(&str, &str)>) -> Result<i32> {
        let id = super::random_name();
        let path = format!("/tmp/gb_{id}");

        self.upload(source, &path)?;
        let exit = self.exec_env(&path, env)?;

        // Attempt to cleanup, but don't fail if we can't
        _ = self.exec(&format!("rm -f {path}"));
        Ok(exit)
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

    /// Run a command on the VM and return its trimmed stdout. Unlike
    /// [`Self::exec`], a non-zero exit code is an error.
    pub fn exec_capture(&mut self, cmdline: &str) -> Result<String> {
        debug!(cmdline, "Executing command over ssh (capturing stdout)");

        let script = self.windows_script(cmdline, &[])?;
        let result = (|| {
            let mut channel = self.session.channel_session()?;
            channel.exec(script.as_deref().unwrap_or(cmdline))?;

            let mut stdout = String::new();
            channel.read_to_string(&mut stdout)?;

            channel.wait_close()?;
            let exit = channel.exit_status()?;
            if exit != 0 {
                bail!("command '{cmdline}' exited with code {exit}");
            }
            Ok(stdout.trim().to_string())
        })();
        self.remove_windows_script(script);
        result
    }

    /// On Windows, write the command to a batch file on the VM and return
    /// the command that runs it. sshdog hands commands to `cmd.exe` through
    /// Go's argument quoting, which escapes double quotes in a way cmd.exe
    /// doesn't understand, and it replaces the whole environment with
    /// whatever variables the client sets. A script sidesteps both.
    fn windows_script(&self, cmdline: &str, env: &[(&str, &str)]) -> Result<Option<String>> {
        if !matches!(self.os, OsCategory::Windows) {
            return Ok(None);
        }

        let id = super::random_name();
        let mut script = String::from("@echo off\r\n");
        for (var, val) in env {
            script.push_str(&format!("set \"{var}={val}\"\r\n"));
        }
        script.push_str(cmdline);
        script.push_str("\r\nexit /b %errorlevel%\r\n");

        // scp paths go through sshdog's shell-style parsing, which would eat
        // backslashes
        self.upload(script.as_bytes(), &format!("C:/Windows/Temp/gb_{id}.cmd"))?;
        Ok(Some(format!(r"C:\Windows\Temp\gb_{id}.cmd")))
    }

    fn remove_windows_script(&self, script: Option<String>) {
        if let Some(script) = script {
            if let Ok(mut channel) = self.session.channel_session() {
                let _ = channel.exec(&format!("del {script}"));
                let _ = channel.wait_close();
            }
        }
    }

    pub fn upload(&self, source: &[u8], dest: &str) -> Result<()> {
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

    /// Run a command on the VM with the given environment.
    pub fn exec_env(&mut self, cmdline: &str, env: Vec<(&str, &str)>) -> Result<i32> {
        debug!(cmdline, environment = ?env, "Executing command over ssh");

        let script = self.windows_script(cmdline, &env)?;
        let result = match &script {
            Some(script) => self.exec_channel(script, Vec::new()),
            None => self.exec_channel(cmdline, env),
        };
        self.remove_windows_script(script);
        result
    }

    fn exec_channel(&mut self, cmdline: &str, env: Vec<(&str, &str)>) -> Result<i32> {
        let mut channel = self.session.channel_session()?;

        // Set environment
        for (var, val) in env {
            channel.setenv(var, val)?;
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
                                return Ok(0);
                            }
                            Err(_) => std::thread::sleep(Duration::from_secs(50)),
                        }
                    }
                    bail!("SSH did not come back in a reasonable amount of time");
                }
            }
        }

        channel.wait_close()?;
        let exit = channel.exit_status()?;
        debug!("Exit code: {}", exit);
        Ok(exit)
    }

    /// Run a command on the VM and return its exit code.
    pub fn exec(&mut self, cmdline: &str) -> Result<i32> {
        self.exec_env(cmdline, Vec::new())
    }

    /// Run a command on the VM, failing if it exits with a nonzero code.
    pub fn run(&mut self, cmdline: &str) -> Result<()> {
        match self.exec(cmdline)? {
            0 => Ok(()),
            code => bail!("command '{cmdline}' exited with code {code}"),
        }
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
