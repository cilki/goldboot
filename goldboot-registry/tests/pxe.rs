//! End-to-end PXE tests: fixture images with netboot sections, UKI
//! assembly through `PxeState`, and the `/v1/pxe` HTTP API.

use anyhow::Result;
use goldboot::registry::protocol::{PxeMappingEntry, PxeMappingListResponse, PxeMappingRequest};
use goldboot_image::{NetbootAssets, test_support::build_synthetic_image};
use goldboot_registry::{
    pxe::{PxeError, PxeState},
    storage::Storage,
};
use object::read::pe::PeFile64;
use object::{Object, ObjectSection};
use std::{sync::Arc, time::Duration};
use tempfile::TempDir;

fn write_u16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn write_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

/// Minimal PE32+ stub with padded headers, mirroring a real sd-stub's
/// shape. (Duplicated from the uki module's unit tests — integration
/// tests can't reach `#[cfg(test)]` items.)
fn synthetic_stub() -> Vec<u8> {
    let size_of_headers = 0x400u32;
    let e_lfanew = 0x40u32;
    let coff = e_lfanew as usize + 4;
    let optional = coff + 20;
    let optional_size = 240u16;
    let section_table = optional + optional_size as usize;

    let mut stub = vec![0u8; size_of_headers as usize];
    stub[0] = b'M';
    stub[1] = b'Z';
    write_u32(&mut stub, 0x3c, e_lfanew);
    stub[e_lfanew as usize..e_lfanew as usize + 4].copy_from_slice(b"PE\0\0");
    write_u16(&mut stub, coff, 0x8664);
    write_u16(&mut stub, coff + 2, 1);
    write_u16(&mut stub, coff + 16, optional_size);
    write_u16(&mut stub, coff + 18, 0x0022);
    write_u16(&mut stub, optional, 0x20b);
    write_u32(&mut stub, optional + 16, 0x1000);
    write_u32(&mut stub, optional + 32, 0x1000);
    write_u32(&mut stub, optional + 36, 0x200);
    write_u32(&mut stub, optional + 56, 0x2000);
    write_u32(&mut stub, optional + 60, size_of_headers);
    write_u16(&mut stub, optional + 68, 10);
    write_u32(&mut stub, optional + 108, 16);
    stub[section_table..section_table + 5].copy_from_slice(b".text");
    write_u32(&mut stub, section_table + 8, 0x10);
    write_u32(&mut stub, section_table + 12, 0x1000);
    write_u32(&mut stub, section_table + 16, 0x200);
    write_u32(&mut stub, section_table + 20, size_of_headers);
    write_u32(&mut stub, section_table + 36, 0x6000_0020);
    stub.extend_from_slice(&[0xCCu8; 0x200]);
    stub
}

fn sample_assets() -> NetbootAssets {
    NetbootAssets {
        kernel: b"FAKE-KERNEL".repeat(500),
        initrd: b"FAKE-INITRD".repeat(800),
        cmdline: "root=UUID=abcd rw quiet".to_string(),
    }
}

/// Set up a data dir holding one image (with the given netboot payload and
/// password) and a PxeState with a synthetic amd64 stub.
fn setup(
    netboot: Option<&NetbootAssets>,
    password: Option<&str>,
) -> Result<(TempDir, Arc<PxeState>)> {
    let dir = TempDir::new()?;
    let image_dir = dir.path().join("img");
    std::fs::create_dir_all(&image_dir)?;
    let blocks = vec![vec![0x42u8; 4096]];
    build_synthetic_image(&image_dir.join("v1.gb"), &blocks, 4096, password, netboot)?;

    let stub_path = dir.path().join("stub.efi");
    std::fs::write(&stub_path, synthetic_stub())?;

    let storage = Arc::new(Storage::new(dir.path())?);
    let state = Arc::new(PxeState::new(
        storage,
        dir.path(),
        vec![(goldboot_image::ImageArch::Amd64, stub_path)],
    )?);
    Ok((dir, state))
}

const MAC: &str = "aa-bb-cc-dd-ee-ff";

fn map(state: &PxeState, cmdline: Option<&str>) {
    state
        .mappings
        .put(PxeMappingEntry {
            mac: MAC.to_string(),
            name: "img".to_string(),
            tag: "v1".to_string(),
            cmdline: cmdline.map(str::to_string),
        })
        .unwrap();
}

fn section_data<'a>(pe: &'a PeFile64<'a, &'a [u8]>, name: &str) -> Vec<u8> {
    let section = pe
        .section_by_name(name)
        .unwrap_or_else(|| panic!("missing section {name}"));
    let data = section.data().unwrap();
    data[..section.size() as usize].to_vec()
}

#[test]
fn uki_for_mac_assembles_from_netboot_section() -> Result<()> {
    let assets = sample_assets();
    let (dir, state) = setup(Some(&assets), None)?;
    map(&state, None);

    let uki = state.uki_for_mac(MAC).unwrap();
    let pe = PeFile64::parse(uki.as_slice()).expect("UKI parses as PE32+");
    assert_eq!(section_data(&pe, ".linux"), assets.kernel);
    assert_eq!(section_data(&pe, ".initrd"), assets.initrd);
    assert_eq!(section_data(&pe, ".cmdline"), assets.cmdline.as_bytes());
    let osrel = String::from_utf8(section_data(&pe, ".osrel"))?;
    assert!(osrel.contains("img"), "osrel should mention image name: {osrel}");

    // Second call is served from the cache and is identical
    let cached = state.uki_for_mac(MAC).unwrap();
    assert_eq!(*cached, *uki);
    let cache_dir = dir.path().join(".pxe").join("cache");
    assert_eq!(std::fs::read_dir(&cache_dir)?.count(), 1);
    Ok(())
}

#[test]
fn cmdline_override_wins_and_gets_its_own_cache_entry() -> Result<()> {
    let assets = sample_assets();
    let (dir, state) = setup(Some(&assets), None)?;

    map(&state, None);
    let default = state.uki_for_mac(MAC).unwrap();

    map(&state, Some("root=/dev/nvme0n1p2 single"));
    let overridden = state.uki_for_mac(MAC).unwrap();

    let pe = PeFile64::parse(overridden.as_slice()).unwrap();
    assert_eq!(
        section_data(&pe, ".cmdline"),
        b"root=/dev/nvme0n1p2 single"
    );
    assert_ne!(*default, *overridden);
    let cache_dir = dir.path().join(".pxe").join("cache");
    assert_eq!(std::fs::read_dir(&cache_dir)?.count(), 2);
    Ok(())
}

#[test]
fn image_without_netboot_section_is_rejected() -> Result<()> {
    let (_dir, state) = setup(None, None)?;
    map(&state, None);
    match state.uki_for_mac(MAC) {
        Err(PxeError::NoNetboot(msg)) => assert!(msg.contains("img:v1")),
        other => panic!("expected NoNetboot, got {other:?}"),
    }
    Ok(())
}

#[test]
fn encrypted_image_is_rejected() -> Result<()> {
    let assets = sample_assets();
    // netboot payload is skipped for encrypted images at build time, but
    // the encryption check must fire first regardless
    let (_dir, state) = setup(Some(&assets), Some("secret"))?;
    map(&state, None);
    match state.uki_for_mac(MAC) {
        Err(PxeError::Encrypted(msg)) => assert!(msg.contains("img:v1")),
        other => panic!("expected Encrypted, got {other:?}"),
    }
    Ok(())
}

#[test]
fn unmapped_and_missing_images_are_not_found() -> Result<()> {
    let assets = sample_assets();
    let (_dir, state) = setup(Some(&assets), None)?;

    assert!(matches!(
        state.uki_for_mac(MAC),
        Err(PxeError::NoMapping(_))
    ));

    state
        .mappings
        .put(PxeMappingEntry {
            mac: MAC.to_string(),
            name: "nonexistent".to_string(),
            tag: "v1".to_string(),
            cmdline: None,
        })
        .unwrap();
    assert!(matches!(
        state.uki_for_mac(MAC),
        Err(PxeError::ImageNotFound(_))
    ));
    Ok(())
}

#[test]
fn http_pxe_api_end_to_end() -> Result<()> {
    let assets = sample_assets();
    let dir = TempDir::new()?;
    let image_dir = dir.path().join("img");
    std::fs::create_dir_all(&image_dir)?;
    build_synthetic_image(
        &image_dir.join("v1.gb"),
        &[vec![0x42u8; 4096]],
        4096,
        None,
        Some(&assets),
    )?;
    let stub_path = dir.path().join("stub.efi");
    std::fs::write(&stub_path, synthetic_stub())?;

    let http_port = portpicker::pick_unused_port().expect("free tcp port");
    let tftp_port = portpicker::pick_unused_port().expect("free udp port");
    let args = goldboot_registry::cmd::start::StartArgs {
        bind: format!("127.0.0.1:{http_port}"),
        data_dir: dir.path().to_path_buf(),
        no_accel: false,
        ovmf_path: vec![],
        goldboot_efi: None,
        max_upload_size: 1024 * 1024,
        pxe: true,
        tftp_bind: format!("127.0.0.1:{tftp_port}"),
        pxe_stub: vec![stub_path.to_string_lossy().into_owned()],
        web_dir: None,
    };

    let rt = tokio::runtime::Runtime::new()?;
    rt.spawn(async move {
        if let Err(e) = goldboot_registry::cmd::start::run(args).await {
            eprintln!("server exited: {e:#}");
        }
    });

    let base = format!("http://127.0.0.1:{http_port}/v1");
    let client = reqwest::blocking::Client::new();

    // Wait for the server to come up
    let mut up = false;
    for _ in 0..50 {
        if client.get(format!("{base}/pxe")).send().is_ok() {
            up = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(up, "server did not start");

    // PUT with a colon-separated MAC; stored normalized
    let resp = client
        .put(format!("{base}/pxe/AA:BB:CC:DD:EE:FF"))
        .json(&PxeMappingRequest {
            name: "img".to_string(),
            tag: "v1".to_string(),
            cmdline: None,
        })
        .send()?;
    assert_eq!(resp.status(), 201);

    let list: PxeMappingListResponse = client.get(format!("{base}/pxe")).send()?.json()?;
    assert_eq!(list.mappings.len(), 1);
    assert_eq!(list.mappings[0].mac, MAC);

    // Fetch the UKI over HTTP and verify the payload
    let resp = client.get(format!("{base}/pxe/{MAC}/uki")).send()?;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()["content-type"].to_str().unwrap(),
        "application/efi-image"
    );
    let uki = resp.bytes()?.to_vec();
    let pe = PeFile64::parse(uki.as_slice()).expect("UKI parses as PE32+");
    assert_eq!(section_data(&pe, ".linux"), assets.kernel);

    // Unknown MAC → 404 with an error body
    let resp = client
        .get(format!("{base}/pxe/11-22-33-44-55-66/uki"))
        .send()?;
    assert_eq!(resp.status(), 404);

    // Invalid MAC → 400
    let resp = client.get(format!("{base}/pxe/not-a-mac")).send()?;
    assert_eq!(resp.status(), 400);

    // DELETE then GET → 404
    let resp = client.delete(format!("{base}/pxe/{MAC}")).send()?;
    assert_eq!(resp.status(), 204);
    let resp = client.get(format!("{base}/pxe/{MAC}")).send()?;
    assert_eq!(resp.status(), 404);
    Ok(())
}
