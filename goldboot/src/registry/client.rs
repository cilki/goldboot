//! Blocking HTTP client for the goldboot registry.
//!
//! Defaults to HTTPS. The user can opt out by typing `http://` explicitly in
//! front of the registry address; in that case the client logs a
//! `tracing::warn!` so the operator sees credentials are about to travel in
//! plaintext.
//!
//! Authentication is optional HTTP Basic Auth. The server itself does not
//! authenticate; credentials are forwarded to whatever reverse proxy
//! (typically nginx) sits in front of the registry.
//!
//! Custom CA roots (for homelab self-signed certs) are loaded from
//! `~/.config/goldboot/registry-cas.pem` when present. The client never
//! disables certificate verification.

use crate::registry::protocol::{
    BuildListResponse, BuildLogResponse, BuildStatus, CheckpointRequest, ContinueRequest,
    ErrorResponse, HistoryEntry, HistoryResponse, ImageListResponse, InputRequest, IsoEntry,
    IsoListResponse, IsoRef, MANIFEST_CONTENT_TYPE, OsConfigRequest, OsConfigResponse, OsEntry,
    OsListResponse, PowerAction, PowerRequest, RegistryImageEntry, SCREEN_HASH_HEADER,
    SCREEN_HEIGHT_HEADER, SCREEN_WIDTH_HEADER, SerialResponse, StartTestVmRequest,
    TestVmListResponse, TestVmStatus, TextResponse,
};
use anyhow::{Context, Result, bail};
use goldboot_image::{
    DigestTable, Directory, ImageHandle, ManifestBlob, PrimaryHeader, ProtectedHeader,
    parse_manifest,
};
use reqwest::{
    Method,
    blocking::{Client as HttpClient, ClientBuilder, RequestBuilder, Response},
};
use rustls::{ClientConfig, RootCertStore};
use serde::{Serialize, de::DeserializeOwned};
use std::{fs::File, io::BufReader, io::Write, path::PathBuf, time::Duration};
use tracing::warn;
use url::Url;

const USER_AGENT: &str = concat!("goldboot/", env!("CARGO_PKG_VERSION"));

/// Where the registry listens unless told otherwise.
pub const DEFAULT_REGISTRY: &str = "http://127.0.0.1:3000";

/// A screenshot of a build's VM.
pub struct Screenshot {
    pub png: Vec<u8>,
    /// Hash of the raw framebuffer, as expected by `wait_screen!`.
    pub hash: String,
    pub width: u16,
    pub height: u16,
}

/// Turn an error status into an error carrying the registry's message.
fn check(resp: Response) -> Result<Response> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let url = resp.url().clone();
    let body = resp.text().unwrap_or_default();
    match serde_json::from_str::<ErrorResponse>(&body) {
        Ok(e) => bail!("{} ({status})", e.message),
        Err(_) => bail!("{status} for {url}"),
    }
}

pub struct Client {
    base: Url,
    http: HttpClient,
    auth: Option<(String, String)>,
}

/// Resolve a user-supplied address (`my.registry`, `http://lan:3000`, etc.)
/// into a normalised base URL ending in `/v1/`. Defaults to HTTPS when no
/// scheme is given.
pub fn registry_root(address: &str) -> Result<Url> {
    let trimmed = address.trim();
    if trimmed.is_empty() {
        bail!("empty registry address");
    }
    let with_scheme = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let mut url = Url::parse(&with_scheme).with_context(|| format!("invalid url '{trimmed}'"))?;
    if !url.path().ends_with('/') {
        url.set_path(&format!("{}/", url.path()));
    }
    let v1 = url.join("v1/")?;
    Ok(v1)
}

/// Optional custom CA roots for the client (e.g. homelab self-signed cert).
fn custom_ca_path() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default())
        .join(".config/goldboot/registry-cas.pem")
}

/// Build a `rustls::ClientConfig` with bundled Mozilla roots plus any custom
/// CA the user has placed at `custom_ca_path()`. This avoids the platform
/// cert-store verifier (which can fail in minimal environments like UKI mode).
fn build_tls_config() -> Result<ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    let ca = custom_ca_path();
    if ca.exists() {
        let bytes = std::fs::read(&ca).with_context(|| format!("read {}", ca.display()))?;
        let mut reader = BufReader::new(bytes.as_slice());
        for cert in rustls_pemfile::certs(&mut reader) {
            let cert = cert.with_context(|| format!("parse PEM cert from {}", ca.display()))?;
            roots
                .add(cert)
                .with_context(|| "add custom CA cert to root store")?;
        }
    }

    Ok(ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth())
}

impl Client {
    pub fn new(address: &str, auth: Option<(String, String)>) -> Result<Self> {
        let base = registry_root(address)?;
        if base.scheme() == "http" && auth.is_some() {
            warn!(
                address = %address,
                "registry contacted over plain HTTP — Basic Auth credentials will be transmitted in plaintext"
            );
        }

        let tls = build_tls_config().context("failed to build TLS config")?;

        let http = ClientBuilder::new()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(60))
            .pool_idle_timeout(Some(Duration::from_secs(30)))
            .use_preconfigured_tls(tls)
            .build()
            .context("failed to initialize HTTP client")?;

        Ok(Self { base, http, auth })
    }

    /// A request for `path` under the API root, carrying Basic Auth if
    /// credentials are configured.
    fn request(&self, method: Method, path: &str) -> Result<RequestBuilder> {
        let rb = self.http.request(method, self.base.join(path)?);
        Ok(match &self.auth {
            Some((u, p)) => rb.basic_auth(u, Some(p)),
            None => rb,
        })
    }

    fn get(&self, path: &str) -> Result<Response> {
        check(self.request(Method::GET, path)?.send()?)
    }

    fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        Ok(self.get(path)?.json()?)
    }

    fn delete(&self, path: &str) -> Result<()> {
        check(self.request(Method::DELETE, path)?.send()?)?;
        Ok(())
    }

    /// POST `body` as JSON, giving up after `timeout` if one is given.
    fn post(
        &self,
        path: &str,
        body: &impl Serialize,
        timeout: Option<Duration>,
    ) -> Result<Response> {
        let mut rb = self.request(Method::POST, path)?.json(body);
        if let Some(timeout) = timeout {
            rb = rb.timeout(timeout);
        }
        check(rb.send()?)
    }

    /// PUT `len` bytes read from `body`. Uploads (images, install media) run
    /// to many gigabytes, so they get far longer than the client's default
    /// timeout, which would cut them off after a minute.
    fn put_sized(
        &self,
        path: &str,
        body: impl std::io::Read + Send + 'static,
        len: u64,
    ) -> Result<Response> {
        check(
            self.request(Method::PUT, path)?
                .body(reqwest::blocking::Body::sized(body, len))
                .timeout(Duration::from_secs(60 * 60 * 12))
                .send()?,
        )
    }

    /// The registry's address, as shown to people.
    pub fn address(&self) -> String {
        let mut root = self.base.clone();
        root.set_path(self.base.path().trim_end_matches("v1/"));
        root.as_str().trim_end_matches('/').to_string()
    }

    pub fn list_images(&self) -> Result<Vec<RegistryImageEntry>> {
        Ok(self.get_json::<ImageListResponse>("images")?.images)
    }

    /// Fetch and parse the manifest for an image. Returns the parsed
    /// headers + the cluster region start offset so callers can pass it
    /// straight to `stream_write`.
    pub fn fetch_manifest(
        &self,
        name: &str,
        tag: &str,
    ) -> Result<(PrimaryHeader, ProtectedHeader, Directory, DigestTable, u64)> {
        let blob = self.manifest_blob(name, tag)?;
        if blob.headers_encrypted {
            bail!(
                "registry served an encrypted image — pass the password via your local pull flow"
            );
        }
        parse_manifest(&blob, None)
    }

    /// Fetch an image's manifest without parsing the headers it carries.
    fn manifest_blob(&self, name: &str, tag: &str) -> Result<ManifestBlob> {
        let resp = self.get(&format!("images/{name}/tags/{tag}/manifest"))?;
        if let Some(ct) = resp.headers().get(reqwest::header::CONTENT_TYPE) {
            if ct.to_str().unwrap_or("") != MANIFEST_CONTENT_TYPE {
                warn!("unexpected manifest Content-Type: {:?}", ct);
            }
        }
        ManifestBlob::read_from(&mut resp.bytes()?.as_ref())
    }

    /// Open a streaming response over the cluster region. The returned
    /// `Response` implements `Read`. Pass an optional byte range to resume
    /// a partial download.
    pub fn stream_clusters(
        &self,
        name: &str,
        tag: &str,
        range: Option<(u64, u64)>,
    ) -> Result<Response> {
        let mut req = self
            .request(Method::GET, &format!("images/{name}/tags/{tag}/clusters"))?
            .timeout(Duration::from_secs(60 * 30));
        if let Some((start, end)) = range {
            req = req.header(reqwest::header::RANGE, format!("bytes={start}-{end}"));
        }
        check(req.send()?)
    }

    /// Fetch the PNG of an image's build VM's final screen, or `None` if the
    /// image has none.
    pub fn image_screenshot(&self, name: &str, tag: &str) -> Result<Option<Vec<u8>>> {
        let resp = self
            .request(Method::GET, &format!("images/{name}/tags/{tag}/screenshot"))?
            .send()?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(check(resp)?.bytes()?.to_vec()))
    }

    /// Upload a local `.gb` image. The caller provides an open file handle
    /// and its byte length; the request body is the file's contents
    /// verbatim.
    pub fn push_image(&self, name: &str, tag: &str, file: File, len: u64) -> Result<()> {
        self.put_sized(&format!("images/{name}/tags/{tag}"), file, len)?;
        Ok(())
    }

    /// Delete an image from the registry.
    pub fn delete_image(&self, name: &str, tag: &str) -> Result<()> {
        self.delete(&format!("images/{name}/tags/{tag}"))
    }

    /// Resolve an optional tag to a concrete one: a missing tag means the
    /// newest image with that name.
    pub fn resolve_tag(&self, name: &str, tag: Option<&str>) -> Result<String> {
        if let Some(tag) = tag {
            return Ok(tag.to_string());
        }
        self.list_images()?
            .into_iter()
            .filter(|e| e.name == name)
            .max_by_key(|e| e.timestamp)
            .map(|e| e.tag)
            .ok_or_else(|| anyhow::anyhow!("no image named '{name}' in the registry"))
    }

    // ── ISO library ─────────────────────────────────────────────────────

    pub fn list_isos(&self) -> Result<Vec<IsoEntry>> {
        Ok(self.get_json::<IsoListResponse>("isos")?.isos)
    }

    /// Look up an ISO in the library. The registry hashes it first if that
    /// hasn't been done yet, which can take a while for a big one.
    pub fn iso_info(&self, iso: &IsoRef) -> Result<IsoEntry> {
        let resp = self
            .request(Method::GET, &format!("isos/{}/tags/{}", iso.name, iso.tag))?
            .timeout(Duration::from_secs(60 * 30))
            .send()?;
        Ok(check(resp)?.json()?)
    }

    /// Whether the library has the given ISO.
    pub fn has_iso(&self, iso: &IsoRef) -> Result<bool> {
        Ok(self.list_isos()?.iter().any(|e| e.iso_ref() == *iso))
    }

    /// Upload `len` bytes of install media to the library. Unless `replace`
    /// is set, the registry refuses to overwrite an existing ISO.
    pub fn push_iso(
        &self,
        iso: &IsoRef,
        body: impl std::io::Read + Send + 'static,
        len: u64,
        replace: bool,
    ) -> Result<IsoEntry> {
        let mut path = format!("isos/{}/tags/{}", iso.name, iso.tag);
        if replace {
            path += "?replace=true";
        }
        Ok(self.put_sized(&path, body, len)?.json()?)
    }

    pub fn delete_iso(&self, iso: &IsoRef) -> Result<()> {
        self.delete(&format!("isos/{}/tags/{}", iso.name, iso.tag))
    }

    // ── Operating systems ───────────────────────────────────────────────

    pub fn list_os(&self) -> Result<Vec<OsEntry>> {
        Ok(self.get_json::<OsListResponse>("os")?.os)
    }

    pub fn os_config(&self, name: &str, request: &OsConfigRequest) -> Result<OsConfigResponse> {
        Ok(self
            .post(&format!("os/{name}/config"), request, None)?
            .json()?)
    }

    /// Fetch the config schema consumed by the LSP, as JSON.
    pub fn schema(&self) -> Result<String> {
        Ok(self.get("schema")?.text()?)
    }

    // ── Builds ──────────────────────────────────────────────────────────

    /// Start a build from a tar archive of the context directory.
    pub fn start_build(
        &self,
        name: Option<&str>,
        tag: Option<&str>,
        hold: bool,
        clean: bool,
        context: Vec<u8>,
    ) -> Result<BuildStatus> {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        if let Some(name) = name {
            query.append_pair("name", name);
        }
        if let Some(tag) = tag {
            query.append_pair("tag", tag);
        }
        if hold {
            query.append_pair("hold", "true");
        }
        if clean {
            query.append_pair("clean", "true");
        }
        let resp = self
            .request(Method::POST, &format!("builds?{}", query.finish()))?
            .header(reqwest::header::CONTENT_TYPE, "application/x-tar")
            .body(context)
            .send()?;
        Ok(check(resp)?.json()?)
    }

    pub fn list_builds(&self) -> Result<Vec<BuildStatus>> {
        Ok(self.get_json::<BuildListResponse>("builds")?.builds)
    }

    pub fn build_status(&self, id: &str) -> Result<BuildStatus> {
        self.get_json(&format!("builds/{id}"))
    }

    pub fn build_logs(&self, id: &str, offset: usize) -> Result<BuildLogResponse> {
        self.get_json(&format!("builds/{id}/logs?offset={offset}"))
    }

    pub fn abort_build(&self, id: &str) -> Result<()> {
        self.delete(&format!("builds/{id}"))
    }

    /// Capture the VM's screen, optionally trimmed to
    /// `(top, left, width, height)`.
    pub fn screenshot(&self, id: &str, rect: Option<(u16, u16, u16, u16)>) -> Result<Screenshot> {
        let mut path = format!("builds/{id}/screenshot");
        if let Some((top, left, width, height)) = rect {
            path += &format!("?rect={top},{left},{width},{height}");
        }
        let resp = self.get(&path)?;
        let header = |name: &str| -> String {
            resp.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string()
        };
        let hash = header(SCREEN_HASH_HEADER);
        let width = header(SCREEN_WIDTH_HEADER).parse().unwrap_or(0);
        let height = header(SCREEN_HEIGHT_HEADER).parse().unwrap_or(0);
        Ok(Screenshot {
            png: resp.bytes()?.to_vec(),
            hash,
            width,
            height,
        })
    }

    /// OCR the VM's screen.
    pub fn screen_text(&self, id: &str) -> Result<String> {
        Ok(self
            .get_json::<TextResponse>(&format!("builds/{id}/text"))?
            .text)
    }

    pub fn serial(&self, id: &str, offset: usize) -> Result<SerialResponse> {
        self.get_json(&format!("builds/{id}/serial?offset={offset}"))
    }

    /// Send interactive steps to a held build. Blocks until they finish.
    pub fn input(&self, id: &str, request: &InputRequest) -> Result<()> {
        // Waits can legitimately take a long time, so outlast them
        let waits = request.steps.len() as u64 * request.timeout.unwrap_or(120);
        self.post(
            &format!("builds/{id}/input"),
            request,
            Some(Duration::from_secs(waits + 60)),
        )?;
        Ok(())
    }

    pub fn checkpoint(&self, id: &str, name: &str) -> Result<()> {
        self.snapshot(id, "checkpoint", name)
    }

    pub fn restore(&self, id: &str, name: &str) -> Result<()> {
        self.snapshot(id, "restore", name)
    }

    fn snapshot(&self, id: &str, action: &str, name: &str) -> Result<()> {
        let request = CheckpointRequest {
            name: name.to_string(),
        };
        self.post(
            &format!("builds/{id}/{action}"),
            &request,
            Some(Duration::from_secs(60 * 10)),
        )?;
        Ok(())
    }

    pub fn history(&self, id: &str) -> Result<Vec<HistoryEntry>> {
        Ok(self
            .get_json::<HistoryResponse>(&format!("builds/{id}/history"))?
            .entries)
    }

    /// Resume a held build.
    pub fn continue_build(&self, id: &str, retry: bool) -> Result<()> {
        self.post(
            &format!("builds/{id}/continue"),
            &ContinueRequest { retry },
            None,
        )?;
        Ok(())
    }

    // ── Test VMs ────────────────────────────────────────────────────────

    pub fn list_vms(&self) -> Result<Vec<TestVmStatus>> {
        Ok(self.get_json::<TestVmListResponse>("vms")?.vms)
    }

    /// Boot an image from the library in a VM whose changes are discarded.
    pub fn start_vm(&self, name: &str, tag: &str) -> Result<TestVmStatus> {
        let request = StartTestVmRequest {
            name: name.to_string(),
            tag: tag.to_string(),
        };
        Ok(self.post("vms", &request, None)?.json()?)
    }

    pub fn stop_vm(&self, id: &str) -> Result<()> {
        self.delete(&format!("vms/{id}"))
    }

    /// Press a VM's reset or power button.
    pub fn vm_power(&self, id: &str, action: PowerAction) -> Result<()> {
        self.post(&format!("vms/{id}/power"), &PowerRequest { action }, None)?;
        Ok(())
    }

    /// A PNG of a VM's screen.
    pub fn vm_screenshot(&self, id: &str) -> Result<Vec<u8>> {
        Ok(self.get(&format!("vms/{id}/screenshot"))?.bytes()?.to_vec())
    }

    /// Open a VM's display: a WebSocket carrying its screen one way and
    /// keyboard and pointer input the other. Reads give up after
    /// `read_timeout`, so one thread can both read and write.
    #[cfg(feature = "ui")]
    pub fn open_display(
        &self,
        id: &str,
        read_timeout: Duration,
    ) -> Result<tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>>
    {
        use base64::Engine;
        use tungstenite::{client::IntoClientRequest, http::HeaderValue};

        let mut url = self.base.join(&format!("vms/{id}/display"))?;
        let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
        url.set_scheme(scheme)
            .map_err(|_| anyhow::anyhow!("can't make a WebSocket URL of {url}"))?;
        let host = url
            .host_str()
            .context("the registry URL has no host")?
            .to_string();
        let port = url
            .port_or_known_default()
            .context("the registry URL has no port")?;

        let mut request = url.as_str().into_client_request()?;
        request
            .headers_mut()
            .insert("User-Agent", HeaderValue::from_static(USER_AGENT));
        if let Some((user, password)) = &self.auth {
            let token =
                base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
            request.headers_mut().insert(
                "Authorization",
                HeaderValue::from_str(&format!("Basic {token}"))?,
            );
        }

        let stream = std::net::TcpStream::connect((host.as_str(), port))
            .with_context(|| format!("failed to connect to {host}:{port}"))?;
        stream.set_nodelay(true)?;
        // The handshake must not time out, so the timeout is set afterwards
        // through a handle on the same socket
        let control = stream.try_clone()?;
        let connector = tungstenite::Connector::Rustls(std::sync::Arc::new(build_tls_config()?));
        let (socket, _) =
            tungstenite::client_tls_with_config(request, stream, None, Some(connector))
                .map_err(|e| anyhow::anyhow!("failed to open the VM's display: {e}"))?;
        control.set_read_timeout(Some(read_timeout))?;
        Ok(socket)
    }

    /// Download an image and reconstruct a valid `.gb` file at `dest`.
    pub fn pull_to_file(&self, name: &str, tag: &str, dest: &std::path::Path) -> Result<()> {
        let blob = self.manifest_blob(name, tag)?;

        let mut out = File::create(dest)?;
        out.write_all(&blob.primary_bytes)?;
        out.write_all(&blob.protected_bytes)?;

        let mut cluster_resp = self.stream_clusters(name, tag, None)?;
        std::io::copy(&mut cluster_resp, &mut out)?;

        out.write_all(&blob.digest_table_bytes)?;
        out.write_all(&blob.directory_bytes)?;
        // The netboot section trails the directory in the original file, so
        // appending it here reproduces the offsets recorded in the header.
        if let Some(netboot) = &blob.netboot_bytes {
            out.write_all(netboot)?;
        }
        out.flush()?;
        drop(out);

        let _ = ImageHandle::open(dest)?;
        Ok(())
    }

    /// Stream an image directly to a target device or file by consuming
    /// each cluster as it arrives. Used by the UKI mode where no local
    /// staging is allowed.
    pub fn stream_write_to_dest<F: Fn(usize, Option<bool>)>(
        &self,
        name: &str,
        tag: &str,
        dest: &std::path::Path,
        progress: F,
    ) -> Result<(PrimaryHeader, ProtectedHeader, DigestTable)> {
        let (primary, protected, _dir, digest, cluster_start) = self.fetch_manifest(name, tag)?;
        let response = self.stream_clusters(name, tag, None)?;
        ImageHandle::stream_write(
            &primary,
            &protected,
            &digest,
            response,
            cluster_start,
            dest,
            progress,
        )?;
        Ok((primary, protected, digest))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_root_defaults_to_https() {
        let u = registry_root("example.com").unwrap();
        assert_eq!(u.scheme(), "https");
        assert_eq!(u.host_str(), Some("example.com"));
        assert!(u.path().ends_with("/v1/"));
    }

    #[test]
    fn registry_root_honors_explicit_scheme() {
        let u = registry_root("http://localhost:3000").unwrap();
        assert_eq!(u.scheme(), "http");
        assert_eq!(u.host_str(), Some("localhost"));
        assert_eq!(u.port(), Some(3000));

        let u = registry_root("https://my.lan:8443").unwrap();
        assert_eq!(u.scheme(), "https");
    }

    #[test]
    fn registry_root_rejects_garbage() {
        assert!(registry_root("").is_err());
    }

    #[test]
    fn addresses_leave_out_the_api_version() {
        let address = |a: &str| Client::new(a, None).unwrap().address();
        assert_eq!(address("example.com"), "https://example.com");
        assert_eq!(address("http://lan:3000/"), "http://lan:3000");
        assert_eq!(address("https://lan/goldboot"), "https://lan/goldboot");
    }
}
