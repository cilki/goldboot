//! State shared between a running build and the HTTP API that observes and
//! drives it.
//!
//! The build thread owns the VM. While it is *held* (at a `hold!()` marker or
//! after a failed command) it stops running its script and instead serves
//! [`HoldRequest`]s sent by API handlers, executing them against the same VNC
//! connection the script uses.

use crate::builder::{qemu::qemu_exit, vnc::VncScreenshot};
use anyhow::{Error, Result, anyhow, bail};
use goldboot::registry::protocol::{BuildPhase, BuildState, HistoryEntry, HoldInfo, VmStep};
use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

/// How to reach the VM of a build from the registry host.
#[derive(Clone, Debug)]
pub struct VmHandle {
    pub pid: u32,
    pub vnc_port: u16,
    pub ssh_port: u16,
    pub ssh_private_key: PathBuf,
    pub qmp_socket: PathBuf,
    /// What QEMU wrote
    pub log: PathBuf,
}

/// Something an API handler asks a held build to do.
pub enum HoldRequest {
    /// Run interactive steps against the VM and report how it went.
    Run {
        steps: Vec<VmStep>,
        /// Upper bound for each wait step
        timeout: Option<Duration>,
        reply: mpsc::Sender<std::result::Result<(), String>>,
    },
    /// Leave the hold and resume the build script.
    Continue {
        /// Re-run the command that failed instead of skipping it
        retry: bool,
    },
}

/// A point-in-time copy of a build's observable state.
#[derive(Clone)]
pub struct SessionSnapshot {
    pub state: BuildState,
    pub command: usize,
    pub hold: Option<HoldInfo>,
    pub error: Option<String>,
    pub vm: Option<VmHandle>,
    /// CPU time used by the VMs the build no longer has, if there were any
    pub past_cpu_time: Option<Duration>,
    pub phase: BuildPhase,
    pub phase_progress: Option<u8>,
}

struct Inner {
    state: BuildState,
    hold: Option<HoldInfo>,
    error: Option<String>,
    vm: Option<VmHandle>,
    /// Why the registry stopped the VM, if it did
    vm_stopped: Option<String>,
    /// Why the last VM was gone before the build was done with it
    vm_error: Option<String>,
    past_cpu_time: Option<Duration>,
    history: Vec<HistoryEntry>,
    /// The last screen seen before the VM went away
    last_screen: Option<Arc<VncScreenshot>>,
    /// The screen just before the VM was told to shut down, which goes into
    /// the image
    final_screen: Option<Arc<VncScreenshot>>,
    phase: BuildPhase,
}

pub struct BuildSession {
    /// Whether the build pauses at `hold!()` markers and failed commands
    /// instead of failing.
    pub hold_enabled: bool,
    inner: Mutex<Inner>,
    /// Number of the VNC command being run (1-based across the whole build)
    command: AtomicUsize,
    aborted: AtomicBool,
    requests_tx: Mutex<mpsc::Sender<HoldRequest>>,
    requests_rx: Mutex<mpsc::Receiver<HoldRequest>>,
    /// Everything the VM has written to its serial console
    serial: Mutex<String>,
    log: Mutex<Vec<String>>,
    /// Bytes of the disk converted so far, and the disk's size, while
    /// converting it into an image
    converted: AtomicU64,
    convert_total: AtomicU64,
}

impl BuildSession {
    pub fn new(hold_enabled: bool) -> Arc<Self> {
        let (requests_tx, requests_rx) = mpsc::channel();
        Arc::new(Self {
            hold_enabled,
            inner: Mutex::new(Inner {
                state: BuildState::Running,
                hold: None,
                error: None,
                vm: None,
                vm_stopped: None,
                vm_error: None,
                past_cpu_time: None,
                history: Vec::new(),
                last_screen: None,
                final_screen: None,
                phase: BuildPhase::Preparing,
            }),
            command: AtomicUsize::new(0),
            aborted: AtomicBool::new(false),
            requests_tx: Mutex::new(requests_tx),
            requests_rx: Mutex::new(requests_rx),
            serial: Mutex::new(String::new()),
            log: Mutex::new(Vec::new()),
            converted: AtomicU64::new(0),
            convert_total: AtomicU64::new(0),
        })
    }

    pub fn snapshot(&self) -> SessionSnapshot {
        let inner = self.inner.lock().unwrap();
        SessionSnapshot {
            state: inner.state,
            command: self.command.load(Ordering::Relaxed),
            hold: inner.hold.clone(),
            error: inner.error.clone(),
            vm: inner.vm.clone(),
            past_cpu_time: inner.past_cpu_time,
            phase: inner.phase,
            phase_progress: match inner.phase {
                BuildPhase::Converting => self.convert_progress(),
                _ => None,
            },
        }
    }

    /// Percent of the disk converted into an image, once its size is known.
    fn convert_progress(&self) -> Option<u8> {
        let total = self.convert_total.load(Ordering::Relaxed);
        (total > 0).then(|| {
            let done = self.converted.load(Ordering::Relaxed).min(total);
            (done as u128 * 100 / total as u128) as u8
        })
    }

    pub fn state(&self) -> BuildState {
        self.inner.lock().unwrap().state
    }

    // ── Build thread side ───────────────────────────────────────────────

    /// Advance to the next VNC command and return its number.
    pub fn next_command(&self) -> usize {
        self.command.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn command(&self) -> usize {
        self.command.load(Ordering::Relaxed)
    }

    pub fn attach_vm(&self, vm: VmHandle) {
        let mut inner = self.inner.lock().unwrap();
        inner.vm = Some(vm);
        inner.phase = BuildPhase::Running;
    }

    /// Forget the VM, which used `cpu_time` in all. Does nothing if it has
    /// been forgotten already.
    pub fn detach_vm(&self, cpu_time: Duration) {
        let mut inner = self.inner.lock().unwrap();
        if inner.vm.take().is_some() {
            *inner.past_cpu_time.get_or_insert_default() += cpu_time;
        }
    }

    pub fn set_phase(&self, phase: BuildPhase) {
        self.inner.lock().unwrap().phase = phase;
    }

    /// Count `bytes` more of a disk of `total` bytes as converted.
    pub fn add_converted(&self, bytes: u64, total: u64) {
        self.convert_total.store(total, Ordering::Relaxed);
        self.converted.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn vm(&self) -> Option<VmHandle> {
        self.inner.lock().unwrap().vm.clone()
    }

    pub fn enter_hold(&self, reason: String, failed: bool) {
        let mut inner = self.inner.lock().unwrap();
        inner.state = BuildState::Held;
        inner.hold = Some(HoldInfo { reason, failed });
    }

    pub fn leave_hold(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.state = BuildState::Running;
        inner.hold = None;

        // Requests that raced with the end of the hold must not be served by
        // a later one. Dropping them unblocks whoever is waiting on a reply.
        let requests = self.requests_rx.lock().unwrap();
        while requests.try_recv().is_ok() {}
    }

    /// Block until an API handler sends a request. Fails once the build has
    /// been aborted, or its VM is gone.
    pub fn next_request(&self) -> Result<HoldRequest> {
        let requests = self.requests_rx.lock().unwrap();
        loop {
            self.check_vm()?;
            match requests.recv_timeout(Duration::from_millis(250)) {
                Ok(request) => return Ok(request),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => bail!("build session closed"),
            }
        }
    }

    pub fn check_aborted(&self) -> Result<()> {
        if self.aborted.load(Ordering::Relaxed) {
            bail!("build aborted");
        }
        Ok(())
    }

    /// Fail if the build was aborted or its VM is gone, so that nothing waits
    /// for a guest that will never answer.
    pub fn check_vm(&self) -> Result<()> {
        self.check_aborted()?;
        match self.vm_exit() {
            None => Ok(()),
            Some(Ok(())) => bail!("the VM turned itself off"),
            Some(Err(error)) => Err(error),
        }
    }

    /// How the VM ended, once it has: see [`qemu_exit`], and [`Self::stop_vm`]
    /// for one that the registry stopped.
    pub fn vm_exit(&self) -> Option<Result<()>> {
        let inner = self.inner.lock().unwrap();
        let vm = inner.vm.as_ref()?;
        match &inner.vm_stopped {
            Some(reason) => Some(Err(anyhow!("{reason}"))),
            None => qemu_exit(vm.pid, &vm.log),
        }
    }

    /// Kill the VM because it can't go on, so that anything blocked on it fails
    /// promptly, for the given reason.
    pub fn stop_vm(&self, reason: Error) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(vm) = &inner.vm {
            let _ = kill(Pid::from_raw(vm.pid as i32), Signal::SIGKILL);
            inner.vm_stopped = Some(format!("{reason:#}"));
        }
    }

    /// The error of [`Self::check_vm`] when something that used the VM failed.
    /// QEMU closes its connections a moment before it's gone.
    pub fn vm_gone(&self) -> Option<Error> {
        let deadline = Instant::now() + Duration::from_secs(1);
        while self.vm().is_some() {
            if let Err(gone) = self.check_vm() {
                return Some(gone);
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }

    /// Keep why the VM is gone, for [`Self::explain`].
    pub fn set_vm_error(&self, gone: Error) {
        self.inner.lock().unwrap().vm_error = Some(format!("{gone:#}"));
    }

    /// Say that a build failed because its VM is gone, if it did: whatever
    /// noticed only knows that a connection broke.
    pub fn explain(&self, error: Error) -> Error {
        match self.inner.lock().unwrap().vm_error.take() {
            Some(gone) if !format!("{error:#}").contains(&gone) => error.context(gone),
            _ => error,
        }
    }

    /// Sleep for the given time, failing as soon as the build is aborted or
    /// its VM is gone.
    pub fn sleep(&self, duration: Duration) -> Result<()> {
        let end = Instant::now() + duration;
        loop {
            self.check_vm()?;
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(left.min(Duration::from_millis(250)));
        }
    }

    pub fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::Relaxed)
    }

    /// Record an interactive step that ran successfully while held.
    pub fn push_history(&self, step: VmStep) {
        self.inner.lock().unwrap().history.push(HistoryEntry {
            command: self.command(),
            step,
        });
    }

    pub fn set_last_screen(&self, screen: VncScreenshot) {
        self.inner.lock().unwrap().last_screen = Some(Arc::new(screen));
    }

    /// Keep the screen as it is just before shutdown, to store in the image.
    /// It also stands in as the last screen seen once the VM is gone.
    pub fn set_final_screen(&self, screen: VncScreenshot) {
        let screen = Arc::new(screen);
        let mut inner = self.inner.lock().unwrap();
        inner.last_screen = Some(screen.clone());
        inner.final_screen = Some(screen);
    }

    pub fn final_screen(&self) -> Option<Arc<VncScreenshot>> {
        self.inner.lock().unwrap().final_screen.clone()
    }

    pub fn append_serial(&self, text: &str) {
        self.serial.lock().unwrap().push_str(text);
    }

    pub fn log_line(&self, line: String) {
        self.log.lock().unwrap().push(line);
    }

    /// Record the outcome of the build.
    pub fn finish(&self, result: &Result<()>) {
        let mut inner = self.inner.lock().unwrap();
        inner.hold = None;
        inner.vm = None;
        match result {
            Ok(()) => inner.state = BuildState::Succeeded,
            Err(e) => {
                inner.state = BuildState::Failed;
                inner.error = Some(if self.is_aborted() {
                    "build aborted".to_string()
                } else {
                    format!("{e:#}")
                });
            }
        }
    }

    // ── API side ────────────────────────────────────────────────────────

    /// Send a request to the build thread. Only possible while held, because
    /// otherwise the build script is using the VM.
    pub fn send(&self, request: HoldRequest) -> Result<()> {
        if self.state() != BuildState::Held {
            bail!("build is not held");
        }
        self.requests_tx
            .lock()
            .unwrap()
            .send(request)
            .map_err(|_| anyhow::anyhow!("build session closed"))
    }

    /// Stop the build: wake a held build thread and kill the VM so that
    /// anything blocked on it fails promptly.
    pub fn abort(&self) {
        self.aborted.store(true, Ordering::Relaxed);
        if let Some(vm) = self.vm() {
            let _ = kill(Pid::from_raw(vm.pid as i32), Signal::SIGKILL);
        }
    }

    pub fn history(&self) -> Vec<HistoryEntry> {
        self.inner.lock().unwrap().history.clone()
    }

    pub fn last_screen(&self) -> Option<Arc<VncScreenshot>> {
        self.inner.lock().unwrap().last_screen.clone()
    }

    /// Serial console output starting at the given byte offset, plus the
    /// offset to resume from.
    pub fn serial(&self, offset: usize) -> (String, usize) {
        let serial = self.serial.lock().unwrap();
        let mut start = offset.min(serial.len());
        while !serial.is_char_boundary(start) {
            start += 1;
        }
        (serial[start..].to_string(), serial.len())
    }

    /// Log lines starting at the given offset, plus the offset to resume
    /// from.
    pub fn logs(&self, offset: usize) -> (Vec<String>, usize) {
        let log = self.log.lock().unwrap();
        let start = offset.min(log.len());
        (log[start..].to_vec(), log.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_only_accepted_while_held() {
        let session = BuildSession::new(true);
        assert!(
            session
                .send(HoldRequest::Continue { retry: false })
                .is_err()
        );

        session.enter_hold("hold!() marker".into(), false);
        session.send(HoldRequest::Continue { retry: true }).unwrap();
        assert!(matches!(
            session.next_request().unwrap(),
            HoldRequest::Continue { retry: true }
        ));

        session.leave_hold();
        assert_eq!(session.state(), BuildState::Running);
    }

    #[test]
    fn abort_wakes_a_held_build() {
        let session = BuildSession::new(true);
        session.enter_hold("hold!() marker".into(), false);
        session.abort();
        assert!(session.next_request().is_err());

        session.finish(&Err(anyhow::anyhow!("VNC poll failed")));
        let snapshot = session.snapshot();
        assert_eq!(snapshot.state, BuildState::Failed);
        assert_eq!(snapshot.error.as_deref(), Some("build aborted"));
    }

    #[test]
    fn serial_and_logs_page_by_offset() {
        let session = BuildSession::new(false);
        session.append_serial("héllo");
        session.append_serial(" world");

        let (text, next) = session.serial(0);
        assert_eq!(text, "héllo world");
        // An offset inside a multi-byte character rounds up to a boundary
        assert_eq!(session.serial(2).0, "llo world");
        assert_eq!(session.serial(next).0, "");

        session.log_line("one".into());
        session.log_line("two".into());
        assert_eq!(session.logs(1), (vec!["two".to_string()], 2));
        assert_eq!(session.logs(usize::MAX), (vec![], 2));
    }

    #[test]
    fn cpu_time_adds_up_across_vms() {
        let session = BuildSession::new(false);
        let vm = VmHandle {
            pid: 1,
            vnc_port: 5900,
            ssh_port: 2222,
            ssh_private_key: PathBuf::new(),
            qmp_socket: PathBuf::new(),
            log: PathBuf::new(),
        };
        assert_eq!(session.snapshot().past_cpu_time, None);

        session.attach_vm(vm.clone());
        session.detach_vm(Duration::from_secs(5));
        // Each VM only counts once
        session.detach_vm(Duration::from_secs(5));
        session.attach_vm(vm);
        session.detach_vm(Duration::from_secs(2));
        assert_eq!(
            session.snapshot().past_cpu_time,
            Some(Duration::from_secs(7))
        );
    }

    #[test]
    fn conversion_progress_is_reported_while_converting() {
        let session = BuildSession::new(false);
        assert_eq!(session.snapshot().phase, BuildPhase::Preparing);

        session.set_phase(BuildPhase::Converting);
        assert_eq!(session.snapshot().phase_progress, None);
        session.add_converted(256, 1024);
        session.add_converted(256, 1024);
        assert_eq!(session.snapshot().phase_progress, Some(50));
        // The last chunk may run past a size that isn't chunk-aligned
        session.add_converted(1024, 1024);
        assert_eq!(session.snapshot().phase_progress, Some(100));

        session.set_phase(BuildPhase::Storing);
        assert_eq!(session.snapshot().phase_progress, None);
    }

    #[test]
    fn history_records_the_held_command() {
        let session = BuildSession::new(true);
        session.next_command();
        session.next_command();
        session.push_history(VmStep::Enter(None));

        let history = session.history();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].command, 2);
    }
}
