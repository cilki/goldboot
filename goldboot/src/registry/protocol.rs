use binrw::{BinRead, BinResult, BinWrite, binrw, io::Cursor};
use goldboot_image::ImageArch;
use serde::{Deserialize, Serialize};
use std::ops::Range;

pub const API_VERSION: &str = "v1";
pub const MANIFEST_CONTENT_TYPE: &str = "application/vnd.goldboot.manifest";

// ── Images ──────────────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct RegistryImageEntry {
    pub name: String,
    pub tag: String,
    /// Total decompressed size of the image, in bytes.
    pub size: u64,
    /// Size of the stored image file on the registry's disk, in bytes.
    pub file_size: u64,
    pub arch: ImageArch,
    /// Image creation time (Unix seconds).
    pub timestamp: u64,
    /// SHA256 of the underlying `.gb` file, hex-encoded.
    pub id: String,
    /// The OS type of each element (e.g. `AlpineLinux`); more than one for
    /// multiboot images.
    #[serde(default)]
    pub os: Vec<String>,
    /// Whether the image carries a screenshot of its build VM's final screen,
    /// served at `GET /v1/images/{name}/tags/{tag}/screenshot`.
    #[serde(default)]
    pub has_screenshot: bool,
    /// Which machines netboot the image, if any do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub netboot: Option<ImageNetboot>,
}

/// Which machines netboot an image.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct ImageNetboot {
    /// Patterns of the machines' MAC addresses (e.g. `52:54:00:*`).
    pub macs: Vec<String>,
    /// Whether there's a newer build of the image, which machines boot
    /// instead of this one.
    #[serde(default)]
    pub superseded: bool,
    #[serde(default)]
    pub conflicts: Vec<NetbootConflict>,
}

/// Another image that some of the same machines are supposed to netboot.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct NetbootConflict {
    /// The other image, as `<name>:<tag>`.
    pub image: String,
    /// Patterns of the MAC addresses that both images are for.
    pub macs: Vec<String>,
    /// Whether machines boot this image rather than the other one.
    pub served: bool,
}

impl std::fmt::Display for NetbootConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { image, macs, .. } = self;
        let macs = macs.join(", ");
        if self.served {
            write!(
                f,
                "{image} is for {macs} too, but was built earlier, so machines boot this image"
            )
        } else {
            write!(
                f,
                "{image} is for {macs} too, and was built later, so machines boot that one"
            )
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct ImageListResponse {
    pub images: Vec<RegistryImageEntry>,
}

/// Body of `POST /v1/images/{name}/tags/{tag}/clusters`, which answers with
/// the contents of these byte ranges of the image file back-to-back.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ClustersRequest {
    /// In increasing order, without overlaps, and within the cluster region
    pub ranges: Vec<Range<u64>>,
}

// ── ISO library ─────────────────────────────────────────────────────────────

/// The URL scheme of install media stored in the registry's ISO library:
/// `registry:<name>:<tag>`.
pub const ISO_URL_SCHEME: &str = "registry";

/// Validate the name or tag of an ISO in the library: the same rules as
/// image names and tags, and no leading dot.
pub fn validate_iso_segment(s: &str) -> anyhow::Result<()> {
    goldboot_image::validate_ref_segment(s)?;
    if s.starts_with('.') {
        anyhow::bail!("'{s}' starts with a dot");
    }
    Ok(())
}

/// An ISO in the registry's library, written `<name>:<tag>`. Unlike image
/// references, the tag is required so that builds always get the same media.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsoRef {
    pub name: String,
    pub tag: String,
}

impl IsoRef {
    pub fn new(name: &str, tag: &str) -> anyhow::Result<Self> {
        use anyhow::Context;
        validate_iso_segment(name).context("invalid ISO name")?;
        validate_iso_segment(tag).context("invalid ISO tag")?;
        Ok(Self {
            name: name.to_string(),
            tag: tag.to_string(),
        })
    }

    /// Parse `<name>:<tag>`.
    pub fn parse(s: &str) -> anyhow::Result<Self> {
        let (name, tag) = s.split_once(':').ok_or_else(|| {
            anyhow::anyhow!("ISO reference '{s}' has no tag: write it as <name>:<tag>")
        })?;
        Self::new(name, tag).map_err(|e| anyhow::anyhow!("invalid ISO reference '{s}': {e:#}"))
    }

    /// Parse the `registry:<name>:<tag>` URL of install media, or return
    /// `None` if the URL has a different scheme.
    pub fn from_url(url: &url::Url) -> Option<anyhow::Result<Self>> {
        if url.scheme() != ISO_URL_SCHEME {
            return None;
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Some(Err(anyhow::anyhow!(
                "invalid ISO URL '{url}': write it as {ISO_URL_SCHEME}:<name>:<tag>"
            )));
        }
        Some(Self::parse(url.path()))
    }

    /// The URL to reference this ISO with in `goldboot.ron`.
    pub fn to_url(&self) -> String {
        format!("{ISO_URL_SCHEME}:{self}")
    }
}

impl std::fmt::Display for IsoRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.name, self.tag)
    }
}

/// An ISO in the registry's library. Served at `GET /v1/isos`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct IsoEntry {
    pub name: String,
    pub tag: String,
    /// Size of the ISO, in bytes.
    pub size: u64,
    /// SHA256 of the ISO, hex-encoded. Absent from listings when the ISO was
    /// copied into the library by hand and hasn't been hashed yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// When the ISO was added to the library (Unix seconds).
    pub timestamp: u64,
}

impl IsoEntry {
    pub fn iso_ref(&self) -> IsoRef {
        IsoRef {
            name: self.name.clone(),
            tag: self.tag.clone(),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct IsoListResponse {
    pub isos: Vec<IsoEntry>,
}

// ── Errors ──────────────────────────────────────────────────────────────────

/// JSON body returned on 4xx/5xx responses.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ErrorResponse {
    pub message: String,
}

/// The image that a machine netboots. Served at `GET /v1/pxe/{mac}`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PxeResponse {
    pub mac: String,
    pub name: String,
    pub tag: String,
}

// ── Operating systems ───────────────────────────────────────────────────────

/// An OS type the registry knows how to build. Served at `GET /v1/os`.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct OsEntry {
    /// The struct name used in `goldboot.ron` (e.g. `AlpineLinux`).
    pub name: String,
    pub architectures: Vec<ImageArch>,
    /// Whether this OS can be an element of a multiboot (alloy) image.
    pub alloy: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct OsListResponse {
    pub os: Vec<OsEntry>,
}

/// A question the registry needs answered to finish configuring an OS.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PromptQuestion {
    Input {
        prompt: String,
        default: Option<String>,
        allow_empty: bool,
    },
    Password {
        prompt: String,
        confirm: bool,
    },
    Confirm {
        prompt: String,
        default: bool,
    },
    Select {
        prompt: String,
        items: Vec<String>,
        default: usize,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PromptAnswer {
    Text(String),
    Bool(bool),
    Index(usize),
}

/// `POST /v1/os/{name}/config` request body. The registry replays `answers`
/// through the OS type's prompts, so the exchange is stateless: the client
/// resends every answer so far and gets back the next question.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct OsConfigRequest {
    /// The name of the image the element is built into, which becomes its
    /// `name`.
    pub name: String,
    /// The architecture to build for, which has to be one the OS supports.
    /// Defaults to the OS type's own default.
    #[serde(default)]
    pub arch: Option<ImageArch>,
    /// When false, the default configuration is returned without prompting.
    pub prompt: bool,
    #[serde(default)]
    pub answers: Vec<PromptAnswer>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "snake_case")]
pub enum OsConfigResponse {
    /// More input is needed.
    Question {
        question: PromptQuestion,
        /// A message to show before asking (e.g. why the last answer was
        /// rejected).
        notice: Option<String>,
    },
    /// The finished configuration as a RON struct (`TypeName(...)`).
    Config { ron: String },
}

// ── Builds ──────────────────────────────────────────────────────────────────

pub const SCREEN_HASH_HEADER: &str = "x-goldboot-screen-hash";
pub const SCREEN_WIDTH_HEADER: &str = "x-goldboot-screen-width";
pub const SCREEN_HEIGHT_HEADER: &str = "x-goldboot-screen-height";

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BuildState {
    Running,
    /// Paused with the VM alive, waiting for input, `continue`, or abort.
    Held,
    Succeeded,
    Failed,
}

impl BuildState {
    /// Whether the build still owns a VM.
    pub fn is_active(&self) -> bool {
        matches!(self, BuildState::Running | BuildState::Held)
    }
}

/// What a build is doing.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum BuildPhase {
    /// Getting an element ready to boot (pre-steps, install media, disks).
    #[default]
    Preparing,
    /// An element's VM is up.
    Running,
    /// Combining the elements' disks into one multiboot disk.
    Merging,
    /// Laying out the finished disk like the previous image's.
    Reorganizing,
    /// Converting the finished disk into a goldboot image.
    Converting,
    /// Moving the finished image into the library.
    Storing,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct HoldInfo {
    /// Why the build is held: a `hold!()` marker or the error of the command
    /// that failed.
    pub reason: String,
    /// Whether the hold was caused by a failed command.
    pub failed: bool,
}

/// How to reach a build's VM from the registry host.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct VmInfo {
    pub vnc_port: u16,
    pub ssh_port: u16,
    pub ssh_private_key: String,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct BuildStatus {
    pub id: String,
    pub name: String,
    pub tag: String,
    pub state: BuildState,
    /// Number of the VNC command being run (1-based, counted across the
    /// whole build), or 0 before the first one.
    pub command: usize,
    pub hold: Option<HoldInfo>,
    pub error: Option<String>,
    pub vm: Option<VmInfo>,
    /// CPU used by the build's VM, in percent of one host CPU (a VM keeping
    /// two vCPUs busy reads 200), averaged since the previous status request.
    /// Absent while the build has no VM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_usage: Option<f32>,
    /// CPU time the build's VMs have used so far, in seconds. Absent until
    /// the build has had a VM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_time: Option<u64>,
    /// How long the build has been going, or took, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed: Option<u64>,
    /// How many seconds the last successful build of the image took, if there
    /// was one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_duration: Option<u64>,
    /// How far along a running build is, in percent, estimated from how long
    /// the last successful build of the image took. Absent when there's no
    /// such build to go by, or the build isn't running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<u8>,
    #[serde(default)]
    pub phase: BuildPhase,
    /// How far along the current phase is, in percent, when it can tell
    /// (e.g. converting the disk into an image).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase_progress: Option<u8>,
    /// Creation time (Unix seconds).
    pub created: u64,
    pub finished: Option<u64>,
}

impl BuildStatus {
    /// What an active build is doing, in words.
    pub fn activity(&self) -> String {
        match (self.phase, self.phase_progress) {
            (BuildPhase::Converting, Some(progress)) => {
                format!("Converting the image: {progress}%")
            }
            (BuildPhase::Converting, None) => "Converting the image".into(),
            (BuildPhase::Merging, _) => "Merging the elements".into(),
            (BuildPhase::Reorganizing, _) => "Laying it out like the previous image".into(),
            (BuildPhase::Storing, _) => "Storing the image".into(),
            _ if self.vm.is_none() => "Preparing".into(),
            _ if self.command > 0 => format!("Running command {}", self.command),
            _ => "Starting".into(),
        }
    }
}

/// Query of `POST /v1/builds`, whose body is a tar archive of the context
/// directory.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
#[serde(default)]
pub struct BuildRequest {
    /// Build only the image with this name, rather than every image the
    /// config defines.
    pub name: Option<String>,
    /// Image tag; defaults to a UTC timestamp.
    pub tag: Option<String>,
    /// Pause at `hold!()` markers and failed commands.
    pub hold: bool,
    /// Discard cached build state for this image first.
    pub clean: bool,
    /// Path of the config in the context; defaults to `goldboot.ron` at the
    /// top of it.
    pub config: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct BuildListResponse {
    pub builds: Vec<BuildStatus>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct BuildLogResponse {
    pub lines: Vec<String>,
    /// Offset to pass to fetch only newer lines.
    pub next: usize,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct SerialResponse {
    pub text: String,
    /// Byte offset to pass to fetch only newer output.
    pub next: usize,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct TextResponse {
    pub text: String,
}

/// `POST /v1/builds/{id}/input` request body.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct InputRequest {
    pub steps: Vec<VmStep>,
    /// Upper bound in seconds for each wait step.
    #[serde(default)]
    pub timeout: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct CheckpointRequest {
    pub name: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct ContinueRequest {
    /// Re-run the command that failed instead of skipping it.
    #[serde(default)]
    pub retry: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct HistoryEntry {
    /// The VNC command number the build was held at when this step was sent.
    pub command: usize,
    pub step: VmStep,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct HistoryResponse {
    pub entries: Vec<HistoryEntry>,
}

/// One interactive step sent to a held build. Each variant corresponds to a
/// macro available to `BuildImage` implementations, so steps that worked
/// interactively can be pasted into a `build()` as-is (see
/// [`VmStep::to_macro`]).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VmStep {
    /// Type optional text, then press enter.
    Enter(Option<String>),
    /// Type text without pressing enter.
    Input(String),
    /// Type optional text, then press tab.
    Tab(Option<String>),
    /// Press a named key or chord (e.g. `f12`, `up`, `ctrl+alt+delete`).
    Key(String),
    /// Wait the given number of seconds.
    Wait(u64),
    /// Wait for the screen to match the given hash.
    WaitScreen(String),
    /// Wait for a subsection of the screen to match the given hash.
    WaitScreenRect {
        hash: String,
        top: u16,
        left: u16,
        width: u16,
        height: u16,
    },
    /// Wait for text matching a regex to appear on screen (OCR).
    WaitTextOcr(String),
    /// Wait for text matching a regex to appear on the serial console.
    WaitTextSerial(String),
}

impl VmStep {
    /// Render the step as the equivalent macro invocation.
    pub fn to_macro(&self) -> String {
        match self {
            VmStep::Enter(Some(text)) => format!("enter!({text:?})"),
            VmStep::Enter(None) => "enter!()".to_string(),
            VmStep::Input(text) => format!("input!({text:?})"),
            VmStep::Tab(Some(text)) => format!("tab!({text:?})"),
            VmStep::Tab(None) => "tab!()".to_string(),
            VmStep::Key(chord) => format!("key!({chord:?})"),
            VmStep::Wait(seconds) => format!("wait!({seconds})"),
            VmStep::WaitScreen(hash) => format!("wait_screen!({hash:?})"),
            VmStep::WaitScreenRect {
                hash,
                top,
                left,
                width,
                height,
            } => format!("wait_screen_rect!({hash:?}, {top}, {left}, {width}, {height})"),
            VmStep::WaitTextOcr(pattern) => format!("wait_text_ocr!({pattern:?})"),
            VmStep::WaitTextSerial(pattern) => format!("wait_text_serial!({pattern:?})"),
        }
    }
}

// ── Test VMs ────────────────────────────────────────────────────────────────

/// The lifecycle of a VM booted from an image in the library. Whatever the
/// guest writes is discarded when the VM stops.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TestVmState {
    /// Expanding the image into the disk the VM boots from.
    Preparing,
    Running,
    /// The guest powered off or the VM was stopped.
    Stopped,
    Failed,
}

impl TestVmState {
    /// Whether the VM is still starting or running.
    pub fn is_active(&self) -> bool {
        matches!(self, TestVmState::Preparing | TestVmState::Running)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct TestVmStatus {
    pub id: String,
    pub name: String,
    pub tag: String,
    pub state: TestVmState,
    /// How much of the image has been expanded, in percent, while preparing
    /// a disk no other VM has prepared yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<u8>,
    pub error: Option<String>,
    /// CPU used by the VM, in percent of one host CPU, averaged since the
    /// previous status request. Absent while the VM isn't running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_usage: Option<f32>,
    /// Creation time (Unix seconds).
    pub created: u64,
    pub finished: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct TestVmListResponse {
    pub vms: Vec<TestVmStatus>,
}

/// `POST /v1/vms` request body: the library image to boot.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct StartTestVmRequest {
    pub name: String,
    pub tag: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PowerAction {
    /// Press the reset button.
    Reset,
    /// Press the power button, asking the guest to shut down (ACPI).
    Powerdown,
}

/// `POST /v1/vms/{id}/power` request body.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct PowerRequest {
    pub action: PowerAction,
}

/// Binary message the registry sends on `/v1/vms/{id}/display`.
#[binrw]
#[brw(big)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisplayMessage {
    /// The screen now has this size, and its contents are unknown until the
    /// updates that follow.
    #[brw(magic = 0u8)]
    Resize { width: u16, height: u16 },
    /// What a part of the screen shows now.
    #[brw(magic = 1u8)]
    Update {
        left: u16,
        top: u16,
        width: u16,
        height: u16,
        #[br(parse_with = rest)]
        png: Vec<u8>,
    },
}

/// Read what's left at once, which `until_eof` does byte by byte.
#[binrw::parser(reader)]
fn rest() -> BinResult<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes)?;
    Ok(bytes)
}

impl DisplayMessage {
    pub fn to_bytes(&self) -> BinResult<Vec<u8>> {
        let mut bytes = Cursor::new(Vec::new());
        self.write(&mut bytes)?;
        Ok(bytes.into_inner())
    }

    pub fn from_bytes(bytes: &[u8]) -> BinResult<Self> {
        Self::read(&mut Cursor::new(bytes))
    }
}

/// Text (JSON) message a client sends on `/v1/vms/{id}/display`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DisplayInput {
    /// Press or release the key with the given X11 keysym.
    Key { keysym: u32, down: bool },
    /// Move the pointer to a point of the screen with the given buttons held
    /// (bit 0 left, 1 middle, 2 right, 3/4 wheel up/down).
    Pointer { x: u16, y: u16, buttons: u8 },
    /// Press and release a key chord like `ctrl+alt+delete`, which browsers
    /// won't pass on.
    Chord { keys: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_messages_have_a_fixed_layout() {
        let resize = DisplayMessage::Resize {
            width: 1024,
            height: 768,
        };
        let update = DisplayMessage::Update {
            left: 1,
            top: 2,
            width: 3,
            height: 4,
            png: b"png".to_vec(),
        };
        for (message, bytes) in [
            (resize, b"\x00\x04\x00\x03\x00".as_slice()),
            (update, b"\x01\x00\x01\x00\x02\x00\x03\x00\x04png"),
        ] {
            assert_eq!(message.to_bytes().unwrap(), bytes);
            assert_eq!(DisplayMessage::from_bytes(bytes).unwrap(), message);
        }

        assert!(DisplayMessage::from_bytes(&[1, 0]).is_err());
        assert!(DisplayMessage::from_bytes(&[9]).is_err());
    }

    #[test]
    fn display_input_is_tagged_json() {
        let input: DisplayInput =
            serde_json::from_str(r#"{"type": "pointer", "x": 1, "y": 2, "buttons": 4}"#).unwrap();
        assert_eq!(
            input,
            DisplayInput::Pointer {
                x: 1,
                y: 2,
                buttons: 4
            }
        );
        assert_eq!(
            serde_json::to_string(&DisplayInput::Key {
                keysym: 0xff0d,
                down: true
            })
            .unwrap(),
            r#"{"type":"key","keysym":65293,"down":true}"#
        );
    }

    #[test]
    fn iso_refs_need_a_name_and_tag() {
        let r = IsoRef::parse("windows-11:24h2-amd64").unwrap();
        assert_eq!(r.name, "windows-11");
        assert_eq!(r.tag, "24h2-amd64");
        assert_eq!(r.to_string(), "windows-11:24h2-amd64");
        assert_eq!(r.to_url(), "registry:windows-11:24h2-amd64");

        assert!(IsoRef::parse("windows-11").is_err());
        assert!(IsoRef::parse("windows-11:").is_err());
        assert!(IsoRef::parse(":24h2").is_err());
        assert!(IsoRef::parse("a:b:c").is_err());
        assert!(IsoRef::parse("../x:y").is_err());
        assert!(IsoRef::parse(".hidden:y").is_err());
        assert!(IsoRef::parse("x:.y").is_err());
    }

    #[test]
    fn iso_refs_are_read_from_registry_urls() {
        let url = |s: &str| url::Url::parse(s).unwrap();
        assert_eq!(
            IsoRef::from_url(&url("registry:windows-11:24h2"))
                .unwrap()
                .unwrap(),
            IsoRef::new("windows-11", "24h2").unwrap()
        );
        assert!(IsoRef::from_url(&url("REGISTRY:windows-11:24h2")).is_some());
        assert!(
            IsoRef::from_url(&url("registry:windows-11"))
                .unwrap()
                .is_err()
        );
        assert!(
            IsoRef::from_url(&url("registry:windows-11:24h2?x=1"))
                .unwrap()
                .is_err()
        );
        assert!(IsoRef::from_url(&url("https://example.com/x.iso")).is_none());
        assert!(IsoRef::from_url(&url("file:///x.iso")).is_none());
    }

    #[test]
    fn steps_render_as_macros() {
        assert_eq!(VmStep::Enter(None).to_macro(), "enter!()");
        assert_eq!(
            VmStep::Enter(Some("echo \"hi\"".into())).to_macro(),
            r#"enter!("echo \"hi\"")"#
        );
        assert_eq!(VmStep::Input("root".into()).to_macro(), r#"input!("root")"#);
        assert_eq!(
            VmStep::Key("ctrl+alt+delete".into()).to_macro(),
            r#"key!("ctrl+alt+delete")"#
        );
        assert_eq!(VmStep::Wait(30).to_macro(), "wait!(30)");
        assert_eq!(
            VmStep::WaitScreenRect {
                hash: "abc".into(),
                top: 1,
                left: 2,
                width: 3,
                height: 4,
            }
            .to_macro(),
            r#"wait_screen_rect!("abc", 1, 2, 3, 4)"#
        );
        assert_eq!(
            VmStep::WaitTextSerial("login:".into()).to_macro(),
            r#"wait_text_serial!("login:")"#
        );
    }
}
