//! SoC flash SVC face (S132 `nrf_soc.h`, SOC_SVC_BASE 0x20).
//!
//! MicroPython's on-device filesystem (`ports/nrf/drivers/flash.c`,
//! `modules/os/microbitfs.c`) does NOT poke NVMC directly: it calls
//! `sd_flash_write()` (SVC 0x29) and `sd_flash_page_erase()` (SVC 0x28).
//! Without these, the SVC fell through to the generic SVC exception, the
//! guest's `open(...,'w')` reported success, but no bytes ever reached
//! flash — `os.listdir()` stayed empty and `import mylib` raised
//! ImportError. This module implements the two SVCs synchronously against
//! the guest's memory (the SD is not enabled in this image, so no flash
//! operation event is generated — `operation_wait()` returns on
//! NRF_SUCCESS directly).
//!
//! This is an SVC face, not a Peripheral: it has no MMIO base, like
//! `sd_ble` and `sd_evt` (AGENTS.md ground truth).

use crate::cpu::mem::Memory;


pub const SVC_FLASH_PAGE_ERASE: u8 = 0x20 + 8; // 0x28, S132 nrf_soc.h
pub const SVC_FLASH_WRITE: u8 = 0x20 + 9;      // 0x29, S132 nrf_soc.h
/// micro:bit MBR/DAL flash write used by this v1.18 image: r0 = flag ptr,
/// r1 = flash dst, r2 = RAM src, r3 = word count (observed via SVC trace).
pub const SVC_MBR_FLASH_WRITE: u8 = 0x12;
/// micro:bit MBR/DAL flash page erase: r0 = byte page address.
pub const SVC_MBR_FLASH_ERASE: u8 = 0x13;

const NRF_SUCCESS: u32 = 0;
const NRF_ERROR_INVALID_ADDR: u32 = 16;
const NRF_ERROR_INVALID_LENGTH: u32 = 8;
const FLASH_PAGE_SIZE: u32 = 4096;

/// Flash program follows AND semantics (a 1 bit cannot be cleared back to
/// 1 by programming). `flash_write_byte()` relies on that: it programs
/// `0xFFFFFFxx` to touch one byte of an aligned word.
fn program_word(mem: &mut dyn Memory, dst: u32, word: u32) {
    let old = mem.read32(dst);
    mem.write32(dst, old & word);
}

/// Handle one flash SVC. `r` holds the guest's r0..r12 at SVC time.
/// Returns Some(r0) when handled (the caller advances PC), None to fall
/// through to the generic SVC exception.
pub fn handle_svc(svc: u8, r: &[u32; 13], mem: &mut dyn Memory) -> Option<u32> {
    match svc {
        SVC_MBR_FLASH_WRITE => {
            let dst = r[1];
            let src = r[2];
            let words = r[3];
            if words == 0 || words > FLASH_PAGE_SIZE / 4 || dst & 3 != 0 || src & 3 != 0 || dst >= 0x0008_0000 || dst < 0x0006_d000 || dst >= 0x0007_3000 {
                // Not an MBR flash write: do not claim the number.
                // SVC 0x12 is ALSO sd_softdevice_is_enabled (SDM base
                // 0x10 + 2), whose handler sits AFTER this one in the
                // thumb dispatch; returning Some(SUCCESS) here starved
                // it of the out-byte write forever (CP ble_stack_init's
                // second is_enabled probe read 0, re-issued enable,
                // real SD answered INVALID_STATE -> reset loop).
                // Genuine MBR flash writes pass the shape check above;
                // anything else falls through to is_enabled/raise_sync.
                return None;
            }
            let was_open = crate::system::nvmc_write_open();
            crate::system::nvmc_set_write_open(true);
            for i in 0..words {
                let off = i.wrapping_mul(4);
                let word = mem.read32(src.wrapping_add(off));
                program_word(mem, dst.wrapping_add(off), word);
            }
            crate::system::nvmc_set_write_open(was_open);
            Some(NRF_SUCCESS)
        }
        SVC_FLASH_WRITE => {
            let dst = r[0];
            let src = r[1];
            let words = r[2];
            if words == 0 || words > FLASH_PAGE_SIZE / 4 {
                return Some(NRF_ERROR_INVALID_LENGTH);
            }
            // Destination must be in the flash window and word aligned.
            if dst & 3 != 0 || src & 3 != 0 || dst >= 0x0008_0000 {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            // SVC flash writes bypass the guest's NVMC.CONFIG gate: SD
            // performs the program sequence itself. Hold the gate open
            // for the duration so mem.write32 reaches the flash store.
            let was_open = crate::system::nvmc_write_open();
            crate::system::nvmc_set_write_open(true);
            for i in 0..words {
                let off = i.wrapping_mul(4);
                let word = mem.read32(src.wrapping_add(off));
                program_word(mem, dst.wrapping_add(off), word);
            }
            crate::system::nvmc_set_write_open(was_open);
            Some(NRF_SUCCESS)
        }
        SVC_FLASH_PAGE_ERASE => {
            let page = r[0];
            let base = page.wrapping_mul(FLASH_PAGE_SIZE);
            if base >= 0x0008_0000 {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            let was_open = crate::system::nvmc_write_open();
            crate::system::nvmc_set_write_open(true);
            let erased = [0xffu8; 4096];
            // Trait-object erase needs a direct accessor; use the
            // host-side fill helper on the concrete memory via a small
            // trait extension below.
            mem.erase_flash(base, FLASH_PAGE_SIZE);
            crate::system::nvmc_set_write_open(was_open);
            Some(NRF_SUCCESS)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::mem::FlatMemory;

    fn svc_regs(r0: u32, r1: u32, r2: u32) -> [u32; 13] {
        let mut r = [0u32; 13];
        r[0] = r0;
        r[1] = r1;
        r[2] = r2;
        r
    }

    #[test]
    fn flash_write_svc_programs_words_and_bytes() {
        let mut mem = FlatMemory::new(512 * 1024, 128 * 1024);
        mem.load(&[0xff; 16], 0x0007_4000);
        mem.load(&[0x12, 0x34, 0x56, 0x78], 0x2000_1000);
        assert_eq!(handle_svc(SVC_FLASH_WRITE, &svc_regs(0x0007_4000, 0x2000_1000, 1), &mut mem), Some(0));
        assert_eq!(mem.read32(0x0007_4000), 0x7856_3412);
        // Byte write AND semantics: 0xffffff00 | 0xAB only clears the low byte.
        mem.load(&[0x00, 0xff, 0xff, 0xff], 0x2000_2000);
        assert_eq!(handle_svc(SVC_FLASH_WRITE, &svc_regs(0x0007_4000, 0x2000_2000, 1), &mut mem), Some(0));
        assert_eq!(mem.read32(0x0007_4000), 0x7856_3400, "AND semantics: flash cannot re-set bits");
        // Bad address / length refused, no memory touched.
        assert_eq!(handle_svc(SVC_FLASH_WRITE, &svc_regs(0x2000_5000, 0x2000_1000, 1), &mut mem), Some(NRF_ERROR_INVALID_ADDR));
        assert_eq!(handle_svc(SVC_FLASH_WRITE, &svc_regs(0x0007_4000, 0x2000_1000, 0), &mut mem), Some(NRF_ERROR_INVALID_LENGTH));
        assert_eq!(mem.read32(0x0007_4000), 0x7856_3400);
    }

    #[test]
    fn mbr_svc12_falls_through_when_not_flash_shape() {
        // SVC 0x12 collides: MBR flash write vs sd_softdevice_is_enabled.
        // CP's is_enabled probe (r1/r2/r3 stale, out-ptr in r0) must NOT
        // be claimed here — Some(SUCCESS) starved handle_is_enabled of
        // its out-byte write (Lane C boot trace: second ble_stack_init
        // re-enabled an enabled SD -> error 8 -> gc_alloc reset).
        let mut mem = FlatMemory::new(512 * 1024, 128 * 1024);
        assert_eq!(
            handle_svc(SVC_MBR_FLASH_WRITE, &svc_regs(0x2000_1000, 1, 0), &mut mem),
            None,
            "is_enabled-shaped call falls through to sd_evt handler"
        );
        // Genuine MBR/DAL flash write shape still claimed + programmed.
        mem.load(&[0xff; 16], 0x0006_e000);
        mem.load(&[0x78, 0x56, 0x34, 0x12], 0x2000_1000);
        let mut r = [0u32; 13];
        r[1] = 0x0006_e000; // dst
        r[2] = 0x2000_1000; // src
        r[3] = 1; // words
        assert_eq!(handle_svc(SVC_MBR_FLASH_WRITE, &r, &mut mem), Some(0));
        assert_eq!(mem.read32(0x0006_e000), 0x1234_5678);
    }

    #[test]
    fn flash_page_erase_svc_fills_ff() {
        let mut mem = FlatMemory::new(512 * 1024, 128 * 1024);
        mem.load(&[0x5a; 4096], 0x0007_4000);
        assert_eq!(handle_svc(SVC_FLASH_PAGE_ERASE, &svc_regs(0x74, 0, 0), &mut mem), Some(0));
        for a in [0x0007_4000, 0x0007_4fff] {
            assert_eq!(mem.read8(a), 0xff, "erased at {a:#x}");
        }
        assert_eq!(handle_svc(SVC_FLASH_PAGE_ERASE, &svc_regs(0x900, 0, 0), &mut mem), Some(NRF_ERROR_INVALID_ADDR));
    }
}
