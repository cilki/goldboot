//! Runs image builds on behalf of clients and keeps track of them.
//!
//! Each build runs on a thread of its own, which owns the build's VM for its
//! whole life. API handlers observe and drive a build through its
//! [`BuildSession`].

use crate::{
    api::ApiError,
    builder::{
        BuildOptions, Builder, VmConfig, config, random_name,
        session::BuildSession,
        sources::SourceCache,
        vnc::{self, VncScreenshot},
    },
    cpu::{self, CpuSampler},
    isos::IsoLibrary,
    pxe::targets::Targets,
    storage::Storage,
};
use anyhow::{Context, Result, anyhow};
use goldboot::{
    config::{CONFIG_FILE_NAME, ConfigPath},
    registry::protocol::{BuildPhase, BuildRequest, BuildState, BuildStatus, VmInfo},
};
use goldboot_image::validate_ref_segment;
use std::{
    cell::RefCell,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use tracing::{Event, Level, Subscriber, error, field::Visit, info, warn};
use tracing_subscriber::{Layer, layer::Context as LayerContext};
use walkdir::WalkDir;

/// How many finished builds stay inspectable before the oldest are forgotten.
const MAX_FINISHED_BUILDS: usize = 10;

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
        let vm_cpu_time = snapshot
            .vm
            .as_ref()
            .and_then(|vm| cpu::cpu_time(vm.pid).ok());
        let cpu_time = [snapshot.past_cpu_time, vm_cpu_time]
            .into_iter()
            .flatten()
            .reduce(|past, vm| past + vm);
        let elapsed = snapshot
            .finished
            .unwrap_or_else(unix_now)
            .saturating_sub(self.created);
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
            cpu_time: cpu_time.map(|time| time.as_secs()),
            elapsed: Some(elapsed),
            expected_duration: self.expected_duration,
            progress: match (snapshot.state, self.expected_duration) {
                (BuildState::Running, Some(expected)) => Some(estimate_progress(elapsed, expected)),
                _ => None,
            },
            phase: snapshot.phase,
            phase_progress: snapshot.phase_progress,
            created: self.created,
            finished: snapshot.finished,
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
    config: Arc<VmConfig>,
    /// Oldest first
    builds: Mutex<Vec<Arc<Build>>>,
}

impl BuildManager {
    pub fn new(
        data_dir: &Path,
        storage: Arc<Storage>,
        isos: Arc<IsoLibrary>,
        config: Arc<VmConfig>,
    ) -> Result<Arc<Self>> {
        // A leading dot keeps the directory out of image listings
        let work_dir = data_dir.join(".build");

        // Uploaded contexts, half-written images and disks being reorganized
        // belong to builds that died with the previous registry process.
        for stale in ["contexts", "staged", "reorganize"] {
            let path = work_dir.join(stale);
            if path.exists() {
                std::fs::remove_dir_all(&path)
                    .with_context(|| format!("remove {}", path.display()))?;
            }
            std::fs::create_dir_all(&path).with_context(|| format!("create {}", path.display()))?;
        }
        SourceCache::remove_interrupted(&work_dir.join("sources"))?;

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
        random_name().to_lowercase()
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

    /// Start building the images of the context already unpacked at
    /// [`Self::context_dir`], each as a build of its own. Returns once the
    /// build threads are running.
    pub fn start(
        self: &Arc<Self>,
        id: String,
        request: BuildRequest,
    ) -> Result<Vec<Arc<Build>>, ApiError> {
        let mut context_dirs = vec![self.context_dir(&id)];
        let result = self.start_in(id, request, &mut context_dirs);
        if result.is_err() {
            for context_dir in &context_dirs {
                let _ = std::fs::remove_dir_all(context_dir);
            }
        }
        result
    }

    /// Start the builds of the context at `context_dirs[0]`, adding the
    /// context directory of every further build to the list.
    fn start_in(
        self: &Arc<Self>,
        id: String,
        request: BuildRequest,
        context_dirs: &mut Vec<PathBuf>,
    ) -> Result<Vec<Arc<Build>>, ApiError> {
        let invalid = |message: String| ApiError::bad_request(message);
        let uploaded = context_dirs[0].clone();

        let config_file = PathBuf::from(request.config.as_deref().unwrap_or(CONFIG_FILE_NAME));
        if config_file.as_os_str().is_empty()
            || !config_file
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
        {
            return Err(invalid(format!(
                "the config path '{}' doesn't stay in the build context",
                config_file.display()
            )));
        }
        let config_path = ConfigPath::from_file(uploaded.join(&config_file))
            .ok_or_else(|| invalid(format!("no {} in the build context", config_file.display())))?;

        // Images built together share a tag
        let tag = request
            .tag
            .unwrap_or_else(|| chrono::Utc::now().format("%Y%m%dT%H%M%S").to_string());
        validate_ref_segment(&tag).map_err(|e| invalid(format!("invalid image tag: {e}")))?;

        let mut images = config::load(&config_path)
            .and_then(config::images)
            .map_err(|e| invalid(format!("invalid config: {e:#}")))?;
        if images.is_empty() {
            return Err(invalid("the config contains no image elements".into()));
        }
        if let Some(name) = &request.name {
            let defined: Vec<String> = images.iter().map(|i| i.name.clone()).collect();
            images.retain(|image| image.name == *name);
            if images.is_empty() {
                return Err(invalid(format!(
                    "the config has no image named '{name}'; it defines: {}",
                    defined.join(", ")
                )));
            }
        }
        for element in images.iter().flat_map(|image| &image.elements) {
            element
                .0
                .os_validate()
                .map_err(|e| invalid(format!("invalid {} config: {e:#}", element.0.os_name())))?;
        }

        // The first build takes the uploaded context, and the others a copy
        // of it each: pre-steps modify the context, and a build deletes its
        // own when it finishes
        let mut first_id = Some(id);
        let mut pending = Vec::new();
        for image in images {
            let id = match first_id.take() {
                Some(id) => id,
                None => {
                    let id = Self::new_id();
                    let context_dir = self.context_dir(&id);
                    context_dirs.push(context_dir.clone());
                    copy_dir(&uploaded, &context_dir)
                        .with_context(|| format!("copy the build context for '{}'", image.name))?;
                    id
                }
            };

            let expected_duration = std::fs::read_to_string(self.duration_path(&image.name))
                .ok()
                .and_then(|s| s.trim().parse().ok());
            let build = Arc::new(Build {
                id,
                name: image.name,
                tag: tag.clone(),
                created: unix_now(),
                expected_duration,
                session: BuildSession::new(request.hold),
                cpu: Mutex::new(CpuSampler::default()),
            });
            pending.push((build, image.elements));
        }

        {
            let mut builds = self.builds.lock().unwrap();

            // Builds of the same image share a working disk
            for (build, _) in &pending {
                if let Some(active) = builds
                    .iter()
                    .find(|b| b.name == build.name && b.session.state().is_active())
                {
                    return Err(ApiError::conflict(format!(
                        "image '{}' is already being built by build {}",
                        build.name, active.id
                    )));
                }
            }

            for (build, _) in &pending {
                push_forgetting_oldest(&mut builds, build.clone(), MAX_FINISHED_BUILDS, |b| {
                    b.session.state().is_active()
                });
            }
        }

        let clean = request.clean;
        Ok(pending
            .into_iter()
            .map(|(build, elements)| {
                let manager = self.clone();
                let thread_build = build.clone();
                let context_dir = self.context_dir(&build.id);
                let spawned = std::thread::Builder::new()
                    .name(format!("build-{}", build.id))
                    .spawn({
                        let context_dir = context_dir.clone();
                        let config_file = config_file.clone();
                        move || manager.run(thread_build, context_dir, config_file, elements, clean)
                    });

                // The other builds are on their way already, so this one is
                // reported as a build that failed
                if let Err(e) = spawned {
                    let _ = std::fs::remove_dir_all(&context_dir);
                    build
                        .session
                        .finish(&Err(anyhow!("failed to start the build's thread: {e}")));
                }
                build
            })
            .collect())
    }

    /// The body of a build thread. `config_file` is the path of the config in
    /// the build's context.
    fn run(
        &self,
        build: Arc<Build>,
        context_dir: PathBuf,
        config_file: PathBuf,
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
                &config_file,
                self.work_dir.clone(),
                self.isos.clone(),
                build.session.clone(),
            )?;
            builder.run(BuildOptions {
                tag: build.tag.clone(),
                clean,
                config: self.config.clone(),
                output: staged.clone(),
                storage: self.storage.clone(),
            })?;
            drop(builder);

            build.session.set_phase(BuildPhase::Storing);
            self.storage.adopt(&build.name, &build.tag, &staged)?;
            Targets::warn_about(&self.storage, &build.name, &build.tag);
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

        build.session.finish(&result);
    }
}

/// Copy a directory and everything in it.
fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    for entry in WalkDir::new(from) {
        let entry = entry?;
        let target = to.join(entry.path().strip_prefix(from)?);
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&target)?;
        } else if entry.path_is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(entry.path())?, &target)?;
        } else {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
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
    use axum::http::StatusCode;
    use std::time::{Duration, Instant};
    use tracing_subscriber::layer::SubscriberExt;

    fn manager(data_dir: &Path) -> Arc<BuildManager> {
        let storage = Arc::new(Storage::new(data_dir).unwrap());
        let isos = Arc::new(IsoLibrary::new(data_dir).unwrap());
        BuildManager::new(data_dir, storage, isos, Arc::default()).unwrap()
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

    /// An Alpine image that fails before starting a VM: its ISO is
    /// unreachable.
    fn unbuildable(name: &str) -> String {
        format!(
            r#"AlpineLinux(
                name: "{name}",
                users: [UnixUser(username: "root", password: Plaintext("root"))],
                iso: Iso(url: "file:///nonexistent.iso", checksum: None),
            )"#
        )
    }

    fn wait_until_finished(build: &Build) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while build.session.state().is_active() {
            assert!(Instant::now() < deadline, "build did not finish");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn start_rejects_bad_contexts() {
        let data_dir = tempfile::tempdir().unwrap();
        let manager = manager(data_dir.path());
        let start = |id: &str, request: BuildRequest| match manager.start(id.into(), request) {
            Err(ApiError(StatusCode::BAD_REQUEST, message)) => message,
            Err(e) => panic!("expected an invalid context, got {e:?}"),
            Ok(_) => panic!("expected an invalid context, but builds started"),
        };

        // No config file at all
        std::fs::create_dir_all(manager.context_dir("a")).unwrap();
        let message = start("a", BuildRequest::default());
        assert!(message.contains("no goldboot.ron"), "{message}");
        assert!(!manager.context_dir("a").exists());

        // The name of the config file no longer names an image
        write_context(&manager, "b", "image.goldboot.ron", &unbuildable("image"));
        let message = start("b", BuildRequest::default());
        assert!(message.contains("no goldboot.ron"), "{message}");

        // An element without a name
        write_context(&manager, "c", "goldboot.ron", "AlpineLinux()");
        let message = start("c", BuildRequest::default());
        assert!(message.contains("has no `name`"), "{message}");

        // An unknown OS type
        write_context(&manager, "d", "goldboot.ron", "NotAnOs()");
        start("d", BuildRequest::default());

        // No root user
        write_context(
            &manager,
            "e",
            "goldboot.ron",
            r#"AlpineLinux(name: "image", users: [UnixUser(username: "alice", password: Plaintext("pw"))])"#,
        );
        let message = start("e", BuildRequest::default());
        assert!(message.contains("'root'"), "{message}");

        // A bad tag
        write_context(&manager, "f", "goldboot.ron", &unbuildable("image"));
        start(
            "f",
            BuildRequest {
                tag: Some("not/a/tag".into()),
                ..Default::default()
            },
        );

        // An image the config doesn't define
        let config = format!("[{}, {}]", unbuildable("one"), unbuildable("two"));
        write_context(&manager, "g", "goldboot.ron", &config);
        let message = start(
            "g",
            BuildRequest {
                name: Some("three".into()),
                ..Default::default()
            },
        );
        assert!(message.contains("it defines: one, two"), "{message}");

        assert!(manager.list().is_empty());
        assert_eq!(
            std::fs::read_dir(data_dir.path().join(".build/contexts"))
                .unwrap()
                .count(),
            0
        );
    }

    #[test]
    fn failed_builds_are_reported_and_cleaned_up() {
        let data_dir = tempfile::tempdir().unwrap();
        let manager = manager(data_dir.path());

        write_context(&manager, "a", "goldboot.ron", &unbuildable("image"));
        let builds = manager.start("a".into(), BuildRequest::default()).unwrap();
        let [build] = builds.as_slice() else {
            panic!("expected one build, got {}", builds.len());
        };
        assert_eq!(build.name, "image");

        wait_until_finished(build);

        let status = build.status();
        assert_eq!(status.state, BuildState::Failed);
        assert!(status.error.is_some());
        assert!(status.finished.is_some());
        assert!(status.elapsed.is_some());
        assert!(status.cpu_time.is_none());
        assert!(!manager.context_dir("a").exists());
        assert_eq!(manager.get("a").unwrap().id, "a");

        // The image name is free again
        write_context(&manager, "b", "goldboot.ron", "NotAnOs()");
        assert!(matches!(
            manager.start("b".into(), BuildRequest::default()),
            Err(ApiError(StatusCode::BAD_REQUEST, _))
        ));
    }

    #[test]
    fn interrupted_downloads_are_removed_at_startup() {
        let data_dir = tempfile::tempdir().unwrap();
        let sources = data_dir.path().join(".build/sources");
        std::fs::create_dir_all(&sources).unwrap();
        // The file a download goes to, which a killed registry doesn't remove
        let (_, partial) = tempfile::NamedTempFile::new_in(&sources)
            .unwrap()
            .keep()
            .unwrap();
        let cached = sources.join("706869ecebb40c424e9107dbacea4b36650a80c1");
        std::fs::write(&cached, b"an iso").unwrap();

        manager(data_dir.path());
        assert!(!partial.exists());
        assert!(cached.exists());
    }

    #[test]
    fn a_missing_nixos_configuration_is_noticed_before_the_iso() {
        let data_dir = tempfile::tempdir().unwrap();
        let manager = manager(data_dir.path());
        write_context(
            &manager,
            "a",
            "goldboot.ron",
            r#"NixOs(name: "nixos", iso: Iso(url: "file:///nonexistent.iso", checksum: None))"#,
        );
        let builds = manager.start("a".into(), BuildRequest::default()).unwrap();
        wait_until_finished(&builds[0]);
        let error = builds[0].status().error.unwrap();
        assert!(error.contains("'configuration.nix'"), "{error}");
    }

    #[test]
    fn archinstall_configs_are_read_from_the_context() {
        let data_dir = tempfile::tempdir().unwrap();
        let manager = manager(data_dir.path());
        let error = |id: &str, overlay: Option<&str>| {
            write_context(
                &manager,
                id,
                "goldboot.ron",
                r#"ArchLinux(name: "arch", archinstall_config: "overlay.json",
                    users: [UnixUser(username: "root", password: Plaintext("root"))],
                    iso: Iso(url: "file:///nonexistent.iso", checksum: None))"#,
            );
            if let Some(overlay) = overlay {
                std::fs::write(manager.context_dir(id).join("overlay.json"), overlay).unwrap();
            }
            let builds = manager.start(id.into(), BuildRequest::default()).unwrap();
            wait_until_finished(&builds[0]);
            builds[0].status().error.unwrap()
        };

        // With a good one, the build gets as far as the install media
        let good = error("a", Some(r#"{"hostname": "arch"}"#));
        assert!(good.contains("nonexistent.iso"), "{good}");
        for (id, overlay) in [("b", None), ("c", Some("{"))] {
            let bad = error(id, overlay);
            assert!(bad.contains("'overlay.json'"), "{bad}");
        }
    }

    #[test]
    fn every_image_of_a_config_gets_a_build() {
        let data_dir = tempfile::tempdir().unwrap();
        let manager = manager(data_dir.path());
        let config = format!("[{}, {}]", unbuildable("one"), unbuildable("two"));
        let start = |id: &str, name: Option<&str>| {
            write_context(&manager, id, "goldboot.ron", &config);
            std::fs::create_dir_all(manager.context_dir(id).join("files")).unwrap();
            std::fs::write(manager.context_dir(id).join("files/motd"), "hello").unwrap();
            manager
                .start(
                    id.into(),
                    BuildRequest {
                        name: name.map(str::to_string),
                        tag: Some("v1".into()),
                        ..Default::default()
                    },
                )
                .unwrap()
        };

        // Without a name, both images are built, each from a context of its own
        let builds = start("a", None);
        let names: Vec<&str> = builds.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(names, ["one", "two"]);
        assert_eq!(builds[0].id, "a");
        assert_ne!(builds[1].id, "a");
        assert!(builds.iter().all(|b| b.tag == "v1"));
        assert_eq!(manager.list().len(), 2);

        for build in &builds {
            wait_until_finished(build);
            assert_eq!(build.status().state, BuildState::Failed);
            assert!(!manager.context_dir(&build.id).exists());
        }

        // With a name, only that image is
        let builds = start("b", Some("two"));
        let names: Vec<&str> = builds.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(names, ["two"]);
        wait_until_finished(&builds[0]);
    }

    #[test]
    fn config_may_be_anywhere_in_the_context() {
        let data_dir = tempfile::tempdir().unwrap();
        let manager = manager(data_dir.path());
        let start = |id: &str, config: &str| {
            std::fs::create_dir_all(manager.context_dir(id).join("hosts/one")).unwrap();
            write_context(&manager, id, "hosts/one/image.ron", &unbuildable("image"));
            manager.start(
                id.into(),
                BuildRequest {
                    config: Some(config.into()),
                    ..Default::default()
                },
            )
        };

        let builds = start("a", "hosts/one/image.ron").unwrap();
        assert_eq!(builds[0].name, "image");
        wait_until_finished(&builds[0]);
        assert!(!manager.context_dir("a").exists());

        for (id, config, message) in [
            ("b", "hosts/two/image.ron", "no hosts/two/image.ron"),
            ("c", "hosts/../../c/hosts/one/image.ron", "doesn't stay"),
            ("d", "/etc/hostname", "doesn't stay"),
            ("e", "", "doesn't stay"),
        ] {
            match start(id, config) {
                Err(ApiError(StatusCode::BAD_REQUEST, error)) => {
                    assert!(error.contains(message), "{error}")
                }
                Err(e) => panic!("expected an invalid context, got {e:?}"),
                Ok(_) => panic!("expected an invalid context, but builds started"),
            }
            assert!(!manager.context_dir(id).exists());
        }
    }

    #[test]
    fn contexts_are_copied_whole() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from");
        std::fs::create_dir_all(from.join("nested/deeper")).unwrap();
        std::fs::write(from.join("goldboot.ron"), "config").unwrap();
        std::fs::write(from.join("nested/deeper/file"), "nested").unwrap();
        std::os::unix::fs::symlink("nested/deeper/file", from.join("link")).unwrap();

        let to = dir.path().join("to");
        copy_dir(&from, &to).unwrap();
        assert_eq!(
            std::fs::read_to_string(to.join("goldboot.ron")).unwrap(),
            "config"
        );
        assert_eq!(
            std::fs::read_to_string(to.join("nested/deeper/file")).unwrap(),
            "nested"
        );
        assert_eq!(
            std::fs::read_link(to.join("link")).unwrap(),
            Path::new("nested/deeper/file")
        );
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
