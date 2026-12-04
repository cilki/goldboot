use crate::{
    builder::{
        Builder,
        serial::SerialConnection,
        session::{BuildSession, VmHandle},
        ssh::SshConnection,
        vnc::VncConnection,
    },
    enter,
};
use anyhow::{Result, bail};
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
use tracing::{debug, info, trace};

use super::{options::iso::Iso, sources::SourceCache};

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

/// Supported VM hardware acceleration.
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
    if std::env::var("CI").is_ok() {
        return Accel::Tcg;
    }
    if cfg!(target_arch = "x86_64") {
        if cfg!(target_os = "linux") {
            match Command::new("grep")
                .arg("-Eq")
                .arg("vmx|svm|0xc0f")
                .arg("/proc/cpuinfo")
                .status()
            {
                Ok(status) => {
                    if let Some(code) = status.code() {
                        if code == 0 { Accel::Kvm } else { Accel::Tcg }
                    } else {
                        Accel::Tcg
                    }
                }
                Err(_) => Accel::Tcg,
            }
        } else {
            Accel::Tcg
        }
    } else {
        Accel::Tcg
    }
}

pub fn mimic_hardware() {}

/// Command line that starts sshdog on a Windows guest from the drive attached
/// by [`QemuBuilder::prepare_ssh`], whatever letter the drive got.
pub const WINDOWS_START_SSH: &str = r"cmd /c for %d in (D E F G H I J K L M N O P Q R S T U V W X Y Z) do @if exist %d:\goldboot\start.cmd call %d:\goldboot\start.cmd";

/// What a Windows guest writes to the serial console once sshdog is up.
pub const WINDOWS_SSH_READY: &str = "goldboot: ssh ready";

/// Port sshdog listens on inside the guest. It's fixed so a VM resumed from
/// a checkpoint is still reachable; only the host side of the forward varies.
const SSHDOG_PORT: u16 = 2222;

/// Wraps a qemu process and provides easy access to VNC and SSH.
pub struct QemuProcess {
    pub arch: ImageArch,
    pub process: Child,
    pub tpm_process: Option<Child>,
    pub ssh_port: u16,
    pub private_key: PathBuf,
    pub host_key: PathBuf,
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
fn die_with_parent(command: &mut Command) {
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
        let mut ssh = SshConnection::new(username, &self.private_key, self.ssh_port)?;
        ssh.os = self.os_category;
        Ok(ssh)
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

impl From<QemuArgs> for Vec<String> {
    fn from(val: QemuArgs) -> Self {
        let mut cmdline = vec![
            String::from("-name"),
            val.name.clone(),
            String::from("-m"),
            val.memory.clone(),
            String::from("-boot"),
            val.boot.clone(),
            String::from("-display"),
            val.display.clone(),
            String::from("-smp"),
            val.smp.clone(),
            String::from("-machine"),
            val.machine.clone(),
            String::from("-rtc"),
            String::from("base=utc"),
        ];

        if let Some(loadvm) = &val.loadvm {
            cmdline.push(String::from("-loadvm"));
            cmdline.push(loadvm.clone());
        }

        if let Some(bios) = &val.bios {
            cmdline.push(String::from("-bios"));
            cmdline.push(bios.clone());
        }

        if let Some(cpu) = &val.cpu {
            cmdline.push(String::from("-cpu"));
            cmdline.push(cpu.clone());
        }

        if let Some(smbios) = &val.smbios {
            cmdline.push(String::from("-smbios"));
            cmdline.push(smbios.clone());
        }

        for usbdevice in &val.usbdevice {
            cmdline.push(String::from("-usbdevice"));
            cmdline.push(usbdevice.clone());
        }

        for global in &val.global {
            cmdline.push(String::from("-global"));
            cmdline.push(global.to_string());
        }

        for drive in &val.drive {
            cmdline.push(String::from("-drive"));
            cmdline.push(drive.to_string());
        }

        for netdev in &val.netdev {
            cmdline.push(String::from("-netdev"));
            cmdline.push(netdev.to_string());
        }

        for vnc in &val.vnc {
            cmdline.push(String::from("-vnc"));
            cmdline.push(vnc.to_string());
        }

        for blockdev in &val.blockdev {
            cmdline.push(String::from("-blockdev"));
            cmdline.push(blockdev.to_string());
        }

        for chardev in &val.chardev {
            cmdline.push(String::from("-chardev"));
            cmdline.push(chardev.to_string());
        }

        for serial in &val.serial {
            cmdline.push(String::from("-serial"));
            cmdline.push(serial.to_string());
        }

        for mon in &val.mon {
            cmdline.push(String::from("-mon"));
            cmdline.push(mon.to_string());
        }

        for tpmdev in &val.tpmdev {
            cmdline.push(String::from("-tpmdev"));
            cmdline.push(tpmdev.to_string());
        }

        for device in &val.device {
            cmdline.push(String::from("-device"));
            cmdline.push(device.to_string());
        }

        cmdline.push(String::from("-vga"));
        cmdline.push(val.vga.to_string());

        trace!("QEMU cmdline: {:?}", &cmdline);
        cmdline
    }
}

pub struct QemuBuilder {
    arch: ImageArch,
    args: QemuArgs,
    session: Arc<BuildSession>,
    sources_dir: PathBuf,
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

        // Add the output image as a drive
        // TODO nvme?
        let mut drive = vec![format!(
            "file={},if={},cache=writeback,discard=ignore,format=qcow2",
            worker.qcow_path.display(),
            match os_category {
                OsCategory::Darwin => "virtio",
                OsCategory::Linux => "virtio",
                OsCategory::Windows => "ide",
            },
        )];

        // Split firmware goes in flash next to the VM's own variable store;
        // a combined image is loaded with -bios, which keeps variables in
        // memory only.
        let firmware = worker
            .firmware
            .as_ref()
            .expect("firmware is resolved before building");
        let bios = match &worker.vars_path {
            Some(vars_path) => {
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
            None => Some(firmware.code.display().to_string()),
        };

        let (machine, cpu, vga, device) = match arch {
            // The virt machine has no legacy VGA or PS/2, so the screen and
            // keyboard VNC needs are PCI/USB devices
            ImageArch::Arm64 => (
                "virt",
                Some(match worker.accel {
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
                match worker.accel {
                    Accel::Kvm => Some("host"),
                    Accel::Tcg => None,
                },
                "std",
                vec![],
            ),
        };

        // Windows has no virtio drivers out of the box
        let nic = match os_category {
            OsCategory::Windows => "e1000e,netdev=user.0",
            _ => "virtio-net,netdev=user.0",
        };

        Self {
            args: QemuArgs {
                bios,
                loadvm: worker.resume_from.clone(),
                blockdev: vec![],
                chardev: vec![format!(
                    "socket,id=qmp,path={},server=on,wait=off",
                    qmp_socket.display()
                )],
                mon: vec![String::from("chardev=qmp,mode=control")],
                tpmdev: vec![],
                boot: String::from("once=d"),
                cpu: cpu.map(String::from),
                device: [String::from(nic)]
                    .into_iter()
                    .chain(device)
                    .collect(),

                // The VM is only ever seen through VNC
                display: String::from("none"),

                drive,

                // This seems to be necessary for the EFI variables to persist
                global: vec![String::from("driver=cfi.pflash01,property=secure,value=on")],
                machine: format!("type={machine},accel={}", worker.accel),

                // Default to 4GB of memory
                memory: String::from("4G"),
                name: String::from("goldboot"),
                netdev: vec!["user,id=user.0".into()],
                serial: vec![format!(
                    "unix:{},server=on,wait=off",
                    serial_socket.display()
                )],
                smbios: None,
                smp: String::from("4,sockets=1,cores=4,threads=1"),
                usbdevice: vec![],
                vnc: vec![format!("127.0.0.1:{}", worker.vnc_port % 5900)],
                vga: String::from(vga),
            },
            arch,
            session: worker.session.clone(),
            sources_dir: worker.work_dir.join("sources"),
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

    /// Attach ISO from cache.
    pub fn with_iso(mut self, iso: &Iso) -> Result<Self> {
        self.args.drive.push(format!(
            "file={},media=cdrom,read-only=on",
            SourceCache::open(self.sources_dir.clone())?
                .get(iso.url.clone().to_string(), iso.checksum.clone())?
        ));

        Ok(self)
    }

    /// Append a "-drive" argument to the invocation.
    pub fn drive(mut self, arg: &str) -> Self {
        // TODO validate
        // arg.split(',')
        self.args.drive.push(arg.to_string());
        self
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
        let fs_path = self.fat_image(files)?;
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
        let fs_path = self.fat_image(files)?;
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

    /// Format a FAT filesystem image holding the given files.
    fn fat_image(&self, files: HashMap<String, Vec<u8>>) -> Result<PathBuf> {
        let fs_name: String = rand::rng()
            .sample_iter(&rand::distr::Alphanumeric)
            .take(12)
            .map(char::from)
            .collect();
        let fs_path = self.temp.join(fs_name);

        // Add a buffer of extra space for the filesystem's own structures
        let mut fs_size: u64 = files.values().map(|c| c.len() as u64).sum();
        fs_size += fs_size / 8 + 1024 * 1024;

        debug!(
            fs_path = ?fs_path,
            fs_size, "Formatting FAT filesystem"
        );
        {
            let fs_file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&fs_path)?;
            fs_file.set_len(fs_size)?;

            fatfs::format_volume(
                fscommon::BufStream::new(fs_file),
                fatfs::FormatVolumeOptions::new(),
            )?;

            let fs_file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(false)
                .open(&fs_path)?;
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
        }

        Ok(fs_path)
    }

    /// Create a temporary FAT filesystem with the given contents and append it
    /// to the invocation.
    pub fn floppy_files(mut self, files: HashMap<String, Vec<u8>>) -> Result<Self> {
        const FLOPPY_SIZE: u64 = 1474560;

        let fs_name: String = rand::rng()
            .sample_iter(&rand::distr::Alphanumeric)
            .take(12)
            .map(char::from)
            .collect();
        let fs_path = self.temp.join(fs_name);

        let fs_size: u64 = files.values().map(|c| c.len() as u64).sum();
        if fs_size > FLOPPY_SIZE {
            bail!("Too large for floppy drive");
        }

        debug!(
            fs_path = ?fs_path,
            fs_size, "Formatting FAT filesystem"
        );
        {
            let fs_file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&fs_path)?;

            fs_file.set_len(FLOPPY_SIZE)?;

            fatfs::format_volume(
                fscommon::BufStream::new(fs_file),
                fatfs::FormatVolumeOptions::new()
                    .fat_type(fatfs::FatType::Fat12)
                    .sectors_per_track(18),
            )?;

            let fs_file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(false)
                .open(&fs_path)?;
            let fs = fatfs::FileSystem::new(fs_file, fatfs::FsOptions::new())?;
            let root_dir = fs.root_dir();

            for (path, content) in &files {
                let mut file = root_dir.create_file(path)?;
                file.write_all(content)?;
            }
        }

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
                let clk_tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
                let mut prev_ticks: Option<u64> = None;
                let mut prev_time = Instant::now();
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_secs(30));
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                        Ok(s) => s,
                        Err(_) => break, // process has exited
                    };
                    let fields: Vec<&str> = stat.split_whitespace().collect();
                    if fields.len() <= 15 {
                        continue;
                    }
                    if let (Ok(utime), Ok(stime)) =
                        (fields[13].parse::<u64>(), fields[14].parse::<u64>())
                    {
                        let total_ticks = utime + stime;
                        let now = Instant::now();
                        if let Some(prev) = prev_ticks {
                            let delta_ticks = total_ticks.saturating_sub(prev) as f64;
                            let delta_secs = now.duration_since(prev_time).as_secs_f64();
                            let cpu_pct = (delta_ticks / clk_tck) / delta_secs * 100.0;
                            info!(pid, cpu_pct = format!("{:.1}%", cpu_pct), "QEMU CPU usage");
                        }
                        prev_ticks = Some(total_ticks);
                        prev_time = now;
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
            arch: self.arch,
            process,
            tpm_process,
            ssh_port: self.ssh_port,
            private_key: self.ssh_private_key,
            host_key: self.ssh_host_key,
            vnc,
            os_category: self.os_category,
            qmp_socket: self.qmp_socket,
            cpu_logger_stop,
        })
    }
}
