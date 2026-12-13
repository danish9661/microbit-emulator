use crate::system::{System, instruction_count};
use super::Peripheral;

/// RTC0 0x4000B000 / RTC1 0x40011000 / RTC2 0x40024000
/// (IRQs 11/17/36 per nrf52833.svd).
/// Offsets: TASKS_START 0x000, TASKS_STOP 0x004, TASKS_CLEAR 0x008,
/// TASKS_TRIGOVRFLW 0x00C (sets COUNTER to 0xFFFFF0, overflow soon
/// after), EVENTS_TICK 0x100, EVENTS_OVRFLW 0x104,
/// EVENTS_COMPARE[n] 0x140+n*4, INTENSET 0x304 (TICK 0, OVRFLW 1,
/// COMPAREn 16-19) / CLR 0x308, EVTEN 0x340 / SET 0x344 / CLR 0x348
/// (event routing to PPI: stored — the PPI dispatch polls the event
/// registers directly, so routing needs no extra machinery),
/// COUNTER 0x504, PRESCALER 0x508, CC[n] 0x540+n*4. 32768 Hz LFCLK:
/// counter += elapsed/1953/(presc+1).
pub struct RtcNrf {
    irq: i32,
    running: bool,
    counter: u32, // 24-bit
    prescaler: u32,
    cc: [u32; 4],
    ev_tick: bool,
    ev_ovrflw: bool,
    ev_compare: [bool; 4],
    intenset: u32,
    evten: u32,
    last_tick: u64,
    frac: u64,
    /// Per-CC compare-match pulse counter (PPI fixed channels 28-31
    /// are pulsed per RTC0 COMPARE0 match on silicon, independent of
    /// the EVENTS_COMPARE latch staying set until SW clears it — the
    /// S113 scheduler arms CC0 with INTENCLR, so its handler never
    /// clears the latch and a level-edge consumer would fire once
    /// ever; measured Lane G: EV_CMP0 latched=1 all boot).
    cmp_pulses: [u64; 4],
}

impl RtcNrf {
    pub fn new(name: &str) -> Option<Box<dyn Peripheral>> {
        let irq = match name {
            "RTC0" => 11,
            "RTC1" => 17,
            "RTC2" => 36,
            _ => return None,
        };
        Some(Box::new(Self {
            irq, running: false, counter: 0, prescaler: 0, cc: [0; 4],
            ev_tick: false, ev_ovrflw: false, ev_compare: [false; 4],
            intenset: 0, evten: 0, last_tick: instruction_count(), frac: 0,
            cmp_pulses: [0; 4],
        }))
    }
    fn advance(&mut self, sys: &System) {
        let now = instruction_count();
        let elapsed = now.wrapping_sub(self.last_tick);
        self.last_tick = now;
        if !self.running || elapsed == 0 { return; }
        // Exact LF rate: 64 MHz / 32768 Hz = 15625/8 = 1953.125 core ticks
        // per LF tick (pace gate: the old integer 1953 ran the RTC
        // 0.0064% fast forever). Accumulate in 1/8-core-tick units:
        // acc8 = frac + elapsed*8, one counter step per 15625*(presc+1).
        let denom = 15625u64 * (self.prescaler as u64 + 1);
        let total = self.frac.wrapping_add(elapsed.wrapping_mul(8));
        let mut remaining = total / denom;
        self.frac = total % denom;
        if remaining == 0 { return; }
        self.ev_tick = true;
        // Segment advance (pace gate): the old per-tick loop capped at
        // 100k LF steps per call and silently DROPPED the excess when a
        // host ticked coarsely (e.g. one tick_n for a multi-second
        // sleep), so the counter fell permanently behind virtual time.
        // Jump segment-to-segment (next COMPARE match / counter wrap)
        // instead: O(matches) for any elapsed, nothing dropped.
        const M: u64 = 1 << 24;
        while remaining > 0 {
            let counter = self.counter as u64;
            let mut dmin = M;
            let mut dists = [M; 4];
            for i in 0..4 {
                let c = (self.cc[i] & 0xFF_FFFF) as u64;
                let mut d = (c + M - counter) % M;
                if d == 0 { d = M; } // counter increments before compare
                dists[i] = d;
                if d < dmin { dmin = d; }
            }
            let dwrap = M - counter; // steps until counter wraps to 0
            let dseg = dmin.min(dwrap).min(remaining);
            self.counter = ((counter + dseg) & 0xFF_FFFF) as u32;
            remaining -= dseg;
            if dseg == dmin {
                // landed exactly on a compare value (segment not cut short
                // by the remaining count or by a counter wrap)
                for i in 0..4 {
                    if dists[i] == dseg {
                        self.ev_compare[i] = true;
                        self.cmp_pulses[i] += 1;
                        if self.intenset & (1 << (16 + i)) != 0 {
                            sys.p.nvic.borrow_mut().set_intr_pending(self.irq);
                        }
                    }
                }
            }
            if self.counter == 0 && dseg == dwrap {
                self.ev_ovrflw = true;
                if self.intenset & (1 << 1) != 0 {
                    sys.p.nvic.borrow_mut().set_intr_pending(self.irq);
                }
            }
        }
        if self.intenset & 1 != 0 {
            sys.p.nvic.borrow_mut().set_intr_pending(self.irq);
        }
    }
}

/// Compare-match pulse count for an RTC EVENTS_COMPARE[n] address
/// (PPI fixed-channel endpoint decode). try_borrow_mut (P108 family:
/// PPI tick holds the PPI borrow while probing RTCs; drop on contention).
pub fn compare_pulses_at(sys: &System, eep: u32) -> Option<u64> {
    let base = eep & !0xFFF;
    let offset = eep - base;
    if !(0x140..=0x14C).contains(&offset) || (offset - 0x140) % 4 != 0 {
        return None;
    }
    let idx = ((offset - 0x140) >> 2) as usize;
    for slot in &sys.p.peripherals {
        if slot.start == base {
            let mut b = slot.peripheral.try_borrow_mut().ok()?;
            return b.as_any_mut().downcast_mut::<RtcNrf>().map(|r| r.cmp_pulses[idx]);
        }
    }
    None
}

impl Peripheral for RtcNrf {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any { self }
    fn read(&mut self, sys: &System, offset: u32) -> u32 {
        self.advance(sys);
        match offset {
            0x100 => self.ev_tick as u32,
            0x104 => self.ev_ovrflw as u32,
            0x140..=0x14C => self.ev_compare[((offset - 0x140) >> 2) as usize] as u32,
            0x304 => self.intenset,
            // INTENCLR/EVTENCLR read back the enable state (Nordic PS:
            // the CLR registers mirror the same bits). SD's RTC handler
            // tests COMPARE enables via INTENCLR readback; returning 0
            // there made it skip clock-tick handling forever (measured
            // Lane C: CP stuck in SD idle, CMP1_EVT never cleared).
            0x308 => self.intenset,
            0x340 => self.evten,
            0x348 => self.evten,
            0x504 => self.counter,
            0x508 => self.prescaler,
            0x540..=0x54C => self.cc[((offset - 0x540) >> 2) as usize],
            _ => 0,
        }
    }
    fn write(&mut self, sys: &System, offset: u32, value: u32) {
        self.advance(sys);
        match offset {
            0x000 => { self.running = true; self.last_tick = instruction_count(); }
            0x004 => self.running = false,
            0x008 => { self.counter = 0; self.frac = 0; } // CLEAR (SVD 0x008)
            0x00C => { self.counter = 0xFFFFF0; self.frac = 0; } // TRIGOVRFLW
            0x100 => if value == 0 { self.ev_tick = false; }
            0x104 => if value == 0 { self.ev_ovrflw = false; }
            0x140..=0x14C => if value == 0 { self.ev_compare[((offset - 0x140) >> 2) as usize] = false; }
            0x304 => self.intenset |= value & 0xF_0003, // TICK 0, OVRFLW 1, COMPAREn 16-19
            0x308 => self.intenset &= !value,
            0x340 => self.evten = value & 0xF_0003, // event routing to PPI
            0x344 => self.evten |= value & 0xF_0003,
            0x348 => self.evten &= !value,
            0x508 => self.prescaler = value & 0xFFF,
            0x540..=0x54C => self.cc[((offset - 0x540) >> 2) as usize] = value & 0xFF_FFFF,
            _ => {}
        }
    }
    fn tick(&mut self, sys: &System) { self.advance(sys); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::{lock_boot, test_dummy_system};
    #[test]
    fn tick_sets_event() {
        // INSTRUCTION_COUNT is process-global (shared virtual clock):
        // hold BOOT_LOCK so a parallel test's clock steps cannot add
        // extra LF ticks mid-test (P108-family flake: exact-4000
        // elapsed reads as 4+ ticks when a neighbor pads the window).
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut r = RtcNrf::new("RTC0").unwrap();
        r.write(&sys, 0x508, 0);
        r.write(&sys, 0x000, 1);
        crate::system::INSTRUCTION_COUNT.fetch_add(4000, std::sync::atomic::Ordering::Relaxed);
        r.tick(&sys);
        assert_eq!(r.read(&sys, 0x100), 1, "TICK set");
        assert!(r.read(&sys, 0x504) >= 1, "counter advanced");
    }
    #[test]
    fn intenclr_reads_back_enable_state() {
        // INTENCLR (0x308) / EVTENCLR (0x348) read as the current
        // enable bits on silicon. SD's RTC handler branches on the
        // INTENCLR readback to decide COMPARE handling (measured
        // Lane C: returning 0 there wedged CP in SD idle forever).
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut r = RtcNrf::new("RTC0").unwrap();
        r.write(&sys, 0x304, (1 << 17) | (1 << 16)); // INTENSET COMPARE0+1
        assert_eq!(r.read(&sys, 0x304), 0x30000, "INTENSET readback");
        assert_eq!(r.read(&sys, 0x308), 0x30000, "INTENCLR readback mirrors state");
        r.write(&sys, 0x308, 1 << 17); // INTENCLR COMPARE1
        assert_eq!(r.read(&sys, 0x308), 0x10000, "CLR write drops the bit");
        r.write(&sys, 0x344, 1 << 16); // EVTENSET COMPARE0
        assert_eq!(r.read(&sys, 0x348), 0x10000, "EVTENCLR readback mirrors state");
    }

    #[test]
    fn compare_match_fires_irq_and_ovrflw_wraps() {
        // COMPARE path: CC0=2, INTEN COMPARE0 (bit 16), ISER IRQ 11.
        // Same BOOT_LOCK discipline as tick_sets_event above.
        let _g = lock_boot();
        let sys = test_dummy_system();
        sys.p.write(&sys, 0xE000E100, 4, 1 << 11);
        let mut r = RtcNrf::new("RTC0").unwrap();
        r.write(&sys, 0x508, 0); // prescaler 0: 1953 instr per LF tick
        r.write(&sys, 0x540, 2); // CC0
        r.write(&sys, 0x304, 1 << 16); // INTENSET COMPARE0
        r.write(&sys, 0x000, 1); // START
        crate::system::INSTRUCTION_COUNT.fetch_add(4000, std::sync::atomic::Ordering::Relaxed);
        r.tick(&sys);
        assert_eq!(r.read(&sys, 0x504), 2, "counter reached CC0");
        assert_eq!(r.read(&sys, 0x140), 1, "COMPARE0 event");
        assert_eq!(r.read(&sys, 0x144), 0, "COMPARE1 untouched");
        assert!(sys.p.nvic.borrow().has_pending(), "COMPARE0 IRQ 11 pends");
        r.write(&sys, 0x140, 0);
        assert_eq!(r.read(&sys, 0x140), 0, "clear by write-0");
        // OVRFLW path: 24-bit wrap sets event + IRQ (bit 1). Park the
        // counter at the top (same-module access) — a natural run-up
        // would need 2^24 LF ticks of global INSTRUCTION_COUNT.
        let sys2 = test_dummy_system();
        sys2.p.write(&sys2, 0xE000E100, 4, 1 << 17);
        let mut r2box = RtcNrf::new("RTC1").unwrap();
        let r2 = r2box.as_any_mut().downcast_mut::<RtcNrf>().unwrap();
        r2.write(&sys2, 0x508, 0);
        r2.write(&sys2, 0x304, 1 << 1); // INTENSET OVRFLW
        r2.counter = 0xFF_FFFF;
        r2.running = true;
        r2.last_tick = crate::system::instruction_count();
        // Exact LF boundary: 8 LF ticks = 15625 core ticks, so 1954 core
        // ticks is the first whole-LF step from a zero fraction.
        crate::system::INSTRUCTION_COUNT.fetch_add(1954, std::sync::atomic::Ordering::Relaxed);
        r2.tick(&sys2);
        assert_eq!(r2.read(&sys2, 0x504), 0, "counter wrapped");
        assert_eq!(r2.read(&sys2, 0x104), 1, "OVRFLW event");
        assert!(sys2.p.nvic.borrow().has_pending(), "OVRFLW IRQ 17 pends");
    }
    #[test]
    fn exact_lf_rate_and_coarse_advance_no_loss() {
        // Pace gate: 1 s of core time at prescaler 0 is EXACTLY 32768 LF
        // ticks (64e6/32768), not 64e6/1953=32770 (old integer divisor);
        // and a single coarse advance past the old 100k-step cap (4 s =
        // 131072 LF ticks in one call) must lose nothing.
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut r = RtcNrf::new("RTC0").unwrap();
        r.write(&sys, 0x508, 0);
        r.write(&sys, 0x000, 1);
        crate::system::INSTRUCTION_COUNT.fetch_add(64_000_000, std::sync::atomic::Ordering::Relaxed);
        r.tick(&sys);
        assert_eq!(r.read(&sys, 0x504), 32768, "1s == exactly 32768 LF ticks");
        // Fraction carry across calls: 1953 core ticks is 0.999936 LF —
        // no step yet; the next single core tick completes the LF tick.
        let mut r2 = RtcNrf::new("RTC0").unwrap();
        r2.write(&sys, 0x508, 0);
        r2.write(&sys, 0x000, 1);
        crate::system::INSTRUCTION_COUNT.fetch_add(1953, std::sync::atomic::Ordering::Relaxed);
        r2.tick(&sys);
        assert_eq!(r2.read(&sys, 0x504), 0, "1953 core ticks < 1 LF tick");
        crate::system::INSTRUCTION_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        r2.tick(&sys);
        assert_eq!(r2.read(&sys, 0x504), 1, "carry completes the LF tick");
        // Coarse single advance: 4 s in one call (old cap dropped 31072).
        let mut r3 = RtcNrf::new("RTC0").unwrap();
        r3.write(&sys, 0x508, 0);
        r3.write(&sys, 0x000, 1);
        crate::system::INSTRUCTION_COUNT.fetch_add(4 * 64_000_000, std::sync::atomic::Ordering::Relaxed);
        r3.tick(&sys);
        assert_eq!(r3.read(&sys, 0x504), 131072, "4s coarse advance loses nothing");
    }
    #[test]
    fn trigovrflw_and_evten_routing() {
        // TRIGOVRFLW (0x00C) parks COUNTER at 0xFFFFF0 so overflow lands
        // 16 LF ticks later; EVTEN/SET/CLR store the PPI routing word.
        let _g = lock_boot();
        let sys = test_dummy_system();
        sys.p.write(&sys, 0xE000E100, 4, 1 << 11); // NVIC ISER IRQ 11
        sys.p.write(&sys, 0x4000B508, 4, 0); // prescaler 0
        sys.p.write(&sys, 0x4000B304, 4, 1 << 1); // INTENSET OVRFLW
        sys.p.write(&sys, 0x4000B344, 4, (1 << 1) | (1 << 16)); // EVTENSET OVRFLW+COMPARE0
        assert_eq!(sys.p.read(&sys, 0x4000B340, 4) & 0xF_0003, (1 << 1) | (1 << 16), "EVTEN routes");
        sys.p.write(&sys, 0x4000B348, 4, 1 << 16); // EVTENCLR COMPARE0
        assert_eq!(sys.p.read(&sys, 0x4000B340, 4) & 0xF_0003, 1 << 1, "EVTENCLR clears");
        sys.p.write(&sys, 0x4000B000, 4, 1); // START
        sys.p.write(&sys, 0x4000B00C, 4, 1); // TRIGOVRFLW
        assert_eq!(sys.p.read(&sys, 0x4000B504, 4), 0xFFFFF0, "parked near top");
        crate::system::INSTRUCTION_COUNT.fetch_add(16 * 1953 + 8, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        assert_eq!(sys.p.read(&sys, 0x4000B504, 4), 0, "overflowed to 0");
        assert_eq!(sys.p.read(&sys, 0x4000B104, 4), 1, "OVRFLW event");
        assert!(sys.p.nvic.borrow().has_pending(), "OVRFLW IRQ 11 pends");
        // CLEAR (0x008) still zeroes the counter (not the TRIGOVRFLW word).
        sys.p.write(&sys, 0x4000B008, 4, 1); // CLEAR
        assert_eq!(sys.p.read(&sys, 0x4000B504, 4), 0, "CLEAR zeroes");
        // 2nd run: fresh instance, no leak.
        let r2 = RtcNrf::new("RTC0").unwrap();
        let _ = r2;
    }
}
