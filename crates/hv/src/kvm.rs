//! Linux KVM (`/dev/kvm`) x86_64 hypervisor backend.
//!
//! ABI structures, ioctl numbers, and segment-attribute conversions are compiled
//! and unit-tested on all platforms so the Linux backend never suffers silent
//! layout drift; the runtime `/dev/kvm` implementation is active on
//! `#[cfg(target_os = "linux")]`.

use crate::{DescriptorTable, Segment, SpecialRegs, StandardRegs};

// Linux generic ioctl encoding (`include/uapi/asm-generic/ioctl.h`).
const IOC_NONE: u32 = 0;
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;
const KVMIO: u8 = 0xAE;

pub const fn kvm_io(nr: u8) -> u64 {
    ((IOC_NONE as u64) << 30) | ((KVMIO as u64) << 8) | (nr as u64)
}

pub const fn kvm_ior<T>(nr: u8) -> u64 {
    ((IOC_READ as u64) << 30)
        | ((std::mem::size_of::<T>() as u64) << 16)
        | ((KVMIO as u64) << 8)
        | (nr as u64)
}

pub const fn kvm_iow<T>(nr: u8) -> u64 {
    ((IOC_WRITE as u64) << 30)
        | ((std::mem::size_of::<T>() as u64) << 16)
        | ((KVMIO as u64) << 8)
        | (nr as u64)
}

pub const fn kvm_iowr<T>(nr: u8) -> u64 {
    (((IOC_READ | IOC_WRITE) as u64) << 30)
        | ((std::mem::size_of::<T>() as u64) << 16)
        | ((KVMIO as u64) << 8)
        | (nr as u64)
}

// System / VM / vCPU KVM ioctl request codes (Linux x86_64 ABI).
pub const KVM_GET_API_VERSION: u64 = kvm_io(0x00);
pub const KVM_CREATE_VM: u64 = kvm_io(0x01);
pub const KVM_GET_VCPU_MMAP_SIZE: u64 = kvm_io(0x04);
pub const KVM_CREATE_VCPU: u64 = kvm_io(0x41);
pub const KVM_GET_DIRTY_LOG: u64 = kvm_iow::<KvmDirtyLog>(0x42);
pub const KVM_SET_USER_MEMORY_REGION: u64 = kvm_iow::<KvmUserspaceMemoryRegion>(0x46);
pub const KVM_SET_TSS_ADDR: u64 = kvm_io(0x47);
pub const KVM_SET_IDENTITY_MAP_ADDR: u64 = kvm_iow::<u64>(0x48);
pub const KVM_CREATE_IRQCHIP: u64 = kvm_io(0x60);
pub const KVM_RUN: u64 = kvm_io(0x80);
pub const KVM_GET_REGS: u64 = kvm_ior::<KvmRegs>(0x81);
pub const KVM_SET_REGS: u64 = kvm_iow::<KvmRegs>(0x82);
pub const KVM_GET_SREGS: u64 = kvm_ior::<KvmSregs>(0x83);
pub const KVM_SET_SREGS: u64 = kvm_iow::<KvmSregs>(0x84);
pub const KVM_INTERRUPT: u64 = kvm_iow::<KvmInterrupt>(0x86);
pub const KVM_SIGNAL_MSI: u64 = kvm_iow::<KvmMsi>(0xA5);

pub const KVM_API_VERSION: i32 = 12;
pub const KVM_MEM_LOG_DIRTY_PAGES: u32 = 1 << 0;
pub const KVM_MEM_READONLY: u32 = 1 << 1;

// `kvm_run.exit_reason` constants.
pub const KVM_EXIT_UNKNOWN: u32 = 0;
pub const KVM_EXIT_IO: u32 = 2;
pub const KVM_EXIT_HLT: u32 = 5;
pub const KVM_EXIT_MMIO: u32 = 6;
pub const KVM_EXIT_IRQ_WINDOW_OPEN: u32 = 7;
pub const KVM_EXIT_SHUTDOWN: u32 = 8;
pub const KVM_EXIT_INTR: u32 = 10;

pub const KVM_EXIT_IO_IN: u8 = 0;
pub const KVM_EXIT_IO_OUT: u8 = 1;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct KvmUserspaceMemoryRegion {
    pub slot: u32,
    pub flags: u32,
    pub guest_phys_addr: u64,
    pub memory_size: u64,
    pub userspace_addr: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct KvmDirtyLog {
    pub slot: u32,
    pub padding1: u32,
    pub dirty_bitmap: *mut u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct KvmInterrupt {
    pub irq: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct KvmMsi {
    pub address_lo: u32,
    pub address_hi: u32,
    pub data: u32,
    pub flags: u32,
    pub devid: u32,
    pub pad: [u8; 12],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KvmRegs {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rsp: u64,
    pub rbp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rip: u64,
    pub rflags: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KvmSegment {
    pub base: u64,
    pub limit: u32,
    pub selector: u16,
    pub typ: u8,
    pub present: u8,
    pub dpl: u8,
    pub db: u8,
    pub s: u8,
    pub l: u8,
    pub g: u8,
    pub avl: u8,
    pub unusable: u8,
    pub padding: u8,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KvmDtable {
    pub base: u64,
    pub limit: u16,
    pub padding: [u16; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KvmSregs {
    pub cs: KvmSegment,
    pub ds: KvmSegment,
    pub es: KvmSegment,
    pub fs: KvmSegment,
    pub gs: KvmSegment,
    pub ss: KvmSegment,
    pub tr: KvmSegment,
    pub ldt: KvmSegment,
    pub gdt: KvmDtable,
    pub idt: KvmDtable,
    pub cr0: u64,
    pub cr2: u64,
    pub cr3: u64,
    pub cr4: u64,
    pub cr8: u64,
    pub efer: u64,
    pub apic_base: u64,
    pub interrupt_bitmap: [u64; 4],
}

/// Prefix of `struct kvm_run` (offset 0..32) + union payload at offset 32.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct KvmRunHeader {
    pub request_interrupt_window: u8,
    pub immediate_exit: u8,
    pub padding1: [u8; 6],
    pub exit_reason: u32,
    pub ready_for_interrupt_injection: u8,
    pub if_flag: u8,
    pub flags: u16,
    pub cr8: u64,
    pub apic_base: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct KvmExitIo {
    pub direction: u8,
    pub size: u8,
    pub port: u16,
    pub count: u32,
    pub data_offset: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct KvmExitMmio {
    pub phys_addr: u64,
    pub data: [u8; 8],
    pub len: u32,
    pub is_write: u8,
}

pub fn segment_to_kvm(seg: Segment) -> KvmSegment {
    let a = seg.attributes;
    let present = ((a >> 7) & 1) as u8;
    KvmSegment {
        base: seg.base,
        limit: seg.limit,
        selector: seg.selector,
        typ: (a & 0x0F) as u8,
        s: ((a >> 4) & 1) as u8,
        dpl: ((a >> 5) & 3) as u8,
        present,
        avl: ((a >> 12) & 1) as u8,
        l: ((a >> 13) & 1) as u8,
        db: ((a >> 14) & 1) as u8,
        g: ((a >> 15) & 1) as u8,
        unusable: u8::from(present == 0),
        padding: 0,
    }
}

pub fn segment_from_kvm(seg: KvmSegment) -> Segment {
    let attributes = u16::from(seg.typ & 0x0F)
        | (u16::from(seg.s & 1) << 4)
        | (u16::from(seg.dpl & 3) << 5)
        | (u16::from(seg.present & 1) << 7)
        | (u16::from(seg.avl & 1) << 12)
        | (u16::from(seg.l & 1) << 13)
        | (u16::from(seg.db & 1) << 14)
        | (u16::from(seg.g & 1) << 15);
    Segment {
        base: seg.base,
        limit: seg.limit,
        selector: seg.selector,
        attributes,
    }
}

pub fn regs_to_kvm(r: &StandardRegs) -> KvmRegs {
    KvmRegs {
        rax: r.rax,
        rbx: r.rbx,
        rcx: r.rcx,
        rdx: r.rdx,
        rsi: r.rsi,
        rdi: r.rdi,
        rsp: r.rsp,
        rbp: r.rbp,
        r8: r.r8,
        r9: r.r9,
        r10: r.r10,
        r11: r.r11,
        r12: r.r12,
        r13: r.r13,
        r14: r.r14,
        r15: r.r15,
        rip: r.rip,
        rflags: r.rflags,
    }
}

pub fn regs_from_kvm(r: &KvmRegs) -> StandardRegs {
    StandardRegs {
        rax: r.rax,
        rbx: r.rbx,
        rcx: r.rcx,
        rdx: r.rdx,
        rsi: r.rsi,
        rdi: r.rdi,
        rsp: r.rsp,
        rbp: r.rbp,
        r8: r.r8,
        r9: r.r9,
        r10: r.r10,
        r11: r.r11,
        r12: r.r12,
        r13: r.r13,
        r14: r.r14,
        r15: r.r15,
        rip: r.rip,
        rflags: r.rflags,
    }
}

pub fn sregs_to_kvm(s: &SpecialRegs, base: KvmSregs) -> KvmSregs {
    KvmSregs {
        cs: segment_to_kvm(s.cs),
        ds: segment_to_kvm(s.ds),
        es: segment_to_kvm(s.es),
        fs: segment_to_kvm(s.fs),
        gs: segment_to_kvm(s.gs),
        ss: segment_to_kvm(s.ss),
        tr: segment_to_kvm(s.tr),
        ldt: segment_to_kvm(s.ldt),
        gdt: KvmDtable { base: s.gdt.base, limit: s.gdt.limit, padding: [0; 3] },
        idt: KvmDtable { base: s.idt.base, limit: s.idt.limit, padding: [0; 3] },
        cr0: s.cr0,
        cr2: s.cr2,
        cr3: s.cr3,
        cr4: s.cr4,
        efer: s.efer,
        ..base
    }
}

pub fn sregs_from_kvm(s: &KvmSregs) -> SpecialRegs {
    SpecialRegs {
        cs: segment_from_kvm(s.cs),
        ds: segment_from_kvm(s.ds),
        es: segment_from_kvm(s.es),
        fs: segment_from_kvm(s.fs),
        gs: segment_from_kvm(s.gs),
        ss: segment_from_kvm(s.ss),
        tr: segment_from_kvm(s.tr),
        ldt: segment_from_kvm(s.ldt),
        gdt: DescriptorTable { base: s.gdt.base, limit: s.gdt.limit },
        idt: DescriptorTable { base: s.idt.base, limit: s.idt.limit },
        cr0: s.cr0,
        cr2: s.cr2,
        cr3: s.cr3,
        cr4: s.cr4,
        efer: s.efer,
    }
}

/// Encode an `InterruptRequest` into a KVM MSI message (`KVM_SIGNAL_MSI`).
pub fn interrupt_to_kvm_msi(req: &crate::InterruptRequest) -> KvmMsi {
    let dest_mode = u32::from(req.logical_destination) << 2;
    let address_lo = 0xFEE0_0000 | ((req.destination & 0xFF) << 12) | dest_mode;
    let delivery_bits: u32 = match req.delivery {
        crate::DeliveryMode::Fixed => 0,
        crate::DeliveryMode::LowestPriority => 1,
        crate::DeliveryMode::Smi => 2,
        crate::DeliveryMode::Nmi => 4,
        crate::DeliveryMode::Init => 5,
        crate::DeliveryMode::StartupIpi => 6,
        crate::DeliveryMode::ExtInt => 7,
    };
    let trigger = if req.level_triggered { (1 << 15) | (1 << 14) } else { 0 };
    let data = u32::from(req.vector) | (delivery_bits << 8) | trigger;
    KvmMsi { address_lo, address_hi: 0, data, flags: 0, devid: 0, pad: [0; 12] }
}

#[cfg(target_os = "linux")]
mod linux_impl {
    use std::collections::HashMap;
    use std::fs::{File, OpenOptions};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::{Error, Gpa, Hypervisor, InterruptRequest, IoHandler, MemFlags, Result, Vcpu, VcpuExit, Vm, VmConfig};

    unsafe extern "C" {
        fn ioctl(fd: i32, request: u64, ...) -> i32;
        fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, offset: i64) -> *mut u8;
        fn munmap(addr: *mut u8, len: usize) -> i32;
    }

    const PROT_READ: i32 = 1;
    const PROT_WRITE: i32 = 2;
    const MAP_SHARED: i32 = 1;
    const MAP_FAILED: *mut u8 = usize::MAX as *mut u8;
    const EINTR: i32 = 4;

    fn last_errno() -> i64 {
        std::io::Error::last_os_error().raw_os_error().unwrap_or(-1) as i64
    }

    fn ioctl_ret(fd: RawFd, req: u64, arg: u64, name: &'static str) -> Result<i32> {
        // SAFETY: caller ensures `arg` matches the KVM ioctl `req` contract.
        let r = unsafe { ioctl(fd, req, arg) };
        if r < 0 {
            Err(Error::Api { call: name, code: last_errno() })
        } else {
            Ok(r)
        }
    }

    /// Linux `/dev/kvm` hypervisor handle.
    pub struct Kvm {
        _dev: File,
        fd: RawFd,
        vcpu_mmap_size: usize,
    }

    impl Kvm {
        pub fn new() -> Result<Self> {
            let dev = OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/kvm")
                .map_err(|e| Error::Unavailable(format!("open /dev/kvm: {e}")))?;
            let fd = dev.as_raw_fd();
            let ver = ioctl_ret(fd, KVM_GET_API_VERSION, 0, "KVM_GET_API_VERSION")?;
            if ver != KVM_API_VERSION {
                return Err(Error::Unavailable(format!("unsupported KVM API version {ver}")));
            }
            let mmap_size = ioctl_ret(fd, KVM_GET_VCPU_MMAP_SIZE, 0, "KVM_GET_VCPU_MMAP_SIZE")? as usize;
            Ok(Self { _dev: dev, fd, vcpu_mmap_size: mmap_size })
        }
    }

    impl Hypervisor for Kvm {
        type Vm = KvmVm;

        fn is_available() -> bool {
            Self::new().is_ok()
        }

        fn create_vm(&self, config: &VmConfig) -> Result<Self::Vm> {
            let raw = ioctl_ret(self.fd, KVM_CREATE_VM, 0, "KVM_CREATE_VM")?;
            // SAFETY: `KVM_CREATE_VM` returns a fresh owned file descriptor.
            let vm_fd = unsafe { OwnedFd::from_raw_fd(raw) };
            let fd = vm_fd.as_raw_fd();

            // Standard x86_64 TSS and EPT identity-map addresses just below 4 GiB.
            let _ = ioctl_ret(fd, KVM_SET_TSS_ADDR, 0xFFFB_D000, "KVM_SET_TSS_ADDR");
            let id_map: u64 = 0xFFFB_C000;
            let _ = ioctl_ret(fd, KVM_SET_IDENTITY_MAP_ADDR, (&raw const id_map) as u64, "KVM_SET_IDENTITY_MAP_ADDR");
            if config.local_apic {
                ioctl_ret(fd, KVM_CREATE_IRQCHIP, 0, "KVM_CREATE_IRQCHIP")?;
            }

            Ok(KvmVm {
                vm_fd,
                vcpu_mmap_size: self.vcpu_mmap_size,
                slots: Mutex::new(SlotTable { next_slot: 0, by_gpa: HashMap::new() }),
                vcpu_run_ptrs: Mutex::new(HashMap::new()),
            })
        }
    }

    struct SlotEntry {
        slot: u32,
        size: u64,
        flags: u32,
    }

    struct SlotTable {
        next_slot: u32,
        by_gpa: HashMap<Gpa, SlotEntry>,
    }

    pub struct KvmVm {
        vm_fd: OwnedFd,
        vcpu_mmap_size: usize,
        slots: Mutex<SlotTable>,
        vcpu_run_ptrs: Mutex<HashMap<u32, usize>>,
    }

    // SAFETY: `KvmVm` coordinates mutable slot/vCPU tables with `Mutex` and all
    // KVM VM ioctls are thread-safe.
    unsafe impl Send for KvmVm {}
    unsafe impl Sync for KvmVm {}

    impl Vm for KvmVm {
        type Vcpu = KvmVcpu;

        unsafe fn map_memory(&self, gpa: Gpa, host: *mut u8, size: u64, flags: MemFlags) -> Result<()> {
            let mut tbl = self.slots.lock().unwrap();
            let slot = tbl.next_slot;
            tbl.next_slot += 1;
            let mut kvm_flags = 0u32;
            if !flags.write {
                kvm_flags |= KVM_MEM_READONLY;
            }
            if flags.track_dirty {
                kvm_flags |= KVM_MEM_LOG_DIRTY_PAGES;
            }
            let region = KvmUserspaceMemoryRegion {
                slot,
                flags: kvm_flags,
                guest_phys_addr: gpa,
                memory_size: size,
                userspace_addr: host as u64,
            };
            ioctl_ret(
                self.vm_fd.as_raw_fd(),
                KVM_SET_USER_MEMORY_REGION,
                (&raw const region) as u64,
                "KVM_SET_USER_MEMORY_REGION",
            )?;
            tbl.by_gpa.insert(gpa, SlotEntry { slot, size, flags: kvm_flags });
            Ok(())
        }

        fn unmap_memory(&self, gpa: Gpa, _size: u64) -> Result<()> {
            let mut tbl = self.slots.lock().unwrap();
            if let Some(entry) = tbl.by_gpa.remove(&gpa) {
                let region = KvmUserspaceMemoryRegion {
                    slot: entry.slot,
                    flags: entry.flags,
                    guest_phys_addr: gpa,
                    memory_size: 0,
                    userspace_addr: 0,
                };
                ioctl_ret(
                    self.vm_fd.as_raw_fd(),
                    KVM_SET_USER_MEMORY_REGION,
                    (&raw const region) as u64,
                    "KVM_SET_USER_MEMORY_REGION",
                )?;
            }
            Ok(())
        }

        fn create_vcpu(&self, index: u32) -> Result<Self::Vcpu> {
            let raw = ioctl_ret(self.vm_fd.as_raw_fd(), KVM_CREATE_VCPU, u64::from(index), "KVM_CREATE_VCPU")?;
            // SAFETY: `KVM_CREATE_VCPU` returns a fresh owned vCPU fd.
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            // SAFETY: mapping the kernel-provided `kvm_run` region of `vcpu_mmap_size`.
            let run_ptr = unsafe {
                mmap(std::ptr::null_mut(), self.vcpu_mmap_size, PROT_READ | PROT_WRITE, MAP_SHARED, fd.as_raw_fd(), 0)
            };
            if run_ptr == MAP_FAILED {
                return Err(Error::Api { call: "mmap(kvm_run)", code: last_errno() });
            }
            self.vcpu_run_ptrs.lock().unwrap().insert(index, run_ptr as usize);
            Ok(KvmVcpu { index, fd, run_ptr, mmap_size: self.vcpu_mmap_size })
        }

        fn cancel_vcpu(&self, index: u32) -> Result<()> {
            if let Some(&ptr) = self.vcpu_run_ptrs.lock().unwrap().get(&index) {
                // SAFETY: `ptr` is the live `kvm_run` page; setting `immediate_exit = 1`
                // requests an immediate return from `KVM_RUN`.
                unsafe {
                    (*(ptr as *mut KvmRunHeader)).immediate_exit = 1;
                }
            }
            Ok(())
        }

        fn query_dirty(&self, gpa: Gpa, _size: u64, bitmap: &mut [u64]) -> Result<()> {
            let tbl = self.slots.lock().unwrap();
            let Some(entry) = tbl.by_gpa.get(&gpa) else {
                bitmap.fill(0);
                return Ok(());
            };
            let _ = entry.size;
            let mut log = KvmDirtyLog {
                slot: entry.slot,
                padding1: 0,
                dirty_bitmap: bitmap.as_mut_ptr(),
            };
            ioctl_ret(
                self.vm_fd.as_raw_fd(),
                KVM_GET_DIRTY_LOG,
                (&raw mut log) as u64,
                "KVM_GET_DIRTY_LOG",
            )?;
            Ok(())
        }

        fn request_interrupt(&self, req: &InterruptRequest) -> Result<()> {
            let msi = interrupt_to_kvm_msi(req);
            ioctl_ret(
                self.vm_fd.as_raw_fd(),
                KVM_SIGNAL_MSI,
                (&raw const msi) as u64,
                "KVM_SIGNAL_MSI",
            )?;
            Ok(())
        }
    }

    pub struct KvmVcpu {
        index: u32,
        fd: OwnedFd,
        run_ptr: *mut u8,
        mmap_size: usize,
    }

    // SAFETY: `KvmVcpu` owns its fd and mmap exclusively and is used by one thread at a time.
    unsafe impl Send for KvmVcpu {}

    impl Drop for KvmVcpu {
        fn drop(&mut self) {
            // SAFETY: unmapping the `kvm_run` region mapped in `create_vcpu`.
            unsafe {
                munmap(self.run_ptr, self.mmap_size);
            }
        }
    }

    impl Vcpu for KvmVcpu {
        fn index(&self) -> u32 {
            self.index
        }

        fn run(&mut self, io: &dyn IoHandler) -> Result<VcpuExit> {
            // SAFETY: `run_ptr` points to our mapped `kvm_run` page.
            let hdr = unsafe { &mut *(self.run_ptr as *mut KvmRunHeader) };
            let r = unsafe { ioctl(self.fd.as_raw_fd(), KVM_RUN, 0u64) };
            hdr.immediate_exit = 0;
            if r < 0 {
                let err = last_errno();
                if err == i64::from(EINTR) {
                    return Ok(VcpuExit::Canceled);
                }
                return Err(Error::Api { call: "KVM_RUN", code: err });
            }
            match hdr.exit_reason {
                KVM_EXIT_IO => {
                    let exit_io = unsafe { &*(self.run_ptr.add(32) as *const KvmExitIo) };
                    let data_ptr = unsafe { self.run_ptr.add(exit_io.data_offset as usize) };
                    let size = usize::from(exit_io.size);
                    for i in 0..(exit_io.count as usize) {
                        let slice = unsafe { std::slice::from_raw_parts_mut(data_ptr.add(i * size), size) };
                        if exit_io.direction == KVM_EXIT_IO_IN {
                            io.pio_read(exit_io.port, slice);
                        } else {
                            io.pio_write(exit_io.port, slice);
                        }
                    }
                    Ok(VcpuExit::PortIo)
                }
                KVM_EXIT_MMIO => {
                    let mmio = unsafe { &mut *(self.run_ptr.add(32) as *mut KvmExitMmio) };
                    let len = (mmio.len as usize).min(8);
                    if mmio.is_write != 0 {
                        io.mmio_write(mmio.phys_addr, &mmio.data[..len]);
                    } else {
                        io.mmio_read(mmio.phys_addr, &mut mmio.data[..len]);
                    }
                    Ok(VcpuExit::Mmio)
                }
                KVM_EXIT_HLT => Ok(VcpuExit::Halt),
                KVM_EXIT_SHUTDOWN => Ok(VcpuExit::Shutdown),
                KVM_EXIT_INTR => Ok(VcpuExit::Canceled),
                KVM_EXIT_IRQ_WINDOW_OPEN => {
                    hdr.request_interrupt_window = 0;
                    Ok(VcpuExit::InterruptWindow)
                }
                other => Ok(VcpuExit::Other(other)),
            }
        }

        fn get_regs(&self) -> Result<StandardRegs> {
            let mut raw = KvmRegs::default();
            ioctl_ret(self.fd.as_raw_fd(), KVM_GET_REGS, (&raw mut raw) as u64, "KVM_GET_REGS")?;
            Ok(regs_from_kvm(&raw))
        }

        fn set_regs(&mut self, regs: &StandardRegs) -> Result<()> {
            let raw = regs_to_kvm(regs);
            ioctl_ret(self.fd.as_raw_fd(), KVM_SET_REGS, (&raw const raw) as u64, "KVM_SET_REGS")?;
            Ok(())
        }

        fn get_sregs(&self) -> Result<SpecialRegs> {
            let mut raw = KvmSregs::default();
            ioctl_ret(self.fd.as_raw_fd(), KVM_GET_SREGS, (&raw mut raw) as u64, "KVM_GET_SREGS")?;
            Ok(sregs_from_kvm(&raw))
        }

        fn set_sregs(&mut self, sregs: &SpecialRegs) -> Result<()> {
            let mut cur = KvmSregs::default();
            ioctl_ret(self.fd.as_raw_fd(), KVM_GET_SREGS, (&raw mut cur) as u64, "KVM_GET_SREGS")?;
            let next = sregs_to_kvm(sregs, cur);
            ioctl_ret(self.fd.as_raw_fd(), KVM_SET_SREGS, (&raw const next) as u64, "KVM_SET_SREGS")?;
            Ok(())
        }

        fn ready_for_extint(&mut self) -> Result<bool> {
            let hdr = unsafe { &mut *(self.run_ptr as *mut KvmRunHeader) };
            if hdr.ready_for_interrupt_injection != 0 {
                Ok(true)
            } else {
                hdr.request_interrupt_window = 1;
                Ok(false)
            }
        }

        fn inject_extint(&mut self, vector: u8) -> Result<()> {
            let irq = KvmInterrupt { irq: u32::from(vector) };
            ioctl_ret(self.fd.as_raw_fd(), KVM_INTERRUPT, (&raw const irq) as u64, "KVM_INTERRUPT")?;
            Ok(())
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux_impl::{Kvm, KvmVcpu, KvmVm};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DeliveryMode, InterruptRequest, x86_reset_state};

    #[test]
    fn kvm_abi_sizes_and_ioctl_numbers_match_linux_x86_64() {
        assert_eq!(std::mem::size_of::<KvmUserspaceMemoryRegion>(), 32);
        assert_eq!(std::mem::size_of::<KvmRegs>(), 144);
        assert_eq!(std::mem::size_of::<KvmSegment>(), 24);
        assert_eq!(std::mem::size_of::<KvmDtable>(), 16);
        assert_eq!(std::mem::size_of::<KvmSregs>(), 312);
        assert_eq!(std::mem::size_of::<KvmMsi>(), 32);
        assert_eq!(std::mem::size_of::<KvmRunHeader>(), 32);

        // Exact Linux x86_64 uapi/linux/kvm.h ioctl constants:
        assert_eq!(KVM_GET_API_VERSION, 0xAE00);
        assert_eq!(KVM_CREATE_VM, 0xAE01);
        assert_eq!(KVM_GET_VCPU_MMAP_SIZE, 0xAE04);
        assert_eq!(KVM_CREATE_VCPU, 0xAE41);
        assert_eq!(KVM_SET_USER_MEMORY_REGION, 0x4020_AE46);
        assert_eq!(KVM_CREATE_IRQCHIP, 0xAE60);
        assert_eq!(KVM_RUN, 0xAE80);
        assert_eq!(KVM_GET_REGS, 0x8090_AE81);
        assert_eq!(KVM_SET_REGS, 0x4090_AE82);
        assert_eq!(KVM_GET_SREGS, 0x8138_AE83);
        assert_eq!(KVM_SET_SREGS, 0x4138_AE84);
        assert_eq!(KVM_SIGNAL_MSI, 0x4020_AEA5);
    }

    #[test]
    fn kvm_segment_and_regs_round_trip_x86_reset_state() {
        let (regs, sregs) = x86_reset_state(0x0003_06A9);
        assert_eq!(regs_from_kvm(&regs_to_kvm(&regs)), regs);
        let kvm_sregs = sregs_to_kvm(&sregs, KvmSregs::default());
        assert_eq!(kvm_sregs.cs.selector, 0xF000);
        assert_eq!(kvm_sregs.cs.base, 0xFFFF_0000);
        assert_eq!(kvm_sregs.cs.present, 1);
        assert_eq!(kvm_sregs.cs.unusable, 0);
        assert_eq!(sregs_from_kvm(&kvm_sregs), sregs);

        let msi = interrupt_to_kvm_msi(&InterruptRequest {
            vector: 0x42,
            delivery: DeliveryMode::Fixed,
            destination: 1,
            logical_destination: false,
            level_triggered: false,
        });
        assert_eq!(msi.address_lo, 0xFEE0_1000);
        assert_eq!(msi.data, 0x42);
    }
}
