//! Client of goldboot-agent (`goldboot-agent/agent.c`), which runs commands
//! and transfers files in build VMs that don't have an SSH server yet. It
//! listens behind QEMU's user-mode port forward, so it has no authentication
//! or encryption.

use anyhow::{Result, bail};
use goldboot_image::ImageArch;
use std::{
    io::{BufReader, BufWriter, Read, Write},
    net::TcpStream,
    time::{Duration, Instant},
};
use tracing::{debug, info};

use super::qemu::{GuestConnection, OsCategory};

/// What the agent sends first on every connection.
const GREETING: &[u8; 8] = b"GBAGENT\x01";

/// How long to keep trying to reach the agent.
const AGENT_WAIT: Duration = Duration::from_secs(600);

/// How long one connection waits for the greeting. QEMU's port forward
/// accepts connections whether or not anything in the guest listens.
const GREETING_TIMEOUT: Duration = Duration::from_secs(15);

/// Built into the registry by `build.rs`
const AGENT_IMAGE_GZ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/agent.img.gz"));
const AGENT_BINARIES: &[&str] = include!(concat!(env!("OUT_DIR"), "/agent_binaries.rs"));

/// Name of the agent's binary for the given platform on the agent's drive.
pub fn binary_name(os: OsCategory, arch: ImageArch) -> String {
    let arch = arch.to_string().to_lowercase();
    match os {
        OsCategory::Darwin => format!("agent-darwin-{arch}"),
        OsCategory::Linux => format!("agent-linux-{arch}"),
        OsCategory::Windows => format!("agent-windows-{arch}.exe"),
    }
}

/// The FAT16 image with the agent for every platform, failing when it
/// doesn't hold one for the given platform.
pub fn image(os: OsCategory, arch: ImageArch) -> Result<Vec<u8>> {
    let binary = binary_name(os, arch);
    if !AGENT_BINARIES.contains(&binary.as_str()) {
        bail!(
            "This registry was built without goldboot-agent for this platform ({binary}); \
             build it into goldboot-registry/assets/agent (see goldboot-agent/README.md)"
        );
    }

    let mut image = Vec::new();
    flate2::read::GzDecoder::new(AGENT_IMAGE_GZ).read_to_end(&mut image)?;
    Ok(image)
}

/// Writes one request.
struct Request(Vec<u8>);

impl Request {
    fn new(op: u8) -> Self {
        Self(vec![op])
    }

    fn u32(mut self, value: u32) -> Self {
        self.0.extend_from_slice(&value.to_be_bytes());
        self
    }

    fn u64(mut self, value: u64) -> Self {
        self.0.extend_from_slice(&value.to_be_bytes());
        self
    }

    fn string(self, value: &str) -> Result<Self> {
        Ok(self.u32(value.len().try_into()?).bytes(value.as_bytes()))
    }

    fn bytes(mut self, value: &[u8]) -> Self {
        self.0.extend_from_slice(value);
        self
    }
}

/// Reads the frames of a reply.
struct Reply(BufReader<TcpStream>);

impl Reply {
    fn tag(&mut self) -> std::io::Result<u8> {
        let mut tag = [0u8; 1];
        self.0.read_exact(&mut tag)?;
        Ok(tag[0])
    }

    fn u32(&mut self) -> std::io::Result<u32> {
        let mut value = [0u8; 4];
        self.0.read_exact(&mut value)?;
        Ok(u32::from_be_bytes(value))
    }

    fn u64(&mut self) -> std::io::Result<u64> {
        let mut value = [0u8; 8];
        self.0.read_exact(&mut value)?;
        Ok(u64::from_be_bytes(value))
    }

    fn bytes(&mut self, len: u64) -> std::io::Result<Vec<u8>> {
        let mut value = Vec::new();
        (&mut self.0).take(len).read_to_end(&mut value)?;
        if value.len() as u64 != len {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        Ok(value)
    }

    fn string(&mut self) -> std::io::Result<Vec<u8>> {
        let len = self.u32()?;
        self.bytes(len.into())
    }

    /// Fail on an error frame or a tag other than the expected one.
    fn expect(&mut self, expected: u8, what: &str) -> Result<()> {
        match self.tag()? {
            tag if tag == expected => Ok(()),
            b'f' => bail!("{what}: {}", String::from_utf8_lossy(&self.string()?)),
            tag => bail!("{what}: unexpected reply {tag:#x} from the agent"),
        }
    }
}

/// Splits output into lines for the log.
#[derive(Default)]
struct LineLog(Vec<u8>);

impl LineLog {
    fn push(&mut self, data: &[u8]) {
        self.0.extend_from_slice(data);
        while let Some(end) = self.0.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.0.drain(..=end).collect();
            Self::log(&line);
        }
    }

    fn flush(&mut self) {
        if !self.0.is_empty() {
            Self::log(&std::mem::take(&mut self.0));
        }
    }

    fn log(line: &[u8]) {
        let line = String::from_utf8_lossy(line);
        // TODO part of some span like goldboot::builder::steps::exe
        debug!("(step) {}", line.trim_end_matches(['\r', '\n']));
    }
}

/// How a command's output is handled.
enum Output {
    /// Log stdout and stderr
    Log,
    /// Keep stdout, log stderr
    Capture(Vec<u8>),
}

/// The agent in a running VM, reached through a forwarded port.
pub struct AgentConnection {
    pub port: u16,
    pub os: OsCategory,
}

impl AgentConnection {
    /// Wait for the agent to answer on the given host port.
    pub fn new(port: u16, os: OsCategory) -> Result<AgentConnection> {
        info!(port, "Waiting for the agent");
        let deadline = Instant::now() + AGENT_WAIT;
        loop {
            debug!("Trying the agent at localhost:{port}");
            match Self::connect(port) {
                Ok(_) => {
                    debug!("Agent is up");
                    return Ok(AgentConnection { port, os });
                }
                Err(error) => {
                    debug!("{}", error);
                    if Instant::now() >= deadline {
                        bail!(
                            "No answer from the agent at localhost:{port} after {}s \
                             (last error: {error}); check the VM's screen and serial console",
                            AGENT_WAIT.as_secs()
                        );
                    }
                }
            }
            std::thread::sleep(Duration::from_secs(5));
        }
    }

    /// Open a connection and wait for the agent's greeting.
    fn connect(port: u16) -> Result<TcpStream> {
        let stream = TcpStream::connect(("127.0.0.1", port))?;
        stream.set_read_timeout(Some(GREETING_TIMEOUT))?;
        let mut greeting = [0u8; 8];
        (&stream).read_exact(&mut greeting)?;
        if &greeting != GREETING {
            bail!("Something other than goldboot-agent answered: {greeting:?}");
        }
        stream.set_read_timeout(None)?;
        Ok(stream)
    }

    /// Send a request and return its reply.
    fn request(&self, request: Request) -> Result<Reply> {
        let stream = Self::connect(self.port)?;
        let mut writer = BufWriter::new(&stream);
        writer.write_all(&request.0)?;
        writer.flush()?;
        drop(writer);
        Ok(Reply(BufReader::new(stream)))
    }

    fn exec_request(cmdline: &str, env: &[(&str, &str)]) -> Result<Request> {
        let mut request = Request::new(b'x').u32(env.len().try_into()?);
        for (var, val) in env {
            request = request.string(var)?.string(val)?;
        }
        request.string(cmdline)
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

    /// Write a file in the VM, executable by its owner on Unix.
    pub fn upload(&self, source: &[u8], dest: &str) -> Result<()> {
        debug!(bytes = source.len(), dest, "Uploading file to the agent");
        let request = Request::new(b'p')
            .string(dest)?
            .u32(0o700)
            .u64(source.len().try_into()?)
            .bytes(source);
        self.request(request)?
            .expect(b'k', &format!("Failed to upload {dest}"))
    }

    /// Read a file from the VM.
    pub fn download(&self, path: &str) -> Result<Vec<u8>> {
        debug!(path, "Downloading file from the agent");
        let mut reply = self.request(Request::new(b'g').string(path)?)?;
        reply.expect(b'd', &format!("Failed to download {path}"))?;
        let size = reply.u64()?;
        Ok(reply.bytes(size)?)
    }

    /// Run a command on the VM and return its trimmed stdout. Unlike
    /// [`Self::exec`], a non-zero exit code is an error.
    pub fn exec_capture(&mut self, cmdline: &str) -> Result<String> {
        debug!(
            cmdline,
            "Executing command with the agent (capturing stdout)"
        );

        let script = self.windows_script(cmdline, &[])?;
        let result = self.run_command(
            script.as_deref().unwrap_or(cmdline),
            &[],
            Output::Capture(Vec::new()),
        );
        self.remove_windows_script(script);

        let (exit, stdout) = result?;
        if exit != 0 {
            bail!("command '{cmdline}' exited with code {exit}");
        }
        Ok(String::from_utf8_lossy(&stdout).trim().to_string())
    }

    /// On Windows, write the command to a batch file on the VM and return
    /// the command that runs it. The builders' commands are written for
    /// batch files, where `%` and quotes follow different rules than on a
    /// command line, and the file sets the environment.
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

        let path = format!(r"C:\Windows\Temp\gb_{id}.cmd");
        self.upload(script.as_bytes(), &path)?;
        Ok(Some(path))
    }

    fn remove_windows_script(&self, script: Option<String>) {
        if let Some(script) = script {
            let _ = self.run_command(&format!("del {script}"), &[], Output::Log);
        }
    }

    /// Run a command on the VM with the given environment.
    pub fn exec_env(&mut self, cmdline: &str, env: Vec<(&str, &str)>) -> Result<i32> {
        debug!(cmdline, environment = ?env, "Executing command with the agent");

        let script = self.windows_script(cmdline, &env)?;
        let result = match &script {
            Some(script) => self.run_command(script, &[], Output::Log),
            None => self.run_command(cmdline, &env, Output::Log),
        };
        self.remove_windows_script(script);

        let (exit, _) = result?;
        debug!("Exit code: {}", exit);
        Ok(exit)
    }

    fn run_command(
        &self,
        cmdline: &str,
        env: &[(&str, &str)],
        mut output: Output,
    ) -> Result<(i32, Vec<u8>)> {
        let mut reply = self.request(Self::exec_request(cmdline, env)?)?;
        let mut stdout_log = LineLog::default();
        let mut stderr_log = LineLog::default();

        enum Frame {
            Stdout(Vec<u8>),
            Stderr(Vec<u8>),
            Exit(i32),
            Failed(Vec<u8>),
            Unexpected(u8),
        }
        let mut next_frame = || -> std::io::Result<Frame> {
            Ok(match reply.tag()? {
                b'o' => Frame::Stdout(reply.string()?),
                b'e' => Frame::Stderr(reply.string()?),
                b'x' => Frame::Exit(reply.u32()? as i32),
                b'f' => Frame::Failed(reply.string()?),
                tag => Frame::Unexpected(tag),
            })
        };

        let exit = loop {
            match next_frame() {
                Ok(Frame::Stdout(data)) => match &mut output {
                    Output::Log => stdout_log.push(&data),
                    Output::Capture(stdout) => stdout.extend_from_slice(&data),
                },
                Ok(Frame::Stderr(data)) => stderr_log.push(&data),
                Ok(Frame::Exit(exit)) => break exit,
                Ok(Frame::Failed(message)) => bail!(
                    "The agent couldn't run '{cmdline}': {}",
                    String::from_utf8_lossy(&message)
                ),
                Ok(Frame::Unexpected(tag)) => bail!("Unexpected reply {tag:#x} from the agent"),
                Err(_) => {
                    stdout_log.flush();
                    stderr_log.flush();
                    self.wait_after_disconnect()?;
                    return Ok((0, Vec::new()));
                }
            }
        };
        stdout_log.flush();
        stderr_log.flush();

        Ok((
            exit,
            match output {
                Output::Log => Vec::new(),
                Output::Capture(stdout) => stdout,
            },
        ))
    }

    /// The connection dropped while a command ran, so the VM is probably
    /// rebooting; wait for the agent to come back up.
    fn wait_after_disconnect(&self) -> Result<()> {
        info!("Agent disconnected; waiting for it to come back");
        std::thread::sleep(Duration::from_secs(10));
        for _ in 0..5 {
            match Self::connect(self.port) {
                Ok(_) => return Ok(()),
                Err(_) => std::thread::sleep(Duration::from_secs(50)),
            }
        }
        bail!("The agent did not come back in a reasonable amount of time");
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

impl GuestConnection for AgentConnection {
    fn os(&self) -> OsCategory {
        self.os
    }

    fn exec(&mut self, cmdline: &str) -> Result<i32> {
        AgentConnection::exec(self, cmdline)
    }

    fn send_shutdown(self, command: &str) -> Result<()> {
        debug!("Sending shutdown command");
        let mut reply = self.request(Self::exec_request(command, &[])?)?;
        // The VM may go down before the command finishes, so only give the
        // agent a moment to start it before hanging up
        reply
            .0
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(5)))?;
        let _ = reply.tag();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_names() {
        assert_eq!(
            binary_name(OsCategory::Linux, ImageArch::Amd64),
            "agent-linux-amd64"
        );
        assert_eq!(
            binary_name(OsCategory::Windows, ImageArch::Arm64),
            "agent-windows-arm64.exe"
        );
    }

    #[test]
    fn image_is_fat16_with_the_launcher() -> Result<()> {
        let mut image = Vec::new();
        flate2::read::GzDecoder::new(AGENT_IMAGE_GZ).read_to_end(&mut image)?;
        let fs = fatfs::FileSystem::new(std::io::Cursor::new(image), fatfs::FsOptions::new())?;
        assert_eq!(fs.fat_type(), fatfs::FatType::Fat16);

        let mut start = String::new();
        fs.root_dir()
            .open_file("goldboot-agent.cmd")?
            .read_to_string(&mut start)?;
        assert!(start.contains("\r\n"));
        assert!(start.contains(&format!("localport={}", super::super::qemu::AGENT_PORT)));
        assert!(start.contains(&format!(" {}\r\n", super::super::qemu::AGENT_PORT)));
        assert!(start.contains(&format!(
            "{}> COM1",
            super::super::qemu::WINDOWS_AGENT_READY
        )));

        for binary in AGENT_BINARIES {
            fs.root_dir().open_file(binary)?;
        }
        Ok(())
    }

    /// Runs the agent built from source against the client. Needs a C
    /// compiler (`cc`).
    #[test]
    #[ignore = "builds goldboot-agent with cc"]
    fn agent_round_trip() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let agent = dir.path().join("agent");
        let status = std::process::Command::new("cc")
            .arg("-O2")
            .arg("-o")
            .arg(&agent)
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../goldboot-agent/agent.c"
            ))
            .status()?;
        assert!(status.success());

        let port = portpicker::pick_unused_port().expect("no free port");
        let mut child = std::process::Command::new(&agent)
            .arg(port.to_string())
            .spawn()?;
        let result = (|| -> Result<()> {
            let mut conn = AgentConnection::new(port, OsCategory::Linux)?;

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
            // Doesn't wait for what a command leaves running in the
            // background with its output
            let start = Instant::now();
            assert_eq!(conn.exec("sleep 30 & echo started")?, 0);
            assert!(start.elapsed() < Duration::from_secs(10));
            // stdin is empty
            assert_eq!(conn.exec_capture("cat")?, "");

            let file = dir.path().join("file");
            let file = file.to_str().unwrap();
            let content: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
            conn.upload(&content, file)?;
            assert_eq!(conn.download(file)?, content);
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(file)?.permissions().mode() & 0o777, 0o700);
            assert!(conn.download("/nonexistent").is_err());
            assert!(conn.upload(b"", "/nonexistent/file").is_err());

            assert_eq!(
                conn.upload_exec(b"#!/bin/sh\nexit $GB_CODE\n", vec![("GB_CODE", "7")])?,
                7
            );
            Ok(())
        })();
        child.kill()?;
        child.wait()?;
        result
    }
}
