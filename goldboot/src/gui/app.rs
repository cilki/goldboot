//! Drives the UI (`ui/app.slint`): keeps what it shows up to date with the
//! deploy state and the registry, and acts on what the user does.
//!
//! Everything here runs on the UI thread. Work that blocks (the registry, the
//! test VM consoles, the debug shell) runs on threads of its own and hands
//! its results back with [`post`].

use super::{
    App, Apply, Console, Hotkey, HotkeyTone, InfoRow, Label, List, ListItem, LoginForm, Options,
    Page, Selection, Ui, block_grid, console, display, format, labels,
    state::{AppState, BlockState, SelectedImage, scan_block_devices, scan_local_images},
};
use crate::registry::{
    Client,
    protocol::{
        BuildPhase, BuildState, BuildStatus, PowerAction, RegistryImageEntry, TestVmState,
        TestVmStatus,
    },
};
use slint::{
    ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer,
    TimerMode, VecModel,
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use tracing::{debug, error, info, warn};

/// How often the registry's library and builds are refreshed, and the state
/// of the test VM on show
const REFRESH_INTERVAL: Duration = Duration::from_secs(2);

/// How often the progress of a write is redrawn
const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);

/// How long closing the UI waits for the registry to stop the test VM on show
const STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// How long the bootloader menu waits before booting an OS that's on a disk
#[cfg(feature = "uki")]
const BOOT_COUNTDOWN: Duration = Duration::from_secs(10);

// Keys as Slint reports them
const KEY_UP: &str = "\u{f700}";
const KEY_DOWN: &str = "\u{f701}";
const KEY_RETURN: &str = "\n";
const KEY_ESCAPE: &str = "\u{1b}";
const KEY_DELETE: &str = "\u{7f}";
const KEY_PAGE_UP: &str = "\u{f72c}";
const KEY_PAGE_DOWN: &str = "\u{f72d}";
const KEY_HOME: &str = "\u{f729}";
const KEY_END: &str = "\u{f72b}";
const KEY_F5: &str = "\u{f708}";
#[cfg(feature = "debug-shell")]
const KEY_F9: &str = "\u{f70c}";
const KEY_F10: &str = "\u{f70d}";
const KEY_F12: &str = "\u{f70f}";

thread_local! {
    static CONTROLLER: RefCell<Option<Controller>> = const { RefCell::new(None) };
}

/// Run something with the controller: now, or right after whatever has it
/// now when the UI called back into it.
fn with(f: impl FnOnce(&mut Controller) + 'static) {
    CONTROLLER.with(|cell| match cell.try_borrow_mut() {
        Ok(mut controller) => {
            if let Some(controller) = controller.as_mut() {
                f(controller);
            }
        }
        Err(_) => Timer::single_shot(Duration::ZERO, move || with(f)),
    });
}

/// Like [`with`], with the console on show.
fn with_console(f: impl FnOnce(&mut console::Session) + 'static) {
    with(|c| {
        c.test.as_mut().and_then(|t| t.console.as_mut()).map(f);
    })
}

/// Like [`with`], for callbacks that must answer right away.
fn ask<R>(default: R, f: impl FnOnce(&mut Controller) -> R) -> R {
    CONTROLLER.with(|cell| match cell.try_borrow_mut() {
        Ok(mut controller) => controller.as_mut().map(f).unwrap_or(default),
        Err(_) => default,
    })
}

/// Hand something from another thread to the controller.
fn post(event: Event) {
    let _ = slint::invoke_from_event_loop(move || with(move |c| c.event(event)));
}

enum Event {
    Connected {
        result: Result<Arc<Client>, String>,
        /// Whether the user asked for it, rather than it being tried at
        /// startup
        asked: bool,
        /// Which attempt it was; only the latest counts
        attempt: u64,
    },
    Refreshed {
        /// The registry the snapshot is of
        client: Arc<Client>,
        result: Result<Snapshot, String>,
    },
    /// Something done in the background, and why it failed if it did
    Done {
        /// The row hidden meanwhile
        hidden: Option<Row>,
        result: Result<(), String>,
    },
    /// The registry started the VM of a test, or why it didn't
    VmStarted {
        /// Which test it was; only the latest counts
        attempt: u64,
        result: Result<TestVmStatus, String>,
    },
    /// What the registry says of the test VM on show
    VmStatus {
        id: String,
        result: Result<TestVmStatus, String>,
    },
    /// The screen an image was built with, if it has one, by image id
    Screenshot {
        id: String,
        pixels: Option<SharedPixelBuffer<Rgba8Pixel>>,
    },
    Console {
        id: String,
        update: console::Update,
    },
    /// A boot entry chosen in the post-write dialog was installed, as this
    /// `Boot####`, or why it wasn't
    BootInstalled {
        choice: Next,
        result: Result<u16, String>,
    },
    #[cfg(feature = "debug-shell")]
    Terminal(super::terminal::Notice),
}

/// The registry's state at one point.
struct Snapshot {
    images: Vec<RegistryImageEntry>,
    builds: Vec<BuildStatus>,
    build_screens: Screens,
}

/// The screens of builds, by id
type Screens = HashMap<String, SharedPixelBuffer<Rgba8Pixel>>;

fn images(screens: Screens) -> HashMap<String, Image> {
    screens
        .into_iter()
        .map(|(id, pixels)| (id, Image::from_rgba8(pixels)))
        .collect()
}

/// What a row of a list stands for. Selections are kept as rows rather than
/// indices so they stay put when the registry's lists change.
#[derive(Debug, Clone, PartialEq)]
enum Row {
    Image(SelectedImage),
    /// A device, by name
    Device(String),
    /// A bootloader, by index
    #[cfg(feature = "uki")]
    Target(usize),
}

/// What to do once the post-write dialog is answered.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Next {
    Verify,
    /// Add a boot entry for the written disk's ESP
    InstallEntry,
    /// Put goldboot.efi on the written disk's ESP and boot it next
    InstallUki,
    Back,
}

impl Next {
    fn hotkey(self) -> Hotkey {
        match self {
            Next::Verify => hotkey("V", "Verify written data", "post-verify"),
            Next::InstallEntry => hotkey("E", "Install boot entry", "post-entry"),
            Next::InstallUki => hotkey("U", "Install goldboot UKI", "post-uki"),
            Next::Back => hotkey("B", "Back to the images", "post-back"),
        }
    }
}

/// The boot entries the post-write dialog offers for the written disk.
#[derive(Default)]
struct BootSetup {
    /// The goldboot.efi to offer, looked up once the dialog opens
    uki: Option<crate::boot::UkiSource>,
    /// Those installed already
    done: Vec<Next>,
    /// One is being installed
    busy: bool,
    /// What happened to the last one
    status: String,
}

/// An image being tried out in a VM on the registry, which lasts as long as
/// its console is on show.
struct Test {
    /// The registry the VM is on
    client: Arc<Client>,
    /// The VM, once the registry started it
    id: Option<String>,
    /// The VM's display, once it runs
    console: Option<console::Session>,
    /// The display went away
    closed: bool,
    /// Why, if the VM isn't what ended it
    lost: Option<String>,
    /// The registry is being asked about the VM
    polling: bool,
    last_poll: Option<Instant>,
}

impl Test {
    /// Close the console and have the registry stop the VM, which discards
    /// what it wrote. The result tells when the registry answered.
    fn stop(self) -> std::sync::mpsc::Receiver<()> {
        let (done, stopped) = std::sync::mpsc::channel();
        let Self { client, id, .. } = self;
        // A VM the registry hasn't started yet is stopped once it has
        if let Some(id) = id {
            stop_vm(client, id, Some(done));
        }
        stopped
    }
}

/// Have the registry stop a test VM, in the background.
fn stop_vm(client: Arc<Client>, id: String, done: Option<std::sync::mpsc::Sender<()>>) {
    std::thread::spawn(move || {
        // It may have stopped by itself
        match client.stop_vm(&id) {
            Ok(()) => info!(vm = %id, "Stopped the test VM"),
            Err(e) => debug!(vm = %id, error = %format!("{e:#}"), "The test VM wasn't stopped"),
        }
        drop(done);
    });
}

/// A yes-or-no question asked in a dialog.
enum Question {
    /// Restart under sudo, which writing to devices needs
    Sudo,
    Reboot,
    /// Delete this image from the registry
    Delete {
        name: String,
        tag: String,
    },
}

impl Question {
    /// The dialog's title and text.
    fn text(&self) -> (String, String) {
        match self {
            Question::Sudo => (
                "Elevated Permissions Required".into(),
                "Elevated permissions are required to write images. Restart goldboot with sudo?"
                    .into(),
            ),
            Question::Reboot => ("Reboot".into(), "Reboot this machine now?".into()),
            Question::Delete { name, tag } => (
                "Delete Image".into(),
                format!("Delete {name}:{tag} from the registry? This can't be undone."),
            ),
        }
    }
}

#[derive(Default)]
struct Login {
    open: bool,
    busy: bool,
    error: String,
    /// Open the dialog once the image list is shown
    deferred: bool,
}

/// The models behind the UI's lists, kept for the life of the UI so updates
/// only touch the rows that changed.
#[derive(Default)]
struct Models {
    items: Rc<VecModel<ListItem>>,
    hotkeys: Rc<VecModel<Hotkey>>,
    image_info: Rc<VecModel<InfoRow>>,
    image_elements: Rc<VecModel<Label>>,
    device_info: Rc<VecModel<InfoRow>>,
    apply_speeds: Rc<VecModel<InfoRow>>,
    apply_choices: Rc<VecModel<Hotkey>>,
    addresses: Rc<VecModel<SharedString>>,
}

/// Replace the rows of a model, touching only those that changed.
fn update<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: Vec<T>) {
    if model.row_count() != rows.len() {
        model.set_vec(rows);
        return;
    }
    for (i, row) in rows.into_iter().enumerate() {
        if model.row_data(i).as_ref() != Some(&row) {
            model.set_row_data(i, row);
        }
    }
}

fn hotkey(key: &str, label: &str, action: &str) -> Hotkey {
    Hotkey {
        key: key.into(),
        label: label.into(),
        action: action.into(),
        tone: HotkeyTone::Normal,
    }
}

fn info(label: &str, value: impl Into<SharedString>) -> InfoRow {
    InfoRow {
        label: label.into(),
        value: value.into(),
        warn: false,
    }
}

fn item(title: impl Into<SharedString>) -> ListItem {
    ListItem {
        title: title.into(),
        enabled: true,
        progress: -1.0,
        ..Default::default()
    }
}

/// Whether a registry's address is HTTPS, or what's wrong with it.
fn check_address(address: &str) -> Result<bool, &'static str> {
    match url::Url::parse(address) {
        _ if address.is_empty() => Err(""),
        Ok(url) if url.scheme() == "https" => Ok(true),
        Ok(url) if url.scheme() == "http" => Ok(false),
        Ok(_) => Err("✗ Must start with https:// or http://"),
        Err(url::ParseError::EmptyHost) => {
            Err("✗ Missing host (e.g. https://registry.example.com)")
        }
        Err(_) => Err("✗ Invalid URL"),
    }
}

/// How long to wait at startup for this machine to get an address
#[cfg(feature = "uki")]
const NETWORK_WAIT: Duration = Duration::from_secs(30);

/// Wait (up to [`NETWORK_WAIT`]) for this machine to get an address from the
/// DHCP the init script runs in the background, unless the registry at
/// `address` is on this machine.
#[cfg(feature = "uki")]
fn wait_for_network(address: &str) {
    let local = crate::registry::registry_root(address)
        .ok()
        .and_then(|url| {
            url.host().map(|host| match host {
                url::Host::Domain(name) => name == "localhost",
                url::Host::Ipv4(ip) => ip.is_loopback(),
                url::Host::Ipv6(ip) => ip.is_loopback(),
            })
        })
        .unwrap_or(false);
    if local {
        return;
    }
    let start = Instant::now();
    while super::state::collect_ip_addresses().is_empty() {
        if start.elapsed() >= NETWORK_WAIT {
            info!("No network address yet; connecting anyway");
            return;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    debug!(waited = ?start.elapsed(), "Got a network address");
}

/// Restart the machine (UKI mode), or ask the system to. Returns only if it
/// couldn't.
pub fn reboot() -> Result<(), String> {
    #[cfg(feature = "uki")]
    {
        use nix::sys::reboot::{RebootMode, reboot};
        nix::unistd::sync();
        let Err(e) = reboot(RebootMode::RB_AUTOBOOT);
        Err(format!("Failed to reboot: {}", e.desc()))
    }
    #[cfg(not(feature = "uki"))]
    {
        // systemd lets the logged-in user reboot without being root
        for command in [&["systemctl", "reboot"][..], &["reboot"][..]] {
            match std::process::Command::new(command[0])
                .args(&command[1..])
                .status()
            {
                Ok(status) if status.success() => return Ok(()),
                Ok(status) => warn!(command = command[0], ?status, "Reboot command failed"),
                Err(e) => debug!(command = command[0], error = %e, "Reboot command unavailable"),
            }
        }
        Err("Failed to reboot: neither `systemctl reboot` nor `reboot` worked".into())
    }
}

struct Controller {
    app: App,
    models: Models,
    state: AppState,
    page: Page,
    /// Whether the process can write to devices
    is_root: bool,

    /// The registry the UI is connected to, or without one, the one to offer
    /// in the login dialog
    address: String,
    auth: Option<(String, String)>,
    /// The address and credentials of the registry being connected to
    connecting: Option<(String, Option<(String, String)>)>,
    /// The latest attempt to connect, so earlier ones that finish later are
    /// ignored
    connect_attempt: u64,
    builds: Vec<BuildStatus>,
    build_screens: HashMap<String, Image>,
    /// The screens images were built with, by image id: empty while one is
    /// loading, and for images without one
    screenshots: HashMap<String, Image>,
    /// Why the last refresh failed
    registry_error: Option<String>,
    /// Rows of images being deleted, hidden until the registry no longer
    /// reports them
    hidden: Vec<Row>,
    refreshing: bool,
    last_refresh: Option<Instant>,

    /// The selected row of each page with a list
    selections: HashMap<Page, Row>,
    /// When the selected bootloader is booted, unless a key is pressed
    #[cfg(feature = "uki")]
    countdown: Option<Instant>,
    /// When this machine's addresses were last looked up
    #[cfg(feature = "uki")]
    last_addresses: Option<Instant>,

    error: Option<String>,
    login: Login,
    question: Option<Question>,

    /// The answer the post-write dialog has selected, once it's shown
    next: Option<Next>,
    boot: BootSetup,
    last_progress: Option<Instant>,

    /// The test whose console is on show
    test: Option<Test>,
    /// The latest test, so the VM of an earlier one that starts later is
    /// stopped
    test_attempt: u64,

    #[cfg(feature = "debug-shell")]
    terminal: Option<super::terminal::Terminal>,
    #[cfg(feature = "debug-shell")]
    terminal_redraw: bool,
}

pub fn run(options: Options) -> std::process::ExitCode {
    let app = match App::new() {
        Ok(app) => app,
        Err(e) => {
            error!(error = %e, "Failed to start the UI");
            return std::process::ExitCode::FAILURE;
        }
    };
    if options.fullscreen {
        app.window().set_fullscreen(true);
    }

    #[cfg(debug_assertions)]
    app.global::<Ui>().set_version(
        format!(
            "goldboot v{}-{} ({})",
            env!("CARGO_PKG_VERSION"),
            option_env!("GIT_HASH").unwrap_or("unknown"),
            option_env!("BUILD_DATE").unwrap_or("unknown"),
        )
        .into(),
    );

    let controller = Controller::new(&app, &options);
    CONTROLLER.with(|cell| *cell.borrow_mut() = Some(controller));

    connect_callbacks(&app);
    with(move |c| {
        // Go straight to the registry's library when there's one where
        // it's expected; ask where it is otherwise
        c.connect(options.registry, options.auth, false);
        c.sync();
    });

    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(100), || {
        with(|c| c.tick())
    });

    let result = app.run();
    drop(timer);
    // Close consoles and the debug shell before the event loop goes away
    let controller = CONTROLLER.with(|cell| cell.borrow_mut().take());
    if let Some(test) = controller.and_then(|c| c.test) {
        // The registry stops a VM nobody looks at, but not right away
        let _ = test.stop().recv_timeout(STOP_TIMEOUT);
    }
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            error!(error = %e, "The UI failed");
            std::process::ExitCode::FAILURE
        }
    }
}

fn connect_callbacks(app: &App) {
    let list = app.global::<List>();
    let form = app.global::<LoginForm>();
    let console = app.global::<Console>();

    app.on_key(|text, control| ask(false, |c| c.key(&text, control)));
    app.global::<Ui>()
        .on_action(|name| with(move |c| c.action(&name)));
    list.on_select(|index| with(move |c| c.select_index(index)));
    list.on_activate(|index| {
        with(move |c| {
            c.select_index(index);
            c.activate();
        })
    });

    form.on_edited(|| with(|c| c.sync_login()));
    form.on_connect(|| with(|c| c.login_connect()));

    console.on_key(|text, down| with(move |c| c.console_key(&text, down)));
    console.on_pointer(|x, y, width, height, kind, button| {
        with_console(move |c| c.pointer(x, y, width, height, kind, button))
    });
    console.on_scroll(|x, y, width, height, delta| {
        with_console(move |c| c.scroll(x, y, width, height, delta))
    });
    console.on_blur(|| with_console(|c| c.release_keys()));

    #[cfg(feature = "debug-shell")]
    {
        let shell = app.global::<super::DebugShell>();
        shell.on_key(|text, control, alt, shift| {
            ask(false, |c| {
                if text == KEY_F9 {
                    c.close_shell();
                    return true;
                }
                let used = c
                    .terminal
                    .as_ref()
                    .map(|t| t.key(&text, control, alt, shift))
                    .unwrap_or(false);
                // Scrolling back doesn't go through the shell
                c.redraw_terminal();
                used
            })
        });
        shell.on_scroll(|delta| {
            with(move |c| {
                if let Some(terminal) = &c.terminal {
                    terminal.scroll((delta / 20.0).round() as i32);
                    c.redraw_terminal();
                }
            })
        });
        shell.on_resized(|width, height| {
            with(move |c| {
                let scale = c.app.window().scale_factor();
                if let Some(terminal) = c.terminal.as_mut() {
                    terminal.resize((width * scale) as u32, (height * scale) as u32);
                    c.redraw_terminal();
                }
            })
        });
    }
}

/// Whether something last done at `last` is to be done again.
fn due(last: Option<Instant>, interval: Duration) -> bool {
    last.is_none_or(|last| last.elapsed() >= interval)
}

impl Controller {
    fn new(app: &App, options: &Options) -> Self {
        let models = Models::default();
        let selection = app.global::<Selection>();
        let apply = app.global::<Apply>();
        app.global::<List>()
            .set_items(ModelRc::from(models.items.clone()));
        app.global::<Ui>()
            .set_hotkeys(ModelRc::from(models.hotkeys.clone()));
        selection.set_image_info(ModelRc::from(models.image_info.clone()));
        selection.set_image_elements(ModelRc::from(models.image_elements.clone()));
        selection.set_device_info(ModelRc::from(models.device_info.clone()));
        apply.set_speeds(ModelRc::from(models.apply_speeds.clone()));
        apply.set_choices(ModelRc::from(models.apply_choices.clone()));
        app.set_addresses(ModelRc::from(models.addresses.clone()));

        let state = AppState::new();
        #[cfg(feature = "uki")]
        let page = if state.boot_targets.is_empty() {
            Page::Images
        } else {
            Page::BootTargets
        };
        #[cfg(not(feature = "uki"))]
        let page = Page::Images;

        #[cfg(feature = "uki")]
        let default_target = crate::boot_scan::default_target(&state.boot_targets);
        #[cfg(feature = "uki")]
        let selections = default_target
            .map(|i| (Page::BootTargets, Row::Target(i)))
            .into_iter()
            .collect();
        #[cfg(not(feature = "uki"))]
        let selections = HashMap::new();

        Self {
            app: app.clone_strong(),
            models,
            #[cfg(feature = "uki")]
            countdown: default_target.map(|_| Instant::now() + BOOT_COUNTDOWN),
            page,
            state,
            is_root: crate::sudo::is_root(),
            address: options.registry.clone(),
            auth: options.auth.clone(),
            connecting: None,
            connect_attempt: 0,
            builds: Vec::new(),
            build_screens: HashMap::new(),
            screenshots: HashMap::new(),
            registry_error: None,
            hidden: Vec::new(),
            refreshing: false,
            last_refresh: None,
            selections,
            #[cfg(feature = "uki")]
            last_addresses: None,
            error: None,
            login: Login::default(),
            question: None,
            next: None,
            boot: BootSetup::default(),
            last_progress: None,
            test: None,
            test_attempt: 0,
            #[cfg(feature = "debug-shell")]
            terminal: None,
            #[cfg(feature = "debug-shell")]
            terminal_redraw: false,
        }
    }

    fn client(&self) -> Option<Arc<Client>> {
        self.state.registry_client.clone()
    }

    fn show_error(&mut self, error: impl Into<String>) {
        let error = error.into();
        warn!(error, "Showing an error");
        self.error = Some(error);
    }

    // ── Things happening ────────────────────────────────────────────────

    fn tick(&mut self) {
        let mut changed = false;

        #[cfg(feature = "uki")]
        if let (Page::BootTargets, Some(deadline)) = (self.page, self.countdown) {
            if Instant::now() >= deadline {
                self.countdown = None;
                self.activate();
            }
            changed = true;
        }

        // DHCP runs in the background, so the addresses can come after the UI
        #[cfg(feature = "uki")]
        if self.page == Page::Images && due(self.last_addresses, REFRESH_INTERVAL) {
            self.last_addresses = Some(Instant::now());
            let addresses = super::state::collect_ip_addresses();
            if addresses != self.state.ip_addresses {
                self.state.ip_addresses = addresses;
                changed = true;
            }
        }

        if self.page == Page::Apply && due(self.last_progress, PROGRESS_INTERVAL) {
            self.sync_apply();
            changed = true;
        }

        if matches!(self.page, Page::Images | Page::Image)
            && !self.refreshing
            && due(self.last_refresh, REFRESH_INTERVAL)
        {
            self.refresh();
        }

        if let Some(test) = &self.test
            && !test.polling
            && due(test.last_poll, REFRESH_INTERVAL)
        {
            self.poll_test();
        }

        if changed {
            self.sync();
        }
    }

    fn event(&mut self, event: Event) {
        match event {
            Event::Connected {
                result,
                asked,
                attempt,
            } => {
                if attempt != self.connect_attempt {
                    debug!(attempt, "Ignoring an earlier attempt to connect");
                    return;
                }
                let Some((address, auth)) = self.connecting.take() else {
                    return;
                };
                self.login.busy = false;
                if result.is_ok() || self.client().is_none() {
                    self.address = address.clone();
                    self.auth = auth;
                }
                match result {
                    Ok(client) => {
                        info!(registry = %client.address(), "Connected to the registry");
                        self.address = client.address();
                        self.state.registry_client = Some(client);
                        self.state.registry_images.clear();
                        self.builds.clear();
                        // Those of the previous registry
                        self.hidden.clear();
                        self.refreshing = false;
                        self.registry_error = None;
                        self.login = Login::default();
                        self.app.global::<LoginForm>().set_password("".into());
                        self.app.invoke_focus_main();
                        self.refresh();
                    }
                    Err(e) if asked => self.login.error = e,
                    Err(e) => {
                        info!(registry = %address, error = %e, "No registry");
                        self.login.error = format!("Couldn't reach {address}: {e}");
                        self.login.deferred = true;
                    }
                }
            }
            Event::Refreshed { client, result } => {
                if !self.client().is_some_and(|c| Arc::ptr_eq(&c, &client)) {
                    debug!("Ignoring what the previous registry reported");
                    return;
                }
                self.refreshing = false;
                match result {
                    Ok(snapshot) => {
                        self.registry_error = None;
                        self.hidden.retain(|row| match row {
                            Row::Image(SelectedImage::Registry { name, tag }) => snapshot
                                .images
                                .iter()
                                .any(|image| &image.name == name && &image.tag == tag),
                            _ => false,
                        });
                        self.state.registry_images = snapshot.images;
                        self.builds = snapshot.builds;
                        let mut build_screens = images(snapshot.build_screens);
                        // Keep showing the last screen of the build on show
                        // after its VM shuts down
                        if let Some(SelectedImage::Build { id, .. }) = &self.state.selected_image
                            && !build_screens.contains_key(id)
                            && let Some(screen) = self.build_screens.remove(id)
                        {
                            build_screens.insert(id.clone(), screen);
                        }
                        self.build_screens = build_screens;
                        self.follow_build();
                    }
                    Err(e) => self.registry_error = Some(e),
                }
            }
            Event::Done { hidden, result } => {
                if let Err(e) = result {
                    self.hidden.retain(|row| Some(row) != hidden.as_ref());
                    self.show_error(e);
                }
                self.refresh();
            }
            Event::VmStarted { attempt, result } => {
                let test = self.test.as_mut().filter(|_| attempt == self.test_attempt);
                match (test, result) {
                    (Some(test), Ok(vm)) => {
                        info!(vm = %vm.id, image = %vm.name, tag = %vm.tag, "Started a test VM");
                        test.id = Some(vm.id.clone());
                        test.last_poll = Some(Instant::now());
                        self.show_vm(vm);
                    }
                    (Some(_), Err(e)) => self.end_test(Some(e)),
                    // The console was left before the VM started
                    (None, Ok(vm)) => {
                        if let Some(client) = self.client() {
                            stop_vm(client, vm.id, None);
                        }
                    }
                    (None, Err(_)) => {}
                }
            }
            Event::VmStatus { id, result } => {
                let Some(test) = self.test.as_mut().filter(|t| t.id.as_ref() == Some(&id)) else {
                    return;
                };
                test.polling = false;
                match (result, test.closed) {
                    (Ok(vm), _) => self.show_vm(vm),
                    (Err(e), true) => {
                        self.end_test(Some(format!("Lost the test VM's console: {e}")))
                    }
                    // Asked again soon
                    (Err(e), false) => {
                        debug!(vm = %id, error = %e, "Failed to ask about the test VM");
                        if test.console.is_none() {
                            self.app.global::<Console>().set_status(e.into());
                        }
                    }
                }
            }
            Event::Screenshot { id, pixels } => {
                let screen = pixels.map(Image::from_rgba8).unwrap_or_default();
                self.screenshots.insert(id, screen);
            }
            Event::Console { id, update } => {
                let Some(test) = self.test.as_mut() else {
                    return;
                };
                let Some(console) = test.console.as_mut().filter(|c| c.id == id) else {
                    return;
                };
                match update {
                    console::Update::Frame(pixels) => {
                        console.screen = (pixels.width(), pixels.height());
                        self.app
                            .global::<Console>()
                            .set_screen(Image::from_rgba8(pixels));
                    }
                    console::Update::Status(status) => {
                        self.app.global::<Console>().set_status(status.into())
                    }
                    // What the registry says of the VM tells how it ended
                    console::Update::Closed(failure) => {
                        test.console = None;
                        test.closed = true;
                        test.lost = failure;
                        self.app
                            .global::<Console>()
                            .set_status("Disconnected".into());
                        self.poll_test();
                    }
                }
                // Frames come often, and nothing else changed
                return;
            }
            Event::BootInstalled { choice, result } => {
                self.boot.busy = false;
                match result {
                    Ok(id) => {
                        self.boot.done.push(choice);
                        self.boot.status = if choice == Next::InstallUki {
                            format!("Installed goldboot as Boot{id:04X}, which boots next")
                        } else {
                            format!("Added boot entry Boot{id:04X}")
                        };
                    }
                    Err(e) => {
                        self.boot.status.clear();
                        self.show_error(e);
                    }
                }
                if self.next.is_some() {
                    self.next = Some(self.default_choice());
                }
                self.sync_apply();
            }
            #[cfg(feature = "debug-shell")]
            Event::Terminal(notice) => match notice {
                super::terminal::Notice::Wakeup => {
                    self.redraw_terminal();
                    return;
                }
                super::terminal::Notice::Exit => self.close_shell(),
            },
        }
        self.sync();
    }

    // ── The registry ────────────────────────────────────────────────────

    fn connect(&mut self, address: String, auth: Option<(String, String)>, asked: bool) {
        self.connect_attempt += 1;
        let attempt = self.connect_attempt;
        self.connecting = Some((address.clone(), auth.clone()));
        // The login dialog stays usable while the startup attempt waits for
        // the network
        self.login.busy = asked;
        self.login.error.clear();
        std::thread::spawn(move || {
            #[cfg(feature = "uki")]
            if !asked {
                wait_for_network(&address);
            }
            // Listing the images is also what checks the credentials
            let result = Client::new(&address, auth)
                .and_then(|client| client.list_images().map(|_| Arc::new(client)))
                .map_err(|e| format!("{e:#}"));
            post(Event::Connected {
                result,
                asked,
                attempt,
            });
        });
    }

    fn refresh(&mut self) {
        let Some(client) = self.client() else { return };
        if self.refreshing {
            return;
        }
        self.refreshing = true;
        self.last_refresh = Some(Instant::now());

        // Only fetch the screens that are on show
        let show_builds = self.page == Page::Images;
        let shown = match self.page {
            Page::Image => self.state.selected_image.clone(),
            _ => None,
        };
        std::thread::spawn(move || {
            let result = (|| -> anyhow::Result<Snapshot> {
                // Builds first: a build is stored in the library before it
                // succeeds, so the images listed after it include its image
                let builds = client.list_builds()?;
                let images = client.list_images()?;

                let build_screens = builds
                    .iter()
                    .filter(|b| b.state.is_active())
                    .filter(|b| {
                        show_builds
                            || matches!(&shown, Some(SelectedImage::Build { id, .. }) if *id == b.id)
                    })
                    .filter_map(|b| {
                        let screen = client.screenshot(&b.id, None).ok()?;
                        Some((b.id.clone(), display::decode_screenshot(&screen.png)?))
                    })
                    .collect();
                Ok(Snapshot {
                    images,
                    builds,
                    build_screens,
                })
            })()
            .map_err(|e| format!("{e:#}"));
            post(Event::Refreshed { client, result });
        });
    }

    /// Do something with the registry in the background. When that removes
    /// what a row stands for, the row is `hidden` meanwhile.
    fn in_background(
        &mut self,
        hidden: Option<Row>,
        work: impl FnOnce(&Client) -> anyhow::Result<()> + Send + 'static,
    ) {
        let Some(client) = self.client() else { return };
        self.hidden.extend(hidden.clone());
        std::thread::spawn(move || {
            let result = work(&client).map_err(|e| format!("{e:#}"));
            post(Event::Done { hidden, result });
        });
    }

    fn delete_image(&mut self, name: String, tag: String) {
        let row = Row::Image(SelectedImage::Registry {
            name: name.clone(),
            tag: tag.clone(),
        });
        self.in_background(Some(row), move |client| client.delete_image(&name, &tag));
    }

    // ── Testing an image in a VM ────────────────────────────────────────

    /// Boot the selected image in a VM on the registry and show its console,
    /// which says what the VM is waiting for until it runs.
    fn start_test(&mut self) {
        let (Some(client), Some(SelectedImage::Registry { name, tag })) =
            (self.client(), self.state.selected_image.clone())
        else {
            return;
        };
        if self.page != Page::Image {
            return;
        }
        self.test_attempt += 1;
        let attempt = self.test_attempt;
        self.test = Some(Test {
            client: client.clone(),
            id: None,
            console: None,
            closed: false,
            lost: None,
            polling: false,
            last_poll: None,
        });
        let console = self.app.global::<Console>();
        console.set_title(format!("{name}:{tag}").into());
        console.set_status("Starting".into());
        console.set_cpu("".into());
        console.set_screen(Image::default());
        console.set_waiting("Starting the VM".into());
        console.set_progress(-1.0);
        self.page = Page::Console;
        std::thread::spawn(move || {
            let result = client.start_vm(&name, &tag).map_err(|e| format!("{e:#}"));
            post(Event::VmStarted { attempt, result });
        });
    }

    /// Ask the registry about the test VM, once it started one.
    fn poll_test(&mut self) {
        let Some(test) = self.test.as_mut() else {
            return;
        };
        let (Some(id), false) = (test.id.clone(), test.polling) else {
            return;
        };
        test.polling = true;
        test.last_poll = Some(Instant::now());
        let client = test.client.clone();
        std::thread::spawn(move || {
            let result = client.vm(&id).map_err(|e| format!("{e:#}"));
            post(Event::VmStatus { id, result });
        });
    }

    /// Show what the registry says of the test VM: what it's waiting for,
    /// its console once it runs, and the image again once it's over.
    fn show_vm(&mut self, vm: TestVmStatus) {
        let Some(test) = self.test.as_mut() else {
            return;
        };
        let console = self.app.global::<Console>();
        match vm.state {
            TestVmState::Preparing => {
                console.set_status("Preparing".into());
                console.set_waiting(format::vm_detail(&vm).into());
                console.set_progress(vm.progress.map(|p| p as f32 / 100.0).unwrap_or(-1.0));
            }
            // Over, though the registry is yet to notice: it stops a VM
            // whose display has no clients left
            TestVmState::Running | TestVmState::Stopped if test.closed => {
                let lost = test.lost.take();
                self.end_test(lost.map(|e| format!("Lost the test VM's console: {e}")))
            }
            TestVmState::Running => {
                console.set_cpu(vm.cpu_usage.map(format::cpu).unwrap_or_default().into());
                if test.console.is_none() {
                    console.set_status("Connecting".into());
                    console.set_waiting("".into());
                    let id = vm.id.clone();
                    test.console = Some(console::Session::open(
                        test.client.clone(),
                        vm.id,
                        move |update| {
                            post(Event::Console {
                                id: id.clone(),
                                update,
                            })
                        },
                    ));
                }
            }
            TestVmState::Stopped => self.end_test(None),
            TestVmState::Failed => self.end_test(Some(
                vm.error.unwrap_or_else(|| "The test VM failed".into()),
            )),
        }
    }

    /// Leave the console, which stops the test VM, and show the image again,
    /// with what went wrong if something did.
    fn end_test(&mut self, error: Option<String>) {
        if let Some(test) = self.test.take() {
            test.stop();
        }
        if self.page == Page::Console {
            self.page = Page::Image;
            self.app.invoke_focus_main();
            self.refresh();
        }
        if let Some(error) = error {
            self.show_error(error);
        }
    }

    /// A key pressed or released in the console.
    fn console_key(&mut self, text: &str, down: bool) {
        const RIGHT_CTRL: &str = "\u{0016}";
        let Some(test) = self.test.as_mut() else {
            return;
        };
        let leave = match test.console.as_mut() {
            Some(console) => console.key(text, down),
            // There's no VM to type into yet
            None => (down && text == KEY_ESCAPE) || (!down && text == RIGHT_CTRL),
        };
        if leave {
            self.action("console-stop");
        }
    }

    // ── The debug shell ─────────────────────────────────────────────────

    #[cfg(feature = "debug-shell")]
    fn open_shell(&mut self) {
        if self.terminal.is_some() {
            return;
        }
        match super::terminal::Terminal::spawn(self.app.window().scale_factor(), |notice| {
            post(Event::Terminal(notice))
        }) {
            Ok(terminal) => self.terminal = Some(terminal),
            Err(e) => self.show_error(format!("Failed to open the debug shell: {e:#}")),
        }
    }

    #[cfg(feature = "debug-shell")]
    fn close_shell(&mut self) {
        if self.terminal.take().is_some() {
            self.app.invoke_focus_main();
        }
        self.sync();
    }

    /// Draw the terminal soon; output often comes in many small pieces.
    #[cfg(feature = "debug-shell")]
    fn redraw_terminal(&mut self) {
        if self.terminal_redraw {
            return;
        }
        self.terminal_redraw = true;
        Timer::single_shot(Duration::from_millis(16), || {
            with(|c| {
                c.terminal_redraw = false;
                if let Some(terminal) = c.terminal.as_mut() {
                    c.app
                        .global::<super::DebugShell>()
                        .set_screen(Image::from_rgba8(terminal.render()));
                }
            })
        });
    }

    // ── Input ───────────────────────────────────────────────────────────

    /// A key pressed outside of text fields, the console, and the debug
    /// shell: moves the selection, or does what the page's hotkey for it
    /// stands for. Returns whether it did something.
    fn key(&mut self, text: &str, control: bool) -> bool {
        if self.error.is_some() {
            if text == KEY_ESCAPE || text == KEY_RETURN {
                self.action("error-close");
            }
            return true;
        }
        if self.question.is_some() {
            match text.to_ascii_lowercase().as_str() {
                "y" => self.action("yes"),
                "n" | KEY_ESCAPE => self.action("no"),
                _ => {}
            }
            return true;
        }
        if self.login.open {
            if text == KEY_ESCAPE {
                self.action("login-cancel");
                return true;
            }
            return false;
        }
        if control {
            return false;
        }

        #[cfg(feature = "uki")]
        if self.page == Page::BootTargets && self.countdown.take().is_some() {
            // Any key stops the countdown, and still does what it does
            self.sync();
        }

        #[cfg(feature = "debug-shell")]
        if text == KEY_F9 && self.page != Page::Console {
            self.action("shell");
            return true;
        }

        // What hotkeys call the key
        let key = match text {
            KEY_UP if self.page == Page::Apply => return self.move_choice(-1),
            KEY_DOWN if self.page == Page::Apply => return self.move_choice(1),
            KEY_UP => return self.move_selection(-1),
            KEY_DOWN => return self.move_selection(1),
            KEY_PAGE_UP => return self.move_selection(-10),
            KEY_PAGE_DOWN => return self.move_selection(10),
            KEY_HOME => return self.move_selection(-10_000),
            KEY_END => return self.move_selection(10_000),
            KEY_ESCAPE => "Esc",
            KEY_RETURN => "Enter",
            KEY_DELETE => "Del",
            KEY_F5 => "F5",
            KEY_F10 => "F10",
            KEY_F12 => "F12",
            _ => text,
        };
        let mut hotkeys = self.hotkeys();
        if self.next.is_some() {
            hotkeys.extend(self.next_choices().into_iter().map(Next::hotkey));
        }
        let Some(hotkey) = hotkeys
            .iter()
            // The key to confirm with is shown in quotes
            .find(|h| h.key.trim_matches('\'').eq_ignore_ascii_case(key))
        else {
            return false;
        };
        self.action(&hotkey.action);
        true
    }

    /// Do what a hotkey or button stands for.
    fn action(&mut self, name: &str) {
        debug!(name, "Action");
        match name {
            "quit" => {
                #[cfg(feature = "uki")]
                if let Err(e) = reboot() {
                    self.show_error(e);
                }
                #[cfg(not(feature = "uki"))]
                let _ = slint::quit_event_loop();
            }
            "reboot" => self.question = Some(Question::Reboot),
            "delete-image" => {
                if let Some(Row::Image(SelectedImage::Registry { name, tag })) = self.selected_row()
                {
                    self.question = Some(Question::Delete { name, tag });
                }
            }
            "yes" => {
                self.app.invoke_focus_main();
                match self.question.take() {
                    Some(Question::Sudo) => match crate::sudo::reinvoke() {
                        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
                        Err(e) => {
                            error!(error = %e, "Failed to run sudo");
                            self.show_error(format!("Failed to run sudo: {e}"));
                        }
                    },
                    Some(Question::Reboot) => {
                        if let Err(e) = reboot() {
                            self.show_error(e);
                        }
                    }
                    Some(Question::Delete { name, tag }) => self.delete_image(name, tag),
                    None => {}
                }
            }
            "no" => {
                self.app.invoke_focus_main();
                // Carry on without root
                if let Some(Question::Sudo) = self.question.take() {
                    self.show_devices();
                }
            }
            "login" => self.open_login(),
            "login-cancel" => {
                self.login.open = false;
                self.login.error.clear();
                // Don't switch to a registry that answers after this
                if self.login.busy {
                    self.login.busy = false;
                    self.connecting = None;
                    self.connect_attempt += 1;
                }
                self.app.global::<LoginForm>().set_password("".into());
                self.app.invoke_focus_main();
            }
            "select" => self.activate(),
            "back" => self.back(),
            "deploy" => {
                if cfg!(feature = "uki") || self.is_root {
                    self.show_devices();
                } else {
                    self.question = Some(Question::Sudo);
                }
            }
            "test" => self.start_test(),
            #[cfg(feature = "debug-shell")]
            "shell" => self.open_shell(),
            "verify-only" => {
                if let Some(Row::Device(name)) = self.selected_row() {
                    self.select_device(&name);
                    match self.state.start_verify(true) {
                        Ok(()) => self.show_progress(),
                        Err(e) => self.show_error(e),
                    }
                }
            }
            #[cfg(feature = "uki")]
            "deploy-images" => {
                self.countdown = None;
                self.page = Page::Images;
            }
            "confirm-press" => {
                self.state.confirm_progress += 0.01;
                if self.state.confirm_progress >= 0.995 {
                    self.state.confirm_progress = 1.0;
                    match self.state.start_write() {
                        Ok(()) => self.show_progress(),
                        Err(e) => {
                            error!(error = %e, "Failed to start the write");
                            self.show_error(e);
                            self.page = Page::Devices;
                        }
                    }
                }
            }
            "post-verify" | "post-entry" | "post-uki" | "post-back" | "post-select" => {
                let Some(selected) = self.next else {
                    return;
                };
                let next = self.next_choices().into_iter().find(|&choice| {
                    choice.hotkey().action == name || (name == "post-select" && choice == selected)
                });
                if let Some(next) = next {
                    self.next = Some(next);
                    self.finish(next);
                }
            }
            "console-stop" => self.end_test(None),
            "console-cad" => {
                if let Some(console) = self.test.as_ref().and_then(|t| t.console.as_ref()) {
                    console.chord("ctrl+alt+delete");
                }
            }
            "console-reset" | "console-powerdown" => {
                if let Some(id) = self.test.as_ref().and_then(|t| t.id.clone()) {
                    let action = if name == "console-reset" {
                        PowerAction::Reset
                    } else {
                        PowerAction::Powerdown
                    };
                    self.in_background(None, move |client| client.vm_power(&id, action));
                }
            }
            "error-close" => {
                self.error = None;
                self.app.invoke_focus_main();
            }
            _ => warn!(name, "Unknown action"),
        }
        self.sync();
    }

    fn back(&mut self) {
        match self.page {
            Page::Image => self.page = Page::Images,
            Page::Devices => self.page = Page::Image,
            Page::Confirm => self.page = Page::Devices,
            Page::Console => self.end_test(None),
            _ => {}
        }
    }

    // ── Lists ───────────────────────────────────────────────────────────

    /// The index of the selected row of the list on show: the first that can
    /// be selected, unless another one was.
    fn selected(&self, rows: &[(Row, ListItem)]) -> Option<usize> {
        self.selections
            .get(&self.page)
            .and_then(|row| rows.iter().position(|(r, item)| r == row && item.enabled))
            .or_else(|| rows.iter().position(|(_, item)| item.enabled))
    }

    fn select_index(&mut self, index: i32) {
        let rows = self.rows();
        let Some((row, item)) = usize::try_from(index).ok().and_then(|i| rows.get(i)) else {
            return;
        };
        if item.enabled {
            self.selections.insert(self.page, row.clone());
        }
        self.sync();
    }

    /// Move the selection by a number of selectable rows.
    fn move_selection(&mut self, by: i32) -> bool {
        let rows = self.rows();
        let selectable: Vec<usize> = (0..rows.len()).filter(|&i| rows[i].1.enabled).collect();
        let Some(current) = self.selected(&rows) else {
            return false;
        };
        let position = selectable.iter().position(|&i| i == current).unwrap_or(0) as i32;
        let target = (position + by).clamp(0, selectable.len() as i32 - 1) as usize;
        let row = rows[selectable[target]].0.clone();
        self.selections.insert(self.page, row);
        self.sync();
        true
    }

    /// The selected row of the list on show.
    fn selected_row(&self) -> Option<Row> {
        let rows = self.rows();
        self.selected(&rows).map(|i| rows[i].0.clone())
    }

    /// Act on the selected row.
    fn activate(&mut self) {
        let Some(row) = self.selected_row() else {
            return;
        };
        match row {
            Row::Image(image) => self.show_image(image),
            Row::Device(name) => {
                self.select_device(&name);
                self.state.reset_confirm();
                self.page = Page::Confirm;
            }
            #[cfg(feature = "uki")]
            Row::Target(index) => {
                let target = &self.state.boot_targets[index];
                match crate::boot_scan::chain_load(target) {
                    Ok(id) => {
                        info!(target = %target.label(), boot_id = id, "Chain-loading boot target");
                        if let Err(e) = reboot() {
                            self.show_error(e);
                        }
                    }
                    Err(e) => {
                        error!(error = %e, "Failed to chain-load boot target");
                        self.show_error(e.to_string());
                    }
                }
            }
        }
        self.sync();
    }

    fn show_image(&mut self, image: SelectedImage) {
        self.state.selected_image = Some(image);
        self.page = Page::Image;
        self.refresh();
    }

    /// The build being shown, if an image still being built is selected and
    /// the registry still reports its build.
    fn selected_build(&self) -> Option<&BuildStatus> {
        let Some(SelectedImage::Build { id, .. }) = &self.state.selected_image else {
            return None;
        };
        self.builds.iter().find(|b| &b.id == id)
    }

    /// Show the image a selected build made once it's in the library.
    fn follow_build(&mut self) {
        let Some(build) = self.selected_build() else {
            return;
        };
        let (name, tag) = (build.name.clone(), build.tag.clone());
        let stored = self.state.registry_image(&name, &tag).is_some();
        if build.state != BuildState::Succeeded || !stored {
            return;
        }
        info!(build = %build.id, image = %format!("{name}:{tag}"), "Build finished; showing its image");
        let image = SelectedImage::Registry { name, tag };
        let built = self.state.selected_image.replace(image.clone());
        if self.selections.get(&Page::Images) == built.map(Row::Image).as_ref() {
            self.selections
                .insert(Page::Images, Row::Image(image.clone()));
        }
        if self.page == Page::Image {
            self.show_image(image);
        }
    }

    /// Load the screens the listed images were built with, in the background,
    /// and forget those of images no longer listed.
    fn load_screenshots(&mut self) {
        type Load = Box<dyn FnOnce() -> anyhow::Result<Option<Vec<u8>>> + Send>;
        let mut listed = HashSet::new();
        let mut loads: Vec<(String, Load)> = Vec::new();

        for image in &self.state.images {
            listed.insert(image.id.clone());
            if !self.screenshots.contains_key(&image.id) {
                let path = image.path.clone();
                loads.push((
                    image.id.clone(),
                    Box::new(move || goldboot_image::ImageHandle::open(path)?.read_screenshot()),
                ));
            }
        }
        let client = self.client();
        for entry in &self.state.registry_images {
            listed.insert(entry.id.clone());
            // The same image can be both local and on the registry
            if self.screenshots.contains_key(&entry.id)
                || loads.iter().any(|(id, _)| id == &entry.id)
            {
                continue;
            }
            match (&client, entry.has_screenshot) {
                (Some(client), true) => {
                    let (client, name, tag) =
                        (client.clone(), entry.name.clone(), entry.tag.clone());
                    loads.push((
                        entry.id.clone(),
                        Box::new(move || client.image_screenshot(&name, &tag)),
                    ));
                }
                (_, false) => {
                    self.screenshots.insert(entry.id.clone(), Image::default());
                }
                // Loaded once connected
                (None, true) => {}
            }
        }
        self.screenshots.retain(|id, _| listed.contains(id));
        if loads.is_empty() {
            return;
        }

        for (id, _) in &loads {
            self.screenshots.insert(id.clone(), Image::default());
        }
        std::thread::spawn(move || {
            for (id, load) in loads {
                let pixels = match load() {
                    Ok(png) => png.and_then(|png| display::decode_screenshot(&png)),
                    Err(e) => {
                        warn!(image = %id, error = %format!("{e:#}"), "Failed to load an image's screenshot");
                        None
                    }
                };
                post(Event::Screenshot { id, pixels });
            }
        });
    }

    /// The screen a library image was built with, or an empty one until it's
    /// loaded.
    fn screenshot(&self, id: &str) -> Image {
        self.screenshots.get(id).cloned().unwrap_or_default()
    }

    fn show_devices(&mut self) {
        self.state.devices = scan_block_devices();
        self.state.selected_device = None;
        self.selections.remove(&Page::Devices);
        self.page = Page::Devices;
    }

    /// Make a listed device the one to write to or verify.
    fn select_device(&mut self, name: &str) {
        self.state.selected_device = self.state.devices.iter().find(|d| d.name == name).cloned();
    }

    fn show_progress(&mut self) {
        self.next = None;
        self.boot = BootSetup::default();
        self.last_progress = None;
        self.page = Page::Apply;
        self.sync_apply();
    }

    /// The answers the post-write dialog offers.
    fn next_choices(&self) -> Vec<Next> {
        // There's nothing to verify on a device that couldn't be written
        let verified_or_failed = self
            .state
            .write_progress
            .as_ref()
            .is_some_and(|p| p.lock().is_ok_and(|p| p.verifying || p.error.is_some()));
        // Registry images are checked block by block as they're written
        let local = matches!(self.state.selected_image, Some(SelectedImage::Local(_)));

        let mut choices = Vec::new();
        if local && !verified_or_failed {
            choices.push(Next::Verify);
        }
        if self.state.written_device().is_some() {
            if !self.boot.done.contains(&Next::InstallEntry) {
                choices.push(Next::InstallEntry);
            }
            if self.boot.uki.is_some() && !self.boot.done.contains(&Next::InstallUki) {
                choices.push(Next::InstallUki);
            }
        }
        choices.push(Next::Back);
        choices
    }

    /// The answer to select first: the most likely next step.
    fn default_choice(&self) -> Next {
        let choices = self.next_choices();
        [Next::Verify, Next::InstallUki, Next::InstallEntry]
            .into_iter()
            .find(|c| choices.contains(c))
            .unwrap_or(Next::Back)
    }

    /// Move the post-write dialog's selection by a number of answers.
    fn move_choice(&mut self, by: i32) -> bool {
        let Some(next) = self.next else {
            return false;
        };
        let choices = self.next_choices();
        let position = choices.iter().position(|&c| c == next).unwrap_or(0) as i32;
        let target = (position + by).clamp(0, choices.len() as i32 - 1) as usize;
        self.next = Some(choices[target]);
        self.sync();
        true
    }

    fn finish(&mut self, next: Next) {
        // Wait for the boot entry being installed
        if self.boot.busy {
            return;
        }
        match next {
            Next::Verify => {
                self.next = None;
                if let Err(e) = self.state.start_verify(false) {
                    error!(error = %e, "Failed to start verification");
                    self.show_error(e);
                }
                self.last_progress = None;
            }
            Next::InstallEntry | Next::InstallUki => self.install_boot(next),
            Next::Back => {
                self.next = None;
                self.state.write_progress = None;
                // The ones on the disk that was written are gone
                self.state.images = scan_local_images();
                self.page = Page::Images;
            }
        }
    }

    /// Install a boot entry for the written disk in the background.
    fn install_boot(&mut self, choice: Next) {
        let Some(device) = self.state.written_device() else {
            return;
        };
        let label = self
            .state
            .selected_image_label()
            .unwrap_or_else(|| "goldboot image".into());
        let uki = self.boot.uki.clone();
        self.boot.busy = true;
        self.boot.status = if choice == Next::InstallUki {
            "Installing goldboot...".into()
        } else {
            "Installing the boot entry...".into()
        };
        std::thread::spawn(move || {
            let result = match (choice, uki) {
                (Next::InstallUki, Some(uki)) => crate::boot::install_uki(&device, &uki),
                (Next::InstallUki, None) => Err(anyhow::anyhow!("goldboot.efi wasn't found")),
                _ => crate::boot::install_boot_entry(&device, &label),
            }
            .map_err(|e| {
                error!(error = %format!("{e:#}"), "Failed to install a boot entry");
                format!("Failed to install the boot entry: {e:#}")
            });
            post(Event::BootInstalled { choice, result });
        });
    }

    fn open_login(&mut self) {
        let form = self.app.global::<LoginForm>();
        self.login.open = true;
        self.login.deferred = false;
        form.set_address(self.address.clone().into());
        let (username, password) = self.auth.clone().unwrap_or_default();
        form.set_username(username.into());
        form.set_password(password.into());
    }

    fn login_connect(&mut self) {
        let form = self.app.global::<LoginForm>();
        let address = form.get_address().trim().to_string();
        if self.login.busy || check_address(&address).is_err() {
            return;
        }
        let username = form.get_username().to_string();
        let password = form.get_password().to_string();
        let auth = (!username.is_empty() || !password.is_empty()).then_some((username, password));
        self.connect(address, auth, true);
        self.sync();
    }

    // ── What the UI shows ───────────────────────────────────────────────

    /// The rows of the list on show.
    fn rows(&self) -> Vec<(Row, ListItem)> {
        let mut rows = Vec::new();
        match self.page {
            Page::Images => {
                for build in self.builds.iter().filter(|b| b.state.is_active()) {
                    // The VM's screen while it's up, and a spinner before it
                    // boots and after it shuts down
                    let screen = build
                        .vm
                        .as_ref()
                        .and_then(|_| self.build_screens.get(&build.id));
                    let progress = match build.phase {
                        BuildPhase::Converting => build.phase_progress,
                        BuildPhase::Running => build.progress,
                        _ => None,
                    };
                    rows.push((
                        Row::Image(SelectedImage::Build {
                            id: build.id.clone(),
                            name: build.name.clone(),
                            tag: build.tag.clone(),
                        }),
                        ListItem {
                            tag: format::build_state(build).into(),
                            subtitle: format::build_detail(build).into(),
                            thumbnail: screen.cloned().unwrap_or_default(),
                            spinner: screen.is_none(),
                            progress: progress.map(|p| p as f32 / 100.0).unwrap_or(-1.0),
                            ..item(format!("{}:{}", build.name, build.tag))
                        },
                    ));
                }
                for image in &self.state.images {
                    let header = &image.primary_header;
                    rows.push((
                        Row::Image(SelectedImage::Local(image.id.clone())),
                        ListItem {
                            thumbnail: self.screenshot(&image.id),
                            badge: format::arch(&header.arch).into(),
                            badge_color: labels::arch(&header.arch).color,
                            tag: "local".into(),
                            subtitle: format!(
                                "{} compressed / {} expanded",
                                format::size(image.file_size),
                                format::size(header.size)
                            )
                            .into(),
                            ..item(header.name_str())
                        },
                    ));
                }
                let mut images: Vec<_> = self.state.registry_images.iter().collect();
                images.sort_by(|a, b| a.name.cmp(&b.name).then(b.timestamp.cmp(&a.timestamp)));
                for image in images {
                    let conflicts = image
                        .netboot
                        .as_ref()
                        .is_some_and(|n| !n.conflicts.is_empty());
                    rows.push((
                        Row::Image(SelectedImage::Registry {
                            name: image.name.clone(),
                            tag: image.tag.clone(),
                        }),
                        ListItem {
                            thumbnail: self.screenshot(&image.id),
                            badge: format::arch(&image.arch).into(),
                            badge_color: labels::arch(&image.arch).color,
                            subtitle: format!(
                                "{} expanded · built {}{}",
                                format::size(image.size),
                                format::timestamp(image.timestamp),
                                if conflicts {
                                    " · netboot conflict"
                                } else {
                                    ""
                                }
                            )
                            .into(),
                            subtitle_warn: conflicts,
                            ..item(format!("{}:{}", image.name, image.tag))
                        },
                    ));
                }
            }
            Page::Devices => {
                let required = self.state.selected_image_size();
                for device in &self.state.devices {
                    let too_small = required.is_some_and(|required| device.capacity < required);
                    let path = format!("/dev/{}", device.name);
                    rows.push((
                        Row::Device(device.name.clone()),
                        ListItem {
                            icon: format::media_icon(&device.media_type).into(),
                            subtitle: if too_small {
                                format!(
                                    "{} · too small for the image",
                                    format::size(device.capacity)
                                )
                            } else {
                                format::size(device.capacity)
                            }
                            .into(),
                            subtitle_warn: too_small,
                            enabled: !too_small,
                            ..item(match &device.serial_number {
                                Some(serial) => format!("{path} ({serial})"),
                                None => path,
                            })
                        },
                    ));
                }
            }
            #[cfg(feature = "uki")]
            Page::BootTargets => {
                for (i, target) in self.state.boot_targets.iter().enumerate() {
                    rows.push((
                        Row::Target(i),
                        ListItem {
                            subtitle: target.detail().into(),
                            subtitle_warn: !target.available(),
                            enabled: target.available(),
                            ..item(target.label())
                        },
                    ));
                }
            }
            _ => {}
        }
        rows.retain(|(row, _)| !self.hidden.contains(row));
        rows
    }

    /// The keys the page on show responds to, other than those that move the
    /// selection.
    fn hotkeys(&self) -> Vec<Hotkey> {
        match self.page {
            #[cfg(feature = "uki")]
            Page::BootTargets => vec![
                hotkey("Enter", "Boot", "select"),
                hotkey("F10", "Deploy Images", "deploy-images"),
                hotkey("Esc", "Reboot", "quit"),
            ],
            Page::Images => {
                let mut hotkeys = vec![
                    hotkey(
                        "Esc",
                        if cfg!(feature = "uki") {
                            "Reboot"
                        } else {
                            "Quit"
                        },
                        "quit",
                    ),
                    hotkey("F5", "Registry Login", "login"),
                    hotkey("Enter", "Select Image", "select"),
                ];
                if matches!(
                    self.selected_row(),
                    Some(Row::Image(SelectedImage::Registry { .. }))
                ) {
                    hotkeys.push(hotkey("Del", "Delete Image", "delete-image"));
                }
                // UKI mode reboots on Esc
                if !cfg!(feature = "uki") {
                    hotkeys.push(hotkey("F12", "Reboot", "reboot"));
                }
                if cfg!(feature = "debug-shell") {
                    hotkeys.push(hotkey("F9", "Debug Shell", "shell"));
                }
                hotkeys
            }
            Page::Image => {
                let mut hotkeys = vec![hotkey("Esc", "Back", "back")];
                // Nothing can be done with an image still being built
                if !matches!(self.state.selected_image, Some(SelectedImage::Build { .. })) {
                    hotkeys.push(Hotkey {
                        tone: HotkeyTone::Danger,
                        ..hotkey("D", "Deploy", "deploy")
                    });
                }
                // Test VMs run on the registry
                if matches!(
                    self.state.selected_image,
                    Some(SelectedImage::Registry { .. })
                ) && self.client().is_some()
                {
                    hotkeys.push(Hotkey {
                        tone: HotkeyTone::Safe,
                        ..hotkey("T", "Test", "test")
                    });
                }
                hotkeys
            }
            Page::Devices => {
                let mut hotkeys = vec![
                    hotkey("Esc", "Back", "back"),
                    hotkey("Enter", "Overwrite", "select"),
                ];
                if matches!(self.state.selected_image, Some(SelectedImage::Local(_))) {
                    hotkeys.push(hotkey("V", "Verify", "verify-only"));
                }
                hotkeys
            }
            Page::Confirm => vec![
                hotkey("Esc", "Back", "back"),
                hotkey(
                    &format!("'{}'", self.state.confirm_char),
                    "Confirm (x100)",
                    "confirm-press",
                ),
            ],
            Page::Apply if self.next.is_some() => vec![
                hotkey("↑↓", "Navigate", "none"),
                hotkey("Enter", "Select", "post-select"),
            ],
            // Works while the console doesn't have the keyboard, but isn't
            // shown. Not once the VM runs, whose keys these are then.
            Page::Console if self.test.as_ref().is_some_and(|t| t.console.is_none()) => {
                vec![hotkey("Esc", "Cancel", "console-stop")]
            }
            _ => Vec::new(),
        }
    }

    /// The prompt over the list on show, and the line under it.
    fn prompt(&self) -> (String, String, bool) {
        match self.page {
            #[cfg(feature = "uki")]
            Page::BootTargets => {
                let countdown = self.countdown.map(|deadline| {
                    let remaining =
                        deadline.saturating_duration_since(Instant::now()).as_secs() + 1;
                    let label = self
                        .selected(&self.rows())
                        .and_then(|i| self.state.boot_targets.get(i))
                        .map(|t| t.label())
                        .unwrap_or_default();
                    format!("Booting {label} in {remaining}s — press any key to cancel")
                });
                (
                    "Choose an operating system to boot".into(),
                    countdown.unwrap_or_default(),
                    false,
                )
            }
            Page::Images => {
                let (status, error) = if let Some((address, _)) = &self.connecting {
                    (format!("Connecting to {address}…"), false)
                } else if self.client().is_none() {
                    (
                        "Not connected to a registry — press F5 to log in".into(),
                        false,
                    )
                } else if let Some(e) = &self.registry_error {
                    (format!("{}: {e}", self.address), true)
                } else {
                    (format!("Registry: {}", self.address), false)
                };
                ("First, choose an image".into(), status, error)
            }
            Page::Image => {
                let prompt = match &self.state.selected_image {
                    Some(SelectedImage::Build { .. }) => match self.selected_build() {
                        Some(build) if build.state == BuildState::Failed => {
                            "This image failed to build"
                        }
                        Some(_) => "This image is still being built",
                        None => "The registry no longer reports this build",
                    },
                    _ => "What do you want to do with this image?",
                };
                (prompt.into(), String::new(), false)
            }
            Page::Devices => (
                "Now choose a device below to OVERWRITE".into(),
                String::new(),
                false,
            ),
            _ => Default::default(),
        }
    }

    /// The heading and details of the selected image.
    fn image_info(&self) -> (String, Vec<InfoRow>) {
        match &self.state.selected_image {
            Some(SelectedImage::Local(id)) => {
                let Some(image) = self.state.local_image(id) else {
                    return ("Image not found".into(), Vec::new());
                };
                let header = &image.primary_header;
                (
                    header.name_str(),
                    vec![
                        info("Source", "local file"),
                        info("Path", image.path.display().to_string()),
                        info("Size on disk", format::size(image.file_size)),
                        info("Expanded size", format::size(header.size)),
                        info("Encryption", format!("{:?}", header.encryption_type)),
                        info("ID", image.id.chars().take(12).collect::<String>()),
                    ],
                )
            }
            Some(SelectedImage::Registry { name, tag }) => {
                let mut rows = vec![info("Source", format!("registry · {}", self.address))];
                if let Some(entry) = self.state.registry_image(name, tag) {
                    rows.extend([
                        info("Size on disk", format::size(entry.file_size)),
                        info("Expanded size", format::size(entry.size)),
                        info("Built", format::timestamp(entry.timestamp)),
                        info("ID", entry.id.chars().take(12).collect::<String>()),
                    ]);
                    if let Some(netboot) = &entry.netboot {
                        let mut machines = netboot.macs.join(", ");
                        if netboot.superseded {
                            machines += " (they boot a newer build)";
                        }
                        rows.push(info("Netboots", machines));
                        rows.extend(netboot.conflicts.iter().map(|conflict| InfoRow {
                            warn: true,
                            ..info("⚠ Conflict", conflict.to_string())
                        }));
                    }
                }
                (format!("{name}:{tag}"), rows)
            }
            Some(SelectedImage::Build { id, name, tag }) => {
                let mut rows = vec![info("Source", format!("build · {}", self.address))];
                if let Some(build) = self.selected_build() {
                    rows.push(info("State", format::build_state(build)));
                    let detail = format::build_detail(build);
                    if !detail.is_empty() {
                        rows.push(info("Status", detail));
                    }
                    if let Some(progress) = build.progress {
                        rows.push(info("Progress", format!("{progress}%")));
                    }
                    rows.push(info("Started", format::timestamp(build.created)));
                }
                rows.push(info("Build ID", id.chars().take(12).collect::<String>()));
                (format!("{name}:{tag}"), rows)
            }
            None => ("No image selected".into(), Vec::new()),
        }
    }

    /// The labels of the selected image: its architecture, if that's known,
    /// and the OS of each of its elements.
    fn image_labels(&self) -> (Label, Vec<Label>) {
        match &self.state.selected_image {
            Some(SelectedImage::Local(id)) => self.state.local_image(id).map(|image| {
                let header = &image.primary_header;
                (
                    labels::arch(&header.arch),
                    header
                        .elements
                        .iter()
                        .map(|e| labels::os(&e.os()))
                        .collect(),
                )
            }),
            Some(SelectedImage::Registry { name, tag }) => {
                self.state.registry_image(name, tag).map(|entry| {
                    (
                        labels::arch(&entry.arch),
                        entry.os.iter().map(|os| labels::os(os)).collect(),
                    )
                })
            }
            _ => None,
        }
        .unwrap_or_default()
    }

    fn device_info(&self) -> (String, String, Vec<InfoRow>) {
        let Some(device) = &self.state.selected_device else {
            return ("No device selected".into(), String::new(), Vec::new());
        };
        let block = |size: Option<u64>| size.map(format::size).unwrap_or_else(|| "—".into());
        (
            format!("/dev/{}", device.name),
            format::media_icon(&device.media_type).into(),
            vec![
                info("Capacity", format::size(device.capacity)),
                info("Type", format::media_type(&device.media_type)),
                info("Filesystem", format!("{:?}", device.fs_type)),
                info("Serial", device.serial_number.as_deref().unwrap_or("—")),
                info("Logical block", block(device.logical_block_size)),
                info("Physical block", block(device.physical_block_size)),
            ],
        )
    }

    /// Show the progress of the write or verification, and the grid of its
    /// blocks. [`Self::sync`] shows the rest of the page.
    fn sync_apply(&mut self) {
        self.last_progress = Some(Instant::now());
        let Some(progress) = self.state.write_progress.clone() else {
            return;
        };
        let app = &self.app;
        let apply = app.global::<Apply>();
        let finished = {
            let Ok(p) = progress.lock() else { return };

            let window = app.window().size();
            apply.set_grid(Image::from_rgba8(block_grid::render(
                &p,
                window.width,
                window.height,
                app.window().scale_factor(),
            )));
            apply.set_title(
                if p.verifying {
                    "Verifying Image"
                } else {
                    "Writing Image"
                }
                .into(),
            );
            apply.set_progress(p.percentage());
            let mut speeds = vec![info("Read Speed", format::speed(p.read_speed))];
            if !p.verifying {
                speeds.push(info("Write Speed", format::speed(p.write_speed)));
            }
            update(&self.models.apply_speeds, speeds);
            let total = p.block_states.len();
            let verified = p.count(BlockState::Verified);
            let failed = p.count(BlockState::Failed);
            let blocks = if !p.verifying {
                format!(
                    "Blocks: {}/{total} written, {} up to date",
                    p.count(BlockState::Written),
                    p.count(BlockState::UpToDate)
                )
            } else if failed > 0 {
                format!("Verified: {verified}  Failed: {failed}  /  {total}")
            } else {
                format!("Verified: {verified}/{total}")
            };
            apply.set_blocks(blocks.into());
            apply.set_blocks_warn(failed > 0);
            apply.set_elapsed(format!("Elapsed: {}", format::duration(p.elapsed_seconds())).into());
            apply.set_error(p.error.clone().unwrap_or_default().into());
            apply.set_warning(p.warning.clone().unwrap_or_default().into());
            apply.set_expanding(p.expanding_fs);
            apply.set_finished_title(
                if p.error.is_some() {
                    "Failed"
                } else if p.verifying {
                    "Verify Complete"
                } else {
                    "Write Complete"
                }
                .into(),
            );
            p.finished
        };

        if finished && self.next.is_none() {
            if self.boot.uki.is_none() && self.state.written_device().is_some() {
                self.boot.uki = crate::boot::find_goldboot_efi();
            }
            self.next = Some(self.default_choice());
        }
        apply.set_status(self.boot.status.clone().into());
        apply.set_busy(self.boot.busy);
        update(
            &self.models.apply_choices,
            self.next_choices().into_iter().map(Next::hotkey).collect(),
        );
    }

    /// Bring everything the UI shows up to date.
    fn sync(&mut self) {
        if self.page == Page::Images && self.login.deferred && !self.login.open {
            self.open_login();
        }
        if matches!(self.page, Page::Images | Page::Image | Page::Confirm) {
            self.load_screenshots();
        }

        let app = &self.app;
        let list = app.global::<List>();
        let selection = app.global::<Selection>();
        let form = app.global::<LoginForm>();
        app.set_page(self.page);
        let rows = self.rows();
        let current = self.selected(&rows);
        update(
            &self.models.items,
            rows.into_iter().map(|(_, item)| item).collect(),
        );
        list.set_current(current.map(|i| i as i32).unwrap_or(-1));
        update(&self.models.hotkeys, self.hotkeys());

        let (prompt, status, status_error) = self.prompt();
        list.set_prompt(prompt.into());
        list.set_status(status.into());
        list.set_status_error(status_error);
        list.set_empty_text(
            match self.page {
                Page::Images if self.connecting.is_some() => "Loading…",
                Page::Images => "No images found",
                Page::Devices => "No devices found",
                _ => "",
            }
            .into(),
        );

        if matches!(self.page, Page::Image | Page::Confirm) {
            let (heading, rows) = self.image_info();
            selection.set_image_heading(heading.into());
            update(&self.models.image_info, rows);
            let (arch, elements) = self.image_labels();
            selection.set_image_arch(arch);
            update(&self.models.image_elements, elements);
            let screenshot = match &self.state.selected_image {
                // The build's VM screen, as of the last refresh
                Some(SelectedImage::Build { id, .. }) => self.build_screens.get(id).cloned(),
                Some(SelectedImage::Local(id)) => Some(self.screenshot(id)),
                Some(SelectedImage::Registry { name, tag }) => self
                    .state
                    .registry_image(name, tag)
                    .map(|e| self.screenshot(&e.id)),
                None => None,
            };
            selection.set_image_screenshot(screenshot.unwrap_or_default());
        }
        if self.page == Page::Confirm {
            let (heading, icon, rows) = self.device_info();
            selection.set_device_heading(heading.into());
            selection.set_device_icon(icon.into());
            update(&self.models.device_info, rows);
            selection.set_confirm_progress(self.state.confirm_progress);
            selection.set_confirm_key(self.state.confirm_char.to_string().into());
        }
        if self.page == Page::Apply {
            // The progress itself is redrawn by the timer
            let apply = app.global::<Apply>();
            apply.set_finished(self.next.is_some());
            let choices = self.next_choices();
            apply.set_choice(
                self.next
                    .and_then(|next| choices.iter().position(|&c| c == next))
                    .map(|i| i as i32)
                    .unwrap_or(-1),
            );
        }
        app.set_error(self.error.clone().unwrap_or_default().into());
        let (title, text) = self
            .question
            .as_ref()
            .map(Question::text)
            .unwrap_or_default();
        app.set_question_title(title.into());
        app.set_question_text(text.into());
        form.set_open(self.login.open);
        form.set_busy(self.login.busy);
        form.set_error(self.login.error.clone().into());
        self.sync_login();

        #[cfg(feature = "debug-shell")]
        app.global::<super::DebugShell>()
            .set_open(self.terminal.is_some());

        #[cfg(feature = "uki")]
        {
            update(
                &self.models.addresses,
                self.state.ip_addresses.iter().map(|a| a.into()).collect(),
            );
            app.set_show_addresses(self.page == Page::Images);
        }
    }

    /// Check the address typed into the login dialog.
    fn sync_login(&self) {
        let form = self.app.global::<LoginForm>();
        let has_credentials = !form.get_username().is_empty() || !form.get_password().is_empty();
        let checked = check_address(form.get_address().trim());
        let (hint, (r, g, b)) = match checked {
            Ok(true) => ("✓ Valid", (0x4c, 0xaf, 0x50)),
            Ok(false) if has_credentials => (
                "⚠ HTTP: the credentials will travel unencrypted",
                (0xff, 0x4d, 0x4d),
            ),
            Ok(false) => ("⚠ HTTP: the connection is unencrypted", (0xff, 0xa5, 0x00)),
            Err(problem) => (problem, (0xff, 0x4d, 0x4d)),
        };
        form.set_hint(hint.into());
        form.set_hint_color(slint::Color::from_rgb_u8(r, g, b));
        form.set_can_connect(checked.is_ok());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_checked() {
        assert_eq!(check_address("https://registry.example.com"), Ok(true));
        assert_eq!(check_address("http://127.0.0.1:3000"), Ok(false));
        // There's nothing to say about an empty one, but it can't be used
        assert_eq!(check_address(""), Err(""));
        for (address, problem) in [
            ("ftp://x", "Must start with"),
            ("registry", "Invalid URL"),
            ("https://", "Missing host"),
        ] {
            let error = check_address(address).unwrap_err();
            assert!(error.contains(problem), "{address}: {error}");
        }
    }

    #[test]
    fn models_only_change_the_rows_that_differ() {
        let model = VecModel::from(vec![1, 2, 3]);
        update(&model, vec![1, 5, 3]);
        assert_eq!(model.iter().collect::<Vec<_>>(), [1, 5, 3]);
        update(&model, vec![4]);
        assert_eq!(model.iter().collect::<Vec<_>>(), [4]);
    }

    /// Draws nowhere, so the UI can be driven without a display.
    struct TestPlatform;

    impl slint::platform::Platform for TestPlatform {
        fn create_window_adapter(
            &self,
        ) -> Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
            Ok(slint::platform::software_renderer::MinimalSoftwareWindow::new(Default::default()))
        }
    }

    /// Start the UI connected to a registry, without its event loop.
    fn connected_ui() -> App {
        slint::platform::set_platform(Box::new(TestPlatform)).unwrap();
        let app = App::new().unwrap();
        app.window().set_size(slint::PhysicalSize::new(1280, 800));
        app.show().unwrap();
        let options = Options {
            fullscreen: false,
            registry: "http://127.0.0.1:1".into(),
            auth: None,
        };
        let mut controller = Controller::new(&app, &options);
        controller.page = Page::Images;
        CONTROLLER.with(|cell| *cell.borrow_mut() = Some(controller));
        connect_callbacks(&app);
        with(|c| {
            c.connect("http://127.0.0.1:1".into(), None, false);
            answer(c, Ok(()));
        });
        app
    }

    /// Have the registry being connected to answer, or fail to.
    fn answer(c: &mut Controller, result: Result<(), String>) {
        let address = c.connecting.as_ref().unwrap().0.clone();
        c.event(Event::Connected {
            result: result.map(|()| Arc::new(Client::new(&address, None).unwrap())),
            asked: c.login.busy,
            attempt: c.connect_attempt,
        });
    }

    fn snapshot_of(name: &str) -> Snapshot {
        Snapshot {
            images: vec![RegistryImageEntry {
                name: name.into(),
                tag: "latest".into(),
                size: 0,
                file_size: 0,
                arch: goldboot_image::ImageArch::Amd64,
                timestamp: 0,
                id: name.into(),
                os: Vec::new(),
                has_screenshot: false,
                netboot: None,
            }],
            builds: Vec::new(),
            build_screens: HashMap::new(),
        }
    }

    /// The UI goes on showing the registry it's connected to, which is the
    /// one images are deleted from, until another one answers.
    #[test]
    fn failed_logins_keep_the_registry() {
        let app = connected_ui();
        let list = app.global::<List>();
        assert_eq!(list.get_status(), "Registry: http://127.0.0.1:1");

        let other = || ("http://127.0.0.1:2".to_string(), None, true);
        with(move |c| {
            c.action("login");
            let (address, auth, asked) = other();
            c.connect(address, auth, asked);
            answer(c, Err("connection refused".into()));
        });
        assert_eq!(app.global::<LoginForm>().get_error(), "connection refused");
        assert_eq!(list.get_status(), "Registry: http://127.0.0.1:1");

        // Nor does one that answers after the login was cancelled count
        with(move |c| {
            let (address, auth, asked) = other();
            c.connect(address, auth, asked);
            let attempt = c.connect_attempt;
            c.action("login-cancel");
            c.event(Event::Connected {
                result: Ok(Arc::new(Client::new("http://127.0.0.1:2", None).unwrap())),
                asked: true,
                attempt,
            });
        });
        assert_eq!(list.get_status(), "Registry: http://127.0.0.1:1");

        // Once one answers, what the previous one still reports is ignored
        with(move |c| {
            let previous = c.client().unwrap();
            let (address, auth, asked) = other();
            c.connect(address, auth, asked);
            answer(c, Ok(()));
            c.event(Event::Refreshed {
                client: previous,
                result: Ok(snapshot_of("previous")),
            });
            assert!(c.state.registry_images.is_empty());
            c.event(Event::Refreshed {
                client: c.client().unwrap(),
                result: Ok(snapshot_of("current")),
            });
            assert_eq!(c.state.registry_images.len(), 1);
        });
        assert_eq!(list.get_status(), "Registry: http://127.0.0.1:2");
    }

    /// Show the image of a registry that has just the one.
    fn select_image(os: &[&str]) {
        let os = os.iter().map(|os| os.to_string()).collect();
        with(move |c| {
            let mut snapshot = snapshot_of("one");
            snapshot.images[0].os = os;
            c.event(Event::Refreshed {
                client: c.client().unwrap(),
                result: Ok(snapshot),
            });
            c.action("select");
        });
    }

    fn vm(state: &str, rest: serde_json::Value) -> TestVmStatus {
        let mut vm = serde_json::json!({
            "id": "vm", "name": "one", "tag": "latest", "state": state,
            "error": null, "created": 0, "finished": null
        });
        vm.as_object_mut()
            .unwrap()
            .extend(rest.as_object().unwrap().clone());
        serde_json::from_value(vm).unwrap()
    }

    /// Have the registry start the VM of the test on show.
    fn start_vm(c: &mut Controller, vm: TestVmStatus) {
        c.event(Event::VmStarted {
            attempt: c.test_attempt,
            result: Ok(vm),
        });
    }

    fn report(c: &mut Controller, vm: TestVmStatus) {
        c.event(Event::VmStatus {
            id: vm.id.clone(),
            result: Ok(vm),
        });
    }

    /// Going back to a list finds the row that was chosen there.
    #[test]
    fn the_image_list_keeps_its_selection() {
        let app = connected_ui();
        let list = app.global::<List>();
        with(|c| {
            let mut snapshot = snapshot_of("one");
            snapshot.images.extend(snapshot_of("two").images);
            c.event(Event::Refreshed {
                client: c.client().unwrap(),
                result: Ok(snapshot),
            });
        });
        assert_eq!(list.get_current(), 0);
        with(|c| {
            c.key(KEY_DOWN, false);
            c.action("select");
        });
        assert_eq!(app.get_page(), Page::Image);
        assert_eq!(app.global::<Selection>().get_image_heading(), "two:latest");

        with(|c| c.action("back"));
        assert_eq!(app.get_page(), Page::Images);
        assert_eq!(list.get_current(), 1);
    }

    /// What can be done with an image is in its hotkeys, and what it's made
    /// of in its labels.
    #[test]
    fn an_image_has_hotkeys_and_labels() {
        let app = connected_ui();
        select_image(&["AlpineLinux", "Windows11"]);
        assert_eq!(app.get_page(), Page::Image);

        let hotkeys: Vec<_> = app
            .global::<Ui>()
            .get_hotkeys()
            .iter()
            .map(|h| (h.key.to_string(), h.label.to_string(), h.tone))
            .collect();
        assert_eq!(
            hotkeys,
            [
                ("Esc".into(), "Back".into(), HotkeyTone::Normal),
                ("D".into(), "Deploy".into(), HotkeyTone::Danger),
                ("T".into(), "Test".into(), HotkeyTone::Safe),
            ]
        );

        let selection = app.global::<Selection>();
        assert_eq!(selection.get_image_arch().text, "x86_64");
        let elements: Vec<_> = selection.get_image_elements().iter().collect();
        assert_eq!(elements.len(), 2);
        assert_eq!(elements[0].text, "AlpineLinux");
        assert_eq!(elements[0], labels::os("AlpineLinux"));
        assert_ne!(elements[0].color, elements[1].color);
        // Which the list of details doesn't repeat
        for row in selection.get_image_info().iter() {
            assert!(row.label != "Architecture" && row.label != "Elements");
        }

        // Nothing is listed that Enter could choose
        with(|c| assert!(!c.key(KEY_RETURN, false)));
        assert_eq!(app.get_page(), Page::Image);
        with(|c| {
            c.is_root = false;
            assert!(c.key("d", false));
        });
        assert!(cfg!(feature = "uki") || app.get_question_title() != "");
    }

    /// Without waiting for the registry, which may not answer.
    #[test]
    fn a_test_vm_lasts_as_long_as_its_console() {
        let app = connected_ui();
        let console = app.global::<Console>();
        select_image(&[]);

        with(|c| assert!(c.key("t", false)));
        assert_eq!(app.get_page(), Page::Console);
        assert_eq!(console.get_title(), "one:latest");
        assert_eq!(console.get_waiting(), "Starting the VM");

        with(|c| start_vm(c, vm("preparing", serde_json::json!({"progress": 42}))));
        assert_eq!(console.get_waiting(), "Expanding the image: 42%");
        assert_eq!(console.get_progress(), 0.42);
        assert_eq!(console.get_cpu(), "");

        with(|c| {
            report(c, vm("running", serde_json::json!({"cpu_usage": 136.6})));
            assert!(c.test.as_ref().unwrap().console.is_some());
        });
        assert_eq!(app.get_page(), Page::Console);
        assert_eq!(console.get_waiting(), "");
        assert_eq!(console.get_cpu(), "CPU 137%");

        // Tapping Right Ctrl leaves, and the VM goes with the console
        console.invoke_key("\u{16}".into(), true);
        console.invoke_key("\u{16}".into(), false);
        assert_eq!(app.get_page(), Page::Image);
        with(|c| assert!(c.test.is_none()));
    }

    #[test]
    fn a_test_left_early_stops_the_vm_that_starts_late() {
        let app = connected_ui();
        let console = app.global::<Console>();
        select_image(&[]);

        with(|c| c.action("test"));
        assert_eq!(app.get_page(), Page::Console);
        // There's no VM for the keys to go to yet
        console.invoke_key(KEY_ESCAPE.into(), true);
        assert_eq!(app.get_page(), Page::Image);
        with(|c| {
            start_vm(c, vm("preparing", serde_json::json!({})));
            assert!(c.test.is_none());
        });
        assert_eq!(app.get_page(), Page::Image);

        // Nor does it count for the next test
        with(|c| {
            let earlier = c.test_attempt;
            c.action("test");
            c.event(Event::VmStarted {
                attempt: earlier,
                result: Ok(vm("preparing", serde_json::json!({"id": "earlier"}))),
            });
            assert_eq!(c.test.as_ref().unwrap().id, None);
        });
        assert_eq!(console.get_waiting(), "Starting the VM");
    }

    /// The console closes by itself when the VM is over.
    #[test]
    fn a_test_ends_with_its_vm() {
        let app = connected_ui();
        select_image(&[]);

        // The guest powered off
        with(|c| {
            c.action("test");
            start_vm(c, vm("running", serde_json::json!({})));
            report(c, vm("stopped", serde_json::json!({"finished": 1})));
        });
        assert_eq!(app.get_page(), Page::Image);
        assert_eq!(app.get_error(), "");

        with(|c| {
            c.action("test");
            start_vm(c, vm("preparing", serde_json::json!({})));
            report(
                c,
                vm(
                    "failed",
                    serde_json::json!({"error": "QEMU exited", "finished": 1}),
                ),
            );
        });
        assert_eq!(app.get_page(), Page::Image);
        assert_eq!(app.get_error(), "QEMU exited");
        with(|c| c.action("error-close"));

        // The registry can't be asked about a VM whose display went away
        with(|c| {
            c.action("test");
            start_vm(c, vm("running", serde_json::json!({})));
            c.event(Event::Console {
                id: "vm".into(),
                update: console::Update::Closed(Some("connection reset".into())),
            });
            c.event(Event::VmStatus {
                id: "vm".into(),
                result: Err("connection refused".into()),
            });
        });
        assert_eq!(app.get_page(), Page::Image);
        assert_eq!(
            app.get_error(),
            "Lost the test VM's console: connection refused"
        );
        with(|c| c.action("error-close"));

        // Nor is the VM what ended a display whose connection failed
        with(|c| {
            c.action("test");
            start_vm(c, vm("running", serde_json::json!({})));
            c.event(Event::Console {
                id: "vm".into(),
                update: console::Update::Closed(Some("connection reset".into())),
            });
            report(c, vm("running", serde_json::json!({})));
        });
        assert_eq!(app.get_page(), Page::Image);
        assert_eq!(
            app.get_error(),
            "Lost the test VM's console: connection reset"
        );
        with(|c| c.action("error-close"));

        // The guest powered off, which closes the display before the
        // registry says the VM stopped
        with(|c| {
            c.action("test");
            start_vm(c, vm("running", serde_json::json!({})));
            c.event(Event::Console {
                id: "vm".into(),
                update: console::Update::Closed(None),
            });
            report(c, vm("running", serde_json::json!({})));
        });
        assert_eq!(app.get_page(), Page::Image);
        assert_eq!(app.get_error(), "");
    }

    /// The dialog's text fields have the keyboard while it's open.
    #[test]
    fn escape_closes_the_login_dialog() {
        let app = connected_ui();
        let form = app.global::<LoginForm>();
        with(|c| c.action("login"));
        assert!(form.get_open());
        // Creates the dialog, which focuses its first field
        app.window().take_snapshot().unwrap();

        let press = |text: &str| {
            let text = SharedString::from(text);
            app.window()
                .dispatch_event(slint::platform::WindowEvent::KeyPressed { text });
        };
        press("x");
        assert!(form.get_address().contains('x'));
        assert!(form.get_open());
        press(KEY_ESCAPE);
        assert!(!form.get_open());
    }
}
