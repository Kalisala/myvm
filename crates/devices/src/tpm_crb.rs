//! TPM 2.0 Command Response Buffer (CRB) device (`0xFED4_0000`, 5 localities)
//! and a built-in pure-Rust TPM 2.0 command engine behind [`TpmBackend`].
//!
//! Register layout follows the TCG PC Client Platform TPM Profile (PTP)
//! Specification for CRB (`StartMethod = 7` in the ACPI `TPM2` table,
//! `_HID = "MSFT0101"` in DSDT).

use std::collections::BTreeMap;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::{Arc, Mutex};

use log::debug;

use crate::MmioDevice;

/// Guest physical base of the TPM 2.0 CRB MMIO window (5 localities × 4 KiB).
pub const TPM_CRB_BASE: u64 = 0xFED4_0000;
/// Total MMIO size covering localities 0..4 (`0x5000` bytes).
pub const TPM_CRB_LEN: u64 = 0x5000;
/// Control Area physical address (locality 0, offset `0x40`) for ACPI `TPM2`.
pub const TPM_CRB_CTRL_AREA: u64 = TPM_CRB_BASE + 0x40;
/// Shared command/response buffer offset within locality 0.
const CRB_DATA_OFFSET: usize = 0x80;
/// Shared command/response buffer size (`0x1000 - 0x80 = 3968` bytes).
pub const CRB_DATA_BUFFER_SIZE: usize = 0x1000 - CRB_DATA_OFFSET;

// Per-locality CRB register offsets (within each 4 KiB locality window).
const REG_LOC_STATE: usize = 0x00;
const REG_LOC_CTRL: usize = 0x08;
const REG_LOC_STS: usize = 0x0C;
const REG_INTF_ID_LO: usize = 0x30;
const REG_INTF_ID_HI: usize = 0x34;
const REG_CTRL_EXT_LO: usize = 0x38;
const REG_CTRL_EXT_HI: usize = 0x3C;
const REG_CTRL_REQ: usize = 0x40;
const REG_CTRL_STS: usize = 0x44;
const REG_CTRL_CANCEL: usize = 0x48;
const REG_CTRL_START: usize = 0x4C;
const REG_CTRL_INT_ENABLE: usize = 0x50;
const REG_CTRL_INT_STS: usize = 0x54;
const REG_CTRL_CMD_SIZE: usize = 0x58;
const REG_CTRL_CMD_LADDR: usize = 0x5C;
const REG_CTRL_CMD_HADDR: usize = 0x60;
const REG_CTRL_RSP_SIZE: usize = 0x64;
const REG_CTRL_RSP_LADDR: usize = 0x68;
const REG_CTRL_RSP_HADDR: usize = 0x6C;

// CRB_INTF_ID low dword:
// InterfaceType=1 (CRB), InterfaceVersion=1, CapLocality=1, CapCRBIdleBypass=1,
// CapDataXferSizeSupport=3 (64B), CapCRB=1, InterfaceSelector=1 (CRB), IntfSelLock=1.
const INTF_ID_LO: u32 = 0x000A_5B11;
// CRB_INTF_ID high dword: Vendor ID 0x1014 (standard QEMU/swtpm vendor).
const INTF_ID_HI: u32 = 0x0000_1014;

/// Backend seam for TPM 2.0 command execution (built-in [`SoftTpm2`] now,
/// external `swtpm` socket adapter later).
pub trait TpmBackend: Send + Sync {
    /// Execute one TPM 2.0 command packet and return the full response packet.
    fn execute(&self, command: &[u8]) -> Vec<u8>;
}

struct CrbState {
    active_locality: Option<u8>,
    ctrl_ext: u64,
    ctrl_req: u32,
    ctrl_sts: u32,
    ctrl_cancel: u32,
    ctrl_start: u32,
    ctrl_int_enable: u32,
    ctrl_int_sts: u32,
    cmd_size: u32,
    cmd_addr: u64,
    rsp_size: u32,
    rsp_addr: u64,
    data_buf: Vec<u8>,
}

impl Default for CrbState {
    fn default() -> Self {
        let data_pa = TPM_CRB_BASE + CRB_DATA_OFFSET as u64;
        Self {
            active_locality: None,
            ctrl_ext: 0,
            ctrl_req: 0,
            ctrl_sts: 0, // ready (not idle, no error)
            ctrl_cancel: 0,
            ctrl_start: 0,
            ctrl_int_enable: 0,
            ctrl_int_sts: 0,
            cmd_size: CRB_DATA_BUFFER_SIZE as u32,
            cmd_addr: data_pa,
            rsp_size: CRB_DATA_BUFFER_SIZE as u32,
            rsp_addr: data_pa,
            data_buf: vec![0u8; CRB_DATA_BUFFER_SIZE],
        }
    }
}

/// TPM 2.0 CRB MMIO device mapped at `0xFED4_0000..0xFED4_5000`.
pub struct TpmCrb {
    backend: Arc<dyn TpmBackend>,
    state: Mutex<CrbState>,
}

impl TpmCrb {
    /// Create a CRB device backed by `backend`.
    pub fn new(backend: Arc<dyn TpmBackend>) -> Self {
        Self { backend, state: Mutex::new(CrbState::default()) }
    }

    /// Create a CRB device backed by the built-in pure-Rust [`SoftTpm2`].
    pub fn with_soft_tpm() -> Self {
        Self::new(Arc::new(SoftTpm2::new()))
    }

    fn read_reg_u32(st: &CrbState, loc: u8, reg: usize) -> u32 {
        match reg {
            REG_LOC_STATE => {
                // Bit 0: tpmEstablished, Bit 7: tpmRegValidSts.
                let mut v = (1 << 0) | (1 << 7);
                if let Some(active) = st.active_locality {
                    v |= (1 << 1) | (u32::from(active & 0x07) << 2);
                }
                v
            }
            REG_LOC_STS => u32::from(st.active_locality == Some(loc)),
            REG_INTF_ID_LO => INTF_ID_LO,
            REG_INTF_ID_HI => INTF_ID_HI,
            REG_CTRL_EXT_LO => st.ctrl_ext as u32,
            REG_CTRL_EXT_HI => (st.ctrl_ext >> 32) as u32,
            REG_CTRL_REQ => st.ctrl_req,
            REG_CTRL_STS => st.ctrl_sts,
            REG_CTRL_CANCEL => st.ctrl_cancel,
            REG_CTRL_START => st.ctrl_start,
            REG_CTRL_INT_ENABLE => st.ctrl_int_enable,
            REG_CTRL_INT_STS => st.ctrl_int_sts,
            REG_CTRL_CMD_SIZE => st.cmd_size,
            REG_CTRL_CMD_LADDR => st.cmd_addr as u32,
            REG_CTRL_CMD_HADDR => (st.cmd_addr >> 32) as u32,
            REG_CTRL_RSP_SIZE => st.rsp_size,
            REG_CTRL_RSP_LADDR => st.rsp_addr as u32,
            REG_CTRL_RSP_HADDR => (st.rsp_addr >> 32) as u32,
            _ => 0,
        }
    }

    fn write_reg_u32(&self, st: &mut CrbState, loc: u8, reg: usize, val: u32) {
        match reg {
            REG_LOC_CTRL => {
                if val & (1 << 0) != 0 {
                    // requestAccess
                    if st.active_locality.is_none() {
                        st.active_locality = Some(loc);
                    }
                }
                if val & (1 << 1) != 0 && st.active_locality == Some(loc) {
                    // relinquish
                    st.active_locality = None;
                }
                if val & (1 << 2) != 0 {
                    // seize
                    st.active_locality = Some(loc);
                }
            }
            REG_CTRL_EXT_LO => {
                st.ctrl_ext = (st.ctrl_ext & 0xFFFF_FFFF_0000_0000) | u64::from(val);
            }
            REG_CTRL_EXT_HI => {
                st.ctrl_ext = (st.ctrl_ext & 0x0000_0000_FFFF_FFFF) | (u64::from(val) << 32);
            }
            REG_CTRL_REQ => {
                if val & (1 << 0) != 0 {
                    // cmdReady -> leave idle immediately, clear cmdReady bit.
                    st.ctrl_sts &= !(1 << 1);
                    st.ctrl_req &= !(1 << 0);
                }
                if val & (1 << 1) != 0 {
                    // goIdle -> enter idle immediately, clear goIdle bit.
                    st.ctrl_sts |= 1 << 1;
                    st.ctrl_req &= !(1 << 1);
                }
            }
            REG_CTRL_CANCEL => {
                st.ctrl_cancel = val;
            }
            REG_CTRL_START => {
                if val & 1 != 0 {
                    // Command buffer has a 10-byte big-endian TPM header:
                    // tag (2), commandSize (4), commandCode (4).
                    let cmd_len = if st.data_buf.len() >= 6 {
                        u32::from_be_bytes(st.data_buf[2..6].try_into().unwrap()) as usize
                    } else {
                        0
                    };
                    let clamped = cmd_len.min(st.data_buf.len());
                    let rsp = self.backend.execute(&st.data_buf[..clamped]);
                    let copy_len = rsp.len().min(st.data_buf.len());
                    st.data_buf[..copy_len].copy_from_slice(&rsp[..copy_len]);
                    // Clear START immediately: synchronous execution is complete.
                    st.ctrl_start = 0;
                    st.ctrl_sts &= !(1 << 0);
                }
            }
            REG_CTRL_INT_ENABLE => st.ctrl_int_enable = val,
            REG_CTRL_INT_STS => st.ctrl_int_sts &= !val,
            REG_CTRL_CMD_SIZE => st.cmd_size = val,
            REG_CTRL_CMD_LADDR => {
                st.cmd_addr = (st.cmd_addr & 0xFFFF_FFFF_0000_0000) | u64::from(val);
            }
            REG_CTRL_CMD_HADDR => {
                st.cmd_addr = (st.cmd_addr & 0x0000_0000_FFFF_FFFF) | (u64::from(val) << 32);
            }
            REG_CTRL_RSP_SIZE => st.rsp_size = val,
            REG_CTRL_RSP_LADDR => {
                st.rsp_addr = (st.rsp_addr & 0xFFFF_FFFF_0000_0000) | u64::from(val);
            }
            REG_CTRL_RSP_HADDR => {
                st.rsp_addr = (st.rsp_addr & 0x0000_0000_FFFF_FFFF) | (u64::from(val) << 32);
            }
            _ => {}
        }
    }
}

impl MmioDevice for TpmCrb {
    fn read(&self, offset: u64, data: &mut [u8]) {
        if offset >= TPM_CRB_LEN {
            data.fill(0xFF);
            return;
        }
        let loc = (offset >> 12) as u8;
        let reg = (offset & 0xFFF) as usize;
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());

        if reg >= CRB_DATA_OFFSET {
            let start = reg - CRB_DATA_OFFSET;
            let end = (start + data.len()).min(st.data_buf.len());
            let n = end.saturating_sub(start);
            data[..n].copy_from_slice(&st.data_buf[start..start + n]);
            data[n..].fill(0);
            return;
        }

        // Assemble bytes from 32-bit aligned register reads (supports 1/2/4/8-byte accesses).
        let mut i = 0;
        while i < data.len() {
            let cur = reg + i;
            let aligned = cur & !3;
            let byte_off = cur & 3;
            let word = Self::read_reg_u32(&st, loc, aligned).to_le_bytes();
            let take = (4 - byte_off).min(data.len() - i);
            data[i..i + take].copy_from_slice(&word[byte_off..byte_off + take]);
            i += take;
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        if offset >= TPM_CRB_LEN {
            return;
        }
        let loc = (offset >> 12) as u8;
        let reg = (offset & 0xFFF) as usize;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());

        if reg >= CRB_DATA_OFFSET {
            let start = reg - CRB_DATA_OFFSET;
            let end = (start + data.len()).min(st.data_buf.len());
            let n = end.saturating_sub(start);
            st.data_buf[start..start + n].copy_from_slice(&data[..n]);
            return;
        }

        let mut i = 0;
        while i < data.len() {
            let cur = reg + i;
            let aligned = cur & !3;
            let byte_off = cur & 3;
            let take = (4 - byte_off).min(data.len() - i);
            let mut word = if take == 4 {
                [0u8; 4]
            } else {
                Self::read_reg_u32(&st, loc, aligned).to_le_bytes()
            };
            word[byte_off..byte_off + take].copy_from_slice(&data[i..i + take]);
            self.write_reg_u32(&mut st, loc, aligned, u32::from_le_bytes(word));
            i += take;
        }
    }
}

// ---------------------------------------------------------------------------
// Built-in pure-Rust TPM 2.0 command engine (`SoftTpm2`)
// ---------------------------------------------------------------------------

const TPM_ST_NO_SESSIONS: u16 = 0x8001;
const TPM_ST_SESSIONS: u16 = 0x8002;

const TPM_RC_SUCCESS: u32 = 0x0000_0000;
const TPM_RC_VALUE: u32 = 0x0000_0084;
const TPM_RC_HANDLE: u32 = 0x0000_008B;
const TPM_RC_SIZE: u32 = 0x0000_0095;
const TPM_RC_COMMAND_SIZE: u32 = 0x0000_0142;
const TPM_RC_COMMAND_CODE: u32 = 0x0000_0143;
const TPM_RC_NV_DEFINED: u32 = 0x0000_014C;

const TPM_ALG_RSA: u16 = 0x0001;
const TPM_ALG_SHA1: u16 = 0x0004;
const TPM_ALG_AES: u16 = 0x0006;
const TPM_ALG_KEYEDHASH: u16 = 0x0008;
const TPM_ALG_SHA256: u16 = 0x000B;
const TPM_ALG_ECC: u16 = 0x0023;
const TPM_ALG_NULL: u16 = 0x0010;

const TPM_CAP_ALGS: u32 = 0x0000_0000;
const TPM_CAP_HANDLES: u32 = 0x0000_0001;
const TPM_CAP_COMMANDS: u32 = 0x0000_0002;
const TPM_CAP_PCRS: u32 = 0x0000_0005;
const TPM_CAP_TPM_PROPERTIES: u32 = 0x0000_0006;

const TPM_CC_HIERARCHY_CONTROL: u32 = 0x0000_0121;
const TPM_CC_NV_UNDEFINE_SPACE: u32 = 0x0000_0122;
const TPM_CC_CLEAR: u32 = 0x0000_0126;
const TPM_CC_CLEAR_CONTROL: u32 = 0x0000_0127;
const TPM_CC_HIERARCHY_CHANGE_AUTH: u32 = 0x0000_0129;
const TPM_CC_NV_DEFINE_SPACE: u32 = 0x0000_012A;
const TPM_CC_NV_WRITE: u32 = 0x0000_0137;
const TPM_CC_SELF_TEST: u32 = 0x0000_0143;
const TPM_CC_STARTUP: u32 = 0x0000_0144;
const TPM_CC_SHUTDOWN: u32 = 0x0000_0145;
const TPM_CC_NV_READ: u32 = 0x0000_014E;
const TPM_CC_FLUSH_CONTEXT: u32 = 0x0000_0165;
const TPM_CC_NV_READ_PUBLIC: u32 = 0x0000_0169;
const TPM_CC_GET_CAPABILITY: u32 = 0x0000_017A;
const TPM_CC_GET_RANDOM: u32 = 0x0000_017B;
const TPM_CC_GET_TEST_RESULT: u32 = 0x0000_017C;
const TPM_CC_HASH: u32 = 0x0000_017D;
const TPM_CC_PCR_READ: u32 = 0x0000_017E;
const TPM_CC_READ_CLOCK: u32 = 0x0000_0181;
const TPM_CC_PCR_EXTEND: u32 = 0x0000_0182;

const TPM_SU_CLEAR: u16 = 0x0000;
const PCR_COUNT: usize = 24;

/// Sorted `TPMA_CC` table: command code in bits 15:0, `cHandles` in bits 27:25.
const SUPPORTED_CC_ATTRS: &[u32] = &[
    TPM_CC_HIERARCHY_CONTROL | (1 << 25),
    TPM_CC_NV_UNDEFINE_SPACE | (2 << 25),
    TPM_CC_CLEAR | (1 << 25),
    TPM_CC_CLEAR_CONTROL | (1 << 25),
    TPM_CC_HIERARCHY_CHANGE_AUTH | (1 << 25),
    TPM_CC_NV_DEFINE_SPACE | (1 << 25),
    TPM_CC_NV_WRITE | (2 << 25),
    TPM_CC_SELF_TEST,
    TPM_CC_STARTUP,
    TPM_CC_SHUTDOWN,
    TPM_CC_NV_READ | (2 << 25),
    TPM_CC_FLUSH_CONTEXT,
    TPM_CC_NV_READ_PUBLIC | (1 << 25),
    TPM_CC_GET_CAPABILITY,
    TPM_CC_GET_RANDOM,
    TPM_CC_GET_TEST_RESULT,
    TPM_CC_HASH,
    TPM_CC_PCR_READ,
    TPM_CC_READ_CLOCK,
    TPM_CC_PCR_EXTEND | (1 << 25),
];

struct NvEntry {
    name_alg: u16,
    attributes: u32,
    auth_policy: Vec<u8>,
    data: Vec<u8>,
}

struct SoftTpmState {
    pcr_sha1: [[u8; 20]; PCR_COUNT],
    pcr_sha256: [[u8; 32]; PCR_COUNT],
    pcr_update_counter: u32,
    reset_count: u32,
    restart_count: u32,
    clock_ms: u64,
    rng_key: [u8; 32],
    rng_counter: u64,
    nv: BTreeMap<u32, NvEntry>,
}

impl SoftTpmState {
    fn new() -> Self {
        // Seed internal SHA-256 CTR-DRBG from OS-randomized hashers + timestamp.
        let mut seed = [0u8; 32];
        for chunk in seed.as_chunks_mut::<8>().0 {
            let mut h = RandomState::new().build_hasher();
            h.write_u64(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(0),
            );
            chunk.copy_from_slice(&h.finish().to_le_bytes());
        }
        Self {
            pcr_sha1: [[0u8; 20]; PCR_COUNT],
            pcr_sha256: [[0u8; 32]; PCR_COUNT],
            pcr_update_counter: 1,
            reset_count: 1,
            restart_count: 0,
            clock_ms: 0,
            rng_key: sha256(&seed),
            rng_counter: 0,
            nv: BTreeMap::new(),
        }
    }

    fn random_bytes(&mut self, len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let mut input = [0u8; 40];
            input[..32].copy_from_slice(&self.rng_key);
            input[32..40].copy_from_slice(&self.rng_counter.to_le_bytes());
            self.rng_counter = self.rng_counter.wrapping_add(1);
            let block = sha256(&input);
            let need = (len - out.len()).min(32);
            out.extend_from_slice(&block[..need]);
        }
        out
    }
}

/// Pure-Rust TPM 2.0 software backend implementing the command subset needed
/// by OVMF, Linux `tpm_crb`, and Windows 10/11 `tpm.sys` / Setup.
pub struct SoftTpm2 {
    state: Mutex<SoftTpmState>,
}

impl Default for SoftTpm2 {
    fn default() -> Self {
        Self::new()
    }
}

impl SoftTpm2 {
    pub fn new() -> Self {
        Self { state: Mutex::new(SoftTpmState::new()) }
    }

    /// Read current SHA-256 PCR value (useful for tests/diagnostics).
    pub fn pcr_sha256(&self, index: usize) -> [u8; 32] {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).pcr_sha256[index]
    }
}

impl TpmBackend for SoftTpm2 {
    fn execute(&self, cmd: &[u8]) -> Vec<u8> {
        if cmd.len() < 10 {
            return rsp_error(TPM_RC_COMMAND_SIZE);
        }
        let tag = read_be_u16(cmd, 0);
        let declared_size = read_be_u32(cmd, 2) as usize;
        let cc = read_be_u32(cmd, 6);
        if declared_size < 10 || declared_size > cmd.len() {
            return rsp_error(TPM_RC_COMMAND_SIZE);
        }
        let body = &cmd[10..declared_size];
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.clock_ms = st.clock_ms.wrapping_add(1);

        let result = match cc {
            TPM_CC_STARTUP => handle_startup(&mut st, body),
            TPM_CC_SHUTDOWN => Ok((Vec::new(), Vec::new())),
            TPM_CC_SELF_TEST => Ok((Vec::new(), Vec::new())),
            TPM_CC_GET_TEST_RESULT => {
                let mut p = Vec::with_capacity(6);
                p.extend_from_slice(&0u16.to_be_bytes()); // empty outData
                p.extend_from_slice(&TPM_RC_SUCCESS.to_be_bytes());
                Ok((Vec::new(), p))
            }
            TPM_CC_GET_RANDOM => handle_get_random(&mut st, body),
            TPM_CC_READ_CLOCK => handle_read_clock(&st),
            TPM_CC_GET_CAPABILITY => handle_get_capability(&st, body),
            TPM_CC_PCR_READ => handle_pcr_read(&st, body),
            TPM_CC_PCR_EXTEND => handle_pcr_extend(&mut st, tag, body),
            TPM_CC_HASH => handle_hash(body),
            TPM_CC_NV_DEFINE_SPACE => handle_nv_define_space(&mut st, tag, body),
            TPM_CC_NV_READ_PUBLIC => handle_nv_read_public(&st, body),
            TPM_CC_NV_WRITE => handle_nv_write(&mut st, tag, body),
            TPM_CC_NV_READ => handle_nv_read(&st, tag, body),
            TPM_CC_NV_UNDEFINE_SPACE => handle_nv_undefine_space(&mut st, tag, body),
            TPM_CC_CLEAR => {
                st.nv.clear();
                Ok((Vec::new(), Vec::new()))
            }
            TPM_CC_CLEAR_CONTROL
            | TPM_CC_HIERARCHY_CONTROL
            | TPM_CC_HIERARCHY_CHANGE_AUTH
            | TPM_CC_FLUSH_CONTEXT => Ok((Vec::new(), Vec::new())),
            _ => {
                debug!("SoftTpm2: unsupported command code {cc:#010x}");
                Err(TPM_RC_COMMAND_CODE)
            }
        };

        match result {
            Ok((handles, params)) => rsp_ok(tag, &handles, &params),
            Err(rc) => rsp_error(rc),
        }
    }
}

type CmdResult = Result<(Vec<u8>, Vec<u8>), u32>;

fn rsp_error(rc: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(10);
    out.extend_from_slice(&TPM_ST_NO_SESSIONS.to_be_bytes());
    out.extend_from_slice(&10u32.to_be_bytes());
    out.extend_from_slice(&rc.to_be_bytes());
    out
}

fn rsp_ok(req_tag: u16, handles: &[u8], params: &[u8]) -> Vec<u8> {
    if req_tag == TPM_ST_SESSIONS {
        // Header (10) + handles + parameterSize (4) + params + empty session (5).
        let total = 10 + handles.len() + 4 + params.len() + 5;
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&TPM_ST_SESSIONS.to_be_bytes());
        out.extend_from_slice(&(total as u32).to_be_bytes());
        out.extend_from_slice(&TPM_RC_SUCCESS.to_be_bytes());
        out.extend_from_slice(handles);
        out.extend_from_slice(&(params.len() as u32).to_be_bytes());
        out.extend_from_slice(params);
        // Empty PWAP response session: nonceSize=0 (u16), attrs=0 (u8), hmacSize=0 (u16).
        out.extend_from_slice(&[0, 0, 0, 0, 0]);
        out
    } else {
        let total = 10 + handles.len() + params.len();
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&TPM_ST_NO_SESSIONS.to_be_bytes());
        out.extend_from_slice(&(total as u32).to_be_bytes());
        out.extend_from_slice(&TPM_RC_SUCCESS.to_be_bytes());
        out.extend_from_slice(handles);
        out.extend_from_slice(params);
        out
    }
}

fn skip_auth_area(tag: u16, body: &[u8], offset: usize) -> Result<usize, u32> {
    if tag != TPM_ST_SESSIONS {
        return Ok(offset);
    }
    if offset + 4 > body.len() {
        return Err(TPM_RC_COMMAND_SIZE);
    }
    let auth_size = read_be_u32(body, offset) as usize;
    let next = offset + 4 + auth_size;
    if next > body.len() {
        return Err(TPM_RC_COMMAND_SIZE);
    }
    Ok(next)
}

fn handle_startup(st: &mut SoftTpmState, body: &[u8]) -> CmdResult {
    if body.len() < 2 {
        return Err(TPM_RC_COMMAND_SIZE);
    }
    let su_type = read_be_u16(body, 0);
    if su_type == TPM_SU_CLEAR {
        st.pcr_sha1 = [[0u8; 20]; PCR_COUNT];
        st.pcr_sha256 = [[0u8; 32]; PCR_COUNT];
        st.pcr_update_counter = st.pcr_update_counter.wrapping_add(1);
        st.reset_count = st.reset_count.wrapping_add(1);
    } else {
        st.restart_count = st.restart_count.wrapping_add(1);
    }
    Ok((Vec::new(), Vec::new()))
}

fn handle_get_random(st: &mut SoftTpmState, body: &[u8]) -> CmdResult {
    if body.len() < 2 {
        return Err(TPM_RC_COMMAND_SIZE);
    }
    let requested = (read_be_u16(body, 0) as usize).min(64);
    let bytes = st.random_bytes(requested);
    let mut p = Vec::with_capacity(2 + bytes.len());
    p.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    p.extend_from_slice(&bytes);
    Ok((Vec::new(), p))
}

fn handle_read_clock(st: &SoftTpmState) -> CmdResult {
    let mut p = Vec::with_capacity(25);
    p.extend_from_slice(&st.clock_ms.to_be_bytes()); // time
    p.extend_from_slice(&st.clock_ms.to_be_bytes()); // clock
    p.extend_from_slice(&st.reset_count.to_be_bytes());
    p.extend_from_slice(&st.restart_count.to_be_bytes());
    p.push(1); // safe = YES
    Ok((Vec::new(), p))
}

fn handle_get_capability(st: &SoftTpmState, body: &[u8]) -> CmdResult {
    if body.len() < 12 {
        return Err(TPM_RC_COMMAND_SIZE);
    }
    let capability = read_be_u32(body, 0);
    let property = read_be_u32(body, 4);
    let count = read_be_u32(body, 8) as usize;

    let mut data = Vec::new();
    let mut more_data = 0u8;

    match capability {
        TPM_CAP_ALGS => {
            const ALGS: &[(u16, u32)] = &[
                (TPM_ALG_RSA, 0x0000_0001),       // asymmetric
                (TPM_ALG_SHA1, 0x0000_0004),      // hash
                (TPM_ALG_AES, 0x0000_0002),       // symmetric
                (TPM_ALG_KEYEDHASH, 0x0000_000C), // hash + object
                (TPM_ALG_SHA256, 0x0000_0004),    // hash
                (TPM_ALG_ECC, 0x0000_0001),       // asymmetric
            ];
            let matching: Vec<_> = ALGS.iter().filter(|(a, _)| u32::from(*a) >= property).collect();
            let take = matching.len().min(count);
            if matching.len() > take {
                more_data = 1;
            }
            data.extend_from_slice(&(take as u32).to_be_bytes());
            for (alg, props) in &matching[..take] {
                data.extend_from_slice(&alg.to_be_bytes());
                data.extend_from_slice(&props.to_be_bytes());
            }
        }
        TPM_CAP_HANDLES => {
            let mut handles: Vec<u32> = Vec::new();
            let hr_type = property & 0xFF00_0000;
            if hr_type == 0x0100_0000 {
                // NV Index handles
                handles.extend(st.nv.keys().copied().filter(|&h| h >= property));
            }
            let take = handles.len().min(count);
            if handles.len() > take {
                more_data = 1;
            }
            data.extend_from_slice(&(take as u32).to_be_bytes());
            for h in &handles[..take] {
                data.extend_from_slice(&h.to_be_bytes());
            }
        }
        TPM_CAP_COMMANDS => {
            let matching: Vec<u32> = SUPPORTED_CC_ATTRS
                .iter()
                .copied()
                .filter(|&cc| (cc & 0xFFFF) >= (property & 0xFFFF))
                .collect();
            let take = matching.len().min(count);
            if matching.len() > take {
                more_data = 1;
            }
            data.extend_from_slice(&(take as u32).to_be_bytes());
            for cc in &matching[..take] {
                data.extend_from_slice(&cc.to_be_bytes());
            }
        }
        TPM_CAP_PCRS => {
            // Report SHA-1 and SHA-256 PCR banks (24 PCRs each).
            let banks: &[(u16, [u8; 3])] = &[
                (TPM_ALG_SHA1, [0xFF, 0xFF, 0xFF]),
                (TPM_ALG_SHA256, [0xFF, 0xFF, 0xFF]),
            ];
            let take = banks.len().min(count.max(1));
            data.extend_from_slice(&(take as u32).to_be_bytes());
            for (alg, mask) in &banks[..take] {
                data.extend_from_slice(&alg.to_be_bytes());
                data.push(3);
                data.extend_from_slice(mask);
            }
        }
        TPM_CAP_TPM_PROPERTIES => {
            let props = tpm_properties(st);
            let matching: Vec<(u32, u32)> =
                props.into_iter().filter(|&(tag, _)| tag >= property).collect();
            let take = matching.len().min(count);
            if matching.len() > take {
                more_data = 1;
            }
            data.extend_from_slice(&(take as u32).to_be_bytes());
            for (tag, val) in &matching[..take] {
                data.extend_from_slice(&tag.to_be_bytes());
                data.extend_from_slice(&val.to_be_bytes());
            }
        }
        _ => return Err(TPM_RC_VALUE),
    }

    let mut p = Vec::with_capacity(5 + data.len());
    p.push(more_data);
    p.extend_from_slice(&capability.to_be_bytes());
    p.extend_from_slice(&data);
    Ok((Vec::new(), p))
}

fn tpm_properties(st: &SoftTpmState) -> Vec<(u32, u32)> {
    let cc_count = SUPPORTED_CC_ATTRS.len() as u32;
    vec![
        // PT_FIXED (0x100..0x12A)
        (0x100, u32::from_be_bytes(*b"2.0\0")), // PT_FAMILY_INDICATOR
        (0x101, 0),                             // PT_LEVEL
        (0x102, 159),                           // PT_REVISION (1.59)
        (0x103, 1),                             // PT_DAY_OF_YEAR
        (0x104, 2025),                          // PT_YEAR
        (0x105, u32::from_be_bytes(*b"MYVM")),  // PT_MANUFACTURER
        (0x106, u32::from_be_bytes(*b"MyVM")),  // PT_VENDOR_STRING_1
        (0x107, u32::from_be_bytes(*b" TPM")),  // PT_VENDOR_STRING_2
        (0x108, u32::from_be_bytes(*b" 2.0")),  // PT_VENDOR_STRING_3
        (0x109, 0),                             // PT_VENDOR_STRING_4
        (0x10A, 1),                             // PT_VENDOR_TPM_TYPE
        (0x10B, 0x0001_0000),                   // PT_FIRMWARE_VERSION_1
        (0x10C, 0x0000_0001),                   // PT_FIRMWARE_VERSION_2
        (0x10D, 1024),                          // PT_INPUT_BUFFER
        (0x10E, 3),                             // PT_HR_TRANSIENT_MIN
        (0x10F, 7),                             // PT_HR_PERSISTENT_MIN
        (0x110, 3),                             // PT_HR_LOADED_MIN
        (0x111, 64),                            // PT_ACTIVE_SESSIONS_MAX
        (0x112, PCR_COUNT as u32),              // PT_PCR_COUNT
        (0x113, 3),                             // PT_PCR_SELECT_MIN
        (0x114, 0x0000_FFFF),                   // PT_CONTEXT_GAP_MAX
        (0x116, u32::from(TPM_ALG_SHA256)),     // PT_CONTEXT_HASH
        (0x117, u32::from(TPM_ALG_AES)),        // PT_CONTEXT_SYM
        (0x118, 128),                           // PT_CONTEXT_SYM_SIZE
        (0x119, 0xFF),                          // PT_ORDERLY_COUNT
        (0x11A, CRB_DATA_BUFFER_SIZE as u32),   // PT_MAX_COMMAND_SIZE
        (0x11B, CRB_DATA_BUFFER_SIZE as u32),   // PT_MAX_RESPONSE_SIZE
        (0x11C, 32),                            // PT_MAX_DIGEST
        (0x11D, 1024),                          // PT_MAX_OBJECT_CONTEXT
        (0x11E, 512),                           // PT_MAX_SESSION_CONTEXT
        (0x11F, u32::from_be_bytes(*b"2.0\0")), // PT_PS_FAMILY_INDICATOR
        (0x120, 0),                             // PT_PS_LEVEL
        (0x121, 0x0104),                        // PT_PS_REVISION
        (0x122, 1),                             // PT_PS_DAY_OF_YEAR
        (0x123, 2025),                          // PT_PS_YEAR
        (0x124, 128),                           // PT_SPLIT_MAX
        (0x125, cc_count),                      // PT_TOTAL_COMMANDS
        (0x126, cc_count),                      // PT_LIBRARY_COMMANDS
        (0x127, 0),                             // PT_VENDOR_COMMANDS
        (0x128, 2048),                          // PT_NV_BUFFER_MAX
        (0x129, 0),                             // PT_MODES
        (0x12A, 1024),                          // PT_MAX_CAP_BUFFER
        // PT_VAR (0x200..0x20F)
        (0x200, 0),                             // PT_PERMANENT
        (0x201, 0x8000_000F),                   // PT_STARTUP_CLEAR (ph/sh/eh/phNV/orderly)
        (0x202, st.nv.len() as u32),            // PT_HR_NV_INDEX
        (0x203, 0),                             // PT_HR_LOADED
        (0x204, 64),                            // PT_HR_LOADED_AVAIL
        (0x205, 0),                             // PT_HR_ACTIVE
        (0x206, 64),                            // PT_HR_ACTIVE_AVAIL
        (0x207, 64),                            // PT_HR_TRANSIENT_AVAIL
        (0x208, 0),                             // PT_HR_PERSISTENT
        (0x209, 64),                            // PT_HR_PERSISTENT_AVAIL
        (0x20A, 64),                            // PT_NV_COUNTERS
        (0x20B, 64),                            // PT_NV_COUNTERS_AVAIL
        (0x20C, 0),                             // PT_ALGORITHM_SET
        (0x20D, 0),                             // PT_LOADED_CURVES
        (0x20E, 0),                             // PT_LOCKOUT_COUNTER
        (0x20F, 32),                            // PT_MAX_AUTH_FAIL
    ]
}

fn handle_pcr_read(st: &SoftTpmState, body: &[u8]) -> CmdResult {
    if body.len() < 4 {
        return Err(TPM_RC_COMMAND_SIZE);
    }
    let count = read_be_u32(body, 0) as usize;
    let mut off = 4;
    let mut sel_out = Vec::new();
    let mut digests: Vec<&[u8]> = Vec::new();
    let mut out_sel_count = 0u32;

    for _ in 0..count {
        if off + 3 > body.len() {
            return Err(TPM_RC_COMMAND_SIZE);
        }
        let alg = read_be_u16(body, off);
        let sz = body[off + 2] as usize;
        off += 3;
        if off + sz > body.len() {
            return Err(TPM_RC_COMMAND_SIZE);
        }
        let sel_bytes = &body[off..off + sz];
        off += sz;

        let mut out_mask = vec![0u8; sz];
        if alg == TPM_ALG_SHA1 || alg == TPM_ALG_SHA256 {
            for pcr in 0..PCR_COUNT.min(sz * 8) {
                if sel_bytes[pcr / 8] & (1 << (pcr % 8)) != 0 {
                    // Cap at 8 digests per TPM2_PCR_Read call per spec.
                    if digests.len() < 8 {
                        out_mask[pcr / 8] |= 1 << (pcr % 8);
                        if alg == TPM_ALG_SHA1 {
                            digests.push(&st.pcr_sha1[pcr]);
                        } else {
                            digests.push(&st.pcr_sha256[pcr]);
                        }
                    }
                }
            }
        }
        sel_out.extend_from_slice(&alg.to_be_bytes());
        sel_out.push(sz as u8);
        sel_out.extend_from_slice(&out_mask);
        out_sel_count += 1;
    }

    let mut p = Vec::new();
    p.extend_from_slice(&st.pcr_update_counter.to_be_bytes());
    p.extend_from_slice(&out_sel_count.to_be_bytes());
    p.extend_from_slice(&sel_out);
    p.extend_from_slice(&(digests.len() as u32).to_be_bytes());
    for d in digests {
        p.extend_from_slice(&(d.len() as u16).to_be_bytes());
        p.extend_from_slice(d);
    }
    Ok((Vec::new(), p))
}

fn handle_pcr_extend(st: &mut SoftTpmState, tag: u16, body: &[u8]) -> CmdResult {
    if body.len() < 4 {
        return Err(TPM_RC_COMMAND_SIZE);
    }
    let pcr_handle = read_be_u32(body, 0) as usize;
    if pcr_handle >= PCR_COUNT {
        return Err(TPM_RC_HANDLE);
    }
    let mut off = skip_auth_area(tag, body, 4)?;
    if off + 4 > body.len() {
        return Err(TPM_RC_COMMAND_SIZE);
    }
    let count = read_be_u32(body, off) as usize;
    off += 4;
    for _ in 0..count {
        if off + 2 > body.len() {
            return Err(TPM_RC_COMMAND_SIZE);
        }
        let alg = read_be_u16(body, off);
        off += 2;
        match alg {
            TPM_ALG_SHA1 => {
                if off + 20 > body.len() {
                    return Err(TPM_RC_COMMAND_SIZE);
                }
                let mut buf = [0u8; 40];
                buf[..20].copy_from_slice(&st.pcr_sha1[pcr_handle]);
                buf[20..40].copy_from_slice(&body[off..off + 20]);
                st.pcr_sha1[pcr_handle] = sha1(&buf);
                off += 20;
            }
            TPM_ALG_SHA256 => {
                if off + 32 > body.len() {
                    return Err(TPM_RC_COMMAND_SIZE);
                }
                let mut buf = [0u8; 64];
                buf[..32].copy_from_slice(&st.pcr_sha256[pcr_handle]);
                buf[32..64].copy_from_slice(&body[off..off + 32]);
                st.pcr_sha256[pcr_handle] = sha256(&buf);
                off += 32;
            }
            _ => return Err(TPM_RC_VALUE),
        }
    }
    st.pcr_update_counter = st.pcr_update_counter.wrapping_add(1);
    Ok((Vec::new(), Vec::new()))
}

fn handle_hash(body: &[u8]) -> CmdResult {
    if body.len() < 2 {
        return Err(TPM_RC_COMMAND_SIZE);
    }
    let data_len = read_be_u16(body, 0) as usize;
    if 2 + data_len + 6 > body.len() {
        return Err(TPM_RC_COMMAND_SIZE);
    }
    let data = &body[2..2 + data_len];
    let hash_alg = read_be_u16(body, 2 + data_len);
    let hierarchy = read_be_u32(body, 4 + data_len);
    let digest: Vec<u8> = match hash_alg {
        TPM_ALG_SHA1 => sha1(data).to_vec(),
        TPM_ALG_SHA256 => sha256(data).to_vec(),
        _ => return Err(TPM_RC_VALUE),
    };
    let mut p = Vec::new();
    p.extend_from_slice(&(digest.len() as u16).to_be_bytes());
    p.extend_from_slice(&digest);
    // TPMT_TK_HASHCHECK: tag = TPM_ST_HASHCHECK (0x8024), hierarchy, empty digest.
    p.extend_from_slice(&0x8024u16.to_be_bytes());
    p.extend_from_slice(&hierarchy.to_be_bytes());
    p.extend_from_slice(&0u16.to_be_bytes());
    Ok((Vec::new(), p))
}

fn handle_nv_define_space(st: &mut SoftTpmState, tag: u16, body: &[u8]) -> CmdResult {
    // Handle: authHandle (4), auth area, TPM2B_AUTH, TPM2B_NV_PUBLIC.
    let mut off = skip_auth_area(tag, body, 4)?;
    if off + 2 > body.len() {
        return Err(TPM_RC_COMMAND_SIZE);
    }
    let auth_len = read_be_u16(body, off) as usize;
    off += 2 + auth_len;
    if off + 2 > body.len() {
        return Err(TPM_RC_COMMAND_SIZE);
    }
    let pub_len = read_be_u16(body, off) as usize;
    off += 2;
    if off + pub_len > body.len() || pub_len < 14 {
        return Err(TPM_RC_COMMAND_SIZE);
    }
    let pub_bytes = &body[off..off + pub_len];
    let nv_index = read_be_u32(pub_bytes, 0);
    let name_alg = read_be_u16(pub_bytes, 4);
    let attributes = read_be_u32(pub_bytes, 6);
    let policy_len = read_be_u16(pub_bytes, 10) as usize;
    if 12 + policy_len + 2 > pub_bytes.len() {
        return Err(TPM_RC_SIZE);
    }
    let auth_policy = pub_bytes[12..12 + policy_len].to_vec();
    let data_size = read_be_u16(pub_bytes, 12 + policy_len) as usize;
    if data_size > 2048 {
        return Err(TPM_RC_SIZE);
    }
    if st.nv.contains_key(&nv_index) {
        return Err(TPM_RC_NV_DEFINED);
    }
    st.nv.insert(
        nv_index,
        NvEntry { name_alg, attributes, auth_policy, data: vec![0u8; data_size] },
    );
    Ok((Vec::new(), Vec::new()))
}

fn handle_nv_read_public(st: &SoftTpmState, body: &[u8]) -> CmdResult {
    if body.len() < 4 {
        return Err(TPM_RC_COMMAND_SIZE);
    }
    let nv_index = read_be_u32(body, 0);
    let Some(entry) = st.nv.get(&nv_index) else {
        return Err(TPM_RC_HANDLE);
    };
    let mut pub_area = Vec::new();
    pub_area.extend_from_slice(&nv_index.to_be_bytes());
    pub_area.extend_from_slice(&entry.name_alg.to_be_bytes());
    pub_area.extend_from_slice(&entry.attributes.to_be_bytes());
    pub_area.extend_from_slice(&(entry.auth_policy.len() as u16).to_be_bytes());
    pub_area.extend_from_slice(&entry.auth_policy);
    pub_area.extend_from_slice(&(entry.data.len() as u16).to_be_bytes());

    let mut name = Vec::new();
    if entry.name_alg == TPM_ALG_SHA256 {
        name.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
        name.extend_from_slice(&sha256(&pub_area));
    } else if entry.name_alg == TPM_ALG_SHA1 {
        name.extend_from_slice(&TPM_ALG_SHA1.to_be_bytes());
        name.extend_from_slice(&sha1(&pub_area));
    } else {
        name.extend_from_slice(&TPM_ALG_NULL.to_be_bytes());
    }

    let mut p = Vec::new();
    p.extend_from_slice(&(pub_area.len() as u16).to_be_bytes());
    p.extend_from_slice(&pub_area);
    p.extend_from_slice(&(name.len() as u16).to_be_bytes());
    p.extend_from_slice(&name);
    Ok((Vec::new(), p))
}

fn handle_nv_write(st: &mut SoftTpmState, tag: u16, body: &[u8]) -> CmdResult {
    // Handles: authHandle (4), nvIndex (4).
    if body.len() < 8 {
        return Err(TPM_RC_COMMAND_SIZE);
    }
    let nv_index = read_be_u32(body, 4);
    let off = skip_auth_area(tag, body, 8)?;
    if off + 2 > body.len() {
        return Err(TPM_RC_COMMAND_SIZE);
    }
    let data_len = read_be_u16(body, off) as usize;
    if off + 2 + data_len + 2 > body.len() {
        return Err(TPM_RC_COMMAND_SIZE);
    }
    let write_data = &body[off + 2..off + 2 + data_len];
    let write_offset = read_be_u16(body, off + 2 + data_len) as usize;
    let Some(entry) = st.nv.get_mut(&nv_index) else {
        return Err(TPM_RC_HANDLE);
    };
    if write_offset + data_len > entry.data.len() {
        return Err(TPM_RC_SIZE);
    }
    entry.data[write_offset..write_offset + data_len].copy_from_slice(write_data);
    entry.attributes |= 1 << 29; // TPMA_NV_WRITTEN
    Ok((Vec::new(), Vec::new()))
}

fn handle_nv_read(st: &SoftTpmState, tag: u16, body: &[u8]) -> CmdResult {
    if body.len() < 8 {
        return Err(TPM_RC_COMMAND_SIZE);
    }
    let nv_index = read_be_u32(body, 4);
    let off = skip_auth_area(tag, body, 8)?;
    if off + 4 > body.len() {
        return Err(TPM_RC_COMMAND_SIZE);
    }
    let size = read_be_u16(body, off) as usize;
    let read_offset = read_be_u16(body, off + 2) as usize;
    let Some(entry) = st.nv.get(&nv_index) else {
        return Err(TPM_RC_HANDLE);
    };
    if read_offset + size > entry.data.len() {
        return Err(TPM_RC_SIZE);
    }
    let slice = &entry.data[read_offset..read_offset + size];
    let mut p = Vec::with_capacity(2 + slice.len());
    p.extend_from_slice(&(slice.len() as u16).to_be_bytes());
    p.extend_from_slice(slice);
    Ok((Vec::new(), p))
}

fn handle_nv_undefine_space(st: &mut SoftTpmState, _tag: u16, body: &[u8]) -> CmdResult {
    if body.len() < 8 {
        return Err(TPM_RC_COMMAND_SIZE);
    }
    let nv_index = read_be_u32(body, 4);
    st.nv.remove(&nv_index).ok_or(TPM_RC_HANDLE)?;
    Ok((Vec::new(), Vec::new()))
}

fn read_be_u16(b: &[u8], off: usize) -> u16 {
    u16::from_be_bytes([b[off], b[off + 1]])
}

fn read_be_u32(b: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

// ---------------------------------------------------------------------------
// Minimal pure-Rust SHA-256 and SHA-1 (FIPS 180-4) for PCR_Extend / Hash
// ---------------------------------------------------------------------------

fn sha256(msg: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let mut padded = Vec::with_capacity((msg.len() + 9).next_multiple_of(64));
    padded.extend_from_slice(msg);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&((msg.len() as u64) * 8).to_be_bytes());

    for block in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn sha1(msg: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut padded = Vec::with_capacity((msg.len() + 9).next_multiple_of(64));
    padded.extend_from_slice(msg);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&((msg.len() as u64) * 8).to_be_bytes());

    for block in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e]) {
            *slot = slot.wrapping_add(delta);
        }
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_u32(dev: &TpmCrb, off: u64) -> u32 {
        let mut b = [0u8; 4];
        dev.read(off, &mut b);
        u32::from_le_bytes(b)
    }

    fn write_u32(dev: &TpmCrb, off: u64, v: u32) {
        dev.write(off, &v.to_le_bytes());
    }

    fn send_cmd(dev: &TpmCrb, cmd: &[u8]) -> Vec<u8> {
        dev.write(CRB_DATA_OFFSET as u64, cmd);
        write_u32(dev, REG_CTRL_START as u64, 1);
        assert_eq!(read_u32(dev, REG_CTRL_START as u64), 0, "START clears synchronously");
        let mut hdr = [0u8; 10];
        dev.read(CRB_DATA_OFFSET as u64, &mut hdr);
        let size = read_be_u32(&hdr, 2) as usize;
        let mut rsp = vec![0u8; size];
        dev.read(CRB_DATA_OFFSET as u64, &mut rsp);
        rsp
    }

    fn build_cmd(tag: u16, cc: u32, body: &[u8]) -> Vec<u8> {
        let size = (10 + body.len()) as u32;
        let mut out = Vec::with_capacity(size as usize);
        out.extend_from_slice(&tag.to_be_bytes());
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(&cc.to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn sha256_and_sha1_match_nist_vectors() {
        // FIPS 180-4 "abc"
        assert_eq!(
            sha256(b"abc"),
            [
                0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae, 0x22, 0x23,
                0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61, 0xf2, 0x00, 0x15, 0xad,
            ]
        );
        assert_eq!(
            sha1(b"abc"),
            [
                0xa9, 0x99, 0x3e, 0x36, 0x47, 0x06, 0x81, 0x6a, 0xba, 0x3e,
                0x25, 0x71, 0x78, 0x50, 0xc2, 0x6c, 0x9c, 0xd0, 0xd8, 0x9d,
            ]
        );
    }

    #[test]
    fn crb_locality_and_control_area_protocol() {
        let crb = TpmCrb::with_soft_tpm();
        assert_eq!(read_u32(&crb, REG_INTF_ID_LO as u64) & 0x0F, 1, "CRB interface type");
        assert_eq!(read_u32(&crb, REG_CTRL_CMD_SIZE as u64), CRB_DATA_BUFFER_SIZE as u32);
        assert_eq!(read_u32(&crb, REG_CTRL_CMD_LADDR as u64), (TPM_CRB_BASE + 0x80) as u32);
        assert_eq!(read_u32(&crb, REG_CTRL_RSP_LADDR as u64), (TPM_CRB_BASE + 0x80) as u32);

        // Request locality 0, verify LOC_STS.Granted and LOC_STATE.locAssigned.
        write_u32(&crb, REG_LOC_CTRL as u64, 1);
        assert_eq!(read_u32(&crb, REG_LOC_STS as u64) & 1, 1);
        assert_eq!(read_u32(&crb, REG_LOC_STATE as u64) & 0x83, 0x83);

        // goIdle / cmdReady toggle ctrl_sts.tpmIdle and clear ctrl_req bits.
        write_u32(&crb, REG_CTRL_REQ as u64, 1 << 1);
        assert_eq!(read_u32(&crb, REG_CTRL_REQ as u64), 0);
        assert_ne!(read_u32(&crb, REG_CTRL_STS as u64) & (1 << 1), 0);
        write_u32(&crb, REG_CTRL_REQ as u64, 1 << 0);
        assert_eq!(read_u32(&crb, REG_CTRL_REQ as u64), 0);
        assert_eq!(read_u32(&crb, REG_CTRL_STS as u64) & (1 << 1), 0);

        // Relinquish locality 0.
        write_u32(&crb, REG_LOC_CTRL as u64, 1 << 1);
        assert_eq!(read_u32(&crb, REG_LOC_STS as u64) & 1, 0);
    }

    #[test]
    fn tpm2_startup_selftest_capability_random_and_pcr_extend() {
        let soft = Arc::new(SoftTpm2::new());
        let crb = TpmCrb::new(soft.clone());

        // TPM2_Startup(CLEAR)
        let rsp = send_cmd(&crb, &build_cmd(TPM_ST_NO_SESSIONS, TPM_CC_STARTUP, &TPM_SU_CLEAR.to_be_bytes()));
        assert_eq!(read_be_u32(&rsp, 6), TPM_RC_SUCCESS);

        // TPM2_SelfTest(full=1)
        let rsp = send_cmd(&crb, &build_cmd(TPM_ST_NO_SESSIONS, TPM_CC_SELF_TEST, &[1]));
        assert_eq!(read_be_u32(&rsp, 6), TPM_RC_SUCCESS);

        // TPM2_GetCapability(PT_FIXED, 0x100, count=2) -> family "2.0\0"
        let mut cap_body = Vec::new();
        cap_body.extend_from_slice(&TPM_CAP_TPM_PROPERTIES.to_be_bytes());
        cap_body.extend_from_slice(&0x100u32.to_be_bytes());
        cap_body.extend_from_slice(&2u32.to_be_bytes());
        let rsp = send_cmd(&crb, &build_cmd(TPM_ST_NO_SESSIONS, TPM_CC_GET_CAPABILITY, &cap_body));
        assert_eq!(read_be_u32(&rsp, 6), TPM_RC_SUCCESS);
        assert_eq!(rsp[10], 1, "moreData");
        assert_eq!(read_be_u32(&rsp, 15), 2, "returned 2 properties");
        assert_eq!(read_be_u32(&rsp, 19), 0x100);
        assert_eq!(&rsp[23..27], b"2.0\0");

        // TPM2_GetRandom(32)
        let rsp = send_cmd(&crb, &build_cmd(TPM_ST_NO_SESSIONS, TPM_CC_GET_RANDOM, &32u16.to_be_bytes()));
        assert_eq!(read_be_u32(&rsp, 6), TPM_RC_SUCCESS);
        assert_eq!(read_be_u16(&rsp, 10), 32);
        assert!(rsp[12..44].iter().any(|&b| b != 0));

        // TPM2_PCR_Extend(PCR 0, SHA-256 of "abc") with TPM_ST_SESSIONS
        let digest = sha256(b"abc");
        let mut ext = Vec::new();
        ext.extend_from_slice(&0u32.to_be_bytes()); // PCR 0
        ext.extend_from_slice(&9u32.to_be_bytes()); // authSize = 9 (empty PWAP)
        ext.extend_from_slice(&0x4000_0009u32.to_be_bytes()); // TPM_RS_PW
        ext.extend_from_slice(&[0, 0, 0, 0, 0]);
        ext.extend_from_slice(&1u32.to_be_bytes()); // 1 digest
        ext.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
        ext.extend_from_slice(&digest);
        let rsp = send_cmd(&crb, &build_cmd(TPM_ST_SESSIONS, TPM_CC_PCR_EXTEND, &ext));
        assert_eq!(read_be_u16(&rsp, 0), TPM_ST_SESSIONS);
        assert_eq!(read_be_u32(&rsp, 6), TPM_RC_SUCCESS);

        let mut expected_input = [0u8; 64];
        expected_input[32..64].copy_from_slice(&digest);
        let expected_pcr0 = sha256(&expected_input);
        assert_eq!(soft.pcr_sha256(0), expected_pcr0);

        // TPM2_PCR_Read(SHA-256, PCR 0)
        let mut pcr_read = Vec::new();
        pcr_read.extend_from_slice(&1u32.to_be_bytes());
        pcr_read.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
        pcr_read.push(3);
        pcr_read.extend_from_slice(&[0x01, 0x00, 0x00]);
        let rsp = send_cmd(&crb, &build_cmd(TPM_ST_NO_SESSIONS, TPM_CC_PCR_READ, &pcr_read));
        assert_eq!(read_be_u32(&rsp, 6), TPM_RC_SUCCESS);
        // Header (10) + updateCounter (4) + selCount (4) + alg (2) + sz (1) + mask (3) + digestCount (4) + len (2) = 30
        assert_eq!(&rsp[30..62], &expected_pcr0);
    }
}
