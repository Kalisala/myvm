//! The "hello" guest: a 16-bit real-mode program that prints a greeting to COM1.
//!
//! Loaded at GPA `0x1000`; the test harness starts it with CS=0, IP=0x1000.
//! It polls LSR (port 0x3FD) bit 5 (THRE) before each byte, so both PIO reads
//! and writes are exercised, then executes `hlt`.
//!
//! Assembly listing (offsets are from the load address, 0x1000):
//!
//! ```text
//! 0000  BE 1B 10       mov  si, msg            ; SI -> 0x101B
//! 0003  AC             lodsb                   ; AL = [DS:SI++]
//! 0004  84 C0          test al, al
//! 0006  74 12          jz   done               ; NUL terminator -> 0x001A
//! 0008  88 C3          mov  bl, al             ; keep the character
//! 000A  BA FD 03       mov  dx, 0x3FD          ; wait: LSR
//! 000D  EC             in   al, dx
//! 000E  A8 20          test al, 0x20           ; THRE?
//! 0010  74 F8          jz   wait               ; -> 0x000A
//! 0012  BA F8 03       mov  dx, 0x3F8          ; THR
//! 0015  88 D8          mov  al, bl
//! 0017  EE             out  dx, al
//! 0018  EB E9          jmp  next               ; -> 0x0003
//! 001A  F4             done: hlt
//! 001B  "Hello from MyVM guest!\r\n", NUL      ; msg
//! ```

use hv::Gpa;

/// Guest physical address the program is loaded at (and starts executing from).
pub const LOAD_ADDR: Gpa = 0x1000;

/// Address of the message string, `LOAD_ADDR + 0x1B`.
pub const MESSAGE_ADDR: Gpa = 0x101B;

/// The text the guest prints, without the NUL terminator.
pub const MESSAGE: &[u8] = b"Hello from MyVM guest!\r\n";

/// Machine code and message data, in the order shown in the listing above.
pub const PROGRAM: &[u8] = &[
    // 0000 mov si, 0x101B
    0xBE, 0x1B, 0x10,
    // 0003 lodsb
    0xAC,
    // 0004 test al, al
    0x84, 0xC0,
    // 0006 jz done
    0x74, 0x12,
    // 0008 mov bl, al
    0x88, 0xC3,
    // 000A mov dx, 0x3FD
    0xBA, 0xFD, 0x03,
    // 000D in al, dx
    0xEC,
    // 000E test al, 0x20
    0xA8, 0x20,
    // 0010 jz wait
    0x74, 0xF8,
    // 0012 mov dx, 0x3F8
    0xBA, 0xF8, 0x03,
    // 0015 mov al, bl
    0x88, 0xD8,
    // 0017 out dx, al
    0xEE,
    // 0018 jmp next
    0xEB, 0xE9,
    // 001A done: hlt
    0xF4,
    // 001B "Hello from MyVM guest!\r\n"
    b'H', b'e', b'l', b'l', b'o', b' ', b'f', b'r', b'o', b'm', b' ',
    b'M', b'y', b'V', b'M', b' ', b'g', b'u', b'e', b's', b't', b'!',
    b'\r', b'\n',
    // NUL terminator
    0x00,
];

#[cfg(test)]
mod tests {
    use iced_x86::{Decoder, DecoderOptions, Instruction, Mnemonic, Register};

    use super::*;

    /// Length of the code part, up to and including `hlt`.
    const CODE_LEN: usize = 0x1B;

    fn decode_code() -> Vec<Instruction> {
        let mut decoder = Decoder::with_ip(16, &PROGRAM[..CODE_LEN], LOAD_ADDR, DecoderOptions::NONE);
        let mut instrs = Vec::new();
        while decoder.can_decode() {
            instrs.push(decoder.decode());
        }
        assert_eq!(decoder.position(), CODE_LEN, "decoder stopped early");
        instrs
    }

    #[test]
    fn decodes_to_the_expected_instruction_sequence() {
        let instrs = decode_code();
        let mnemonics: Vec<Mnemonic> = instrs.iter().map(|i| i.mnemonic()).collect();
        assert_eq!(
            mnemonics,
            [
                Mnemonic::Mov,   // 0000 mov si, msg
                Mnemonic::Lodsb, // 0003
                Mnemonic::Test,  // 0004
                Mnemonic::Je,    // 0006 jz done
                Mnemonic::Mov,   // 0008 mov bl, al
                Mnemonic::Mov,   // 000A mov dx, 0x3FD
                Mnemonic::In,    // 000D
                Mnemonic::Test,  // 000E
                Mnemonic::Je,    // 0010 jz wait
                Mnemonic::Mov,   // 0012 mov dx, 0x3F8
                Mnemonic::Mov,   // 0015 mov al, bl
                Mnemonic::Out,   // 0017
                Mnemonic::Jmp,   // 0018 jmp next
                Mnemonic::Hlt,   // 001A
            ]
        );
    }

    #[test]
    fn instruction_addresses_match_the_listing() {
        let ips: Vec<u16> = decode_code().iter().map(|i| i.ip16()).collect();
        assert_eq!(
            ips,
            [0x1000, 0x1003, 0x1004, 0x1006, 0x1008, 0x100A, 0x100D, 0x100E, 0x1010, 0x1012, 0x1015, 0x1017, 0x1018, 0x101A]
        );
    }

    #[test]
    fn operands_and_branch_targets_are_correct() {
        let instrs = decode_code();

        // mov si, msg
        assert_eq!(instrs[0].op0_register(), Register::SI);
        assert_eq!(instrs[0].immediate16(), MESSAGE_ADDR as u16);

        // Both LSR and THR are addressed through DX.
        assert_eq!(instrs[5].op0_register(), Register::DX);
        assert_eq!(instrs[5].immediate16(), 0x3FD);
        assert_eq!(instrs[9].op0_register(), Register::DX);
        assert_eq!(instrs[9].immediate16(), 0x3F8);

        // THRE mask.
        assert_eq!(instrs[7].immediate8(), 0x20);

        // NUL check and the terminator exit both land on hlt.
        assert_eq!(instrs[3].near_branch16(), 0x101A);
        assert_eq!(instrs[13].ip16(), 0x101A);
        // The LSR poll loops back to the LSR read.
        assert_eq!(instrs[8].near_branch16(), 0x100A);
        // The message loop jumps back to lodsb.
        assert_eq!(instrs[12].near_branch16(), 0x1003);
    }

    #[test]
    fn message_bytes_follow_the_code_and_are_nul_terminated() {
        assert_eq!(PROGRAM.len(), CODE_LEN + MESSAGE.len() + 1);
        assert_eq!(&PROGRAM[CODE_LEN..CODE_LEN + MESSAGE.len()], MESSAGE);
        assert_eq!(*PROGRAM.last().unwrap(), 0);
        assert_eq!(MESSAGE, b"Hello from MyVM guest!\r\n");
        assert_eq!(MESSAGE_ADDR, LOAD_ADDR + CODE_LEN as u64);
    }
}
