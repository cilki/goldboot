//! End-to-end tests of the HTTP API as the `goldboot` client uses it: the
//! real server on a loopback port, driven through `goldboot::registry::Client`.
//! Nothing here needs QEMU; builds are only taken as far as they get without
//! a VM.

use anyhow::Result;
use goldboot::registry::{
    Client,
    protocol::{
        BuildRequest, BuildState, ErrorResponse, InputRequest, IsoRef, OsConfigRequest,
        OsConfigResponse, PromptAnswer, PromptQuestion, StartTestVmRequest, TestVmListResponse,
        VmStep,
    },
};
use goldboot_image::{
    ImageHandle,
    test_support::{build_synthetic_image, build_synthetic_image_with_screenshot},
};
use sha2::Digest;
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// Start a registry on a free port and return a client for it.
fn start_registry() -> Result<(TempDir, tokio::runtime::Runtime, Client)> {
    start_registry_with_url().map(|(dir, rt, client, _)| (dir, rt, client))
}

/// Start a registry and return a client for it along with its base URL.
fn start_registry_with_url() -> Result<(TempDir, tokio::runtime::Runtime, Client, String)> {
    // Per-build logs are collected by a tracing layer, which the binary
    // installs at startup. `try_init` would also forward `log` records to it,
    // and tests that log their first ones at the same time wait for each other
    // with `thread::park`. That can swallow the wakeup reqwest is about to
    // park for, and creating a client then never returns.
    use tracing_subscriber::layer::SubscriberExt;
    let _ = tracing::subscriber::set_global_default(
        tracing_subscriber::registry().with(goldboot_registry::builds::BuildLogLayer),
    );

    let dir = TempDir::new()?;
    let port = portpicker::pick_unused_port().expect("free tcp port");
    let args = goldboot_registry::cmd::start::StartArgs {
        bind: format!("127.0.0.1:{port}"),
        data_dir: dir.path().to_path_buf(),
        no_accel: true,
        ovmf_path: vec![],
        goldboot_efi: None,
        max_upload_size: 16 * 1024 * 1024,
        pxe: false,
        tftp_bind: "127.0.0.1:0".to_string(),
        nvme_bind: "127.0.0.1:0".parse()?,
        nvme_address: None,
        pxe_stub: vec![],
    };

    let rt = tokio::runtime::Runtime::new()?;
    rt.spawn(async move {
        if let Err(e) = goldboot_registry::cmd::start::run(args).await {
            eprintln!("server exited: {e:#}");
        }
    });

    let url = format!("http://127.0.0.1:{port}");
    let client = Client::new(&url, None)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while client.list_images().is_err() {
        assert!(Instant::now() < deadline, "server did not start");
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok((dir, rt, client, url))
}

/// The config of an Alpine image with the given install media.
fn alpine(name: &str, iso: &str) -> String {
    format!(
        r#"AlpineLinux(name: "{name}", users: [UnixUser(username: "root", password: Plaintext("root"))], iso: {iso})"#
    )
}

/// Archive a context directory holding a single config file.
fn context(file: &str, content: &str) -> Result<Vec<u8>> {
    let mut archive = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(content.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    archive.append_data(&mut header, file, content.as_bytes())?;
    Ok(archive.into_inner()?)
}

#[test]
fn os_types_configure_over_http() -> Result<()> {
    let (_dir, _rt, client) = start_registry()?;

    let os = client.list_os()?;
    let alpine = os
        .iter()
        .find(|o| o.name == "AlpineLinux")
        .expect("AlpineLinux is registered");
    assert!(alpine.alloy);
    assert!(!alpine.architectures.is_empty());

    // The default config needs no answers, only the name of its image
    let named = |prompt: bool, answers: Vec<PromptAnswer>| OsConfigRequest {
        name: "image".into(),
        arch: None,
        prompt,
        answers,
    };
    let OsConfigResponse::Config { ron } =
        client.os_config("AlpineLinux", &named(false, vec![]))?
    else {
        panic!("expected a config");
    };
    assert!(ron.starts_with("AlpineLinux("));
    assert!(ron.contains(r#"name: "image""#), "{ron}");
    assert!(
        client
            .os_config("AlpineLinux", &OsConfigRequest::default())
            .is_err()
    );

    // Prompting hands back one question at a time
    let mut answers = Vec::new();
    let OsConfigResponse::Question { question, .. } =
        client.os_config("AlpineLinux", &named(true, answers.clone()))?
    else {
        panic!("expected a question");
    };
    assert!(matches!(question, PromptQuestion::Input { .. }));

    // ... and the next request, carrying the answer, moves on to another
    answers.push(PromptAnswer::Text("16G".into()));
    let OsConfigResponse::Question { question: next, .. } =
        client.os_config("AlpineLinux", &named(true, answers))?
    else {
        panic!("expected a second question");
    };
    assert_ne!(question, next);

    assert!(
        client
            .os_config("NotAnOs", &OsConfigRequest::default())
            .is_err()
    );

    serde_json::from_str::<serde_json::Value>(&client.schema()?)?;
    Ok(())
}

#[test]
fn builds_are_started_and_observed_over_http() -> Result<()> {
    let (dir, _rt, client) = start_registry()?;

    // A context without a config is refused, with the reason
    let error = client
        .start_build(&BuildRequest::default(), context("README", "hi")?)
        .unwrap_err()
        .to_string();
    assert!(error.contains("goldboot.ron"), "{error}");

    // So is garbage that isn't an archive
    assert!(
        client
            .start_build(
                &BuildRequest {
                    name: Some("image".into()),
                    ..Default::default()
                },
                b"not a tar".to_vec()
            )
            .is_err()
    );
    assert!(client.list_builds()?.is_empty());

    // A config named after its image is no longer one
    let unreachable = r#"Iso(url: "file:///nonexistent.iso", checksum: None)"#;
    let image = alpine("image", unreachable);
    let error = client
        .start_build(
            &BuildRequest::default(),
            context("image.goldboot.ron", &image)?,
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains("no goldboot.ron"), "{error}");

    // Nor is there a build for an image the config doesn't define
    let config = format!("[{image}, {}]", alpine("other", unreachable));
    let error = client
        .start_build(
            &BuildRequest {
                name: Some("missing".into()),
                ..Default::default()
            },
            context("goldboot.ron", &config)?,
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains("it defines: image, other"), "{error}");
    assert!(client.list_builds()?.is_empty());

    // These builds fail before they get as far as a VM: the ISO is
    // unreachable. Only the image asked for is built.
    let builds = client.start_build(
        &BuildRequest {
            name: Some("image".into()),
            tag: Some("v1".into()),
            hold: true,
            ..Default::default()
        },
        context("goldboot.ron", &config)?,
    )?;
    let [build] = builds.as_slice() else {
        panic!("expected one build, got {}", builds.len());
    };
    assert_eq!(build.name, "image");
    assert_eq!(build.tag, "v1");

    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        let status = client.build_status(&build.id)?;
        if status.state != BuildState::Running {
            break status;
        }
        assert!(Instant::now() < deadline, "build did not finish");
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(status.state, BuildState::Failed);
    assert!(status.error.is_some());
    assert!(status.vm.is_none());
    assert!(status.cpu_usage.is_none());

    let logs = client.build_logs(&build.id, 0)?;
    assert!(logs.lines.iter().any(|l| l.contains("Starting build")));
    assert!(client.build_logs(&build.id, logs.next)?.lines.is_empty());

    // A finished build accepts no input and has no screen to show
    let error = client
        .input(
            &build.id,
            &InputRequest {
                steps: vec![VmStep::Enter(None)],
                timeout: None,
            },
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains("not held"), "{error}");
    assert!(client.continue_build(&build.id, false).is_err());
    assert!(client.checkpoint(&build.id, "boot").is_err());
    assert!(client.screenshot(&build.id, None).is_err());
    assert!(client.abort_build(&build.id).is_err());
    assert!(client.history(&build.id)?.is_empty());
    assert_eq!(client.serial(&build.id, 0)?.text, "");

    assert_eq!(client.list_builds()?.len(), 1);
    assert!(client.build_status("missing").is_err());

    // Without a name, every image of the config gets a build
    let builds = client.start_build(
        &BuildRequest {
            tag: Some("v2".into()),
            ..Default::default()
        },
        context("goldboot.ron", &config)?,
    )?;
    let names: Vec<&str> = builds.iter().map(|b| b.name.as_str()).collect();
    assert_eq!(names, ["image", "other"]);
    assert_ne!(builds[0].id, builds[1].id);
    for build in &builds {
        assert_eq!(build.tag, "v2");
        assert_eq!(
            finished_build(&client, &build.id)?.state,
            BuildState::Failed
        );
    }
    assert_eq!(client.list_builds()?.len(), 3);

    // The config may be any file of the context, when the registry is told
    // which
    let nested = context("hosts/one/image.ron", &image)?;
    let error = client
        .start_build(&BuildRequest::default(), nested.clone())
        .unwrap_err()
        .to_string();
    assert!(error.contains("no goldboot.ron"), "{error}");
    let builds = client.start_build(
        &BuildRequest {
            tag: Some("v3".into()),
            config: Some("hosts/one/image.ron".into()),
            ..Default::default()
        },
        nested,
    )?;
    assert_eq!(builds.len(), 1);
    assert_eq!(
        finished_build(&client, &builds[0].id)?.state,
        BuildState::Failed
    );

    // Nothing was stored, and the build's scratch files are gone
    assert!(client.list_images()?.is_empty());
    assert_eq!(
        std::fs::read_dir(dir.path().join(".build/contexts"))?.count(),
        0
    );
    Ok(())
}

#[test]
fn images_are_listed_verified_and_deleted_over_http() -> Result<()> {
    let (dir, _rt, client) = start_registry()?;

    let image_dir = dir.path().join("img");
    std::fs::create_dir_all(&image_dir)?;
    let blocks = vec![vec![0x42u8; 4096], vec![0x17u8; 4096]];
    let stored = image_dir.join("v1.gb");
    build_synthetic_image_with_screenshot(&stored, &blocks, 4096, None, None, Some(b"png"))?;

    let images = client.list_images()?;
    assert_eq!(images.len(), 1);
    assert_eq!(
        (images[0].name.as_str(), images[0].tag.as_str()),
        ("img", "v1")
    );
    assert_eq!(client.resolve_tag("img", None)?, "v1");
    assert!(client.resolve_tag("other", None).is_err());

    // Pulling copies the image file whole, the sections after the directory
    // included
    let pulled = dir.path().join("pulled.gb");
    client.pull_to_file("img", "v1", &pulled)?;
    assert_eq!(std::fs::read(&pulled)?, std::fs::read(&stored)?);
    assert_eq!(
        ImageHandle::open(&pulled)?.read_screenshot()?,
        Some(b"png".to_vec())
    );
    assert!(client.pull_to_file("img", "v2", &pulled).is_err());

    // Deploy the image to a file by streaming it, then check for drift using
    // only the manifest
    let deployed = dir.path().join("disk.raw");
    let manifest = client.fetch_manifest("img", "v1")?;
    client.stream_write("img", "v1", &manifest, &deployed, |_, _| {})?;
    assert_eq!(std::fs::read(&deployed)?, blocks.concat());

    // The registry only serves ranges of the clusters, in order
    let (start, end) = manifest.cluster_region;
    let image = std::fs::read(&stored)?;
    let fetch = |ranges: Vec<std::ops::Range<u64>>| -> Result<Vec<u8>> {
        Ok(client
            .stream_clusters("img", "v1", ranges)?
            .bytes()?
            .to_vec())
    };
    assert_eq!(
        fetch(vec![start..start + 3, end - 5..end])?,
        [
            &image[start as usize..start as usize + 3],
            &image[end as usize - 5..end as usize]
        ]
        .concat()
    );
    for refused in [
        vec![0..start + 1],
        vec![start..end + 1],
        vec![start + 4..end, start..start + 4],
    ] {
        let error = fetch(refused).unwrap_err().to_string();
        assert!(error.contains("400"), "{error}");
    }

    let mismatches = std::cell::Cell::new(0);
    let count = |_, matched: Option<bool>| {
        if matched == Some(false) {
            mismatches.set(mismatches.get() + 1);
        }
    };
    manifest.verify(&deployed, count)?;
    assert_eq!(mismatches.get(), 0);

    let mut drifted = blocks.concat();
    drifted[5000] ^= 0xff;
    std::fs::write(&deployed, drifted)?;
    manifest.verify(&deployed, count)?;
    assert_eq!(mismatches.get(), 1);

    client.delete_image("img", "v1")?;
    assert!(client.delete_image("img", "v1").is_err());
    let error = client.fetch_manifest("img", "v1").unwrap_err().to_string();
    assert!(error.contains("no image img:v1"), "{error}");
    assert!(client.list_images()?.is_empty());
    Ok(())
}

/// Wait for a build to stop running.
fn finished_build(client: &Client, id: &str) -> Result<goldboot::registry::protocol::BuildStatus> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let status = client.build_status(id)?;
        if status.state != BuildState::Running {
            return Ok(status);
        }
        assert!(Instant::now() < deadline, "build did not finish");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn isos_are_pushed_listed_and_deleted_over_http() -> Result<()> {
    let (dir, _rt, client) = start_registry()?;
    let iso = IsoRef::parse("windows-11:24h2-amd64")?;
    let media = vec![0x5au8; 3 * 1024 * 1024];
    let sha256 = hex::encode(sha2::Sha256::digest(&media));

    assert!(client.list_isos()?.is_empty());
    assert!(!client.has_iso(&iso)?);

    let entry = client.push_iso(
        &iso,
        std::io::Cursor::new(media.clone()),
        media.len() as u64,
        false,
    )?;
    assert_eq!(entry.iso_ref(), iso);
    assert_eq!(entry.size, media.len() as u64);
    assert_eq!(entry.sha256.as_deref(), Some(sha256.as_str()));
    assert_eq!(
        std::fs::read(dir.path().join(".iso/windows-11/24h2-amd64.iso"))?,
        media
    );

    assert_eq!(client.list_isos()?, vec![entry.clone()]);
    assert!(client.has_iso(&iso)?);
    assert_eq!(client.iso_info(&iso)?, entry);
    // The library stays out of the image listing
    assert!(client.list_images()?.is_empty());

    // An existing tag is only replaced when asked to
    let error = client
        .push_iso(&iso, std::io::Cursor::new(b"other".to_vec()), 5, false)
        .unwrap_err()
        .to_string();
    assert!(error.contains("409"), "{error}");
    let replaced = client.push_iso(&iso, std::io::Cursor::new(b"other".to_vec()), 5, true)?;
    assert_eq!(replaced.size, 5);
    assert_eq!(client.list_isos()?, vec![replaced]);

    client.delete_iso(&iso)?;
    let error = client.delete_iso(&iso).unwrap_err().to_string();
    assert!(error.contains("no ISO windows-11:24h2-amd64"), "{error}");
    assert!(client.iso_info(&iso).is_err());
    assert!(client.list_isos()?.is_empty());
    Ok(())
}

#[test]
fn builds_look_up_registry_isos() -> Result<()> {
    let (_dir, _rt, client) = start_registry()?;

    // A missing ISO fails the build with a hint on how to provide it
    let builds = client.start_build(
        &BuildRequest {
            tag: Some("v1".into()),
            ..Default::default()
        },
        context(
            "goldboot.ron",
            &alpine(
                "image",
                r#"Iso(url: "registry:alpine:missing", checksum: None)"#,
            ),
        )?,
    )?;
    let status = finished_build(&client, &builds[0].id)?;
    assert_eq!(status.state, BuildState::Failed);
    let error = status.error.unwrap_or_default();
    assert!(error.contains("goldboot iso push"), "{error}");

    // So does a checksum that doesn't match what was uploaded
    let iso = IsoRef::parse("alpine:v1")?;
    client.push_iso(&iso, std::io::Cursor::new(b"media".to_vec()), 5, false)?;
    let builds = client.start_build(
        &BuildRequest {
            tag: Some("v2".into()),
            ..Default::default()
        },
        context(
            "goldboot.ron",
            &alpine(
                "image",
                r#"Iso(url: "registry:alpine:v1", checksum: Some("sha256:00"))"#,
            ),
        )?,
    )?;
    let status = finished_build(&client, &builds[0].id)?;
    assert_eq!(status.state, BuildState::Failed);
    let error = status.error.unwrap_or_default();
    assert!(error.contains("Hash mismatch for ISO alpine:v1"), "{error}");
    Ok(())
}

#[test]
fn image_screenshots_and_os_types_are_served() -> Result<()> {
    let (dir, _rt, client) = start_registry()?;

    let image_dir = dir.path().join("img");
    std::fs::create_dir_all(&image_dir)?;
    let blocks = vec![vec![0x42u8; 4096]];
    let png = b"\x89PNG-screenshot".to_vec();
    build_synthetic_image_with_screenshot(
        &image_dir.join("shot.gb"),
        &blocks,
        4096,
        None,
        None,
        Some(&png),
    )?;
    build_synthetic_image(&image_dir.join("plain.gb"), &blocks, 4096, None, None)?;

    let images = client.list_images()?;
    let entry = |tag: &str| images.iter().find(|i| i.tag == tag).unwrap();
    assert!(entry("shot").has_screenshot);
    assert!(!entry("plain").has_screenshot);
    assert_eq!(entry("plain").os, vec!["test".to_string()]);

    assert_eq!(client.image_screenshot("img", "shot")?, Some(png));
    assert_eq!(client.image_screenshot("img", "plain")?, None);
    assert_eq!(client.image_screenshot("img", "missing")?, None);
    Ok(())
}

#[test]
fn test_vms_refuse_images_they_cannot_boot() -> Result<()> {
    let (dir, _rt, _client, url) = start_registry_with_url()?;
    let http = reqwest::blocking::Client::new();
    let start = |name: &str, tag: &str| {
        http.post(format!("{url}/v1/vms"))
            .json(&StartTestVmRequest {
                name: name.into(),
                tag: tag.into(),
            })
            .send()
    };

    let missing = start("img", "v1")?;
    assert_eq!(missing.status(), 404);
    let message = missing.json::<ErrorResponse>()?.message;
    assert!(message.contains("no image img:v1"), "{message}");
    assert_eq!(start("..", "v1")?.status(), 400);

    let image_dir = dir.path().join("img");
    std::fs::create_dir_all(&image_dir)?;
    build_synthetic_image(
        &image_dir.join("v1.gb"),
        &[vec![1u8; 4096]],
        4096,
        Some("secret"),
        None,
    )?;
    let encrypted = start("img", "v1")?;
    assert_eq!(encrypted.status(), 400);
    let message = encrypted.json::<ErrorResponse>()?.message;
    assert!(message.contains("encrypted"), "{message}");

    let vms: TestVmListResponse = http.get(format!("{url}/v1/vms")).send()?.json()?;
    assert!(vms.vms.is_empty());
    for path in ["", "/screenshot", "/display"] {
        assert_eq!(
            http.get(format!("{url}/v1/vms/missing{path}"))
                .send()?
                .status(),
            404,
            "{path}"
        );
    }
    assert_eq!(
        http.delete(format!("{url}/v1/vms/missing"))
            .send()?
            .status(),
        404
    );
    Ok(())
}

#[test]
fn images_are_pushed_over_http() -> Result<()> {
    let (dir, _rt, client, url) = start_registry_with_url()?;
    let uploads = TempDir::new()?;

    let image = uploads.path().join("image.gb");
    build_synthetic_image(&image, &[vec![0x42u8; 4096]], 4096, None, None)?;
    let len = image.metadata()?.len();
    let push = |name: &str, tag: &str, path: &std::path::Path| {
        let file = std::fs::File::open(path)?;
        let len = file.metadata()?.len();
        client.push_image(name, tag, file, len)
    };

    // The fixture's header names it synthetic:test
    push("synthetic", "test", &image)?;
    assert_eq!(
        std::fs::read(dir.path().join("synthetic/test.gb"))?,
        std::fs::read(&image)?
    );
    let stored = |client: &Client| -> Result<Vec<String>> {
        Ok(client
            .list_images()?
            .iter()
            .map(|i| format!("{}:{}", i.name, i.tag))
            .collect())
    };
    assert_eq!(stored(&client)?, ["synthetic:test"]);

    // An image is only stored under the name and tag its header carries
    let error = push("other", "test", &image).unwrap_err().to_string();
    assert!(error.contains("400"), "{error}");
    let error = push("synthetic", "v2", &image).unwrap_err().to_string();
    assert!(error.contains("400"), "{error}");

    // ... and only if it is an image at all
    let garbage = uploads.path().join("garbage.gb");
    std::fs::write(&garbage, vec![0x5au8; 64 * 1024])?;
    let error = push("synthetic", "test", &garbage).unwrap_err().to_string();
    assert!(error.contains("400"), "{error}");

    // An upload over --max-upload-size is refused, whether it says how big
    // it is up front or not. The registry may hang up before the client is
    // done sending, so the client doesn't always get to see the status.
    let oversized = uploads.path().join("oversized.gb");
    std::fs::write(&oversized, vec![0u8; 17 * 1024 * 1024])?;
    assert!(push("synthetic", "test", &oversized).is_err());
    let chunked = reqwest::blocking::Client::new()
        .put(format!("{url}/v1/images/synthetic/tags/test"))
        .body(reqwest::blocking::Body::new(std::fs::File::open(
            &oversized,
        )?))
        .send();
    assert!(!chunked.is_ok_and(|resp| resp.status().is_success()));

    // None of that replaced the image or left anything behind
    assert_eq!(stored(&client)?, ["synthetic:test"]);
    assert_eq!(
        std::fs::metadata(dir.path().join("synthetic/test.gb"))?.len(),
        len
    );
    assert!(!dir.path().join("other").exists());
    assert_eq!(std::fs::read_dir(dir.path().join("synthetic"))?.count(), 1);
    Ok(())
}
