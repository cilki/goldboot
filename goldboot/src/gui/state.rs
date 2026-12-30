use crate::fs::{is_in_use, resize_partition_fs};
use crate::gpt::fit_to_disk;
use crate::gui::format;
use crate::registry::Client;
use crate::registry::protocol::RegistryImageEntry;
use anyhow::{Context, ensure};
use goldboot_image::{ImageHandle, Manifest, RangeReader};
use std::io::{Cursor, Read};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tracing::{debug, error, warn};

/// Where local images are, unless `$GOLDBOOT_IMAGE_DIR` says otherwise. The
/// init of goldboot.efi mounts the filesystem that has some here.
const IMAGE_DIR: &str = "/var/lib/goldboot/images";

/// What the user picked on the SelectImage screen.
#[derive(Debug, Clone, PartialEq)]
pub enum SelectedImage {
    /// A `.gb` file on this machine, identified by its SHA256 id.
    Local(String),
    /// An image on the registry the UI is connected to.
    Registry { name: String, tag: String },
    /// An image the registry is still building, by build id. Nothing can be
    /// done with it until the build finishes.
    Build {
        id: String,
        name: String,
        tag: String,
    },
}

/// The state of a block. A square of the grid that stands for several blocks
/// shows the greatest of their states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BlockState {
    /// Block was already correct, no write needed
    UpToDate,
    /// Not yet processed
    Pending,
    /// Hash matched
    Verified,
    /// Block was dirty and has been written
    Written,
    /// Currently being written, or read and hashed
    Active,
    /// Hash did not match (corruption)
    Failed,
}

/// The progress of writing an image to a device, or of verifying it.
pub struct WriteProgress {
    /// Per-cluster state
    pub block_states: Vec<BlockState>,
    /// Bytes per cluster
    block_size: u64,
    /// The device is verified against the image rather than written
    pub verifying: bool,
    /// The verification doesn't follow a write
    pub verify_only: bool,
    /// Post-write filesystem extension is in progress (indeterminate-duration
    /// step that runs after the per-block write loop completes).
    pub expanding_fs: bool,
    /// The operation finished and the user is asked what to do next
    pub finished: bool,
    /// Set if write or verify failed
    pub error: Option<String>,
    /// What went wrong after the image was written, which doesn't keep it
    /// from being used
    pub warning: Option<String>,
    /// When the operation started
    start_time: Instant,
    /// Final elapsed time when operation completes
    elapsed_final: Option<f64>,

    // Speed tracking: what was read and written since the last sample
    last_sample_time: Instant,
    bytes_read: u64,
    bytes_written: u64,
    /// Read speed in bytes/sec, updated each cluster
    pub read_speed: f64,
    /// Write speed in bytes/sec, updated each cluster
    pub write_speed: f64,
}

impl WriteProgress {
    pub fn new(cluster_count: usize, block_size: u64) -> Self {
        let now = Instant::now();
        Self {
            block_states: vec![BlockState::Pending; cluster_count],
            block_size,
            verifying: false,
            verify_only: false,
            expanding_fs: false,
            finished: false,
            error: None,
            warning: None,
            start_time: now,
            elapsed_final: None,
            last_sample_time: now,
            bytes_read: 0,
            bytes_written: 0,
            read_speed: 0.0,
            write_speed: 0.0,
        }
    }

    /// Called by the background thread for each cluster event. `event` is
    /// what `Manifest::write` or `Manifest::verify` passes to its
    /// callback: `None` when it starts on a cluster, then whether the cluster
    /// had to be written, or whether its hash matched. A write first reads
    /// every cluster, and reports the ones it has to write a second time.
    pub fn record_cluster(&mut self, idx: usize, event: Option<bool>) {
        self.block_states[idx] = match (event, self.verifying) {
            (None, _) => BlockState::Active,
            (Some(true), false) => BlockState::Written,
            (Some(false), false) => BlockState::UpToDate,
            (Some(true), true) => BlockState::Verified,
            (Some(false), true) => BlockState::Failed,
        };
        match self.block_states[idx] {
            BlockState::Written => self.bytes_written += self.block_size,
            BlockState::Active if self.verifying => return,
            _ => self.bytes_read += self.block_size,
        }

        // Update speed estimate every ~0.25 s
        let elapsed = self.last_sample_time.elapsed().as_secs_f64();
        if elapsed >= 0.25 {
            self.read_speed = std::mem::take(&mut self.bytes_read) as f64 / elapsed;
            self.write_speed = std::mem::take(&mut self.bytes_written) as f64 / elapsed;
            self.last_sample_time = Instant::now();
        }
    }

    /// How many blocks are in the given state.
    pub fn count(&self, state: BlockState) -> usize {
        self.block_states.iter().filter(|&&s| s == state).count()
    }

    pub fn percentage(&self) -> f32 {
        let total = self.block_states.len();
        if total == 0 {
            return 1.0;
        }
        let left = self.count(BlockState::Pending) + self.count(BlockState::Active);
        (total - left) as f32 / total as f32
    }

    pub fn elapsed_seconds(&self) -> f64 {
        self.elapsed_final
            .unwrap_or_else(|| self.start_time.elapsed().as_secs_f64())
    }
}

pub struct AppState {
    // Image selection
    pub images: Vec<ImageHandle>,
    pub selected_image: Option<SelectedImage>,

    // Device selection
    pub devices: Vec<block_utils::Device>,
    pub selected_device: Option<block_utils::Device>,

    // Confirmation
    pub confirm_progress: f32, // 0.0 to 1.0
    pub confirm_char: char,    // Random ASCII char to press 100 times

    /// Client of the registry the UI is connected to.
    pub registry_client: Option<Arc<Client>>,
    /// Images available from the registry.
    pub registry_images: Vec<RegistryImageEntry>,

    // Image writing progress (shared with write thread)
    pub write_progress: Option<Arc<Mutex<WriteProgress>>>,
    /// The local image last written. Its file is gone when that was to the
    /// disk it was on.
    written_image: Option<Arc<Manifest>>,

    /// Non-loopback IP addresses gathered once at startup, shown in the GUI corner.
    #[cfg(feature = "uki")]
    pub ip_addresses: Vec<String>,

    /// The boot menu, built at startup: the firmware's boot entries in
    /// `BootOrder` order, then bootloaders found on attached disks.
    #[cfg(feature = "uki")]
    pub boot_targets: Vec<crate::boot_scan::BootTarget>,
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

/// Post-write steps shared by the local and stream write paths: fit the GPT
/// to the device, extending the trailing partition to fill it, and resize the
/// filesystem inside. Boot entries are left to the post-write dialog.
///
/// `progress` is used to signal indeterminate-duration steps to the UI
/// (currently just `expanding_fs` around the filesystem resize).
fn post_write_hooks(
    device_path: &Path,
    progress: &Arc<Mutex<WriteProgress>>,
) -> anyhow::Result<()> {
    let extended = fit_to_disk(device_path, true)?;
    if let Some(ext) = &extended {
        if let Ok(mut p) = progress.lock() {
            p.expanding_fs = true;
        }
        let resize_result = resize_partition_fs(device_path, ext);
        if let Err(err) = &resize_result {
            warn!(error = ?err, "Failed to resize filesystem after partition extension");
        }
        if let Ok(mut p) = progress.lock() {
            p.expanding_fs = false;
            p.warning = resize_result
                .err()
                .map(|e| format!("The filesystem wasn't grown to fill the device: {e:#}"));
        }
    }

    Ok(())
}

/// This machine's non-loopback addresses, as shown in the GUI corner.
#[cfg(feature = "uki")]
pub(crate) fn collect_ip_addresses() -> Vec<String> {
    use std::net::IpAddr;

    let Ok(networks) = sysinfo::Networks::new_with_refreshed_list() else {
        return Vec::new();
    };
    let mut entries: Vec<(String, IpAddr)> = Vec::new();
    for (iface, net) in &networks {
        for ipnet in net.ip_networks() {
            if ipnet.addr.is_loopback() {
                continue;
            }
            if let IpAddr::V6(v6) = ipnet.addr {
                // Skip IPv6 link-local (fe80::/10)
                if v6.segments()[0] & 0xffc0 == 0xfe80 {
                    continue;
                }
            }
            entries.push((iface.to_string_lossy().into_owned(), ipnet.addr));
        }
    }
    // IPv4 first, then alphabetically by interface name for stable output.
    entries.sort_by(|a, b| {
        let a_is_v4 = matches!(a.1, IpAddr::V4(_));
        let b_is_v4 = matches!(b.1, IpAddr::V4(_));
        b_is_v4.cmp(&a_is_v4).then_with(|| a.0.cmp(&b.0))
    });
    entries
        .into_iter()
        .map(|(iface, addr)| format!("{iface}: {addr}"))
        .collect()
}

fn random_confirm_char() -> char {
    use rand::RngExt;
    rand::rng().sample(rand::distr::Uniform::new(b'a', b'z' + 1).unwrap()) as char
}

pub(crate) fn scan_block_devices() -> Vec<block_utils::Device> {
    let block_devices = match block_utils::get_block_devices() {
        Ok(devs) => devs,
        Err(e) => {
            warn!(error = ?e, "Failed to enumerate block devices");
            return Vec::new();
        }
    };
    debug!(count = block_devices.len(), "Found block devices");

    let devices = match block_utils::get_all_device_info(block_devices) {
        Ok(devs) => devs,
        Err(e) => {
            warn!(error = ?e, "Failed to query block device info");
            return Vec::new();
        }
    };

    let filtered: Vec<_> = devices
        .into_iter()
        .filter(|d| d.media_type != block_utils::MediaType::Loopback)
        .collect();
    debug!(
        count = filtered.len(),
        "Block devices after filtering loopbacks"
    );
    filtered
}

/// Find `.gb` files that can be written without a registry, such as the ones
/// `goldboot install --include` places on the ESP. Searches
/// `$GOLDBOOT_IMAGE_DIR` (default [`IMAGE_DIR`]).
pub(crate) fn scan_local_images() -> Vec<ImageHandle> {
    fn scan(dir: &Path, depth: usize, out: &mut Vec<ImageHandle>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            if path.is_dir() {
                if depth > 0 {
                    scan(&path, depth - 1, out);
                }
            } else if path.extension().and_then(|s| s.to_str()) == Some("gb") {
                match ImageHandle::open(&path) {
                    Ok(handle) => out.push(handle),
                    Err(e) => {
                        debug!(path = %path.display(), error = ?e, "Skipping unreadable image")
                    }
                }
            }
        }
    }

    let directory = std::env::var("GOLDBOOT_IMAGE_DIR").unwrap_or_else(|_| IMAGE_DIR.to_string());
    let mut images = Vec::new();
    scan(Path::new(&directory), 2, &mut images);
    debug!(count = images.len(), directory, "Found local images");
    images
}

impl AppState {
    pub fn new() -> Self {
        Self {
            images: scan_local_images(),
            selected_image: None,
            devices: Vec::new(),
            selected_device: None,
            confirm_progress: 0.0,
            confirm_char: random_confirm_char(),
            registry_client: None,
            registry_images: Vec::new(),
            write_progress: None,
            written_image: None,
            #[cfg(feature = "uki")]
            ip_addresses: collect_ip_addresses(),
            #[cfg(feature = "uki")]
            boot_targets: crate::boot_scan::scan_boot_targets(),
        }
    }

    /// Start over on the confirmation, with a new key to press.
    pub fn reset_confirm(&mut self) {
        self.confirm_progress = 0.0;
        self.confirm_char = random_confirm_char();
    }

    /// The local image with the given id.
    pub fn local_image(&self, id: &str) -> Option<&ImageHandle> {
        self.images.iter().find(|i| i.id == id)
    }

    /// The registry's image with the given name and tag.
    pub fn registry_image(&self, name: &str, tag: &str) -> Option<&RegistryImageEntry> {
        self.registry_images
            .iter()
            .find(|e| e.name == name && e.tag == tag)
    }

    /// Return the expanded byte size of the currently selected image, if one is selected.
    pub fn selected_image_size(&self) -> Option<u64> {
        match self.selected_image.as_ref()? {
            SelectedImage::Local(id) => self.local_image(id).map(|i| i.primary_header.size),
            SelectedImage::Registry { name, tag } => self.registry_image(name, tag).map(|e| e.size),
            SelectedImage::Build { .. } => None,
        }
    }

    /// The name the selected image is shown by.
    pub fn selected_image_label(&self) -> Option<String> {
        match self.selected_image.as_ref()? {
            SelectedImage::Local(id) => self.local_image(id).map(|i| i.primary_header.name_str()),
            SelectedImage::Registry { name, tag } | SelectedImage::Build { name, tag, .. } => {
                Some(format!("{name}:{tag}"))
            }
        }
    }

    /// The device an image was successfully written to, once the write is
    /// done (and not for a verify-only run).
    pub fn written_device(&self) -> Option<PathBuf> {
        let progress = self.write_progress.as_ref()?.lock().ok()?;
        if !progress.finished || progress.verify_only || progress.error.is_some() {
            return None;
        }
        self.selected_device_path().ok()
    }

    /// Load the selected image and spawn a background thread that writes it to the selected
    /// device, updating `write_progress` per cluster. Dispatches between
    /// local-file writes and streaming writes from a registry.
    pub fn start_write(&mut self) -> Result<(), String> {
        match self.selected_image.clone().ok_or("No image selected")? {
            SelectedImage::Local(id) => self.start_local_write(&id),
            SelectedImage::Registry { name, tag } => self.start_stream_write(name, tag),
            SelectedImage::Build { .. } => Err("The image is still being built".to_string()),
        }
    }

    fn start_local_write(&mut self, image_id: &str) -> Result<(), String> {
        let device = self.selected_device_path()?;
        let (path, manifest) = self.load_local_image(image_id)?;
        let manifest = Arc::new(manifest);
        self.written_image = Some(manifest.clone());
        let progress = self.new_progress(manifest.geometry());
        spawn_write(device, progress, move |device_path, record| {
            if !is_in_use(device_path)? {
                return manifest.write_from(&path, device_path, record);
            }
            // The image may be on the very disk it's written to, like the ones
            // `goldboot install` puts next to goldboot.efi
            manifest.write(
                |ranges| {
                    let clusters = read_into_memory(&path, ranges)?;
                    #[cfg(feature = "uki")]
                    unmount_images();
                    Ok(Cursor::new(clusters))
                },
                device_path,
                record,
            )
        });
        Ok(())
    }

    /// Stream an image from the currently-logged-in registry directly to
    /// the selected target device. Used for UKI mode (no local staging).
    fn start_stream_write(&mut self, name: String, tag: String) -> Result<(), String> {
        let device = self.selected_device_path()?;
        let client = self
            .registry_client
            .clone()
            .ok_or("Not logged in to a registry")?;

        // Fetch the manifest synchronously so we can build the progress
        // tracker before kicking off the streaming download.
        let manifest = client
            .fetch_manifest(&name, &tag)
            .map_err(|e| e.to_string())?;
        let progress = self.new_progress(manifest.geometry());
        spawn_write(device, progress, move |device_path, record| {
            client.stream_write(&name, &tag, &manifest, device_path, record)
        });
        Ok(())
    }

    /// Spawn a background thread that verifies the device against the image by
    /// hashing each block, either after writing it or (`verify_only`) without.
    /// Only supported for local image files; registry-streamed images
    /// rely on the per-block hash check already done during write.
    pub fn start_verify(&mut self, verify_only: bool) -> Result<(), String> {
        let image_id = self.selected_local_id()?;
        let device_path = self.selected_device_path()?;
        let manifest = match &self.written_image {
            Some(manifest) if !verify_only => manifest.clone(),
            _ => Arc::new(self.load_local_image(&image_id)?.1),
        };
        let progress = self.new_progress(manifest.geometry());
        if let Ok(mut p) = progress.lock() {
            p.verifying = true;
            p.verify_only = verify_only;
        }
        spawn(progress, move |record| {
            manifest.verify(&device_path, record)
        });
        Ok(())
    }

    /// The id of the selected image, which must be a local file to be verified.
    fn selected_local_id(&self) -> Result<String, String> {
        match self.selected_image.clone().ok_or("No image selected")? {
            SelectedImage::Local(id) => Ok(id),
            SelectedImage::Registry { .. } => {
                Err("Verify is not supported for registry images".to_string())
            }
            SelectedImage::Build { .. } => Err("The image is still being built".to_string()),
        }
    }

    /// The selected device's path.
    fn selected_device_path(&self) -> Result<PathBuf, String> {
        let device = self.selected_device.as_ref().ok_or("No device selected")?;
        Ok(PathBuf::from(format!("/dev/{}", device.name)))
    }

    /// The path and manifest of the local image with the given id.
    fn load_local_image(&self, image_id: &str) -> Result<(PathBuf, Manifest), String> {
        let image = self
            .local_image(image_id)
            .ok_or("Selected image not found")?;
        let manifest = ImageHandle::open(&image.path)
            .and_then(|image| image.load(None))
            .map_err(|e| e.to_string())?;
        Ok((image.path.clone(), manifest))
    }

    /// Start tracking a new operation over an image of the given
    /// [`Manifest::geometry`].
    fn new_progress(&mut self, (clusters, block_size): (usize, u64)) -> Arc<Mutex<WriteProgress>> {
        let progress = Arc::new(Mutex::new(WriteProgress::new(clusters, block_size)));
        self.write_progress = Some(progress.clone());
        progress
    }
}

/// Read ranges of an image's file that is about to be overwritten.
fn read_into_memory(image: &Path, ranges: Vec<Range<u64>>) -> anyhow::Result<Vec<u8>> {
    /// What to leave for writing the image. Running out of memory halfway
    /// through would leave the disk with neither system.
    const RESERVE: u64 = 256 << 20;

    let needed: u64 = ranges.iter().map(|range| range.end - range.start).sum();
    let mut system = sysinfo::System::new()?;
    system.refresh_memory();
    let available = system.available_memory().saturating_sub(RESERVE);
    ensure!(
        needed <= available,
        "The disk is in use, so the image has to be read into memory before the disk is \
         overwritten. That takes {}, but only {} is available. Nothing was written: use an \
         image on another drive or in a registry.",
        format::size(needed),
        format::size(available),
    );

    let mut clusters = Vec::with_capacity(needed as usize);
    RangeReader::open(image, ranges)?
        .read_to_end(&mut clusters)
        .context("Failed to read the image into memory")?;
    ensure!(clusters.len() as u64 == needed, "The image is incomplete");
    Ok(clusters)
}

/// Unmount the filesystem the images are on, so that the kernel can go by the
/// new partitions once its disk is overwritten.
#[cfg(feature = "uki")]
fn unmount_images() {
    match std::process::Command::new("umount").arg(IMAGE_DIR).status() {
        Ok(status) if status.success() => {}
        result => warn!(?result, "Failed to unmount {IMAGE_DIR}"),
    }
}

/// On a background thread, run `write` to the device at `device_path` and
/// then [`post_write_hooks`], recording each cluster event in `progress`.
fn spawn_write<W>(device_path: PathBuf, progress: Arc<Mutex<WriteProgress>>, write: W)
where
    W: FnOnce(&Path, &dyn Fn(usize, Option<bool>)) -> anyhow::Result<()> + Send + 'static,
{
    spawn(progress.clone(), move |record| {
        write(&device_path, record)?;
        post_write_hooks(&device_path, &progress)
    });
}

/// Run `operation` on a background thread, recording each cluster event and
/// the outcome in `progress`.
fn spawn<O>(progress: Arc<Mutex<WriteProgress>>, operation: O)
where
    O: FnOnce(&dyn Fn(usize, Option<bool>)) -> anyhow::Result<()> + Send + 'static,
{
    std::thread::spawn(move || {
        let result = operation(&|idx, event| {
            if let Ok(mut p) = progress.lock() {
                p.record_cluster(idx, event);
            }
        });

        if let Ok(mut p) = progress.lock() {
            p.elapsed_final = Some(p.start_time.elapsed().as_secs_f64());
            if let Err(e) = result {
                error!(verifying = p.verifying, error = ?e, "The operation failed");
                p.error = Some(format!("{e:#}"));
            }
            p.finished = true;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_mean_what_the_operation_does() {
        let mut progress = WriteProgress::new(4, 512);
        progress.record_cluster(0, Some(true));
        progress.record_cluster(1, Some(false));
        progress.record_cluster(2, None);
        use BlockState::*;
        assert_eq!(progress.block_states, [Written, UpToDate, Active, Pending]);
        assert_eq!(progress.percentage(), 0.5);

        let mut progress = WriteProgress::new(4, 512);
        progress.verifying = true;
        progress.record_cluster(0, Some(true));
        progress.record_cluster(1, Some(false));
        progress.record_cluster(2, None);
        assert_eq!(progress.block_states, [Verified, Failed, Active, Pending]);
        assert_eq!(progress.percentage(), 0.5);
    }

    #[test]
    fn image_ranges_are_read_into_memory() {
        let mut image = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut image, b"0123456789").unwrap();
        let read = |ranges: &[Range<u64>]| read_into_memory(image.path(), ranges.to_vec());

        assert_eq!(read(&[1..3, 6..10]).unwrap(), b"126789");
        // Nothing may be missing by the time the disk is written
        assert!(read(&[1..3, 6..11]).is_err());
        let error = read(&[0..1 << 60]).unwrap_err().to_string();
        assert!(error.contains("Nothing was written"), "{error}");
    }

    /// A write that fails still finishes, so the UI offers a way out of it,
    /// but there's no written device to install a boot entry on.
    #[test]
    fn failed_writes_finish() {
        let mut state = AppState::new();
        state.selected_device = Some(block_utils::Device {
            id: None,
            name: "goldboot-test".into(),
            media_type: block_utils::MediaType::Unknown,
            device_type: block_utils::DeviceType::Disk,
            capacity: 0,
            fs_type: block_utils::FilesystemType::Unknown,
            serial_number: None,
            logical_block_size: None,
            physical_block_size: None,
        });
        let progress = state.new_progress((1, 512));
        let device = state.selected_device_path().unwrap();
        spawn_write(device, progress.clone(), |_, _| {
            Err(anyhow::anyhow!("disk is gone").context("write failed"))
        });

        let start = Instant::now();
        while !progress.lock().unwrap().finished {
            assert!(start.elapsed().as_secs() < 10, "the write never finished");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            progress.lock().unwrap().error.as_deref(),
            Some("write failed: disk is gone")
        );
        assert_eq!(state.written_device(), None);

        progress.lock().unwrap().error = None;
        assert!(state.written_device().is_some());
    }
}
