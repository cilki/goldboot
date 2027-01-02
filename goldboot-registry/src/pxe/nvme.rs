//! NVMe/TCP target serving the disks of images to netbooted machines.
//!
//! A netbooted machine gets its root filesystem from here. Linux has the other
//! end built in: its initrd needs no program to connect, and when the registry
//! restarts, the kernel holds the machine's I/O and reconnects.
//!
//! Every image with a netboot payload is a subsystem of its own, named after
//! its content ID, with the image's disk as its only namespace. Disks are
//! read-only, so machines share them and nothing has to be kept about a machine
//! between connections: each TCP connection is one queue, which names the image
//! it's for in its `Connect` command.
//!
//! Only what Linux needs of the NVMe base, NVMe over Fabrics, and NVMe/TCP
//! specifications is implemented. All fields are little-endian.

use crate::storage::Storage;
use anyhow::{Context, Result, bail, ensure};
use goldboot_image::DiskReader;
use socket2::{SockRef, TcpKeepalive};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tracing::{debug, info, warn};

/// What the NQN of every image starts with, followed by its content ID.
pub const NQN_PREFIX: &str = "nqn.2026-12.org.goldboot:";

/// How long a client has to say which image it wants.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// I/O queues, each a TCP connection, a machine can have.
const MAX_IO_QUEUES: u32 = 8;
/// Commands a machine can have outstanding in a queue.
const QUEUE_DEPTH: u16 = 128;
/// GPTs are written for the sector size of the disk they're on.
const SECTOR: u64 = 512;
/// The largest transfer, as a power of two of 4 KiB pages: 1 MiB.
const MAX_TRANSFER_SHIFT: u8 = 8;
const NAMESPACE: u32 = 1;
const CONTROLLER_ID: u16 = 1;
const VERSION_1_3: u32 = 0x0001_0300;

const PDU_IC_REQ: u8 = 0;
const PDU_IC_RESP: u8 = 1;
const PDU_COMMAND: u8 = 4;
const PDU_RESPONSE: u8 = 5;
const PDU_C2H_DATA: u8 = 7;
const IC_LEN: usize = 128;
const COMMAND_LEN: usize = 64;
const COMMAND_PDU_LEN: usize = 8 + COMMAND_LEN;
const DATA_PDU_HEADER_LEN: usize = 24;
const DATA_LAST: u8 = 1 << 2;
/// The data a command can carry: `Connect` has 1 KiB, and nothing has more.
const MAX_IN_CAPSULE_DATA: usize = 8 * 1024;

const OPCODE_FABRICS: u8 = 0x7f;
const FABRICS_PROPERTY_SET: u8 = 0x00;
const FABRICS_CONNECT: u8 = 0x01;
const FABRICS_PROPERTY_GET: u8 = 0x04;

/// An error status, as the status code type and status code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Status(u16);

impl Status {
    /// Tells the host that trying again won't help.
    const DO_NOT_RETRY: u16 = 0x4000;
    const INVALID_OPCODE: Self = Self(0x01 | Self::DO_NOT_RETRY);
    const INVALID_FIELD: Self = Self(0x02 | Self::DO_NOT_RETRY);
    const INTERNAL: Self = Self(0x06);
    const INVALID_NAMESPACE: Self = Self(0x0b | Self::DO_NOT_RETRY);
    const WRITE_PROTECTED: Self = Self(0x20 | Self::DO_NOT_RETRY);
    const LBA_RANGE: Self = Self(0x80 | Self::DO_NOT_RETRY);
    /// Without `DO_NOT_RETRY`, a machine whose image is missing keeps trying
    /// until it's back rather than losing its disk for good.
    const CONNECT_INVALID: Self = Self(0x182);
}

/// What a command that succeeded returns.
#[derive(Debug, Default)]
struct Success {
    result: u64,
    data: Vec<u8>,
}

impl Success {
    fn result(result: u64) -> Self {
        Self {
            result,
            data: vec![],
        }
    }

    fn data(data: Vec<u8>) -> Self {
        Self { result: 0, data }
    }
}

/// `None` leaves the command outstanding.
type Outcome = std::result::Result<Option<Success>, Status>;

/// The disks that machines have open, so the ones that boot the same image
/// share its block table.
pub struct Disks {
    storage: Arc<Storage>,
    open: Mutex<HashMap<String, Weak<DiskReader>>>,
}

impl Disks {
    pub fn new(storage: Arc<Storage>) -> Self {
        Self {
            storage,
            open: Mutex::default(),
        }
    }

    /// The disk of the image with the given content ID, if it's in the library
    /// and was built to be netbooted. It stays readable while it's open, even
    /// if the image is deleted or replaced.
    fn open(&self, content_id: &str) -> Result<Option<Arc<DiskReader>>> {
        let mut open = self.open.lock().unwrap();
        if let Some(disk) = open.get(content_id).and_then(Weak::upgrade) {
            return Ok(Some(disk));
        }
        open.retain(|_, disk| disk.strong_count() > 0);

        for (name, tag) in self.storage.list()? {
            let path = self.storage.image_path(&name, &tag)?;
            let Ok(handle) = goldboot_image::ImageHandle::open(&path) else {
                continue;
            };
            if handle.id == content_id && handle.primary_header.netboot_region().is_some() {
                let disk = Arc::new(handle.disk_reader()?);
                open.insert(content_id.to_string(), Arc::downgrade(&disk));
                return Ok(Some(disk));
            }
        }
        Ok(None)
    }
}

/// Accept connections until the listener fails.
pub async fn serve(listener: TcpListener, disks: Arc<Disks>) -> Result<()> {
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                // Out of file descriptors, or the client is gone already
                warn!(error = %e, "Failed to accept an NVMe/TCP connection");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let disks = disks.clone();
        tokio::spawn(async move {
            if let Err(e) = serve_queue(stream, peer, disks).await {
                debug!(client = %peer, error = %format!("{e:#}"), "NVMe/TCP connection closed");
            }
        });
    }
}

async fn serve_queue(mut stream: TcpStream, peer: SocketAddr, disks: Arc<Disks>) -> Result<()> {
    stream.set_nodelay(true)?;
    // Machines that lose power never close their connections
    SockRef::from(&stream).set_tcp_keepalive(
        &TcpKeepalive::new()
            .with_time(Duration::from_secs(60))
            .with_interval(Duration::from_secs(15)),
    )?;

    let connected = tokio::time::timeout(CONNECT_TIMEOUT, async {
        initialize(&mut stream).await?;
        connect(&mut stream, peer, &disks).await
    })
    .await;
    let Some(mut queue) = connected.context("no Connect command")?? else {
        return Ok(());
    };

    while let Some(command) = read_command(&mut stream).await? {
        let outcome = queue.execute(&command).await;
        queue.ring.respond(&mut stream, &command, outcome).await?;
    }
    Ok(())
}

/// Answer the request that opens every connection.
async fn initialize(stream: &mut TcpStream) -> Result<()> {
    let mut request = [0; IC_LEN];
    stream.read_exact(&mut request).await?;
    ensure!(
        request[0] == PDU_IC_REQ && u32_at(&request, 4) as usize == IC_LEN,
        "not an NVMe/TCP client"
    );
    ensure!(u16_at(&request, 8) == 0, "unsupported PDU format version");

    // Zeros agree to no digests and no padding
    let mut response = [0; IC_LEN];
    response[0] = PDU_IC_RESP;
    response[2] = IC_LEN as u8;
    put_u32(&mut response, 4, IC_LEN as u32);
    put_u32(&mut response, 12, 128 * 1024); // MAXH2CDATA
    stream.write_all(&response).await?;
    Ok(())
}

/// Handle the `Connect` command that has to come first. Returns `None` when
/// it's refused.
async fn connect(
    stream: &mut TcpStream,
    peer: SocketAddr,
    disks: &Arc<Disks>,
) -> Result<Option<Queue>> {
    let Some(command) = read_command(stream).await? else {
        return Ok(None);
    };
    ensure!(
        command.opcode() == OPCODE_FABRICS
            && command.sqe[4] == FABRICS_CONNECT
            && command.data.len() >= 1024,
        "expected a Connect command"
    );
    let mut ring = Ring {
        queue: u16_at(&command.sqe, 42),
        depth: u16_at(&command.sqe, 44).saturating_add(1),
        head: 0,
    };
    let nqn = &command.data[256..512];
    let nqn = nqn.split(|&b| b == 0).next().unwrap_or_default();
    let nqn = String::from_utf8_lossy(nqn).into_owned();

    let disk = match nqn.strip_prefix(NQN_PREFIX) {
        Some(content_id) => {
            let (disks, content_id) = (disks.clone(), content_id.to_string());
            tokio::task::spawn_blocking(move || disks.open(&content_id)).await??
        }
        None => None,
    };
    let Some(disk) = disk else {
        warn!(client = %peer, %nqn, "Refused an NVMe/TCP connection: no such image to netboot");
        let refused = Err(Status::CONNECT_INVALID);
        ring.respond(stream, &command, refused).await?;
        return Ok(None);
    };
    if ring.queue == 0 {
        info!(client = %peer, %nqn, "Serving root disk");
    }
    let accepted = Ok(Some(Success::result(CONTROLLER_ID.into())));
    ring.respond(stream, &command, accepted).await?;
    Ok(Some(Queue {
        ring,
        config: 0,
        disk,
        nqn,
    }))
}

/// A command and the data it came with.
struct Command {
    sqe: [u8; COMMAND_LEN],
    data: Vec<u8>,
}

impl Command {
    fn opcode(&self) -> u8 {
        self.sqe[0]
    }

    fn namespace(&self) -> u32 {
        u32_at(&self.sqe, 4)
    }
}

/// Read the next command. Returns `None` once the client is done.
async fn read_command(stream: &mut TcpStream) -> Result<Option<Command>> {
    let mut header = [0; 8];
    match stream.read_exact(&mut header).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    ensure!(
        header[0] == PDU_COMMAND && header[2] as usize == COMMAND_PDU_LEN,
        "unexpected PDU type {}",
        header[0]
    );
    let len = u32_at(&header, 4) as usize;
    let data_offset = match header[3] {
        0 => COMMAND_PDU_LEN,
        offset => offset as usize,
    };
    if !(COMMAND_PDU_LEN..=COMMAND_PDU_LEN + 256 + MAX_IN_CAPSULE_DATA).contains(&len) {
        bail!("command PDU has invalid length {len}");
    }

    let mut sqe = [0; COMMAND_LEN];
    stream.read_exact(&mut sqe).await?;
    let mut rest = vec![0; len - COMMAND_PDU_LEN];
    stream.read_exact(&mut rest).await?;
    let padding = data_offset.saturating_sub(COMMAND_PDU_LEN).min(rest.len());
    rest.drain(..padding);
    Ok(Some(Command { sqe, data: rest }))
}

/// A connected queue: the admin queue has the ID 0, and all others do I/O.
struct Queue {
    ring: Ring,
    /// The controller configuration register
    config: u32,
    disk: Arc<DiskReader>,
    nqn: String,
}

impl Queue {
    async fn execute(&mut self, command: &Command) -> Outcome {
        match (command.opcode(), self.ring.queue) {
            (OPCODE_FABRICS, _) => self.fabrics(command),
            (_, 0) => self.admin(command),
            _ => self.io(command).await,
        }
    }

    fn fabrics(&mut self, command: &Command) -> Outcome {
        const CAPABILITIES: u32 = 0x00;
        const VERSION: u32 = 0x08;
        const CONFIGURATION: u32 = 0x14;
        const STATUS: u32 = 0x1c;

        let property = u32_at(&command.sqe, 44);
        match (command.sqe[4], property) {
            (FABRICS_PROPERTY_GET, CAPABILITIES) => Ok(Some(Success::result(
                u64::from(QUEUE_DEPTH - 1)
                    | 1 << 16 // queues are contiguous
                    | 15 << 24 // ready within 7.5 s
                    | 1 << 37, // NVM command set
            ))),
            (FABRICS_PROPERTY_GET, VERSION) => Ok(Some(Success::result(VERSION_1_3.into()))),
            (FABRICS_PROPERTY_GET, CONFIGURATION) => Ok(Some(Success::result(self.config.into()))),
            (FABRICS_PROPERTY_GET, STATUS) => {
                let ready = u64::from(self.config & 1);
                let shut_down = if self.config >> 14 & 3 != 0 {
                    2 << 2
                } else {
                    0
                };
                Ok(Some(Success::result(ready | shut_down)))
            }
            (FABRICS_PROPERTY_SET, CONFIGURATION) => {
                self.config = u32_at(&command.sqe, 48);
                Ok(Some(Success::default()))
            }
            _ => Err(Status::INVALID_FIELD),
        }
    }

    fn admin(&self, command: &Command) -> Outcome {
        const IDENTIFY: u8 = 0x06;
        const ABORT: u8 = 0x08;
        const SET_FEATURES: u8 = 0x09;
        const ASYNC_EVENT_REQUEST: u8 = 0x0c;
        const KEEP_ALIVE: u8 = 0x18;
        const FEATURE_QUEUES: u8 = 0x07;
        const FEATURE_KEEP_ALIVE_TIMER: u8 = 0x0f;

        match command.opcode() {
            IDENTIFY => self.identify(command).map(|data| Some(Success::data(data))),
            // Commands are done in order, so there's never one to abort
            ABORT => Ok(Some(Success::result(1))),
            SET_FEATURES => match command.sqe[40] {
                FEATURE_QUEUES => {
                    let queues = u64::from(MAX_IO_QUEUES - 1);
                    Ok(Some(Success::result(queues | queues << 16)))
                }
                FEATURE_KEEP_ALIVE_TIMER => Ok(Some(Success::default())),
                _ => Err(Status::INVALID_FIELD),
            },
            // Completes when there's an event, and there are none
            ASYNC_EVENT_REQUEST => Ok(None),
            KEEP_ALIVE => Ok(Some(Success::default())),
            _ => Err(Status::INVALID_OPCODE),
        }
    }

    fn identify(&self, command: &Command) -> std::result::Result<Vec<u8>, Status> {
        const CNS_NAMESPACE: u8 = 0;
        const CNS_CONTROLLER: u8 = 1;
        const CNS_NAMESPACE_LIST: u8 = 2;
        const CNS_NAMESPACE_DESCRIPTORS: u8 = 3;

        // The namespace's ID is globally unique: machines use it to tell disks
        // apart, and expect the same one after they reconnect
        let content_id = self.nqn.strip_prefix(NQN_PREFIX).unwrap_or_default();
        let mut guid = [0; 16];
        let _ = hex::decode_to_slice(content_id.get(..32).unwrap_or_default(), &mut guid);

        let mut data = vec![0; 4096];
        match command.sqe[40] {
            CNS_CONTROLLER => {
                let id = content_id.as_bytes();
                put_padded(&mut data[4..24], id);
                put_padded(&mut data[24..64], b"goldboot image");
                put_padded(&mut data[64..72], env!("CARGO_PKG_VERSION").as_bytes());
                data[77] = MAX_TRANSFER_SHIFT;
                put_u16(&mut data, 78, CONTROLLER_ID);
                put_u32(&mut data, 80, VERSION_1_3);
                put_u16(&mut data, 320, 10); // keep alive granularity, in 100 ms
                data[512] = 0x66; // commands are 64 bytes
                data[513] = 0x44; // completions are 16 bytes
                put_u16(&mut data, 514, QUEUE_DEPTH);
                put_u32(&mut data, 516, NAMESPACE); // number of namespaces
                put_u32(&mut data, 536, 1 | 1 << 20); // SGLs, with in-capsule data
                data[768..][..self.nqn.len()].copy_from_slice(self.nqn.as_bytes());
                put_u32(&mut data, 1792, COMMAND_LEN as u32 / 16);
                put_u32(&mut data, 1796, 1); // responses are 16 bytes
                data[1803] = 1; // data descriptors per command
            }
            CNS_NAMESPACE_LIST => {
                if command.namespace() < NAMESPACE {
                    put_u32(&mut data, 0, NAMESPACE);
                }
            }
            _ if command.namespace() != NAMESPACE => return Err(Status::INVALID_NAMESPACE),
            CNS_NAMESPACE => {
                let sectors = self.disk.size() / SECTOR;
                for field in [0, 8, 16] {
                    data[field..][..8].copy_from_slice(&sectors.to_le_bytes());
                }
                data[99] = 1; // write protected
                data[104..120].copy_from_slice(&guid);
                data[130] = SECTOR.ilog2() as u8;
            }
            CNS_NAMESPACE_DESCRIPTORS => {
                data[0] = 2; // NGUID
                data[1] = guid.len() as u8;
                data[4..20].copy_from_slice(&guid);
            }
            _ => return Err(Status::INVALID_FIELD),
        }
        Ok(data)
    }

    async fn io(&self, command: &Command) -> Outcome {
        const FLUSH: u8 = 0x00;
        const WRITE: u8 = 0x01;
        const READ: u8 = 0x02;
        const WRITE_UNCORRECTABLE: u8 = 0x04;
        const WRITE_ZEROES: u8 = 0x08;
        const DATASET_MANAGEMENT: u8 = 0x09;

        match command.opcode() {
            FLUSH => return Ok(Some(Success::default())),
            WRITE | WRITE_UNCORRECTABLE | WRITE_ZEROES | DATASET_MANAGEMENT => {
                return Err(Status::WRITE_PROTECTED);
            }
            READ => {}
            _ => return Err(Status::INVALID_OPCODE),
        }
        if command.namespace() != NAMESPACE {
            return Err(Status::INVALID_NAMESPACE);
        }
        let start = u64_at(&command.sqe, 40);
        let sectors = u64::from(u16_at(&command.sqe, 48)) + 1;
        if sectors * SECTOR > 4096 << MAX_TRANSFER_SHIFT {
            return Err(Status::INVALID_FIELD);
        }
        if start
            .checked_add(sectors)
            .is_none_or(|end| end > self.disk.size() / SECTOR)
        {
            return Err(Status::LBA_RANGE);
        }

        let disk = self.disk.clone();
        let read = tokio::task::spawn_blocking(move || {
            let mut data = vec![0; (sectors * SECTOR) as usize];
            disk.read_at(start * SECTOR, &mut data).map(|_| data)
        });
        match read.await {
            Ok(Ok(data)) => Ok(Some(Success::data(data))),
            Ok(Err(e)) => {
                warn!(nqn = %self.nqn, error = %format!("{e:#}"), "Failed to read an image");
                Err(Status::INTERNAL)
            }
            Err(_) => Err(Status::INTERNAL),
        }
    }
}

/// The host's ring of commands, whose progress every response reports.
struct Ring {
    queue: u16,
    depth: u16,
    /// How far it has been consumed
    head: u16,
}

impl Ring {
    async fn respond(
        &mut self,
        stream: &mut TcpStream,
        command: &Command,
        outcome: Outcome,
    ) -> Result<()> {
        self.head = (self.head + 1) % self.depth.max(1);
        let (success, status) = match outcome {
            Ok(None) => return Ok(()),
            Ok(Some(success)) => (success, 0),
            Err(status) => (Success::default(), status.0),
        };
        let command_id = &command.sqe[2..4];
        let mut pdus = Vec::with_capacity(DATA_PDU_HEADER_LEN + success.data.len() + 24);

        if !success.data.is_empty() {
            let len = success.data.len() as u32;
            let mut header = [0; DATA_PDU_HEADER_LEN];
            header[0] = PDU_C2H_DATA;
            header[1] = DATA_LAST;
            header[2] = DATA_PDU_HEADER_LEN as u8;
            header[3] = DATA_PDU_HEADER_LEN as u8;
            put_u32(&mut header, 4, DATA_PDU_HEADER_LEN as u32 + len);
            header[8..10].copy_from_slice(command_id);
            put_u32(&mut header, 16, len);
            pdus.extend(header);
            pdus.extend(success.data);
        }

        let mut response = [0; 24];
        response[0] = PDU_RESPONSE;
        response[2] = 24;
        put_u32(&mut response, 4, 24);
        response[8..16].copy_from_slice(&success.result.to_le_bytes());
        put_u16(&mut response, 16, self.head);
        put_u16(&mut response, 18, self.queue);
        response[20..22].copy_from_slice(command_id);
        put_u16(&mut response, 22, status << 1);
        pdus.extend(response);

        stream.write_all(&pdus).await?;
        Ok(())
    }
}

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..][..2].try_into().unwrap())
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..][..4].try_into().unwrap())
}

fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..][..8].try_into().unwrap())
}

fn put_u16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..][..2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..][..4].copy_from_slice(&value.to_le_bytes());
}

/// Fill an ASCII field, which is padded with spaces.
fn put_padded(field: &mut [u8], value: &[u8]) {
    field.fill(b' ');
    let len = value.len().min(field.len());
    field[..len].copy_from_slice(&value[..len]);
}
