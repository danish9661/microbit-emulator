use crate::system::{System, instruction_count};
use super::Peripheral;

/// SAADC @ 0x40007000 (IRQ 7). Task/event handshake + RESULT EASYDMA:
/// TASKS_START 0x000, TASKS_SAMPLE 0x004, TASKS_STOP 0x008,
/// TASKS_CALIBRATEOFFSET 0x00C, EVENTS_STARTED 0x100, EVENTS_END 0x104,
/// EVENTS_DONE 0x108, EVENTS_RESULTDONE 0x10C, EVENTS_CALIBRATEDONE 0x110,
/// EVENTS_STOPPED 0x114, EVENTS_CH[n].LIMITH 0x118+8n / LIMITL 0x11C+8n
/// (n=0..7), INTEN 0x300 / SET 0x304 (STARTED 0, END 1, DONE 2, RESULTDONE 3,
/// CALIBRATEDONE 4, STOPPED 5, CHnLIMITH 6+2n, CHnLIMITL 7+2n) / CLR 0x308,
/// STATUS 0x400 (conversion busy latch: START sets, STOP/completion clears),
/// ENABLE 0x500, CH[n].PSELP 0x510+16n / PSELN 0x514+16n / CONFIG 0x518+16n
/// / LIMIT 0x51C+16n (LOW[15:0], HIGH[31:16], signed), RESOLUTION 0x5F0,
/// OVERSAMPLE 0x5F4, SAMPLERATE 0x5F8, RESULT.PTR 0x62C, RESULT.MAXCNT 0x630,
/// RESULT.AMOUNT 0x634.
/// DMA rule: SAMPLE with RESULT.MAXCNT>0 stages a driver transfer
/// (take_result -> RAM write -> complete_result); MAXCNT==0 completes at
/// once (polling timing preserved). Conversion itself runs driver-side
/// (the model has no analog handle); the driver reports each result via
/// saadc_check_limits(), which evaluates CH LIMIT windows (signed 16-bit,
/// like the 12-bit result domain) and raises LIMITH/LIMITL + IRQ.
pub struct Saadc {
    enabled: bool,
    ev_started: bool,
    ev_end: bool,
    ev_done: bool,
    ev_resultdone: bool,
    ev_cal: bool,
    ev_stopped: bool,
    ev_limith: [bool; 8],
    ev_limitl: [bool; 8],
    intenset: u32,
    /// Conversion busy latch for STATUS (SVD 0x400): set by SAMPLE
    /// (a conversion is actually running), cleared by STOP or by the
    /// RESULT completion. START alone only enables the SAADC — silicon
    /// BUSY reads "converting", and CODAL's ADC disable path spins on
    /// STATUS==0 before STOP: with busy set by START, an END handler
    /// re-STARTing the next scan closed the not-busy window entirely
    /// and the disable spin deadlocked (pin-switch hang).
    busy: bool,
    /// Earliest INSTRUCTION_COUNT at which STATUS reads busy for the
    /// current staged conversion: SAMPLE + one silicon sample window
    /// (TACQ+TCCONV = SAMPLE_COST_CYCLES). Silicon BUSY asserts when
    /// the first conversion actually runs, not at the task write; the
    /// acquisition window after each SAMPLE (and after a completion's
    /// re-trigger) is a real BUSY==0 interval the disable spin can
    /// observe even if a stray PPI SAMPLE lands first. Without the
    /// delay, a completion immediately followed by a re-SAMPLE task
    /// (PPI TIMER mode) re-asserts BUSY before the spinning thread
    /// executes another STATUS read, closing the window entirely.
    busy_at: u64,
    ch_pselp: [u32; 8],
    ch_pseln: [u32; 8],
    ch_config: [u32; 8],
    /// Host-settable analog source, in raw 12-bit result counts. The JS
    /// driver owns the analog world (volts → counts); this is the count
    /// latch each *configured* channel samples on START/SAMPLE, and what
    /// the per-channel RESULT registers read until the next conversion.
    analog_count: [u16; 8],
    /// CH[n].RESULT @ 0x610+4n (single-sample conversion latch). Unlike
    /// the RESULT EasyDMA window (PTR/MAXCNT at 0x62C+), this register is
    /// what CODAL's blocking `AnalogIn::read()` consumes — MicroPython's
    /// `pin0.read_analog()` reads RESULT[0] (and RESULT[1]) directly, so
    /// the fixed-bin DMA path alone can never feed it.
    ch_result: [u16; 8],
    ch_limlo: [i16; 8],
    ch_limhi: [i16; 8],
    resolution: u32,
    oversample: u32,
    samplerate: u32,
    res_ptr: u32,
    res_maxcnt: u32,
    res_amount: u32,
    res_pending: bool,
    /// Earliest virtual time (INSTRUCTION_COUNT) at which a staged RESULT
    /// transfer may be taken. Silicon converts in real time (TACQ ~10us +
    /// TCCONV ~2us per sample at 64MHz ~= 768 core cycles); an instantly
    /// completing model inverts init order — firmware registers its SAADC
    /// driver (ISR vector/queue) AFTER starting the first conversion, so a
    /// zero-time END fires the ISR before registration and the batch is
    /// orphaned (MakeCode init wedged with exactly one 256-sample batch;
    /// delaying completion past registration boots to user code). Staging
    /// the offer only after the conversion would really finish restores
    /// silicon order deterministically.
    res_ready_at: u64,
}

/// Silicon conversion cost per sample, in core cycles: TACQ (ACQTIME reset
/// 10us = 640 cy) + TCCONV (~2us = 128 cy). A MAXCNT-sample transfer takes
/// MAXCNT * this long; the 256-sample batches CODAL streams hit ~196k steps
/// (~3ms), matching silicon and dwarfing init-registration windows.
const SAMPLE_COST_CYCLES: u64 = 768;

impl Default for Saadc {
    fn default() -> Self {
        Self { enabled: false, ev_started: false, ev_end: false,
               ev_done: false, ev_resultdone: false, ev_cal: false,
               ev_stopped: false, ev_limith: [false; 8], ev_limitl: [false; 8],
               intenset: 0, busy: false, busy_at: 0, ch_pselp: [0xFFFFFFFF; 8], ch_pseln: [0xFFFFFFFF; 8],
               ch_config: [0; 8], ch_limlo: [0; 8], ch_limhi: [0; 8],
               analog_count: [0; 8], ch_result: [0; 8],
               resolution: 1, oversample: 0, samplerate: 0,
               res_ptr: 0, res_maxcnt: 0, res_amount: 0, res_pending: false,
               res_ready_at: 0 }
    }
}

impl Saadc {
    pub fn new(name: &str) -> Option<Box<dyn Peripheral>> {
        if name == "SAADC" { Some(Box::new(Self::default())) } else { None }
    }
    fn fire(&self, sys: &System, bit: u32) {
        if self.intenset & bit != 0 {
            sys.p.nvic.borrow_mut().set_intr_pending(7);
        }
    }
    /// Fire one conversion for every channel whose PSELP is programmed
    /// (0xFFFF = disconnected, the nRF reset value). The host-supplied
    /// count becomes that channel's single-sample RESULT latch; channels
    /// left disconnected keep their previous result, like silicon.
    fn latch_channel_results(&mut self) {
        for n in 0..8 {
            if self.ch_pselp[n] != 0xFFFF_FFFF {
                self.ch_result[n] = self.analog_count[n];
            }
        }
    }
}

impl Peripheral for Saadc {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any { self }
    fn read(&mut self, _sys: &System, offset: u32) -> u32 {
        match offset {
            0x100 => self.ev_started as u32,
            0x104 => self.ev_end as u32,
            0x108 => self.ev_done as u32,
            0x10C => self.ev_resultdone as u32,
            0x110 => self.ev_cal as u32,
            0x114 => self.ev_stopped as u32,
            0x118..=0x154 => {
                let n = ((offset - 0x118) >> 3) as usize;
                if n < 8 {
                    if (offset - 0x118) & 4 == 0 {
                        self.ev_limith[n] as u32
                    } else {
                        self.ev_limitl[n] as u32
                    }
                } else {
                    0
                }
            }
            0x304 => self.intenset,
            0x300 => self.intenset, // INTEN reads the enable word
            0x400 => (self.busy && instruction_count() >= self.busy_at) as u32, // STATUS: converting (after first TACQ+TCCONV of the sequence)
            0x500 => self.enabled as u32,
            0x510..=0x58F if ((offset - 0x510) & 0xF) < 0xD => {
                // CH[n] block: PSELP+0, PSELN+4, CONFIG+8, LIMIT+12.
                let n = ((offset - 0x510) >> 4) as usize;
                if n >= 8 {
                    0
                } else {
                    match (offset - 0x510) & 0xF {
                        0x0 => self.ch_pselp[n],
                        0x4 => self.ch_pseln[n],
                        0x8 => self.ch_config[n],
                        _ => ((self.ch_limhi[n] as u16 as u32) << 16)
                            | (self.ch_limlo[n] as u16 as u32),
                    }
                }
            }
            0x5F0 => self.resolution,
            0x5F4 => self.oversample,
            0x5F8 => self.samplerate,
            // CH[n].RESULT single-sample latch. Stride 4, n=0..7; the
            // last word (0x62C) is the RESULT EasyDMA PTR, so the map
            // stops at 0x628 (the 8th channel's latch is not addressable
            // without aliasing PTR — no guest uses CH7 here).
            0x610..=0x62B if (offset - 0x610) & 3 == 0 => {
                self.ch_result[((offset - 0x610) >> 2) as usize] as u32
            }
            0x62C => self.res_ptr,
            0x630 => self.res_maxcnt,
            0x634 => self.res_amount,
            _ => 0,
        }
    }
    fn write(&mut self, sys: &System, offset: u32, value: u32) {
        match offset {
            0x000 => {
                self.ev_started = true;
                self.latch_channel_results();
                self.fire(sys, 1);
            }
            0x004 => {
                // One conversion per configured channel: refresh the
                // per-channel RESULT latch from the host analog source.
                // This runs on BOTH paths; the MAXCNT branch below still
                // stages the fixed-bin EasyDMA transfer unchanged.
                self.latch_channel_results();
                self.busy = true;
                if self.res_maxcnt > 0 {
                    if !self.res_pending {
                        // Retrigger while a transfer is already converting
                        // is ignored on silicon (PPI TIMER->SAMPLE at a
                        // higher rate must not push the completion
                        // deadline out forever — the host completion
                        // would starve).
                        self.res_pending = true; // driver completes
                        self.res_amount = 0;
                        // Conversion takes real time: stage the offer only
                        // after MAXCNT samples would really finish (see
                        // res_ready_at). An instant offer inverts init order
                        // (END before driver registration orphans the batch).
                        self.res_ready_at = instruction_count()
                            .wrapping_add(self.res_maxcnt as u64 * SAMPLE_COST_CYCLES);
                        // BUSY asserts only after the first sample's
                        // acquisition+conversion window (silicon TACQ+
                        // TCCONV), leaving a BUSY==0 interval after
                        // every (re-)trigger — see busy_at.
                        self.busy_at = instruction_count()
                            .wrapping_add(SAMPLE_COST_CYCLES);
                    }
                } else {
                    self.ev_end = true; self.ev_done = true;
                    self.busy = false;
                    let _ = instruction_count();
                    self.fire(sys, 1 << 1); self.fire(sys, 1 << 2);
                }
            }
            0x008 => {
                self.ev_started = false;
                self.busy = false;
                self.res_pending = false; // STOP aborts an in-flight conversion
                self.ev_stopped = true;
                self.fire(sys, 1 << 5);
            }
            0x00C => { self.ev_cal = true; self.fire(sys, 1 << 4); } // CALIBRATEOFFSET (SVD)
            0x100 => if value == 0 { self.ev_started = false; }
            0x104 => if value == 0 { self.ev_end = false; }
            0x108 => if value == 0 { self.ev_done = false; }
            0x10C => if value == 0 { self.ev_resultdone = false; }
            0x110 => if value == 0 { self.ev_cal = false; }
            0x114 => if value == 0 { self.ev_stopped = false; }
            0x118..=0x154 => {
                if value == 0 {
                    let n = ((offset - 0x118) >> 3) as usize;
                    if n < 8 {
                        if (offset - 0x118) & 4 == 0 {
                            self.ev_limith[n] = false;
                        } else {
                            self.ev_limitl[n] = false;
                        }
                    }
                }
            }
            // INTEN absolute write (SVD 0x300); all bits 0-21 defined.
            0x300 => self.intenset = value & 0x3F_FFFF,
            0x304 => self.intenset |= value & 0x3F_FFFF,
            0x308 => self.intenset &= !value,
            0x500 => self.enabled = value & 1 == 1,
            0x510..=0x58F if ((offset - 0x510) & 0xF) < 0xD => {
                let n = ((offset - 0x510) >> 4) as usize;
                if n < 8 {
                    match (offset - 0x510) & 0xF {
                        0x0 => self.ch_pselp[n] = value,
                        0x4 => self.ch_pseln[n] = value,
                        0x8 => self.ch_config[n] = value,
                        _ => {
                            self.ch_limlo[n] = value as i16;
                            self.ch_limhi[n] = (value >> 16) as i16;
                        }
                    }
                }
            }
            0x5F0 => self.resolution = value & 3,
            0x5F4 => self.oversample = value & 0xF,
            0x5F8 => self.samplerate = value & 1,
            0x62C => self.res_ptr = value,
            0x630 => self.res_maxcnt = value & 0x7FFF,
            _ => {}
        }
    }
}

/// Host injects the analog source for one SAADC channel, in raw 12-bit
/// result counts. The value is visible immediately through CH[n].RESULT
/// (CODAL/MicroPython reads that register *before* triggering a new
/// conversion) and is re-latched on every START/SAMPLE while PSELP is
/// programmed. The fixed-bin EasyDMA path is untouched.
pub fn set_analog_count(sys: &System, ch: usize, count: u16) {
    if ch >= 8 {
        return;
    }
    for slot in &sys.p.peripherals {
        if slot.start == 0x4000_7000 {
            let mut b = match slot.peripheral.try_borrow_mut() {
                Ok(b) => b,
                Err(_) => return,
            };
            if let Some(s) = b.as_any_mut().downcast_mut::<Saadc>() {
                s.analog_count[ch] = count;
                s.ch_result[ch] = count;
            }
            return;
        }
    }
}

/// Take a staged RESULT transfer (ptr, maxcnt); None when idle.
pub fn take_result(sys: &System) -> Option<(u32, u32)> {
    for slot in &sys.p.peripherals {
        if slot.start == 0x4000_7000 {
            // try_borrow_mut (P108 family): take/complete paths re-enter
            // via read/write/tick while borrowed; drop instead of panic.
            let mut b = match slot.peripheral.try_borrow_mut() {
                Ok(b) => b,
                Err(_) => return None,
            };
            if let Some(s) = b.as_any_mut().downcast_mut::<Saadc>() {
                // Conversion latency: the offer is takeable only after the
                // samples would really finish (silicon order — see SAMPLE
                // arm). An early take sees nothing staged; the transfer is
                // still converting, not lost.
                if s.res_pending
                    && crate::system::instruction_count() >= s.res_ready_at
                {
                    s.res_pending = false;
                    return Some((s.res_ptr, s.res_maxcnt));
                }
                return None;
            }
            return None;
        }
    }
    None
}

/// Complete RESULT: driver wrote `amount` samples to RAM at PTR.
/// END (bit 1) + DONE (bit 2) IRQs pended per INTEN (SVD ground truth).
pub fn complete_result(sys: &System, amount: u32) {
    for slot in &sys.p.peripherals {
        if slot.start == 0x4000_7000 {
            // try_borrow_mut (P108 family): take/complete paths re-enter
            // via read/write/tick while borrowed; drop instead of panic.
            let mut b = match slot.peripheral.try_borrow_mut() {
                Ok(b) => b,
                Err(_) => return,
            };
            if let Some(s) = b.as_any_mut().downcast_mut::<Saadc>() {
                s.res_amount = amount;
                s.ev_end = true;
                s.ev_done = true;
                s.ev_resultdone = true;
                s.busy = false;
                if s.intenset & 0xE != 0 {
                    sys.p.nvic.borrow_mut().set_intr_pending(7);
                }
            }
            return;
        }
    }
}

/// Report one converted sample for limit monitoring: the driver converted
/// channel `ch` to signed `value` (result-LSB domain) and wrote it to RAM
/// itself; this evaluates the CH LIMIT window (LOW[15:0], HIGH[31:16],
/// signed) and raises LIMITH/LIMITL + IRQ. Values strictly inside the
/// window raise nothing.
pub fn check_limits(sys: &System, ch: usize, value: i16) {
    for slot in &sys.p.peripherals {
        if slot.start == 0x4000_7000 {
            // try_borrow_mut (P108 family): take/complete paths re-enter
            // via read/write/tick while borrowed; drop instead of panic.
            let mut b = match slot.peripheral.try_borrow_mut() {
                Ok(b) => b,
                Err(_) => return,
            };
            if let Some(s) = b.as_any_mut().downcast_mut::<Saadc>() {
                if ch >= 8 {
                    return;
                }
                if value > s.ch_limhi[ch] {
                    s.ev_limith[ch] = true;
                    s.fire(sys, 1 << (6 + 2 * ch as u32));
                } else if value < s.ch_limlo[ch] {
                    s.ev_limitl[ch] = true;
                    s.fire(sys, 1 << (7 + 2 * ch as u32));
                }
            }
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::test_dummy_system;
    #[test]
    fn start_sample_stop_handshake() {
        let sys = test_dummy_system();
        let mut s = Saadc::default();
        s.write(&sys, 0x500, 1);
        s.write(&sys, 0x000, 1);
        assert_eq!(s.read(&sys, 0x100), 1);
        s.write(&sys, 0x004, 1);
        assert_eq!(s.read(&sys, 0x104), 1);
        assert_eq!(s.read(&sys, 0x108), 1);
    }
    #[test]
    fn result_dma_roundtrip() {
        use crate::system::test_dummy_system;
        let sys = test_dummy_system();
        sys.p.write(&sys, 0x4000762C, 4, 0x20002000); // RESULT.PTR
        sys.p.write(&sys, 0x40007630, 4, 2);          // RESULT.MAXCNT
        sys.p.write(&sys, 0x40007500, 4, 1);          // ENABLE
        sys.p.write(&sys, 0x40007000, 4, 1);          // START
        sys.p.write(&sys, 0x40007004, 4, 1);          // SAMPLE
        assert_eq!(sys.p.read(&sys, 0x40007104, 4), 0, "END waits for driver");
        // Conversion latency: 2 samples x 768 cy have not elapsed yet.
        assert!(take_result(&sys).is_none(), "not staged mid-conversion");
        crate::system::INSTRUCTION_COUNT.fetch_add(2 * 768, std::sync::atomic::Ordering::Relaxed);
        let t = take_result(&sys).expect("staged after conversion time");
        assert_eq!(t, (0x20002000, 2));
        complete_result(&sys, 2);
        assert_eq!(sys.p.read(&sys, 0x40007104, 4), 1, "END after complete");
        assert_eq!(sys.p.read(&sys, 0x40007634, 4), 2, "AMOUNT");
    }
    #[test]
    fn conversion_latency_orders_init_race() {
        // MakeCode init wedged with exactly one 256-sample batch: a
        // zero-time END fired the SAADC ISR before the driver registered
        // its vector/queue, orphaning the batch. Staging the offer only
        // after silicon conversion time restores the order (registration,
        // being pure CPU, always wins).
        use crate::system::test_dummy_system;
        let sys = test_dummy_system();
        sys.p.write(&sys, 0x4000762C, 4, 0x20002000);
        sys.p.write(&sys, 0x40007630, 4, 256); // MAXCNT=256 like CODAL
        sys.p.write(&sys, 0x40007500, 4, 1);
        sys.p.write(&sys, 0x40007000, 4, 1);
        sys.p.write(&sys, 0x40007004, 4, 1); // SAMPLE
        assert!(take_result(&sys).is_none(), "converting: nothing staged");
        // A driver registration's worth of init code runs here on silicon
        // while conversion proceeds; the offer must still wait.
        crate::system::INSTRUCTION_COUNT.fetch_add(1000, std::sync::atomic::Ordering::Relaxed);
        assert!(take_result(&sys).is_none(), "still converting");
        crate::system::INSTRUCTION_COUNT.fetch_add(
            256 * SAMPLE_COST_CYCLES, std::sync::atomic::Ordering::Relaxed);
        let t = take_result(&sys).expect("staged after conversion time");
        assert_eq!(t, (0x20002000, 256));
        // STOP aborts an in-flight conversion (no stale offer later).
        sys.p.write(&sys, 0x40007004, 4, 1); // SAMPLE again
        sys.p.write(&sys, 0x40007008, 4, 1); // STOP
        crate::system::INSTRUCTION_COUNT.fetch_add(
            256 * SAMPLE_COST_CYCLES, std::sync::atomic::Ordering::Relaxed);
        assert!(take_result(&sys).is_none(), "STOP aborted the transfer");
    }
    #[test]
    fn channel_config_limits_resultdone_stopped() {
        let sys = test_dummy_system();
        sys.p.write(&sys, 0xE000E100, 4, 1 << 7); // NVIC ISER: SAADC
        // CH2: PSELP=AIN2, LIMIT window [-100, +100].
        sys.p.write(&sys, 0x40007530, 4, 2); // CH2.PSELP
        assert_eq!(sys.p.read(&sys, 0x40007530, 4), 2);
        sys.p.write(&sys, 0x4000753C, 4, ((100u32) << 16) | (0xFF9Cu32)); // HIGH=100, LOW=-100
        assert_eq!(sys.p.read(&sys, 0x4000753C, 4), (100 << 16) | 0xFF9C);
        sys.p.write(&sys, 0x400075F0, 4, 2); // RESOLUTION 12-bit
        assert_eq!(sys.p.read(&sys, 0x400075F0, 4), 2);
        sys.p.write(&sys, 0x40007304, 4, (1 << 10) | (1 << 11)); // INTEN CH2 H/L
        check_limits(&sys, 2, 50);
        assert_eq!(sys.p.read(&sys, 0x40007128, 4), 0, "inside: no LIMITH");
        assert_eq!(sys.p.read(&sys, 0x4000712C, 4), 0, "inside: no LIMITL");
        check_limits(&sys, 2, 150);
        assert_eq!(sys.p.read(&sys, 0x40007128, 4), 1, "LIMITH");
        assert!(sys.p.nvic.borrow().has_pending(), "IRQ 7 pends");
        check_limits(&sys, 2, -150);
        assert_eq!(sys.p.read(&sys, 0x4000712C, 4), 1, "LIMITL");
        sys.p.write(&sys, 0x40007128, 4, 0);
        assert_eq!(sys.p.read(&sys, 0x40007128, 4), 0, "clear by write-0");
        // STOP + RESULTDONE events.
        sys.p.write(&sys, 0x40007008, 4, 1); // STOP
        assert_eq!(sys.p.read(&sys, 0x40007114, 4), 1, "STOPPED");
        sys.p.write(&sys, 0x4000762C, 4, 0x20002000);
        sys.p.write(&sys, 0x40007630, 4, 1);
        sys.p.write(&sys, 0x40007500, 4, 1);
        sys.p.write(&sys, 0x40007000, 4, 1);
        sys.p.write(&sys, 0x40007004, 4, 1);
        // 1-sample conversion latency before the offer stages.
        crate::system::INSTRUCTION_COUNT.fetch_add(768, std::sync::atomic::Ordering::Relaxed);
        let _ = take_result(&sys);
        complete_result(&sys, 1);
        assert_eq!(sys.p.read(&sys, 0x4000710C, 4), 1, "RESULTDONE");
        // 2nd run: fresh defaults, limits zeroed (0 inside [0,0]).
        let s2 = Saadc::default();
        assert_eq!(s2.ch_limhi[2], 0);
        check_limits(&sys, 9, 1000); // bad channel: ignored, no panic
    }
    #[test]
    fn result_completion_irq_when_enabled() {
        use crate::system::test_dummy_system;
        let sys = test_dummy_system();
        sys.p.write(&sys, 0xE000E100, 4, 1 << 7); // NVIC ISER: SAADC
        sys.p.write(&sys, 0x40007304, 4, 1 << 1); // INTEN: END
        sys.p.write(&sys, 0x4000762C, 4, 0x20002000);
        sys.p.write(&sys, 0x40007630, 4, 1);
        sys.p.write(&sys, 0x40007500, 4, 1);
        sys.p.write(&sys, 0x40007000, 4, 1);
        sys.p.write(&sys, 0x40007004, 4, 1);
        complete_result(&sys, 1);
        assert!(sys.p.nvic.borrow().has_pending(), "END IRQ pends");
    }
    #[test]
    fn per_channel_result_and_host_analog_latch() {
        // MicroPython's blocking AnalogIn reads CH[n].RESULT at 0x610+4n
        // (trace: 0x40007610 / 0x40007614) before triggering conversion.
        // The host owns the analog world; injecting counts must show up
        // there immediately and be re-latched by a configured channel's
        // START/SAMPLE, while disconnected channels keep their result.
        let sys = test_dummy_system();
        // Fresh defaults: all channels disconnected, all results zero.
        let fresh = Saadc::default();
        assert_eq!(fresh.ch_result, [0; 8]);
        assert_eq!(sys.p.read(&sys, 0x40007610, 4), 0, "RESULT[0] at reset");
        assert_eq!(sys.p.read(&sys, 0x40007614, 4), 0, "RESULT[1] at reset");
        // Host injects 1877 counts on CH0, 683 on CH1.
        set_analog_count(&sys, 0, 1877);
        set_analog_count(&sys, 1, 683);
        assert_eq!(sys.p.read(&sys, 0x40007610, 4), 1877, "RESULT[0] host latch");
        assert_eq!(sys.p.read(&sys, 0x40007614, 4), 683, "RESULT[1] host latch");
        // Arm CH0 only (CH1 left at its reset 0xFFFF = disconnected).
        sys.p.write(&sys, 0x40007510, 4, 1); // CH0.PSELP = AIN0
        // Re-inject new counts; only START/SAMPLE commits them to RESULT.
        set_analog_count(&sys, 0, 1000);
        set_analog_count(&sys, 1, 4000);
        assert_eq!(sys.p.read(&sys, 0x40007610, 4), 1000, "set is immediate");
        sys.p.write(&sys, 0x40007004, 4, 1); // SAMPLE (MAXCNT==0 path)
        assert_eq!(sys.p.read(&sys, 0x40007610, 4), 1000, "CH0 latched");
        assert_eq!(sys.p.read(&sys, 0x40007614, 4), 4000, "CH1 host value kept");
        // START also latches for configured channels; CH1 (disconnected)
        // keeps the value the host last injected rather than following
        // CH0's source.
        set_analog_count(&sys, 0, 2048);
        sys.p.write(&sys, 0x40007000, 4, 1); // START
        assert_eq!(sys.p.read(&sys, 0x40007610, 4), 2048, "START latches CH0");
        assert_eq!(sys.p.read(&sys, 0x40007614, 4), 4000, "CH1 still disconnected");
        // Bad channel is ignored, no panic / no result change.
        set_analog_count(&sys, 9, 0x1234);
        assert_eq!(sys.p.read(&sys, 0x40007610, 4), 2048);
    }
    #[test]
    fn analog_latch_keeps_fixed_bin_dma_path() {
        // The P164 fixed-bin injection recipe (take → mem_write →
        // complete) must keep working with the new per-channel latch.
        let sys = test_dummy_system();
        sys.p.write(&sys, 0x40007510, 4, 1); // CH0.PSELP
        set_analog_count(&sys, 0, 1877);
        sys.p.write(&sys, 0x4000762C, 4, 0x20002000);
        sys.p.write(&sys, 0x40007630, 4, 2);
        sys.p.write(&sys, 0x40007500, 4, 1);
        sys.p.write(&sys, 0x40007000, 4, 1);
        sys.p.write(&sys, 0x40007004, 4, 1);
        assert_eq!(sys.p.read(&sys, 0x40007610, 4), 1877, "latch on SAMPLE");
        crate::system::INSTRUCTION_COUNT.fetch_add(2 * 768, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(take_result(&sys), Some((0x20002000, 2)), "DMA still staged");
        complete_result(&sys, 2);
        assert_eq!(sys.p.read(&sys, 0x40007634, 4), 2, "AMOUNT");
        assert_eq!(sys.p.read(&sys, 0x40007104, 4), 1, "END");
        // 2nd run on a fresh system: no leaked count/result.
        let sys2 = test_dummy_system();
        assert_eq!(sys2.p.read(&sys2, 0x40007610, 4), 0, "fresh: no leak");
        assert!(take_result(&sys2).is_none(), "fresh: no staged DMA");
    }
    #[test]
    fn status_busy_latch_and_inten_absolute() {
        // STATUS (0x400) reads busy: set by SAMPLE (converting), cleared
        // by STOP and by RESULT completion; START alone does not set it
        // (silicon BUSY=converting; CODAL ADC disable spins on it).
        // INTEN (0x300) writes the enable word
        // absolutely (all bits 0-21 defined).
        let sys = test_dummy_system();
        assert_eq!(sys.p.read(&sys, 0x40007400, 4), 0, "idle at reset");
        sys.p.write(&sys, 0x40007300, 4, 0xFFFF_FFFF);
        assert_eq!(sys.p.read(&sys, 0x40007300, 4), 0x3F_FFFF, "INTEN mask");
        sys.p.write(&sys, 0x40007000, 4, 1); // START
        assert_eq!(sys.p.read(&sys, 0x40007400, 4), 0, "not busy after START alone");
        sys.p.write(&sys, 0x40007008, 4, 1); // STOP
        assert_eq!(sys.p.read(&sys, 0x40007400, 4), 0, "idle after STOP");
        sys.p.write(&sys, 0x4000762C, 4, 0x20002000);
        sys.p.write(&sys, 0x40007630, 4, 1);
        sys.p.write(&sys, 0x40007000, 4, 1); // START
        sys.p.write(&sys, 0x40007004, 4, 1); // SAMPLE stages driver job
        assert_eq!(sys.p.read(&sys, 0x40007400, 4), 0, "acquisition window: not busy yet");
        crate::system::INSTRUCTION_COUNT.fetch_add(SAMPLE_COST_CYCLES, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(sys.p.read(&sys, 0x40007400, 4), 1, "busy while staged");
        complete_result(&sys, 1);
        assert_eq!(sys.p.read(&sys, 0x40007400, 4), 0, "idle after complete");
        // 2nd run: fresh default idle.
        assert!(!Saadc::default().busy);
    }
    #[test]
    fn busy_window_after_complete_and_resample() {
        // Regression (pin-switch long-run wedge): CODAL's ADC disable
        // spins on STATUS==0 while a PPI-driven scan may re-trigger
        // SAMPLE at any tick. Sequence: complete_result -> guest
        // observes BUSY==0 -> re-SAMPLE (stray PPI task) -> BUSY must
        // stay 0 through the first sample's TACQ+TCCONV window so the
        // spin still observes it, then assert busy while converting.
        let sys = test_dummy_system();
        sys.p.write(&sys, 0x4000762C, 4, 0x20002000);
        sys.p.write(&sys, 0x40007630, 4, 1);
        sys.p.write(&sys, 0x40007500, 4, 1);
        sys.p.write(&sys, 0x40007000, 4, 1);
        sys.p.write(&sys, 0x40007004, 4, 1); // SAMPLE
        crate::system::INSTRUCTION_COUNT.fetch_add(SAMPLE_COST_CYCLES, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(sys.p.read(&sys, 0x40007400, 4), 1, "busy after acquisition");
        let t = take_result(&sys).expect("staged");
        assert_eq!(t, (0x20002000, 1));
        complete_result(&sys, 1);
        assert_eq!(sys.p.read(&sys, 0x40007400, 4), 0, "guest observes BUSY==0 after complete");
        sys.p.write(&sys, 0x40007004, 4, 1); // stray re-SAMPLE (PPI)
        assert_eq!(sys.p.read(&sys, 0x40007400, 4), 0, "BUSY==0 through re-trigger acquisition");
        crate::system::INSTRUCTION_COUNT.fetch_add(SAMPLE_COST_CYCLES - 1, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(sys.p.read(&sys, 0x40007400, 4), 0, "still acquiring at window-1");
        crate::system::INSTRUCTION_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(sys.p.read(&sys, 0x40007400, 4), 1, "busy once first sample converts");
        complete_result(&sys, 1);
        assert_eq!(sys.p.read(&sys, 0x40007400, 4), 0, "idle after 2nd complete");
        // 2nd run on a fresh system: no leaked busy state.
        let sys2 = test_dummy_system();
        assert_eq!(sys2.p.read(&sys2, 0x40007400, 4), 0, "fresh: idle");
        assert!(!Saadc::default().busy);
    }
}
