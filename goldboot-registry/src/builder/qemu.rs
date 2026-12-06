use crate::{
    builder::{
        Builder,
        ovmf::Firmware,
        serial::SerialConnection,
        session::{BuildSession, VmHandle},
        ssh::SshConnection,
        vnc::VncConnection,
    },
    cpu::CpuSampler,
    enter,
    isos::IsoLibrary,
};
use anyhow::{Result, bail};
use goldboot::registry::protocol::IsoRef;
use goldboot_image::ImageArch;
use rand::RngExt;
use std::{
    collections::HashMap,
    fs::OpenOptions,
    io::{self, BufRead, BufReader, Write},
    os::unix::net::UnixStream,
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
    Linux,
    Windows,
}

impl OsCategory {
    /// Convert to String representation for use in a Github release asset
    pub fn as_github_string(&self) -> String {
        match self {
            OsCategory::Darwin => "apple",
            OsCategory::Linux => "linux",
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

/// Detect the best acceleration type for the current hardware.
pub fn detect_accel() -> Accel {
    let kvm = std::env::var("CI").is_err()
        && cfg!(all(target_arch = "x86_64", target_os = "linux"))
        && std::fs::read_to_string("/proc/cpuinfo").is_ok_and(|cpuinfo| {
            ["vmx", "svm", "0xc0f"]
                .iter()
                .any(|flag| cpuinfo.contains(flag))
        });
    if kvm { Accel::Kvm } else { Accel::Tcg }
}

/// The acceleration a VM of the given architecture gets: none when disabled
/// or when it can't work because the guest is another architecture.
pub fn select_accel(arch: ImageArch, no_accel: bool) -> Result<Accel> {
    let native = match arch {
        ImageArch::I386 => matches!(std::env::consts::ARCH, "x86" | "x86_64"),
        _ => crate::builder::ovmf::qemu_arch(arch)? == std::env::consts::ARCH,
    };
    Ok(if no_accel || !native {
        Accel::Tcg
    } else {
        detect_accel()
    })
}

/// Command line that starts sshdog on a Windows guest from the drive attached
/// by [`QemuBuilder::prepare_ssh`], whatever letter the drive got.
pub const WINDOWS_START_SSH: &str = r"cmd /c for %d in (D E F G H I J K L M N O P Q R S T U V W X Y Z) do @if exist %d:\goldboot\start.cmd call %d:\goldboot\start.cmd";

/// What a Windows guest writes to the serial console once sshdog is up.
pub const WINDOWS_SSH_READY: &str = "goldboot: ssh ready";

/// Port sshdog listens on inside the guest. It's fixed so a VM resumed from
/// a checkpoint is still reachable; only the host side of the forward varies.
pub const SSHDOG_PORT: u16 = 2222;

/// Wraps a qemu process and provides easy access to VNC and SSH.
pub struct QemuProcess {
    pub process: Child,
    pub tpm_process: Option<Child>,
    pub ssh_port: u16,
    pub private_key: PathBuf,
    pub vnc: VncConnection,
    pub os_category: OsCategory,
    pub qmp_socket: PathBuf,
    cpu_logger_stop: Arc<AtomicBool>,
}

impl Drop for QemuProcess {
    fn drop(&mut self) {
        self.cpu_logger_stop.store(true, Ordering::Relaxed);

        // If the VM is still up, the build is ending early. Keep its last
        // screen around because it usually shows why.
        if matches!(self.process.try_wait(), Ok(None)) {
            self.vnc.save_last_screen();
        }
        self.vnc.session.detach_vm();

        // The registry outlives its builds, so reap the children as well as
        // killing them.
        debug!("Stopping Qemu process");
        self.process.kill().unwrap_or_default();
        let _ = self.process.wait();

        // Kill TPM emulator after the Qemu process
        if let Some(tpm_process) = self.tpm_process.as_mut() {
            debug!("Stopping TPM emulator");
            tpm_process.kill().unwrap_or_default();
            let _ = tpm_process.wait();
        }
    }
}

/// Make a child process die along with the thread that spawns it, so VMs
/// don't outlive a registry that exits without cleaning up.
pub(crate) fn die_with_parent(command: &mut Command) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            command.pre_exec(|| {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
}

/// Run a human monitor command (e.g. `savevm`) on the QEMU instance behind
/// the given QMP socket and return its response.
pub fn human_monitor_command(qmp_socket: &Path, command: &str) -> Result<String> {
    let mut stream = UnixStream::connect(qmp_socket)?;
    let mut reader = BufReader::new(stream.try_clone()?);

    // Read the QMP greeting banner
    let mut line = String::new();
    reader.read_line(&mut line)?;
    debug!(banner = %line.trim(), "QMP greeting");

    // Enter capabilities negotiation mode
    stream.write_all(b"{\"execute\": \"qmp_capabilities\"}\n")?;
    line.clear();
    reader.read_line(&mut line)?;
    debug!(response = %line.trim(), "QMP capabilities");

    let request = serde_json::json!({
        "execute": "human-monitor-command",
        "arguments": { "command-line": command },
    });
    stream.write_all(format!("{request}\n").as_bytes())?;

    // Skip asynchronous events (e.g. the STOP and RESUME around savevm) that
    // arrive ahead of the command's reply
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            bail!("QMP connection closed before replying to '{command}'");
        }
        if !line.contains("\"event\"") {
            break;
        }
        debug!(event = %line.trim(), "QMP event");
    }
    debug!(command, response = %line.trim(), "QMP response");

    if line.contains("Error") || line.contains("error") {
        bail!("QMP command '{command}' failed: {}", line.trim());
    }

    Ok(line)
}

/// Save a qcow2 snapshot of the VM behind the given QMP socket.
pub fn save_checkpoint(qmp_socket: &Path, name: &str) -> Result<()> {
    goldboot_image::validate_ref_segment(name)?;
    // savevm via human-monitor-command (simpler than the QMP savevm which
    // requires refcount table space to be pre-allocated)
    human_monitor_command(qmp_socket, &format!("savevm {name}"))?;
    Ok(())
}

/// Roll the VM behind the given QMP socket back to a snapshot.
pub fn load_checkpoint(qmp_socket: &Path, name: &str) -> Result<()> {
    goldboot_image::validate_ref_segment(name)?;
    human_monitor_command(qmp_socket, &format!("loadvm {name}"))?;
    Ok(())
}

impl QemuProcess {
    pub fn install_ssh(&mut self) -> Result<()> {
        #[rustfmt::skip]
        self.vnc.run(vec![
            // Mount the prepared filesystem
            enter!("mkdir /tmp/goldboot"),
            enter!("mount -t vfat /dev/vdb /tmp/goldboot"),

            // Spawn the temporary SSH server
            enter!(format!("/tmp/goldboot/sshdog {SSHDOG_PORT} /tmp/goldboot/host_key /tmp/goldboot/public_key")),
        ])?;

        Ok(())
    }

    pub fn ssh(&mut self, username: &str) -> Result<SshConnection> {
        SshConnection::new(username, &self.private_key, self.ssh_port, self.os_category)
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

    /// Shut the guest down over SSH: wipe its free space, take the final
    /// screenshot (unless `screenshot!()` already did), send the shutdown
    /// command, and wait for QEMU to exit.
    pub fn shutdown(mut self, mut ssh: SshConnection, command: &str) -> Result<()> {
        ssh.wipe_free()?;
        self.fallback_screenshot();
        ssh.send_shutdown(command)?;
        self.shutdown_wait()
    }

    pub fn shutdown_wait(mut self) -> Result<()> {
        info!("Waiting for shutdown");

        // Wait for QEMU to exit
        self.process.wait()?;
        debug!("Shutdown complete");
        Ok(())
    }
}

#[derive(Debug)]
pub struct QemuArgs {
    pub bios: Option<String>,
    pub loadvm: Option<String>,
    pub blockdev: Vec<String>,
    pub boot: String,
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
    pub firmware: &'a Firmware,
    /// The VM's own UEFI variable store, for split firmware
    pub vars_path: Option<&'a Path>,
    /// The qcow2 the VM boots from and writes to
    pub disk: &'a Path,
    pub vnc_port: u16,
    pub qmp_socket: &'a Path,
    pub resources: VmResources,
}

impl QemuArgs {
    pub fn new(hardware: Hardware) -> Self {
        // Windows has no virtio drivers out of the box, but it has NVMe ones
        let (disk_interface, disk_device) = match hardware.os_category {
            OsCategory::Darwin | OsCategory::Linux => ("virtio", None),
            OsCategory::Windows => (
                "none,id=disk0",
                Some(String::from("nvme,drive=disk0,serial=goldboot")),
            ),
        };
        let mut drive = vec![format!(
            "file={},if={disk_interface},cache=writeback,discard=ignore,format=qcow2",
            hardware.disk.display(),
        )];

        // Split firmware goes in flash next to the VM's own variable store;
        // a combined image is loaded with -bios, which keeps variables in
        // memory only.
        let bios = match hardware.vars_path {
            Some(vars_path) => {
                drive.push(format!(
                    "if=pflash,unit=0,format=raw,readonly=on,file={}",
                    hardware.firmware.code.display()
                ));
                drive.push(format!(
                    "if=pflash,unit=1,format=qcow2,file={}",
                    vars_path.display()
                ));
                None
            }
            None => Some(hardware.firmware.code.display().to_string()),
        };

        let (machine, cpu, vga, device) = match hardware.arch {
            // The virt machine has no legacy VGA or PS/2, so the screen and
            // keyboard VNC needs are PCI/USB devices
            ImageArch::Arm64 => (
                "virt",
                Some(match hardware.accel {
                    Accel::Kvm => "host",
                    Accel::Tcg => "max",
                }),
                "none",
                vec![
                    String::from("virtio-gpu-pci"),
                    String::from("qemu-xhci"),
                    String::from("usb-kbd"),
                ],
            ),
            // QEMU's default CPU model lacks instructions current OSes
            // require (e.g. POPCNT and SSE4.2 for Windows 11 24H2)
            _ => (
                "pc",
                match hardware.accel {
                    Accel::Kvm => Some("host"),
                    Accel::Tcg => None,
                },
                "std",
                vec![],
            ),
        };

        // Windows has no virtio drivers out of the box
        let nic = match hardware.os_category {
            OsCategory::Windows => "e1000e,netdev=user.0",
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
            boot: String::from("order=c"),
            cpu: cpu.map(String::from),
            device: [String::from(nic)]
                .into_iter()
                .chain(disk_device)
                .chain(device)
                .collect(),

            // The VM is only ever seen through VNC
            display: String::from("none"),

            drive,

            // This seems to be necessary for the EFI variables to persist
            global: vec![String::from("driver=cfi.pflash01,property=secure,value=on")],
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

    /// Add a USB tablet, which puts the guest's pointer where a VNC client
    /// points rather than moving it relative to where it was.
    pub fn add_tablet(&mut self) {
        if !self.device.iter().any(|d| d == "qemu-xhci") {
            self.device.push(String::from("qemu-xhci"));
        }
        self.device.push(String::from("usb-tablet"));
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
        push("boot", vec![val.boot]);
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
    ssh_host_key: PathBuf,
    vnc_port: u16,
    temp: PathBuf,
    os_category: OsCategory,
    qmp_socket: PathBuf,
    serial_socket: PathBuf,
}

impl QemuBuilder {
    pub fn new(worker: &Builder, os_category: OsCategory) -> Self {
        // TODO deterministic port for snapshots
        let ssh_port = rand::rng().random_range(10000..11000);
        let ssh_private_key =
            crate::builder::ssh::load_or_generate_key(&worker.ssh_dir.join("id")).unwrap();
        let ssh_host_key =
            crate::builder::ssh::load_or_generate_key(&worker.ssh_dir.join("host_key")).unwrap();
        let qmp_socket = worker.tmp.path().join("qmp.sock");
        let serial_socket = worker.tmp.path().join("serial.sock");
        let arch = worker.arch().expect("arch must be known");

        let mut args = QemuArgs::new(Hardware {
            arch,
            accel: worker.accel,
            os_category,
            firmware: worker
                .firmware
                .as_ref()
                .expect("firmware is resolved before building"),
            vars_path: worker.vars_path.as_deref(),
            disk: &worker.qcow_path,
            vnc_port: worker.vnc_port,
            qmp_socket: &qmp_socket,
            resources: worker.resources,
        });
        args.loadvm = worker.resume_from.clone();
        args.boot = String::from("once=d");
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
            ssh_port,
            ssh_private_key,
            ssh_host_key,
            temp: worker.tmp.path().to_path_buf(),
            vnc_port: worker.vnc_port,
            qmp_socket,
            serial_socket,
        }
    }

    /// Attach an ISO from the registry's library or the download cache.
    pub fn with_iso(mut self, iso: &Iso) -> Result<Self> {
        let path = match IsoRef::from_url(&iso.url) {
            Some(r) => self
                .isos
                .resolve(&r?, iso.checksum.as_deref())?
                .to_string_lossy()
                .to_string(),
            None => SourceCache::open(self.sources_dir.clone())?
                .get(iso.url.clone().to_string(), iso.checksum.clone())?,
        };
        self.args
            .drive
            .push(format!("file={path},media=cdrom,read-only=on"));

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
        let fs_path = self.sized_fat_image(files)?;
        self.args.drive.push(format!(
            "file={},if=virtio,read-only=on,format=raw",
            fs_path.display()
        ));
        Ok(self)
    }

    /// Create a temporary FAT filesystem with the given contents and attach
    /// it as a USB drive. Unlike a virtio drive, every OS can read it without
    /// extra drivers, and Windows Setup searches removable drives for its
    /// answer file (`Autounattend.xml`). Paths may contain `/` to create
    /// directories.
    pub fn usb_files(mut self, files: HashMap<String, Vec<u8>>) -> Result<Self> {
        let fs_path = self.sized_fat_image(files)?;
        let id = format!("usb{}", self.args.drive.len());
        self.args.drive.push(format!(
            "file={},if=none,id={id},format=raw,read-only=on",
            fs_path.display()
        ));
        if !self.args.device.iter().any(|d| d == "qemu-xhci") {
            self.args.device.push(String::from("qemu-xhci"));
        }
        self.args
            .device
            .push(format!("usb-storage,drive={id},removable=on"));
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
    fn sized_fat_image(&self, files: HashMap<String, Vec<u8>>) -> Result<PathBuf> {
        let size: u64 = files.values().map(|c| c.len() as u64).sum();
        self.fat_image(
            files,
            size + size / 8 + 1024 * 1024,
            fatfs::FormatVolumeOptions::new(),
        )
    }

    /// Create a temporary FAT filesystem with the given contents and append it
    /// to the invocation.
    pub fn floppy_files(mut self, files: HashMap<String, Vec<u8>>) -> Result<Self> {
        const FLOPPY_SIZE: u64 = 1474560;

        if files.values().map(|c| c.len() as u64).sum::<u64>() > FLOPPY_SIZE {
            bail!("Too large for floppy drive");
        }
        let fs_path = self.fat_image(
            files,
            FLOPPY_SIZE,
            fatfs::FormatVolumeOptions::new()
                .fat_type(fatfs::FatType::Fat12)
                .sectors_per_track(18),
        )?;

        // TODO dynamic f0
        self.args.device.push("floppy,drive=f0".to_string());
        self.args.blockdev.push(format!(
            "driver=file,node-name=f0,filename={}",
            fs_path.display()
        ));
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
    /// listens on port 22) rather than the bundled sshdog.
    pub fn forward_ssh(mut self, guest_port: u16) -> Self {
        self.args.netdev = vec![format!(
            "user,id=user.0,hostfwd=tcp::{}-:{}",
            self.ssh_port, guest_port
        )];
        self
    }

    /// Attach a drive holding sshdog and its keys, and forward the host's
    /// SSH port to it.
    ///
    /// On Linux the drive is virtio, and [`QemuProcess::install_ssh`] starts
    /// sshdog from a shell. On Windows it's a USB drive that also carries
    /// `goldboot\start.cmd`, which opens the firewall, starts sshdog, and
    /// writes [`WINDOWS_SSH_READY`] to the serial console; run it with
    /// [`WINDOWS_START_SSH`] (e.g. as a `FirstLogonCommands` entry).
    pub fn prepare_ssh(mut self) -> Result<Self> {
        let sshdog = crate::builder::ssh::download_sshdog(self.arch, self.os_category)?;
        let host_key = std::fs::read(&self.ssh_host_key)?;
        let public_key = std::fs::read(self.ssh_private_key.with_extension("pub"))?;

        self.args.netdev.clear();
        self.args.netdev.push(format!(
            "user,id=user.0,hostfwd=tcp::{}-:{SSHDOG_PORT}",
            self.ssh_port
        ));

        match self.os_category {
            OsCategory::Windows => {
                let start = format!(
                    "@echo off\r\n\
                     netsh advfirewall firewall add rule name=goldboot dir=in action=allow protocol=TCP localport={SSHDOG_PORT}\r\n\
                     start \"goldboot\" %~dp0sshdog.exe {SSHDOG_PORT} %~dp0host_key %~dp0public_key\r\n\
                     echo {WINDOWS_SSH_READY}> COM1\r\n"
                );
                self.usb_files(HashMap::from([
                    ("goldboot/sshdog.exe".to_string(), sshdog),
                    ("goldboot/host_key".to_string(), host_key),
                    ("goldboot/public_key".to_string(), public_key),
                    ("goldboot/start.cmd".to_string(), start.into_bytes()),
                ]))
            }
            _ => self.drive_files(HashMap::from([
                ("sshdog".to_string(), sshdog),
                ("host_key".to_string(), host_key),
                ("public_key".to_string(), public_key),
            ])),
        }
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
            die_with_parent(&mut command);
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

        // Start the VM
        let cmdline: Vec<String> = self.args.into();
        let mut command = Command::new(format!(
            "qemu-system-{}",
            crate::builder::ovmf::qemu_arch(self.arch)?
        ));
        command.args(cmdline.iter());
        die_with_parent(&mut command);
        let mut process = command.spawn()?;

        // Log QEMU CPU usage every 30 seconds from /proc/{pid}/stat
        let cpu_logger_stop = Arc::new(AtomicBool::new(false));
        {
            let pid = process.id();
            let stop = cpu_logger_stop.clone();
            std::thread::spawn(move || {
                let mut sampler = CpuSampler::default();
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_secs(30));
                    if stop.load(Ordering::Relaxed) {
                        break;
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

                    // Check process
                    match process.try_wait() {
                        Ok(Some(_)) => {
                            bail!("Qemu exited early")
                        }
                        Ok(None) => {
                            // Wait before trying again. Keep it short: some
                            // boot loaders only wait a few seconds for a key.
                            std::thread::sleep(Duration::from_secs(1));
                        }
                        Err(e) => break Err(e.into()),
                    }
                }
            }
        }?;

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
        });

        Ok(QemuProcess {
            process,
            tpm_process,
            ssh_port: self.ssh_port,
            private_key: self.ssh_private_key,
            vnc,
            os_category: self.os_category,
            qmp_socket: self.qmp_socket,
            cpu_logger_stop,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(os_category: OsCategory, resources: VmResources) -> Vec<String> {
        let firmware = Firmware {
            code: PathBuf::from("/fw/OVMF.fd"),
            vars_template: None,
        };
        QemuArgs::new(Hardware {
            arch: ImageArch::Amd64,
            accel: Accel::Tcg,
            os_category,
            firmware: &firmware,
            vars_path: None,
            disk: Path::new("/disk.qcow2"),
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

    #[test]
    fn cpus_and_memory() {
        let args = args(
            OsCategory::Linux,
            VmResources {
                cpus: 6,
                memory_mib: 6144,
            },
        );
        assert_eq!(flag(&args, "-m"), ["6144M"]);
        assert_eq!(flag(&args, "-smp"), ["6,sockets=1,cores=6,threads=1"]);
    }

    #[test]
    fn windows_disk_is_nvme() {
        let resources = VmResources::default_for(OsCategory::Windows);
        let windows = args(OsCategory::Windows, resources);
        assert!(flag(&windows, "-drive")[0].contains("if=none,id=disk0"));
        assert!(flag(&windows, "-device").contains(&"nvme,drive=disk0,serial=goldboot"));

        let linux = args(OsCategory::Linux, resources);
        assert!(flag(&linux, "-drive")[0].contains("if=virtio"));
        assert!(
            !flag(&linux, "-device")
                .iter()
                .any(|d| d.starts_with("nvme"))
        );
    }
}
