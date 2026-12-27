//! Unified Kernel Image assembly.
//!
//! A UKI is a systemd-boot EFI stub with the kernel, initrd, command line,
//! and os-release appended as PE sections (`.linux`, `.initrd`, `.cmdline`,
//! `.osrel`) per the UAPI group's UKI specification. systemd builds its
//! stubs with padded PE headers precisely so tools like `ukify` can append
//! section headers in place, which is what we do too.

use anyhow::{Context, Result, ensure};
use object::{
    LittleEndian as LE, U32,
    pe::{
        IMAGE_SCN_CNT_INITIALIZED_DATA, IMAGE_SCN_MEM_READ, ImageDosHeader, ImageNtHeaders64,
        ImageSectionHeader,
    },
    pod,
    read::pe::ImageNtHeaders,
};

/// The four payload sections of a UKI, in the order they are appended
/// (`.linux` last, matching ukify).
pub struct UkiSections<'a> {
    pub osrel: &'a [u8],
    pub cmdline: &'a [u8],
    pub initrd: &'a [u8],
    pub linux: &'a [u8],
}

/// Append the UKI payload sections to a systemd-boot EFI stub (PE32+),
/// returning the complete bootable UKI.
pub fn assemble_uki(stub: &[u8], sections: &UkiSections<'_>) -> Result<Vec<u8>> {
    let nt_offset = ImageDosHeader::parse(stub)
        .context("stub is not a PE file")?
        .nt_headers_offset() as usize;
    let mut table_offset = nt_offset as u64;
    let (nt, _) = ImageNtHeaders64::parse(stub, &mut table_offset)
        .context("stub is not a PE32+ file (only 64-bit stubs are supported)")?;
    let mut nt = *nt;
    let table = nt
        .sections(stub, table_offset)
        .context("stub is truncated")?;

    let section_alignment = u32::from(nt.optional_header.section_alignment) as usize;
    let file_alignment = u32::from(nt.optional_header.file_alignment) as usize;
    ensure!(
        section_alignment.is_power_of_two() && file_alignment.is_power_of_two(),
        "stub has invalid alignment values"
    );

    // New virtual addresses continue after the highest existing section
    let mut next_va = table
        .iter()
        .map(|s| u32::from(s.virtual_address) as usize + u32::from(s.virtual_size) as usize)
        .max()
        .unwrap_or(0)
        .next_multiple_of(section_alignment);

    let mut uki = stub.to_vec();
    let mut headers = Vec::new();
    for (name, data) in [
        (b".osrel\0\0", sections.osrel),
        (b".cmdline", sections.cmdline),
        (b".initrd\0", sections.initrd),
        (b".linux\0\0", sections.linux),
    ] {
        uki.resize(uki.len().next_multiple_of(file_alignment), 0);
        let raw_offset = uki.len();
        uki.extend_from_slice(data);
        uki.resize(uki.len().next_multiple_of(file_alignment), 0);

        headers.push(ImageSectionHeader {
            name: *name,
            virtual_size: field(data.len())?,
            virtual_address: field(next_va)?,
            size_of_raw_data: field(uki.len() - raw_offset)?,
            pointer_to_raw_data: field(raw_offset)?,
            characteristics: (IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ).into(),
            ..Default::default()
        });
        next_va = (next_va + data.len()).next_multiple_of(section_alignment);
    }

    // The new section headers must fit in the padding after the existing ones
    let headers = pod::bytes_of_slice(&headers);
    let start = table_offset as usize + table.len() * size_of::<ImageSectionHeader>();
    let end = start + headers.len();
    ensure!(
        end <= stub
            .len()
            .min(u32::from(nt.optional_header.size_of_headers) as usize),
        "stub has no room for 4 more section headers; use a systemd-boot \
         stub (e.g. /usr/lib/systemd/boot/efi/linuxx64.efi.stub)"
    );
    uki[start..end].copy_from_slice(headers);

    nt.file_header.number_of_sections = (table.len() as u16 + 4).into();
    nt.optional_header.size_of_image = field(next_va)?;
    nt.optional_header.check_sum = 0.into(); // unverified by firmware without Secure Boot
    let nt = pod::bytes_of(&nt);
    uki[nt_offset..][..nt.len()].copy_from_slice(nt);

    Ok(uki)
}

fn field(value: usize) -> Result<U32<LE>> {
    Ok(u32::try_from(value).context("UKI is too large")?.into())
}
