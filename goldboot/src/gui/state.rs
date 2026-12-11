use crate::fs::resize_partition_fs;
use crate::gpt::{extend_last_partition, fixup_backup_gpt};
use crate::registry::Client;
use crate::registry::protocol::RegistryImageEntry;
use goldboot_image::ImageHandle;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tracing::{debug, warn};

/// What the user picked on the SelectImage screen.
#[derive(Debug, Clone, PartialEq)]
pub enum SelectedImage {
    /// A `.gb` file on this machine, identified by its SHA256 id.
    Local(String),
    /// An image on a remote registry, identified by `host`, `name`, `tag`.
    Registry {
        host: String,
        name: String,
        tag: String,
    },
    /// An image the registry is still building, by build id. Nothing can be
    /// done with it until the build finishes.
    Build {
        id: String,
        name: String,
        tag: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BlockState {
    /// Not yet processed
    Pending,
    /// Currently being written
    Writing,
    /// Block was already correct, no write needed
    UpToDate,
    /// Block was dirty and has been written
    Written,
    /// Currently being read and hashed
    Verifying,
    /// Hash matched
    Verified,
    /// Hash did not match (corruption)
    Failed,
}

pub struct WriteProgress {
    /// Total number of clusters
    pub cluster_count: usize,
    /// Bytes per cluster
    pub block_size: u64,
    /// Per-cluster state
    pub block_states: Vec<BlockState>,
    /// Write (or verify) thread has finished
    pub done: bool,
    /// Verification pass is running
    pub verifying: bool,
    /// True if this is a verify-only operation (no write)
    pub verify_only: bool,
    /// Post-write filesystem extension is in progress (indeterminate-duration
    /// step that runs after the per-block write loop completes).
    pub expanding_fs: bool,
    /// The operation finished and the user is asked what to do next
    pub finished: bool,
    /// Set if write or verify failed
    pub error: Option<String>,
    /// When the operation started
    pub start_time: Instant,
    /// Final elapsed time when operation completes
    pub elapsed_final: Option<f64>,

    // Speed tracking
    bytes_read_total: u64,
    bytes_written_total: u64,
    last_sample_time: Instant,
    last_bytes_read: u64,
    last_bytes_written: u64,
    /// Read speed in bytes/sec, updated each cluster
    pub read_speed: f64,
    /// Write speed in bytes/sec, updated each cluster
    pub write_speed: f64,
}

impl WriteProgress {
    pub fn new(cluster_count: usize, block_size: u64) -> Self {
        let now = Instant::now();
        Self {
            cluster_count,
            block_size,
            block_states: vec![BlockState::Pending; cluster_count],
            done: false,
            verifying: false,
            verify_only: false,
            expanding_fs: false,
            finished: false,
            error: None,
            start_time: now,
            elapsed_final: None,
            bytes_read_total: 0,
            bytes_written_total: 0,
            last_sample_time: now,
            last_bytes_read: 0,
            last_bytes_written: 0,
            read_speed: 0.0,
            write_speed: 0.0,
        }
    }

    /// Called by the write thread for each cluster event.
    /// `state` matches the `ImageHandle::write` callback convention:
    /// - `None`        — cluster is dirty and is now being written
    /// - `Some(true)`  — cluster has been written
    /// - `Some(false)` — cluster was already up to date
    pub fn record_cluster(&mut self, idx: usize, state: Option<bool>) {
        self.block_states[idx] = match state {
            None => BlockState::Writing,
            Some(true) => BlockState::Written,
            Some(false) => BlockState::UpToDate,
        };

        // Only update byte counters and speeds on completion events, not on Writing signal
        if let Some(was_dirty) = state {
            self.bytes_read_total += self.block_size;
            if was_dirty {
                self.bytes_written_total += self.block_size;
            }

            // Update speed estimate every ~0.25 s
            let elapsed = self.last_sample_time.elapsed().as_secs_f64();
            if elapsed >= 0.25 {
                self.read_speed = (self.bytes_read_total - self.last_bytes_read) as f64 / elapsed;
                self.write_speed =
                    (self.bytes_written_total - self.last_bytes_written) as f64 / elapsed;
                self.last_sample_time = Instant::now();
                self.last_bytes_read = self.bytes_read_total;
                self.last_bytes_written = self.bytes_written_total;
            }
        }
    }

    /// Called by the verify thread for each cluster event.
    /// `state` matches the `ImageHandle::verify` callback convention:
    /// - `None`        — cluster is being verified (read in progress)
    /// - `Some(true)`  — cluster verified successfully
    /// - `Some(false)` — cluster verification failed (hash mismatch)
    pub fn record_verify_cluster(&mut self, idx: usize, state: Option<bool>) {
        self.block_states[idx] = match state {
            None => BlockState::Verifying,
            Some(true) => BlockState::Verified,
            Some(false) => BlockState::Failed,
        };

        // Only update byte counters and speeds on completion events, not on Verifying signal
        if state.is_some() {
            self.bytes_read_total += self.block_size;

            // Update speed estimate every ~0.25 s
            let elapsed = self.last_sample_time.elapsed().as_secs_f64();
            if elapsed >= 0.25 {
                self.read_speed = (self.bytes_read_total - self.last_bytes_read) as f64 / elapsed;
                self.last_sample_time = Instant::now();
                self.last_bytes_read = self.bytes_read_total;
            }
        }
    }

    pub fn blocks_written(&self) -> usize {
        self.block_states
            .iter()
            .filter(|&&s| s == BlockState::Written)
            .count()
    }

    pub fn blocks_up_to_date(&self) -> usize {
        self.block_states
            .iter()
            .filter(|&&s| s == BlockState::UpToDate)
            .count()
    }

    pub fn blocks_processed(&self) -> usize {
        self.block_states
            .iter()
            .filter(|&&s| {
                matches!(
                    s,
                    BlockState::Written
                        | BlockState::UpToDate
                        | BlockState::Verified
                        | BlockState::Failed
                )
            })
            .count()
    }

    pub fn blocks_verified(&self) -> usize {
        self.block_states
            .iter()
            .filter(|&&s| s == BlockState::Verified)
            .count()
    }

    pub fn blocks_failed(&self) -> usize {
        self.block_states
            .iter()
            .filter(|&&s| s == BlockState::Failed)
            .count()
    }

    pub fn percentage(&self) -> f32 {
        if self.cluster_count == 0 {
            return 1.0;
        }
        self.blocks_processed() as f32 / self.cluster_count as f32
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

/// Post-write steps shared by the local and stream write paths: extend the
/// trailing partition to fill the device, fix up the backup GPT, and resize
/// the filesystem inside. Boot entries are left to the post-write dialog.
///
/// `progress` is used to signal indeterminate-duration steps to the UI
/// (currently just `expanding_fs` around the filesystem resize).
fn post_write_hooks(
    device_path: &Path,
    device_size: u64,
    progress: &Arc<Mutex<WriteProgress>>,
) -> anyhow::Result<()> {
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(device_path)?;
    let extended = extend_last_partition(&mut f, device_size)?;
    fixup_backup_gpt(&mut f, device_size)?;
    // Force the GPT writes to physical media before asking the kernel to
    // re-read the partition table; otherwise partprobe can read a stale GPT
    // and leave the per-partition size cache pointing at the pre-extend size.
    f.sync_all()?;
    drop(f);

    if let Some(ext) = &extended {
        if let Ok(mut p) = progress.lock() {
            p.expanding_fs = true;
        }
        let resize_result = resize_partition_fs(device_path, ext);
        if let Ok(mut p) = progress.lock() {
            p.expanding_fs = false;
        }
        if let Err(err) = resize_result {
            warn!(error = ?err, "Failed to resize filesystem after partition extension");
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
/// `$GOLDBOOT_IMAGE_DIR` (default `/var/lib/goldboot/images`).
fn scan_local_images() -> Vec<ImageHandle> {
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

    let directory = std::env::var("GOLDBOOT_IMAGE_DIR")
        .unwrap_or_else(|_| "/var/lib/goldboot/images".to_string());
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

    /// Return the expanded byte size of the currently selected image, if one is selected.
    pub fn selected_image_size(&self) -> Option<u64> {
        match self.selected_image.as_ref()? {
            SelectedImage::Local(id) => self
                .images
                .iter()
                .find(|i| &i.id == id)
                .map(|i| i.primary_header.size),
            SelectedImage::Registry { name, tag, .. } => self
                .registry_images
                .iter()
                .find(|e| &e.name == name && &e.tag == tag)
                .map(|e| e.size),
            SelectedImage::Build { .. } => None,
        }
    }

    /// The name the selected image is shown by.
    pub fn selected_image_label(&self) -> Option<String> {
        match self.selected_image.as_ref()? {
            SelectedImage::Local(id) => self
                .images
                .iter()
                .find(|i| &i.id == id)
                .map(|i| i.primary_header.name_str()),
            SelectedImage::Registry { name, tag, .. } | SelectedImage::Build { name, tag, .. } => {
                Some(format!("{name}:{tag}"))
            }
        }
    }

    /// The device an image was successfully written to, once the write is
    /// done (and not for a verify-only run).
    pub fn written_device(&self) -> Option<PathBuf> {
        let progress = self.write_progress.as_ref()?.lock().ok()?;
        if !progress.finished || progress.verify_only {
            return None;
        }
        let device = self.selected_device.as_ref()?;
        Some(PathBuf::from(format!("/dev/{}", device.name)))
    }

    /// Load the selected image and spawn a background thread that writes it to the selected
    /// device, updating `write_progress` per cluster. Dispatches between
    /// local-file writes and streaming writes from a registry.
    pub fn start_write(&mut self) -> Result<(), String> {
        match self.selected_image.clone().ok_or("No image selected")? {
            SelectedImage::Local(id) => self.start_local_write(&id),
            SelectedImage::Registry { host: _, name, tag } => self.start_stream_write(name, tag),
            SelectedImage::Build { .. } => Err("The image is still being built".to_string()),
        }
    }

    fn start_local_write(&mut self, image_id: &str) -> Result<(), String> {
        let device = self.selected_device_target()?;
        let image = self.load_local_image(image_id)?;
        let progress = self.new_progress(image_geometry(&image));
        spawn_write(device, progress, move |device_path, record| {
            image.write(device_path, record)
        });
        Ok(())
    }

    /// Stream an image from the currently-logged-in registry directly to
    /// the selected target device. Used for UKI mode (no local staging).
    fn start_stream_write(&mut self, name: String, tag: String) -> Result<(), String> {
        let device = self.selected_device_target()?;
        let client = self
            .registry_client
            .clone()
            .ok_or("Not logged in to a registry")?;

        // Fetch the manifest synchronously so we can build the progress
        // tracker before kicking off the streaming download.
        let (_p, protected, _d, digest, _start) = client
            .fetch_manifest(&name, &tag)
            .map_err(|e| e.to_string())?;
        let progress =
            self.new_progress((digest.digest_count as usize, protected.block_size as u64));
        spawn_write(device, progress, move |device_path, record| {
            client
                .stream_write_to_dest(&name, &tag, device_path, record)
                .map(|_| ())
        });
        Ok(())
    }

    /// Spawn a background thread that verifies the written image by hashing each block.
    /// Only supported for local image files; registry-streamed images
    /// rely on the per-block hash check already done during write.
    pub fn start_verify(&mut self) -> Result<(), String> {
        let image_id = self.selected_local_id()?;
        let (device_path, _) = self.selected_device_target()?;
        let image = self.load_local_image(&image_id)?;
        let progress = self
            .write_progress
            .clone()
            .ok_or("No write progress to verify")?;

        // Reset block states for verification pass
        if let Ok(mut p) = progress.lock() {
            p.block_states.fill(BlockState::Pending);
            p.done = false;
            p.verifying = true;
            p.finished = false;
            p.elapsed_final = None;
            p.start_time = Instant::now();
        }
        spawn_verify(device_path, image, progress);
        Ok(())
    }

    /// Spawn a background thread that verifies the device against the image (without writing first).
    pub fn start_verify_only(&mut self) -> Result<(), String> {
        let image_id = self.selected_local_id()?;
        let (device_path, _) = self.selected_device_target()?;
        let image = self.load_local_image(&image_id)?;
        let progress = self.new_progress(image_geometry(&image));
        if let Ok(mut p) = progress.lock() {
            p.verifying = true;
            p.verify_only = true;
        }
        spawn_verify(device_path, image, progress);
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

    /// The selected device's path and size in bytes.
    fn selected_device_target(&self) -> Result<(PathBuf, u64), String> {
        let device = self.selected_device.as_ref().ok_or("No device selected")?;
        Ok((
            PathBuf::from(format!("/dev/{}", device.name)),
            device.capacity,
        ))
    }

    /// Open and load the local image with the given id.
    fn load_local_image(&self, image_id: &str) -> Result<ImageHandle, String> {
        let image_path = self
            .images
            .iter()
            .find(|i| i.id == image_id)
            .map(|i| i.path.clone())
            .ok_or("Selected image not found")?;
        let mut image = ImageHandle::open(&image_path).map_err(|e| e.to_string())?;
        image.load(None).map_err(|e| e.to_string())?;
        Ok(image)
    }

    /// Start tracking a new operation over `(cluster_count, block_size)`.
    fn new_progress(&mut self, (clusters, block_size): (usize, u64)) -> Arc<Mutex<WriteProgress>> {
        let progress = Arc::new(Mutex::new(WriteProgress::new(clusters, block_size)));
        self.write_progress = Some(progress.clone());
        progress
    }
}

/// The `(cluster_count, block_size)` of a loaded image.
fn image_geometry(image: &ImageHandle) -> (usize, u64) {
    image
        .protected_header
        .as_ref()
        .map(|h| (h.cluster_count as usize, h.block_size as u64))
        .unwrap_or((0, 0))
}

/// On a background thread, run `write` to the device at `device_path`
/// (of `device_size` bytes) and then [`post_write_hooks`], recording each
/// cluster event in `progress`.
fn spawn_write<W>(
    (device_path, device_size): (PathBuf, u64),
    progress: Arc<Mutex<WriteProgress>>,
    write: W,
) where
    W: FnOnce(&Path, &dyn Fn(usize, Option<bool>)) -> anyhow::Result<()> + Send + 'static,
{
    std::thread::spawn(move || {
        let record = |idx, state| {
            if let Ok(mut p) = progress.lock() {
                p.record_cluster(idx, state);
            }
        };
        let result = write(&device_path, &record)
            .and_then(|_| post_write_hooks(&device_path, device_size, &progress));

        if let Ok(mut p) = progress.lock() {
            p.elapsed_final = Some(p.start_time.elapsed().as_secs_f64());
            p.done = true;
            match result {
                Ok(()) => p.finished = true,
                Err(e) => p.error = Some(e.to_string()),
            }
        }
    });
}

/// On a background thread, verify the device at `device_path` against
/// `image`, recording each cluster event in `progress`.
fn spawn_verify(device_path: PathBuf, image: ImageHandle, progress: Arc<Mutex<WriteProgress>>) {
    std::thread::spawn(move || {
        let result = image.verify(&device_path, |idx, state| {
            if let Ok(mut p) = progress.lock() {
                p.record_verify_cluster(idx, state);
            }
        });

        if let Ok(mut p) = progress.lock() {
            p.elapsed_final = Some(p.start_time.elapsed().as_secs_f64());
            p.done = true;
            p.verifying = false;
            if let Err(e) = result {
                p.error = Some(e.to_string());
            }
            p.finished = true;
        }
    });
}
