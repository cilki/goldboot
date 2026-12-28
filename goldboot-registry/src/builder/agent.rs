//! Client of goldboot-agent (`goldboot-agent/agent.c`), which runs commands
//! and transfers files in build VMs that don't have an SSH server yet. It
//! listens behind QEMU's user-mode port forward, so it has no authentication
//! or encryption.

use anyhow::{Result, bail};
use goldboot_image::ImageArch;
use std::{
    collections::HashMap,
    io::{BufReader, BufWriter, Read, Write},
    net::TcpStream,
    sync::Arc,
    time::Duration,
};
use tracing::{debug, info};

use super::{
    qemu::{GuestConnection, LineLog, OsCategory, wait_until_back, wait_until_up},
    session::BuildSession,
};

/// What the agent sends first on every connection.
const GREETING: &[u8; 8] = b"GBAGENT\x01";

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
        OsCategory::FreeBsd => format!("agent-freebsd-{arch}"),
        OsCategory::Linux => format!("agent-linux-{arch}"),
        OsCategory::ReactOs | OsCategory::Windows => format!("agent-windows-{arch}.exe"),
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

/// What starts the agent on Windows, on the agent's drive.
const WINDOWS_LAUNCHER: &str = "goldboot-agent.cmd";

/// The agent for the given platform alone, with what starts it, by file name:
/// for a drive without room for every platform's.
pub fn files(os: OsCategory, arch: ImageArch) -> Result<HashMap<String, Vec<u8>>> {
    let image = image(os, arch)?;
    let fs = fatfs::FileSystem::new(std::io::Cursor::new(image), fatfs::FsOptions::new())?;
    let read = |name: &str| -> Result<Vec<u8>> {
        let mut content = Vec::new();
        fs.root_dir().open_file(name)?.read_to_end(&mut content)?;
        Ok(content)
    };

    let binary = binary_name(os, arch);
    let mut files = HashMap::from([(binary.clone(), read(&binary)?)]);
    if matches!(os, OsCategory::ReactOs | OsCategory::Windows) {
        files.insert(WINDOWS_LAUNCHER.to_string(), read(WINDOWS_LAUNCHER)?);
    }
    Ok(files)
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

/// The agent in a running VM, reached through a forwarded port.
pub struct AgentConnection {
    pub port: u16,
    pub os: OsCategory,
    /// The build the VM is for
    pub build: Arc<BuildSession>,
}

impl AgentConnection {
    /// Wait for the agent to answer on the given host port.
    pub fn new(port: u16, os: OsCategory, build: Arc<BuildSession>) -> Result<AgentConnection> {
        info!(port, "Waiting for the agent");
        wait_until_up(
            &build,
            &format!("No answer from the agent at localhost:{port}"),
            || Self::connect(port),
        )?;
        debug!("Agent is up");
        Ok(AgentConnection { port, os, build })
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

    /// Read a file from the VM.
    pub fn download(&self, path: &str) -> Result<Vec<u8>> {
        debug!(path, "Downloading file from the agent");
        let mut reply = self.request(Request::new(b'g').string(path)?)?;
        reply.expect(b'd', &format!("Failed to download {path}"))?;
        let size = reply.u64()?;
        Ok(reply.bytes(size)?)
    }
}

impl GuestConnection for AgentConnection {
    fn os(&self) -> OsCategory {
        self.os
    }

    fn upload(&self, source: &[u8], dest: &str) -> Result<()> {
        debug!(bytes = source.len(), dest, "Uploading file to the agent");
        let request = Request::new(b'p')
            .string(dest)?
            .u32(0o700)
            .u64(source.len().try_into()?)
            .bytes(source);
        self.request(request)?
            .expect(b'k', &format!("Failed to upload {dest}"))
    }

    fn exec_direct(
        &mut self,
        cmdline: &str,
        env: &[(&str, &str)],
        capture: bool,
    ) -> Result<(i32, Vec<u8>)> {
        let mut reply = self.request(Self::exec_request(cmdline, env)?)?;
        let mut stdout_log = LineLog::default();
        let mut stderr_log = LineLog::default();
        let mut stdout = Vec::new();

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
                Ok(Frame::Stdout(data)) if capture => stdout.extend_from_slice(&data),
                Ok(Frame::Stdout(data)) => stdout_log.push(&data),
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
                    wait_until_back(&self.build, "The agent", || Self::connect(self.port))?;
                    return Ok((0, Vec::new()));
                }
            }
        };
        stdout_log.flush();
        stderr_log.flush();

        Ok((exit, stdout))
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
    use std::time::Instant;

    #[test]
    fn binary_names() {
        assert_eq!(
            binary_name(OsCategory::Linux, ImageArch::Amd64),
            "agent-linux-amd64"
        );
        assert_eq!(
            binary_name(OsCategory::FreeBsd, ImageArch::Arm64),
            "agent-freebsd-arm64"
        );
        assert_eq!(
            binary_name(OsCategory::Windows, ImageArch::Arm64),
            "agent-windows-arm64.exe"
        );
        assert_eq!(
            binary_name(OsCategory::ReactOs, ImageArch::I386),
            "agent-windows-i386.exe"
        );
    }

    #[test]
    fn one_platform_fits_on_a_floppy() -> Result<()> {
        let files = files(OsCategory::ReactOs, ImageArch::I386)?;
        let mut names: Vec<&str> = files.keys().map(String::as_str).collect();
        names.sort();
        assert_eq!(names, ["agent-windows-i386.exe", WINDOWS_LAUNCHER]);
        assert!(files["agent-windows-i386.exe"].starts_with(b"MZ"));
        assert!(files.values().map(Vec::len).sum::<usize>() < 1_000_000);

        let files = files_of(OsCategory::Linux, ImageArch::Amd64)?;
        assert_eq!(files, ["agent-linux-amd64"]);
        Ok(())
    }

    fn files_of(os: OsCategory, arch: ImageArch) -> Result<Vec<String>> {
        Ok(files(os, arch)?.into_keys().collect())
    }

    #[test]
    fn image_is_fat16_with_the_launcher() -> Result<()> {
        let mut image = Vec::new();
        flate2::read::GzDecoder::new(AGENT_IMAGE_GZ).read_to_end(&mut image)?;
        let fs = fatfs::FileSystem::new(std::io::Cursor::new(image), fatfs::FsOptions::new())?;
        assert_eq!(fs.fat_type(), fatfs::FatType::Fat16);

        let mut start = String::new();
        fs.root_dir()
            .open_file(WINDOWS_LAUNCHER)?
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
            let mut conn = AgentConnection::new(port, OsCategory::Linux, BuildSession::new(false))?;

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

            conn.upload_run(
                b"#!/bin/sh\ntest \"$GB_CODE\" = 0\n",
                vec![("GB_CODE", "0")],
            )?;
            let error = conn
                .upload_run(b"#!/bin/sh\nexit $GB_CODE\n", vec![("GB_CODE", "7")])
                .unwrap_err();
            assert!(error.to_string().contains("code 7"), "{error}");
            Ok(())
        })();
        child.kill()?;
        child.wait()?;
        result
    }
}
