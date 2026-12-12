//! Scoped SoftDevice-event transport, phase 1: flash-operation events
//! only (`docs/sd_evt_design.md`). NOT a Peripheral (no MMIO base — it
//! is an SVC interface, like `sd_ble`): a process-wide singleton queue
//! (same pattern as the INSTRUCTION_COUNT atomics / tap queues).
//!
//! Wire, not synthesis: the real S140 binary implements the event state
//! machine; the model only carries the completion event from the NVMC
//! driver completion to the firmware `sd_evt_get` (SVC 82) call. The
//! SD performs flash ops by writing NVMC registers directly; our NVMC
//! model already observes those writes, and on driver completion
//! (`complete_erase`, staged writes) we post
//! FLASH_OPERATION_SUCCESS (id 2, len 0) — but ONLY while the SD is
//! enabled (tracked via observed SVC 16 enable calls; silicon generates
//! no event with the SD disabled). `sd_evt_get` with a non-empty queue
//! answers from the model queue (writes `{id u16, len u16}` to the app
//! buffer at r0, r0 = NRF_SUCCESS) and skips SD entry; empty queue
//! falls through to the SD untouched (NOT_FOUND, harmless). No BLE /
//! radio / timeslot events in phase 1 — HFCLKSTARTED (id 0) is owned by
//! the CLOCK model and is never queued here.
//!
//! Numbers: SD-manager SVCs live at SDM_SVC_BASE 0x10 (ENABLE 16,
//! DISABLE 17, IS_ENABLED 18 — callable with the SD DISABLED, which is
//! exactly why firmware probes it); SoC SVCs at SOC_SVC_BASE 0x20
//! (EVT_GET 82; NRF_SOC_EVTS FLASH_OPERATION_SUCCESS 2,
//! FLASH_OPERATION_ERROR 3; S132 headers; S140-stable; MPY/MC binaries
//! contain zero `DF52` sites, so the EVT_GET hook is dead code for
//! shipped firmware — it exists for the demo/BLE path that DOES stage
//! flash ops through the SD, plan P24–P26).

use std::cell::RefCell;
use std::collections::VecDeque;

use crate::cpu::mem::Memory;

/// SoC SVC numbers (SOC_SVC_BASE 0x20 + enum position).
pub const SVC_SOC_ENABLE: u8 = 16;
/// SD-manager query (SDM_SVC_BASE 0x10 + 2): valid with the SD
/// DISABLED — the probe both firmwares use before touching the SD.
pub const SVC_SDM_IS_ENABLED: u8 = 18;
pub const SVC_SOC_EVT_GET: u8 = 82;

/// SoC event ids (NRF_SOC_EVTS from 0).
pub const SOC_EVT_FLASH_SUCCESS: u16 = 2;
pub const SOC_EVT_FLASH_ERROR: u16 = 3;

/// NRF return codes (mirrors sd_ble.rs values; kept local so this
/// module has no dependency on the BLE face).
pub const SOC_SUCCESS: u32 = 0;
pub const SOC_NOT_FOUND: u32 = 5;

#[derive(Clone, Copy, Debug, Default)]
struct SocEvt {
    id: u16,
    len: u16,
}

#[derive(Default)]
struct SdEvt {
    /// True once firmware enabled the SoftDevice (observed SVC 16).
    /// Default off: silicon generates no event with the SD disabled.
    sd_enabled: bool,
    queue: VecDeque<SocEvt>,
}

thread_local! {
    static SD_EVT_STATE: RefCell<SdEvt> = RefCell::new(SdEvt::default());
}

fn with_sd_evt<R>(f: impl FnOnce(&mut SdEvt) -> R) -> R {
    SD_EVT_STATE.with(|s| f(&mut s.borrow_mut()))
}

/// Observe an SD-enable call (SVC 16 path): arms event generation.
/// Called from the thumb SVC hook site (no cpu/ edits — the hook
/// already exists; this is a model-side observer like the NVMC tap).
pub fn note_sd_enable() {
    with_sd_evt(|s| {
        s.sd_enabled = true;
    })
}

/// True once firmware's svc16 (sd_softdevice_enable) has been observed
/// in the thumb dispatch (see note_sd_enable call site). sd_ble uses
/// this as its real-SoftDevice discriminator: after svc16 the in-flash
/// SD image owns BLE SVCs; before it (direct-app MP/MC boots, which
/// never call svc16) the engine S132 model answers.
pub fn is_enabled() -> bool {
    with_sd_evt(|s| s.sd_enabled)
}

/// Observe SD disable / full reset: disarms + drains the queue.
pub fn reset_sd_evt() {
    with_sd_evt(|s| {
        *s = SdEvt::default();
    });
}

/// Post a flash-operation completion (driver `complete_erase` / staged
/// write completion path calls this AFTER the take→complete move).
/// Queued only while the SD is enabled; success=true → id 2, else 3.
pub fn post_flash_op(success: bool) {
    with_sd_evt(|s| {
        if !s.sd_enabled {
            return;
        }
        s.queue.push_back(SocEvt {
            id: if success {
                SOC_EVT_FLASH_SUCCESS
            } else {
                SOC_EVT_FLASH_ERROR
            },
            len: 0,
        });
    })
}

/// Queue length (debug/export path; driver pump consults it).
pub fn queue_len() -> usize {
    with_sd_evt(|s| s.queue.len())
}

/// Handle `sd_softdevice_is_enabled` (SVC 18): r0 = app u8-out address.
/// Silicon answers WITHOUT entering the SD (this SVC is valid with the
/// SD disabled — S140 `nrf_sdm.h`: "@param[out] p_softdevice_enabled.
/// If the SoftDevice is enabled: 1 else 0", retval NRF_SUCCESS). The
/// model answers the same from the SD-enable flag (set by observed SVC
/// 16): with the SD disabled (both shipped firmwares build BLE out and
/// never call SVC 16 — verified: two SVC-16 sites each, never reached
/// on the direct-app boot path) it writes 0 and returns SUCCESS, so the
/// firmware's SD-probe branch reads the honest state instead of
/// faulting into an unmapped SD vector (the MakeCode direct-app boot
/// parked at the SVC18 loop, retpc 0x27ed2, before this hook existed).
/// Non-RAM r0 is INVALID_PARAM on silicon; the model returns 7.
pub fn handle_is_enabled(mem: &mut dyn Memory, out: u32) -> Option<u32> {
    fn is_ram(addr: u32) -> bool {
        (0x2000_0000..0x2002_0000).contains(&addr)
    }
    with_sd_evt(|s| {
        if !is_ram(out) {
            return Some(7); // NRF_ERROR_INVALID_PARAM
        }
        mem.write8(out, s.sd_enabled as u8);
        Some(SOC_SUCCESS)
    })
}

/// Handle `sd_evt_get` (SVC 82): r0 = app word-buffer address (may be
/// any RAM; 0 = length-query convention is NOT part of the SoC
/// contract — a NULL buffer with events pending is INVALID_PARAM on
/// silicon; we return the event only into a real buffer).
/// Returns Some(r0): SUCCESS + `{id u16, len u16}` written, entry
/// popped; None = queue empty → caller falls through to the SD
/// (which returns NOT_FOUND from its own empty queue, harmless).
pub fn handle_evt_get(mem: &mut dyn Memory, buf: u32) -> Option<u32> {
    fn is_ram(addr: u32) -> bool {
        (0x2000_0000..0x2002_0000).contains(&addr)
    }
    with_sd_evt(|s| {
        let ev = *s.queue.front()?;
        if buf == 0 || !is_ram(buf) {
            return Some(SOC_SUCCESS);
        }
        mem.write16(buf, ev.id);
        mem.write16(buf.wrapping_add(2), ev.len);
        s.queue.pop_front();
        Some(SOC_SUCCESS)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::mem::FlatMemory;
    use crate::system::test_dummy_system;

    #[test]
    fn disabled_never_queues() {
        reset_sd_evt();
        post_flash_op(true);
        assert_eq!(queue_len(), 0, "SD disabled: no event");
        let sys = test_dummy_system();
        let _ = sys;
        let mut mem = FlatMemory::new(512 * 1024, 128 * 1024);
        assert_eq!(handle_evt_get(&mut mem, 0x20001000), None, "empty falls through");
    }

    #[test]
    fn enable_post_drain_in_order() {
        reset_sd_evt();
        note_sd_enable();
        post_flash_op(true);
        post_flash_op(false);
        assert_eq!(queue_len(), 2);
        let mut mem = FlatMemory::new(512 * 1024, 128 * 1024);
        assert_eq!(handle_evt_get(&mut mem, 0x20001000), Some(SOC_SUCCESS));
        assert_eq!(mem.read16(0x20001000), SOC_EVT_FLASH_SUCCESS);
        assert_eq!(mem.read16(0x20001002), 0);
        assert_eq!(handle_evt_get(&mut mem, 0x20001000), Some(SOC_SUCCESS));
        assert_eq!(mem.read16(0x20001000), SOC_EVT_FLASH_ERROR);
        assert_eq!(handle_evt_get(&mut mem, 0x20001000), None, "drained: fall through");
        assert_eq!(queue_len(), 0);
    }

    #[test]
    fn reset_disarms_and_drains() {
        note_sd_enable();
        post_flash_op(true);
        assert_eq!(queue_len(), 1);
        reset_sd_evt();
        assert_eq!(queue_len(), 0);
        post_flash_op(true);
        assert_eq!(queue_len(), 0, "disarmed again");
    }

    #[test]
    fn is_enabled_reports_sd_state() {
        // SVC 18 = SD_SOFTDEVICE_IS_ENABLED (SDM_SVC_BASE 0x10 + 2):
        // valid with the SD DISABLED (S140 nrf_sdm.h). Direct-app boots
        // skip the MBR→SD handoff (SVC 16 never runs), so the firmware
        // SD probe (MakeCode retpc 0x27ed2) must read 0 + SUCCESS, not
        // fault into the SD vector. Enabled path reads 1.
        use crate::system::lock_boot;
        let _g = lock_boot();
        reset_sd_evt();
        let mut mem = FlatMemory::new(512 * 1024, 128 * 1024);
        assert_eq!(handle_is_enabled(&mut mem, 0x20001000), Some(SOC_SUCCESS));
        assert_eq!(mem.read8(0x20001000), 0, "disabled reads 0");
        note_sd_enable();
        assert_eq!(handle_is_enabled(&mut mem, 0x20001000), Some(SOC_SUCCESS));
        assert_eq!(mem.read8(0x20001000), 1, "enabled reads 1");
        assert_eq!(handle_is_enabled(&mut mem, 0x1000), Some(7), "non-RAM = INVALID_PARAM");
        reset_sd_evt();
    }
}
