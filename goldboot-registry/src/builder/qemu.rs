use crate::{
    builder::{
        Builder,
        agent::AgentConnection,
        ovmf::Firmware,
        serial::SerialConnection,
        session::{BuildSession, VmHandle},
        ssh::SshConnection,
        vnc::VncConnection,
    },
    cpu::{self, CpuSampler},
    enter,
    isos::IsoLibrary,
    wait_text_serial,
};
use anyhow::{Context, Result, anyhow, bail};
use goldboot::registry::protocol::IsoRef;
use goldboot_image::{
    ImageArch,
    qcow::{Qcow3, qemu_img},
};
use nix::{
    sys::{
        prctl::set_pdeathsig,
        signal::Signal,
        wait::{Id, WaitPidFlag, WaitStatus, waitid},
    },
    unistd::Pid,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{self, BufRead, BufReader, Write},
    os::unix::{net::UnixStream, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use strum::Display;
use tracing::{debug, info, trace, warn};

use super::{options::iso::Iso, resources::VmResources, sources::SourceCache};

#[derive(Display, Clone, Copy)]
pub enum OsCategory {
    Darwin,
    FreeBsd,
    Linux,
    /// Runs Windows programs (goldboot-agent's included) on the hardware of
    /// the Windows XP era
    ReactOs,
    Windows,
}

impl OsCategory {
    /// Convert to String representation for use in a Github release asset
    pub fn as_github_string(&self) -> String {
        match self {
            OsCategory::Darwin => "apple",
            OsCategory::FreeBsd => "freebsd",
            OsCategory::Linux => "linux",
            OsCategory::ReactOs => "reactos",
            OsCategory::Windows => "windows",
        }
        .to_string()
    }
}

impl OsCategory {
    /// The category of an OS by its name, as recorded in an image's element
    /// headers (e.g. `Windows11`).
    pub fn from_os_name(os: &str) -> Self {
        if os.starts_with("Windows") {
            OsCategory::Windows
        } else if os.starts_with("ReactOs") {
            OsCategory::ReactOs
        } else if os.starts_with("FreeBsd") {
            OsCategory::FreeBsd
        } else {
            OsCategory::Linux
        }
    }
}

/// Supported VM hardware acceleration.
#[derive(Clone, Copy)]
pub enum Accel {
    /// "Kernel VM" which requires Intel VT or AMD-V
    Kvm,
    /// Basically means no acceleration
    Tcg,
}

impl std::fmt::Display for Accel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match &self {
                Accel::Tcg => "tcg",
                Accel::Kvm => "kvm",
            }
        )
    }
}

/// How a drive is attached to a VM. A guest needs a driver for the bus as
/// well as for the drive's filesystem.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriveBus {
    /// virtio-blk: Linux (2.6.25 and newer) and the BSDs. Windows and macOS
    /// have no driver for it.
    Virtio,
    /// USB mass storage on a USB 3 (xHCI) controller: Windows 8 and newer,
    /// Linux, macOS.
    UsbXhci,
    /// USB mass storage on a USB 2 (EHCI) controller, for guests without an
    /// xHCI driver (e.g. Windows 7 and older).
    UsbEhci,
    /// An IDE hard disk, which nearly every x86 OS can read, DOS included.
    /// Only x86 VMs have an IDE controller, and QEMU can't make an IDE hard
    /// disk read-only.
    Ide,
    /// A floppy disk, for x86 guests that only give a hard disk a drive
    /// letter when it has a partition table, which the agent's drive doesn't
    /// (e.g. ReactOS). It only has room for the agent of the VM's platform.
    Floppy,
}

impl DriveBus {
    /// The bus a drive is attached on unless a builder chooses another.
    pub fn default_for(os: OsCategory) -> Self {
        match os {
            // Windows has no virtio drivers out of the box
            OsCategory::Windows => DriveBus::UsbXhci,
            OsCategory::ReactOs => DriveBus::Floppy,
            OsCategory::Darwin | OsCategory::FreeBsd | OsCategory::Linux => DriveBus::Virtio,
        }
    }
}

/// How the disk an image is built on (or booted from) is attached to its VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskBus {
    Virtio,
    Nvme,
    /// For an OS with drivers for neither. Only x86 VMs have the controller.
    Ide,
}

impl DiskBus {
    /// The bus for an OS by its name, as recorded in an image's element
    /// headers (e.g. `Windows11`).
    pub fn for_os(os: &str) -> Self {
        match OsCategory::from_os_name(os) {
            // No virtio drivers out of the box, but NVMe ones
            OsCategory::Windows => DiskBus::Nvme,
            OsCategory::ReactOs => DiskBus::Ide,
            // The initrd only has the drivers its configuration asks for and
            // a default set, which has NVMe but not virtio. A configuration
            // written for real hardware would never find a virtio disk.
            _ if os == "NixOs" => DiskBus::Nvme,
            // Doesn't find a virtio disk
            _ if os == "Haiku" => DiskBus::Nvme,
            _ => DiskBus::Virtio,
        }
    }
}

/// Detect the best acceleration type for the current hardware. The kernel
/// only provides `/dev/kvm` where the CPU can virtualize, whatever its
/// architecture.
pub fn detect_accel() -> Accel {
    let kvm = std::env::var("CI").is_err()
        && OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .is_ok();
    if kvm { Accel::Kvm } else { Accel::Tcg }
}

/// The device of the VM's serial console in a Linux guest.
pub fn serial_tty(arch: ImageArch) -> &'static str {
    match arch {
        ImageArch::Arm64 => "/dev/ttyAMA0",
        _ => "/dev/ttyS0",
    }
}

/// The acceleration a VM of the given architecture gets: none when disabled
/// or when it can't work because the guest is another architecture.
pub fn select_accel(arch: ImageArch, no_accel: bool) -> Accel {
    let native = match arch {
        ImageArch::I386 => matches!(std::env::consts::ARCH, "x86" | "x86_64"),
        _ => arch.gnu_name() == std::env::consts::ARCH,
    };
    if no_accel || !native {
        Accel::Tcg
    } else {
        detect_accel()
    }
}

/// Command line that starts goldboot-agent on a Windows guest from the drive
/// attached by [`QemuBuilder::prepare_agent`], whatever letter the drive got.
pub const WINDOWS_START_AGENT: &str = r"cmd /c for %d in (D E F G H I J K L M N O P Q R S T U V W X Y Z) do @if exist %d:\goldboot-agent.cmd call %d:\goldboot-agent.cmd";

/// What a guest that starts goldboot-agent without a shell writes to the serial
/// console once it's up. On Windows, `goldboot-agent.cmd` on the agent's drive
/// writes it, elsewhere [`agent_drop_in`].
pub const AGENT_READY: &str = "goldboot: agent ready";

/// Port goldboot-agent listens on inside the guest. It's fixed so a VM
/// resumed from a checkpoint is still reachable; only the host side of the
/// forward varies. `goldboot-agent.cmd` on the agent's drive uses it too.
pub const AGENT_PORT: u16 = 2222;

/// A connection that runs commands in a build VM: goldboot-agent, or the SSH
/// server of an installed system.
pub trait GuestConnection {
    fn os(&self) -> OsCategory;

    /// Write a file in the VM, executable by its owner on Unix.
    fn upload(&self, source: &[u8], dest: &str) -> Result<()>;

    /// Run a command line as given and return its exit code, logging its
    /// stderr. Its stdout is returned when `capture` is set, and logged
    /// otherwise.
    fn exec_direct(
        &mut self,
        cmdline: &str,
        env: &[(&str, &str)],
        capture: bool,
    ) -> Result<(i32, Vec<u8>)>;

    /// Start the command that shuts the VM down, without waiting for it.
    fn send_shutdown(self, command: &str) -> Result<()>;

    /// Run a command with the given environment. On Windows, it runs from a
    /// batch file: the builders' commands are written for batch files, where
    /// `%` and quotes follow different rules than on a command line, and the
    /// file sets the environment.
    fn exec_script(
        &mut self,
        cmdline: &str,
        env: &[(&str, &str)],
        capture: bool,
    ) -> Result<(i32, Vec<u8>)> {
        if !matches!(self.os(), OsCategory::Windows) {
            return self.exec_direct(cmdline, env, capture);
        }

        let mut script = String::from("@echo off\r\n");
        for (var, val) in env {
            script.push_str(&format!("set \"{var}={val}\"\r\n"));
        }
        script.push_str(cmdline);
        script.push_str("\r\nexit /b %errorlevel%\r\n");

        // scp paths may go through shell-style parsing, which would eat
        // backslashes
        let id = super::random_name();
        self.upload(script.as_bytes(), &format!("C:/Windows/Temp/gb_{id}.cmd"))?;
        let path = format!(r"C:\Windows\Temp\gb_{id}.cmd");
        let result = self.exec_direct(&path, &[], capture);
        let _ = self.exec_direct(&format!("del {path}"), &[], false);
        result
    }

    /// Run a command with the given environment and return its exit code. The
    /// values of the environment aren't logged, because some are passwords.
    fn exec_env(&mut self, cmdline: &str, env: Vec<(&str, &str)>) -> Result<i32> {
        let variables: Vec<&str> = env.iter().map(|(name, _)| *name).collect();
        debug!(cmdline, ?variables, "Executing command");
        let (exit, _) = self.exec_script(cmdline, &env, false)?;
        debug!("Exit code: {}", exit);
        Ok(exit)
    }

    /// Run a command and return its exit code.
    fn exec(&mut self, cmdline: &str) -> Result<i32> {
        self.exec_env(cmdline, Vec::new())
    }

    /// Run a command, failing if it exits with a nonzero code.
    fn run(&mut self, cmdline: &str) -> Result<()> {
        match self.exec(cmdline)? {
            0 => Ok(()),
            code => bail!("command '{cmdline}' exited with code {code}"),
        }
    }

    /// Run a command and return its trimmed stdout. Unlike [`Self::exec`], a
    /// non-zero exit code is an error.
    fn exec_capture(&mut self, cmdline: &str) -> Result<String> {
        debug!(cmdline, "Executing command (capturing stdout)");
        let (exit, stdout) = self.exec_script(cmdline, &[], true)?;
        if exit != 0 {
            bail!("command '{cmdline}' exited with code {exit}");
        }
        Ok(String::from_utf8_lossy(&stdout).trim().to_string())
    }

    /// Upload a script to the VM and run it with the given environment,
    /// failing if it exits with a nonzero code.
    fn upload_run(&mut self, source: &[u8], env: Vec<(&str, &str)>) -> Result<()> {
        let path = format!("/tmp/gb_{}", super::random_name());

        self.upload(source, &path)?;
        let exit = self.exec_env(&path, env)?;

        // Attempt to cleanup, but don't fail if we can't
        _ = self.exec(&format!("rm -f {path}"));
        match exit {
            0 => Ok(()),
            code => bail!("script exited with code {code}"),
        }
    }

    /// Wipe free space which reduces final image size.
    fn wipe_free(&mut self) -> Result<()> {
        debug!("Wiping free space");

        match self.os() {
            OsCategory::Darwin => todo!(),
            OsCategory::FreeBsd | OsCategory::Linux => {
                self.exec("sh -c 'cat /dev/zero >/zero 2>/dev/null; rm -f /zero'")?;
            }
            // Windows has no quick way to zero free space (cipher /w makes
            // three passes), so leave it be
            OsCategory::ReactOs | OsCategory::Windows => {}
        };
        Ok(())
    }
}

/// How long to keep trying to reach a guest that is starting up.
const GUEST_WAIT: Duration = Duration::from_secs(600);

/// Keep trying to connect to a guest until it answers. `failure` begins the
/// error for one that never does, e.g. `No SSH connection to root@localhost:2222`.
/// Gives up as soon as the build is aborted or its VM is gone.
pub(super) fn wait_until_up<T>(
    build: &BuildSession,
    failure: &str,
    mut connect: impl FnMut() -> Result<T>,
) -> Result<T> {
    let deadline = Instant::now() + GUEST_WAIT;
    loop {
        match connect() {
            Ok(connection) => return Ok(connection),
            Err(error) => {
                debug!("{}", error);
                if Instant::now() >= deadline {
                    bail!(
                        "{failure} after {}s (last error: {error}); check the VM's screen and \
                         serial console",
                        GUEST_WAIT.as_secs()
                    );
                }
            }
        }
        build.sleep(Duration::from_secs(5))?;
    }
}

/// A connection dropped while a command ran, so the VM is probably
/// rebooting; reconnect once the guest is back up. `what` names what
/// disconnected, e.g. `SSH`. Gives up as soon as the build is aborted or its VM
/// is gone, which is what drops the connection when QEMU is killed.
pub(super) fn wait_until_back<T>(
    build: &BuildSession,
    what: &str,
    mut connect: impl FnMut() -> Result<T>,
) -> Result<T> {
    build.check_vm()?;
    info!("{what} disconnected; waiting for it to come back");
    build.sleep(Duration::from_secs(10))?;
    for _ in 0..5 {
        match connect() {
            Ok(connection) => return Ok(connection),
            Err(_) => build.sleep(Duration::from_secs(50))?,
        }
    }
    bail!("{what} did not come back in a reasonable amount of time");
}

/// Splits a command's output into lines for the log.
#[derive(Default)]
pub(super) struct LineLog(Vec<u8>);

impl LineLog {
    pub(super) fn push(&mut self, data: &[u8]) {
        self.0.extend_from_slice(data);
        while let Some(end) = self.0.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.0.drain(..=end).collect();
            Self::log(&line);
        }
    }

    /// Log what's left of a last line that didn't end.
    pub(super) fn flush(&mut self) {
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

/// USB controllers (`-device`) and the names of their buses.
const XHCI: (&str, &str) = ("qemu-xhci,id=xhci", "xhci.0");
const EHCI: (&str, &str) = ("usb-ehci,id=ehci", "ehci.0");

/// Wraps a qemu process and provides easy access to VNC and the guest.
pub struct QemuProcess {
    pub process: Child,
    pub tpm_process: Option<Child>,
    /// Host port forwarded to the guest's agent or SSH server
    pub ssh_port: u16,
    pub private_key: PathBuf,
    pub vnc: VncConnection,
    pub arch: ImageArch,
    pub os_category: OsCategory,
    pub qmp_socket: PathBuf,
    /// What QEMU wrote
    log: PathBuf,
    agent_starts_itself: bool,
    watcher_stop: Arc<AtomicBool>,
}

impl Drop for QemuProcess {
    fn drop(&mut self) {
        self.watcher_stop.store(true, Ordering::Relaxed);
        let cpu_time = cpu::cpu_time(self.process.id()).unwrap_or_default();

        // The build is ending early, unless `shutdown_wait` is what drops
        // this. Keep why the VM is gone, or the last screen of one that's
        // still up, because it usually shows why.
        if let Some(gone) = self.vnc.session.vm_gone() {
            self.vnc.session.set_vm_error(gone);
        } else if matches!(self.process.try_wait(), Ok(None)) {
            self.vnc.save_last_screen();
        }
        self.vnc.session.detach_vm(cpu_time);

        // The registry outlives its builds, so reap the children as well as
        // killing them.
        debug!("Stopping Qemu process");
        self.process.kill().unwrap_or_default();
        let _ = self.process.wait();
        if let Ok(output) = std::fs::read_to_string(&self.log)
            && !output.is_empty()
        {
            debug!("QEMU wrote: {}", output.trim_end());
        }

        // Kill TPM emulator after the Qemu process
        if let Some(tpm_process) = self.tpm_process.as_mut() {
            debug!("Stopping TPM emulator");
            tpm_process.kill().unwrap_or_default();
            let _ = tpm_process.wait();
        }
    }
}

/// How a VM's QEMU process ended, once it has: well if the guest turned the VM
/// off, and with an error if QEMU failed or something else stopped it, which
/// leaves the guest's disk as it is when the power fails. The process is left
/// to be reaped.
pub fn qemu_exit(pid: u32, log: &Path) -> Option<Result<()>> {
    let flags = WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT;
    let status = waitid(Id::Pid(Pid::from_raw(pid as i32)), flags).ok()?;

    let output = std::fs::read_to_string(log).unwrap_or_default();
    let lines: Vec<&str> = output.lines().collect();
    let tail = lines[lines.len().saturating_sub(5)..].join("\n");

    let cause = match status {
        // QEMU says so when a signal makes it exit, but does it with code 0
        WaitStatus::Exited(_, 0) if !tail.contains("terminating on signal") => {
            return Some(Ok(()));
        }
        WaitStatus::Exited(_, 0) => "QEMU was told to stop".to_string(),
        WaitStatus::Exited(_, code) => format!("QEMU exited with code {code}"),
        WaitStatus::Signaled(_, Signal::SIGKILL, _) => {
            "QEMU was killed (is the registry's machine out of memory?)".to_string()
        }
        WaitStatus::Signaled(_, signal, _) => format!("QEMU was ended by {signal}"),
        _ => return None,
    };
    Some(Err(match tail.as_str() {
        "" => anyhow!(cause),
        tail => anyhow!("{cause}: {tail}"),
    }))
}

/// Send a child process `signal` when the thread that spawns it ends, so VMs
/// and playbooks don't outlive a registry that exits without cleaning up.
pub(super) fn die_with_parent(command: &mut Command, signal: Signal) {
    // SAFETY: the closure only makes a system call
    unsafe {
        command.pre_exec(move || Ok(set_pdeathsig(signal)?));
    }
}

/// Run a QMP command on the QEMU instance behind the given socket and return
/// its result.
fn qmp(socket: &Path, command: &str, arguments: Value) -> Result<Value> {
    let mut stream = UnixStream::connect(socket)?;
    let mut reader = BufReader::new(stream.try_clone()?);

    // Skips asynchronous events (e.g. the STOP and RESUME around savevm) that
    // arrive ahead of what's read
    let mut read = || -> Result<Value> {
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                bail!("QMP connection closed before replying to '{command}'");
            }
            trace!(line = %line.trim(), "QMP");
            let mut reply: Value = serde_json::from_str(&line)?;
            if let Some(error) = reply.get("error") {
                bail!("QMP command '{command}' failed: {}", error["desc"]);
            }
            if reply.get("event").is_none() {
                return Ok(reply["return"].take());
            }
        }
    };

    // QEMU greets first, and takes commands once the capabilities are settled
    read()?;
    stream.write_all(b"{\"execute\": \"qmp_capabilities\"}\n")?;
    read()?;
    let request = json!({ "execute": command, "arguments": arguments });
    stream.write_all(format!("{request}\n").as_bytes())?;
    read()
}

/// Run a human monitor command (e.g. `savevm`) on the QEMU instance behind
/// the given QMP socket.
pub fn human_monitor_command(qmp_socket: &Path, command: &str) -> Result<()> {
    let response = qmp(
        qmp_socket,
        "human-monitor-command",
        json!({ "command-line": command }),
    )?;
    let response = response.as_str().unwrap_or_default().trim();
    debug!(command, response, "QEMU monitor response");

    if response.contains("Error") || response.contains("error") {
        bail!("QEMU monitor command '{command}' failed: {response}");
    }
    Ok(())
}

/// How often to check whether QEMU can still write to a VM's disk.
pub const DISK_CHECK_INTERVAL: Duration = Duration::from_secs(5);

/// Fail if QEMU couldn't write something to the disk of the VM behind the given
/// QMP socket, which ends well for no VM. QEMU doesn't exit when the registry's
/// disk is full: it pauses the VM until someone resumes it, or, for an NVMe disk,
/// leaves the guest to cope with the error.
pub fn check_disk(qmp_socket: &Path) -> Result<()> {
    // Nothing can be told from a QEMU that's starting or on its way out
    let Ok(status) = qmp(qmp_socket, "query-status", json!({})) else {
        return Ok(());
    };
    let Ok(stats) = qmp(qmp_socket, "query-blockstats", json!({})) else {
        return Ok(());
    };
    let failed_write = stats
        .as_array()
        .into_iter()
        .flatten()
        .any(|drive| drive["stats"]["failed_wr_operations"].as_u64() > Some(0));
    if status["status"] == "io-error" || failed_write {
        bail!("QEMU couldn't write to the VM's disk (is the registry's disk full?)");
    }
    Ok(())
}

/// `sh` script that mounts the agent's drive at `/tmp/goldboot` on a Linux
/// or FreeBSD guest. The drive's name depends on its bus (on Linux `vd*` on
/// virtio, `sd*` on USB and IDE, `hd*` on IDE with old kernels) and on the
/// other drives, so this tries each disk and keeps the one with the given
/// binary. It has no quotes, so it can go in some.
fn mount_agent_drive(os: OsCategory, binary: &str) -> String {
    let (disks, filesystem) = match os {
        OsCategory::FreeBsd => ("/dev/vtbd? /dev/da? /dev/ada?", "msdosfs"),
        _ => ("/dev/vd? /dev/sd? /dev/hd?", "vfat"),
    };
    format!(
        "for d in {disks}; do \
         mount -t {filesystem} -o ro $d /tmp/goldboot 2>/dev/null && [ -e /tmp/goldboot/{binary} ] && break; \
         umount /tmp/goldboot 2>/dev/null; done"
    )
}

/// Drop-in that has a systemd service of a Linux guest run goldboot-agent
/// instead of what it's for, and say so on the serial console.
fn agent_drop_in(arch: ImageArch) -> String {
    let binary = crate::builder::agent::binary_name(OsCategory::Linux, arch);
    let mount = mount_agent_drive(OsCategory::Linux, &binary);
    let tty = serial_tty(arch);
    let script = format!(
        "mkdir -p /tmp/goldboot; {mount}; echo '{AGENT_READY}' >{tty}; \
         exec /tmp/goldboot/{binary} {AGENT_PORT}"
    );
    // systemd expands variables too
    let script = script.replace('$', "$$");
    format!("[Service]\nExecStart=\nExecStart=/bin/sh -c \"{script}\"\n")
}

/// Copy a raw disk image into a new qcow2 one, replacing any that's there.
/// Every drive a VM writes to is qcow2, because `savevm` refuses writable raw
/// ones.
pub fn create_qcow2(raw: &Path, qcow2: &Path) -> Result<()> {
    debug!(raw = %raw.display(), qcow2 = %qcow2.display(), "Creating qcow2");
    if let Some(parent) = qcow2.parent() {
        std::fs::create_dir_all(parent)?;
    }
    qemu_img(&[&"convert", &"-f", &"raw", &"-O", &"qcow2", &raw, &qcow2])
        .with_context(|| format!("failed to create {}", qcow2.display()))
}

/// Save a qcow2 snapshot of the VM behind the given QMP socket.
pub fn save_checkpoint(qmp_socket: &Path, name: &str) -> Result<()> {
    goldboot_image::validate_ref_segment(name)?;
    // savevm via human-monitor-command (simpler than the QMP savevm which
    // requires refcount table space to be pre-allocated)
    human_monitor_command(qmp_socket, &format!("savevm {name}"))
}

/// Roll the VM behind the given QMP socket back to a snapshot.
pub fn load_checkpoint(qmp_socket: &Path, name: &str) -> Result<()> {
    goldboot_image::validate_ref_segment(name)?;
    let loaded = human_monitor_command(qmp_socket, &format!("loadvm {name}"));
    // QEMU pauses the VM before it looks for the snapshot, and leaves it
    // paused when there is none
    if let Err(error) = &loaded
        && error.to_string().contains("does not exist")
    {
        human_monitor_command(qmp_socket, "cont")?;
    }
    loaded
}

impl QemuProcess {
    /// Start goldboot-agent from a root shell on a Linux or FreeBSD guest's screen,
    /// from the drive attached by [`QemuBuilder::prepare_agent`]. It keeps
    /// running in the foreground. A guest that starts it by itself
    /// ([`QemuBuilder::agent_replaces`]) is only waited for.
    pub fn start_agent(&mut self) -> Result<()> {
        if self.agent_starts_itself {
            // The guest may have nothing else to say there while it boots
            let idle_timeout = self.vnc.serial_idle_timeout.take();
            self.vnc.run(vec![wait_text_serial!(AGENT_READY)])?;
            self.vnc.serial_idle_timeout = idle_timeout;
            return Ok(());
        }

        let binary = crate::builder::agent::binary_name(self.os_category, self.arch);

        #[rustfmt::skip]
        self.vnc.run(vec![
            enter!("mkdir -p /tmp/goldboot"),
            // In `sh` whatever the guest's shell is: some (zsh on the Arch
            // ISO) fail the whole command on a pattern that matches no disk
            enter!(format!("sh -c '{}'", mount_agent_drive(self.os_category, &binary))),
            enter!(format!("/tmp/goldboot/{binary} {AGENT_PORT}")),
        ])?;

        Ok(())
    }

    /// Wait for goldboot-agent in the guest.
    pub fn agent(&mut self) -> Result<AgentConnection> {
        AgentConnection::new(self.ssh_port, self.os_category, self.vnc.session.clone())
    }

    /// Wait for the SSH server of the guest, forwarded with
    /// [`QemuBuilder::forward_ssh`].
    pub fn ssh(&mut self, username: &str) -> Result<SshConnection> {
        SshConnection::new(
            username,
            &self.private_key,
            self.ssh_port,
            self.os_category,
            self.vnc.session.clone(),
        )
    }

    /// Save a qcow2 snapshot of the current VM state with the given name.
    ///
    /// This pauses the VM, runs `savevm`, and resumes it. The snapshot can be
    /// inspected later via `qemu-img snapshot -l` or read through the qcow
    /// snapshot API.
    pub fn checkpoint(&mut self, name: &str) -> Result<()> {
        info!(name, "Taking VM checkpoint");
        save_checkpoint(&self.qmp_socket, name)
    }

    /// Take the screenshot stored in the image now, unless the build already
    /// took it with `screenshot!()`.
    fn fallback_screenshot(&mut self) {
        if self.vnc.session.final_screen().is_some() {
            return;
        }
        match self.vnc.screenshot() {
            Ok(screen) => self.vnc.session.set_final_screen(screen),
            Err(e) => warn!("Failed to take the final screenshot: {e:#}"),
        }
    }

    /// Shut the guest down through the agent or SSH: wipe its free space,
    /// take the final screenshot (unless `screenshot!()` already did), send
    /// the shutdown command, and wait for QEMU to exit.
    pub fn shutdown(self, mut guest: impl GuestConnection, command: &str) -> Result<()> {
        guest.wipe_free()?;
        self.shutdown_live(guest, command)
    }

    /// [`Self::shutdown`] without wiping free space, for a guest still
    /// running from its install media: its free space is that of the live
    /// system (often in RAM), not the image's. Nor is there anything to gain
    /// from it on an encrypted filesystem, whose zeros are random data on the
    /// disk: the image would get as large as the disk.
    pub fn shutdown_live(mut self, guest: impl GuestConnection, command: &str) -> Result<()> {
        self.fallback_screenshot();
        guest.send_shutdown(command)?;
        self.shutdown_wait()
    }

    pub fn shutdown_wait(mut self) -> Result<()> {
        info!("Waiting for shutdown");

        // Wait for QEMU to exit. What it used is only known until it's reaped.
        let pid = self.process.id();
        cpu::wait_without_reaping(pid)?;
        let exit = self.vnc.session.vm_exit();
        self.vnc
            .session
            .detach_vm(cpu::cpu_time(pid).unwrap_or_default());
        self.process.wait()?;

        // The disk is only whole if it was the guest that turned the VM off
        exit.unwrap_or(Ok(()))
            .context("the VM stopped before its guest had shut down")?;
        debug!("Shutdown complete");
        Ok(())
    }
}

#[derive(Debug)]
pub struct QemuArgs {
    pub bios: Option<String>,
    pub loadvm: Option<String>,
    pub blockdev: Vec<String>,
    /// None on machines that don't take a boot order from QEMU
    pub boot: Option<String>,
    pub chardev: Vec<String>,
    pub cpu: Option<String>,
    pub device: Vec<String>,
    pub display: String,
    pub drive: Vec<String>,
    pub global: Vec<String>,
    pub machine: String,
    pub memory: String,
    pub mon: Vec<String>,
    pub name: String,
    pub netdev: Vec<String>,
    pub serial: Vec<String>,
    pub smbios: Option<String>,
    pub smp: String,
    pub tpmdev: Vec<String>,
    pub usbdevice: Vec<String>,
    pub vga: String,
    pub vnc: Vec<String>,
}

/// The virtual machine a goldboot image runs on, whether it's being built or
/// booted to try it out.
pub struct Hardware<'a> {
    pub arch: ImageArch,
    pub accel: Accel,
    pub os_category: OsCategory,
    /// UEFI firmware, or none for the BIOS of the machine
    pub firmware: Option<&'a Firmware>,
    /// The VM's own UEFI variable store, for split firmware
    pub vars_path: Option<&'a Path>,
    /// The qcow2 the VM boots from and writes to
    pub disk: &'a Path,
    pub disk_bus: DiskBus,
    pub vnc_port: u16,
    pub qmp_socket: &'a Path,
    pub resources: VmResources,
}

impl QemuArgs {
    /// The command that runs a VM of the given architecture with these
    /// arguments, for as long as the thread that spawns it.
    pub fn command(self, arch: ImageArch) -> Command {
        let mut command = Command::new(format!("qemu-system-{}", arch.gnu_name()));
        command.args(Vec::<String>::from(self));
        die_with_parent(&mut command, Signal::SIGKILL);
        command
    }

    pub fn new(hardware: Hardware) -> Self {
        let (disk_interface, disk_device) = match hardware.disk_bus {
            DiskBus::Virtio => ("virtio", None),
            DiskBus::Nvme => (
                "none,id=disk0",
                Some(String::from("nvme,drive=disk0,serial=goldboot")),
            ),
            DiskBus::Ide => ("ide", None),
        };
        // The zeros that wipe free space (and the guest's discards) leave
        // clusters unallocated or marked as zeros rather than writing them, so
        // the disk only takes the space of what the guest stores
        let mut drive = vec![format!(
            "file={},if={disk_interface},cache=writeback,discard=unmap,detect-zeroes=unmap,format=qcow2",
            hardware.disk.display(),
        )];

        // Split firmware goes in flash next to the VM's own variable store;
        // a combined image is loaded with -bios, which keeps variables in
        // memory only.
        let bios = match (hardware.firmware, hardware.vars_path) {
            (Some(firmware), Some(vars_path)) => {
                drive.push(format!(
                    "if=pflash,unit=0,format=raw,readonly=on,file={}",
                    firmware.code.display()
                ));
                drive.push(format!(
                    "if=pflash,unit=1,format=qcow2,file={}",
                    vars_path.display()
                ));
                None
            }
            (Some(firmware), None) => Some(firmware.code.display().to_string()),
            (None, _) => None,
        };

        let (machine, cpu, vga, device) = match hardware.arch {
            // The virt machine has no legacy VGA or PS/2, so the screen and
            // keyboard VNC needs are PCI/USB devices
            ImageArch::Arm64 => (
                // The interrupt controller KVM can provide depends on the host
                "virt,gic-version=max",
                Some(match hardware.accel {
                    Accel::Kvm => "host",
                    Accel::Tcg => "max",
                }),
                "none",
                vec![
                    String::from("virtio-gpu-pci"),
                    String::from(XHCI.0),
                    format!("usb-kbd,bus={}", XHCI.1),
                ],
            ),
            // QEMU's default CPU model lacks instructions current OSes
            // require (e.g. POPCNT and SSE4.2 for Windows 11 24H2, or all of
            // x86-64-v2 for openSUSE Leap 16)
            arch => (
                "pc",
                match hardware.accel {
                    Accel::Kvm => Some("host"),
                    Accel::Tcg if arch == ImageArch::Amd64 => Some("max"),
                    Accel::Tcg => None,
                },
                "std",
                vec![],
            ),
        };

        // Windows has no virtio drivers out of the box
        let nic = match hardware.os_category {
            OsCategory::Windows => "e1000e,netdev=user.0",
            // Nor for the newer of Intel's cards
            OsCategory::ReactOs => "e1000,netdev=user.0",
            _ => "virtio-net,netdev=user.0",
        };

        QemuArgs {
            bios,
            loadvm: None,
            blockdev: vec![],
            chardev: vec![format!(
                "socket,id=qmp,path={},server=on,wait=off",
                hardware.qmp_socket.display()
            )],
            mon: vec![String::from("chardev=qmp,mode=control")],
            tpmdev: vec![],
            // The virt machine refuses -boot: its firmware goes by its own
            // boot entries, and skips a disk that has nothing to boot yet
            boot: (hardware.arch != ImageArch::Arm64).then(|| String::from("order=c")),
            cpu: cpu.map(String::from),
            device: [String::from(nic)]
                .into_iter()
                .chain(disk_device)
                .chain(device)
                .collect(),

            // The VM is only ever seen through VNC
            display: String::from("none"),

            drive,

            // This seems to be necessary for the EFI variables to persist. On
            // Arm it keeps the firmware from writing them at all, and from
            // booting.
            global: match hardware.arch {
                ImageArch::Arm64 => vec![],
                _ => vec![String::from("driver=cfi.pflash01,property=secure,value=on")],
            },
            machine: format!("type={machine},accel={}", hardware.accel),

            memory: format!("{}M", hardware.resources.memory_mib),
            name: String::from("goldboot"),
            netdev: vec!["user,id=user.0".into()],
            serial: vec![],
            smbios: None,
            smp: format!(
                "{cpus},sockets=1,cores={cpus},threads=1",
                cpus = hardware.resources.cpus
            ),
            usbdevice: vec![],
            vnc: vec![format!("127.0.0.1:{}", hardware.vnc_port % 5900)],
            vga: String::from(vga),
        }
    }

    /// Forward a port of the host to one of the guest. Only programs on the
    /// host can reach it, because whoever can connect to goldboot-agent is root
    /// in the guest.
    fn forward_port(&mut self, host: u16, guest: u16) {
        self.netdev = vec![format!(
            "user,id=user.0,hostfwd=tcp:127.0.0.1:{host}-:{guest}"
        )];
    }

    /// Add a USB tablet, which puts the guest's pointer where a VNC client
    /// points rather than moving it relative to where it was.
    pub fn add_tablet(&mut self) {
        let usb = self.usb_bus(DriveBus::UsbXhci);
        self.device.push(format!("usb-tablet,bus={usb}"));
    }

    /// Add the USB controller for the given bus unless it's there already,
    /// and return the name of its bus. Devices name their bus because a VM
    /// can have more than one.
    fn usb_bus(&mut self, bus: DriveBus) -> &'static str {
        let (controller, name) = match bus {
            DriveBus::UsbEhci => EHCI,
            _ => XHCI,
        };
        if !self.device.iter().any(|d| d == controller) {
            self.device.push(String::from(controller));
        }
        name
    }

    /// Attach a raw disk image read-only on the given bus. Fails for IDE,
    /// which can't be read-only, and on a bus the VM doesn't have.
    pub fn attach_read_only(&mut self, path: &Path, bus: DriveBus) -> Result<()> {
        match bus {
            DriveBus::Virtio => self.drive.push(format!(
                "file={},if=virtio,read-only=on,format=raw",
                path.display()
            )),
            DriveBus::UsbXhci | DriveBus::UsbEhci => {
                let id = format!("usb{}", self.drive.len());
                self.drive.push(format!(
                    "file={},if=none,id={id},format=raw,read-only=on",
                    path.display()
                ));
                let usb = self.usb_bus(bus);
                self.device
                    .push(format!("usb-storage,bus={usb},drive={id},removable=on"));
            }
            DriveBus::Ide => bail!("QEMU can't attach an IDE hard disk read-only"),
            DriveBus::Floppy => self.attach_floppy(path, true),
        }
        Ok(())
    }

    /// Put a raw image in the floppy drive.
    pub fn attach_floppy(&mut self, path: &Path, read_only: bool) {
        // TODO dynamic f0
        self.device.push("floppy,drive=f0".to_string());
        self.blockdev.push(format!(
            "driver=file,node-name=f0,filename={},read-only={}",
            path.display(),
            if read_only { "on" } else { "off" }
        ));
    }

    /// Attach a raw disk image as a USB drive the VM can write to, without
    /// changing the image: writes go to a temporary file.
    pub fn attach_usb_scratch(&mut self, path: &Path) {
        let id = format!("usb{}", self.drive.len());
        self.drive.push(format!(
            "file={},if=none,id={id},format=raw,snapshot=on",
            path.display()
        ));
        let usb = self.usb_bus(DriveBus::UsbXhci);
        self.device
            .push(format!("usb-storage,bus={usb},drive={id},removable=on"));
    }

    /// Attach an ISO as a CD-ROM drive.
    pub fn attach_cdrom(&mut self, arch: ImageArch, path: &str) {
        match arch {
            // Without an IDE controller, `media=cdrom` makes a virtio disk,
            // where installers don't look for their media
            ImageArch::Arm64 => {
                self.drive.push(format!(
                    "file={path},if=none,id=cdrom,media=cdrom,read-only=on"
                ));
                self.device.push(String::from("virtio-scsi-pci"));
                self.device.push(String::from("scsi-cd,drive=cdrom"));
            }
            _ => self
                .drive
                .push(format!("file={path},media=cdrom,read-only=on")),
        }
    }

    /// Attach a qcow2 image as a writable IDE hard disk. It's qcow2 so the
    /// VM can still take snapshots (`savevm` refuses writable raw drives).
    pub fn attach_ide(&mut self, arch: ImageArch, path: &Path) -> Result<()> {
        if !matches!(arch, ImageArch::Amd64 | ImageArch::I386) {
            bail!("Only x86 VMs have an IDE controller, not {arch} ones");
        }
        self.drive
            .push(format!("file={},if=ide,format=qcow2", path.display()));
        Ok(())
    }
}

impl From<QemuArgs> for Vec<String> {
    fn from(val: QemuArgs) -> Self {
        let mut cmdline = Vec::new();
        let mut push = |flag: &str, values: Vec<String>| {
            for value in values {
                cmdline.push(format!("-{flag}"));
                cmdline.push(value);
            }
        };

        push("name", vec![val.name]);
        push("m", vec![val.memory]);
        push("boot", val.boot.into_iter().collect());
        push("display", vec![val.display]);
        push("smp", vec![val.smp]);
        push("machine", vec![val.machine]);
        push("rtc", vec![String::from("base=utc")]);
        push("loadvm", val.loadvm.into_iter().collect());
        push("bios", val.bios.into_iter().collect());
        push("cpu", val.cpu.into_iter().collect());
        push("smbios", val.smbios.into_iter().collect());
        push("usbdevice", val.usbdevice);
        push("global", val.global);
        push("drive", val.drive);
        push("netdev", val.netdev);
        push("vnc", val.vnc);
        push("blockdev", val.blockdev);
        push("chardev", val.chardev);
        push("serial", val.serial);
        push("mon", val.mon);
        push("tpmdev", val.tpmdev);
        push("device", val.device);
        push("vga", vec![val.vga]);

        trace!("QEMU cmdline: {:?}", &cmdline);
        cmdline
    }
}

pub struct QemuBuilder {
    arch: ImageArch,
    args: QemuArgs,
    session: Arc<BuildSession>,
    sources_dir: PathBuf,
    isos: Arc<IsoLibrary>,
    ssh_port: u16,
    ssh_private_key: PathBuf,
    /// Where an IDE agent drive is kept between builds
    agent_drive: PathBuf,
    vnc_port: u16,
    temp: PathBuf,
    os_category: OsCategory,
    qmp_socket: PathBuf,
    serial_socket: PathBuf,
    agent_starts_itself: bool,
}

impl QemuBuilder {
    pub fn new(worker: &Builder, os_category: OsCategory) -> Self {
        let vm = worker
            .vm
            .as_ref()
            .expect("the VM is planned before building");
        let ssh_private_key =
            crate::builder::ssh::load_or_generate_key(&vm.state.ssh_dir.join("id")).unwrap();
        let qmp_socket = worker.tmp.path().join("qmp.sock");
        let serial_socket = worker.tmp.path().join("serial.sock");
        let arch = worker.arch().expect("arch must be known");

        let mut args = QemuArgs::new(Hardware {
            arch,
            accel: worker.accel,
            os_category,
            firmware: vm.firmware.as_ref(),
            vars_path: vm
                .firmware
                .as_ref()
                .is_some_and(|firmware| firmware.vars_template.is_some())
                .then_some(vm.state.vars.as_path()),
            disk: &vm.state.qcow,
            disk_bus: vm.disk_bus,
            vnc_port: worker.vnc_port.get(),
            qmp_socket: &qmp_socket,
            resources: vm.resources,
        });
        args.loadvm = vm.checkpoints.last().cloned();
        args.boot = args.boot.map(|_| String::from("once=d"));
        args.serial = vec![format!(
            "unix:{},server=on,wait=off",
            serial_socket.display()
        )];

        Self {
            args,
            arch,
            session: worker.session.clone(),
            sources_dir: worker.work_dir.join("sources"),
            isos: worker.isos.clone(),
            os_category,
            ssh_port: worker.ssh_port.get(),
            ssh_private_key,
            agent_drive: vm.state.agent.clone(),
            temp: worker.tmp.path().to_path_buf(),
            vnc_port: worker.vnc_port.get(),
            qmp_socket,
            serial_socket,
            agent_starts_itself: false,
        }
    }

    fn source_cache(&self) -> Result<SourceCache> {
        SourceCache::open(self.sources_dir.clone(), self.session.clone())
    }

    /// Find install media in the registry's library or the download cache.
    fn resolve_media(&self, iso: &Iso) -> Result<String> {
        match IsoRef::from_url(&iso.url) {
            Some(r) => Ok(self
                .isos
                .resolve(&r?, iso.checksum.as_deref())?
                .to_string_lossy()
                .to_string()),
            None => self
                .source_cache()?
                .get(iso.url.clone().to_string(), iso.checksum.clone()),
        }
    }

    /// Attach an ISO from the registry's library or the download cache. One
    /// that's compressed (e.g. 9front's) or in a zip archive (e.g. ReactOS')
    /// is decompressed first.
    pub fn with_iso(mut self, iso: &Iso) -> Result<Self> {
        let path = self.resolve_media(iso)?;
        let path = self.source_cache()?.decompress(Path::new(&path))?;
        self.args.attach_cdrom(self.arch, &path.to_string_lossy());

        Ok(self)
    }

    /// Attach install media that's a raw disk image, possibly compressed with
    /// bzip2 or gzip, as a USB drive. The VM can write to it, but what it writes is
    /// lost when it stops, so builds that use it can't have checkpoints.
    pub fn with_disk_image(mut self, media: &Iso) -> Result<Self> {
        if let Some(checkpoint) = &self.args.loadvm {
            bail!(
                "Can't resume from checkpoint '{checkpoint}' because the install media doesn't \
                 have it; build again with --clean"
            );
        }
        let path = self.resolve_media(media)?;
        let path = self.source_cache()?.decompress(Path::new(&path))?;
        self.args.attach_usb_scratch(&path);

        Ok(self)
    }

    /// Update -vga
    pub fn vga(mut self, arg: &str) -> Self {
        self.args.vga = arg.to_string();
        self
    }

    /// Update -cpu
    pub fn cpu(mut self, arg: &str) -> Self {
        self.args.cpu = Some(arg.to_string());
        self
    }

    /// Create a temporary FAT filesystem with the given contents and append it
    /// to the invocation.
    pub fn drive_files(mut self, files: HashMap<String, Vec<u8>>) -> Result<Self> {
        let fs_path = self.sized_fat_image(files, fatfs::FormatVolumeOptions::new())?;
        self.args.attach_read_only(&fs_path, DriveBus::Virtio)?;
        Ok(self)
    }

    /// [`Self::drive_files`] with a volume label (padded with spaces), for
    /// guests that look for a drive by its label.
    pub fn labeled_drive_files(
        mut self,
        label: [u8; 11],
        files: HashMap<String, Vec<u8>>,
    ) -> Result<Self> {
        let options = fatfs::FormatVolumeOptions::new().volume_label(label);
        let fs_path = self.sized_fat_image(files, options)?;
        self.args.attach_read_only(&fs_path, DriveBus::Virtio)?;
        Ok(self)
    }

    /// Create a temporary FAT filesystem with the given contents and attach
    /// it as a USB drive. Unlike a virtio drive, every OS can read it without
    /// extra drivers, and Windows Setup searches removable drives for its
    /// answer file (`Autounattend.xml`). Paths may contain `/` to create
    /// directories.
    pub fn usb_files(mut self, files: HashMap<String, Vec<u8>>) -> Result<Self> {
        let fs_path = self.sized_fat_image(files, fatfs::FormatVolumeOptions::new())?;
        self.args.attach_read_only(&fs_path, DriveBus::UsbXhci)?;
        Ok(self)
    }

    /// Format a FAT filesystem image of the given size holding the given
    /// files. Paths may contain `/` to create directories.
    fn fat_image(
        &self,
        files: HashMap<String, Vec<u8>>,
        fs_size: u64,
        options: fatfs::FormatVolumeOptions,
    ) -> Result<PathBuf> {
        let fs_path = self.temp.join(super::random_name());
        debug!(fs_path = ?fs_path, fs_size, "Formatting FAT filesystem");

        let fs_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&fs_path)?;
        fs_file.set_len(fs_size)?;
        fatfs::format_volume(fscommon::BufStream::new(fs_file), options)?;

        let fs_file = OpenOptions::new().read(true).write(true).open(&fs_path)?;
        let fs = fatfs::FileSystem::new(fs_file, fatfs::FsOptions::new())?;
        let root_dir = fs.root_dir();

        for (path, content) in &files {
            debug!(path = ?path, size = content.len(), "Copying file to temporary filesystem");
            if let Some((dir, _)) = path.rsplit_once('/') {
                let mut parent = root_dir.clone();
                for component in dir.split('/') {
                    parent = match parent.open_dir(component) {
                        Ok(existing) => existing,
                        Err(_) => parent.create_dir(component)?,
                    };
                }
            }
            let mut file = root_dir.create_file(path)?;
            file.write_all(content)?;
        }

        Ok(fs_path)
    }

    /// Format a FAT filesystem sized for the given files, with a buffer of
    /// extra space for the filesystem's own structures.
    fn sized_fat_image(
        &self,
        files: HashMap<String, Vec<u8>>,
        options: fatfs::FormatVolumeOptions,
    ) -> Result<PathBuf> {
        let size: u64 = files.values().map(|c| c.len() as u64).sum();
        self.fat_image(files, size + size / 8 + 1024 * 1024, options)
    }

    /// Format a floppy disk holding the given files.
    fn floppy_image(&self, files: HashMap<String, Vec<u8>>) -> Result<PathBuf> {
        const FLOPPY_SIZE: u64 = 1474560;

        if files.values().map(|c| c.len() as u64).sum::<u64>() > FLOPPY_SIZE {
            bail!("Too large for floppy drive");
        }
        self.fat_image(
            files,
            FLOPPY_SIZE,
            fatfs::FormatVolumeOptions::new()
                .fat_type(fatfs::FatType::Fat12)
                .sectors_per_track(18),
        )
    }

    /// Create a temporary FAT filesystem with the given contents and append it
    /// to the invocation.
    pub fn floppy_files(mut self, files: HashMap<String, Vec<u8>>) -> Result<Self> {
        let fs_path = self.floppy_image(files)?;
        self.args.attach_floppy(&fs_path, false);
        Ok(self)
    }

    /// Read the bytes of the SSH public key generated for this build. The
    /// matching private key is used by [`QemuProcess::ssh`], so injecting this
    /// public key into a guest's `authorized_keys` lets goldboot connect.
    pub fn ssh_public_key(&self) -> Result<Vec<u8>> {
        Ok(std::fs::read(self.ssh_private_key.with_extension("pub"))?)
    }

    /// Forward the host's SSH port to the given guest TCP port. Use this when
    /// the guest runs its own SSH daemon (e.g. an installed system whose sshd
    /// listens on port 22) rather than goldboot-agent.
    pub fn forward_ssh(mut self, guest_port: u16) -> Self {
        self.args.forward_port(self.ssh_port, guest_port);
        self
    }

    /// Attach the FAT16 drive holding goldboot-agent for every platform on
    /// the OS's default bus ([`DriveBus::default_for`]), and forward the
    /// host's port to the agent. See [`Self::prepare_agent_on`].
    pub fn prepare_agent(self) -> Result<Self> {
        let bus = DriveBus::default_for(self.os_category);
        self.prepare_agent_on(bus)
    }

    /// Attach the FAT16 drive holding goldboot-agent for every platform on
    /// the given bus, and forward the host's port to the agent. Fails when
    /// the registry was built without the agent for this VM.
    ///
    /// On Linux, [`QemuProcess::start_agent`] starts the agent from a shell,
    /// unless the live system does ([`Self::agent_replaces`]).
    /// On Windows and ReactOS, the drive's `goldboot-agent.cmd` opens the firewall,
    /// starts the agent, and writes [`AGENT_READY`] to the serial
    /// console; run it with [`WINDOWS_START_AGENT`] (e.g. as a
    /// `FirstLogonCommands` entry).
    pub fn prepare_agent_on(mut self, bus: DriveBus) -> Result<Self> {
        let image = crate::builder::agent::image(self.os_category, self.arch)?;

        match bus {
            DriveBus::Ide => {
                // The drive is writable, so like the disk it has to hold
                // every checkpoint, and a resumed VM keeps the copy it had
                match &self.args.loadvm {
                    Some(checkpoint) => {
                        let has_checkpoint = Qcow3::open(&self.agent_drive)
                            .is_ok_and(|qcow| qcow.snapshot_by_name(checkpoint).is_some());
                        if !has_checkpoint {
                            bail!(
                                "The agent's IDE drive has no checkpoint '{checkpoint}' to \
                                 resume from; build again with --clean"
                            );
                        }
                    }
                    None => {
                        let raw = self.temp.join("agent.img");
                        std::fs::write(&raw, image)?;
                        create_qcow2(&raw, &self.agent_drive)?;
                    }
                }
                self.args.attach_ide(self.arch, &self.agent_drive)?;
            }
            DriveBus::Floppy => {
                let files = crate::builder::agent::files(self.os_category, self.arch)?;
                let path = self.floppy_image(files)?;
                self.args.attach_read_only(&path, bus)?;
            }
            _ => {
                let path = self.temp.join("agent.img");
                std::fs::write(&path, image)?;
                self.args.attach_read_only(&path, bus)?;
            }
        }

        self.args.forward_port(self.ssh_port, AGENT_PORT);
        Ok(self)
    }

    /// Have a Linux live system start goldboot-agent as it boots, in place of
    /// one of its services (e.g. the one of a desktop that isn't needed). This
    /// takes no typing and no waiting for a login, but a systemd of version
    /// 256 or newer, which reads the drop-in from the VM's SMBIOS strings.
    pub fn agent_replaces(mut self, service: &str) -> Self {
        self.args.smbios = Some(format!(
            "type=11,value=io.systemd.credential:systemd.unit-dropin.{service}={}",
            // A comma ends the value
            agent_drop_in(self.arch).replace(',', ",,")
        ));
        self.agent_starts_itself = true;
        self
    }

    /// Enable TPM emulation.
    pub fn enable_tpm(mut self) -> Result<Self> {
        // TODO skip if swtpm isn't installed
        self.args.chardev.push(format!(
            "socket,id=chrtpm,path={}/tpm.sock",
            self.temp.display()
        ));
        self.args
            .tpmdev
            .push("emulator,id=tpm0,chardev=chrtpm".into());
        self.args.device.push("tpm-tis,tpmdev=tpm0".into());
        Ok(self)
    }

    pub fn start(self) -> Result<QemuProcess> {
        // Start the TPM emulator if one was requested
        let tpm_process = if !self.args.tpmdev.is_empty() {
            let args = vec![
                "socket".to_string(),
                "--tpmstate".to_string(),
                format!("dir={}", self.temp.display()),
                "--ctrl".to_string(),
                format!("type=unixio,path={}/tpm.sock", self.temp.display()),
                "--tpm2".to_string(),
            ];

            info!(args = ?args, "Spawning new TPM emulator process");
            let mut command = Command::new("swtpm");
            command.args(args);
            die_with_parent(&mut command, Signal::SIGKILL);
            let mut tpm = command
                .spawn()
                .map_err(|e| anyhow::anyhow!("Failed to start swtpm (is it installed?): {e}"))?;

            // QEMU fails if the TPM's socket doesn't exist yet
            let socket = self.temp.join("tpm.sock");
            let deadline = Instant::now() + Duration::from_secs(10);
            while !socket.exists() {
                if let Some(status) = tpm.try_wait()? {
                    bail!("swtpm exited early ({status})");
                }
                if Instant::now() > deadline {
                    bail!("swtpm didn't create its socket");
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Some(tpm)
        } else {
            None
        };

        info!(args = ?self.args, "Spawning new qemu process");

        // Start the VM. What QEMU has to say goes to a file, to tell why it
        // exited.
        let log = self.temp.join("qemu.log");
        let output = File::create(&log)?;
        let mut process = self
            .args
            .command(self.arch)
            .stdout(output.try_clone()?)
            .stderr(output)
            .spawn()
            .context("failed to start QEMU")?;

        // Stop the VM once its disk can't be written to, because nothing that
        // waits for the guest would notice, and log QEMU's CPU usage every 30
        // seconds from /proc/{pid}/stat
        let watcher_stop = Arc::new(AtomicBool::new(false));
        {
            let pid = process.id();
            let stop = watcher_stop.clone();
            let session = self.session.clone();
            let qmp_socket = self.qmp_socket.clone();
            std::thread::spawn(move || {
                let mut sampler = CpuSampler::default();
                for check in 1u32.. {
                    std::thread::sleep(DISK_CHECK_INTERVAL);
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Err(error) = check_disk(&qmp_socket) {
                        session.stop_vm(error);
                        break;
                    }
                    if check % 6 != 0 {
                        continue;
                    }
                    match sampler.sample(pid) {
                        Ok(cpu_pct) => {
                            info!(pid, cpu_pct = format!("{:.1}%", cpu_pct), "QEMU CPU usage")
                        }
                        Err(_) => break, // process has exited
                    }
                }
            });
        }

        // Connect to VNC repeatedly because the VM could reboot during the build
        let mut vnc = loop {
            match VncConnection::new("localhost", self.vnc_port, self.session.clone()) {
                Ok(vnc) => break Ok(vnc),
                Err(e) => {
                    // Only retry on connection-level IO errors (refused/reset/timed out);
                    // propagate all other errors immediately.
                    let retriable = e
                        .downcast_ref::<io::Error>()
                        .map(|io_err| {
                            matches!(
                                io_err.kind(),
                                io::ErrorKind::ConnectionRefused
                                    | io::ErrorKind::ConnectionReset
                                    | io::ErrorKind::TimedOut
                                    | io::ErrorKind::NotConnected
                            )
                        })
                        .unwrap_or(false);

                    if !retriable {
                        break Err(e);
                    }

                    if let Some(exit) = qemu_exit(process.id(), &log) {
                        process.wait()?;
                        exit?;
                        bail!("QEMU exited as soon as it started");
                    }
                    // Wait before trying again. Keep it short: some boot
                    // loaders only wait a few seconds for a key.
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
        }?;

        // Whatever answered on the port may not be this VM: QEMU exits when
        // another program took the port first
        human_monitor_command(&self.qmp_socket, "info status").with_context(|| {
            format!(
                "QEMU didn't start (is another program using port {} or {}?)",
                self.vnc_port, self.ssh_port
            )
        })?;

        // The VM is up at this point, so the serial socket is ready. Unlike
        // VNC, this connection survives guest reboots because QEMU itself is
        // the socket server.
        vnc.serial = Some(SerialConnection::connect(
            &self.serial_socket,
            self.session.clone(),
        )?);

        self.session.attach_vm(VmHandle {
            pid: process.id(),
            vnc_port: self.vnc_port,
            ssh_port: self.ssh_port,
            ssh_private_key: self.ssh_private_key.clone(),
            qmp_socket: self.qmp_socket.clone(),
            log: log.clone(),
        });

        Ok(QemuProcess {
            process,
            tpm_process,
            ssh_port: self.ssh_port,
            private_key: self.ssh_private_key,
            vnc,
            arch: self.arch,
            os_category: self.os_category,
            qmp_socket: self.qmp_socket,
            log,
            agent_starts_itself: self.agent_starts_itself,
            watcher_stop,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(os: &str, resources: VmResources) -> Vec<String> {
        let firmware = Firmware {
            code: PathBuf::from("/fw/OVMF.fd"),
            vars_template: None,
        };
        QemuArgs::new(Hardware {
            arch: ImageArch::Amd64,
            accel: Accel::Tcg,
            os_category: OsCategory::from_os_name(os),
            firmware: (!crate::builder::ovmf::needs_bios(os)).then_some(&firmware),
            vars_path: None,
            disk: Path::new("/disk.qcow2"),
            disk_bus: DiskBus::for_os(os),
            vnc_port: 5901,
            qmp_socket: Path::new("/qmp.sock"),
            resources,
        })
        .into()
    }

    /// The value given to a flag.
    fn flag<'a>(args: &'a [String], name: &str) -> Vec<&'a str> {
        args.windows(2)
            .filter(|pair| pair[0] == name)
            .map(|pair| pair[1].as_str())
            .collect()
    }

    /// The VM of an aborted build is gone, so nothing will answer.
    #[test]
    fn aborting_ends_the_wait_for_a_guest() {
        let build = BuildSession::new(false);
        let start = Instant::now();

        // Aborted between two attempts
        let error = wait_until_up(&build, "No answer", || -> Result<()> {
            build.abort();
            bail!("connection refused")
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "build aborted");

        // The abort is what dropped the connection
        let error = wait_until_back(&build, "SSH", || Ok(())).unwrap_err();
        assert_eq!(error.to_string(), "build aborted");
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    /// A stand-in for QEMU that writes to its log and exits once it's told to
    /// on its stdin, as the VM of a build.
    fn attach_fake_vm(build: &BuildSession, dir: &Path, script: &str) -> Child {
        let log = dir.join("qemu.log");
        let output = File::create(&log).unwrap();
        let process = Command::new("sh")
            .args(["-c", &format!("read line; {script}")])
            .stdin(std::process::Stdio::piped())
            .stderr(output)
            .spawn()
            .unwrap();
        build.attach_vm(VmHandle {
            pid: process.id(),
            vnc_port: 5900,
            ssh_port: 2222,
            ssh_private_key: PathBuf::new(),
            qmp_socket: PathBuf::new(),
            log,
        });
        process
    }

    #[test]
    fn a_vm_that_stops_says_why() {
        let dir = tempfile::tempdir().unwrap();
        for (script, expected) in [
            // The guest turned it off
            ("exit 0", None),
            (
                "echo oops >&2; exit 1",
                Some("QEMU exited with code 1: oops"),
            ),
            (
                "echo 'qemu: terminating on signal 15 from pid 7 (earlyoom)' >&2; exit 0",
                Some("QEMU was told to stop: qemu: terminating on signal 15 from pid 7 (earlyoom)"),
            ),
            (
                "kill -9 $$",
                Some("QEMU was killed (is the registry's machine out of memory?)"),
            ),
        ] {
            let build = BuildSession::new(false);
            let mut process = attach_fake_vm(&build, dir.path(), script);
            let log = dir.path().join("qemu.log");
            assert!(qemu_exit(process.id(), &log).is_none());
            build.check_vm().unwrap();

            drop(process.stdin.take());
            cpu::wait_without_reaping(process.id()).unwrap();
            let exit = qemu_exit(process.id(), &log).unwrap();
            assert_eq!(exit.err().map(|e| e.to_string()).as_deref(), expected);

            // Either way, there's nothing left to wait for
            let error = build.check_vm().unwrap_err().to_string();
            assert_eq!(error, expected.unwrap_or("the VM turned itself off"));
            process.wait().unwrap();
        }
    }

    #[test]
    fn a_dead_vm_ends_the_wait_for_a_guest() {
        let dir = tempfile::tempdir().unwrap();
        let build = BuildSession::new(true);
        let mut process = attach_fake_vm(&build, dir.path(), "exit 1");
        let start = Instant::now();

        let error = wait_until_up(&build, "No answer", || -> Result<()> {
            drop(process.stdin.take());
            bail!("connection refused")
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "QEMU exited with code 1");
        let error = wait_until_back(&build, "SSH", || Ok(())).unwrap_err();
        assert_eq!(error.to_string(), "QEMU exited with code 1");
        // What only knows that its connection broke gets told why
        build.set_vm_error(build.vm_gone().unwrap());
        assert_eq!(
            format!("{:#}", build.explain(anyhow!("broken pipe"))),
            "QEMU exited with code 1: broken pipe"
        );
        assert_eq!(build.explain(anyhow!("other")).to_string(), "other");
        // Nor is there anything to drive in a held build
        build.enter_hold("hold!() marker".into(), false);
        assert!(build.next_request().is_err());

        assert!(start.elapsed() < Duration::from_secs(5));
        process.wait().unwrap();
    }

    /// A stand-in for the QMP server of QEMU, where `answer` returns the result
    /// of each command.
    fn serve_qmp(socket: &Path, answer: impl Fn(&Value) -> Value + Send + 'static) {
        let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let commands = BufReader::new(stream.try_clone().unwrap()).lines();
                writeln!(stream, "{}", json!({ "QMP": {} })).unwrap();
                for command in commands {
                    let command: Value = serde_json::from_str(&command.unwrap()).unwrap();
                    writeln!(stream, "{}", json!({ "event": "STOP" })).unwrap();
                    writeln!(stream, "{}", json!({ "return": answer(&command) })).unwrap();
                }
            }
        });
    }

    #[test]
    fn a_disk_that_cannot_be_written_is_noticed() {
        let dir = tempfile::tempdir().unwrap();
        for (i, (status, failed_writes, writable)) in [
            ("running", 0, true),
            ("save-vm", 0, true),
            // What QEMU does when a virtio or IDE disk has no room
            ("io-error", 0, false),
            // And an NVMe one
            ("running", 3, false),
        ]
        .into_iter()
        .enumerate()
        {
            let socket = dir.path().join(format!("{i}.sock"));
            // QEMU isn't up yet
            check_disk(&socket).unwrap();
            serve_qmp(&socket, move |command| {
                match command["execute"].as_str().unwrap() {
                    "query-status" => json!({ "status": status }),
                    "query-blockstats" => json!([
                        { "stats": { "failed_wr_operations": 0 } },
                        { "stats": { "failed_wr_operations": failed_writes } },
                    ]),
                    _ => json!({}),
                }
            });
            assert_eq!(check_disk(&socket).is_ok(), writable, "{status}");
        }
    }

    #[test]
    fn restoring_a_missing_checkpoint_leaves_the_vm_running() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("qmp.sock");
        let (ran_tx, ran) = std::sync::mpsc::channel();
        serve_qmp(&socket, move |command| {
            let Some(line) = command["arguments"]["command-line"].as_str() else {
                return json!({});
            };
            ran_tx.send(line.to_string()).unwrap();
            match line {
                "loadvm nope" => {
                    json!("Error: Snapshot 'nope' does not exist in one or more devices\r\n")
                }
                _ => json!(""),
            }
        });

        load_checkpoint(&socket, "install").unwrap();
        let error = load_checkpoint(&socket, "nope").unwrap_err().to_string();
        assert!(error.contains("'nope' does not exist"), "{error}");
        let ran: Vec<String> = ran.try_iter().collect();
        assert_eq!(ran, ["loadvm install", "loadvm nope", "cont"]);
    }

    #[test]
    fn a_vm_the_registry_stops_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let build = BuildSession::new(false);
        let mut process = attach_fake_vm(&build, dir.path(), "exit 0");
        build.check_vm().unwrap();

        build.stop_vm(anyhow!("the disk is full"));
        cpu::wait_without_reaping(process.id()).unwrap();
        let error = build.check_vm().unwrap_err();
        assert_eq!(error.to_string(), "the disk is full");
        process.wait().unwrap();
    }

    #[test]
    fn cpus_and_memory() {
        let args = args(
            "AlpineLinux",
            VmResources {
                cpus: 6,
                memory_mib: 6144,
            },
        );
        assert_eq!(flag(&args, "-m"), ["6144M"]);
        assert_eq!(flag(&args, "-smp"), ["6,sockets=1,cores=6,threads=1"]);
    }

    fn qemu_args(arch: ImageArch) -> QemuArgs {
        QemuArgs::new(Hardware {
            arch,
            accel: Accel::Tcg,
            os_category: OsCategory::Linux,
            firmware: Some(&Firmware {
                code: PathBuf::from("/fw/OVMF.fd"),
                vars_template: None,
            }),
            vars_path: None,
            disk: Path::new("/disk.qcow2"),
            disk_bus: DiskBus::Virtio,
            vnc_port: 5901,
            qmp_socket: Path::new("/qmp.sock"),
            resources: VmResources::default_for(OsCategory::Linux),
        })
    }

    #[test]
    fn guests_are_only_reachable_from_the_host() {
        let mut args = qemu_args(ImageArch::Amd64);
        args.forward_port(10022, AGENT_PORT);
        let args: Vec<String> = args.into();
        assert_eq!(
            flag(&args, "-netdev"),
            ["user,id=user.0,hostfwd=tcp:127.0.0.1:10022-:2222"]
        );
        // Like their screens
        assert_eq!(flag(&args, "-vnc"), ["127.0.0.1:1"]);
    }

    #[test]
    fn drives_on_each_bus() -> Result<()> {
        let mut args = qemu_args(ImageArch::Amd64);
        args.attach_read_only(Path::new("/v.img"), DriveBus::Virtio)?;
        args.attach_read_only(Path::new("/x.img"), DriveBus::UsbXhci)?;
        args.attach_read_only(Path::new("/e.img"), DriveBus::UsbEhci)?;
        args.attach_read_only(Path::new("/x2.img"), DriveBus::UsbXhci)?;
        args.add_tablet();
        args.attach_ide(ImageArch::Amd64, Path::new("/i.qcow2"))?;
        args.attach_usb_scratch(Path::new("/s.img"));
        let args: Vec<String> = args.into();

        let drives = flag(&args, "-drive");
        assert!(drives.contains(&"file=/v.img,if=virtio,read-only=on,format=raw"));
        assert!(drives.contains(&"file=/x.img,if=none,id=usb2,format=raw,read-only=on"));
        assert!(drives.contains(&"file=/e.img,if=none,id=usb3,format=raw,read-only=on"));
        assert!(drives.contains(&"file=/i.qcow2,if=ide,format=qcow2"));
        assert!(drives.contains(&"file=/s.img,if=none,id=usb6,format=raw,snapshot=on"));

        // One controller of each kind, and every device names its bus
        let devices = flag(&args, "-device");
        assert_eq!(
            devices
                .iter()
                .filter(|d| d.starts_with("qemu-xhci"))
                .count(),
            1
        );
        assert_eq!(
            devices.iter().filter(|d| d.starts_with("usb-ehci")).count(),
            1
        );
        assert!(devices.contains(&"usb-storage,bus=xhci.0,drive=usb2,removable=on"));
        assert!(devices.contains(&"usb-storage,bus=ehci.0,drive=usb3,removable=on"));
        assert!(devices.contains(&"usb-storage,bus=xhci.0,drive=usb4,removable=on"));
        assert!(devices.contains(&"usb-tablet,bus=xhci.0"));
        Ok(())
    }

    #[test]
    fn ide_is_writable_and_x86_only() {
        let mut args = qemu_args(ImageArch::Amd64);
        assert!(
            args.attach_read_only(Path::new("/i.img"), DriveBus::Ide)
                .is_err()
        );

        let mut args = qemu_args(ImageArch::Arm64);
        assert!(
            args.attach_ide(ImageArch::Arm64, Path::new("/i.qcow2"))
                .is_err()
        );
    }

    #[test]
    fn arm64_keyboard_shares_the_xhci_controller() -> Result<()> {
        let mut args = qemu_args(ImageArch::Arm64);
        args.attach_read_only(Path::new("/x.img"), DriveBus::UsbXhci)?;
        let args: Vec<String> = args.into();

        let devices = flag(&args, "-device");
        assert_eq!(
            devices
                .iter()
                .filter(|d| d.starts_with("qemu-xhci"))
                .count(),
            1
        );
        assert!(devices.contains(&"usb-kbd,bus=xhci.0"));
        Ok(())
    }

    #[test]
    fn arm64_gets_what_its_machine_takes() {
        let mut amd64 = qemu_args(ImageArch::Amd64);
        amd64.attach_cdrom(ImageArch::Amd64, "/i.iso");
        let amd64: Vec<String> = amd64.into();
        assert_eq!(flag(&amd64, "-boot"), ["order=c"]);
        assert!(flag(&amd64, "-drive").contains(&"file=/i.iso,media=cdrom,read-only=on"));

        // QEMU exits when the virt machine is given a boot order
        let mut arm64 = qemu_args(ImageArch::Arm64);
        arm64.attach_cdrom(ImageArch::Arm64, "/i.iso");
        let arm64: Vec<String> = arm64.into();
        assert!(flag(&arm64, "-boot").is_empty());
        // Nor can its firmware write to flash that takes secure accesses only
        assert!(flag(&arm64, "-global").is_empty());
        assert!(flag(&arm64, "-device").contains(&"scsi-cd,drive=cdrom"));
    }

    /// QEMU's default model of an amd64 CPU is older than what openSUSE Leap
    /// 16 and Enterprise Linux are compiled for.
    #[test]
    fn emulated_cpus_have_every_instruction_qemu_knows() {
        for arch in [ImageArch::Amd64, ImageArch::Arm64] {
            let args: Vec<String> = qemu_args(arch).into();
            assert_eq!(flag(&args, "-cpu"), ["max"], "{arch}");
        }
    }

    #[test]
    fn default_buses() {
        assert_eq!(DriveBus::default_for(OsCategory::Linux), DriveBus::Virtio);
        assert_eq!(
            DriveBus::default_for(OsCategory::Windows),
            DriveBus::UsbXhci
        );
        assert_eq!(DriveBus::default_for(OsCategory::ReactOs), DriveBus::Floppy);
    }

    #[test]
    fn floppy_is_read_only() -> Result<()> {
        let mut args = qemu_args(ImageArch::I386);
        args.attach_read_only(Path::new("/a.img"), DriveBus::Floppy)?;
        let args: Vec<String> = args.into();
        assert_eq!(flag(&args, "-device")[1..], ["floppy,drive=f0"]);
        assert_eq!(
            flag(&args, "-blockdev"),
            ["driver=file,node-name=f0,filename=/a.img,read-only=on"]
        );
        Ok(())
    }

    /// Hardware of its time, and the BIOS of the machine in place of UEFI
    /// firmware.
    #[test]
    fn reactos_gets_a_bios_an_ide_disk_and_an_older_nic() {
        let reactos = args("ReactOs", VmResources::default_for(OsCategory::ReactOs));
        assert!(flag(&reactos, "-bios").is_empty());
        assert!(flag(&reactos, "-drive")[0].contains("/disk.qcow2,if=ide,"));
        assert!(
            !flag(&reactos, "-drive")
                .iter()
                .any(|d| d.contains("pflash"))
        );
        assert_eq!(flag(&reactos, "-device"), ["e1000,netdev=user.0"]);

        let linux = args("AlpineLinux", VmResources::default_for(OsCategory::Linux));
        assert_eq!(flag(&linux, "-bios"), ["/fw/OVMF.fd"]);
    }

    #[test]
    fn mount_agent_drive_is_valid_sh() -> Result<()> {
        for os in [OsCategory::Linux, OsCategory::FreeBsd] {
            let status = Command::new("sh")
                .arg("-n")
                .arg("-c")
                .arg(mount_agent_drive(os, "agent"))
                .status()?;
            assert!(status.success());
        }
        Ok(())
    }

    /// The command systemd makes of the drop-in, by its rules for quotes and
    /// variables, has to be one that `sh` takes.
    #[test]
    fn agent_drop_in_runs_the_agent() -> Result<()> {
        let drop_in = agent_drop_in(ImageArch::Amd64);
        let lines: Vec<&str> = drop_in.lines().collect();
        // The empty one takes away the service's own command
        assert_eq!(lines[..2], ["[Service]", "ExecStart="]);
        assert_eq!(lines.len(), 3);

        let script = lines[2]
            .strip_prefix("ExecStart=/bin/sh -c \"")
            .and_then(|rest| rest.strip_suffix('"'))
            .context("not a quoted script")?;
        assert!(!script.contains(['"', '\\', '%']), "{script}");
        assert!(!script.replace("$$", "").contains('$'), "{script}");

        let script = script.replace("$$", "$");
        assert!(script.contains("mount -t vfat -o ro $d /tmp/goldboot"));
        assert!(script.contains(&format!("echo '{AGENT_READY}' >/dev/ttyS0")));
        assert!(script.ends_with(&format!(
            "exec /tmp/goldboot/agent-linux-amd64 {AGENT_PORT}"
        )));
        let status = Command::new("sh").args(["-n", "-c", &script]).status()?;
        assert!(status.success());
        Ok(())
    }

    #[test]
    fn disk_is_on_a_bus_the_os_has_drivers_for() {
        let resources = VmResources::default_for(OsCategory::Linux);
        for os in ["Windows11", "NixOs"] {
            let nvme = args(os, resources);
            assert!(flag(&nvme, "-drive")[0].contains("if=none,id=disk0"));
            assert!(flag(&nvme, "-device").contains(&"nvme,drive=disk0,serial=goldboot"));
        }

        let linux = args("AlpineLinux", resources);
        assert!(flag(&linux, "-drive")[0].contains("if=virtio"));
        assert!(
            !flag(&linux, "-device")
                .iter()
                .any(|d| d.starts_with("nvme"))
        );
    }

    #[test]
    fn output_is_logged_line_by_line() {
        use crate::builds::{BuildLogLayer, capture_log};
        use tracing_subscriber::layer::SubscriberExt;

        let session = BuildSession::new(false);
        let subscriber = tracing_subscriber::registry().with(BuildLogLayer);
        tracing::subscriber::with_default(subscriber, || {
            let _capture = capture_log(session.clone());
            let mut log = LineLog::default();
            // Lines arrive in whatever pieces the connection delivers them
            log.push(b"one\r\ntw");
            log.push(b"o\n\nnot \xe9 UTF-8\nno newline");
            log.flush();
            log.flush();
        });

        assert_eq!(
            session.logs(0).0,
            [
                "DEBUG (step) one",
                "DEBUG (step) two",
                "DEBUG (step) ",
                "DEBUG (step) not \u{fffd} UTF-8",
                "DEBUG (step) no newline",
            ]
        );
    }
}
