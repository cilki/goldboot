//! Unified Kernel Image assembly.
//!
//! A UKI is a systemd-boot EFI stub with the kernel, initrd, command line,
//! and os-release appended as PE sections (`.linux`, `.initrd`, `.cmdline`,
//! `.osrel`) per the UAPI group's UKI specification. systemd builds its
//! stubs with padded PE headers precisely so tools like `ukify` can append
//! section headers in place — we do the same with direct byte edits.

use anyhow::{Context, Result, bail, ensure};

/// The four payload sections of a UKI, in the order they are appended
/// (`.linux` last, matching ukify).
pub struct UkiSections<'a> {
    pub osrel: &'a [u8],
    pub cmdline: &'a [u8],
    pub initrd: &'a [u8],
    pub linux: &'a [u8],
}

const SECTION_HEADER_SIZE: usize = 40;
/// IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ
const SECTION_CHARACTERISTICS: u32 = 0x4000_0040;
const PE32_PLUS_MAGIC: u16 = 0x20b;

/// Append the UKI payload sections to a systemd-boot EFI stub (PE32+),
/// returning the complete bootable UKI.
pub fn assemble_uki(stub: &[u8], sections: &UkiSections<'_>) -> Result<Vec<u8>> {
    ensure!(stub.len() >= 0x40 && &stub[..2] == b"MZ", "stub is not a PE file (no MZ header)");
    let e_lfanew = read_u32(stub, 0x3c)? as usize;
    ensure!(
        stub.get(e_lfanew..e_lfanew + 4) == Some(b"PE\0\0"),
        "stub is not a PE file (bad PE signature)"
    );

    let coff = e_lfanew + 4;
    let section_count = read_u16(stub, coff + 2)? as usize;
    let optional_size = read_u16(stub, coff + 16)? as usize;
    let optional = coff + 20;

    ensure!(
        read_u16(stub, optional)? == PE32_PLUS_MAGIC,
        "stub is not PE32+ (only 64-bit stubs are supported)"
    );
    let section_alignment = read_u32(stub, optional + 32)? as u64;
    let file_alignment = read_u32(stub, optional + 36)? as u64;
    ensure!(
        section_alignment.is_power_of_two() && file_alignment.is_power_of_two(),
        "stub has invalid alignment values"
    );
    let size_of_headers = read_u32(stub, optional + 60)? as usize;
    let section_table = optional + optional_size;

    // The four new section headers must fit in the existing header slack.
    let new_count = section_count + 4;
    if section_table + new_count * SECTION_HEADER_SIZE > size_of_headers {
        bail!(
            "stub has no room for 4 more section headers; use a systemd-boot \
             stub (e.g. /usr/lib/systemd/boot/efi/linuxx64.efi.stub)"
        );
    }

    // New virtual addresses continue after the highest existing section.
    let mut max_va_end = 0u64;
    for i in 0..section_count {
        let offset = section_table + i * SECTION_HEADER_SIZE;
        let virtual_size = read_u32(stub, offset + 8)? as u64;
        let virtual_address = read_u32(stub, offset + 12)? as u64;
        max_va_end = max_va_end.max(virtual_address + virtual_size);
    }
    let mut next_va = max_va_end.next_multiple_of(section_alignment);

    let mut out = stub.to_vec();
    let payloads: [(&[u8; 8], &[u8]); 4] = [
        (b".osrel\0\0", sections.osrel),
        (b".cmdline", sections.cmdline),
        (b".initrd\0", sections.initrd),
        (b".linux\0\0", sections.linux),
    ];
    for (i, (name, data)) in payloads.iter().enumerate() {
        let data_len = u32::try_from(data.len())
            .with_context(|| format!("section {} too large", String::from_utf8_lossy(*name)))?;
        let raw_offset = (out.len() as u64).next_multiple_of(file_alignment);
        let raw_size = (data_len as u64).next_multiple_of(file_alignment);
        out.resize(raw_offset as usize, 0);
        out.extend_from_slice(data);
        out.resize((raw_offset + raw_size) as usize, 0);

        let header = section_table + (section_count + i) * SECTION_HEADER_SIZE;
        out[header..header + 8].copy_from_slice(*name);
        write_u32(&mut out, header + 8, data_len); // VirtualSize
        write_u32(&mut out, header + 12, u32::try_from(next_va).context("image too large")?);
        write_u32(&mut out, header + 16, raw_size as u32); // SizeOfRawData
        write_u32(&mut out, header + 20, raw_offset as u32); // PointerToRawData
        out[header + 24..header + 36].fill(0); // relocations/line numbers
        write_u32(&mut out, header + 36, SECTION_CHARACTERISTICS);

        next_va = (next_va + data_len as u64).next_multiple_of(section_alignment);
    }

    write_u16(&mut out, coff + 2, new_count as u16);
    write_u32(&mut out, optional + 56, u32::try_from(next_va).context("image too large")?); // SizeOfImage
    write_u32(&mut out, optional + 64, 0); // CheckSum (unverified by firmware without Secure Boot)

    Ok(out)
}

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16> {
    let slice = bytes
        .get(offset..offset + 2)
        .with_context(|| format!("stub truncated at offset {offset}"))?;
    Ok(u16::from_le_bytes(slice.try_into().unwrap()))
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32> {
    let slice = bytes
        .get(offset..offset + 4)
        .with_context(|| format!("stub truncated at offset {offset}"))?;
    Ok(u32::from_le_bytes(slice.try_into().unwrap()))
}

fn write_u16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn write_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use object::read::pe::PeFile64;
    use object::{Object, ObjectSection};

    /// Build a minimal PE32+ stub: DOS header, COFF + optional header, one
    /// `.text` section, and generous header padding (like real sd-stubs).
    pub(crate) fn synthetic_stub(size_of_headers: u32) -> Vec<u8> {
        let e_lfanew = 0x40u32;
        let coff = e_lfanew as usize + 4;
        let optional = coff + 20;
        let optional_size = 240u16; // standard PE32+ optional header
        let section_table = optional + optional_size as usize;

        let mut stub = vec![0u8; size_of_headers as usize];
        stub[0] = b'M';
        stub[1] = b'Z';
        write_u32(&mut stub, 0x3c, e_lfanew);
        stub[e_lfanew as usize..e_lfanew as usize + 4].copy_from_slice(b"PE\0\0");
        write_u16(&mut stub, coff, 0x8664); // Machine: x86-64
        write_u16(&mut stub, coff + 2, 1); // NumberOfSections
        write_u16(&mut stub, coff + 16, optional_size);
        write_u16(&mut stub, coff + 18, 0x0022); // EXECUTABLE_IMAGE | LARGE_ADDRESS_AWARE

        write_u16(&mut stub, optional, PE32_PLUS_MAGIC);
        write_u32(&mut stub, optional + 16, 0x1000); // AddressOfEntryPoint
        write_u32(&mut stub, optional + 32, 0x1000); // SectionAlignment
        write_u32(&mut stub, optional + 36, 0x200); // FileAlignment
        write_u16(&mut stub, optional + 68, 10); // Subsystem: EFI application
        write_u32(&mut stub, optional + 56, 0x2000); // SizeOfImage
        write_u32(&mut stub, optional + 60, size_of_headers);
        write_u32(&mut stub, optional + 108, 16); // NumberOfRvaAndSizes

        // One .text section: VA 0x1000, 0x200 raw bytes at end of headers
        stub[section_table..section_table + 5].copy_from_slice(b".text");
        write_u32(&mut stub, section_table + 8, 0x10); // VirtualSize
        write_u32(&mut stub, section_table + 12, 0x1000); // VirtualAddress
        write_u32(&mut stub, section_table + 16, 0x200); // SizeOfRawData
        write_u32(&mut stub, section_table + 20, size_of_headers); // PointerToRawData
        write_u32(&mut stub, section_table + 36, 0x6000_0020); // CODE | READ | EXECUTE

        stub.extend_from_slice(&[0xCCu8; 0x200]); // .text raw data
        stub
    }

    #[test]
    fn assemble_appends_all_sections() -> Result<()> {
        let stub = synthetic_stub(0x400);
        let sections = UkiSections {
            osrel: b"NAME=test\n",
            cmdline: b"root=UUID=42 rw",
            initrd: &[0xABu8; 5000],
            linux: &[0xCDu8; 9000],
        };
        let uki = assemble_uki(&stub, &sections)?;

        let pe = PeFile64::parse(uki.as_slice()).expect("assembled UKI must parse as PE32+");
        for (name, expected) in [
            (".osrel", sections.osrel),
            (".cmdline", sections.cmdline),
            (".initrd", sections.initrd),
            (".linux", sections.linux),
        ] {
            let section = pe
                .section_by_name(name)
                .unwrap_or_else(|| panic!("missing section {name}"));
            let data = section.data().unwrap();
            assert_eq!(&data[..expected.len()], expected, "section {name} contents");
            assert_eq!(section.size(), expected.len() as u64, "section {name} VirtualSize");
        }

        // Sections have ascending, non-overlapping virtual addresses and
        // SizeOfImage covers the last one.
        let mut prev_end = 0u64;
        for section in pe.sections() {
            let addr = section.address() - pe.relative_address_base();
            assert!(addr >= prev_end, "overlapping section VAs");
            prev_end = addr + section.size();
        }
        let size_of_image = read_u32(&uki, 0x40 + 4 + 20 + 56)? as u64;
        assert_eq!(size_of_image, prev_end.next_multiple_of(0x1000));
        Ok(())
    }

    #[test]
    fn assemble_rejects_stub_without_header_slack() {
        // Headers end exactly after the existing section table: no room
        let tight = 0x40 + 4 + 20 + 240 + 40;
        let stub = synthetic_stub(tight as u32);
        let sections = UkiSections {
            osrel: b"x",
            cmdline: b"x",
            initrd: b"x",
            linux: b"x",
        };
        let err = assemble_uki(&stub, &sections).unwrap_err();
        assert!(err.to_string().contains("no room"), "unexpected error: {err}");
    }

    #[test]
    fn assemble_rejects_non_pe() {
        let sections = UkiSections {
            osrel: b"x",
            cmdline: b"x",
            initrd: b"x",
            linux: b"x",
        };
        assert!(assemble_uki(&[0u8; 128], &sections).is_err());
        assert!(assemble_uki(b"MZ", &sections).is_err());
    }
}
