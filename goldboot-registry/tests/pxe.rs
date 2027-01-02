//! End-to-end PXE tests: fixture images with netboot sections, UKI
//! assembly through `PxeState`, and the `/v1/pxe` HTTP API.

use anyhow::Result;
use goldboot::registry::protocol::{ImageListResponse, PxeResponse};
use goldboot_image::{NetbootAssets, mac::MacAddress, test_support::build_synthetic_image};
use goldboot_registry::{
    pxe::{
        PxeError, PxeState, RootAddress, nvme,
        uki::{UkiSections, assemble_uki},
    },
    storage::Storage,
};
use object::{Object, ObjectSection, pe, pod, read::pe::PeFile64};
use std::{
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, TcpStream},
    sync::Arc,
    time::Duration,
};
use tempfile::TempDir;

/// Minimal PE32+ stub, mirroring a real sd-stub's shape: one `.text` section,
/// and `size_of_headers` bytes of headers, padded if that's more than needed.
fn synthetic_stub(size_of_headers: u32) -> Vec<u8> {
    let mut stub = vec![0; size_of_headers as usize];
    let (dos, rest) = pod::from_bytes_mut::<pe::ImageDosHeader>(&mut stub).unwrap();
    dos.e_magic = pe::IMAGE_DOS_SIGNATURE.into();
    dos.e_lfanew = (size_of::<pe::ImageDosHeader>() as u32).into();

    let (nt, rest) = pod::from_bytes_mut::<pe::ImageNtHeaders64>(rest).unwrap();
    nt.signature = pe::IMAGE_NT_SIGNATURE.into();
    nt.file_header.machine = pe::IMAGE_FILE_MACHINE_AMD64.into();
    nt.file_header.number_of_sections = 1.into();
    let directories = 16 * size_of::<pe::ImageDataDirectory>();
    nt.file_header.size_of_optional_header =
        ((size_of::<pe::ImageOptionalHeader64>() + directories) as u16).into();
    nt.optional_header.magic = pe::IMAGE_NT_OPTIONAL_HDR64_MAGIC.into();
    nt.optional_header.section_alignment = 0x1000.into();
    nt.optional_header.file_alignment = 0x200.into();
    nt.optional_header.size_of_image = 0x2000.into();
    nt.optional_header.size_of_headers = size_of_headers.into();
    nt.optional_header.number_of_rva_and_sizes = 16.into();

    let (text, _) =
        pod::from_bytes_mut::<pe::ImageSectionHeader>(&mut rest[directories..]).unwrap();
    text.name = *b".text\0\0\0";
    text.virtual_size = 0x10.into();
    text.virtual_address = 0x1000.into();
    text.size_of_raw_data = 0x200.into();
    text.pointer_to_raw_data = size_of_headers.into();

    stub.extend([0xCC; 0x200]);
    stub
}

fn sample_assets() -> NetbootAssets {
    NetbootAssets {
        kernel: b"FAKE-KERNEL".repeat(500),
        initrd: b"FAKE-INITRD".repeat(800),
        cmdline: "rw quiet".to_string(),
        macs: vec!["aa:bb:cc:*".parse().unwrap()],
    }
}

/// Set up a data dir holding one image (with the given netboot payload) and a
/// PxeState with a synthetic amd64 stub.
fn setup(netboot: Option<&NetbootAssets>) -> Result<(TempDir, Arc<PxeState>)> {
    let dir = TempDir::new()?;
    let image_dir = dir.path().join("img");
    std::fs::create_dir_all(&image_dir)?;
    let blocks = vec![vec![0x42u8; 4096]];
    build_synthetic_image(&image_dir.join("v1.gb"), &blocks, 4096, None, netboot)?;

    let stub_path = dir.path().join("stub.efi");
    std::fs::write(&stub_path, synthetic_stub(0x400))?;

    let storage = Arc::new(Storage::new(dir.path())?);
    let state = Arc::new(PxeState::new(
        storage,
        vec![(goldboot_image::ImageArch::Amd64, stub_path)],
        RootAddress::Port(4420),
    )?);
    Ok((dir, state))
}

const MAC: MacAddress = MacAddress([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]);
const CLIENT: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

/// The content ID of the image made by [`setup`].
fn content_id(dir: &TempDir) -> String {
    goldboot_image::ImageHandle::open(dir.path().join("img/v1.gb"))
        .unwrap()
        .id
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
    let (dir, state) = setup(Some(&assets))?;

    let uki = state.uki_for_mac(MAC, CLIENT).unwrap();
    let pe = PeFile64::parse(uki.as_slice()).expect("UKI parses as PE32+");
    assert_eq!(section_data(&pe, ".linux"), assets.kernel);
    assert_eq!(section_data(&pe, ".initrd"), assets.initrd);
    // Whichever of the registry's addresses the client reaches
    let id = content_id(&dir);
    assert_eq!(
        String::from_utf8(section_data(&pe, ".cmdline"))?,
        format!("rw quiet goldboot.root=127.0.0.1:4420/{id} goldboot.mac={MAC}")
    );
    let osrel = String::from_utf8(section_data(&pe, ".osrel"))?;
    assert!(
        osrel.contains("img"),
        "osrel should mention image name: {osrel}"
    );
    Ok(())
}

const SECTIONS: UkiSections = UkiSections {
    osrel: b"NAME=test\n",
    cmdline: b"root=UUID=42 rw",
    initrd: &[0xAB; 5000],
    linux: &[0xCD; 9000],
};

/// Sections have ascending, non-overlapping virtual addresses and SizeOfImage
/// covers the last one.
#[test]
fn uki_sections_are_laid_out_in_order() -> Result<()> {
    let uki = assemble_uki(&synthetic_stub(0x400), &SECTIONS)?;
    let pe = PeFile64::parse(uki.as_slice())?;
    assert_eq!(pe.sections().count(), 5);
    let mut prev_end = 0;
    for section in pe.sections() {
        let addr = section.address() - pe.relative_address_base();
        assert!(addr >= prev_end, "overlapping section VAs");
        assert_eq!(addr % 0x1000, 0);
        prev_end = addr + section.size();
    }
    let size_of_image = u32::from(pe.nt_headers().optional_header.size_of_image);
    assert_eq!(u64::from(size_of_image), prev_end.next_multiple_of(0x1000));
    Ok(())
}

#[test]
fn unusable_stubs_are_rejected() {
    // Headers that end right after the section table, with no room for more
    let err = assemble_uki(&synthetic_stub(0x40 + 4 + 20 + 240 + 40), &SECTIONS).unwrap_err();
    assert!(
        err.to_string().contains("no room"),
        "unexpected error: {err}"
    );

    assert!(assemble_uki(&[0; 128], &SECTIONS).is_err());
    assert!(assemble_uki(b"MZ", &SECTIONS).is_err());
}

#[test]
fn machines_without_an_image_are_refused() -> Result<()> {
    let (_dir, state) = setup(Some(&sample_assets()))?;
    let other: MacAddress = "11:22:33:44:55:66".parse()?;
    match state.uki_for_mac(other, CLIENT) {
        Err(PxeError::NoImage(mac)) => assert_eq!(mac, other),
        other => panic!("expected NoImage, got {other:?}"),
    }

    // Nor is an image served that isn't for netbooting
    let (_dir, state) = setup(None)?;
    assert!(matches!(
        state.uki_for_mac(MAC, CLIENT),
        Err(PxeError::NoImage(_))
    ));
    Ok(())
}

/// A minimal NVMe/TCP client: one connection, which is one queue.
struct NvmeQueue(TcpStream);

impl NvmeQueue {
    /// Returns the status of the `Connect` command too.
    fn connect(port: u16, queue: u16, nqn: &str) -> Result<(Self, u16)> {
        let mut stream = TcpStream::connect(("127.0.0.1", port))?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        let mut request = [0u8; 128];
        request[2] = 128;
        request[4] = 128;
        stream.write_all(&request)?;
        let mut response = [0u8; 128];
        stream.read_exact(&mut response)?;
        assert_eq!(response[0], 1);

        let mut sqe = [0u8; 64];
        sqe[0] = 0x7f;
        sqe[4] = 0x01;
        sqe[42..44].copy_from_slice(&queue.to_le_bytes());
        sqe[44..46].copy_from_slice(&31u16.to_le_bytes());
        let mut data = [0u8; 1024];
        data[256..][..nqn.len()].copy_from_slice(nqn.as_bytes());
        let mut queue = Self(stream);
        let (status, _) = queue.command(sqe, &data)?;
        Ok((queue, status))
    }

    /// Send a command, and return its status and the data that came back.
    fn command(&mut self, mut sqe: [u8; 64], data: &[u8]) -> Result<(u16, Vec<u8>)> {
        sqe[2..4].copy_from_slice(&0x1234u16.to_le_bytes());
        let mut pdu = vec![4, 0, 72, if data.is_empty() { 0 } else { 72 }];
        pdu.extend((72 + data.len() as u32).to_le_bytes());
        pdu.extend(sqe);
        pdu.extend(data);
        self.0.write_all(&pdu)?;

        let mut received = vec![];
        loop {
            let mut header = [0u8; 24];
            self.0.read_exact(&mut header)?;
            let len = u32::from_le_bytes(header[4..8].try_into()?) as usize;
            if header[0] == 7 {
                assert_eq!(header[8..10], sqe[2..4]);
                received.resize(len - 24, 0);
                self.0.read_exact(&mut received)?;
            } else {
                assert_eq!((header[0], len), (5, 24));
                assert_eq!(header[20..22], sqe[2..4]);
                let status = u16::from_le_bytes(header[22..24].try_into()?) >> 1;
                return Ok((status & 0x7ff, received));
            }
        }
    }

    fn io(&mut self, opcode: u8, sector: u64, sectors: u16) -> Result<(u16, Vec<u8>)> {
        let mut sqe = [0u8; 64];
        sqe[0] = opcode;
        sqe[4] = 1;
        sqe[40..48].copy_from_slice(&sector.to_le_bytes());
        sqe[48..50].copy_from_slice(&(sectors - 1).to_le_bytes());
        self.command(sqe, &[])
    }
}

/// The root disk of a netbooted machine is the image's, and only that can be
/// read and nothing written.
#[test]
fn root_disk_is_served_over_nvme_tcp() -> Result<()> {
    let dir = TempDir::new()?;
    let blocks: Vec<Vec<u8>> = (1..=4u8)
        .map(|seed| (0..4096).map(|i| (i % 251) as u8 ^ seed).collect())
        .collect();
    for (name, netboot) in [("img", Some(sample_assets())), ("plain", None)] {
        std::fs::create_dir_all(dir.path().join(name))?;
        let blocks = if name == "img" {
            &blocks[..]
        } else {
            &blocks[1..]
        };
        let path = dir.path().join(name).join("v1.gb");
        build_synthetic_image(&path, blocks, 4096, None, netboot.as_ref())?;
    }
    let storage = Arc::new(Storage::new(dir.path())?);
    let rt = tokio::runtime::Runtime::new()?;
    let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
    let port = listener.local_addr()?.port();
    rt.spawn(nvme::serve(listener, Arc::new(nvme::Disks::new(storage))));

    // Without a netboot payload, an image isn't there
    let plain = goldboot_image::ImageHandle::open(dir.path().join("plain/v1.gb"))?.id;
    for nqn in [format!("{}{plain}", nvme::NQN_PREFIX), "img".to_string()] {
        assert_eq!(NvmeQueue::connect(port, 0, &nqn)?.1, 0x182);
    }

    let nqn = format!("{}{}", nvme::NQN_PREFIX, content_id(&dir));
    let (mut admin, status) = NvmeQueue::connect(port, 0, &nqn)?;
    assert_eq!(status, 0);
    let mut identify = [0u8; 64];
    identify[0] = 0x06;
    identify[4] = 1;
    let (status, namespace) = admin.command(identify, &[])?;
    assert_eq!((status, namespace.len()), (0, 4096));
    assert_eq!(namespace[..8], 32u64.to_le_bytes());
    assert_eq!(namespace[99] & 1, 1, "must be write protected");

    let (mut queue, status) = NvmeQueue::connect(port, 1, &nqn)?;
    assert_eq!(status, 0);
    // A machine keeps its disk when the image is deleted
    std::fs::remove_file(dir.path().join("img/v1.gb"))?;
    let disk = blocks.concat();
    assert!(queue.io(2, 0, 32)? == (0, disk.clone()));
    assert!(queue.io(2, 7, 3)? == (0, disk[7 * 512..10 * 512].to_vec()));
    // Past the end, and writes
    assert_eq!(queue.io(2, 31, 2)?, (0x80, vec![]));
    assert_eq!(queue.io(2, u64::MAX, 2)?, (0x80, vec![]));
    assert_eq!(queue.io(1, 0, 1)?, (0x20, vec![]));
    Ok(())
}

#[test]
fn http_pxe_api_end_to_end() -> Result<()> {
    let assets = sample_assets();
    let (dir, _state) = setup(Some(&assets))?;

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
        nvme_bind: "127.0.0.1:0".parse()?,
        nvme_address: None,
        pxe_stub: vec![dir.path().join("stub.efi").to_string_lossy().into_owned()],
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
        if client.get(format!("{base}/images")).send().is_ok() {
            up = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(up, "server did not start");

    // Any form of the address will do
    let served = |mac: &str| -> Result<PxeResponse> {
        Ok(client
            .get(format!("{base}/pxe/{mac}"))
            .send()?
            .error_for_status()?
            .json()?)
    };
    let expected = PxeResponse {
        mac: MAC.to_string(),
        name: "img".to_string(),
        tag: "v1".to_string(),
    };
    assert_eq!(served("AA-BB-CC-DD-EE-FF")?, expected);

    // Fetch the UKI over HTTP and verify the payload
    let resp = client.get(format!("{base}/pxe/{MAC}/uki")).send()?;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()["content-type"].to_str().unwrap(),
        "application/efi"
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

    // An image for the same machines that appears in the library conflicts
    // with the first, and both say so
    std::fs::create_dir_all(dir.path().join("other"))?;
    std::fs::copy(dir.path().join("img/v1.gb"), dir.path().join("other/v1.gb"))?;
    let list: ImageListResponse = client.get(format!("{base}/images")).send()?.json()?;
    let conflicts: Vec<(String, bool)> = list
        .images
        .iter()
        .flat_map(|image| &image.netboot.as_ref().unwrap().conflicts)
        .map(|conflict| {
            assert_eq!(conflict.macs, ["aa:bb:cc:*"]);
            (conflict.image.clone(), conflict.served)
        })
        .collect();
    // They're equally old, so it goes by name
    assert_eq!(
        conflicts,
        [
            ("other:v1".to_string(), true),
            ("img:v1".to_string(), false)
        ]
    );
    assert_eq!(served(&MAC.to_string())?, expected);
    Ok(())
}
