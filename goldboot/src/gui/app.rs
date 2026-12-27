//! Drives the UI (`ui/app.slint`): keeps what it shows up to date with the
//! deploy state and the registry, and acts on what the user does.
//!
//! Everything here runs on the UI thread. Work that blocks (the registry, the
//! test VM consoles, the debug shell) runs on threads of its own and hands
//! its results back with [`post`].

use super::{
    App, Hotkey, InfoRow, ListItem, Options, Page, block_grid, console, display, format,
    state::{AppState, BlockState, SelectedImage, scan_block_devices},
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

/// How often the registry's library, builds, and VMs are refreshed
const REFRESH_INTERVAL: Duration = Duration::from_secs(2);

/// How often the progress of a write is redrawn
const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);

/// How long the bootloader menu waits before booting the selection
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
    Done(Result<(), String>),
    /// The registry was asked to remove what a row stands for
    Removed {
        row: Row,
        result: Result<(), String>,
    },
    VmStarted(TestVmStatus),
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
    vms: Vec<TestVmStatus>,
    build_screens: HashMap<String, SharedPixelBuffer<Rgba8Pixel>>,
    vm_screens: HashMap<String, SharedPixelBuffer<Rgba8Pixel>>,
}

/// What a row of a list stands for. Selections are kept as rows rather than
/// indices so they stay put when the registry's lists change.
#[derive(Debug, Clone, PartialEq)]
enum Row {
    /// A `.gb` file on this machine, by id
    Local(String),
    Registry {
        name: String,
        tag: String,
    },
    /// A build in progress, by id
    Build(String),
    Deploy,
    Test,
    /// A test VM, by id
    Vm(String),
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
    }
}

fn info(label: &str, value: impl Into<SharedString>) -> InfoRow {
    InfoRow {
        label: label.into(),
        value: value.into(),
        warn: false,
    }
}

/// Names for `Icons.get` in theme.slint, as the UI takes them, leaving out
/// empty ones.
fn icons<S: Into<SharedString>>(names: impl IntoIterator<Item = S>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(
        names
            .into_iter()
            .map(Into::into)
            .filter(|name: &SharedString| !name.is_empty())
            .collect::<Vec<_>>(),
    ))
}

fn item(title: impl Into<SharedString>) -> ListItem {
    ListItem {
        title: title.into(),
        enabled: true,
        progress: -1.0,
        ..Default::default()
    }
}

enum AddressValidity {
    Empty,
    Valid { secure: bool },
    BadScheme,
    MissingHost,
    ParseError,
}

fn validate_address(address: &str) -> AddressValidity {
    if address.is_empty() {
        return AddressValidity::Empty;
    }
    let Ok(url) = url::Url::parse(address) else {
        return AddressValidity::ParseError;
    };
    match url.scheme() {
        "https" | "http" => {
            if url.host_str().map(|h| h.is_empty()).unwrap_or(true) {
                AddressValidity::MissingHost
            } else {
                AddressValidity::Valid {
                    secure: url.scheme() == "https",
                }
            }
        }
        _ => AddressValidity::BadScheme,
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
fn reboot() -> Result<(), String> {
    #[cfg(feature = "uki")]
    {
        unsafe {
            libc::sync();
            libc::reboot(libc::RB_AUTOBOOT);
        }
        Err(format!(
            "Failed to reboot: {}",
            std::io::Error::last_os_error()
        ))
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
    app: slint::Weak<App>,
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
    vms: Vec<TestVmStatus>,
    build_screens: HashMap<String, Image>,
    vm_screens: HashMap<String, Image>,
    /// The screens images were built with, by image id: `None` while one is
    /// loading, and for images without one
    screenshots: HashMap<String, Option<Image>>,
    /// Why the last refresh failed
    registry_error: Option<String>,
    /// Rows of test VMs being stopped and images being deleted, hidden until
    /// the registry no longer reports them
    hidden: Vec<Row>,
    refreshing: bool,
    last_refresh: Option<Instant>,

    /// The selected row of each list
    image_row: Option<Row>,
    action_row: Option<Row>,
    device_row: Option<Row>,
    #[cfg(feature = "uki")]
    target_row: Option<Row>,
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

    console: Option<console::Session>,
    console_title: String,
    console_status: String,
    /// Open the console of this VM once it's running
    pending_console: Option<String>,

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
    app.set_version(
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
    CONTROLLER.with(|cell| cell.borrow_mut().take());
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            error!(error = %e, "The UI failed");
            std::process::ExitCode::FAILURE
        }
    }
}

fn connect_callbacks(app: &App) {
    app.on_key(|text, control| ask(false, |c| c.key(&text, control)));
    app.on_action(|name| with(move |c| c.action(&name)));
    app.on_list_select(|index| with(move |c| c.select_index(index)));
    app.on_list_activate(|index| {
        with(move |c| {
            c.select_index(index);
            c.activate();
        })
    });

    app.on_login_edited(|| with(|c| c.sync_login()));
    app.on_login_connect(|| with(|c| c.login_connect()));

    app.on_console_key(|text, down| {
        with(move |c| {
            let leave = c
                .console
                .as_mut()
                .map(|console| console.key(&text, down))
                .unwrap_or(false);
            if leave {
                c.close_console();
            }
        })
    });
    app.on_console_pointer(|x, y, width, height, kind, button| {
        with(move |c| {
            if let Some(console) = c.console.as_mut() {
                console.pointer(x, y, width, height, kind, button);
            }
        })
    });
    app.on_console_scroll(|x, y, width, height, delta| {
        with(move |c| {
            if let Some(console) = c.console.as_mut() {
                console.scroll(x, y, width, height, delta);
            }
        })
    });
    app.on_console_blur(|| {
        with(|c| {
            if let Some(console) = c.console.as_mut() {
                console.release_keys();
            }
        })
    });

    #[cfg(feature = "debug-shell")]
    {
        app.on_terminal_key(|text, control, alt, shift| {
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
        app.on_terminal_scroll(|delta| {
            with(move |c| {
                if let Some(terminal) = &c.terminal {
                    terminal.scroll((delta / 20.0).round() as i32);
                    c.redraw_terminal();
                }
            })
        });
        app.on_terminal_resized(|width, height| {
            with(move |c| {
                let Some(app) = c.app.upgrade() else { return };
                let scale = app.window().scale_factor();
                if let Some(terminal) = c.terminal.as_mut() {
                    terminal.resize((width * scale) as u32, (height * scale) as u32);
                    c.redraw_terminal();
                }
            })
        });
    }
}

impl Controller {
    fn new(app: &App, options: &Options) -> Self {
        let models = Models::default();
        app.set_items(ModelRc::from(models.items.clone()));
        app.set_hotkeys(ModelRc::from(models.hotkeys.clone()));
        app.set_image_info(ModelRc::from(models.image_info.clone()));
        app.set_device_info(ModelRc::from(models.device_info.clone()));
        app.set_apply_speeds(ModelRc::from(models.apply_speeds.clone()));
        app.set_apply_choices(ModelRc::from(models.apply_choices.clone()));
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

        Self {
            app: app.as_weak(),
            models,
            #[cfg(feature = "uki")]
            countdown: (page == Page::BootTargets).then(|| Instant::now() + BOOT_COUNTDOWN),
            page,
            state,
            is_root: crate::sudo::is_root(),
            address: options.registry.clone(),
            auth: options.auth.clone(),
            connecting: None,
            connect_attempt: 0,
            builds: Vec::new(),
            vms: Vec::new(),
            build_screens: HashMap::new(),
            vm_screens: HashMap::new(),
            screenshots: HashMap::new(),
            registry_error: None,
            hidden: Vec::new(),
            refreshing: false,
            last_refresh: None,
            image_row: None,
            action_row: None,
            device_row: None,
            #[cfg(feature = "uki")]
            target_row: None,
            #[cfg(feature = "uki")]
            last_addresses: None,
            error: None,
            login: Login::default(),
            question: None,
            next: None,
            boot: BootSetup::default(),
            last_progress: None,
            console: None,
            console_title: String::new(),
            console_status: String::new(),
            pending_console: None,
            #[cfg(feature = "debug-shell")]
            terminal: None,
            #[cfg(feature = "debug-shell")]
            terminal_redraw: false,
        }
    }

    fn client(&self) -> Option<Arc<Client>> {
        self.state.registry_client.clone()
    }

    fn vm(&self, id: &str) -> Option<&TestVmStatus> {
        self.vms.iter().find(|vm| vm.id == id)
    }

    fn focus_main(&self) {
        if let Some(app) = self.app.upgrade() {
            app.invoke_focus_main();
        }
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
        if self.page == Page::Images
            && self
                .last_addresses
                .is_none_or(|last| last.elapsed() >= REFRESH_INTERVAL)
        {
            self.last_addresses = Some(Instant::now());
            let addresses = super::state::collect_ip_addresses();
            if addresses != self.state.ip_addresses {
                self.state.ip_addresses = addresses;
                changed = true;
            }
        }

        if self.page == Page::Apply
            && self
                .last_progress
                .is_none_or(|last| last.elapsed() >= PROGRESS_INTERVAL)
        {
            self.sync_apply();
            changed = true;
        }

        if matches!(self.page, Page::Images | Page::Image)
            && !self.refreshing
            && self
                .last_refresh
                .is_none_or(|last| last.elapsed() >= REFRESH_INTERVAL)
        {
            self.refresh();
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
                        self.vms.clear();
                        // Those of the previous registry
                        self.hidden.clear();
                        self.refreshing = false;
                        self.registry_error = None;
                        self.login = Login::default();
                        if let Some(app) = self.app.upgrade() {
                            app.set_login_password("".into());
                        }
                        self.focus_main();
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
                            Row::Registry { name, tag } => snapshot
                                .images
                                .iter()
                                .any(|image| &image.name == name && &image.tag == tag),
                            Row::Vm(id) => snapshot
                                .vms
                                .iter()
                                .any(|vm| &vm.id == id && vm.state.is_active()),
                            _ => false,
                        });
                        self.state.registry_images = snapshot.images;
                        self.builds = snapshot.builds;
                        self.vms = snapshot.vms;
                        let mut build_screens: HashMap<_, _> = snapshot
                            .build_screens
                            .into_iter()
                            .map(|(id, pixels)| (id, Image::from_rgba8(pixels)))
                            .collect();
                        // Keep showing the last screen of the build on show
                        // after its VM shuts down
                        if let Some(SelectedImage::Build { id, .. }) = &self.state.selected_image
                            && !build_screens.contains_key(id)
                            && let Some(screen) = self.build_screens.remove(id)
                        {
                            build_screens.insert(id.clone(), screen);
                        }
                        self.build_screens = build_screens;
                        self.vm_screens = snapshot
                            .vm_screens
                            .into_iter()
                            .map(|(id, pixels)| (id, Image::from_rgba8(pixels)))
                            .collect();
                        self.follow_build();
                        self.open_pending_console();
                    }
                    Err(e) => self.registry_error = Some(e),
                }
            }
            Event::Done(result) => {
                if let Err(e) = result {
                    self.show_error(e);
                }
                self.refresh();
            }
            Event::Removed { row, result } => {
                if let Err(e) = result {
                    self.hidden.retain(|r| r != &row);
                    self.show_error(e);
                }
                self.refresh();
            }
            Event::VmStarted(vm) => {
                info!(vm = %vm.id, image = %vm.name, tag = %vm.tag, "Started a test VM");
                self.action_row = Some(Row::Vm(vm.id.clone()));
                self.pending_console = Some(vm.id.clone());
                self.vms.push(vm);
                self.refresh();
            }
            Event::Screenshot { id, pixels } => {
                self.screenshots.insert(id, pixels.map(Image::from_rgba8));
            }
            Event::Console { id, update } => {
                let Some(console) = self.console.as_mut().filter(|c| c.id == id) else {
                    return;
                };
                let Some(app) = self.app.upgrade() else {
                    return;
                };
                match update {
                    console::Update::Frame(pixels) => {
                        console.screen = (pixels.width(), pixels.height());
                        app.set_console_screen(Image::from_rgba8(pixels));
                        // Frames come often, and change nothing else
                        return;
                    }
                    console::Update::Status(status) => self.console_status = status,
                }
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
                // Registries from before test VMs have none
                let vms = client.list_vms().unwrap_or_default();

                let mut build_screens = HashMap::new();
                for build in builds.iter().filter(|b| {
                    b.state.is_active()
                        && (show_builds
                            || matches!(&shown, Some(SelectedImage::Build { id, .. }) if *id == b.id))
                }) {
                    if let Some(pixels) = client
                        .screenshot(&build.id, None)
                        .ok()
                        .and_then(|s| display::decode_screenshot(&s.png))
                    {
                        build_screens.insert(build.id.clone(), pixels);
                    }
                }
                let mut vm_screens = HashMap::new();
                if let Some(SelectedImage::Registry { name, tag }) = shown {
                    for vm in vms.iter().filter(|vm| {
                        vm.state == TestVmState::Running && vm.name == name && vm.tag == tag
                    }) {
                        if let Some(pixels) = client
                            .vm_screenshot(&vm.id)
                            .ok()
                            .and_then(|png| display::decode_screenshot(&png))
                        {
                            vm_screens.insert(vm.id.clone(), pixels);
                        }
                    }
                }
                Ok(Snapshot {
                    images,
                    builds,
                    vms,
                    build_screens,
                    vm_screens,
                })
            })()
            .map_err(|e| format!("{e:#}"));
            post(Event::Refreshed { client, result });
        });
    }

    /// Do something with the registry in the background.
    fn in_background(&self, work: impl FnOnce(&Client) -> anyhow::Result<()> + Send + 'static) {
        let Some(client) = self.client() else { return };
        std::thread::spawn(move || {
            post(Event::Done(work(&client).map_err(|e| format!("{e:#}"))));
        });
    }

    fn start_vm(&mut self) {
        let (Some(client), Some(SelectedImage::Registry { name, tag })) =
            (self.client(), self.state.selected_image.clone())
        else {
            return;
        };
        std::thread::spawn(move || match client.start_vm(&name, &tag) {
            Ok(vm) => post(Event::VmStarted(vm)),
            Err(e) => post(Event::Done(Err(format!("{e:#}")))),
        });
    }

    /// Have the registry remove what a row stands for, in the background,
    /// hiding the row meanwhile.
    fn remove(
        &mut self,
        row: Row,
        work: impl FnOnce(&Client) -> anyhow::Result<()> + Send + 'static,
    ) {
        let Some(client) = self.client() else { return };
        self.hidden.push(row.clone());
        std::thread::spawn(move || {
            let result = work(&client).map_err(|e| format!("{e:#}"));
            post(Event::Removed { row, result });
        });
    }

    fn stop_vm(&mut self, id: String) {
        if self.pending_console.as_ref() == Some(&id) {
            self.pending_console = None;
        }
        self.remove(Row::Vm(id.clone()), move |client| client.stop_vm(&id));
    }

    fn delete_image(&mut self, name: String, tag: String) {
        let row = Row::Registry {
            name: name.clone(),
            tag: tag.clone(),
        };
        self.remove(row, move |client| client.delete_image(&name, &tag));
    }

    // ── Test VM consoles ────────────────────────────────────────────────

    fn open_pending_console(&mut self) {
        let Some(id) = self.pending_console.clone() else {
            return;
        };
        match self.vm(&id).map(|vm| vm.state) {
            Some(TestVmState::Running) => {
                self.pending_console = None;
                if self.page == Page::Image {
                    self.open_console(id);
                }
            }
            Some(TestVmState::Stopped | TestVmState::Failed) => self.pending_console = None,
            // Still starting, or started after this refresh's list was taken
            Some(TestVmState::Preparing) | None => {}
        }
    }

    fn open_console(&mut self, id: String) {
        let Some(client) = self.client() else { return };
        let Some(vm) = self.vm(&id) else { return };
        self.console_title = format!("{}:{}", vm.name, vm.tag);
        self.console_status = "Connecting".into();
        if let Some(app) = self.app.upgrade() {
            app.set_console_screen(Image::default());
        }
        let vm = id.clone();
        self.console = Some(console::Session::open(client, id, move |update| {
            post(Event::Console {
                id: vm.clone(),
                update,
            })
        }));
        self.page = Page::Console;
    }

    fn close_console(&mut self) {
        self.console = None;
        self.page = Page::Image;
        self.focus_main();
        self.refresh();
    }

    // ── The debug shell ─────────────────────────────────────────────────

    #[cfg(feature = "debug-shell")]
    fn open_shell(&mut self) {
        if self.terminal.is_some() {
            return;
        }
        let Some(app) = self.app.upgrade() else {
            return;
        };
        match super::terminal::Terminal::spawn(app.window().scale_factor(), |notice| {
            post(Event::Terminal(notice))
        }) {
            Ok(terminal) => self.terminal = Some(terminal),
            Err(e) => self.show_error(format!("Failed to open the debug shell: {e:#}")),
        }
    }

    #[cfg(feature = "debug-shell")]
    fn close_shell(&mut self) {
        if self.terminal.take().is_some() {
            self.focus_main();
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
                let (Some(app), Some(terminal)) = (c.app.upgrade(), c.terminal.as_mut()) else {
                    return;
                };
                app.set_terminal_screen(Image::from_rgba8(terminal.render()));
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
            // Also stops the selected VM
            KEY_DELETE if self.page == Page::Image => "S",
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
                if let Some(Row::Registry { name, tag }) = self.selected_row() {
                    self.question = Some(Question::Delete { name, tag });
                }
            }
            "yes" => {
                self.focus_main();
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
                self.focus_main();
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
                if let Some(app) = self.app.upgrade() {
                    app.set_login_password("".into());
                }
                self.focus_main();
            }
            "select" => self.activate(),
            "back" => self.back(),
            #[cfg(feature = "debug-shell")]
            "shell" => self.open_shell(),
            "stop-vm" => {
                if let Some(Row::Vm(id)) = self.selected_row()
                    && self.vm(&id).is_some_and(|vm| vm.state.is_active())
                {
                    self.stop_vm(id);
                }
            }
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
            "console-back" => self.close_console(),
            "console-cad" => {
                if let Some(console) = &self.console {
                    console.chord("ctrl+alt+delete");
                }
            }
            "console-reset" | "console-powerdown" => {
                if let Some(id) = self.console.as_ref().map(|c| c.id.clone()) {
                    let action = if name == "console-reset" {
                        PowerAction::Reset
                    } else {
                        PowerAction::Powerdown
                    };
                    self.in_background(move |client| client.vm_power(&id, action));
                }
            }
            "console-stop" => {
                if let Some(id) = self.console.as_ref().map(|c| c.id.clone()) {
                    self.close_console();
                    self.stop_vm(id);
                }
            }
            "error-close" => {
                self.error = None;
                self.focus_main();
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
            Page::Console => self.close_console(),
            _ => {}
        }
    }

    // ── Lists ───────────────────────────────────────────────────────────

    fn selection(&mut self) -> Option<&mut Option<Row>> {
        match self.page {
            Page::Images => Some(&mut self.image_row),
            Page::Image => Some(&mut self.action_row),
            Page::Devices => Some(&mut self.device_row),
            #[cfg(feature = "uki")]
            Page::BootTargets => Some(&mut self.target_row),
            _ => None,
        }
    }

    /// The selected row of the list on show, and its index.
    fn selected(&self, rows: &[(Row, ListItem)]) -> Option<usize> {
        let selected = match self.page {
            Page::Images => &self.image_row,
            Page::Image => &self.action_row,
            Page::Devices => &self.device_row,
            #[cfg(feature = "uki")]
            Page::BootTargets => &self.target_row,
            _ => return None,
        };
        selected
            .as_ref()
            .and_then(|row| rows.iter().position(|(r, item)| r == row && item.enabled))
            .or_else(|| rows.iter().position(|(_, item)| item.enabled))
    }

    fn select_index(&mut self, index: i32) {
        let rows = self.rows();
        let Some((row, item)) = usize::try_from(index).ok().and_then(|i| rows.get(i)) else {
            return;
        };
        if item.enabled {
            let row = row.clone();
            if let Some(selection) = self.selection() {
                *selection = Some(row);
            }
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
        if let Some(selection) = self.selection() {
            *selection = Some(row);
        }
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
            Row::Local(id) => self.show_image(SelectedImage::Local(id)),
            Row::Registry { name, tag } => self.show_image(SelectedImage::Registry { name, tag }),
            Row::Build(id) => {
                if let Some(build) = self.builds.iter().find(|b| b.id == id) {
                    self.show_image(SelectedImage::Build {
                        id,
                        name: build.name.clone(),
                        tag: build.tag.clone(),
                    });
                }
            }
            Row::Deploy => {
                if cfg!(feature = "uki") || self.is_root {
                    self.show_devices();
                } else {
                    self.question = Some(Question::Sudo);
                }
            }
            Row::Test => self.start_vm(),
            Row::Vm(id) => {
                if self
                    .vm(&id)
                    .is_some_and(|vm| vm.state == TestVmState::Running)
                {
                    self.open_console(id);
                }
            }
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
        self.action_row = Some(Row::Deploy);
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
        let Some(SelectedImage::Build { id, name, tag }) = self.state.selected_image.clone() else {
            return;
        };
        let succeeded = self.selected_build().map(|b| b.state) == Some(BuildState::Succeeded);
        let stored = self.state.registry_image(&name, &tag).is_some();
        if !succeeded || !stored {
            return;
        }
        info!(build = %id, image = %format!("{name}:{tag}"), "Build finished; showing its image");
        let row = Row::Registry {
            name: name.clone(),
            tag: tag.clone(),
        };
        if self.image_row == Some(Row::Build(id)) {
            self.image_row = Some(row);
        }
        let image = SelectedImage::Registry { name, tag };
        if self.page == Page::Image {
            self.show_image(image);
        } else {
            self.state.selected_image = Some(image);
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
                    self.screenshots.insert(entry.id.clone(), None);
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
            self.screenshots.insert(id.clone(), None);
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

    /// The screen a library image was built with, once loaded.
    fn screenshot(&self, id: &str) -> Option<&Image> {
        self.screenshots.get(id).and_then(Option::as_ref)
    }

    fn show_devices(&mut self) {
        self.state.devices = scan_block_devices();
        self.state.selected_device = None;
        self.device_row = None;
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
        let Some(app) = self.app.upgrade() else {
            return;
        };
        self.login.open = true;
        self.login.deferred = false;
        app.set_login_address(self.address.clone().into());
        let (username, password) = self.auth.clone().unwrap_or_default();
        app.set_login_username(username.into());
        app.set_login_password(password.into());
    }

    fn login_connect(&mut self) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        if self.login.busy {
            return;
        }
        let address = app.get_login_address().trim().to_string();
        if !matches!(validate_address(&address), AddressValidity::Valid { .. }) {
            return;
        }
        let username = app.get_login_username().to_string();
        let password = app.get_login_password().to_string();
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
                        Row::Build(build.id.clone()),
                        ListItem {
                            tag: format::build_state(build).into(),
                            subtitle: format::build_detail(build).into(),
                            has_thumbnail: screen.is_some(),
                            thumbnail: screen.cloned().unwrap_or_default(),
                            spinner: screen.is_none(),
                            progress: progress.map(|p| p as f32 / 100.0).unwrap_or(-1.0),
                            ..item(format!("{}:{}", build.name, build.tag))
                        },
                    ));
                }
                for image in &self.state.images {
                    let header = &image.primary_header;
                    let screen = self.screenshot(&image.id);
                    rows.push((
                        Row::Local(image.id.clone()),
                        ListItem {
                            has_thumbnail: screen.is_some(),
                            thumbnail: screen.cloned().unwrap_or_default(),
                            badge: format::arch(&header.arch).into(),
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
                    let screen = self.screenshot(&image.id);
                    let conflicts = image
                        .netboot
                        .as_ref()
                        .is_some_and(|n| !n.conflicts.is_empty());
                    rows.push((
                        Row::Registry {
                            name: image.name.clone(),
                            tag: image.tag.clone(),
                        },
                        ListItem {
                            has_thumbnail: screen.is_some(),
                            thumbnail: screen.cloned().unwrap_or_default(),
                            badge: format::arch(&image.arch).into(),
                            subtitle: format!(
                                "{} expanded · built {}{}",
                                format::size(image.size),
                                format::timestamp(image.timestamp),
                                if conflicts { " · netboot conflict" } else { "" }
                            )
                            .into(),
                            subtitle_warn: conflicts,
                            ..item(format!("{}:{}", image.name, image.tag))
                        },
                    ));
                }
            }
            Page::Image => {
                if matches!(self.state.selected_image, Some(SelectedImage::Build { .. })) {
                    let why = match self.selected_build().map(|b| b.state) {
                        Some(BuildState::Failed) => "Unavailable: the build failed",
                        None => "Unavailable: the registry no longer reports this build",
                        _ => "Available once the build finishes",
                    };
                    for (row, title) in [(Row::Deploy, "Deploy"), (Row::Test, "Test in a VM")] {
                        rows.push((
                            row,
                            ListItem {
                                subtitle: why.into(),
                                enabled: false,
                                ..item(title)
                            },
                        ));
                    }
                    return rows;
                }
                rows.push((
                    Row::Deploy,
                    ListItem {
                        subtitle: "Write the image to a disk of this machine".into(),
                        ..item("Deploy")
                    },
                ));
                if let Some(SelectedImage::Registry { name, tag }) = &self.state.selected_image {
                    rows.push((
                        Row::Test,
                        ListItem {
                            subtitle: "Boot it in a VM on the registry; nothing it writes is kept"
                                .into(),
                            enabled: self.client().is_some(),
                            ..item("Test in a VM")
                        },
                    ));
                    // Failed VMs stay to show why
                    for vm in self.vms.iter().rev().filter(|vm| {
                        &vm.name == name && &vm.tag == tag && vm.state != TestVmState::Stopped
                    }) {
                        let screen = self.vm_screens.get(&vm.id);
                        rows.push((
                            Row::Vm(vm.id.clone()),
                            ListItem {
                                tag: format::vm_state(vm).into(),
                                subtitle: format::vm_detail(vm).into(),
                                has_thumbnail: screen.is_some(),
                                thumbnail: screen.cloned().unwrap_or_default(),
                                progress: match (vm.state, vm.progress) {
                                    (TestVmState::Preparing, Some(p)) => p as f32 / 100.0,
                                    _ => -1.0,
                                },
                                busy: vm.state == TestVmState::Preparing && vm.progress.is_none(),
                                ..item(format!(
                                    "Test VM {}",
                                    vm.id.chars().take(8).collect::<String>()
                                ))
                            },
                        ));
                    }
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
                            icons: icons([format::media_icon(&device.media_type)]),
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
                if matches!(self.selected_row(), Some(Row::Registry { .. })) {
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
            // Nothing can be done with an image still being built
            Page::Image
                if matches!(self.state.selected_image, Some(SelectedImage::Build { .. })) =>
            {
                vec![hotkey("Esc", "Back", "back")]
            }
            Page::Image => {
                let mut hotkeys = vec![
                    hotkey("Esc", "Back", "back"),
                    hotkey("Enter", "Select", "select"),
                ];
                if let Some(Row::Vm(id)) = self.selected_row()
                    && self.vm(&id).is_some_and(|vm| vm.state.is_active())
                {
                    hotkeys.push(hotkey("S", "Stop VM", "stop-vm"));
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
            // Works while the console doesn't have the keyboard, but isn't shown
            Page::Console => vec![hotkey("Esc", "Back", "back")],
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
                        info("Architecture", format::arch(&header.arch)),
                        info("Size on disk", format::size(image.file_size)),
                        info("Expanded size", format::size(header.size)),
                        info(
                            "Elements",
                            header
                                .elements
                                .iter()
                                .map(|e| e.name())
                                .collect::<Vec<_>>()
                                .join(", "),
                        ),
                        info("Encryption", format!("{:?}", header.encryption_type)),
                        info("ID", image.id.chars().take(12).collect::<String>()),
                    ],
                )
            }
            Some(SelectedImage::Registry { name, tag }) => {
                let mut rows = vec![info("Source", format!("registry · {}", self.address))];
                if let Some(entry) = self.state.registry_image(name, tag) {
                    if !entry.os.is_empty() {
                        rows.push(info("Elements", entry.os.join(", ")));
                    }
                    rows.extend([
                        info("Architecture", format::arch(&entry.arch)),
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
        let (Some(app), Some(progress)) = (self.app.upgrade(), self.state.write_progress.clone())
        else {
            return;
        };
        let finished = {
            let Ok(p) = progress.lock() else { return };

            let window = app.window().size();
            app.set_apply_grid(Image::from_rgba8(block_grid::render(
                &p,
                window.width,
                window.height,
                app.window().scale_factor(),
            )));
            app.set_apply_title(
                if p.verifying {
                    "Verifying Image"
                } else {
                    "Writing Image"
                }
                .into(),
            );
            app.set_apply_progress(p.percentage());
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
            app.set_apply_blocks(blocks.into());
            app.set_apply_blocks_warn(failed > 0);
            app.set_apply_elapsed(
                format!("Elapsed: {}", format::duration(p.elapsed_seconds())).into(),
            );
            app.set_apply_error(p.error.clone().unwrap_or_default().into());
            app.set_apply_warning(p.warning.clone().unwrap_or_default().into());
            app.set_apply_expanding(p.expanding_fs);
            app.set_apply_finished_title(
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
        app.set_apply_status(self.boot.status.clone().into());
        app.set_apply_busy(self.boot.busy);
        update(
            &self.models.apply_choices,
            self.next_choices().into_iter().map(Next::hotkey).collect(),
        );
    }

    /// Bring everything the UI shows up to date.
    fn sync(&mut self) {
        let Some(app) = self.app.upgrade() else {
            return;
        };

        if self.page == Page::Images && self.login.deferred && !self.login.open {
            self.open_login();
        }
        if matches!(self.page, Page::Images | Page::Image | Page::Confirm) {
            self.load_screenshots();
        }

        app.set_page(self.page);
        let rows = self.rows();
        let current = self.selected(&rows);
        update(
            &self.models.items,
            rows.into_iter().map(|(_, item)| item).collect(),
        );
        app.set_current(current.map(|i| i as i32).unwrap_or(-1));
        update(&self.models.hotkeys, self.hotkeys());

        let (prompt, status, status_error) = self.prompt();
        app.set_prompt(prompt.into());
        app.set_status(status.into());
        app.set_status_error(status_error);
        app.set_empty_text(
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
            app.set_image_heading(heading.into());
            update(&self.models.image_info, rows);
            let screenshot = match &self.state.selected_image {
                // The build's VM screen, as of the last refresh
                Some(SelectedImage::Build { id, .. }) => self.build_screens.get(id).cloned(),
                Some(SelectedImage::Local(id)) => self.screenshot(id).cloned(),
                Some(SelectedImage::Registry { name, tag }) => self
                    .state
                    .registry_image(name, tag)
                    .and_then(|e| self.screenshot(&e.id).cloned()),
                None => None,
            };
            app.set_image_has_screenshot(screenshot.is_some());
            app.set_image_screenshot(screenshot.unwrap_or_default());
        }
        if self.page == Page::Confirm {
            let (heading, icon, rows) = self.device_info();
            app.set_device_heading(heading.into());
            app.set_device_icon(icon.into());
            update(&self.models.device_info, rows);
            app.set_confirm_progress(self.state.confirm_progress);
            app.set_confirm_key(self.state.confirm_char.to_string().into());
        }
        if self.page == Page::Apply {
            // The progress itself is redrawn by the timer
            app.set_apply_finished(self.next.is_some());
            let choices = self.next_choices();
            app.set_apply_choice(
                self.next
                    .and_then(|next| choices.iter().position(|&c| c == next))
                    .map(|i| i as i32)
                    .unwrap_or(-1),
            );
        }
        app.set_console_title(self.console_title.clone().into());
        app.set_console_status(self.console_status.clone().into());

        app.set_error(self.error.clone().unwrap_or_default().into());
        let (title, text) = self
            .question
            .as_ref()
            .map(Question::text)
            .unwrap_or_default();
        app.set_question_title(title.into());
        app.set_question_text(text.into());
        app.set_login_open(self.login.open);
        app.set_login_busy(self.login.busy);
        app.set_login_error(self.login.error.clone().into());
        self.sync_login();

        #[cfg(feature = "debug-shell")]
        app.set_terminal_open(self.terminal.is_some());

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
    fn sync_login(&mut self) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        let address = app.get_login_address();
        let has_credentials =
            !app.get_login_username().is_empty() || !app.get_login_password().is_empty();
        let green = slint::Color::from_rgb_u8(0x4c, 0xaf, 0x50);
        let orange = slint::Color::from_rgb_u8(0xff, 0xa5, 0x00);
        let red = slint::Color::from_rgb_u8(0xff, 0x4d, 0x4d);
        let (hint, color, valid) = match validate_address(address.trim()) {
            AddressValidity::Empty => (String::new(), green, false),
            AddressValidity::Valid { secure: true } => ("✓ Valid".into(), green, true),
            AddressValidity::Valid { secure: false } if has_credentials => (
                "⚠ HTTP: the credentials will travel unencrypted".into(),
                red,
                true,
            ),
            AddressValidity::Valid { secure: false } => {
                ("⚠ HTTP: the connection is unencrypted".into(), orange, true)
            }
            AddressValidity::BadScheme => {
                ("✗ Must start with https:// or http://".into(), red, false)
            }
            AddressValidity::MissingHost => (
                "✗ Missing host (e.g. https://registry.example.com)".into(),
                red,
                false,
            ),
            AddressValidity::ParseError => ("✗ Invalid URL".into(), red, false),
        };
        app.set_login_hint(hint.into());
        app.set_login_hint_color(color);
        app.set_login_can_connect(valid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_checked() {
        assert!(matches!(validate_address(""), AddressValidity::Empty));
        assert!(matches!(
            validate_address("https://registry.example.com"),
            AddressValidity::Valid { secure: true }
        ));
        assert!(matches!(
            validate_address("http://127.0.0.1:3000"),
            AddressValidity::Valid { secure: false }
        ));
        assert!(matches!(
            validate_address("ftp://x"),
            AddressValidity::BadScheme
        ));
        assert!(matches!(
            validate_address("registry"),
            AddressValidity::ParseError
        ));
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
            vms: Vec::new(),
            build_screens: HashMap::new(),
            vm_screens: HashMap::new(),
        }
    }

    /// The UI goes on showing the registry it's connected to, which is the
    /// one images are deleted from, until another one answers.
    #[test]
    fn failed_logins_keep_the_registry() {
        let app = connected_ui();
        assert_eq!(app.get_status(), "Registry: http://127.0.0.1:1");

        let other = || ("http://127.0.0.1:2".to_string(), None, true);
        with(move |c| {
            c.action("login");
            let (address, auth, asked) = other();
            c.connect(address, auth, asked);
            answer(c, Err("connection refused".into()));
        });
        assert_eq!(app.get_login_error(), "connection refused");
        assert_eq!(app.get_status(), "Registry: http://127.0.0.1:1");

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
        assert_eq!(app.get_status(), "Registry: http://127.0.0.1:1");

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
        assert_eq!(app.get_status(), "Registry: http://127.0.0.1:2");
    }

    /// The dialog's text fields have the keyboard while it's open.
    #[test]
    fn escape_closes_the_login_dialog() {
        let app = connected_ui();
        with(|c| c.action("login"));
        assert!(app.get_login_open());
        // Creates the dialog, which focuses its first field
        app.window().take_snapshot().unwrap();

        let press = |text: &str| {
            let text = SharedString::from(text);
            app.window()
                .dispatch_event(slint::platform::WindowEvent::KeyPressed { text });
        };
        press("x");
        assert!(app.get_login_address().contains('x'));
        assert!(app.get_login_open());
        press(KEY_ESCAPE);
        assert!(!app.get_login_open());
    }
}
