//! Encodings for interrupt delivery: the `WHvRequestInterrupt` control structure, the
//! pending-interruption and pending-ExtINT registers, the interrupt-window notification,
//! and the bits read back to decide whether an ExtINT can be injected. Nothing here calls
//! WHPX, so these are unit-tested directly.
//!
//! Bit layouts follow `WinHvPlatformDefs.h` (Windows SDK 10.0.26100, AMD64 section).

use windows::Win32::System::Hypervisor::{
    WHV_INTERRUPT_CONTROL, WHV_REGISTER_VALUE, WHV_X64_PENDING_EXT_INT_EVENT,
    WHV_X64_PENDING_EXT_INT_EVENT_0, WHvX64InterruptDestinationModeLogical,
    WHvX64InterruptDestinationModePhysical, WHvX64InterruptTriggerModeEdge,
    WHvX64InterruptTriggerModeLevel, WHvX64InterruptTypeFixed, WHvX64InterruptTypeInit,
    WHvX64InterruptTypeLowestPriority, WHvX64InterruptTypeNmi, WHvX64InterruptTypeSipi,
    WHvX64PendingEventExtInt, WHvX64PendingInterrupt,
};

use crate::{DeliveryMode, Error, InterruptRequest, Result};

/// `WHV_X64_INTERRUPT_STATE_REGISTER.InterruptShadow`: the instruction after STI or
/// MOV SS may not take an interrupt.
pub(super) const INTERRUPT_SHADOW: u64 = 1 << 0;
/// RFLAGS.IF.
pub(super) const RFLAGS_IF: u64 = 1 << 9;
/// `InterruptionPending` (pending-interruption register) and `EventPending` (pending-event
/// register) are both bit 0.
pub(super) const PENDING_VALID: u64 = 1 << 0;
/// `WHV_INTERNAL_ACTIVITY_REGISTER.HaltSuspend`: a vCPU that executed HLT with the emulated
/// local APIC waits inside the hypervisor until this is cleared. A pending event alone does
/// not wake it.
pub(super) const HALT_SUSPEND: u64 = 1 << 1;
/// `WHV_DELIVERABILITY_NOTIFICATIONS_REGISTER.InterruptNotification`: exit with
/// `WHvRunVpExitReasonX64InterruptWindow` when the guest can take an interrupt.
pub(super) const NOTIFY_INTERRUPT_WINDOW: u64 = 1 << 1;
/// Spurious-interrupt vector register bit 8: the local APIC is software-enabled.
const SVR_APIC_ENABLE: u64 = 1 << 8;
/// LVT entry delivery mode, bits 8-10, and mask bit 16.
const LVT_DELIVERY_MASK: u64 = 0b111 << 8;
const LVT_DELIVERY_EXTINT: u64 = 0b111 << 8;
const LVT_MASKED: u64 = 1 << 16;

/// The `WHvRequestInterrupt` control structure for an interrupt message.
///
/// `ExtInt` is not an APIC message (it comes from the 8259 through LINT0), and SMI has no
/// WHPX interrupt type, so both are refused. Vectors below 0x10 are reserved for
/// exceptions and are refused for fixed and lowest-priority delivery.
pub(super) fn request_control(req: &InterruptRequest) -> Result<WHV_INTERRUPT_CONTROL> {
    let kind = match req.delivery {
        DeliveryMode::Fixed => WHvX64InterruptTypeFixed,
        DeliveryMode::LowestPriority => WHvX64InterruptTypeLowestPriority,
        DeliveryMode::Nmi => WHvX64InterruptTypeNmi,
        DeliveryMode::Init => WHvX64InterruptTypeInit,
        DeliveryMode::StartupIpi => WHvX64InterruptTypeSipi,
        DeliveryMode::ExtInt => {
            return Err(Error::InvalidArgument(
                "ExtINT is not an APIC message: use Vcpu::inject_extint".to_owned(),
            ));
        }
        DeliveryMode::Smi => {
            return Err(Error::Other("SMI delivery is not supported by WHPX".to_owned()));
        }
    };
    if matches!(req.delivery, DeliveryMode::Fixed | DeliveryMode::LowestPriority) && req.vector < 0x10 {
        return Err(Error::InvalidArgument(format!(
            "vector {:#x} is reserved for exceptions (below 0x10)",
            req.vector
        )));
    }
    let destination_mode = if req.logical_destination {
        WHvX64InterruptDestinationModeLogical
    } else {
        WHvX64InterruptDestinationModePhysical
    };
    let trigger_mode = if req.level_triggered {
        WHvX64InterruptTriggerModeLevel
    } else {
        WHvX64InterruptTriggerModeEdge
    };
    Ok(WHV_INTERRUPT_CONTROL {
        _bitfield: control_bits(kind.0, destination_mode.0, trigger_mode.0),
        Destination: req.destination,
        Vector: u32::from(req.vector),
    })
}

/// `WHV_INTERRUPT_CONTROL` bitfield: Type in bits 0-7, DestinationMode in 8-11,
/// TriggerMode in 12-15. TargetVtl (16-23) stays zero.
fn control_bits(kind: i32, destination_mode: i32, trigger_mode: i32) -> u64 {
    (u64::from(kind as u32) & 0xff)
        | ((u64::from(destination_mode as u32) & 0xf) << 8)
        | ((u64::from(trigger_mode as u32) & 0xf) << 12)
}

/// Value of `WHvRegisterPendingInterruption` that injects an external interrupt: pending,
/// type external interrupt (bits 1-3), vector in bits 16-31, no error code.
pub(super) fn pending_interruption_bits(vector: u8) -> u64 {
    let interrupt_type = u64::from(WHvX64PendingInterrupt.0 as u32);
    PENDING_VALID | ((interrupt_type & 0x7) << 1) | (u64::from(vector) << 16)
}

/// Value of `WHvRegisterPendingEvent` that injects an ExtINT through the emulated local
/// APIC: pending, type ExtInt (bits 1-3), vector in bits 8-15. The second quadword is
/// reserved and zero.
pub(super) fn pending_extint_event(vector: u8) -> WHV_REGISTER_VALUE {
    let event_type = u64::from(WHvX64PendingEventExtInt.0 as u32);
    WHV_REGISTER_VALUE {
        ExtIntEvent: WHV_X64_PENDING_EXT_INT_EVENT {
            Anonymous: WHV_X64_PENDING_EXT_INT_EVENT_0 {
                _bitfield: PENDING_VALID | ((event_type & 0x7) << 1) | (u64::from(vector) << 8),
                Reserved2: 0,
            },
        },
    }
}

/// Whether the guest state lets an external interrupt be taken now: RFLAGS.IF set, no
/// interrupt shadow, and no interruption or event already pending.
pub(super) fn guest_can_take_interrupt(
    rflags: u64,
    interrupt_state: u64,
    pending_interruption: u64,
    pending_event: u64,
) -> bool {
    rflags & RFLAGS_IF != 0
        && interrupt_state & INTERRUPT_SHADOW == 0
        && pending_interruption & PENDING_VALID == 0
        && pending_event & PENDING_VALID == 0
}

/// Whether the emulated local APIC accepts ExtINT on LINT0: software-enabled (SVR bit 8),
/// and LINT0 unmasked with delivery mode ExtINT.
pub(super) fn lint0_accepts_extint(svr: u64, lint0: u64) -> bool {
    svr & SVR_APIC_ENABLE != 0
        && lint0 & LVT_MASKED == 0
        && lint0 & LVT_DELIVERY_MASK == LVT_DELIVERY_EXTINT
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DeliveryMode, InterruptRequest};

    fn req(delivery: DeliveryMode, vector: u8) -> InterruptRequest {
        InterruptRequest {
            vector,
            delivery,
            destination: 0,
            logical_destination: false,
            level_triggered: false,
        }
    }

    #[test]
    fn fixed_edge_physical_is_all_zero_type_bits() {
        let c = request_control(&req(DeliveryMode::Fixed, 0x30)).unwrap();
        assert_eq!(c._bitfield, 0);
        assert_eq!(c.Vector, 0x30);
        assert_eq!(c.Destination, 0);
    }

    #[test]
    fn logical_level_and_destination_land_in_their_fields() {
        let r = InterruptRequest {
            destination: 0x5,
            logical_destination: true,
            level_triggered: true,
            ..req(DeliveryMode::Fixed, 0x41)
        };
        let c = request_control(&r).unwrap();
        assert_eq!(c._bitfield, (1 << 8) | (1 << 12));
        assert_eq!(c.Destination, 5);
        assert_eq!(c.Vector, 0x41);
    }

    #[test]
    fn delivery_modes_map_to_whpx_types() {
        let type_of = |d| request_control(&req(d, 0x20)).unwrap()._bitfield & 0xff;
        assert_eq!(type_of(DeliveryMode::LowestPriority), 1);
        assert_eq!(type_of(DeliveryMode::Nmi), 4);
        assert_eq!(type_of(DeliveryMode::Init), 5);
        assert_eq!(type_of(DeliveryMode::StartupIpi), 6);
    }

    #[test]
    fn extint_and_smi_are_refused() {
        assert!(matches!(
            request_control(&req(DeliveryMode::ExtInt, 0x30)),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(request_control(&req(DeliveryMode::Smi, 0)), Err(Error::Other(_))));
    }

    #[test]
    fn reserved_vectors_are_refused_for_fixed_delivery() {
        assert!(matches!(
            request_control(&req(DeliveryMode::Fixed, 0x0f)),
            Err(Error::InvalidArgument(_))
        ));
        assert!(request_control(&req(DeliveryMode::Fixed, 0x10)).is_ok());
    }

    #[test]
    fn pending_interruption_encodes_vector_in_high_word() {
        assert_eq!(pending_interruption_bits(0x30), 1 | (0x30 << 16));
    }

    #[test]
    fn pending_extint_event_encodes_type_and_vector() {
        // SAFETY: the value was built by pending_extint_event as the ExtIntEvent member.
        let bits = unsafe { pending_extint_event(0x30).ExtIntEvent.Anonymous._bitfield };
        assert_eq!(bits, 1 | (5 << 1) | (0x30 << 8));
    }

    #[test]
    fn guest_gating_checks_flags_shadow_and_pending() {
        assert!(guest_can_take_interrupt(0x202, 0, 0, 0));
        assert!(!guest_can_take_interrupt(0x002, 0, 0, 0), "IF=0");
        assert!(!guest_can_take_interrupt(0x202, 1, 0, 0), "STI shadow");
        assert!(!guest_can_take_interrupt(0x202, 0, 1, 0), "interruption pending");
        assert!(!guest_can_take_interrupt(0x202, 0, 0, 1), "event pending");
    }

    #[test]
    fn lint0_must_be_enabled_unmasked_and_extint() {
        assert!(lint0_accepts_extint(0x1ff, 0x700));
        assert!(!lint0_accepts_extint(0x0ff, 0x700), "APIC disabled");
        assert!(!lint0_accepts_extint(0x1ff, 0x1_0700), "LINT0 masked");
        assert!(!lint0_accepts_extint(0x1ff, 0x400), "LINT0 is NMI, not ExtINT");
        assert!(!lint0_accepts_extint(0x1ff, 0x1_0000), "reset value: masked fixed");
    }
}
