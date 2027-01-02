//! Boots images from the library in throwaway VMs, to try them out before
//! deploying them to hardware.
//!
//! A VM boots from a qcow2 overlay whose backing file is the image expanded
//! into a raw disk. The guest's writes only ever reach the overlay, which is
//! deleted along with the rest of the VM's files when the VM stops. The raw
//! disks are read-only, cached, and shared by every VM of the same image; a
//! cached disk is deleted once its image is no longer in the library.
//!
//! A VM only runs while someone is looking at it: it stops once the last
//! client of its display disconnects, or when none connects in time.

use crate::{
    api::{ApiError, images::existing_image},
    builder::{
        VmConfig,
        ovmf::{self, Firmware},
        ports::{ReservedPort, VNC_PORTS},
        qemu::{self, DiskBus, Hardware, OsCategory, QemuArgs},
        resources::VmResources,
        vnc::{self, VncScreenshot},
    },
    builds::{BuildManager, catch_panic, push_forgetting_oldest, unix_now},
    cpu::CpuSampler,
    storage::Storage,
};
use anyhow::{Context, Result, anyhow};
use goldboot::registry::protocol::{PowerAction, TestVmState, TestVmStatus};
use goldboot_image::{HeaderEncryptionType, ImageHandle, qcow::qemu_img};
use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    fs::File,
    net::{Ipv4Addr, TcpStream},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tracing::{error, info, warn};

/// How many stopped VMs stay listed before the oldest are forgotten.
const MAX_FINISHED_VMS: usize = 10;

/// How often a VM's thread checks whether it was asked to stop.
const POLL_INTERVAL: Duration = Duration::from_millis(200);

/// How long a running VM waits for the first client of its display before
/// it's stopped: whoever started it is gone.
const VIEWER_TIMEOUT: Duration = Duration::from_secs(30);

/// How to reach a running VM from the registry host.
#[derive(Clone, Debug)]
pub struct RunningVm {
    pub pid: u32,
    pub vnc_port: u16,
    pub qmp_socket: PathBuf,
}

/// The clients of a VM's display.
#[derive(Default)]
struct Viewers {
    /// How many are connected
    connected: usize,
    /// Whether one ever connected
    seen: bool,
    /// When the VM started running
    running_since: Option<Instant>,
}

impl Viewers {
    /// Whether nobody is looking at the VM anymore, or ever did in the time
    /// they had.
    fn gone(&self, now: Instant) -> bool {
        if self.connected > 0 {
            return false;
        }
        self.seen
            || self
                .running_since
                .is_some_and(|since| now.duration_since(since) >= VIEWER_TIMEOUT)
    }
}

/// A client of a VM's display. The VM stops once its last one is dropped.
pub struct Viewer(Arc<TestVm>);

impl Drop for Viewer {
    fn drop(&mut self) {
        self.0.inner.lock().unwrap().viewers.connected -= 1;
    }
}

struct Inner {
    /// What clients are told, except for the CPU usage
    status: TestVmStatus,
    running: Option<RunningVm>,
    cpu: CpuSampler,
    viewers: Viewers,
}

/// A VM booted from an image in the library.
pub struct TestVm {
    pub id: String,
    pub name: String,
    pub tag: String,
    inner: Mutex<Inner>,
    stop: AtomicBool,
}

impl TestVm {
    fn new(id: String, name: String, tag: String) -> Self {
        Self {
            inner: Mutex::new(Inner {
                status: TestVmStatus {
                    id: id.clone(),
                    name: name.clone(),
                    tag: tag.clone(),
                    state: TestVmState::Preparing,
                    progress: None,
                    error: None,
                    cpu_usage: None,
                    created: unix_now(),
                    finished: None,
                },
                running: None,
                cpu: CpuSampler::default(),
                viewers: Viewers::default(),
            }),
            stop: AtomicBool::new(false),
            id,
            name,
            tag,
        }
    }

    pub fn status(&self) -> TestVmStatus {
        let mut inner = self.inner.lock().unwrap();
        let pid = inner.running.as_ref().map(|vm| vm.pid);
        TestVmStatus {
            cpu_usage: pid.and_then(|pid| inner.cpu.sample(pid).ok()),
            ..inner.status.clone()
        }
    }

    pub fn state(&self) -> TestVmState {
        self.inner.lock().unwrap().status.state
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

    /// Count a client of the VM's display, for as long as the result lives.
    pub fn attach(self: &Arc<Self>) -> Viewer {
        let mut inner = self.inner.lock().unwrap();
        inner.viewers.connected += 1;
        inner.viewers.seen = true;
        Viewer(self.clone())
    }

    /// Whether the VM's display has no clients left, or got none in time.
    fn abandoned(&self) -> bool {
        self.inner.lock().unwrap().viewers.gone(Instant::now())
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
        self.inner.lock().unwrap().status.progress = Some(percent);
    }

    fn set_running(&self, vm: RunningVm) {
        let mut inner = self.inner.lock().unwrap();
        inner.status.state = TestVmState::Running;
        inner.status.progress = None;
        inner.running = Some(vm);
        inner.viewers.running_since = Some(Instant::now());
    }

    fn finish(&self, result: &Result<()>) {
        let mut inner = self.inner.lock().unwrap();
        inner.running = None;
        inner.status.progress = None;
        inner.status.finished = Some(unix_now());
        match result {
            Ok(()) => inner.status.state = TestVmState::Stopped,
            Err(e) => {
                inner.status.state = TestVmState::Failed;
                inner.status.error = Some(format!("{e:#}"));
            }
        }
    }
}

/// The raw disks images are expanded into, shared by the VMs booting them.
struct BaseCache {
    dir: PathBuf,
    /// A lock for each disk, held while the disk is expanded, so that VMs of
    /// the same image wait for one copy instead of each writing their own.
    /// Every VM using (or preparing) a disk has a reference to its lock,
    /// which keeps the disk from being pruned.
    disks: Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>,
}

/// A VM's claim on a cached disk.
struct BaseLease {
    path: PathBuf,
    _lock: Arc<Mutex<()>>,
}

impl BaseCache {
    /// Where the disk of the given image is cached. The image's content ID
    /// is part of the name so an image replaced under the same tag gets a
    /// disk of its own.
    fn path(&self, name: &str, tag: &str, content_id: &str) -> PathBuf {
        self.dir.join(name).join(format!("{tag}-{content_id}.raw"))
    }

    /// Claim the disk of the given image, expanding it first if it isn't
    /// cached yet. `progress` receives the percentage written.
    fn acquire(
        &self,
        image: &ImageHandle,
        name: &str,
        tag: &str,
        progress: impl Fn(u8),
    ) -> Result<BaseLease> {
        let path = self.path(name, tag, &image.id);
        let lock = self
            .disks
            .lock()
            .unwrap()
            .entry(path.clone())
            .or_default()
            .clone();
        let lease = BaseLease {
            path,
            _lock: lock.clone(),
        };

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
            let manifest = image.load(None)?;
            let (total, _) = manifest.geometry();
            // Blocks are finished in another order than they have on the disk
            let finished = Cell::new(0);
            let last = Cell::new(None);
            manifest.write_from(&image.path, &partial, |_, written| {
                if written.is_some() {
                    finished.update(|blocks| blocks + 1);
                    let percent = (finished.get() * 100 / total) as u8;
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
        let mut disks = self.disks.lock().unwrap();
        disks.retain(|_, lock| Arc::strong_count(lock) > 1);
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
                if disks.contains_key(&disk) || (disk == path && wanted.contains(&path)) {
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
    qemu_img(&[
        &"create", &"-f", &"qcow2", &"-F", &"raw", &"-b", &base, &overlay,
    ])
    .context("failed to create the VM's disk")
}

pub struct VmManager {
    /// Files of the running VMs: `<data_dir>/.build/vms/run/<id>`
    run_dir: PathBuf,
    bases: BaseCache,
    storage: Arc<Storage>,
    config: Arc<VmConfig>,
    /// Oldest first
    vms: Mutex<Vec<Arc<TestVm>>>,
}

impl VmManager {
    pub fn new(data_dir: &Path, storage: Arc<Storage>, config: Arc<VmConfig>) -> Result<Arc<Self>> {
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
                disks: Mutex::new(HashMap::new()),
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
    pub fn start(self: &Arc<Self>, name: &str, tag: &str) -> Result<Arc<TestVm>, ApiError> {
        let path = existing_image(&self.storage, name, tag)?;
        let image = ImageHandle::open(&path)
            .map_err(|e| ApiError::bad_request(format!("unreadable image: {e:#}")))?;
        if image.primary_header.encryption_type != HeaderEncryptionType::None {
            return Err(ApiError::bad_request(
                "encrypted images are not yet supported by the registry",
            ));
        }
        let os = image
            .primary_header
            .elements
            .first()
            .map(|element| element.os())
            .unwrap_or_default();
        let firmware = ovmf::resolve_for(&os, image.primary_header.arch, &self.config.firmware)?;

        let vm = Arc::new(TestVm::new(
            BuildManager::new_id(),
            name.to_string(),
            tag.to_string(),
        ));
        push_forgetting_oldest(
            &mut self.vms.lock().unwrap(),
            vm.clone(),
            MAX_FINISHED_VMS,
            |vm| vm.state().is_active(),
        );

        let manager = self.clone();
        let thread_vm = vm.clone();
        std::thread::Builder::new()
            .name(format!("vm-{}", vm.id))
            .spawn(move || manager.run(thread_vm, image, os, firmware))?;
        Ok(vm)
    }

    /// The body of a VM's thread.
    fn run(&self, vm: Arc<TestVm>, image: ImageHandle, os: String, firmware: Option<Firmware>) {
        let name = format!("{}:{}", vm.name, vm.tag);
        info!(vm = %vm.id, image = %name, "Starting test VM");

        let dir = self.run_dir.join(&vm.id);
        let result = catch_panic("the VM", || {
            self.boot(&vm, &image, &os, firmware.as_ref(), &dir)
        });

        // Everything the guest wrote goes with the overlay
        if let Err(e) = std::fs::remove_dir_all(&dir) {
            if e.kind() != std::io::ErrorKind::NotFound {
                warn!(error = ?e, dir = %dir.display(), "Failed to delete the test VM's files");
            }
        }
        match &result {
            Ok(()) => info!(vm = %vm.id, image = %name, "Test VM stopped"),
            Err(e) => error!(vm = %vm.id, image = %name, "Test VM failed: {e:#}"),
        }
        vm.finish(&result);

        // The image may have been deleted while the VM was using its disk
        self.prune_disks();
    }

    fn boot(
        &self,
        vm: &TestVm,
        image: &ImageHandle,
        os: &str,
        firmware: Option<&Firmware>,
        dir: &Path,
    ) -> Result<()> {
        let arch = image.primary_header.arch;
        let os_category = OsCategory::from_os_name(os);

        let base = self
            .bases
            .acquire(image, &vm.name, &vm.tag, |percent| vm.set_progress(percent))?;
        if vm.stop_requested() {
            return Ok(());
        }

        std::fs::create_dir_all(dir)?;
        let overlay = dir.join("overlay.qcow2");
        create_overlay(&base.path, &overlay)?;

        // A fresh variable store, like the empty NVRAM of new hardware
        let vars_path = match firmware.and_then(|firmware| firmware.vars_template.as_ref()) {
            Some(template) => {
                let path = dir.join("vars.qcow2");
                qemu::create_qcow2(template, &path)?;
                Some(path)
            }
            None => None,
        };

        // Reserved until the VM stops
        let reserved_port = ReservedPort::new(VNC_PORTS)?;
        let vnc_port = reserved_port.get();
        let qmp_socket = dir.join("qmp.sock");
        // The same hardware the image was built on, so it boots the same way
        let mut args = QemuArgs::new(Hardware {
            arch,
            accel: qemu::select_accel(arch, self.config.no_accel),
            os_category,
            firmware,
            vars_path: vars_path.as_deref(),
            disk: &overlay,
            disk_bus: DiskBus::for_os(os),
            vnc_port,
            qmp_socket: &qmp_socket,
            // Images don't record the CPUs and memory they were built with
            resources: VmResources::default_for(os_category).fit_host(),
        });
        args.name = format!("goldboot-{}", vm.id);
        args.add_tablet();

        let log_path = dir.join("qemu.log");
        let log = File::create(&log_path)?;
        let mut child = args
            .command(arch)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()
            .context("failed to start QEMU")?;
        info!(vm = %vm.id, pid = child.id(), vnc_port, "Test VM started");

        let mut listening = false;
        let mut disk_checked = Instant::now();
        let exit = loop {
            if let Some(exit) = qemu::qemu_exit(child.id(), &log_path) {
                break exit;
            }
            // Only running once its display can be opened: a client that
            // tried before that would be the VM's last
            if !listening && TcpStream::connect((Ipv4Addr::LOCALHOST, vnc_port)).is_ok() {
                listening = true;
                vm.set_running(RunningVm {
                    pid: child.id(),
                    vnc_port,
                    qmp_socket: qmp_socket.clone(),
                });
            }
            if disk_checked.elapsed() >= qemu::DISK_CHECK_INTERVAL {
                disk_checked = Instant::now();
                if let Err(error) = qemu::check_disk(&qmp_socket) {
                    child.kill().unwrap_or_default();
                    break Err(error);
                }
            }
            if vm.stop_requested() {
                child.kill().unwrap_or_default();
                break Ok(());
            }
            if vm.abandoned() {
                info!(vm = %vm.id, "Nobody is looking at the test VM; stopping it");
                child.kill().unwrap_or_default();
                break Ok(());
            }
            std::thread::sleep(POLL_INTERVAL);
        };
        // The disk is in use until QEMU is gone
        child.wait()?;
        drop(base);
        exit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use goldboot_image::test_support::build_synthetic_image;

    fn manager(data_dir: &Path) -> Arc<VmManager> {
        let storage = Arc::new(Storage::new(data_dir).unwrap());
        VmManager::new(data_dir, storage, Arc::default()).unwrap()
    }

    #[test]
    fn images_are_expanded_once_and_pruned_when_deleted() {
        let data_dir = tempfile::tempdir().unwrap();
        let manager = manager(data_dir.path());

        // Finished in another order: the zeros are there from the start, and the
        // last block is written along with the first
        let blocks = [0x42u8, 0x17, 0, 0x42].map(|byte| vec![byte; 4096]);
        std::fs::create_dir_all(data_dir.path().join("img")).unwrap();
        let image_path = data_dir.path().join("img/v1.gb");
        build_synthetic_image(&image_path, &blocks, 4096, None, None).unwrap();

        let image = ImageHandle::open(&image_path).unwrap();
        let progress = Mutex::new(Vec::new());
        let lease = manager
            .bases
            .acquire(&image, "img", "v1", |p| progress.lock().unwrap().push(p))
            .unwrap();
        assert_eq!(std::fs::read(&lease.path).unwrap(), blocks.concat());
        assert_eq!(*progress.lock().unwrap(), [25, 50, 75, 100]);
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
            Err(ApiError(StatusCode::NOT_FOUND, _))
        ));
        assert!(matches!(
            manager.start("..", "v1"),
            Err(ApiError(StatusCode::BAD_REQUEST, _))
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
        let Err(ApiError(StatusCode::BAD_REQUEST, message)) = manager.start("img", "v1") else {
            panic!("expected encrypted images to be refused");
        };
        assert!(message.contains("encrypted"), "{message}");
        assert!(manager.list().is_empty());
    }

    #[test]
    fn vms_stop_once_nobody_looks_at_them() {
        let vm = Arc::new(TestVm::new("abc".into(), "img".into(), "v1".into()));
        let gone_after = |vm: &TestVm, time: Duration| {
            let inner = vm.inner.lock().unwrap();
            let since = inner.viewers.running_since.unwrap_or_else(Instant::now);
            inner.viewers.gone(since + time)
        };

        // Not while the disk is prepared, however long that takes
        assert!(!gone_after(&vm, VIEWER_TIMEOUT * 10));

        vm.set_running(RunningVm {
            pid: 0,
            vnc_port: 0,
            qmp_socket: PathBuf::new(),
        });
        assert!(!vm.abandoned());
        assert!(!gone_after(&vm, VIEWER_TIMEOUT - Duration::from_secs(1)));
        // Whoever started it never opened its display
        assert!(gone_after(&vm, VIEWER_TIMEOUT));

        // It lasts as long as its display has a client
        let first = vm.attach();
        let second = vm.attach();
        assert!(!gone_after(&vm, VIEWER_TIMEOUT * 10));
        drop(first);
        assert!(!vm.abandoned());
        drop(second);
        assert!(vm.abandoned());
    }

    #[test]
    fn os_categories_follow_the_element_os() {
        assert!(matches!(
            OsCategory::from_os_name("Windows11"),
            OsCategory::Windows
        ));
        assert!(matches!(
            OsCategory::from_os_name("FreeBsd"),
            OsCategory::FreeBsd
        ));
        assert!(matches!(
            OsCategory::from_os_name("AlpineLinux"),
            OsCategory::Linux
        ));
    }
}
