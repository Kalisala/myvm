//! ACPI tables for the platform, delivered to OVMF the way QEMU delivers them:
//! as three fw_cfg files. `etc/acpi/tables` holds the tables, `etc/acpi/rsdp`
//! the root pointer, and `etc/table-loader` a script of linker commands. OVMF
//! allocates the blobs, patches the pointers, fills the checksums, and installs
//! each table with the ACPI table protocol.
//!
//! The tables are FADT, FACS, DSDT, MADT, MCFG, HPET, RSDT and XSDT; see
//! [`tables`] for the fixed ones and [`dsdt`] for the AML.

mod dsdt;
pub mod loader;
mod tables;

#[cfg(test)]
mod tests;

use devices::{FwCfgBuilder, FwCfgError};

use crate::layout::{MAX_VCPUS, MemoryLayout};
use loader::{Command, LoaderError, Zone};

/// fw_cfg file holding the tables blob.
pub const TABLES_FILE: &str = "etc/acpi/tables";
/// fw_cfg file holding the RSDP.
pub const RSDP_FILE: &str = "etc/acpi/rsdp";
/// fw_cfg file holding the linker script.
pub const LOADER_FILE: &str = "etc/table-loader";

/// What the tables describe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcpiConfig {
    /// vCPUs the VM is created with. Must equal `layout.vcpus`.
    pub vcpus: u32,
    pub layout: MemoryLayout,
    /// Emit the `TPM2` ACPI table and `\_SB_.TPM_` (`MSFT0101`) DSDT node.
    pub tpm: bool,
    /// Emit `\_SB_.PCI0.LPC_.COM2` (`PNP0501`, IO `0x2F8`, IRQ 3) in the DSDT.
    pub com2: bool,
}

/// Why the tables cannot be built.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AcpiError {
    #[error("{0} vCPUs: ACPI supports 1 to 255")]
    BadVcpuCount(u32),
    #[error("ACPI config has {config} vCPUs but its memory layout was built for {layout}")]
    VcpuMismatch { config: u32, layout: u32 },
    #[error(transparent)]
    Loader(#[from] LoaderError),
}

/// The three fw_cfg blobs, before loading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpiTables {
    /// `etc/acpi/tables`: FACS, DSDT, FADT, MADT, MCFG, HPET, RSDT, XSDT. Pointer
    /// fields hold offsets into this blob and checksums are zero, until the loader runs.
    pub tables: Vec<u8>,
    /// `etc/acpi/rsdp`: the RSDP, with its RSDT and XSDT fields holding offsets.
    pub rsdp: Vec<u8>,
    /// `etc/table-loader`: the linker commands that finish the blobs.
    pub loader: Vec<u8>,
}

impl AcpiTables {
    /// Build the tables and the loader script for `config`.
    pub fn build(config: &AcpiConfig) -> Result<Self, AcpiError> {
        let vcpus = config.vcpus;
        if !(1..=MAX_VCPUS).contains(&vcpus) {
            return Err(AcpiError::BadVcpuCount(vcpus));
        }
        if vcpus != config.layout.vcpus {
            return Err(AcpiError::VcpuMismatch { config: vcpus, layout: config.layout.vcpus });
        }

        let facs_bytes = tables::facs();
        let dsdt_bytes = tables::with_header(b"DSDT", 2, &dsdt::body(&config.layout, config.tpm, config.com2));
        let madt_bytes = tables::madt(vcpus);
        let mcfg_bytes = tables::mcfg(&config.layout);
        let hpet_bytes = tables::hpet();
        let tpm2_bytes = config.tpm.then(tables::tpm2);

        // Place the tables in blob order. FADT, RSDT and XSDT need the offsets of
        // the tables before them, so they come after the fixed-size tables they
        // point at, and each pointer is written as the offset it will be patched from.
        let mut blob = Vec::new();
        let facs = place(&mut blob, &facs_bytes);
        let dsdt = place(&mut blob, &dsdt_bytes);
        let fadt_bytes = tables::fadt(facs, dsdt);
        let fadt = place(&mut blob, &fadt_bytes);
        let madt = place(&mut blob, &madt_bytes);
        let mcfg = place(&mut blob, &mcfg_bytes);
        let hpet = place(&mut blob, &hpet_bytes);
        let mut entries = vec![fadt, madt, mcfg, hpet];
        let mut checksummed = vec![
            (dsdt, dsdt_bytes.len()),
            (fadt, tables::FADT_LEN),
            (madt, madt_bytes.len()),
            (mcfg, mcfg_bytes.len()),
            (hpet, hpet_bytes.len()),
        ];
        if let Some(ref bytes) = tpm2_bytes {
            let tpm2 = place(&mut blob, bytes);
            entries.push(tpm2);
            checksummed.push((tpm2, bytes.len()));
        }
        let rsdt_bytes = tables::rsdt(&entries);
        let rsdt = place(&mut blob, &rsdt_bytes);
        let entries64: Vec<u64> = entries.iter().copied().map(u64::from).collect();
        let xsdt_bytes = tables::xsdt(&entries64);
        let xsdt = place(&mut blob, &xsdt_bytes);
        checksummed.push((rsdt, rsdt_bytes.len()));
        checksummed.push((xsdt, xsdt_bytes.len()));
        let rsdp = tables::rsdp(rsdt, u64::from(xsdt));

        let loader = loader_script(LoaderTables {
            fadt,
            rsdt,
            xsdt,
            entries: entries.len() as u32,
            checksummed,
        })?;

        Ok(Self { tables: blob, rsdp, loader })
    }

    /// Add the three ACPI files to a fw_cfg builder.
    pub fn add_to_fw_cfg(&self, fw: &mut FwCfgBuilder) -> Result<(), FwCfgError> {
        fw.add_file(TABLES_FILE, self.tables.clone())?;
        fw.add_file(RSDP_FILE, self.rsdp.clone())?;
        fw.add_file(LOADER_FILE, self.loader.clone())?;
        Ok(())
    }
}

/// Append `table` to `blob` on an 8-byte boundary and return its offset.
fn place(blob: &mut Vec<u8>, table: &[u8]) -> u32 {
    let offset = blob.len();
    blob.extend_from_slice(table);
    blob.resize(blob.len().next_multiple_of(8), 0);
    // Lossless: the blob is a few KiB for any vCPU count.
    u32::try_from(offset).expect("the tables blob is far below 4 GiB")
}

struct LoaderTables {
    fadt: u32,
    rsdt: u32,
    xsdt: u32,
    /// Entries in the RSDT and XSDT.
    entries: u32,
    checksummed: Vec<(u32, usize)>,
}

/// The linker script, in QEMU's order: allocate both files, then every pointer
/// (the RSDP's last), then every checksum. A checksum taken before a pointer it
/// covers would be wrong once that pointer is relocated.
fn loader_script(t: LoaderTables) -> Result<Vec<u8>, LoaderError> {
    let tbl = |pointer_offset: u32, size: u8| Command::AddPointer {
        pointer_file: TABLES_FILE,
        pointee_file: TABLES_FILE,
        pointer_offset,
        pointer_size: size,
    };
    let mut cmds = vec![
        Command::Allocate { file: TABLES_FILE, alignment: 64, zone: Zone::High },
        Command::Allocate { file: RSDP_FILE, alignment: 16, zone: Zone::FSeg },
    ];
    // FADT: legacy and extended FACS and DSDT pointers.
    cmds.push(tbl(t.fadt + tables::FADT_FIRMWARE_CTRL as u32, 4));
    cmds.push(tbl(t.fadt + tables::FADT_DSDT as u32, 4));
    cmds.push(tbl(t.fadt + tables::FADT_X_FIRMWARE_CTRL as u32, 8));
    cmds.push(tbl(t.fadt + tables::FADT_X_DSDT as u32, 8));
    // RSDT and XSDT entries.
    for i in 0..t.entries {
        cmds.push(tbl(t.rsdt + tables::HEADER_LEN as u32 + 4 * i, 4));
    }
    for i in 0..t.entries {
        cmds.push(tbl(t.xsdt + tables::HEADER_LEN as u32 + 8 * i, 8));
    }
    // RSDP: RSDT address at 16 (4 bytes), XSDT address at 24 (8 bytes).
    let rsdp_ptr = |pointer_offset: u32, pointer_size: u8| Command::AddPointer {
        pointer_file: RSDP_FILE,
        pointee_file: TABLES_FILE,
        pointer_offset,
        pointer_size,
    };
    cmds.push(rsdp_ptr(16, 4));
    cmds.push(rsdp_ptr(24, 8));

    for (offset, len) in t.checksummed {
        cmds.push(Command::AddChecksum {
            file: TABLES_FILE,
            result_offset: offset + tables::CHECKSUM_OFFSET as u32,
            start: offset,
            length: len as u32,
        });
    }
    // RSDP: the checksum over the first 20 bytes, then the extended checksum over all 36.
    cmds.push(Command::AddChecksum { file: RSDP_FILE, result_offset: 8, start: 0, length: 20 });
    cmds.push(Command::AddChecksum { file: RSDP_FILE, result_offset: 32, start: 0, length: 36 });

    loader::encode(&cmds)
}
