use crate::system::System;
use super::Peripheral;

/// PPI @ 0x4001F000. Channel graph (CHEN/CHENSET/CHENCLR, CH[n].EEP/TEP,
/// FORK[n].TEP, CHG groups) + direct dispatch: every tick, each enabled
/// channel whose event fires its task register AND its FORK task
/// register (SVD FORK[%s] at 0x910+4n — the second task endpoint per
/// channel; the old "no FORK" note predates the SVD read and was wrong).
/// Edge-triggered on the event register (once per set; firmware clears
/// the event as usual), with one bounded pulse extension for
/// TIMER/RTC COMPARE endpoints: silicon PPI fires per compare-match
/// pulse regardless of the SW latch, but CODAL firmware that never
/// clears EVENTS_COMPARE (TIMER2->SAADC SAMPLE scan; TIMER2 IRQ is
/// NVIC-disabled by design) starves a pure latch-edge model after the
/// first edge (measured: pin-switch analog reads hang, take_result
/// never re-stages). Unbounded per-match pulse dispatch for ALL
/// channels wedged CODAL display boot (all-dark matrix, reverted
/// twice), so configurable channels pulse-fire only while the latch
/// has stayed continuously high across >=4 ticks with new matches
/// arriving — i.e. provably no clearing handler exists. Firmware that
/// clears per match (display refresh) always observes the latch fall
/// between ticks and keeps exact latch-edge behavior.
/// Without dispatch at all, SDK examples routing TIMER->GPIOTE stall.
///
/// Fixed (pre-programmed) channels 20-31 (PS PPI table; no EEP/TEP
/// registers — hardwired pairs, gated only by their CHEN bit):
///   20 TIMER0 EV_COMPARE[0] -> RADIO TASKS_TXEN
///   21 TIMER0 EV_COMPARE[0] -> RADIO TASKS_RXEN
///   22 TIMER0 EV_COMPARE[1] -> RADIO TASKS_DISABLE
///   23 RADIO EVENTS_BCMATCH -> AAR TASKS_START
///   24 RADIO EVENTS_READY   -> CCM TASKS_KSGEN
///   25 RADIO EVENTS_ADDRESS -> CCM TASKS_CRYPT
///   26 RADIO EVENTS_ADDRESS -> TIMER0 TASKS_CAPTURE[1]
///   27 RADIO EVENTS_END     -> TIMER0 TASKS_CAPTURE[2]
///   28 RTC0 EV_COMPARE[0]   -> RADIO TASKS_TXEN
///   29 RTC0 EV_COMPARE[0]   -> RADIO TASKS_RXEN
///   30 RTC0 EV_COMPARE[0]   -> TIMER0 TASKS_CLEAR
///   31 RTC0 EV_COMPARE[0]   -> TIMER0 TASKS_START
/// The S113 in-flash scheduler runs entirely on 28-31 (RTC deadline
/// pulses TIMER0 START/CLEAR; TIMER0 COMPARE0 then pends its IRQ and
/// the expiry callback drives the bound radio slot via 20/21) —
/// measured Lane G: without these, TIMER0 was configured but never
/// started, no scheduler grant ever landed, adv/scan TX stayed 0.
/// TIMER/RTC-sourced fixed channels dispatch per compare-match pulse
/// (silicon pulses per match even when the SW-visible latch stays
/// set, e.g. RTC CC0 armed INTENCLR-clr); RADIO-sourced ones use the
/// same latch-edge as configurable channels. Configurable channels
/// use the bounded stuck-latch pulse extension above.
pub struct Ppi {
    chen: u32,
    eep: [u32; 20],
    tep: [u32; 20],
    fork: [u32; 32], // FORK[%s].TEP at 0x910+4n (SVD dim 32; only 0..19 can fire — 20 channels)
    chg: [u32; 6],
    last: [bool; 20],
    // Resolved slot indices for eep/tep/fork (Lane H tick fast path):
    // tick() runs every host slice and used to re-decode each endpoint
    // address through the full Peripherals::read/write path (binary
    // search + borrow + offset math) per enabled channel. The slot
    // vector is immutable after registration, so the index resolved
    // at EEP/TEP/FORK write time stays valid. `u16::MAX` = no direct
    // slot (unset, unaligned, bit-band, PPI-window, or unmapped
    // address) — tick() then uses the legacy sys.p.read/write path,
    // preserving its exact semantics for those pathological cases.
    eep_slot: [u16; 20],
    tep_slot: [u16; 20],
    fork_slot: [u16; 20],
    /// Last seen TIMER/RTC compare-pulse count per fixed channel
    /// (only pulse-sourced indices 0,1,2,8,9,10,11 are consulted).
    fixed_pulse: [u64; 12],
    /// Last latch level per RADIO-sourced fixed channel (indices 3-7).
    fixed_edge: [bool; 12],
    /// Last seen TIMER/RTC compare-pulse count per configurable channel
    /// (only TIMER/RTC COMPARE EEPs are consulted; see tick()).
    pulse_seen: [u64; 20],
    /// Consecutive ticks the channel's event latch has read high
    /// (pulse endpoints only; >=4 with new matches = stuck latch).
    stuck: [u32; 20],
}

/// Fixed channel (EEP, TEP) pairs for channels 20..=31 in order (PS).
const FIXED_CHANNELS: [(u32, u32); 12] = [
    (0x40008140, 0x40001000), // 20 TIMER0 CMP0 -> RADIO TXEN
    (0x40008140, 0x40001004), // 21 TIMER0 CMP0 -> RADIO RXEN
    (0x40008144, 0x40001010), // 22 TIMER0 CMP1 -> RADIO DISABLE
    (0x40001128, 0x4000F000), // 23 RADIO BCMATCH -> AAR START (+0x000, mode-selected)
    (0x40001100, 0x4000F000), // 24 RADIO READY -> CCM KSGEN (+0x000, mode-selected)
    (0x40001104, 0x4000F004), // 25 RADIO ADDRESS -> CCM CRYPT
    (0x40001104, 0x40008044), // 26 RADIO ADDRESS -> TIMER0 CAPTURE[1]
    (0x4000110C, 0x40008048), // 27 RADIO END -> TIMER0 CAPTURE[2]
    (0x4000B140, 0x40001000), // 28 RTC0 CMP0 -> RADIO TXEN
    (0x4000B140, 0x40001004), // 29 RTC0 CMP0 -> RADIO RXEN
    (0x4000B140, 0x4000800C), // 30 RTC0 CMP0 -> TIMER0 CLEAR
    (0x4000B140, 0x40008000), // 31 RTC0 CMP0 -> TIMER0 START
];

impl Default for Ppi {
    fn default() -> Self {
        Self { chen: 0, eep: [0; 20], tep: [0; 20], fork: [0; 32], chg: [0; 6], last: [false; 20],
               eep_slot: [u16::MAX; 20], tep_slot: [u16::MAX; 20], fork_slot: [u16::MAX; 20],
               fixed_pulse: [0; 12], fixed_edge: [false; 12],
               pulse_seen: [0; 20], stuck: [0; 20], }
    }
}

impl Ppi {
    pub fn new(name: &str) -> Option<Box<dyn Peripheral>> {
        if name == "PPI" { Some(Box::new(Self::default())) } else { None }
    }
    /// Fire one channel's TEP (+FORK) task writes.
    fn fire_channel(&mut self, sys: &System, ch: usize) {
        let tep = self.tep[ch];
        if self.tep_slot[ch] != u16::MAX {
            fast_write(sys, self.tep_slot[ch], tep, 1);
        } else {
            sys.p.write(sys, tep, 4, 1);
        }
        let fork = self.fork[ch];
        if fork != 0 && !in_ppi(fork) {
            if self.fork_slot[ch] != u16::MAX {
                fast_write(sys, self.fork_slot[ch], fork, 1);
            } else {
                sys.p.write(sys, fork, 4, 1);
            }
        }
    }
}

/// Synchronous PPI dispatch for an event-register edge observed by
/// the source peripheral (GPIOTE IN edges): silicon PPI reacts at
/// the event instant, before any guest IRQ handler can clear the
/// event latch (tick-coalesced reads lose that race — measured:
/// touch/light TIMER captures never land because the guest handler
/// clears EVENTS_IN during the step before the next PPI tick).
/// try_borrow discipline: if the PPI slot is currently borrowed
/// (its own tick is running), the tick's edge read observes the
/// latch this same tick and fires instead — no loss either way.
pub fn dispatch_eep(sys: &System, eep: u32) {
    let Some(idx) = sys.p.slot_index_for(0x4001_F000) else { return };
    let mut b = match sys.p.peripherals[idx].peripheral.try_borrow_mut() {
        Ok(b) => b,
        Err(_) => return,
    };
    let Some(p) = b.as_any_mut().downcast_mut::<Ppi>() else { return };
    for ch in 0..20 {
        if p.chen & (1 << ch) == 0 || p.eep[ch] != eep {
            continue;
        }
        let tep = p.tep[ch];
        if tep == 0 || in_ppi(eep) || in_ppi(tep) {
            continue;
        }
        p.fire_channel(sys, ch);
        p.last[ch] = true; // edge consumed; tick path must not refire on the latched level
        p.correct_capture_timestamp(sys, eep, tep);
    }
}

impl Ppi {
    /// Correct a TIMER-capture timestamp for host poll quantization:
    /// silicon PPI captures the timer at the exact threshold
    /// crossing; our dispatch happens at the next GPIOTE poll (up to
    /// one host slice late). For RC-floated sense pins the crossing
    /// insn is known exactly from the decay anchor
    /// (anchor_at + tau*ln2), so shift the captured CC back by the
    /// poll delay. No-op for non-RC pins / non-capture TEPs.
    fn correct_capture_timestamp(&mut self, sys: &System, eep: u32, tep: u32) {
        let off = tep & 0xFFF;
        let base = tep & !0xFFF;
        if !(0x40..=0x54).contains(&off) || (off - 0x40) % 4 != 0 {
            return;
        }
        if !(0x40006100..=0x4000611C).contains(&eep) {
            return;
        }
        let cap_ch = (off - 0x40) / 4;
        let gch = (eep - 0x40006100) / 4;
        let cfg = sys.p.read(sys, 0x40006510 + 4 * gch, 4);
        let psel = (cfg >> 8) & 0x3F;
        let (port, pin) = ((psel >> 5) as usize, (psel & 0x1F) as usize);
        if port >= 2 || pin >= 32 {
            return;
        }
        let (tau, anchor_at) = {
            let g = sys.p.gpio.borrow();
            (g.rc_tau[port][pin], g.rc_anchor_at[port][pin])
        };
        if tau == 0 {
            return;
        }
        let now = crate::system::instruction_count();
        let cross = anchor_at.wrapping_add((tau * 693) / 1000);
        if cross >= now {
            return;
        }
        let presc = sys.p.read(sys, base + 0x510, 4);
        let shift = presc.min(9) + 2;
        let delay_ticks = ((now - cross) >> shift) as u32;
        if delay_ticks == 0 {
            return;
        }
        let cc_addr = base + 0x540 + 4 * cap_ch;
        let cur = sys.p.read(sys, cc_addr, 4);
        sys.p.write(sys, cc_addr, 4, cur.saturating_sub(delay_ticks));
    }
}

/// Inside the PPI window? EEP/TEP pointing here are skipped (tick already
/// holds PPI's borrow; re-entering it would panic).
fn in_ppi(addr: u32) -> bool {
    (0x4001_F000..0x4002_0000).contains(&addr)
}

/// Resolve an endpoint address to a slot index for the tick fast path.
/// Only word-aligned, non-bit-band, non-PPI-window addresses mapped to
/// a registered slot qualify: for those, a direct slot
/// read/write at `addr - slot.start` is identical to the legacy
/// Peripherals::read/write path (which aligns, no-shifts at offset 0
/// for aligned addrs, and try-borrows). Everything else → `u16::MAX`
/// (legacy path at tick time).
fn resolve_slot(sys: &System, addr: u32) -> u16 {
    if addr == 0
        || addr % 4 != 0
        || in_ppi(addr)
        || (0x4200_0000..0x4400_0000).contains(&addr)
    {
        return u16::MAX;
    }
    sys.p.slot_index_for(addr).map_or(u16::MAX, |i| i as u16)
}

/// Direct slot read for a cached endpoint (0 on borrow contention,
/// matching Peripherals::read's try_borrow discipline).
fn fast_read(sys: &System, idx: u16, addr: u32) -> u32 {
    let slot = &sys.p.peripherals[idx as usize];
    match slot.peripheral.try_borrow_mut() {
        Ok(mut b) => b.read(sys, addr - slot.start),
        Err(_) => 0,
    }
}

/// Direct slot write for a cached endpoint (dropped on borrow
/// contention, matching Peripherals::write's try_borrow discipline).
fn fast_write(sys: &System, idx: u16, addr: u32, value: u32) {
    let slot = &sys.p.peripherals[idx as usize];
    if let Ok(mut b) = slot.peripheral.try_borrow_mut() {
        b.write(sys, addr - slot.start, value);
    }
}

impl Peripheral for Ppi {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any { self }
    fn tick(&mut self, sys: &System) {
        // Fast path: no configurable channel enabled — reset their edge
        // latches and skip the loop, but NEVER return here: fixed
        // channels 20-31 dispatch below on every tick (the S113
        // scheduler enables only fixed channels; an early return here
        // was the Lane G merge hazard that kept TIMER0 unstarted).
        // TIMER/RTC COMPARE pulse probe for one EEP (None for every
        // other endpoint kind): silicon PPI is pulse-triggered per
        // match on these; see the module doc for the bounded hybrid.
        let pulse_at = |eep: u32| -> Option<u64> {
            crate::peripherals::timer_nrf::compare_pulses_at(sys, eep)
                .or_else(|| crate::peripherals::rtc_nrf::compare_pulses_at(sys, eep))
        };
        if self.chen & 0x000F_FFFF == 0 {
            self.last = [false; 20];
            self.stuck = [0; 20];
            for ch in 0..20 {
                if self.eep[ch] != 0 {
                    if let Some(p) = pulse_at(self.eep[ch]) {
                        self.pulse_seen[ch] = p;
                    }
                }
            }
        } else {
        for ch in 0..20 {
            let (eep, tep) = (self.eep[ch], self.tep[ch]);
            let pulse = if eep != 0 && !in_ppi(eep) { pulse_at(eep) } else { None };
            let prev_pulse = self.pulse_seen[ch];
            if let Some(p) = pulse {
                self.pulse_seen[ch] = p;
            }
            if self.chen & (1 << ch) == 0 {
                self.last[ch] = false;
                self.stuck[ch] = 0;
                continue;
            }
            if eep == 0 || tep == 0 || in_ppi(eep) || in_ppi(tep) {
                continue;
            }
            let ev = if self.eep_slot[ch] != u16::MAX {
                fast_read(sys, self.eep_slot[ch], eep)
            } else {
                sys.p.read(sys, eep, 4)
            };
            let lvl = ev != 0;
            // Latch-edge fire (existing semantics), plus the bounded
            // stuck-latch pulse fire: latch continuously high across
            // >=4 ticks while new matches keep arriving means no
            // clearing handler exists (CODAL TIMER2->SAADC scan), so
            // fire coalesced once per tick like fixed channels do.
            let mut fire = lvl && !self.last[ch];
            if let Some(p) = pulse {
                if lvl {
                    self.stuck[ch] = self.stuck[ch].saturating_add(1);
                    if self.stuck[ch] >= 4 && p > prev_pulse {
                        fire = true;
                    }
                } else {
                    self.stuck[ch] = 0;
                }
            }
            if fire {
                self.fire_channel(sys, ch);
            }
            self.last[ch] = lvl;
        }
        }
        // Fixed channels 20-31 (hardwired EEP/TEP, PS table above).
        // Tracking advances every tick whether or not the channel is
        // enabled, so enabling a channel never replays a stale event.
        // Ascending order: ch30 CLEAR lands before ch31 START on the
        // same RTC compare pulse, as the SD scheduler intends.
        for (i, &(eep, tep)) in FIXED_CHANNELS.iter().enumerate() {
            let enabled = self.chen & (1u32 << (20 + i)) != 0;
            match i {
                0 | 1 | 2 => {
                    if let Some(p) = crate::peripherals::timer_nrf::compare_pulses_at(sys, eep) {
                        if enabled && p > self.fixed_pulse[i] {
                            sys.p.write(sys, tep, 4, 1);
                        }
                        self.fixed_pulse[i] = p;
                    }
                }
                8..=11 => {
                    if let Some(p) = crate::peripherals::rtc_nrf::compare_pulses_at(sys, eep) {
                        if enabled && p > self.fixed_pulse[i] {
                            sys.p.write(sys, tep, 4, 1);
                        }
                        self.fixed_pulse[i] = p;
                    }
                }
                _ => {
                    let lvl = sys.p.read(sys, eep, 4) != 0;
                    if enabled && lvl && !self.fixed_edge[i] {
                        sys.p.write(sys, tep, 4, 1);
                    }
                    self.fixed_edge[i] = lvl;
                }
            }
        }
    }
    fn read(&mut self, _sys: &System, offset: u32) -> u32 {
        match offset {
            0x500 => self.chen,
            0x510..=0x55C if ((offset - 0x510) % 8) == 0 => self.eep[((offset - 0x510) / 8) as usize],
            0x514..=0x560 if ((offset - 0x514) % 8) == 0 => self.tep[((offset - 0x514) / 8) as usize],
            0x800..=0x814 => self.chg[((offset - 0x800) >> 2) as usize],
            0x910..=0x98C if ((offset - 0x910) & 3) == 0 => {
                self.fork[((offset - 0x910) >> 2) as usize]
            }
            _ => 0,
        }
    }
    fn write(&mut self, sys: &System, offset: u32, value: u32) {
        match offset {
            // TASKS_CHG[n].EN/DIS: enable/disable every channel in group n.
            0x000..=0x02C if offset % 8 == 0 => {
                self.chen |= self.chg[(offset >> 3) as usize];
            }
            0x004..=0x02C if offset % 8 == 4 => {
                self.chen &= !self.chg[(offset >> 3) as usize];
            }
            // Full 32-bit bitmap: bits 0-19 configurable, 20-31 fixed
            // (PS) — the old 0xFFFFF mask dropped every fixed enable.
            0x500 => self.chen = value,
            0x504 => self.chen |= value,
            0x508 => self.chen &= !value,
            0x510..=0x55C if ((offset - 0x510) % 8) == 0 => {
                let ch = ((offset - 0x510) / 8) as usize;
                self.eep[ch] = value;
                self.eep_slot[ch] = resolve_slot(sys, value);
            }
            0x514..=0x560 if ((offset - 0x514) % 8) == 0 => {
                let ch = ((offset - 0x514) / 8) as usize;
                self.tep[ch] = value;
                self.tep_slot[ch] = resolve_slot(sys, value);
            }
            // Full 32-bit group mask: bits 20-31 may group-enable fixed
            // channels (PS); masking to 0xFFFFF would drop those enables.
            0x800..=0x814 => self.chg[((offset - 0x800) >> 2) as usize] = value,
            0x910..=0x98C if ((offset - 0x910) & 3) == 0 => {
                let ch = ((offset - 0x910) >> 2) as usize;
                self.fork[ch] = value;
                if ch < 20 {
                    self.fork_slot[ch] = resolve_slot(sys, value);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::test_dummy_system;
    #[test]
    fn chen_and_graph_recorded() {
        let sys = test_dummy_system();
        let mut p = Ppi::default();
        p.write(&sys, 0x510, 0x4000_8140); // CH0.EEP = TIMER0 COMPARE0
        p.write(&sys, 0x514, 0x4000_6000); // CH0.TEP = GPIOTE OUT0
        p.write(&sys, 0x504, 1); // CHENSET0
        assert_eq!(p.read(&sys, 0x500), 1);
        assert_eq!(p.read(&sys, 0x510), 0x4000_8140);
        assert_eq!(p.read(&sys, 0x514), 0x4000_6000, "TEP reads back");
        p.write(&sys, 0x508, 1);
        assert_eq!(p.read(&sys, 0x500), 0);
    }
    #[test]
    fn timer_compare_drives_gpiote_task() {
        use crate::system::{lock_boot, test_dummy_system};
        let _g = lock_boot();
        let sys = test_dummy_system();
        // GPIOTE CH0 = task mode on P0.21
        sys.p.write(&sys, 0x40006510, 4, (3) | (21 << 8));
        // TIMER0: CC0=2, START
        sys.p.write(&sys, 0x40008540, 4, 2);
        sys.p.write(&sys, 0x40008000, 4, 1);
        // PPI CH0: EEP=TIMER0 COMPARE0, TEP=GPIOTE OUT0, enable
        sys.p.write(&sys, 0x4001F510, 4, 0x40008140);
        sys.p.write(&sys, 0x4001F514, 4, 0x40006000);
        sys.p.write(&sys, 0x4001F504, 4, 1);
        assert!(!sys.p.gpio.borrow().read_output_pin(0, 21));
        crate::system::INSTRUCTION_COUNT.fetch_add(64, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        crate::system::INSTRUCTION_COUNT.fetch_add(64, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        assert!(sys.p.gpio.borrow().read_output_pin(0, 21), "PPI dispatched COMPARE->OUT");
    }
    #[test]
    fn timer_compare_stuck_latch_pulse_fires_repeatedly() {
        // Bounded stuck-latch pulse extension (module doc): a TIMER
        // COMPARE channel whose firmware never clears EVENTS_COMPARE
        // (CODAL TIMER2->SAADC SAMPLE scan; pin-switch analog hang)
        // must keep firing per match on silicon. The latch-edge fire
        // lands first; once the latch has stayed high across >=4 ticks
        // with new matches arriving, dispatch repeats coalesced per
        // tick. SAADC SAMPLE staging proves >=2 dispatches.
        use crate::system::{lock_boot, test_dummy_system};
        let _g = lock_boot();
        let sys = test_dummy_system();
        sys.p.write(&sys, 0x4000762C, 4, 0x20002000);
        sys.p.write(&sys, 0x40007630, 4, 1);
        sys.p.write(&sys, 0x40007500, 4, 1);
        sys.p.write(&sys, 0x40007000, 4, 1);
        sys.p.write(&sys, 0x40008540, 4, 2); // TIMER0 CC0=2
        sys.p.write(&sys, 0x40008200, 4, 1 << 0); // COMPARE0_CLEAR short
        sys.p.write(&sys, 0x40008000, 4, 1); // START
        sys.p.write(&sys, 0x4001F510, 4, 0x40008140); // CH0 EEP=TIMER0 COMPARE0
        sys.p.write(&sys, 0x4001F514, 4, 0x40007004); // TEP=SAADC SAMPLE
        sys.p.write(&sys, 0x4001F504, 4, 1);
        let mut takes = 0;
        for _ in 0..8 {
            crate::system::INSTRUCTION_COUNT.fetch_add(2000, std::sync::atomic::Ordering::Relaxed);
            sys.tick();
            if let Some((_ptr, amt)) = crate::peripherals::saadc_nrf::take_result(&sys) {
                crate::peripherals::saadc_nrf::complete_result(&sys, amt);
                takes += 1;
            }
        }
        assert!(takes >= 2, "stuck-latch pulse extension re-fires SAMPLE, takes={takes}");
        assert_eq!(sys.p.read(&sys, 0x40008140, 4), 1, "event latch stays set throughout");
    }
    #[test]
    fn chen_zero_fast_path_resets_edge_latch() {
        // Lane H fast path: chen==0 shortcut must still reset every
        // channel's edge latch (the disabled-branch semantics), so a
        // channel re-enabled while its event stays latched fires
        // again. Also exercises the cached-slot endpoint reads.
        use crate::system::{lock_boot, test_dummy_system};
        let _g = lock_boot();
        let sys = test_dummy_system();
        sys.p.write(&sys, 0x40006510, 4, (3) | (21 << 8)); // GPIOTE CH0 task P0.21
        sys.p.write(&sys, 0x40008540, 4, 2); // TIMER0 CC0=2
        sys.p.write(&sys, 0x40008000, 4, 1); // START
        sys.p.write(&sys, 0x4001F510, 4, 0x40008140); // CH0 EEP=TIMER0 COMPARE0
        sys.p.write(&sys, 0x4001F514, 4, 0x40006000); // CH0 TEP=GPIOTE OUT0
        sys.p.write(&sys, 0x4001F504, 4, 1); // CHENSET0
        for _ in 0..2 {
            crate::system::INSTRUCTION_COUNT.fetch_add(64, std::sync::atomic::Ordering::Relaxed);
            sys.tick();
        }
        assert!(sys.p.gpio.borrow().read_output_pin(0, 21), "first edge fired TEP");
        sys.p.write(&sys, 0x40006510, 4, (3) | (21 << 8));
        sys.p.write(&sys, 0x40006060, 4, 1); // TASKS_CLR0: pin low again
        assert!(!sys.p.gpio.borrow().read_output_pin(0, 21));
        // Disable ALL channels, tick (fast path), event latch still set.
        sys.p.write(&sys, 0x4001F508, 4, 1); // CHENCLR0
        assert_eq!(sys.p.read(&sys, 0x40008140, 4), 1, "event still latched");
        sys.tick();
        // Re-enable: edge latch was reset => fires again on next tick.
        sys.p.write(&sys, 0x4001F504, 4, 1);
        sys.tick();
        assert!(sys.p.gpio.borrow().read_output_pin(0, 21), "re-enable after chen==0 tick refires");
    }
    #[test]
    fn group_enable_disable() {
        let sys = test_dummy_system();
        let mut p = Ppi::default();
        p.write(&sys, 0x800, 0b101); // CHG0 = CH0 + CH2
        assert_eq!(p.read(&sys, 0x800), 0b101);
        p.write(&sys, 0x000, 1); // TASKS_CHG0.EN
        assert_eq!(p.read(&sys, 0x500), 0b101, "group enabled");
        p.write(&sys, 0x004, 1); // TASKS_CHG0.DIS
        assert_eq!(p.read(&sys, 0x500), 0, "group disabled");
    }
    #[test]
    fn fork_fires_second_task() {
        // FORK[n].TEP (SVD 0x910+4n) fires alongside CH[n].TEP when the
        // channel triggers; FORK[20..31] never fire (only 20 channels).
        use crate::system::{lock_boot, test_dummy_system};
        let _g = lock_boot();
        let sys = test_dummy_system();
        // GPIOTE CH0 = task mode on P0.21, CH1 = task mode on P0.22.
        sys.p.write(&sys, 0x40006510, 4, (3) | (21 << 8));
        sys.p.write(&sys, 0x40006514, 4, (3) | (22 << 8));
        sys.p.write(&sys, 0x40008540, 4, 2); // TIMER0 CC0=2
        sys.p.write(&sys, 0x40008000, 4, 1); // START
        sys.p.write(&sys, 0x4001F510, 4, 0x40008140); // CH0.EEP
        sys.p.write(&sys, 0x4001F514, 4, 0x40006000); // CH0.TEP = OUT0
        sys.p.write(&sys, 0x4001F910, 4, 0x40006034); // FORK0.TEP = SET1
        assert_eq!(sys.p.read(&sys, 0x4001F910, 4), 0x40006034, "FORK0 reads back");
        sys.p.write(&sys, 0x4001F504, 4, 1); // CHENSET0
        crate::system::INSTRUCTION_COUNT.fetch_add(64, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        crate::system::INSTRUCTION_COUNT.fetch_add(64, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        assert!(sys.p.gpio.borrow().read_output_pin(0, 21), "TEP drove OUT0");
        assert!(sys.p.gpio.borrow().read_output_pin(0, 22), "FORK drove SET1");
        // Unprogrammed FORK reads 0.
        assert_eq!(sys.p.read(&sys, 0x4001F914, 4), 0, "FORK1 reset 0");
    }
    #[test]
    fn fixed_ch31_rtc_cmp0_pulse_starts_timer0() {
        // PS fixed channels 30/31: RTC0 EVENTS_COMPARE[0] -> TIMER0
        // TASKS_CLEAR / TASKS_START. This is the S113 scheduler tick:
        // SD arms RTC CC0 (INTENCLR, latch never cleared by its
        // handler) and relies on the per-match pulse — measured
        // Lane G: TIMER0 configured, never started, no grant landed.
        use crate::system::{lock_boot, test_dummy_system};
        let _g = lock_boot();
        let sys = test_dummy_system();
        let adv = |n: u64, ticks: usize, sys: &std::rc::Rc<crate::system::System>| {
            for _ in 0..ticks {
                crate::system::INSTRUCTION_COUNT.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                sys.tick();
            }
        };
        // TIMER0 stopped, far CC0 so no compare interferes.
        sys.p.write(&sys, 0x40008508, 4, 3); // BITMODE 32
        sys.p.write(&sys, 0x40008510, 4, 0); // PRESC 0
        sys.p.write(&sys, 0x40008540, 4, 0xFFFF_FFF0); // CC0 far
        // RTC0 presc 0, CC0=2, interrupts intentionally OFF (SD arm).
        sys.p.write(&sys, 0x4000B508, 4, 0);
        sys.p.write(&sys, 0x4000B540, 4, 2);
        sys.p.write(&sys, 0x4000B000, 4, 1); // START
        // Enable fixed ch30+31 only.
        sys.p.write(&sys, 0x4001F504, 4, 0xC000_0000);
        assert_eq!(sys.p.read(&sys, 0x4001F500, 4), 0xC000_0000, "CHEN keeps fixed bits");
        adv(4000, 2, &sys); // ~2 LF ticks: CC0 match pulse -> START
        assert_eq!(sys.p.read(&sys, 0x4000B140, 4), 1, "CMP0 latch set (and never cleared below)");
        adv(4000, 2, &sys);
        sys.p.write(&sys, 0x40008040, 4, 1); // CAPTURE[0]
        let c1 = sys.p.read(&sys, 0x40008540, 4);
        assert!(c1 > 0, "TIMER0 running after fixed START, capture={c1}");
        // Stop TIMER0 by hand; a SECOND RTC pulse (latch still set)
        // must restart it — pulse dispatch, not latch edge.
        sys.p.write(&sys, 0x40008004, 4, 1); // STOP
        let cnt = sys.p.read(&sys, 0x4000B504, 4);
        sys.p.write(&sys, 0x4000B540, 4, cnt.wrapping_add(3));
        adv(8000, 2, &sys);
        adv(4000, 2, &sys);
        sys.p.write(&sys, 0x40008040, 4, 1);
        let c2 = sys.p.read(&sys, 0x40008540, 4);
        assert!(c2 > 0, "TIMER0 restarted by 2nd fixed pulse, capture={c2}");
        assert_eq!(sys.p.read(&sys, 0x4000B140, 4), 1, "latch still set throughout: pulse, not edge");
        // Negative control (fresh system): fixed ch31 disabled -> no start.
        let sys2 = test_dummy_system();
        sys2.p.write(&sys2, 0x40008508, 4, 3);
        sys2.p.write(&sys2, 0x40008510, 4, 0);
        sys2.p.write(&sys2, 0x40008540, 4, 0xFFFF_FFF0);
        sys2.p.write(&sys2, 0x4000B508, 4, 0);
        sys2.p.write(&sys2, 0x4000B540, 4, 2);
        sys2.p.write(&sys2, 0x4000B000, 4, 1);
        adv(8000, 3, &sys2);
        sys2.p.write(&sys2, 0x40008040, 4, 1);
        assert_eq!(sys2.p.read(&sys2, 0x40008540, 4), 0, "disabled fixed ch31 never starts TIMER0");
    }
    #[test]
    fn fixed_ch20_timer_cmp0_txen() {
        // PS fixed ch20: TIMER0 EV_COMPARE[0] -> RADIO TASKS_TXEN.
        use crate::system::{lock_boot, test_dummy_system};
        let _g = lock_boot();
        let sys = test_dummy_system();
        sys.p.write(&sys, 0x40001510, 4, 3); // RADIO MODE BLE 1M
        sys.p.write(&sys, 0x40001504, 4, 0x2000_1000); // PACKETPTR
        sys.p.write(&sys, 0x40008508, 4, 3); // TIMER BITMODE 32
        sys.p.write(&sys, 0x40008510, 4, 0); // PRESC 0
        sys.p.write(&sys, 0x40008540, 4, 2); // TIMER CC0=2
        sys.p.write(&sys, 0x40008000, 4, 1); // TIMER START (direct, fixture)
        sys.p.write(&sys, 0x4001F504, 4, 1 << 20); // CHENSET fixed 20
        for _ in 0..3 {
            crate::system::INSTRUCTION_COUNT.fetch_add(64, std::sync::atomic::Ordering::Relaxed);
            sys.tick();
        }
        assert_eq!(sys.p.read(&sys, 0x40001550, 4), 10, "STATE TxIdle: fixed ch20 fired RADIO TXEN");
        assert_eq!(sys.p.read(&sys, 0x40001100, 4), 1, "EVENTS_READY after TXEN ramp");
    }
}
