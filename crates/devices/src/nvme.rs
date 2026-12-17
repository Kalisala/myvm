//! Multi-queue NVMe 1.4 PCIe controller (`1B36:0010`, class `01:08:02`).
//!
//! Matches QEMU's `nvme` controller identity and supports:
//! - Up to 16 I/O Submission/Completion Queue pairs (`MQES = 255`)
//! - 64-bit PCI MSI + legacy INTx fallback
//! - Full PRP1 / PRP2 / chained PRP List scatter-gather DMA
//! - Command execution off the vCPU thread so doorbell writes never block on host
//!   disk I/O (`PLAN.md` §2), split across three threads:
//!   - an I/O worker (reads, writes, Write Zeroes, and Flush dispatch), FIFO;
//!   - an admin worker (memory-only admin commands), FIFO, never queued behind data I/O;
//!   - a flush worker (host `sync_data`), so a slow flush cannot hold up the queues;
//!   - a background flusher that writes the dirty backlog back about once a second while
//!     the guest is writing, so guest Flushes stay short (`BACKGROUND_FLUSH_INTERVAL`).
//! - Queue generations: a completion is posted only if the controller instance and
//!   the queue pair that the command was fetched under are still live (see [`Ticket`]).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use storage::{BlockBackend, DISK_SECTOR_SIZE, IoWorker};

use crate::irq::IrqLine;
use crate::pci::{
    BarKind, BarSpec, ConfigSpace, Header, MsiSink, PciAddress, PciDevice, PciError, PciInterrupt,
    PciRoot, Region, Type0Function,
};
use crate::{Bus, GuestRam, MmioDevice};

pub const VENDOR_ID: u16 = 0x1B36;
pub const DEVICE_ID: u16 = 0x0010;
pub const REVISION: u8 = 0x02;
/// Mass Storage / Non-Volatile Memory / NVM Express.
pub const CLASS_CODE: u32 = 0x01_08_02;
pub const SUBSYSTEM_VENDOR_ID: u16 = 0x1AF4;
pub const SUBSYSTEM_ID: u16 = 0x1100;
/// Default PCI slot on bus 0 (`00:03.0`).
pub const DEFAULT_ADDRESS: PciAddress = PciAddress { bus: 0, device: 3, function: 0 };
/// BAR0 MMIO window size: 16 KiB (registers + doorbells).
pub const BAR0_SIZE: u64 = 0x4000;

const PAGE_SIZE: usize = 4096;
const MAX_IO_QUEUES: usize = 16;
const MAX_QUEUES: usize = MAX_IO_QUEUES + 1; // 0 = Admin, 1..=16 = I/O
const MQES: u64 = 255; // 256 entries (0-based)

/// Minimum spacing between background flushes of a dirty backlog. OVMF abandons an NVMe
/// command after 5 s, and the host's `FlushFileBuffers` takes longer the more dirty data the
/// file holds. Writing the backlog back about once a second keeps a guest Flush from having
/// to clear a large backlog while the guest waits on it.
const BACKGROUND_FLUSH_INTERVAL: Duration = Duration::from_secs(1);
/// How often the background flusher checks the dirty flag.
const FLUSHER_POLL: Duration = Duration::from_millis(250);

// Controller registers.
const REG_CAP_LO: u64 = 0x00;
const REG_CAP_HI: u64 = 0x04;
const REG_VS: u64 = 0x08;
const REG_INTMS: u64 = 0x0C;
const REG_INTMC: u64 = 0x10;
const REG_CC: u64 = 0x14;
const REG_CSTS: u64 = 0x1C;
const REG_AQA: u64 = 0x24;
const REG_ASQ_LO: u64 = 0x28;
const REG_ASQ_HI: u64 = 0x2C;
const REG_ACQ_LO: u64 = 0x30;
const REG_ACQ_HI: u64 = 0x34;
const DOORBELL_BASE: u64 = 0x1000;

// CAP: MQES=255, CQR=1, TO=20 (10s), DSTRD=0 (4B stride), CSS=NVM (bit 37), MPSMIN=0, MPSMAX=0.
const NVME_CAP: u64 = MQES | (1 << 16) | (20 << 24) | (1 << 37);
const NVME_VS: u64 = 0x0001_0400; // NVMe 1.4.0

const CC_EN: u32 = 1 << 0;
const CC_SHN_MASK: u32 = 0x3 << 14;
const CSTS_RDY: u32 = 1 << 0;
const CSTS_SHST_PROCESSING: u32 = 0x1 << 2;
const CSTS_SHST_COMPLETE: u32 = 0x2 << 2;
const CSTS_SHST_MASK: u32 = 0x3 << 2;

// Admin opcodes.
const ADMIN_DELETE_SQ: u8 = 0x00;
const ADMIN_CREATE_SQ: u8 = 0x01;
const ADMIN_GET_LOG_PAGE: u8 = 0x02;
const ADMIN_DELETE_CQ: u8 = 0x04;
const ADMIN_CREATE_CQ: u8 = 0x05;
const ADMIN_IDENTIFY: u8 = 0x06;
const ADMIN_ABORT: u8 = 0x08;
const ADMIN_SET_FEATURES: u8 = 0x09;
const ADMIN_GET_FEATURES: u8 = 0x0A;
const ADMIN_ASYNC_EVENT_REQ: u8 = 0x0C;

// NVM I/O opcodes.
const NVM_FLUSH: u8 = 0x00;
const NVM_WRITE: u8 = 0x01;
const NVM_READ: u8 = 0x02;
const NVM_WRITE_ZEROES: u8 = 0x08;
const NVM_DATASET_MGMT: u8 = 0x09;

// Status codes (SCT << 8 | SC).
const SC_SUCCESS: u16 = 0x0000;
const SC_INVALID_OPCODE: u16 = 0x0001;
const SC_INVALID_FIELD: u16 = 0x0002;
const SC_DATA_XFER_ERROR: u16 = 0x0004;
const SC_INVALID_NAMESPACE: u16 = 0x000B;
const SC_LBA_OUT_OF_RANGE: u16 = 0x0080;
const SC_INVALID_CQ: u16 = 0x0100;
const SC_INVALID_QID: u16 = 0x0101;
const SC_INVALID_QSIZE: u16 = 0x0102;
const SC_WRITE_FAULT: u16 = 0x0280;
const SC_READ_ERROR: u16 = 0x0281;

#[derive(Clone, Copy)]
struct SqEntry {
    opcode: u8,
    cid: u16,
    nsid: u32,
    prp1: u64,
    prp2: u64,
    cdw10: u32,
    cdw11: u32,
    cdw12: u32,
}

impl SqEntry {
    fn from_bytes(b: &[u8; 64]) -> Self {
        let dw = |i: usize| u32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().unwrap());
        let dw0 = dw(0);
        Self {
            opcode: (dw0 & 0xFF) as u8,
            cid: (dw0 >> 16) as u16,
            nsid: dw(1),
            prp1: u64::from(dw(6)) | (u64::from(dw(7)) << 32),
            prp2: u64::from(dw(8)) | (u64::from(dw(9)) << 32),
            cdw10: dw(10),
            cdw11: dw(11),
            cdw12: dw(12),
        }
    }
}

/// Identity of the controller instance and queue pair a command was fetched under.
/// Generations come from a counter that is never reused, so a retired queue or
/// controller can never be mistaken for a new one that reuses its ids/addresses.
#[derive(Clone, Copy)]
struct Ticket {
    ctrl_gen: u64,
    sqid: usize,
    sq_gen: u64,
    cqid: usize,
    cq_gen: u64,
}

#[derive(Clone, Copy, Default)]
struct SubQueue {
    enabled: bool,
    base: u64,
    size: u16, // entry count (1..=65535)
    head: u16,
    tail: u16,
    cqid: usize,
    /// Generation of this queue instance; 0 when the queue does not exist.
    generation: u64,
}

#[derive(Clone, Copy, Default)]
struct CplQueue {
    enabled: bool,
    base: u64,
    size: u16,
    head: u16,
    tail: u16,
    phase: bool,
    ien: bool,
    /// Generation of this queue instance; 0 when the queue does not exist.
    generation: u64,
}

struct State {
    intms: u32,
    cc: u32,
    csts: u32,
    aqa: u32,
    asq: u64,
    acq: u64,
    vwc_enabled: bool,
    sqs: [SubQueue; MAX_QUEUES],
    cqs: [CplQueue; MAX_QUEUES],
    /// Generation of the current controller instance; bumped on every CC.EN transition.
    ctrl_gen: u64,
    /// Last generation handed out (see [`Ticket`]).
    next_gen: u64,
}

impl State {
    fn new() -> Self {
        Self {
            intms: 0,
            cc: 0,
            csts: 0,
            aqa: 0,
            asq: 0,
            acq: 0,
            vwc_enabled: true,
            sqs: [SubQueue::default(); MAX_QUEUES],
            cqs: [CplQueue::default(); MAX_QUEUES],
            ctrl_gen: 0,
            next_gen: 0,
        }
    }

    fn reset_queues(&mut self) {
        self.sqs = [SubQueue::default(); MAX_QUEUES];
        self.cqs = [CplQueue::default(); MAX_QUEUES];
    }

    /// Allocate a fresh generation token (never 0, never reused).
    fn alloc_gen(&mut self) -> u64 {
        self.next_gen += 1;
        self.next_gen
    }

    /// Capture the identity of the queue pair `sqid` (and its CQ) for a command fetched now.
    fn ticket_for(&self, sqid: usize) -> Ticket {
        let sq = &self.sqs[sqid];
        Ticket {
            ctrl_gen: self.ctrl_gen,
            sqid,
            sq_gen: sq.generation,
            cqid: sq.cqid,
            cq_gen: self.cqs[sq.cqid].generation,
        }
    }

    /// Whether a command submitted under `t` may still post its completion.
    fn is_live(&self, t: Ticket) -> bool {
        t.ctrl_gen == self.ctrl_gen
            && self.sqs[t.sqid].enabled
            && self.sqs[t.sqid].generation == t.sq_gen
            && self.cqs[t.cqid].enabled
            && self.cqs[t.cqid].generation == t.cq_gen
    }

    fn enable(&mut self) {
        self.reset_queues();
        let sq_gen = self.alloc_gen();
        let cq_gen = self.alloc_gen();
        let asqs = ((self.aqa & 0x0FFF) as u16).saturating_add(1).max(2);
        let acqs = (((self.aqa >> 16) & 0x0FFF) as u16).saturating_add(1).max(2);
        self.sqs[0] = SubQueue {
            enabled: true,
            base: self.asq & !0xFFF,
            size: asqs,
            head: 0,
            tail: 0,
            cqid: 0,
            generation: sq_gen,
        };
        self.cqs[0] = CplQueue {
            enabled: true,
            base: self.acq & !0xFFF,
            size: acqs,
            head: 0,
            tail: 0,
            phase: true,
            ien: true,
            generation: cq_gen,
        };
        self.csts = CSTS_RDY;
    }

    fn any_irq_pending(&self) -> bool {
        if self.intms & 1 != 0 {
            return false;
        }
        self.cqs
            .iter()
            .any(|cq| cq.enabled && cq.ien && cq.head != cq.tail)
    }

    fn read_u32(&self, offset: u64) -> u32 {
        match offset {
            REG_CAP_LO => NVME_CAP as u32,
            REG_CAP_HI => (NVME_CAP >> 32) as u32,
            REG_VS => NVME_VS as u32,
            REG_INTMS | REG_INTMC => self.intms,
            REG_CC => self.cc,
            REG_CSTS => self.csts,
            REG_AQA => self.aqa,
            REG_ASQ_LO => self.asq as u32,
            REG_ASQ_HI => (self.asq >> 32) as u32,
            REG_ACQ_LO => self.acq as u32,
            REG_ACQ_HI => (self.acq >> 32) as u32,
            _ => 0,
        }
    }
}

struct NvmeCore {
    state: Mutex<State>,
    ram: Arc<dyn GuestRam>,
    backend: Arc<dyn BlockBackend>,
    irq: PciInterrupt,
    /// Reads, writes, Write Zeroes and Flush dispatch, in submission order.
    io_worker: IoWorker,
    /// Memory-only admin commands, in submission order.
    admin_worker: IoWorker,
    /// Host `sync_data` calls, kept off the command workers.
    flush_worker: IoWorker,
    /// Set by a write or Write Zeroes that reached the backend. Cleared by the background
    /// flusher before it syncs, so a write that lands during a sync re-arms it.
    dirty: AtomicBool,
    /// True while a background flush is queued or running on the flush worker.
    background_busy: AtomicBool,
}

impl NvmeCore {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn write_u32(self: &Arc<Self>, offset: u64, val: u32) {
        let mut shutdown_gen: Option<u64> = None;
        let mut to_run: Vec<(Ticket, u16, SqEntry)> = Vec::new();
        let mut update_irq: Option<bool> = None;

        {
            let mut st = self.lock();
            match offset {
                REG_INTMS => {
                    st.intms |= val;
                    update_irq = Some(st.any_irq_pending());
                }
                REG_INTMC => {
                    st.intms &= !val;
                    update_irq = Some(st.any_irq_pending());
                }
                REG_CC => {
                    let was_en = st.cc & CC_EN != 0;
                    let now_en = val & CC_EN != 0;
                    let old_shn = st.cc & CC_SHN_MASK;
                    let new_shn = val & CC_SHN_MASK;
                    st.cc = val;
                    if was_en != now_en {
                        // New controller instance: everything still in flight from the
                        // previous one must not post completions into this one.
                        st.ctrl_gen = st.alloc_gen();
                    }
                    if !was_en && now_en {
                        st.enable();
                    } else if was_en && !now_en {
                        st.reset_queues();
                        st.csts = 0;
                        update_irq = Some(false);
                    }
                    if old_shn == 0 && new_shn != 0 {
                        st.csts = (st.csts & !CSTS_SHST_MASK) | CSTS_SHST_PROCESSING;
                        shutdown_gen = Some(st.ctrl_gen);
                    }
                }
                REG_AQA => st.aqa = val & 0x0FFF_0FFF,
                REG_ASQ_LO => st.asq = (st.asq & 0xFFFF_FFFF_0000_0000) | u64::from(val & !0xFFF),
                REG_ASQ_HI => st.asq = (st.asq & 0x0000_0000_FFFF_FFFF) | (u64::from(val) << 32),
                REG_ACQ_LO => st.acq = (st.acq & 0xFFFF_FFFF_0000_0000) | u64::from(val & !0xFFF),
                REG_ACQ_HI => st.acq = (st.acq & 0x0000_0000_FFFF_FFFF) | (u64::from(val) << 32),
                o if o >= DOORBELL_BASE => {
                    let db_idx = ((o - DOORBELL_BASE) / 4) as usize;
                    let qid = db_idx / 2;
                    let is_cq = (db_idx & 1) != 0;
                    if qid < MAX_QUEUES {
                        if is_cq {
                            let cq = &mut st.cqs[qid];
                            if cq.enabled && cq.size > 0 {
                                cq.head = (val as u16) % cq.size;
                            }
                            update_irq = Some(st.any_irq_pending());
                        } else if st.sqs[qid].enabled && st.sqs[qid].size > 0 {
                            let new_tail = (val as u16) % st.sqs[qid].size;
                            st.sqs[qid].tail = new_tail;
                            let base = st.sqs[qid].base;
                            let size = st.sqs[qid].size;
                            let ticket = st.ticket_for(qid);
                            let mut head = st.sqs[qid].head;
                            while head != new_tail {
                                let mut raw = [0u8; 64];
                                let gpa = base.wrapping_add(u64::from(head) * 64);
                                head = (head + 1) % size;
                                if self.ram.read(gpa, &mut raw) {
                                    to_run.push((ticket, head, SqEntry::from_bytes(&raw)));
                                }
                            }
                            st.sqs[qid].head = head;
                        }
                    }
                }
                _ => {}
            }
        }

        if let Some(level) = update_irq {
            self.irq.set_level(level);
        }

        if let Some(generation) = shutdown_gen {
            // Queued behind any writes already submitted, like any other flush.
            let core = Arc::clone(self);
            self.io_worker.submit(move || core.begin_shutdown_flush(generation));
        }

        // Each queue keeps its own FIFO order. Admin commands are memory-only, so they
        // run on their own thread rather than behind data I/O.
        let (admin, io): (Vec<_>, Vec<_>) = to_run.into_iter().partition(|(t, _, _)| t.sqid == 0);
        if !io.is_empty() {
            let core = Arc::clone(self);
            self.io_worker.submit(move || {
                for (t, sq_head, cmd) in io {
                    core.exec_io(t, sq_head, cmd);
                }
            });
        }
        if !admin.is_empty() {
            let core = Arc::clone(self);
            self.admin_worker.submit(move || {
                for (t, sq_head, cmd) in admin {
                    core.exec_admin(t, sq_head, cmd);
                }
            });
        }
    }

    /// Run a host flush on the flush worker and post its completion for `t`.
    /// Called from the I/O worker, so every write queued before the Flush has already
    /// completed by the time `backend.flush()` is invoked.
    fn dispatch_flush(self: &Arc<Self>, t: Ticket, sq_head: u16, cid: u16) {
        let core = Arc::clone(self);
        self.flush_worker.submit(move || {
            let status = match core.backend.flush() {
                Ok(()) => SC_SUCCESS,
                Err(e) => {
                    log::warn!("nvme: flush failed: {e}");
                    SC_WRITE_FAULT
                }
            };
            core.post_cqe(t, sq_head, cid, 0, status);
        });
    }

    /// CC.SHN handling: flush on the flush worker, then report "shutdown complete" —
    /// unless the controller was reset or re-enabled in the meantime.
    fn begin_shutdown_flush(self: &Arc<Self>, ctrl_gen: u64) {
        let core = Arc::clone(self);
        self.flush_worker.submit(move || {
            if let Err(e) = core.backend.flush() {
                log::warn!("nvme: shutdown flush failed: {e}");
            }
            let mut st = core.lock();
            if st.ctrl_gen == ctrl_gen && st.cc & CC_SHN_MASK != 0 {
                st.csts = (st.csts & !CSTS_SHST_MASK) | CSTS_SHST_COMPLETE;
            }
        });
    }

    /// Note that a write reached the backend, so the background flusher has work to do.
    fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// Queue a host flush of the dirty backlog on the flush worker. The caller has already
    /// cleared `dirty`, so writes that land during the sync re-arm it for the next round.
    /// A failed sync re-arms `dirty` so the backlog is retried. Never takes the state lock.
    fn submit_background_flush(self: &Arc<Self>) {
        self.background_busy.store(true, Ordering::SeqCst);
        let core = Arc::clone(self);
        self.flush_worker.submit(move || {
            if let Err(e) = core.backend.flush() {
                log::warn!("nvme: background flush failed, will retry: {e}");
                core.dirty.store(true, Ordering::SeqCst);
            }
            core.background_busy.store(false, Ordering::SeqCst);
        });
    }

    /// Post a completion for the command submitted under `t`, unless that command's
    /// controller instance or queue pair has since been retired (reset, or queue deleted
    /// or re-created): in that case the completion is dropped.
    fn post_cqe(&self, t: Ticket, sq_head: u16, cid: u16, dw0: u32, status: u16) {
        let should_notify = {
            let mut st = self.lock();
            if !st.is_live(t) {
                log::debug!(
                    "nvme: dropping completion cid {cid}: queue pair sq{} / cq{} was retired",
                    t.sqid,
                    t.cqid
                );
                return;
            }
            let cq = &mut st.cqs[t.cqid];
            let mut cqe = [0u8; 16];
            let status_field = (status << 1) | u16::from(cq.phase);
            cqe[0..4].copy_from_slice(&dw0.to_le_bytes());
            cqe[8..10].copy_from_slice(&sq_head.to_le_bytes());
            cqe[10..12].copy_from_slice(&(t.sqid as u16).to_le_bytes());
            cqe[12..14].copy_from_slice(&cid.to_le_bytes());
            cqe[14..16].copy_from_slice(&status_field.to_le_bytes());

            let gpa = cq.base.wrapping_add(u64::from(cq.tail) * 16);
            let _ = self.ram.write(gpa, &cqe);
            cq.tail += 1;
            if cq.tail >= cq.size {
                cq.tail = 0;
                cq.phase = !cq.phase;
            }
            cq.ien && (st.intms & 1 == 0)
        };

        if should_notify {
            self.irq.trigger();
        }
    }

    fn exec_admin(&self, t: Ticket, sq_head: u16, cmd: SqEntry) {
        let ram: &dyn GuestRam = &*self.ram;
        match cmd.opcode {
            ADMIN_IDENTIFY => {
                let cns = cmd.cdw10 & 0xFF;
                let mut page = vec![0u8; PAGE_SIZE];
                let status = match cns {
                    0x01 => {
                        fill_identify_controller(&mut page);
                        SC_SUCCESS
                    }
                    0x00 => {
                        if cmd.nsid == 1 {
                            fill_identify_namespace(&mut page, self.backend.sector_count());
                            SC_SUCCESS
                        } else if cmd.nsid == 0 {
                            SC_INVALID_NAMESPACE
                        } else {
                            // Inactive namespace returns zeroes.
                            SC_SUCCESS
                        }
                    }
                    0x02 => {
                        // Active Namespace ID List: return NSID 1 if command NSID == 0.
                        if cmd.nsid == 0 {
                            page[0..4].copy_from_slice(&1u32.to_le_bytes());
                        }
                        SC_SUCCESS
                    }
                    0x03 => {
                        // Namespace Identification Descriptor List (NGUID).
                        if cmd.nsid == 1 {
                            page[0] = 2; // NIDT = NGUID
                            page[1] = 16; // NIDL = 16 bytes
                            page[4..20].copy_from_slice(b"MYVM-NVME-NS0001");
                            SC_SUCCESS
                        } else {
                            SC_INVALID_NAMESPACE
                        }
                    }
                    _ => SC_INVALID_FIELD,
                };
                if status == SC_SUCCESS && !prp_write(ram, cmd.prp1, cmd.prp2, &page) {
                    self.post_cqe(t, sq_head,cmd.cid, 0, SC_DATA_XFER_ERROR);
                } else {
                    self.post_cqe(t, sq_head,cmd.cid, 0, status);
                }
            }
            ADMIN_CREATE_CQ => {
                let qid = (cmd.cdw10 & 0xFFFF) as usize;
                let qsize = ((cmd.cdw10 >> 16) as u16).saturating_add(1);
                let ien = (cmd.cdw11 & (1 << 1)) != 0;
                let status = if !(1..=MAX_IO_QUEUES).contains(&qid) {
                    SC_INVALID_QID
                } else if qsize < 2 || u64::from(qsize) > MQES + 1 {
                    SC_INVALID_QSIZE
                } else {
                    let mut st = self.lock();
                    let generation = st.alloc_gen();
                    st.cqs[qid] = CplQueue {
                        enabled: true,
                        base: cmd.prp1 & !0xFFF,
                        size: qsize,
                        head: 0,
                        tail: 0,
                        phase: true,
                        ien,
                        generation,
                    };
                    SC_SUCCESS
                };
                self.post_cqe(t, sq_head,cmd.cid, 0, status);
            }
            ADMIN_CREATE_SQ => {
                let qid = (cmd.cdw10 & 0xFFFF) as usize;
                let qsize = ((cmd.cdw10 >> 16) as u16).saturating_add(1);
                let cqid = (cmd.cdw11 >> 16) as usize;
                let status = if !(1..=MAX_IO_QUEUES).contains(&qid) {
                    SC_INVALID_QID
                } else if qsize < 2 || u64::from(qsize) > MQES + 1 {
                    SC_INVALID_QSIZE
                } else {
                    let mut st = self.lock();
                    if cqid == 0 || cqid >= MAX_QUEUES || !st.cqs[cqid].enabled {
                        SC_INVALID_CQ
                    } else {
                        let generation = st.alloc_gen();
                        st.sqs[qid] = SubQueue {
                            enabled: true,
                            base: cmd.prp1 & !0xFFF,
                            size: qsize,
                            head: 0,
                            tail: 0,
                            cqid,
                            generation,
                        };
                        SC_SUCCESS
                    }
                };
                self.post_cqe(t, sq_head,cmd.cid, 0, status);
            }
            ADMIN_DELETE_SQ => {
                let qid = (cmd.cdw10 & 0xFFFF) as usize;
                let status = if (1..=MAX_IO_QUEUES).contains(&qid) {
                    self.lock().sqs[qid] = SubQueue::default();
                    SC_SUCCESS
                } else {
                    SC_INVALID_QID
                };
                self.post_cqe(t, sq_head,cmd.cid, 0, status);
            }
            ADMIN_DELETE_CQ => {
                let qid = (cmd.cdw10 & 0xFFFF) as usize;
                let status = if (1..=MAX_IO_QUEUES).contains(&qid) {
                    self.lock().cqs[qid] = CplQueue::default();
                    SC_SUCCESS
                } else {
                    SC_INVALID_QID
                };
                self.post_cqe(t, sq_head,cmd.cid, 0, status);
            }
            ADMIN_SET_FEATURES => {
                let fid = cmd.cdw10 & 0xFF;
                let (dw0, status) = match fid {
                    0x07 => {
                        let max_q = (MAX_IO_QUEUES as u32) - 1;
                        ((max_q << 16) | max_q, SC_SUCCESS)
                    }
                    0x06 => {
                        self.lock().vwc_enabled = (cmd.cdw11 & 1) != 0;
                        (0, SC_SUCCESS)
                    }
                    0x01 | 0x02 | 0x04 | 0x05 | 0x08 | 0x09 | 0x0A | 0x0B => (0, SC_SUCCESS),
                    _ => (0, SC_INVALID_FIELD),
                };
                self.post_cqe(t, sq_head,cmd.cid, dw0, status);
            }
            ADMIN_GET_FEATURES => {
                let fid = cmd.cdw10 & 0xFF;
                let (dw0, status) = match fid {
                    0x07 => {
                        let max_q = (MAX_IO_QUEUES as u32) - 1;
                        ((max_q << 16) | max_q, SC_SUCCESS)
                    }
                    0x06 => (u32::from(self.lock().vwc_enabled), SC_SUCCESS),
                    0x01 | 0x02 | 0x04 | 0x05 | 0x08 | 0x09 | 0x0A | 0x0B => (0, SC_SUCCESS),
                    _ => (0, SC_INVALID_FIELD),
                };
                self.post_cqe(t, sq_head,cmd.cid, dw0, status);
            }
            ADMIN_GET_LOG_PAGE => {
                let numdl = (cmd.cdw10 >> 16) & 0xFFFF;
                let numdu = cmd.cdw11 & 0xFFFF;
                let numd = (numdl | (numdu << 16)) + 1;
                let len = ((numd as usize) * 4).min(PAGE_SIZE);
                let zeros = vec![0u8; len];
                let status = if prp_write(ram, cmd.prp1, cmd.prp2, &zeros) {
                    SC_SUCCESS
                } else {
                    SC_DATA_XFER_ERROR
                };
                self.post_cqe(t, sq_head,cmd.cid, 0, status);
            }
            ADMIN_ABORT => {
                // Bit 0 of DW0 = 1: command was not aborted.
                self.post_cqe(t, sq_head,cmd.cid, 1, SC_SUCCESS);
            }
            ADMIN_ASYNC_EVENT_REQ => {
                // Parked until an asynchronous event occurs (standard NVMe behavior).
            }
            other => {
                log::debug!("nvme: unsupported admin opcode {other:#04x}");
                self.post_cqe(t, sq_head,cmd.cid, 0, SC_INVALID_OPCODE);
            }
        }
    }

    fn exec_io(self: &Arc<Self>, t: Ticket, sq_head: u16, cmd: SqEntry) {
        if cmd.nsid != 1 {
            self.post_cqe(t, sq_head, cmd.cid, 0, SC_INVALID_NAMESPACE);
            return;
        }
        let ram: &dyn GuestRam = &*self.ram;
        let sectors = self.backend.sector_count();
        let ss = u64::from(DISK_SECTOR_SIZE);

        match cmd.opcode {
            NVM_FLUSH => self.dispatch_flush(t, sq_head, cmd.cid),
            NVM_READ => {
                let slba = u64::from(cmd.cdw10) | (u64::from(cmd.cdw11) << 32);
                let nlb = u64::from(cmd.cdw12 & 0xFFFF) + 1;
                if slba.checked_add(nlb).is_none_or(|end| end > sectors) {
                    self.post_cqe(t, sq_head,cmd.cid, 0, SC_LBA_OUT_OF_RANGE);
                    return;
                }
                let byte_len = (nlb * ss) as usize;
                let mut buf = vec![0u8; byte_len];
                let status = match self.backend.read_at(slba * ss, &mut buf) {
                    Ok(()) => {
                        if prp_write(ram, cmd.prp1, cmd.prp2, &buf) {
                            SC_SUCCESS
                        } else {
                            SC_DATA_XFER_ERROR
                        }
                    }
                    Err(e) => {
                        log::warn!("nvme: read failed at LBA {slba} (+{nlb}): {e}");
                        SC_READ_ERROR
                    }
                };
                self.post_cqe(t, sq_head,cmd.cid, 0, status);
            }
            NVM_WRITE => {
                if self.backend.read_only() {
                    self.post_cqe(t, sq_head,cmd.cid, 0, SC_WRITE_FAULT);
                    return;
                }
                let slba = u64::from(cmd.cdw10) | (u64::from(cmd.cdw11) << 32);
                let nlb = u64::from(cmd.cdw12 & 0xFFFF) + 1;
                if slba.checked_add(nlb).is_none_or(|end| end > sectors) {
                    self.post_cqe(t, sq_head,cmd.cid, 0, SC_LBA_OUT_OF_RANGE);
                    return;
                }
                let byte_len = (nlb * ss) as usize;
                let mut buf = vec![0u8; byte_len];
                let status = if !prp_read(ram, cmd.prp1, cmd.prp2, &mut buf) {
                    SC_DATA_XFER_ERROR
                } else {
                    let written = self.backend.write_at(slba * ss, &buf);
                    self.mark_dirty();
                    match written {
                        Ok(()) => SC_SUCCESS,
                        Err(e) => {
                            log::warn!("nvme: write failed at LBA {slba} (+{nlb}): {e}");
                            SC_WRITE_FAULT
                        }
                    }
                };
                self.post_cqe(t, sq_head,cmd.cid, 0, status);
            }
            NVM_WRITE_ZEROES => {
                if self.backend.read_only() {
                    self.post_cqe(t, sq_head,cmd.cid, 0, SC_WRITE_FAULT);
                    return;
                }
                let slba = u64::from(cmd.cdw10) | (u64::from(cmd.cdw11) << 32);
                let nlb = u64::from(cmd.cdw12 & 0xFFFF) + 1;
                if slba.checked_add(nlb).is_none_or(|end| end > sectors) {
                    self.post_cqe(t, sq_head,cmd.cid, 0, SC_LBA_OUT_OF_RANGE);
                    return;
                }
                let zeros = vec![0u8; 65_536];
                let mut rem = (nlb * ss) as usize;
                let mut off = slba * ss;
                let mut status = SC_SUCCESS;
                while rem > 0 {
                    let chunk = rem.min(zeros.len());
                    if let Err(e) = self.backend.write_at(off, &zeros[..chunk]) {
                        log::warn!("nvme: write_zeroes failed at {off:#x}: {e}");
                        status = SC_WRITE_FAULT;
                        break;
                    }
                    off += chunk as u64;
                    rem -= chunk;
                }
                self.mark_dirty();
                self.post_cqe(t, sq_head,cmd.cid, 0, status);
            }
            NVM_DATASET_MGMT => {
                // Accept deallocate/TRIM hints cleanly as no-ops on raw disks.
                self.post_cqe(t, sq_head,cmd.cid, 0, SC_SUCCESS);
            }
            other => {
                log::debug!("nvme: unsupported NVM opcode {other:#04x}");
                self.post_cqe(t, sq_head,cmd.cid, 0, SC_INVALID_OPCODE);
            }
        }
    }
}

/// Owns the thread that writes a dirty backlog back to the host disk during runtime (see
/// [`BACKGROUND_FLUSH_INTERVAL`]). The thread holds only a `Weak` to the controller core, and
/// it stops once this value is dropped (the stop channel disconnects) or the core is gone.
struct BackgroundFlusher {
    stop: Option<mpsc::Sender<()>>,
    join: Option<JoinHandle<()>>,
}

impl BackgroundFlusher {
    fn spawn(core: Weak<NvmeCore>) -> Self {
        let (stop, stop_rx) = mpsc::channel::<()>();
        let join = std::thread::Builder::new()
            .name("myvm-nvme-flusher".into())
            .spawn(move || run_background_flusher(&core, &stop_rx))
            .expect("spawn NVMe background flusher thread");
        Self { stop: Some(stop), join: Some(join) }
    }
}

impl Drop for BackgroundFlusher {
    fn drop(&mut self) {
        self.stop.take(); // Disconnects the channel, which wakes the thread.
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn run_background_flusher(core: &Weak<NvmeCore>, stop: &mpsc::Receiver<()>) {
    let mut last_flush: Option<Instant> = None;
    loop {
        match stop.recv_timeout(FLUSHER_POLL) {
            Err(RecvTimeoutError::Timeout) => {}
            Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
        }
        let Some(core) = core.upgrade() else { return };
        let now = Instant::now();
        if last_flush.is_some_and(|t| now.duration_since(t) < BACKGROUND_FLUSH_INTERVAL) {
            continue;
        }
        // Leave `dirty` set while the previous background flush is still in flight.
        if core.background_busy.load(Ordering::SeqCst) || !core.dirty.swap(false, Ordering::SeqCst) {
            continue;
        }
        last_flush = Some(now);
        core.submit_background_flush();
    }
}

/// Walk NVMe PRP1 / PRP2 / chained PRP lists and copy `src` into guest RAM.
fn prp_write(ram: &dyn GuestRam, prp1: u64, prp2: u64, src: &[u8]) -> bool {
    if src.is_empty() {
        return true;
    }
    let off1 = (prp1 as usize) & (PAGE_SIZE - 1);
    let len1 = (PAGE_SIZE - off1).min(src.len());
    if !ram.write(prp1, &src[..len1]) {
        return false;
    }
    let mut pos = len1;
    if pos >= src.len() {
        return true;
    }
    let rem = src.len() - pos;
    if rem <= PAGE_SIZE {
        return ram.write(prp2 & !0xFFF, &src[pos..]);
    }

    // PRP2 points to a PRP List (may chain at the last 8-byte slot of each 4 KiB page).
    let mut list_gpa = prp2;
    while pos < src.len() {
        let mut entry_bytes = [0u8; 8];
        if !ram.read(list_gpa, &mut entry_bytes) {
            return false;
        }
        let entry = u64::from_le_bytes(entry_bytes);
        let at_page_end = (list_gpa & (PAGE_SIZE as u64 - 1)) == (PAGE_SIZE as u64 - 8);
        if at_page_end && (src.len() - pos) > PAGE_SIZE {
            // Chained pointer to the next PRP list page.
            list_gpa = entry;
            continue;
        }
        let take = PAGE_SIZE.min(src.len() - pos);
        if !ram.write(entry & !0xFFF, &src[pos..pos + take]) {
            return false;
        }
        pos += take;
        list_gpa = list_gpa.wrapping_add(8);
    }
    true
}

/// Walk NVMe PRP1 / PRP2 / chained PRP lists and read guest RAM into `dst`.
fn prp_read(ram: &dyn GuestRam, prp1: u64, prp2: u64, dst: &mut [u8]) -> bool {
    if dst.is_empty() {
        return true;
    }
    let off1 = (prp1 as usize) & (PAGE_SIZE - 1);
    let len1 = (PAGE_SIZE - off1).min(dst.len());
    if !ram.read(prp1, &mut dst[..len1]) {
        return false;
    }
    let mut pos = len1;
    if pos >= dst.len() {
        return true;
    }
    let rem = dst.len() - pos;
    if rem <= PAGE_SIZE {
        return ram.read(prp2 & !0xFFF, &mut dst[pos..]);
    }

    let mut list_gpa = prp2;
    while pos < dst.len() {
        let mut entry_bytes = [0u8; 8];
        if !ram.read(list_gpa, &mut entry_bytes) {
            return false;
        }
        let entry = u64::from_le_bytes(entry_bytes);
        let at_page_end = (list_gpa & (PAGE_SIZE as u64 - 1)) == (PAGE_SIZE as u64 - 8);
        if at_page_end && (dst.len() - pos) > PAGE_SIZE {
            list_gpa = entry;
            continue;
        }
        let take = PAGE_SIZE.min(dst.len() - pos);
        if !ram.read(entry & !0xFFF, &mut dst[pos..pos + take]) {
            return false;
        }
        pos += take;
        list_gpa = list_gpa.wrapping_add(8);
    }
    true
}

fn write_padded_ascii(dst: &mut [u8], text: &str) {
    dst.fill(b' ');
    let bytes = text.as_bytes();
    let n = bytes.len().min(dst.len());
    dst[..n].copy_from_slice(&bytes[..n]);
}

fn fill_identify_controller(buf: &mut [u8]) {
    buf[0..2].copy_from_slice(&VENDOR_ID.to_le_bytes());
    buf[2..4].copy_from_slice(&SUBSYSTEM_VENDOR_ID.to_le_bytes());
    write_padded_ascii(&mut buf[4..24], "MYVMNVME000000000001");
    write_padded_ascii(&mut buf[24..64], "MyVM NVMe Disk");
    write_padded_ascii(&mut buf[64..72], "1.0");
    buf[73..76].copy_from_slice(&[0x00, 0x1B, 0x36]); // IEEE OUI
    buf[77] = 7; // MDTS = 2^7 * 4 KiB = 512 KiB
    buf[78..80].copy_from_slice(&1u16.to_le_bytes()); // CNTLID = 1
    buf[80..84].copy_from_slice(&(NVME_VS as u32).to_le_bytes()); // VER
    buf[258] = 3; // ACL
    buf[259] = 3; // AERL
    buf[260] = 0x02; // FRMW: 1 read-only slot
    buf[512] = 0x66; // SQES: min=64B, max=64B
    buf[513] = 0x44; // CQES: min=16B, max=16B
    buf[516..520].copy_from_slice(&1u32.to_le_bytes()); // NN = 1 namespace
    buf[520..522].copy_from_slice(&0x000Cu16.to_le_bytes()); // ONCS: DSM + Write Zeroes
    buf[525] = 0x01; // VWC: volatile write cache present
    let nqn = b"nqn.2026-01.dev.myvm:nvme0";
    buf[768..768 + nqn.len()].copy_from_slice(nqn);
}

fn fill_identify_namespace(buf: &mut [u8], sectors: u64) {
    buf[0..8].copy_from_slice(&sectors.to_le_bytes()); // NSZE
    buf[8..16].copy_from_slice(&sectors.to_le_bytes()); // NCAP
    buf[16..24].copy_from_slice(&sectors.to_le_bytes()); // NUSE
    buf[26] = 0; // FLBAS: format 0
    buf[104..120].copy_from_slice(b"MYVM-NVME-NS0001"); // NGUID
    // LBAF0: LBADS = 9 (512 bytes), RP = 0 (best).
    buf[128..132].copy_from_slice(&(9u32 << 16).to_le_bytes());
}

struct NvmeMmio(Arc<NvmeCore>);

impl MmioDevice for NvmeMmio {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let st = self.0.lock();
        let mut pos = 0usize;
        while pos < data.len() {
            let cur = offset + pos as u64;
            let aligned = cur & !3;
            let val = st.read_u32(aligned).to_le_bytes();
            let byte_off = (cur & 3) as usize;
            let take = (4 - byte_off).min(data.len() - pos);
            data[pos..pos + take].copy_from_slice(&val[byte_off..byte_off + take]);
            pos += take;
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut pos = 0usize;
        while pos < data.len() {
            let cur = offset + pos as u64;
            let aligned = cur & !3;
            if cur.is_multiple_of(4) && pos + 4 <= data.len() {
                let word = u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
                self.0.write_u32(aligned, word);
                pos += 4;
            } else {
                let mut bytes = self.0.lock().read_u32(aligned).to_le_bytes();
                let byte_off = (cur & 3) as usize;
                let take = (4 - byte_off).min(data.len() - pos);
                bytes[byte_off..byte_off + take].copy_from_slice(&data[pos..pos + take]);
                self.0.write_u32(aligned, u32::from_le_bytes(bytes));
                pos += take;
            }
        }
    }
}

/// Multi-queue PCIe NVMe 1.4 controller (`00:03.0`).
pub struct Nvme {
    core: Arc<NvmeCore>,
    /// Background write-back of the dirty backlog; stopped when this handle is dropped.
    _flusher: BackgroundFlusher,
}

impl Nvme {
    /// Create an NVMe controller exposing `backend` as Namespace 1 and attach
    /// it to `root` at `addr` (typically [`DEFAULT_ADDRESS`] = `00:03.0`).
    pub fn new(
        bus: Arc<Bus>,
        root: &Arc<PciRoot>,
        addr: PciAddress,
        ram: Arc<dyn GuestRam>,
        intx: Arc<dyn IrqLine>,
        msi_sink: Option<MsiSink>,
        backend: Arc<dyn BlockBackend>,
    ) -> Result<Arc<Self>, PciError> {
        let mut config = ConfigSpace::new(&Header {
            vendor_id: VENDOR_ID,
            device_id: DEVICE_ID,
            revision: REVISION,
            class_code: CLASS_CODE,
            subsystem_vendor_id: SUBSYSTEM_VENDOR_ID,
            subsystem_id: SUBSYSTEM_ID,
            multifunction: false,
        });
        config.set_interrupt_pin(1); // INTA
        config
            .define_bar(
                0,
                BarSpec { kind: BarKind::Mem64, size: BAR0_SIZE, prefetchable: false },
            )
            .expect("valid NVMe BAR0 spec");
        let msi_off = config.add_msi_capability().expect("MSI cap fits");

        let core = Arc::new(NvmeCore {
            state: Mutex::new(State::new()),
            ram,
            backend,
            irq: PciInterrupt::new(intx, msi_sink),
            io_worker: IoWorker::new("myvm-nvme-io"),
            admin_worker: IoWorker::new("myvm-nvme-admin"),
            flush_worker: IoWorker::new("myvm-nvme-flush"),
            dirty: AtomicBool::new(false),
            background_busy: AtomicBool::new(false),
        });

        let mut func = Type0Function::new(bus, config);
        func.bind_bar(0, Region::Mmio(Arc::new(NvmeMmio(Arc::clone(&core)))))
            .expect("bind NVMe BAR0");
        let func = Arc::new(func);
        core.irq.bind_msi(&func, msi_off);
        root.attach(addr, func as Arc<dyn PciDevice>)?;
        let flusher = BackgroundFlusher::spawn(Arc::downgrade(&core));
        Ok(Arc::new(Self { core, _flusher: flusher }))
    }

    /// Wait for all queued commands and host flushes to complete (for tests). The I/O
    /// worker is drained first because it may still dispatch flushes.
    pub fn flush_worker(&self) {
        self.core.io_worker.barrier();
        self.core.flush_worker.barrier();
        self.core.admin_worker.barrier();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hv::IoHandler;
    use std::sync::Condvar;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    use storage::MemDisk;
    use std::sync::atomic::AtomicUsize;

    struct VecRam(Mutex<Vec<u8>>);
    impl VecRam {
        fn new(size: usize) -> Arc<Self> {
            Arc::new(Self(Mutex::new(vec![0u8; size])))
        }
        fn write_bytes(&self, addr: u64, data: &[u8]) {
            let mut m = self.0.lock().unwrap();
            let a = addr as usize;
            m[a..a + data.len()].copy_from_slice(data);
        }
        fn read_bytes(&self, addr: u64, len: usize) -> Vec<u8> {
            let m = self.0.lock().unwrap();
            let a = addr as usize;
            m[a..a + len].to_vec()
        }
    }
    impl GuestRam for VecRam {
        fn read(&self, gpa: u64, buf: &mut [u8]) -> bool {
            let m = self.0.lock().unwrap();
            let a = gpa as usize;
            if a + buf.len() > m.len() {
                return false;
            }
            buf.copy_from_slice(&m[a..a + buf.len()]);
            true
        }
        fn write(&self, gpa: u64, buf: &[u8]) -> bool {
            let mut m = self.0.lock().unwrap();
            let a = gpa as usize;
            if a + buf.len() > m.len() {
                return false;
            }
            m[a..a + buf.len()].copy_from_slice(buf);
            true
        }
    }

    struct SpyIrq(AtomicBool);
    impl IrqLine for SpyIrq {
        fn set_level(&self, asserted: bool) {
            self.0.store(asserted, Ordering::SeqCst);
        }
    }

    fn rd32(bus: &Bus, addr: u64) -> u32 {
        let mut b = [0u8; 4];
        bus.mmio_read(addr, &mut b);
        u32::from_le_bytes(b)
    }

    fn wr32(bus: &Bus, addr: u64, val: u32) {
        bus.mmio_write(addr, &val.to_le_bytes());
    }

    #[allow(clippy::too_many_arguments)]
    fn build_sqe(op: u8, cid: u16, nsid: u32, prp1: u64, prp2: u64, cdw10: u32, cdw11: u32, cdw12: u32) -> [u8; 64] {
        let mut b = [0u8; 64];
        let mut put = |idx: usize, val: u32| b[idx * 4..idx * 4 + 4].copy_from_slice(&val.to_le_bytes());
        put(0, u32::from(op) | (u32::from(cid) << 16));
        put(1, nsid);
        put(6, prp1 as u32);
        put(7, (prp1 >> 32) as u32);
        put(8, prp2 as u32);
        put(9, (prp2 >> 32) as u32);
        put(10, cdw10);
        put(11, cdw11);
        put(12, cdw12);
        b
    }

    fn read_cqe(ram: &VecRam, cq_base: u64, idx: u64) -> (u32, u16, u16, bool) {
        let b = ram.read_bytes(cq_base + idx * 16, 16);
        let dw0 = u32::from_le_bytes(b[0..4].try_into().unwrap());
        let cid = u16::from_le_bytes(b[12..14].try_into().unwrap());
        let sf = u16::from_le_bytes(b[14..16].try_into().unwrap());
        (dw0, cid, sf >> 1, sf & 1 != 0)
    }

    #[test]
    fn nvme_identify_queues_prp_list_write_read_and_write_zeroes_work() {
        let bus = Arc::new(Bus::new());
        let root = PciRoot::new();
        root.map_config_ports(&bus).unwrap();
        let ram = VecRam::new(2 << 20);
        let irq = Arc::new(SpyIrq(AtomicBool::new(false)));
        let disk = Arc::new(MemDisk::new(64 * 1024)); // 128 sectors of 512 B

        let nvme = Nvme::new(
            Arc::clone(&bus),
            &root,
            DEFAULT_ADDRESS,
            ram.clone(),
            irq.clone(),
            None,
            disk.clone(),
        )
        .unwrap();

        // Map BAR0 at 0xFE03_0000 and enable MEM + Bus Master.
        let bar0 = 0xFE03_0000u64;
        let cfg_addr = |reg: u32| 0x8000_0000u32 | (3 << 11) | reg;
        bus.pio_write(0xCF8, &cfg_addr(0x10).to_le_bytes());
        bus.pio_write(0xCFC, &(bar0 as u32).to_le_bytes());
        bus.pio_write(0xCF8, &cfg_addr(0x14).to_le_bytes());
        bus.pio_write(0xCFC, &0u32.to_le_bytes());
        bus.pio_write(0xCF8, &cfg_addr(0x04).to_le_bytes());
        bus.pio_write(0xCFC, &0x0006u32.to_le_bytes());

        assert_eq!(rd32(&bus, bar0 + REG_VS), NVME_VS as u32);
        assert_eq!(rd32(&bus, bar0 + REG_CSTS), 0);

        // Configure Admin SQ (16 entries) at 0x1_0000 and Admin CQ (16 entries) at 0x1_1000.
        let asq = 0x1_0000u64;
        let acq = 0x1_1000u64;
        wr32(&bus, bar0 + REG_AQA, (15 << 16) | 15);
        wr32(&bus, bar0 + REG_ASQ_LO, asq as u32);
        wr32(&bus, bar0 + REG_ASQ_HI, 0);
        wr32(&bus, bar0 + REG_ACQ_LO, acq as u32);
        wr32(&bus, bar0 + REG_ACQ_HI, 0);
        wr32(&bus, bar0 + REG_CC, CC_EN | (6 << 16) | (4 << 20));
        assert_eq!(rd32(&bus, bar0 + REG_CSTS), CSTS_RDY);

        // 1. Identify Controller (CNS=1) + Identify Namespace 1 (CNS=0).
        let id_ctrl = 0x2_0000u64;
        let id_ns = 0x2_1000u64;
        ram.write_bytes(asq, &build_sqe(ADMIN_IDENTIFY, 1, 0, id_ctrl, 0, 1, 0, 0));
        ram.write_bytes(asq + 64, &build_sqe(ADMIN_IDENTIFY, 2, 1, id_ns, 0, 0, 0, 0));
        wr32(&bus, bar0 + DOORBELL_BASE, 2);
        nvme.flush_worker();

        assert!(irq.0.load(Ordering::SeqCst));
        let (_, cid1, sc1, p1) = read_cqe(&ram, acq, 0);
        let (_, cid2, sc2, p2) = read_cqe(&ram, acq, 1);
        assert_eq!((cid1, sc1, p1), (1, SC_SUCCESS, true));
        assert_eq!((cid2, sc2, p2), (2, SC_SUCCESS, true));
        assert_eq!(&ram.read_bytes(id_ctrl + 24, 14), b"MyVM NVMe Disk");
        let nsze = u64::from_le_bytes(ram.read_bytes(id_ns, 8).try_into().unwrap());
        assert_eq!(nsze, 128);

        // 2. Create I/O CQ 1 and I/O SQ 1 (16 entries each).
        let iocq = 0x3_0000u64;
        let iosq = 0x3_1000u64;
        ram.write_bytes(asq + 128, &build_sqe(ADMIN_CREATE_CQ, 3, 0, iocq, 0, (15 << 16) | 1, 0x3, 0));
        ram.write_bytes(asq + 192, &build_sqe(ADMIN_CREATE_SQ, 4, 0, iosq, 0, (15 << 16) | 1, (1 << 16) | 1, 0));
        wr32(&bus, bar0 + DOORBELL_BASE, 4);
        nvme.flush_worker();
        assert_eq!(read_cqe(&ram, acq, 2).2, SC_SUCCESS);
        assert_eq!(read_cqe(&ram, acq, 3).2, SC_SUCCESS);
        // Consume all 4 admin CQEs -> IRQ deasserts.
        wr32(&bus, bar0 + DOORBELL_BASE + 4, 4);
        assert!(!irq.0.load(Ordering::SeqCst));

        // 3. Multi-page PRP List Write (12 KiB = 24 sectors = 3 pages) at LBA 4.
        let p0 = 0x4_0000u64;
        let p1_gpa = 0x4_2000u64; // intentionally non-contiguous!
        let p2_gpa = 0x4_5000u64;
        let prp_list = 0x4_8000u64;
        ram.write_bytes(p0, &vec![0x11u8; 4096]);
        ram.write_bytes(p1_gpa, &vec![0x22u8; 4096]);
        ram.write_bytes(p2_gpa, &vec![0x33u8; 4096]);
        ram.write_bytes(prp_list, &p1_gpa.to_le_bytes());
        ram.write_bytes(prp_list + 8, &p2_gpa.to_le_bytes());

        ram.write_bytes(iosq, &build_sqe(NVM_WRITE, 10, 1, p0, prp_list, 4, 0, 23));
        wr32(&bus, bar0 + DOORBELL_BASE + 8, 1); // SQ1 tail = 1
        nvme.flush_worker();
        assert_eq!(read_cqe(&ram, iocq, 0), (0, 10, SC_SUCCESS, true));

        // 4. Multi-page PRP List Read back into different pages and verify exact bytes.
        let r0 = 0x5_0000u64;
        let r1 = 0x5_3000u64;
        let r2 = 0x5_6000u64;
        let rlist = 0x5_8000u64;
        ram.write_bytes(rlist, &r1.to_le_bytes());
        ram.write_bytes(rlist + 8, &r2.to_le_bytes());
        ram.write_bytes(iosq + 64, &build_sqe(NVM_READ, 11, 1, r0, rlist, 4, 0, 23));
        wr32(&bus, bar0 + DOORBELL_BASE + 8, 2); // SQ1 tail = 2
        nvme.flush_worker();
        assert_eq!(read_cqe(&ram, iocq, 1), (0, 11, SC_SUCCESS, true));
        assert_eq!(ram.read_bytes(r0, 4096), vec![0x11u8; 4096]);
        assert_eq!(ram.read_bytes(r1, 4096), vec![0x22u8; 4096]);
        assert_eq!(ram.read_bytes(r2, 4096), vec![0x33u8; 4096]);

        // 5. Write Zeroes over LBA 4..6 and Flush.
        ram.write_bytes(iosq + 128, &build_sqe(NVM_WRITE_ZEROES, 12, 1, 0, 0, 4, 0, 1));
        ram.write_bytes(iosq + 192, &build_sqe(NVM_FLUSH, 13, 1, 0, 0, 0, 0, 0));
        wr32(&bus, bar0 + DOORBELL_BASE + 8, 4);
        nvme.flush_worker();
        assert_eq!(read_cqe(&ram, iocq, 2).2, SC_SUCCESS);
        assert_eq!(read_cqe(&ram, iocq, 3).2, SC_SUCCESS);
        let snap = disk.snapshot();
        assert!(snap[4 * 512..6 * 512].iter().all(|&b| b == 0));
        assert!(snap[6 * 512..8 * 512].iter().all(|&b| b == 0x11));
    }

    // ---- Flush isolation and queue-generation regression tests -------------

    const TEST_BAR0: u64 = 0xFE03_0000;
    const ASQ: u64 = 0x1_0000;
    const ACQ: u64 = 0x1_1000;
    const IOCQ: u64 = 0x3_0000;
    const IOSQ: u64 = 0x3_1000;
    const ID_CTRL: u64 = 0x2_0000;
    const DATA: u64 = 0x5_0000;
    const WAIT: Duration = Duration::from_secs(5);

    /// Test-controlled gate: [`GatedDisk::flush`] parks here until `release`.
    /// Parking is bounded so a broken implementation fails instead of hanging.
    struct Gate {
        open: Mutex<bool>,
        cv: Condvar,
        entered: AtomicBool,
    }

    impl Gate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                open: Mutex::new(false),
                cv: Condvar::new(),
                entered: AtomicBool::new(false),
            })
        }

        fn release(&self) {
            *self.open.lock().unwrap() = true;
            self.cv.notify_all();
        }

        fn park(&self) -> std::io::Result<()> {
            self.entered.store(true, Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut open = self.open.lock().unwrap();
            while !*open {
                let now = Instant::now();
                if now >= deadline {
                    return Err(std::io::Error::other("test gate was never released"));
                }
                open = self.cv.wait_timeout(open, deadline - now).unwrap().0;
            }
            Ok(())
        }

        fn wait_entered(&self) -> bool {
            let deadline = Instant::now() + WAIT;
            while !self.entered.load(Ordering::SeqCst) {
                if Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            true
        }
    }

    /// Releases the gate on drop so a failing test never leaves a flush parked.
    struct ReleaseOnDrop(Arc<Gate>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    /// `MemDisk` whose `flush()` is held by a [`Gate`], modelling a slow `FlushFileBuffers`.
    struct GatedDisk {
        inner: MemDisk,
        gate: Arc<Gate>,
    }

    impl BlockBackend for GatedDisk {
        fn size_bytes(&self) -> u64 {
            self.inner.size_bytes()
        }
        fn sector_size(&self) -> u32 {
            self.inner.sector_size()
        }
        fn read_only(&self) -> bool {
            self.inner.read_only()
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
            self.inner.read_at(offset, buf)
        }
        fn write_at(&self, offset: u64, buf: &[u8]) -> std::io::Result<()> {
            self.inner.write_at(offset, buf)
        }
        fn flush(&self) -> std::io::Result<()> {
            self.gate.park()
        }
    }

    struct Rig {
        bus: Arc<Bus>,
        ram: Arc<VecRam>,
        nvme: Arc<Nvme>,
        _root: Arc<PciRoot>,
    }

    fn bring_up(backend: Arc<dyn BlockBackend>) -> Rig {
        let bus = Arc::new(Bus::new());
        let root = PciRoot::new();
        root.map_config_ports(&bus).unwrap();
        let ram = VecRam::new(2 << 20);
        let irq = Arc::new(SpyIrq(AtomicBool::new(false)));
        let nvme = Nvme::new(
            Arc::clone(&bus),
            &root,
            DEFAULT_ADDRESS,
            ram.clone(),
            irq,
            None,
            backend,
        )
        .unwrap();
        let cfg_addr = |reg: u32| 0x8000_0000u32 | (3 << 11) | reg;
        bus.pio_write(0xCF8, &cfg_addr(0x10).to_le_bytes());
        bus.pio_write(0xCFC, &(TEST_BAR0 as u32).to_le_bytes());
        bus.pio_write(0xCF8, &cfg_addr(0x14).to_le_bytes());
        bus.pio_write(0xCFC, &0u32.to_le_bytes());
        bus.pio_write(0xCF8, &cfg_addr(0x04).to_le_bytes());
        bus.pio_write(0xCFC, &0x0006u32.to_le_bytes());
        Rig { bus, ram, nvme, _root: root }
    }

    fn enable_controller(bus: &Bus) {
        wr32(bus, TEST_BAR0 + REG_AQA, (15 << 16) | 15);
        wr32(bus, TEST_BAR0 + REG_ASQ_LO, ASQ as u32);
        wr32(bus, TEST_BAR0 + REG_ASQ_HI, 0);
        wr32(bus, TEST_BAR0 + REG_ACQ_LO, ACQ as u32);
        wr32(bus, TEST_BAR0 + REG_ACQ_HI, 0);
        wr32(bus, TEST_BAR0 + REG_CC, CC_EN | (6 << 16) | (4 << 20));
        assert_eq!(rd32(bus, TEST_BAR0 + REG_CSTS), CSTS_RDY);
    }

    /// Place Create I/O CQ 1 + Create I/O SQ 1 at admin SQ slots `slot`, `slot + 1`
    /// and ring the admin SQ tail doorbell. Does not wait for completion.
    fn submit_io_queue_create(bus: &Bus, ram: &VecRam, slot: u64) {
        ram.write_bytes(
            ASQ + slot * 64,
            &build_sqe(ADMIN_CREATE_CQ, 3, 0, IOCQ, 0, (15 << 16) | 1, 0x3, 0),
        );
        ram.write_bytes(
            ASQ + (slot + 1) * 64,
            &build_sqe(ADMIN_CREATE_SQ, 4, 0, IOSQ, 0, (15 << 16) | 1, (1 << 16) | 1, 0),
        );
        wr32(bus, TEST_BAR0 + DOORBELL_BASE, (slot + 2) as u32);
    }

    fn create_io_queue_pair(rig: &Rig) {
        enable_controller(&rig.bus);
        submit_io_queue_create(&rig.bus, &rig.ram, 0);
        rig.nvme.flush_worker();
        assert_eq!(read_cqe(&rig.ram, ACQ, 0), (0, 3, SC_SUCCESS, true));
        assert_eq!(read_cqe(&rig.ram, ACQ, 1), (0, 4, SC_SUCCESS, true));
    }

    /// Wait (bounded) for the phase bit of CQ slot `idx` to be set and return the entry.
    fn poll_cqe(ram: &VecRam, cq_base: u64, idx: u64) -> Option<(u32, u16, u16, bool)> {
        let deadline = Instant::now() + WAIT;
        loop {
            let cqe = read_cqe(ram, cq_base, idx);
            if cqe.3 {
                return Some(cqe);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn flush_in_flight_does_not_block_io_reads_or_admin_commands() {
        let gate = Gate::new();
        let disk = Arc::new(GatedDisk {
            inner: MemDisk::new(64 * 1024),
            gate: Arc::clone(&gate),
        });
        let rig = bring_up(disk);
        let _release = ReleaseOnDrop(Arc::clone(&gate));
        create_io_queue_pair(&rig);

        // Flush (cid 30) followed by a Read (cid 31) on I/O SQ 1.
        rig.ram.write_bytes(IOSQ, &build_sqe(NVM_FLUSH, 30, 1, 0, 0, 0, 0, 0));
        rig.ram.write_bytes(IOSQ + 64, &build_sqe(NVM_READ, 31, 1, DATA, 0, 0, 0, 0));
        wr32(&rig.bus, TEST_BAR0 + DOORBELL_BASE + 8, 2);
        assert!(gate.wait_entered(), "flush never reached the backend");

        // While the flush is parked, the Read must still complete on I/O CQ 1 ...
        let (_, cid, status, phase) =
            poll_cqe(&rig.ram, IOCQ, 0).expect("read was blocked behind an in-flight flush");
        assert_eq!((cid, status, phase), (31, SC_SUCCESS, true));

        // ... and the admin queue must still be serviced (Identify Controller, slot 2).
        rig.ram.write_bytes(ASQ + 2 * 64, &build_sqe(ADMIN_IDENTIFY, 40, 0, ID_CTRL, 0, 1, 0, 0));
        wr32(&rig.bus, TEST_BAR0 + DOORBELL_BASE, 3);
        let (_, cid, status, _) =
            poll_cqe(&rig.ram, ACQ, 2).expect("admin command was blocked behind an in-flight flush");
        assert_eq!((cid, status), (40, SC_SUCCESS));

        // Releasing the flush delivers its own completion.
        gate.release();
        rig.nvme.flush_worker();
        assert_eq!(read_cqe(&rig.ram, IOCQ, 1), (0, 30, SC_SUCCESS, true));
    }

    #[test]
    fn flush_retired_by_controller_reset_never_posts_a_stale_completion() {
        let gate = Gate::new();
        let disk = Arc::new(GatedDisk {
            inner: MemDisk::new(64 * 1024),
            gate: Arc::clone(&gate),
        });
        let rig = bring_up(disk);
        let _release = ReleaseOnDrop(Arc::clone(&gate));
        create_io_queue_pair(&rig);

        rig.ram.write_bytes(IOSQ, &build_sqe(NVM_FLUSH, 30, 1, 0, 0, 0, 0, 0));
        wr32(&rig.bus, TEST_BAR0 + DOORBELL_BASE + 8, 1);
        assert!(gate.wait_entered(), "flush never reached the backend");

        // Reset the controller while the flush is still in flight, bring the admin
        // queue back up and create the I/O queue pair again (same CQ/SQ addresses).
        wr32(&rig.bus, TEST_BAR0 + REG_CC, 0);
        assert_eq!(rd32(&rig.bus, TEST_BAR0 + REG_CSTS) & CSTS_RDY, 0);
        rig.ram.write_bytes(ACQ, &[0u8; 256]);
        rig.ram.write_bytes(IOCQ, &[0u8; 256]);
        enable_controller(&rig.bus);
        submit_io_queue_create(&rig.bus, &rig.ram, 0);

        // Let the old flush finish and drain everything.
        gate.release();
        rig.nvme.flush_worker();

        // The new admin CQ must hold exactly the two new completions ...
        assert_eq!(read_cqe(&rig.ram, ACQ, 0), (0, 3, SC_SUCCESS, true));
        assert_eq!(read_cqe(&rig.ram, ACQ, 1), (0, 4, SC_SUCCESS, true));
        // ... and no stale entry from the retired flush may appear in either CQ.
        for idx in 2..16 {
            assert!(!read_cqe(&rig.ram, ACQ, idx).3, "stale completion in admin CQ slot {idx}");
        }
        for idx in 0..16 {
            assert!(!read_cqe(&rig.ram, IOCQ, idx).3, "stale completion in I/O CQ slot {idx}");
        }
    }

    /// `MemDisk` that counts host `flush()` calls.
    struct CountingDisk {
        inner: MemDisk,
        flushes: AtomicUsize,
    }

    impl BlockBackend for CountingDisk {
        fn size_bytes(&self) -> u64 {
            self.inner.size_bytes()
        }
        fn sector_size(&self) -> u32 {
            self.inner.sector_size()
        }
        fn read_only(&self) -> bool {
            self.inner.read_only()
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
            self.inner.read_at(offset, buf)
        }
        fn write_at(&self, offset: u64, buf: &[u8]) -> std::io::Result<()> {
            self.inner.write_at(offset, buf)
        }
        fn flush(&self) -> std::io::Result<()> {
            self.flushes.fetch_add(1, Ordering::SeqCst);
            self.inner.flush()
        }
    }

    fn counting_disk() -> Arc<CountingDisk> {
        Arc::new(CountingDisk {
            inner: MemDisk::new(64 * 1024),
            flushes: AtomicUsize::new(0),
        })
    }

    #[test]
    fn background_flusher_writes_back_a_dirty_backlog_without_guest_flush() {
        let disk = counting_disk();
        let rig = bring_up(Arc::clone(&disk) as Arc<dyn BlockBackend>);
        create_io_queue_pair(&rig);

        // One write on I/O SQ 1; no guest Flush follows it.
        rig.ram.write_bytes(DATA, &[0xAB; 512]);
        rig.ram.write_bytes(IOSQ, &build_sqe(NVM_WRITE, 50, 1, DATA, 0, 0, 0, 0));
        wr32(&rig.bus, TEST_BAR0 + DOORBELL_BASE + 8, 1);
        let (_, cid, status, _) = poll_cqe(&rig.ram, IOCQ, 0).expect("write never completed");
        assert_eq!((cid, status), (50, SC_SUCCESS));

        // The background flusher must sync the backlog by itself.
        let deadline = Instant::now() + WAIT;
        while disk.flushes.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "background flusher never flushed the dirty backlog");
            std::thread::sleep(Duration::from_millis(10));
        }

        // With no further writes it must go quiet instead of flushing repeatedly.
        let settled = disk.flushes.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(2500));
        assert_eq!(disk.flushes.load(Ordering::SeqCst), settled, "flusher kept flushing a clean disk");
    }

    #[test]
    fn background_flusher_stays_idle_without_writes() {
        let disk = counting_disk();
        let rig = bring_up(Arc::clone(&disk) as Arc<dyn BlockBackend>);
        create_io_queue_pair(&rig);

        std::thread::sleep(Duration::from_millis(2500));
        assert_eq!(disk.flushes.load(Ordering::SeqCst), 0, "flusher synced a disk nobody wrote");
    }
}
