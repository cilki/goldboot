//! Boots images from the library in throwaway VMs, to try them out before
//! deploying them to hardware.
//!
//! A VM boots from a qcow2 overlay whose backing file is the image expanded
//! into a raw disk. The guest's writes only ever reach the overlay, which is
//! deleted along with the rest of the VM's files when the VM stops. The raw
//! disks are read-only, cached, and shared by every VM of the same image; a
//! cached disk is deleted once its image is no longer in the library.

use crate::{
    builder::{
        find_open_port,
        ovmf::{self, Firmware},
        qemu::{self, Hardware, OsCategory, QemuArgs},
        vnc::{self, VncScreenshot},
    },
    cpu::CpuSampler,
    storage::Storage,
};
use anyhow::{Context, Result, anyhow, bail};
use goldboot::registry::protocol::{PowerAction, TestVmState, TestVmStatus};
use goldboot_image::{HeaderEncryptionType, ImageArch, ImageHandle};
use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    fs::File,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tracing::{error, info, warn};

/// How many stopped VMs stay listed before the oldest are forgotten.
const MAX_FINISHED_VMS: usize = 10;

/// How often a VM's thread checks whether it was asked to stop.
const POLL_INTERVAL: Duration = Duration::from_millis(200);

/// Registry-wide test VM settings.
#[derive(Clone, Debug, Default)]
pub struct TestVmConfig {
    /// Disable virtual machine acceleration even when available
    pub no_accel: bool,

    /// UEFI firmware to use instead of what the system provides, by
    /// architecture
    pub firmware: Vec<(ImageArch, Firmware)>,
}

/// Why a VM could not be started.
#[derive(Debug)]
pub enum StartError {
    /// There's no such image in the library.
    NotFound(String),
    /// The image can't be booted.
    Invalid(String),
    Internal(anyhow::Error),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StartError::NotFound(message) | StartError::Invalid(message) => {
                write!(f, "{message}")
            }
            StartError::Internal(e) => write!(f, "{e:#}"),
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// How to reach a running VM from the registry host.
#[derive(Clone, Debug)]
pub struct RunningVm {
    pub pid: u32,
    pub vnc_port: u16,
    pub qmp_socket: PathBuf,
}

struct Inner {
    state: TestVmState,
    progress: Option<u8>,
    error: Option<String>,
    finished: Option<u64>,
    running: Option<RunningVm>,
}

/// A VM booted from an image in the library.
pub struct TestVm {
    pub id: String,
    pub name: String,
    pub tag: String,
    /// Creation time (Unix seconds)
    pub created: u64,
    inner: Mutex<Inner>,
    stop: AtomicBool,
    cpu: Mutex<CpuSampler>,
}

impl TestVm {
    fn new(id: String, name: String, tag: String) -> Self {
        Self {
            id,
            name,
            tag,
            created: unix_now(),
            inner: Mutex::new(Inner {
                state: TestVmState::Preparing,
                progress: None,
                error: None,
                finished: None,
                running: None,
            }),
            stop: AtomicBool::new(false),
            cpu: Mutex::new(CpuSampler::default()),
        }
    }

    pub fn status(&self) -> TestVmStatus {
        let inner = self.inner.lock().unwrap();
        let cpu_usage = inner
            .running
            .as_ref()
            .and_then(|vm| self.cpu.lock().unwrap().sample(vm.pid).ok());
        TestVmStatus {
            id: self.id.clone(),
            name: self.name.clone(),
            tag: self.tag.clone(),
            state: inner.state,
            progress: inner.progress,
            error: inner.error.clone(),
            cpu_usage,
            created: self.created,
            finished: inner.finished,
        }
    }

    pub fn state(&self) -> TestVmState {
        self.inner.lock().unwrap().state
    }

    /// The VM's QEMU process, while it has one.
    pub fn running(&self) -> Option<RunningVm> {
        self.inner.lock().unwrap().running.clone()
    }

    /// Stop the VM, discarding everything the guest wrote. A VM whose disk
    /// is still being prepared stops once the disk is ready.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    fn stop_requested(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Capture the VM's screen.
    pub fn screen(&self) -> Result<VncScreenshot> {
        let vm = self
            .running()
            .ok_or_else(|| anyhow!("the VM isn't running"))?;
        vnc::capture(vm.vnc_port)
    }

    /// Press the VM's reset or power button.
    pub fn power(&self, action: PowerAction) -> Result<()> {
        let vm = self
            .running()
            .ok_or_else(|| anyhow!("the VM isn't running"))?;
        let command = match action {
            PowerAction::Reset => "system_reset",
            PowerAction::Powerdown => "system_powerdown",
        };
        qemu::human_monitor_command(&vm.qmp_socket, command)?;
        Ok(())
    }

    fn set_progress(&self, percent: u8) {
        self.inner.lock().unwrap().progress = Some(percent);
    }

    fn set_running(&self, vm: RunningVm) {
        let mut inner = self.inner.lock().unwrap();
        inner.state = TestVmState::Running;
        inner.progress = None;
        inner.running = Some(vm);
    }

    fn finish(&self, result: &Result<()>) {
        let mut inner = self.inner.lock().unwrap();
        inner.running = None;
        inner.progress = None;
        inner.finished = Some(unix_now());
        match result {
            Ok(()) => inner.state = TestVmState::Stopped,
            Err(e) => {
                inner.state = TestVmState::Failed;
                inner.error = Some(format!("{e:#}"));
            }
        }
    }
}

/// The raw disks images are expanded into, shared by the VMs booting them.
struct BaseCache {
    dir: PathBuf,
    /// Number of VMs using (or preparing) each disk, which keeps it from
    /// being pruned
    users: Mutex<HashMap<PathBuf, usize>>,
    /// Held while a disk is expanded, so that VMs of the same image wait for
    /// one copy instead of each writing their own
    locks: Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>,
}

/// A VM's claim on a cached disk.
struct BaseLease<'a> {
    cache: &'a BaseCache,
    path: PathBuf,
}

impl Drop for BaseLease<'_> {
    fn drop(&mut self) {
        let mut users = self.cache.users.lock().unwrap();
        if let Some(count) = users.get_mut(&self.path) {
            *count -= 1;
            if *count == 0 {
                users.remove(&self.path);
            }
        }
    }
}

impl BaseCache {
    /// Where the disk of the given image is cached. The image's content ID
    /// is part of the name so an image replaced under the same tag gets a
    /// disk of its own.
    fn path(&self, name: &str, tag: &str, content_id: &str) -> PathBuf {
        self.dir.join(name).join(format!("{tag}-{content_id}.raw"))
    }

    /// Claim the disk of the given (loaded) image, expanding it first if it
    /// isn't cached yet. `progress` receives the percentage written.
    fn acquire(
        &self,
        image: &ImageHandle,
        name: &str,
        tag: &str,
        progress: impl Fn(u8),
    ) -> Result<BaseLease<'_>> {
        let path = self.path(name, tag, &image.id);
        *self.users.lock().unwrap().entry(path.clone()).or_default() += 1;
        let lease = BaseLease { cache: self, path };

        let lock = self
            .locks
            .lock()
            .unwrap()
            .entry(lease.path.clone())
            .or_default()
            .clone();
        let _expanding = lock.lock().unwrap();
        if lease.path.exists() {
            return Ok(lease);
        }

        info!(image = %format!("{name}:{tag}"), path = %lease.path.display(), "Expanding image for test VMs");
        let partial = partial_path(&lease.path);
        let expanded = (|| -> Result<()> {
            std::fs::create_dir_all(
                lease
                    .path
                    .parent()
                    .expect("cached disks are in a directory"),
            )?;
            let total = image
                .digest_table
                .as_ref()
                .map(|t| t.digest_table.len())
                .unwrap_or(0)
                .max(1);
            let last = Cell::new(None);
            image.write(&partial, false, |cluster, written| {
                if written.is_some() {
                    let percent = ((cluster + 1) * 100 / total).min(100) as u8;
                    if last.replace(Some(percent)) != Some(percent) {
                        progress(percent);
                    }
                }
            })?;
            // VMs only ever read it
            std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o444))?;
            std::fs::rename(&partial, &lease.path)?;
            Ok(())
        })();
        if expanded.is_err() {
            let _ = std::fs::remove_file(&partial);
        }
        expanded.context("failed to expand the image into a disk")?;
        Ok(lease)
    }

    /// Delete the cached disks that aren't in the given set and that no VM
    /// is using, along with leftovers of interrupted expansions.
    fn prune(&self, wanted: &HashSet<PathBuf>) -> Result<()> {
        // Held throughout, so no VM can claim a disk while it's deleted
        let users = self.users.lock().unwrap();
        for name_entry in std::fs::read_dir(&self.dir)? {
            let name_dir = name_entry?.path();
            if !name_dir.is_dir() {
                continue;
            }
            for entry in std::fs::read_dir(&name_dir)? {
                let path = entry?.path();
                let disk = match path.extension().and_then(|e| e.to_str()) {
                    Some("partial") => path.with_extension(""),
                    _ => path.clone(),
                };
                if users.contains_key(&disk) || (disk == path && wanted.contains(&path)) {
                    continue;
                }
                info!(path = %path.display(), "Deleting cached test VM disk");
                std::fs::remove_file(&path)?;
            }
            // Only succeeds once the directory is empty
            let _ = std::fs::remove_dir(&name_dir);
        }
        Ok(())
    }
}

fn partial_path(path: &Path) -> PathBuf {
    let mut partial = path.as_os_str().to_owned();
    partial.push(".partial");
    PathBuf::from(partial)
}

/// Create a qcow2 that reads through to the given raw disk and holds every
/// write itself.
fn create_overlay(base: &Path, overlay: &Path) -> Result<()> {
    // qemu-img would take a relative backing path as relative to the overlay
    let base = std::fs::canonicalize(base)?;
    let output = Command::new("qemu-img")
        .args(["create", "-f", "qcow2", "-F", "raw", "-b"])
        .arg(&base)
        .arg(overlay)
        .output()
        .context("failed to run qemu-img")?;
    if !output.status.success() {
        bail!(
            "Failed to create the VM's disk: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// The last lines QEMU wrote, to explain why it failed.
fn log_tail(path: &Path) -> String {
    let log = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = log.lines().collect();
    lines[lines.len().saturating_sub(5)..].join("\n")
}

pub struct VmManager {
    /// Files of the running VMs: `<data_dir>/.build/vms/run/<id>`
    run_dir: PathBuf,
    bases: BaseCache,
    storage: Arc<Storage>,
    config: TestVmConfig,
    /// Oldest first
    vms: Mutex<Vec<Arc<TestVm>>>,
}

impl VmManager {
    pub fn new(data_dir: &Path, storage: Arc<Storage>, config: TestVmConfig) -> Result<Arc<Self>> {
        let work_dir = data_dir.join(".build").join("vms");

        // Overlays left behind by VMs that died with the previous registry
        // process hold nothing anyone can get back to
        let run_dir = work_dir.join("run");
        if run_dir.exists() {
            std::fs::remove_dir_all(&run_dir)
                .with_context(|| format!("remove {}", run_dir.display()))?;
        }
        std::fs::create_dir_all(&run_dir)
            .with_context(|| format!("create {}", run_dir.display()))?;

        let base_dir = work_dir.join("base");
        std::fs::create_dir_all(&base_dir)
            .with_context(|| format!("create {}", base_dir.display()))?;

        let manager = Arc::new(Self {
            run_dir,
            bases: BaseCache {
                dir: base_dir,
                users: Mutex::new(HashMap::new()),
                locks: Mutex::new(HashMap::new()),
            },
            storage,
            config,
            vms: Mutex::new(Vec::new()),
        });
        manager.prune_disks();
        Ok(manager)
    }

    pub fn get(&self, id: &str) -> Option<Arc<TestVm>> {
        self.vms
            .lock()
            .unwrap()
            .iter()
            .find(|vm| vm.id == id)
            .cloned()
    }

    pub fn list(&self) -> Vec<Arc<TestVm>> {
        self.vms.lock().unwrap().clone()
    }

    /// Delete the cached disks of images that are no longer in the library.
    /// Blocks on the filesystem.
    pub fn prune_disks(&self) {
        let wanted = || -> Result<HashSet<PathBuf>> {
            let mut wanted = HashSet::new();
            for (name, tag) in self.storage.list()? {
                match ImageHandle::open(self.storage.image_path(&name, &tag)?) {
                    Ok(image) => {
                        wanted.insert(self.bases.path(&name, &tag, &image.id));
                    }
                    Err(e) => {
                        warn!(error = ?e, image = %format!("{name}:{tag}"), "skipping unreadable image")
                    }
                }
            }
            Ok(wanted)
        };
        if let Err(e) = wanted().and_then(|wanted| self.bases.prune(&wanted)) {
            warn!(error = ?e, "Failed to prune cached test VM disks");
        }
    }

    /// Boot the given image from the library. Returns once the VM's thread
    /// is running; the VM itself starts once its disk is ready.
    pub fn start(
        self: &Arc<Self>,
        name: &str,
        tag: &str,
    ) -> std::result::Result<Arc<TestVm>, StartError> {
        let path = self
            .storage
            .image_path(name, tag)
            .map_err(|e| StartError::Invalid(format!("{e:#}")))?;
        if !path.exists() {
            return Err(StartError::NotFound(format!(
                "no image {name}:{tag} in the registry"
            )));
        }
        let image = ImageHandle::open(&path)
            .map_err(|e| StartError::Invalid(format!("unreadable image: {e:#}")))?;
        if image.primary_header.encryption_type != HeaderEncryptionType::None {
            return Err(StartError::Invalid(
                "encrypted images are not yet supported by the registry".into(),
            ));
        }
        let firmware = ovmf::resolve(image.primary_header.arch, &self.config.firmware)
            .map_err(StartError::Internal)?;

        let vm = Arc::new(TestVm::new(
            crate::builds::BuildManager::new_id(),
            name.to_string(),
            tag.to_string(),
        ));
        {
            let mut vms = self.vms.lock().unwrap();

            // Forget the oldest stopped VMs
            let mut excess = vms
                .iter()
                .filter(|vm| !vm.state().is_active())
                .count()
                .saturating_sub(MAX_FINISHED_VMS - 1);
            vms.retain(|vm| {
                if excess > 0 && !vm.state().is_active() {
                    excess -= 1;
                    false
                } else {
                    true
                }
            });
            vms.push(vm.clone());
        }

        let manager = self.clone();
        let thread_vm = vm.clone();
        std::thread::Builder::new()
            .name(format!("vm-{}", vm.id))
            .spawn(move || manager.run(thread_vm, path, firmware))
            .map_err(|e| StartError::Internal(e.into()))?;
        Ok(vm)
    }

    /// The body of a VM's thread.
    fn run(&self, vm: Arc<TestVm>, image_path: PathBuf, firmware: Firmware) {
        let image = format!("{}:{}", vm.name, vm.tag);
        info!(vm = %vm.id, image = %image, "Starting test VM");

        let dir = self.run_dir.join(&vm.id);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.boot(&vm, &image_path, &firmware, &dir)
        }))
        .unwrap_or_else(|panic| {
            let message = panic
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_string());
            Err(anyhow!("the VM panicked: {message}"))
        });

        // Everything the guest wrote goes with the overlay
        if let Err(e) = std::fs::remove_dir_all(&dir) {
            if e.kind() != std::io::ErrorKind::NotFound {
                warn!(error = ?e, dir = %dir.display(), "Failed to delete the test VM's files");
            }
        }
        match &result {
            Ok(()) => info!(vm = %vm.id, image = %image, "Test VM stopped"),
            Err(e) => error!(vm = %vm.id, image = %image, "Test VM failed: {e:#}"),
        }
        vm.finish(&result);

        // The image may have been deleted while the VM was using its disk
        self.prune_disks();
    }

    fn boot(&self, vm: &TestVm, image_path: &Path, firmware: &Firmware, dir: &Path) -> Result<()> {
        let mut image = ImageHandle::open(image_path)?;
        image.load(None)?;
        let arch = image.primary_header.arch;

        // The same hardware the image was built on, so it boots the same way
        let os_category = image
            .primary_header
            .elements
            .first()
            .map(|element| OsCategory::from_os_name(&element.os()))
            .unwrap_or(OsCategory::Linux);

        let base = self.bases.acquire(&image, &vm.name, &vm.tag, |percent| {
            vm.set_progress(percent)
        })?;
        if vm.stop_requested() {
            return Ok(());
        }

        std::fs::create_dir_all(dir)?;
        let overlay = dir.join("overlay.qcow2");
        create_overlay(&base.path, &overlay)?;

        // A fresh variable store, like the empty NVRAM of new hardware
        let vars_path = match &firmware.vars_template {
            Some(template) => {
                let path = dir.join("vars.qcow2");
                ovmf::create_vars(template, &path)?;
                Some(path)
            }
            None => None,
        };

        let vnc_port = find_open_port(5900, 5999);
        let qmp_socket = dir.join("qmp.sock");
        let mut args = QemuArgs::new(Hardware {
            arch,
            accel: qemu::select_accel(arch, self.config.no_accel)?,
            os_category,
            firmware,
            vars_path: vars_path.as_deref(),
            disk: &overlay,
            vnc_port,
            qmp_socket: &qmp_socket,
        });
        args.name = format!("goldboot-{}", vm.id);
        args.add_tablet();

        let log_path = dir.join("qemu.log");
        let log = File::create(&log_path)?;
        let mut command = Command::new(format!("qemu-system-{}", ovmf::qemu_arch(arch)?));
        command
            .args(Vec::<String>::from(args))
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        qemu::die_with_parent(&mut command);
        let mut child = command.spawn().context("failed to start QEMU")?;
        info!(vm = %vm.id, pid = child.id(), vnc_port, "Test VM running");

        vm.set_running(RunningVm {
            pid: child.id(),
            vnc_port,
            qmp_socket,
        });

        let status = loop {
            if let Some(status) = child.try_wait()? {
                break Some(status);
            }
            if vm.stop_requested() {
                child.kill().unwrap_or_default();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(POLL_INTERVAL);
        };
        // The disk is in use until QEMU is gone
        drop(base);

        match status {
            Some(status) if !status.success() => {
                bail!("QEMU exited with {status}: {}", log_tail(&log_path))
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use goldboot_image::test_support::build_synthetic_image;

    fn manager(data_dir: &Path) -> Arc<VmManager> {
        let storage = Arc::new(Storage::new(data_dir).unwrap());
        VmManager::new(data_dir, storage, TestVmConfig::default()).unwrap()
    }

    #[test]
    fn images_are_expanded_once_and_pruned_when_deleted() {
        let data_dir = tempfile::tempdir().unwrap();
        let manager = manager(data_dir.path());

        let blocks = vec![vec![0x42u8; 4096], vec![0u8; 4096], vec![0x17u8; 4096]];
        std::fs::create_dir_all(data_dir.path().join("img")).unwrap();
        let image_path = data_dir.path().join("img/v1.gb");
        build_synthetic_image(&image_path, &blocks, 4096, None, None).unwrap();

        let mut image = ImageHandle::open(&image_path).unwrap();
        image.load(None).unwrap();
        let progress = Mutex::new(Vec::new());
        let lease = manager
            .bases
            .acquire(&image, "img", "v1", |p| progress.lock().unwrap().push(p))
            .unwrap();
        assert_eq!(std::fs::read(&lease.path).unwrap(), blocks.concat());
        assert_eq!(progress.lock().unwrap().last(), Some(&100));
        assert!(
            std::fs::metadata(&lease.path)
                .unwrap()
                .permissions()
                .readonly()
        );

        // A second VM shares the disk without expanding it again
        let progress = Mutex::new(Vec::new());
        let second = manager
            .bases
            .acquire(&image, "img", "v1", |p| progress.lock().unwrap().push(p))
            .unwrap();
        assert_eq!(second.path, lease.path);
        assert!(progress.lock().unwrap().is_empty());
        drop(second);

        // Disks of images in the library are kept
        manager.prune_disks();
        assert!(lease.path.exists());

        // So are disks in use, even when their image is gone
        manager.storage.delete("img", "v1").unwrap();
        manager.prune_disks();
        assert!(lease.path.exists());

        let path = lease.path.clone();
        drop(lease);
        manager.prune_disks();
        assert!(!path.exists());
        assert!(!path.parent().unwrap().exists());
    }

    #[test]
    fn leftovers_are_cleaned_up_at_startup() {
        let data_dir = tempfile::tempdir().unwrap();
        let run = data_dir.path().join(".build/vms/run/abc");
        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(run.join("overlay.qcow2"), b"changes").unwrap();
        let partial = data_dir
            .path()
            .join(".build/vms/base/img/v1-00.raw.partial");
        std::fs::create_dir_all(partial.parent().unwrap()).unwrap();
        std::fs::write(&partial, b"half").unwrap();

        manager(data_dir.path());
        assert!(!run.exists());
        assert!(!partial.exists());
    }

    #[test]
    fn start_rejects_missing_and_encrypted_images() {
        let data_dir = tempfile::tempdir().unwrap();
        let manager = manager(data_dir.path());

        assert!(matches!(
            manager.start("img", "v1"),
            Err(StartError::NotFound(_))
        ));
        assert!(matches!(
            manager.start("..", "v1"),
            Err(StartError::Invalid(_))
        ));

        std::fs::create_dir_all(data_dir.path().join("img")).unwrap();
        build_synthetic_image(
            &data_dir.path().join("img/v1.gb"),
            &[vec![1u8; 4096]],
            4096,
            Some("secret"),
            None,
        )
        .unwrap();
        let Err(StartError::Invalid(message)) = manager.start("img", "v1") else {
            panic!("expected encrypted images to be refused");
        };
        assert!(message.contains("encrypted"), "{message}");
        assert!(manager.list().is_empty());
    }

    #[test]
    fn os_categories_follow_the_element_os() {
        assert!(matches!(
            OsCategory::from_os_name("Windows11"),
            OsCategory::Windows
        ));
        assert!(matches!(
            OsCategory::from_os_name("AlpineLinux"),
            OsCategory::Linux
        ));
    }
}
