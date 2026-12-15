//! Pure helpers: argument checks and conversions between `hv` register types and
//! WHPX structures. Nothing here calls into WHPX, so these are unit-tested directly.

use windows::Win32::System::Hypervisor::{
    WHV_REGISTER_NAME, WHV_REGISTER_VALUE, WHV_X64_SEGMENT_REGISTER, WHV_X64_SEGMENT_REGISTER_0,
    WHV_X64_TABLE_REGISTER, WHvX64RegisterCr0, WHvX64RegisterCr2, WHvX64RegisterCr3,
    WHvX64RegisterCr4, WHvX64RegisterCs, WHvX64RegisterDs, WHvX64RegisterEfer, WHvX64RegisterEs,
    WHvX64RegisterFs, WHvX64RegisterGdtr, WHvX64RegisterGs, WHvX64RegisterIdtr,
    WHvX64RegisterLdtr, WHvX64RegisterR8, WHvX64RegisterR9, WHvX64RegisterR10,
    WHvX64RegisterR11, WHvX64RegisterR12, WHvX64RegisterR13, WHvX64RegisterR14,
    WHvX64RegisterR15, WHvX64RegisterRax, WHvX64RegisterRbp, WHvX64RegisterRbx,
    WHvX64RegisterRcx, WHvX64RegisterRdi, WHvX64RegisterRdx, WHvX64RegisterRflags,
    WHvX64RegisterRip, WHvX64RegisterRsi, WHvX64RegisterRsp, WHvX64RegisterSs, WHvX64RegisterTr,
};

use crate::{DescriptorTable, Error, Gpa, Result, Segment, SpecialRegs, StandardRegs};

pub(super) const PAGE_SIZE: u64 = 4096;

/// Checks a guest range: non-empty, 4 KiB aligned in both start and length, and not
/// wrapping the 64-bit address space.
pub(super) fn check_page_range(gpa: Gpa, size: u64) -> Result<()> {
    if size == 0 || !gpa.is_multiple_of(PAGE_SIZE) || !size.is_multiple_of(PAGE_SIZE) {
        return Err(Error::InvalidArgument(format!(
            "guest range {gpa:#x}+{size:#x} must be non-empty and 4 KiB aligned"
        )));
    }
    if gpa.checked_add(size).is_none() {
        return Err(Error::InvalidArgument(format!(
            "guest range {gpa:#x}+{size:#x} wraps the address space"
        )));
    }
    Ok(())
}

/// Checks that a host address is 4 KiB aligned.
pub(super) fn check_host_address(host: u64) -> Result<()> {
    if host.is_multiple_of(PAGE_SIZE) {
        Ok(())
    } else {
        Err(Error::InvalidArgument(format!("host address {host:#x} is not 4 KiB aligned")))
    }
}

/// Size in bytes of the dirty bitmap for a `size`-byte guest range: one bit per page,
/// rounded up to whole `u64` words. `words` is the caller's buffer length in `u64`s.
pub(super) fn dirty_bitmap_bytes(size: u64, words: usize) -> Result<u32> {
    let needed_words = (size / PAGE_SIZE).div_ceil(64);
    if u64::try_from(words).is_ok_and(|w| w >= needed_words) {
        let bytes = needed_words.checked_mul(8).and_then(|b| u32::try_from(b).ok());
        bytes.ok_or_else(|| Error::InvalidArgument(format!("dirty range {size:#x} is too large")))
    } else {
        Err(Error::InvalidArgument(format!(
            "dirty bitmap holds {words} words, need {needed_words} for {size:#x} bytes"
        )))
    }
}

/// Register names of [`StandardRegs`], in the order [`standard_to_values`] uses.
pub(super) const STANDARD_REG_NAMES: [WHV_REGISTER_NAME; 18] = [
    WHvX64RegisterRax,
    WHvX64RegisterRbx,
    WHvX64RegisterRcx,
    WHvX64RegisterRdx,
    WHvX64RegisterRsi,
    WHvX64RegisterRdi,
    WHvX64RegisterRsp,
    WHvX64RegisterRbp,
    WHvX64RegisterR8,
    WHvX64RegisterR9,
    WHvX64RegisterR10,
    WHvX64RegisterR11,
    WHvX64RegisterR12,
    WHvX64RegisterR13,
    WHvX64RegisterR14,
    WHvX64RegisterR15,
    WHvX64RegisterRip,
    WHvX64RegisterRflags,
];

/// Register names of [`SpecialRegs`], in the order [`special_to_values`] uses.
pub(super) const SPECIAL_REG_NAMES: [WHV_REGISTER_NAME; 15] = [
    WHvX64RegisterCs,
    WHvX64RegisterDs,
    WHvX64RegisterEs,
    WHvX64RegisterFs,
    WHvX64RegisterGs,
    WHvX64RegisterSs,
    WHvX64RegisterTr,
    WHvX64RegisterLdtr,
    WHvX64RegisterGdtr,
    WHvX64RegisterIdtr,
    WHvX64RegisterCr0,
    WHvX64RegisterCr2,
    WHvX64RegisterCr3,
    WHvX64RegisterCr4,
    WHvX64RegisterEfer,
];

/// A buffer of register values for `WHvGet/SetVirtualProcessorRegisters`.
///
/// WHPX expects 16-byte-aligned register values (`WHV_REGISTER_VALUE` is a 16-byte
/// union). A plain array of them is only 8-byte aligned, and passing one to WHPX
/// faults, so every value buffer goes through this type.
#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub(super) struct RegValues<const N: usize>(pub(super) [WHV_REGISTER_VALUE; N]);

impl<const N: usize> RegValues<N> {
    pub(super) fn zeroed() -> Self {
        RegValues(std::array::from_fn(|_| reg64(0)))
    }
}

/// A 64-bit register value.
pub(super) fn reg64(value: u64) -> WHV_REGISTER_VALUE {
    WHV_REGISTER_VALUE { Reg64: value }
}

/// Reads a register value as 64 bits.
pub(super) fn value_u64(value: &WHV_REGISTER_VALUE) -> u64 {
    // SAFETY: every member of WHV_REGISTER_VALUE is plain integer or integer-only data,
    // so reading `Reg64` is defined for any bit pattern.
    unsafe { value.Reg64 }
}

/// Reads a segment register value.
fn value_segment(value: &WHV_REGISTER_VALUE) -> WHV_X64_SEGMENT_REGISTER {
    // SAFETY: plain integer data, so any bit pattern is valid. The value came from a
    // segment-register name in the same call, so WHPX filled this member.
    unsafe { value.Segment }
}

/// Reads a descriptor-table register value.
fn value_table(value: &WHV_REGISTER_VALUE) -> WHV_X64_TABLE_REGISTER {
    // SAFETY: plain integer data, so any bit pattern is valid. The value came from a
    // table-register name in the same call, so WHPX filled this member.
    unsafe { value.Table }
}

pub(super) fn standard_to_values(r: &StandardRegs) -> RegValues<18> {
    RegValues(
        [
            r.rax, r.rbx, r.rcx, r.rdx, r.rsi, r.rdi, r.rsp, r.rbp, r.r8, r.r9, r.r10, r.r11,
            r.r12, r.r13, r.r14, r.r15, r.rip, r.rflags,
        ]
        .map(reg64),
    )
}

pub(super) fn standard_from_values(v: &RegValues<18>) -> StandardRegs {
    let [
        rax,
        rbx,
        rcx,
        rdx,
        rsi,
        rdi,
        rsp,
        rbp,
        r8,
        r9,
        r10,
        r11,
        r12,
        r13,
        r14,
        r15,
        rip,
        rflags,
    ] = v.0.map(|x| value_u64(&x));
    StandardRegs {
        rax,
        rbx,
        rcx,
        rdx,
        rsi,
        rdi,
        rsp,
        rbp,
        r8,
        r9,
        r10,
        r11,
        r12,
        r13,
        r14,
        r15,
        rip,
        rflags,
    }
}

pub(super) fn special_to_values(s: &SpecialRegs) -> RegValues<15> {
    RegValues([
        WHV_REGISTER_VALUE { Segment: segment_to_whpx(&s.cs) },
        WHV_REGISTER_VALUE { Segment: segment_to_whpx(&s.ds) },
        WHV_REGISTER_VALUE { Segment: segment_to_whpx(&s.es) },
        WHV_REGISTER_VALUE { Segment: segment_to_whpx(&s.fs) },
        WHV_REGISTER_VALUE { Segment: segment_to_whpx(&s.gs) },
        WHV_REGISTER_VALUE { Segment: segment_to_whpx(&s.ss) },
        WHV_REGISTER_VALUE { Segment: segment_to_whpx(&s.tr) },
        WHV_REGISTER_VALUE { Segment: segment_to_whpx(&s.ldt) },
        WHV_REGISTER_VALUE { Table: table_to_whpx(&s.gdt) },
        WHV_REGISTER_VALUE { Table: table_to_whpx(&s.idt) },
        reg64(s.cr0),
        reg64(s.cr2),
        reg64(s.cr3),
        reg64(s.cr4),
        reg64(s.efer),
    ])
}

pub(super) fn special_from_values(v: &RegValues<15>) -> SpecialRegs {
    let [cs, ds, es, fs, gs, ss, tr, ldt, gdt, idt, cr0, cr2, cr3, cr4, efer] = &v.0;
    SpecialRegs {
        cs: segment_from_whpx(&value_segment(cs)),
        ds: segment_from_whpx(&value_segment(ds)),
        es: segment_from_whpx(&value_segment(es)),
        fs: segment_from_whpx(&value_segment(fs)),
        gs: segment_from_whpx(&value_segment(gs)),
        ss: segment_from_whpx(&value_segment(ss)),
        tr: segment_from_whpx(&value_segment(tr)),
        ldt: segment_from_whpx(&value_segment(ldt)),
        gdt: table_from_whpx(&value_table(gdt)),
        idt: table_from_whpx(&value_table(idt)),
        cr0: value_u64(cr0),
        cr2: value_u64(cr2),
        cr3: value_u64(cr3),
        cr4: value_u64(cr4),
        efer: value_u64(efer),
    }
}

/// `Segment` to WHPX. The `attributes` layout is the WHPX one (see [`Segment`]), so
/// it is copied as is.
pub(super) fn segment_to_whpx(s: &Segment) -> WHV_X64_SEGMENT_REGISTER {
    WHV_X64_SEGMENT_REGISTER {
        Base: s.base,
        Limit: s.limit,
        Selector: s.selector,
        Anonymous: WHV_X64_SEGMENT_REGISTER_0 { Attributes: s.attributes },
    }
}

pub(super) fn segment_from_whpx(s: &WHV_X64_SEGMENT_REGISTER) -> Segment {
    // SAFETY: `Attributes` is the plain 16-bit view of the attribute bitfield, so any
    // bit pattern is valid.
    let attributes = unsafe { s.Anonymous.Attributes };
    Segment { base: s.Base, limit: s.Limit, selector: s.Selector, attributes }
}

pub(super) fn table_to_whpx(t: &DescriptorTable) -> WHV_X64_TABLE_REGISTER {
    WHV_X64_TABLE_REGISTER { Pad: [0; 3], Limit: t.limit, Base: t.base }
}

pub(super) fn table_from_whpx(t: &WHV_X64_TABLE_REGISTER) -> DescriptorTable {
    DescriptorTable { base: t.Base, limit: t.Limit }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::real_mode_segment;

    #[test]
    fn page_range_accepts_aligned_ranges() {
        assert!(check_page_range(0, 0x1000).is_ok());
        assert!(check_page_range(0x20_0000, 0x20_0000).is_ok());
    }

    #[test]
    fn page_range_rejects_bad_ranges() {
        assert!(matches!(check_page_range(0x1001, 0x1000), Err(Error::InvalidArgument(_))));
        assert!(matches!(check_page_range(0x1000, 0x1001), Err(Error::InvalidArgument(_))));
        assert!(matches!(check_page_range(0x1000, 0), Err(Error::InvalidArgument(_))));
        assert!(matches!(
            check_page_range(u64::MAX - 0xfff, 0x2000),
            Err(Error::InvalidArgument(_))
        ));
    }

    #[test]
    fn host_address_must_be_page_aligned() {
        assert!(check_host_address(0x7fff_0000).is_ok());
        assert!(matches!(check_host_address(0x7fff_0010), Err(Error::InvalidArgument(_))));
    }

    #[test]
    fn dirty_bitmap_sizing() {
        // 16 pages (64 KiB) fit in one word.
        assert_eq!(dirty_bitmap_bytes(0x1_0000, 1).unwrap(), 8);
        // 65 pages need two words.
        assert!(dirty_bitmap_bytes(65 * PAGE_SIZE, 1).is_err());
        assert_eq!(dirty_bitmap_bytes(65 * PAGE_SIZE, 2).unwrap(), 16);
    }

    #[test]
    fn segment_round_trip_keeps_attributes() {
        let seg = real_mode_segment(0xF000, true);
        let w = segment_to_whpx(&seg);
        assert_eq!(w.Base, 0xF_0000);
        assert_eq!(w.Limit, 0xffff);
        assert_eq!(w.Selector, 0xF000);
        // SAFETY: plain data, written by segment_to_whpx above.
        assert_eq!(unsafe { w.Anonymous.Attributes }, 0x9b);
        assert_eq!(segment_from_whpx(&w), seg);
    }

    #[test]
    fn table_round_trip() {
        let t = DescriptorTable { base: 0xdead_0000, limit: 0x37 };
        assert_eq!(table_from_whpx(&table_to_whpx(&t)), t);
    }

    #[test]
    fn standard_regs_round_trip() {
        let r = StandardRegs {
            rax: 1,
            rbx: 2,
            rcx: 3,
            rdx: 4,
            rsi: 5,
            rdi: 6,
            rsp: 7,
            rbp: 8,
            r8: 9,
            r9: 10,
            r10: 11,
            r11: 12,
            r12: 13,
            r13: 14,
            r14: 15,
            r15: 16,
            rip: 0x1000,
            rflags: 0x2,
        };
        assert_eq!(standard_from_values(&standard_to_values(&r)), r);
    }

    #[test]
    fn special_regs_round_trip() {
        let s = SpecialRegs {
            cs: real_mode_segment(0, true),
            ds: real_mode_segment(0x10, false),
            es: real_mode_segment(0x20, false),
            fs: Segment::default(),
            gs: Segment::default(),
            ss: real_mode_segment(0x30, false),
            tr: Segment { base: 0x1000, limit: 0x67, selector: 0x28, attributes: 0x8b },
            ldt: Segment::default(),
            gdt: DescriptorTable { base: 0x500, limit: 0x17 },
            idt: DescriptorTable { base: 0, limit: 0x3ff },
            cr0: 0x10,
            cr2: 0,
            cr3: 0x2000,
            cr4: 0x20,
            efer: 0x500,
        };
        assert_eq!(special_from_values(&special_to_values(&s)), s);
    }

    #[test]
    fn name_tables_have_expected_lengths() {
        assert_eq!(STANDARD_REG_NAMES.len(), 18);
        assert_eq!(SPECIAL_REG_NAMES.len(), 15);
    }
}
