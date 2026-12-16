//! Hyper-V enlightenments (CPUID `0x1`, `0x4000_0000..=0x4000_0005` and
//! synthetic MSRs `0x4000_0000..=0x4000_00FF`) per the Hyper-V TLFS.
//!
//! Designed for Windows 10/11 and Linux guests running on WHPX:
//! - **Reference TSC page** (`0x4000_0021`) lets the guest compute 10 MHz
//!   monotonic time directly from `RDTSC` with zero VM exits.
//! - **APIC Access MSRs are intentionally not advertised** so WHPX keeps all
//!   LAPIC MMIO (`EOI`, `TPR`, `ICR`) inside the hypervisor with zero exits.
//! - **Relaxed Timing** (`0x4000_0004:EAX[5]`) prevents Windows
//!   `CLOCK_WATCHDOG_TIMEOUT` bugchecks under host scheduling jitter.
//! - **SynIC + Direct-Mode Synthetic Timers** (`STIMER0..3`) run on the shared
//!   [`TimerQueue`] and deliver fixed APIC interrupts to individual vCPUs.
//! - **Guest Crash MSRs** (`0x4000_00E8..=0x4000_00ED`) log Windows BugCheck
//!   codes and parameters when a guest crashes.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use hv::{DeliveryMode, InterruptRequest};
use log::{debug, error};

use crate::guest_ram::GuestRam;
use crate::time::{Clock, TimerId, TimerQueue};

/// CPUID leaves that must be intercepted by the hypervisor for [`HyperV`].
/// Every other leaf executes natively without VM exits.
pub const CPUID_LEAVES: &[u32] = &[
    0x0000_0001,
    0x4000_0000,
    0x4000_0001,
    0x4000_0002,
    0x4000_0003,
    0x4000_0004,
    0x4000_0005,
];

/// Default LAPIC timer frequency advertised to guests (1 GHz, matching WHPX
/// `InterruptClockFrequency` and OVMF `PcdFSBClock`).
pub const DEFAULT_APIC_FREQ_HZ: u64 = 1_000_000_000;

/// Hyper-V reference time base frequency: 10 MHz (100 ns per tick).
pub const REF_TIME_FREQ_HZ: u64 = 10_000_000;

// Synthetic MSR numbers (Hyper-V TLFS).
pub const HV_X64_MSR_GUEST_OS_ID: u32 = 0x4000_0000;
pub const HV_X64_MSR_HYPERCALL: u32 = 0x4000_0001;
pub const HV_X64_MSR_VP_INDEX: u32 = 0x4000_0002;
pub const HV_X64_MSR_TIME_REF_COUNT: u32 = 0x4000_0020;
pub const HV_X64_MSR_REFERENCE_TSC: u32 = 0x4000_0021;
pub const HV_X64_MSR_TSC_FREQUENCY: u32 = 0x4000_0022;
pub const HV_X64_MSR_APIC_FREQUENCY: u32 = 0x4000_0023;

pub const HV_X64_MSR_SCONTROL: u32 = 0x4000_0080;
pub const HV_X64_MSR_SVERSION: u32 = 0x4000_0081;
pub const HV_X64_MSR_SIEFP: u32 = 0x4000_0082;
pub const HV_X64_MSR_SIMP: u32 = 0x4000_0083;
pub const HV_X64_MSR_EOM: u32 = 0x4000_0084;
pub const HV_X64_MSR_SINT0: u32 = 0x4000_0090;
pub const HV_X64_MSR_SINT15: u32 = 0x4000_009F;

pub const HV_X64_MSR_STIMER0_CONFIG: u32 = 0x4000_00B0;
pub const HV_X64_MSR_STIMER3_COUNT: u32 = 0x4000_00B7;

pub const HV_X64_MSR_CRASH_P0: u32 = 0x4000_00E8;
pub const HV_X64_MSR_CRASH_P4: u32 = 0x4000_00EC;
pub const HV_X64_MSR_CRASH_CTL: u32 = 0x4000_00ED;

// CPUID 0x4000_0003:EAX feature privilege bits.
const PRIV_TIME_REF_COUNT: u32 = 1 << 1;
const PRIV_SYNIC: u32 = 1 << 2;
const PRIV_STIMER: u32 = 1 << 3;
const PRIV_HYPERCALL: u32 = 1 << 5;
const PRIV_VP_INDEX: u32 = 1 << 6;
const PRIV_REFERENCE_TSC: u32 = 1 << 9;
const PRIV_FREQUENCY_REGS: u32 = 1 << 11;

// CPUID 0x4000_0003:EDX miscellaneous feature bits.
const MISC_FREQUENCY_REGS_AVAILABLE: u32 = 1 << 8;
const MISC_GUEST_CRASH_MSR_AVAILABLE: u32 = 1 << 10;
const MISC_DIRECT_STIMER_AVAILABLE: u32 = 1 << 19;

// CPUID 0x4000_0004:EAX recommendation bits.
const REC_RELAXED_TIMING: u32 = 1 << 5;
const REC_SPINLOCK_RETRIES: u32 = 0x0000_0FFF;

// STIMER config bit masks (TLFS §12.8.1).
const STIMER_CFG_ENABLE: u64 = 1 << 0;
const STIMER_CFG_PERIODIC: u64 = 1 << 1;
const STIMER_CFG_AUTO_ENABLE: u64 = 1 << 3;
const STIMER_CFG_DIRECT_MODE: u64 = 1 << 12;

/// SynIC SINT masked bit (bit 16).
const SINT_MASKED: u64 = 1 << 16;
/// SynIC message type for synthetic timer expiration (`HVMSG_TIMER_EXPIRED`).
const HVMSG_TIMER_EXPIRED: u32 = 0x8000_0010;
/// `HV_X64_MSR_CRASH_CTL` bit 63: guest crash notification trigger.
const CRASH_CTL_NOTIFY: u64 = 1 << 63;

/// Minimum periodic synthetic timer interval (100 us = 1000 ticks at 10 MHz)
/// to avoid livelocking the timer thread if a guest writes a tiny period.
const MIN_PERIODIC_TICKS: u64 = 1_000;

/// Minimal hypercall page stub: `mov eax, 2 (HV_STATUS_INVALID_HYPERCALL_CODE); ret`.
/// Valid in both 32-bit protected mode and 64-bit long mode.
const HYPERCALL_STUB: [u8; 6] = [0xB8, 0x02, 0x00, 0x00, 0x00, 0xC3];

/// Callback that delivers an APIC interrupt message (typically `Vm::request_interrupt`).
pub type InterruptDeliverFn = Arc<dyn Fn(&InterruptRequest) + Send + Sync>;

/// Callback that reads a vCPU's current guest TSC counter (typically `Vm::vcpu_tsc`).
pub type TscReadFn = Arc<dyn Fn(u32) -> Option<u64> + Send + Sync>;

#[derive(Default)]
struct StimerState {
    config: u64,
    count: u64,
    timer_id: Option<TimerId>,
    generation: u64,
}

struct VcpuState {
    scontrol: u64,
    siefp: u64,
    simp: u64,
    sint: [u64; 16],
    stimer: [StimerState; 4],
}

impl Default for VcpuState {
    fn default() -> Self {
        Self {
            scontrol: 0,
            siefp: 0,
            simp: 0,
            sint: [SINT_MASKED; 16],
            stimer: std::array::from_fn(|_| StimerState::default()),
        }
    }
}

struct Inner {
    guest_os_id: u64,
    hypercall_msr: u64,
    reference_tsc_msr: u64,
    crash_params: [u64; 5],
    crash_ctl: u64,
    vcpus: Vec<VcpuState>,
}

/// Partition-wide Hyper-V enlightenment state shared across all vCPU threads.
pub struct HyperV {
    vcpu_count: u32,
    tsc_freq_hz: u64,
    apic_freq_hz: u64,
    ram: Arc<dyn GuestRam>,
    clock: Arc<dyn Clock>,
    timers: Arc<dyn TimerQueue>,
    deliver_irq: InterruptDeliverFn,
    read_tsc: Option<TscReadFn>,
    inner: Mutex<Inner>,
}

impl HyperV {
    /// Create a Hyper-V enlightenment provider for `vcpu_count` vCPUs.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        vcpu_count: u32,
        tsc_freq_hz: u64,
        apic_freq_hz: u64,
        ram: Arc<dyn GuestRam>,
        clock: Arc<dyn Clock>,
        timers: Arc<dyn TimerQueue>,
        deliver_irq: InterruptDeliverFn,
        read_tsc: Option<TscReadFn>,
    ) -> Arc<Self> {
        let count = vcpu_count.max(1) as usize;
        let inner = Inner {
            guest_os_id: 0,
            hypercall_msr: 0,
            reference_tsc_msr: 0,
            crash_params: [0; 5],
            crash_ctl: 0,
            vcpus: (0..count).map(|_| VcpuState::default()).collect(),
        };
        Arc::new(Self {
            vcpu_count: vcpu_count.max(1),
            tsc_freq_hz: tsc_freq_hz.max(1),
            apic_freq_hz: apic_freq_hz.max(1),
            ram,
            clock,
            timers,
            deliver_irq,
            read_tsc,
            inner: Mutex::new(inner),
        })
    }

    /// Reference TSC page `tsc_scale = floor((10_000_000 * 2^64) / tsc_freq_hz)`.
    pub fn tsc_scale(&self) -> u64 {
        let num = (u128::from(REF_TIME_FREQ_HZ)) << 64;
        (num / u128::from(self.tsc_freq_hz)) as u64
    }

    /// Current Hyper-V reference time in 100 ns units (10 MHz).
    pub fn ref_time_100ns(&self) -> u64 {
        (self.clock.now().as_nanos() / 100) as u64
    }

    /// Handle an intercepted `CPUID` instruction. `regs` enters with the
    /// hypervisor's default `[eax, ebx, ecx, edx]`.
    pub fn cpuid(&self, _vcpu: u32, leaf: u32, _subleaf: u32, regs: &mut [u32; 4]) {
        match leaf {
            0x0000_0001 => {
                // Advertise hypervisor present while preserving host CPU features.
                regs[2] |= 1 << 31;
            }
            0x4000_0000 => {
                regs[0] = 0x4000_0005;
                regs[1] = u32::from_le_bytes(*b"Micr");
                regs[2] = u32::from_le_bytes(*b"osof");
                regs[3] = u32::from_le_bytes(*b"t Hv");
            }
            0x4000_0001 => {
                regs[0] = u32::from_le_bytes(*b"Hv#1");
                regs[1] = 0;
                regs[2] = 0;
                regs[3] = 0;
            }
            0x4000_0002 => {
                // Windows 10/11-compatible version identity (build 19041, v10.0).
                regs[0] = 19041;
                regs[1] = 10 << 16;
                regs[2] = 0;
                regs[3] = 0;
            }
            0x4000_0003 => {
                regs[0] = PRIV_TIME_REF_COUNT
                    | PRIV_SYNIC
                    | PRIV_STIMER
                    | PRIV_HYPERCALL
                    | PRIV_VP_INDEX
                    | PRIV_REFERENCE_TSC
                    | PRIV_FREQUENCY_REGS;
                regs[1] = 0;
                regs[2] = 0;
                regs[3] = MISC_FREQUENCY_REGS_AVAILABLE
                    | MISC_GUEST_CRASH_MSR_AVAILABLE
                    | MISC_DIRECT_STIMER_AVAILABLE;
            }
            0x4000_0004 => {
                regs[0] = REC_RELAXED_TIMING;
                regs[1] = REC_SPINLOCK_RETRIES;
                regs[2] = 0;
                regs[3] = 0;
            }
            0x4000_0005 => {
                regs[0] = self.vcpu_count;
                regs[1] = self.vcpu_count;
                regs[2] = 0;
                regs[3] = 0;
            }
            _ => {}
        }
    }

    /// Handle an intercepted `RDMSR` on `vcpu`. Returns `None` for non-Hyper-V MSRs.
    pub fn msr_read(&self, vcpu: u32, msr: u32) -> Option<u64> {
        match msr {
            HV_X64_MSR_VP_INDEX => Some(u64::from(vcpu)),
            HV_X64_MSR_TIME_REF_COUNT => Some(self.ref_time_100ns()),
            HV_X64_MSR_TSC_FREQUENCY => Some(self.tsc_freq_hz),
            HV_X64_MSR_APIC_FREQUENCY => Some(self.apic_freq_hz),
            HV_X64_MSR_SVERSION => Some(1),
            HV_X64_MSR_EOM => Some(0),
            HV_X64_MSR_GUEST_OS_ID => Some(self.lock().guest_os_id),
            HV_X64_MSR_HYPERCALL => Some(self.lock().hypercall_msr),
            HV_X64_MSR_REFERENCE_TSC => Some(self.lock().reference_tsc_msr),
            HV_X64_MSR_SCONTROL => self.lock().vcpus.get(vcpu as usize).map(|v| v.scontrol),
            HV_X64_MSR_SIEFP => self.lock().vcpus.get(vcpu as usize).map(|v| v.siefp),
            HV_X64_MSR_SIMP => self.lock().vcpus.get(vcpu as usize).map(|v| v.simp),
            HV_X64_MSR_SINT0..=HV_X64_MSR_SINT15 => {
                let idx = (msr - HV_X64_MSR_SINT0) as usize;
                self.lock().vcpus.get(vcpu as usize).map(|v| v.sint[idx])
            }
            HV_X64_MSR_STIMER0_CONFIG..=HV_X64_MSR_STIMER3_COUNT => {
                let timer_idx = ((msr - HV_X64_MSR_STIMER0_CONFIG) / 2) as usize;
                let is_count = (msr - HV_X64_MSR_STIMER0_CONFIG) % 2 == 1;
                self.lock().vcpus.get(vcpu as usize).map(|v| {
                    let st = &v.stimer[timer_idx];
                    if is_count { st.count } else { st.config }
                })
            }
            HV_X64_MSR_CRASH_P0..=HV_X64_MSR_CRASH_P4 => {
                let idx = (msr - HV_X64_MSR_CRASH_P0) as usize;
                Some(self.lock().crash_params[idx])
            }
            HV_X64_MSR_CRASH_CTL => Some(self.lock().crash_ctl),
            _ => None,
        }
    }

    /// Handle an intercepted `WRMSR` on `vcpu`. Returns `true` if handled.
    pub fn msr_write(self: &Arc<Self>, vcpu: u32, msr: u32, val: u64) -> bool {
        match msr {
            HV_X64_MSR_GUEST_OS_ID => {
                let mut inner = self.lock();
                inner.guest_os_id = val;
                if val == 0 {
                    // Clearing Guest OS ID disables the hypercall page per TLFS.
                    inner.hypercall_msr &= !1;
                }
                debug!("Hyper-V GUEST_OS_ID = {val:#x}");
                true
            }
            HV_X64_MSR_HYPERCALL => {
                let mut inner = self.lock();
                if val & 1 != 0 && inner.guest_os_id != 0 {
                    let gpa = val & !0xFFF;
                    let mut page = [0u8; 4096];
                    page[..HYPERCALL_STUB.len()].copy_from_slice(&HYPERCALL_STUB);
                    if gpa != 0 && self.ram.write(gpa, &page) {
                        inner.hypercall_msr = val;
                        debug!("Hyper-V hypercall page installed at GPA {gpa:#x}");
                    } else {
                        inner.hypercall_msr = val & !1;
                    }
                } else {
                    inner.hypercall_msr = val & !1;
                }
                true
            }
            HV_X64_MSR_REFERENCE_TSC => {
                let mut inner = self.lock();
                if val & 1 != 0 {
                    let gpa = val & !0xFFF;
                    let scale = self.tsc_scale();
                    // Align guest Reference TSC page with `TIME_REF_COUNT` (`self.clock`) so
                    // STIMER absolute deadlines computed from the TSC page match `self.clock`.
                    let tsc_offset: i64 = if let Some(ref read_tsc) = self.read_tsc
                        && let Some(guest_tsc) = read_tsc(vcpu)
                    {
                        let ref_now = self.ref_time_100ns();
                        let scaled = ((u128::from(guest_tsc) * u128::from(scale)) >> 64) as i128;
                        (i128::from(ref_now) - scaled) as i64
                    } else {
                        0
                    };
                    let mut page = [0u8; 4096];
                    // Offset 0: tsc_sequence = 1 (valid).
                    page[0..4].copy_from_slice(&1u32.to_le_bytes());
                    // Offset 8: tsc_scale = floor((10_000_000 << 64) / tsc_freq_hz).
                    page[8..16].copy_from_slice(&scale.to_le_bytes());
                    // Offset 16: tsc_offset aligning guest RDTSC to TIME_REF_COUNT.
                    page[16..24].copy_from_slice(&tsc_offset.to_le_bytes());
                    if gpa != 0 && self.ram.write(gpa, &page) {
                        inner.reference_tsc_msr = val;
                        debug!(
                            "Hyper-V reference TSC page installed at GPA {gpa:#x} (freq={} Hz, scale={:#x}, offset={tsc_offset})",
                            self.tsc_freq_hz, scale
                        );
                    } else {
                        inner.reference_tsc_msr = val & !1;
                    }
                } else {
                    inner.reference_tsc_msr = val & !1;
                }
                true
            }
            HV_X64_MSR_VP_INDEX
            | HV_X64_MSR_TIME_REF_COUNT
            | HV_X64_MSR_TSC_FREQUENCY
            | HV_X64_MSR_APIC_FREQUENCY
            | HV_X64_MSR_SVERSION => true,
            HV_X64_MSR_SCONTROL => {
                if let Some(vp) = self.lock().vcpus.get_mut(vcpu as usize) {
                    vp.scontrol = val;
                }
                true
            }
            HV_X64_MSR_SIEFP => {
                if let Some(vp) = self.lock().vcpus.get_mut(vcpu as usize) {
                    vp.siefp = val;
                }
                true
            }
            HV_X64_MSR_SIMP => {
                if let Some(vp) = self.lock().vcpus.get_mut(vcpu as usize) {
                    vp.simp = val;
                }
                true
            }
            HV_X64_MSR_EOM => true,
            HV_X64_MSR_SINT0..=HV_X64_MSR_SINT15 => {
                let idx = (msr - HV_X64_MSR_SINT0) as usize;
                if let Some(vp) = self.lock().vcpus.get_mut(vcpu as usize) {
                    vp.sint[idx] = val;
                }
                true
            }
            HV_X64_MSR_STIMER0_CONFIG..=HV_X64_MSR_STIMER3_COUNT => {
                let timer_idx = ((msr - HV_X64_MSR_STIMER0_CONFIG) / 2) as usize;
                let is_count = (msr - HV_X64_MSR_STIMER0_CONFIG) % 2 == 1;
                self.write_stimer(vcpu, timer_idx, is_count, val);
                true
            }
            HV_X64_MSR_CRASH_P0..=HV_X64_MSR_CRASH_P4 => {
                let idx = (msr - HV_X64_MSR_CRASH_P0) as usize;
                self.lock().crash_params[idx] = val;
                true
            }
            HV_X64_MSR_CRASH_CTL => {
                let mut inner = self.lock();
                inner.crash_ctl = val;
                if val & CRASH_CTL_NOTIFY != 0 {
                    let p = inner.crash_params;
                    error!(
                        "Hyper-V guest crash notified (vCPU {vcpu}): P0={:#x} P1={:#x} P2={:#x} P3={:#x} P4={:#x}",
                        p[0], p[1], p[2], p[3], p[4]
                    );
                }
                true
            }
            _ => false,
        }
    }

    /// Snapshot the last recorded guest crash parameters (for diagnostics/tests).
    pub fn crash_params(&self) -> [u64; 5] {
        self.lock().crash_params
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn write_stimer(self: &Arc<Self>, vcpu: u32, timer_idx: usize, is_count: bool, val: u64) {
        let mut inner = self.lock();
        let Some(vp) = inner.vcpus.get_mut(vcpu as usize) else {
            return;
        };
        let st = &mut vp.stimer[timer_idx];
        if let Some(old_id) = st.timer_id.take() {
            self.timers.cancel(old_id);
        }
        st.generation = st.generation.wrapping_add(1);

        if is_count {
            st.count = val;
            if val == 0 {
                st.config &= !STIMER_CFG_ENABLE;
            } else if st.config & STIMER_CFG_AUTO_ENABLE != 0 {
                st.config |= STIMER_CFG_ENABLE;
            }
        } else {
            st.config = val;
            if val & STIMER_CFG_ENABLE != 0 && st.count == 0 {
                // TLFS: enabling with count == 0 clears Enable.
                st.config &= !STIMER_CFG_ENABLE;
            }
        }

        if st.config & STIMER_CFG_ENABLE != 0 && st.count != 0 {
            let deadline = self.stimer_deadline(st.config, st.count, self.clock.now());
            let generation = st.generation;
            let me = Arc::clone(self);
            st.timer_id = Some(self.timers.schedule(
                deadline,
                Box::new(move || me.on_stimer_fire(vcpu, timer_idx, generation, deadline)),
            ));
        }
    }

    fn stimer_deadline(&self, config: u64, count: u64, now: Duration) -> Duration {
        if config & STIMER_CFG_PERIODIC != 0 {
            let period_ticks = count.max(MIN_PERIODIC_TICKS);
            now.saturating_add(Duration::from_nanos(period_ticks.saturating_mul(100)))
        } else {
            // One-shot: absolute expiration time in 100 ns units.
            let target = Duration::from_nanos(count.saturating_mul(100));
            target.max(now)
        }
    }

    fn on_stimer_fire(self: &Arc<Self>, vcpu: u32, timer_idx: usize, generation: u64, scheduled_at: Duration) {
        let irq_to_deliver: Option<InterruptRequest>;
        {
            let mut inner = self.lock();
            let Some(vp) = inner.vcpus.get_mut(vcpu as usize) else {
                return;
            };
            let st = &mut vp.stimer[timer_idx];
            if st.generation != generation || st.config & STIMER_CFG_ENABLE == 0 {
                return;
            }
            st.timer_id = None;
            let cfg = st.config;
            let count = st.count;
            let periodic = cfg & STIMER_CFG_PERIODIC != 0;

            if periodic && count != 0 {
                let period = Duration::from_nanos(count.max(MIN_PERIODIC_TICKS).saturating_mul(100));
                let now = self.clock.now();
                let next = scheduled_at.saturating_add(period).max(now);
                let next_gen = st.generation;
                let me = Arc::clone(self);
                st.timer_id = Some(self.timers.schedule(
                    next,
                    Box::new(move || me.on_stimer_fire(vcpu, timer_idx, next_gen, next)),
                ));
            } else {
                st.config &= !STIMER_CFG_ENABLE;
            }

            if cfg & STIMER_CFG_DIRECT_MODE != 0 {
                let vector = ((cfg >> 4) & 0xFF) as u8;
                irq_to_deliver = (vector >= 0x10).then_some(InterruptRequest {
                    vector,
                    delivery: DeliveryMode::Fixed,
                    destination: vcpu,
                    logical_destination: false,
                    level_triggered: false,
                });
            } else {
                let sintx = ((cfg >> 16) & 0x0F) as usize;
                let sint_val = vp.sint[sintx];
                let vector = (sint_val & 0xFF) as u8;
                let masked = sint_val & SINT_MASKED != 0;
                if !masked && vector >= 0x10 {
                    // Post HVMSG_TIMER_EXPIRED into SIMP slot if SIMP is enabled.
                    if vp.simp & 1 != 0 {
                        let slot_gpa = (vp.simp & !0xFFF) + (sintx as u64) * 256;
                        let mut hdr = [0u8; 4];
                        if self.ram.read(slot_gpa, &mut hdr) && u32::from_le_bytes(hdr) == 0 {
                            let mut msg = [0u8; 40];
                            msg[0..4].copy_from_slice(&HVMSG_TIMER_EXPIRED.to_le_bytes());
                            msg[4] = 24; // payload size
                            // Payload at offset 16: timer_index (u32), reserved (u32),
                            // expiration_time (u64), delivery_time (u64).
                            msg[16..20].copy_from_slice(&(timer_idx as u32).to_le_bytes());
                            let exp_100ns = (scheduled_at.as_nanos() / 100) as u64;
                            let del_100ns = self.ref_time_100ns();
                            msg[24..32].copy_from_slice(&exp_100ns.to_le_bytes());
                            msg[32..40].copy_from_slice(&del_100ns.to_le_bytes());
                            self.ram.write(slot_gpa, &msg);
                        }
                    }
                    irq_to_deliver = Some(InterruptRequest {
                        vector,
                        delivery: DeliveryMode::Fixed,
                        destination: vcpu,
                        logical_destination: false,
                        level_triggered: false,
                    });
                } else {
                    irq_to_deliver = None;
                }
            }
        }

        if let Some(req) = irq_to_deliver {
            (self.deliver_irq)(&req);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ManualClock, ManualTimers};

    struct VecRam(Mutex<Vec<u8>>);

    impl VecRam {
        fn new(size: usize) -> Arc<Self> {
            Arc::new(Self(Mutex::new(vec![0u8; size])))
        }
        fn read_u32(&self, addr: u64) -> u32 {
            let mut b = [0u8; 4];
            self.read(addr, &mut b);
            u32::from_le_bytes(b)
        }
        fn read_u64(&self, addr: u64) -> u64 {
            let mut b = [0u8; 8];
            self.read(addr, &mut b);
            u64::from_le_bytes(b)
        }
    }

    impl GuestRam for VecRam {
        fn read(&self, gpa: u64, dst: &mut [u8]) -> bool {
            let mem = self.0.lock().unwrap();
            let start = gpa as usize;
            let Some(end) = start.checked_add(dst.len()) else {
                return false;
            };
            if end > mem.len() {
                return false;
            }
            dst.copy_from_slice(&mem[start..end]);
            true
        }
        fn write(&self, gpa: u64, src: &[u8]) -> bool {
            let mut mem = self.0.lock().unwrap();
            let start = gpa as usize;
            let Some(end) = start.checked_add(src.len()) else {
                return false;
            };
            if end > mem.len() {
                return false;
            }
            mem[start..end].copy_from_slice(src);
            true
        }
    }

    struct Harness {
        hv: Arc<HyperV>,
        ram: Arc<VecRam>,
        timers: Arc<ManualTimers>,
        irqs: Arc<Mutex<Vec<InterruptRequest>>>,
    }

    fn harness(vcpus: u32, tsc_freq: u64) -> Harness {
        let ram = VecRam::new(64 * 1024);
        let clock = Arc::new(ManualClock::new());
        let timers = Arc::new(ManualTimers::new(Arc::clone(&clock)));
        let irqs = Arc::new(Mutex::new(Vec::new()));
        let irqs_cb = Arc::clone(&irqs);
        let hv = HyperV::new(
            vcpus,
            tsc_freq,
            DEFAULT_APIC_FREQ_HZ,
            ram.clone(),
            clock,
            timers.clone(),
            Arc::new(move |req| irqs_cb.lock().unwrap().push(*req)),
            None,
        );
        Harness { hv, ram, timers, irqs }
    }

    #[test]
    fn cpuid_leaves_match_hyperv_tlfs() {
        let h = harness(4, 3_000_000_000);
        let hv = &h.hv;

        let mut regs = [0x1111, 0x2222, 0x3333, 0x4444];
        hv.cpuid(0, 0x1, 0, &mut regs);
        assert_eq!(regs[0], 0x1111);
        assert_eq!(regs[2], 0x3333 | (1 << 31));

        let mut regs = [0; 4];
        hv.cpuid(0, 0x4000_0000, 0, &mut regs);
        assert_eq!(regs[0], 0x4000_0005);
        assert_eq!(regs[1], u32::from_le_bytes(*b"Micr"));
        assert_eq!(regs[2], u32::from_le_bytes(*b"osof"));
        assert_eq!(regs[3], u32::from_le_bytes(*b"t Hv"));

        hv.cpuid(0, 0x4000_0001, 0, &mut regs);
        assert_eq!(regs[0], u32::from_le_bytes(*b"Hv#1"));

        hv.cpuid(0, 0x4000_0003, 0, &mut regs);
        assert_ne!(regs[0] & PRIV_REFERENCE_TSC, 0);
        assert_ne!(regs[0] & PRIV_FREQUENCY_REGS, 0);
        assert_eq!(regs[0] & (1 << 4), 0, "LAPIC MSR access must stay off");
        assert_ne!(regs[3] & MISC_FREQUENCY_REGS_AVAILABLE, 0);
        assert_ne!(regs[3] & MISC_GUEST_CRASH_MSR_AVAILABLE, 0);
        assert_ne!(regs[3] & MISC_DIRECT_STIMER_AVAILABLE, 0);

        hv.cpuid(0, 0x4000_0004, 0, &mut regs);
        assert_eq!(regs[0], REC_RELAXED_TIMING);

        hv.cpuid(0, 0x4000_0005, 0, &mut regs);
        assert_eq!((regs[0], regs[1]), (4, 4));
    }

    #[test]
    fn reference_tsc_page_scale_converts_one_second_accurately() {
        let freq = 2_803_198_597u64;
        let h = harness(2, freq);
        let (hv, ram) = (&h.hv, &h.ram);
        assert_eq!(hv.msr_read(0, HV_X64_MSR_TSC_FREQUENCY), Some(freq));
        assert_eq!(hv.msr_read(0, HV_X64_MSR_APIC_FREQUENCY), Some(DEFAULT_APIC_FREQ_HZ));
        assert_eq!(hv.msr_read(1, HV_X64_MSR_VP_INDEX), Some(1));

        let page_gpa = 0x4000u64;
        assert!(hv.msr_write(0, HV_X64_MSR_REFERENCE_TSC, page_gpa | 1));
        assert_eq!(hv.msr_read(0, HV_X64_MSR_REFERENCE_TSC), Some(page_gpa | 1));
        assert_eq!(ram.read_u32(page_gpa), 1, "tsc_sequence");
        let scale = ram.read_u64(page_gpa + 8);
        let offset = ram.read_u64(page_gpa + 16) as i64;
        assert_eq!(offset, 0);

        // One second of TSC ticks multiplied by scale >> 64 must equal 10_000_000 (100 ns units).
        let one_sec_100ns = ((u128::from(freq) * u128::from(scale)) >> 64) as u64;
        assert!((9_999_999..=10_000_000).contains(&one_sec_100ns), "got {one_sec_100ns}");
    }

    #[test]
    fn reference_tsc_page_aligns_offset_to_clock_epoch() {
        let freq = 2_000_000_000u64; // 2 GHz
        let ram = VecRam::new(64 * 1024);
        let clock = Arc::new(ManualClock::new());
        let timers = Arc::new(ManualTimers::new(Arc::clone(&clock)));
        // Advance VM clock to 5 seconds (50_000_000 ticks at 10 MHz), while guest TSC
        // reads only 2 seconds (4_000_000_000 cycles).
        timers.advance(Duration::from_secs(5));
        let hv = HyperV::new(
            1,
            freq,
            DEFAULT_APIC_FREQ_HZ,
            ram.clone(),
            clock,
            timers,
            Arc::new(|_| {}),
            Some(Arc::new(|_| Some(4_000_000_000))),
        );
        let page_gpa = 0x4000u64;
        assert!(hv.msr_write(0, HV_X64_MSR_REFERENCE_TSC, page_gpa | 1));
        let scale = ram.read_u64(page_gpa + 8);
        let offset = ram.read_u64(page_gpa + 16) as i64;
        let computed = (((4_000_000_000u128 * u128::from(scale)) >> 64) as i64).wrapping_add(offset);
        assert_eq!(computed, 50_000_000, "TSC page must align with TIME_REF_COUNT");
    }

    #[test]
    fn hypercall_page_installs_stub_when_guest_os_id_is_set() {
        let h = harness(1, 3_000_000_000);
        let (hv, ram) = (&h.hv, &h.ram);
        let page_gpa = 0x2000u64;

        // Without GUEST_OS_ID, enabling hypercall page stays disabled.
        assert!(hv.msr_write(0, HV_X64_MSR_HYPERCALL, page_gpa | 1));
        assert_eq!(hv.msr_read(0, HV_X64_MSR_HYPERCALL), Some(page_gpa));

        // With GUEST_OS_ID set, stub bytes are written.
        assert!(hv.msr_write(0, HV_X64_MSR_GUEST_OS_ID, 0x0001_0000_0000_0000));
        assert!(hv.msr_write(0, HV_X64_MSR_HYPERCALL, page_gpa | 1));
        assert_eq!(hv.msr_read(0, HV_X64_MSR_HYPERCALL), Some(page_gpa | 1));
        let mut stub = [0u8; 6];
        ram.read(page_gpa, &mut stub);
        assert_eq!(stub, HYPERCALL_STUB);
    }

    #[test]
    fn direct_mode_stimer_fires_oneshot_and_periodic() {
        let h = harness(2, 3_000_000_000);
        let (hv, timers, irqs) = (&h.hv, &h.timers, &h.irqs);

        // One-shot DirectMode STIMER0 on vCPU 1, vector 0x45, AutoEnable.
        let cfg = STIMER_CFG_AUTO_ENABLE | STIMER_CFG_DIRECT_MODE | (0x45 << 4);
        assert!(hv.msr_write(1, HV_X64_MSR_STIMER0_CONFIG, cfg));
        // Absolute expiration at 10 ms = 100_000 ticks (100 ns each).
        assert!(hv.msr_write(1, HV_X64_MSR_STIMER0_CONFIG + 1, 100_000));
        assert_ne!(hv.msr_read(1, HV_X64_MSR_STIMER0_CONFIG).unwrap() & STIMER_CFG_ENABLE, 0);

        timers.advance(Duration::from_millis(5));
        assert!(irqs.lock().unwrap().is_empty());

        timers.advance(Duration::from_millis(5));
        let delivered = irqs.lock().unwrap().clone();
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].vector, 0x45);
        assert_eq!(delivered[0].destination, 1);
        assert_eq!(
            hv.msr_read(1, HV_X64_MSR_STIMER0_CONFIG).unwrap() & STIMER_CFG_ENABLE,
            0,
            "one-shot clears Enable"
        );

        // Periodic DirectMode STIMER0 on vCPU 0, vector 0x52, period = 2 ms (20_000 ticks).
        irqs.lock().unwrap().clear();
        let pcfg = STIMER_CFG_AUTO_ENABLE | STIMER_CFG_PERIODIC | STIMER_CFG_DIRECT_MODE | (0x52 << 4);
        assert!(hv.msr_write(0, HV_X64_MSR_STIMER0_CONFIG, pcfg));
        assert!(hv.msr_write(0, HV_X64_MSR_STIMER0_CONFIG + 1, 20_000));

        for expected in 1..=3 {
            timers.advance(Duration::from_millis(2));
            assert_eq!(irqs.lock().unwrap().len(), expected);
        }
        // Writing count = 0 disables periodic timer.
        assert!(hv.msr_write(0, HV_X64_MSR_STIMER0_CONFIG + 1, 0));
        timers.advance(Duration::from_millis(10));
        assert_eq!(irqs.lock().unwrap().len(), 3);
    }

    #[test]
    fn sint_mode_stimer_posts_simp_message_and_delivers_irq() {
        let h = harness(1, 3_000_000_000);
        let (hv, ram, timers, irqs) = (&h.hv, &h.ram, &h.timers, &h.irqs);
        let simp_gpa = 0x3000u64;
        assert!(hv.msr_write(0, HV_X64_MSR_SIMP, simp_gpa | 1));
        // Unmask SINT2 with vector 0x60.
        assert!(hv.msr_write(0, HV_X64_MSR_SINT0 + 2, 0x60));
        let cfg = STIMER_CFG_AUTO_ENABLE | (2 << 16);
        assert!(hv.msr_write(0, HV_X64_MSR_STIMER0_CONFIG, cfg));
        assert!(hv.msr_write(0, HV_X64_MSR_STIMER0_CONFIG + 1, 50_000)); // 5 ms

        timers.advance(Duration::from_millis(5));

        let delivered = irqs.lock().unwrap().clone();
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].vector, 0x60);
        // Check SIMP slot 2 (offset 2 * 256) received HVMSG_TIMER_EXPIRED.
        assert_eq!(ram.read_u32(simp_gpa + 512), HVMSG_TIMER_EXPIRED);
    }

    #[test]
    fn crash_msrs_record_parameters() {
        let h = harness(1, 3_000_000_000);
        let hv = &h.hv;
        assert!(hv.msr_write(0, HV_X64_MSR_CRASH_P0, 0x101));
        assert!(hv.msr_write(0, HV_X64_MSR_CRASH_P0 + 1, 0xDEAD));
        assert!(hv.msr_write(0, HV_X64_MSR_CRASH_CTL, CRASH_CTL_NOTIFY));
        assert_eq!(hv.crash_params()[0], 0x101);
        assert_eq!(hv.crash_params()[1], 0xDEAD);
    }
}
