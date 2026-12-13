//! Runs image builds on behalf of clients and keeps track of them.
//!
//! Each build runs on a thread of its own, which owns the build's VM for its
//! whole life. API handlers observe and drive a build through its
//! [`BuildSession`].

use crate::builder::ovmf::Firmware;
use crate::{
    builder::{
        BuildOptions, Builder, config,
        session::BuildSession,
        vnc::{self, VncScreenshot},
    },
    cpu::CpuSampler,
    isos::IsoLibrary,
    storage::Storage,
};
use anyhow::{Context, Result, anyhow};
use goldboot::{
    config::ConfigPath,
    registry::protocol::{BuildPhase, BuildState, BuildStatus, VmInfo},
};
use goldboot_image::{ImageArch, validate_ref_segment};
use rand::RngExt;
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use tracing::{Event, Level, Subscriber, error, field::Visit, info, warn};
use tracing_subscriber::{Layer, layer::Context as LayerContext};

/// How many finished builds stay inspectable before the oldest are forgotten.
const MAX_FINISHED_BUILDS: usize = 10;

/// Registry-wide build settings.
#[derive(Clone, Debug, Default)]
pub struct BuildConfig {
    /// Disable virtual machine acceleration even when available
    pub no_accel: bool,

    /// UEFI firmware to use instead of what the system provides, by
    /// architecture
    pub firmware: Vec<(ImageArch, Firmware)>,

    /// goldboot.efi to embed as the chain-loader in multiboot images
    pub goldboot_efi: Option<PathBuf>,
}

/// What a client asked for when starting a build.
#[derive(Clone, Debug, Default)]
pub struct BuildRequest {
    /// Image name; falls back to the one in the config file name
    pub name: Option<String>,

    /// Image tag; defaults to a UTC timestamp
    pub tag: Option<String>,

    /// Pause at `hold!()` markers and failed commands
    pub hold: bool,

    /// Discard cached build state for this image first
    pub clean: bool,
}

/// Why a build could not be started.
#[derive(Debug)]
pub enum StartError {
    /// The request or the uploaded context is invalid.
    Invalid(String),
    /// An image with the same name is already being built.
    Conflict(String),
    Internal(anyhow::Error),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StartError::Invalid(message) | StartError::Conflict(message) => write!(f, "{message}"),
            StartError::Internal(e) => write!(f, "{e:#}"),
        }
    }
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Run the body of a build or test VM thread, turning a panic into an error
/// so it can't leave the build or VM looking alive forever.
pub(crate) fn catch_panic(what: &str, body: impl FnOnce() -> Result<()>) -> Result<()> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)).unwrap_or_else(|panic| {
        let message = panic
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| panic.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown panic".to_string());
        Err(anyhow!("{what} panicked: {message}"))
    })
}

/// Append a new (active) entry to a list kept oldest first, forgetting the
/// oldest finished entries so that at most `max_finished` remain once it
/// finishes too.
pub(crate) fn push_forgetting_oldest<T>(
    list: &mut Vec<Arc<T>>,
    entry: Arc<T>,
    max_finished: usize,
    is_active: impl Fn(&T) -> bool,
) {
    let mut excess = list
        .iter()
        .filter(|e| !is_active(e))
        .count()
        .saturating_sub(max_finished - 1);
    list.retain(|e| {
        let forget = excess > 0 && !is_active(e);
        excess -= forget as usize;
        !forget
    });
    list.push(entry);
}

/// A build the registry is running or has recently run.
pub struct Build {
    pub id: String,
    pub name: String,
    pub tag: String,
    /// Creation time (Unix seconds)
    pub created: u64,
    finished: Mutex<Option<u64>>,
    /// How many seconds the last successful build of the image took
    expected_duration: Option<u64>,
    pub session: Arc<BuildSession>,
    cpu: Mutex<CpuSampler>,
}

impl Build {
    pub fn status(&self) -> BuildStatus {
        let snapshot = self.session.snapshot();
        let cpu_usage = snapshot.vm.as_ref().and_then(|vm| {
            // The VM may exit between the snapshot and the sample
            self.cpu.lock().unwrap().sample(vm.pid).ok()
        });
        BuildStatus {
            id: self.id.clone(),
            name: self.name.clone(),
            tag: self.tag.clone(),
            state: snapshot.state,
            command: snapshot.command,
            hold: snapshot.hold,
            error: snapshot.error,
            vm: snapshot.vm.map(|vm| VmInfo {
                vnc_port: vm.vnc_port,
                ssh_port: vm.ssh_port,
                ssh_private_key: vm.ssh_private_key.display().to_string(),
            }),
            cpu_usage,
            progress: match (snapshot.state, self.expected_duration) {
                (BuildState::Running, Some(expected)) => Some(estimate_progress(
                    unix_now().saturating_sub(self.created),
                    expected,
                )),
                _ => None,
            },
            phase: snapshot.phase,
            phase_progress: snapshot.phase_progress,
            created: self.created,
            finished: *self.finished.lock().unwrap(),
        }
    }

    /// Capture the VM's screen, or return the last one seen if the VM is
    /// gone.
    pub fn screen(&self) -> Result<Arc<VncScreenshot>> {
        match self.session.vm() {
            Some(vm) => Ok(Arc::new(vnc::capture(vm.vnc_port)?)),
            None => self
                .session
                .last_screen()
                .ok_or_else(|| anyhow!("the build has no VM and no saved screen")),
        }
    }
}

/// Percent of a build done after `elapsed` seconds, when it's expected to
/// take `expected`. Never 100 while running: it may take longer this time.
fn estimate_progress(elapsed: u64, expected: u64) -> u8 {
    (elapsed.saturating_mul(100) / expected.max(1)).min(99) as u8
}

pub struct BuildManager {
    /// Persistent build state: `<data_dir>/.build`
    work_dir: PathBuf,
    storage: Arc<Storage>,
    isos: Arc<IsoLibrary>,
    config: BuildConfig,
    /// Oldest first
    builds: Mutex<Vec<Arc<Build>>>,
}

impl BuildManager {
    pub fn new(
        data_dir: &Path,
        storage: Arc<Storage>,
        isos: Arc<IsoLibrary>,
        config: BuildConfig,
    ) -> Result<Arc<Self>> {
        // A leading dot keeps the directory out of image listings
        let work_dir = data_dir.join(".build");

        // Uploaded contexts and half-written images belong to builds that
        // died with the previous registry process.
        for stale in ["contexts", "staged"] {
            let path = work_dir.join(stale);
            if path.exists() {
                std::fs::remove_dir_all(&path)
                    .with_context(|| format!("remove {}", path.display()))?;
            }
            std::fs::create_dir_all(&path).with_context(|| format!("create {}", path.display()))?;
        }

        Ok(Arc::new(Self {
            work_dir,
            storage,
            isos,
            config,
            builds: Mutex::new(Vec::new()),
        }))
    }

    /// Generate an ID for a new build.
    pub fn new_id() -> String {
        rand::rng()
            .sample_iter(&rand::distr::Alphanumeric)
            .take(12)
            .map(char::from)
            .collect::<String>()
            .to_lowercase()
    }

    /// Where the context directory of the given build is unpacked.
    pub fn context_dir(&self, id: &str) -> PathBuf {
        self.work_dir.join("contexts").join(id)
    }

    /// Where the duration of the last successful build of an image is kept.
    fn duration_path(&self, name: &str) -> PathBuf {
        self.work_dir.join("durations").join(name)
    }

    pub fn get(&self, id: &str) -> Option<Arc<Build>> {
        self.builds
            .lock()
            .unwrap()
            .iter()
            .find(|b| b.id == id)
            .cloned()
    }

    pub fn list(&self) -> Vec<Arc<Build>> {
        self.builds.lock().unwrap().clone()
    }

    /// Start building the context already unpacked at
    /// [`Self::context_dir`]. Returns once the build thread is running.
    pub fn start(
        self: &Arc<Self>,
        id: String,
        request: BuildRequest,
    ) -> std::result::Result<Arc<Build>, StartError> {
        let context_dir = self.context_dir(&id);
        let result = self.start_in(id, &context_dir, request);
        if result.is_err() {
            let _ = std::fs::remove_dir_all(&context_dir);
        }
        result
    }

    fn start_in(
        self: &Arc<Self>,
        id: String,
        context_dir: &Path,
        request: BuildRequest,
    ) -> std::result::Result<Arc<Build>, StartError> {
        let invalid = |message: String| StartError::Invalid(message);

        let config_path = ConfigPath::from_dir(context_dir)
            .map_err(|e| invalid(e.to_string()))?
            .ok_or_else(|| {
                invalid("no goldboot.ron or <name>.goldboot.ron in the build context".into())
            })?;

        let name = request
            .name
            .or_else(|| config_path.inferred_name().map(str::to_string))
            .ok_or_else(|| {
                invalid(
                    "image name required: pass a name, or rename `goldboot.ron` to `<name>.goldboot.ron`"
                        .into(),
                )
            })?;
        validate_ref_segment(&name).map_err(|e| invalid(format!("invalid image name: {e}")))?;

        let tag = request
            .tag
            .unwrap_or_else(|| chrono::Utc::now().format("%Y%m%dT%H%M%S").to_string());
        validate_ref_segment(&tag).map_err(|e| invalid(format!("invalid image tag: {e}")))?;

        let elements =
            config::load(&config_path).map_err(|e| invalid(format!("invalid config: {e:#}")))?;
        if elements.is_empty() {
            return Err(invalid("the config contains no image elements".into()));
        }
        for element in &elements {
            element
                .0
                .os_validate()
                .map_err(|e| invalid(format!("invalid {} config: {e:#}", element.0.os_name())))?;
        }

        let expected_duration = std::fs::read_to_string(self.duration_path(&name))
            .ok()
            .and_then(|s| s.trim().parse().ok());
        let build = Arc::new(Build {
            id,
            name,
            tag,
            created: unix_now(),
            finished: Mutex::new(None),
            expected_duration,
            session: BuildSession::new(request.hold),
            cpu: Mutex::new(CpuSampler::default()),
        });

        {
            let mut builds = self.builds.lock().unwrap();

            // Builds of the same image share a working disk
            if let Some(active) = builds
                .iter()
                .find(|b| b.name == build.name && b.session.state().is_active())
            {
                return Err(StartError::Conflict(format!(
                    "image '{}' is already being built by build {}",
                    build.name, active.id
                )));
            }

            push_forgetting_oldest(&mut builds, build.clone(), MAX_FINISHED_BUILDS, |b| {
                b.session.state().is_active()
            });
        }

        let manager = self.clone();
        let thread_build = build.clone();
        let context_dir = context_dir.to_path_buf();
        let clean = request.clean;
        std::thread::Builder::new()
            .name(format!("build-{}", build.id))
            .spawn(move || manager.run(thread_build, context_dir, elements, clean))
            .map_err(|e| StartError::Internal(e.into()))?;

        Ok(build)
    }

    /// The body of a build thread.
    fn run(
        &self,
        build: Arc<Build>,
        context_dir: PathBuf,
        elements: Vec<crate::builder::os::OsConfig>,
        clean: bool,
    ) {
        let _capture = capture_log(build.session.clone());
        info!(build = %build.id, image = %format!("{}:{}", build.name, build.tag), "Starting build");

        let staged = self
            .work_dir
            .join("staged")
            .join(format!("{}.gb", build.id));

        let result = catch_panic("the builder", || {
            let mut builder = Builder::new(
                build.name.clone(),
                elements,
                context_dir.clone(),
                self.work_dir.clone(),
                self.isos.clone(),
                build.session.clone(),
            )?;
            builder.run(BuildOptions {
                tag: build.tag.clone(),
                clean,
                no_accel: self.config.no_accel,
                firmware: self.config.firmware.clone(),
                goldboot_efi: self.config.goldboot_efi.clone(),
                output: staged.clone(),
            })?;
            drop(builder);

            build.session.set_phase(BuildPhase::Storing);
            self.storage.adopt(&build.name, &build.tag, &staged)?;
            Ok(())
        });

        match &result {
            Ok(()) => {
                info!(image = %format!("{}:{}", build.name, build.tag), "Image stored");
                // Held builds wait on people, so they say nothing about how
                // long the next build will take
                if !build.session.hold_enabled {
                    let path = self.duration_path(&build.name);
                    let duration = unix_now().saturating_sub(build.created);
                    if let Err(e) = std::fs::create_dir_all(path.parent().unwrap())
                        .and_then(|_| std::fs::write(&path, duration.to_string()))
                    {
                        warn!("Failed to record the build's duration: {e}");
                    }
                }
            }
            Err(e) => error!("Build failed: {e:#}"),
        }

        let _ = std::fs::remove_file(&staged);
        let _ = std::fs::remove_dir_all(&context_dir);

        *build.finished.lock().unwrap() = Some(unix_now());
        build.session.finish(&result);
    }
}

thread_local! {
    /// The build whose thread this is, if any.
    static CURRENT_BUILD: RefCell<Option<Arc<BuildSession>>> = const { RefCell::new(None) };
}

/// Stops capturing the current thread's log events when dropped.
pub struct LogCapture;

impl Drop for LogCapture {
    fn drop(&mut self) {
        CURRENT_BUILD.with(|current| *current.borrow_mut() = None);
    }
}

/// Route log events emitted on the current thread into the given build's log
/// (requires [`BuildLogLayer`] to be installed).
pub fn capture_log(session: Arc<BuildSession>) -> LogCapture {
    CURRENT_BUILD.with(|current| *current.borrow_mut() = Some(session));
    LogCapture
}

/// A tracing layer that copies events emitted on build threads into the
/// per-build logs clients can read.
pub struct BuildLogLayer;

#[derive(Default)]
struct LineVisitor {
    message: String,
    fields: String,
}

impl LineVisitor {
    fn record(&mut self, field: &tracing::field::Field, value: std::fmt::Arguments<'_>) {
        use std::fmt::Write;
        if field.name() == "message" {
            let _ = write!(self.message, "{value}");
        } else {
            let _ = write!(self.fields, " {}={}", field.name(), value);
        }
    }
}

impl Visit for LineVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.record(field, format_args!("{value:?}"));
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.record(field, format_args!("{value}"));
    }
}

impl<S: Subscriber> Layer<S> for BuildLogLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: LayerContext<'_, S>) {
        let metadata = event.metadata();

        // Only the builder's own events at debug and above: other crates are
        // noisy and trace output includes every chunk of serial data
        if *metadata.level() > Level::DEBUG || !metadata.target().starts_with("goldboot_registry") {
            return;
        }

        CURRENT_BUILD.with(|current| {
            if let Some(session) = current.borrow().as_ref() {
                let mut visitor = LineVisitor::default();
                event.record(&mut visitor);
                session.log_line(format!(
                    "{:>5} {}{}",
                    metadata.level(),
                    visitor.message,
                    visitor.fields
                ));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use tracing_subscriber::layer::SubscriberExt;

    fn manager(data_dir: &Path) -> Arc<BuildManager> {
        let storage = Arc::new(Storage::new(data_dir).unwrap());
        let isos = Arc::new(IsoLibrary::new(data_dir).unwrap());
        BuildManager::new(data_dir, storage, isos, BuildConfig::default()).unwrap()
    }

    fn write_context(manager: &BuildManager, id: &str, file: &str, content: &str) {
        let dir = manager.context_dir(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(file), content).unwrap();
    }

    #[test]
    fn only_the_oldest_finished_entries_are_forgotten() {
        // (id, active)
        let mut list: Vec<Arc<(u8, bool)>> = [(0, false), (1, true), (2, false), (3, false)]
            .into_iter()
            .map(Arc::new)
            .collect();
        push_forgetting_oldest(&mut list, Arc::new((4, true)), 2, |e| e.1);
        let ids: Vec<u8> = list.iter().map(|e| e.0).collect();
        assert_eq!(ids, [1, 3, 4]);
    }

    #[test]
    fn panics_become_errors() {
        let error = catch_panic("the test", || panic!("boom")).unwrap_err();
        assert_eq!(error.to_string(), "the test panicked: boom");
        assert!(catch_panic("the test", || Ok(())).is_ok());
    }

    #[test]
    fn build_log_layer_captures_events_on_build_threads() {
        let session = BuildSession::new(false);
        let subscriber = tracing_subscriber::registry().with(BuildLogLayer);

        tracing::subscriber::with_default(subscriber, || {
            info!("outside any build");
            {
                let _capture = capture_log(session.clone());
                info!(port = 5900, name = "vm", "Spawned VM");
                tracing::trace!("too detailed");
            }
            info!("after the build");
        });

        let (lines, _) = session.logs(0);
        assert_eq!(
            lines,
            vec![" INFO Spawned VM port=5900 name=vm".to_string()]
        );
    }

    #[test]
    fn start_rejects_bad_contexts() {
        let data_dir = tempfile::tempdir().unwrap();
        let manager = manager(data_dir.path());

        // No config file at all
        std::fs::create_dir_all(manager.context_dir("a")).unwrap();
        assert!(matches!(
            manager.start("a".into(), BuildRequest::default()),
            Err(StartError::Invalid(_))
        ));
        assert!(!manager.context_dir("a").exists());

        // A config without a name
        write_context(&manager, "b", "goldboot.ron", "AlpineLinux()");
        assert!(matches!(
            manager.start("b".into(), BuildRequest::default()),
            Err(StartError::Invalid(_))
        ));

        // An unknown OS type
        write_context(&manager, "c", "image.goldboot.ron", "NotAnOs()");
        assert!(matches!(
            manager.start("c".into(), BuildRequest::default()),
            Err(StartError::Invalid(_))
        ));

        // No root user
        write_context(
            &manager,
            "e",
            "image.goldboot.ron",
            r#"AlpineLinux(users: UnixUsers([UnixUser(username: "alice", password: Plaintext("pw"))]))"#,
        );
        match manager.start("e".into(), BuildRequest::default()) {
            Err(StartError::Invalid(message)) => assert!(message.contains("'root'"), "{message}"),
            other => panic!(
                "expected an invalid config, got {:?}",
                other.map(|b| b.id.clone())
            ),
        }

        // A bad tag
        write_context(&manager, "d", "image.goldboot.ron", "AlpineLinux()");
        assert!(matches!(
            manager.start(
                "d".into(),
                BuildRequest {
                    tag: Some("not/a/tag".into()),
                    ..Default::default()
                }
            ),
            Err(StartError::Invalid(_))
        ));

        assert!(manager.list().is_empty());
    }

    #[test]
    fn failed_builds_are_reported_and_cleaned_up() {
        let data_dir = tempfile::tempdir().unwrap();
        let manager = manager(data_dir.path());

        // The ISO is unreachable, so the build fails before starting a VM
        write_context(
            &manager,
            "a",
            "image.goldboot.ron",
            r#"AlpineLinux(
                users: UnixUsers([UnixUser(username: "root", password: Plaintext("root"))]),
                iso: Iso(url: "file:///nonexistent.iso", checksum: None),
            )"#,
        );
        let build = manager
            .start("a".into(), BuildRequest::default())
            .map_err(|e| e.to_string())
            .unwrap();
        assert_eq!(build.name, "image");

        let deadline = Instant::now() + Duration::from_secs(60);
        while build.session.state().is_active() {
            assert!(Instant::now() < deadline, "build did not finish");
            std::thread::sleep(Duration::from_millis(50));
        }

        let status = build.status();
        assert_eq!(status.state, BuildState::Failed);
        assert!(status.error.is_some());
        assert!(status.finished.is_some());
        assert!(!manager.context_dir("a").exists());
        assert_eq!(manager.get("a").unwrap().id, "a");

        // The image name is free again
        write_context(&manager, "b", "image.goldboot.ron", "NotAnOs()");
        assert!(matches!(
            manager.start("b".into(), BuildRequest::default()),
            Err(StartError::Invalid(_))
        ));
    }

    #[test]
    fn progress_is_estimated_from_the_last_build() {
        assert_eq!(estimate_progress(0, 600), 0);
        assert_eq!(estimate_progress(300, 600), 50);
        // Running late, but not done
        assert_eq!(estimate_progress(900, 600), 99);
        assert_eq!(estimate_progress(5, 0), 99);
    }
}
