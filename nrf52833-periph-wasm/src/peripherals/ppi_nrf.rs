use crate::system::System;
use super::Peripheral;
use super::timer_nrf;

/// PPI @ 0x4001F000. Channel graph (CHEN/CHENSET/CHENCLR, CH[n].EEP/TEP,
/// FORK[n].TEP, CHG groups) + direct dispatch: every tick, each enabled
/// channel whose event register reads nonzero fires its task register
/// AND its FORK task register (SVD FORK[%s] at 0x910+4n — the second
/// task endpoint per channel; the old "no FORK" note predates the SVD
/// read and was wrong) — edge-triggered: once per set, firmware clears
/// the event as usual. TIMER COMPARE endpoints are the exception:
/// silicon PPI triggers on each match pulse, and periodic CLEAR-short
/// firmware never clears the sticky EVENTS_COMPARE latch, so those
/// channels dispatch on the timer's pulse counter instead of the
/// register level (level-edge fired exactly once and stalled CODAL's
/// TIMER2->SAADC SAMPLE scan after its first batch).
/// Without this, SDK examples routing TIMER->GPIOTE stall.
pub struct Ppi {
    chen: u32,
    eep: [u32; 20],
    tep: [u32; 20],
    fork: [u32; 32], // FORK[%s].TEP at 0x910+4n (SVD dim 32; only 0..19 can fire — 20 channels)
    chg: [u32; 6],
    last: [bool; 20],
    /// Last seen TIMER COMPARE pulse count per channel (u64::MAX =
    /// unsynced: channel was disabled, baseline taken on first
    /// enabled tick so matches while disabled never fire late).
    last_pulse: [u64; 20],
}

impl Default for Ppi {
    fn default() -> Self {
        Self { chen: 0, eep: [0; 20], tep: [0; 20], fork: [0; 32], chg: [0; 6], last: [false; 20], last_pulse: [u64::MAX; 20] }
    }
}

/// (timer base, compare channel) when `eep` is a TIMER EVENTS_COMPARE[n]
/// register (TIMER0-4 stride 0x1000 from 0x40008000, events at +0x140).
fn timer_compare(eep: u32) -> Option<(u32, usize)> {
    for base in [0x4000_8000u32, 0x4000_9000, 0x4000_A000, 0x4000_B000, 0x4000_C000] {
        if (base + 0x140..=base + 0x154).contains(&eep) && (eep - base - 0x140) & 3 == 0 {
            return Some((base, ((eep - base - 0x140) >> 2) as usize));
        }
    }
    None
}

impl Ppi {
    pub fn new(name: &str) -> Option<Box<dyn Peripheral>> {
        if name == "PPI" { Some(Box::new(Self::default())) } else { None }
    }
}

/// Inside the PPI window? EEP/TEP pointing here are skipped (tick already
/// holds PPI's borrow; re-entering it would panic).
fn in_ppi(addr: u32) -> bool {
    (0x4001_F000..0x4002_0000).contains(&addr)
}

impl Peripheral for Ppi {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any { self }
    fn tick(&mut self, sys: &System) {
        for ch in 0..20 {
            if self.chen & (1 << ch) == 0 {
                self.last[ch] = false;
                self.last_pulse[ch] = u64::MAX; // resync baseline on enable
                continue;
            }
            let (eep, tep) = (self.eep[ch], self.tep[ch]);
            if eep == 0 || tep == 0 || in_ppi(eep) || in_ppi(tep) {
                continue;
            }
            // TIMER COMPARE endpoints dispatch on match pulses (see
            // type doc): fire once per tick in which the pulse count
            // advanced since this channel last observed it.
            if let Some((base, cch)) = timer_compare(eep) {
                if let Some(cnt) = timer_nrf::compare_pulse_count(sys, base, cch) {
                    let fire = self.last_pulse[ch] != u64::MAX && cnt != self.last_pulse[ch];
                    self.last_pulse[ch] = cnt;
                    if fire {
                        sys.p.write(sys, tep, 4, 1);
                        let fork = self.fork[ch];
                        if fork != 0 && !in_ppi(fork) {
                            sys.p.write(sys, fork, 4, 1);
                        }
                    }
                    continue;
                }
            }
            if sys.p.read(sys, eep, 4) != 0 {
                if !self.last[ch] {
                    self.last[ch] = true;
                    sys.p.write(sys, tep, 4, 1);
                    let fork = self.fork[ch];
                    if fork != 0 && !in_ppi(fork) {
                        sys.p.write(sys, fork, 4, 1);
                    }
                }
            } else {
                self.last[ch] = false;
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
        // Enabling a TIMER COMPARE channel baselines its pulse count
        // now: matches before the enable (or while disabled) must not
        // fire late, and the first match after the enable must fire.
        let sync = |p: &mut Ppi, mask: u32| {
            for ch in 0..20 {
                if mask & (1 << ch) != 0 {
                    if let Some((base, cch)) = timer_compare(p.eep[ch]) {
                        p.last_pulse[ch] = timer_nrf::compare_pulse_count(sys, base, cch)
                            .unwrap_or(u64::MAX);
                    }
                }
            }
        };
        match offset {
            // TASKS_CHG[n].EN/DIS: enable/disable every channel in group n.
            0x000..=0x02C if offset % 8 == 0 => {
                let m = self.chg[(offset >> 3) as usize];
                sync(self, m & !self.chen);
                self.chen |= m;
            }
            0x004..=0x02C if offset % 8 == 4 => {
                self.chen &= !self.chg[(offset >> 3) as usize];
            }
            0x500 => {
                let v = value & 0xF_FFFF;
                sync(self, v & !self.chen);
                self.chen = v;
            }
            0x504 => {
                sync(self, value & !self.chen);
                self.chen |= value;
            }
            0x508 => self.chen &= !value,
            0x510..=0x55C if ((offset - 0x510) % 8) == 0 => self.eep[((offset - 0x510) / 8) as usize] = value,
            0x514..=0x560 if ((offset - 0x514) % 8) == 0 => self.tep[((offset - 0x514) / 8) as usize] = value,
            0x800..=0x814 => self.chg[((offset - 0x800) >> 2) as usize] = value & 0xF_FFFF,
            0x910..=0x98C if ((offset - 0x910) & 3) == 0 => {
                self.fork[((offset - 0x910) >> 2) as usize] = value;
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
    fn timer_compare_clear_short_refires_per_match() {
        // CODAL ADC scan shape: TIMER2-style periodic COMPARE0 with the
        // CLEAR short; firmware never clears EVENTS_COMPARE0. Silicon
        // PPI fires SAMPLE on every match pulse; the level-edge model
        // fired once and the scan stalled (measured long-run wedge /
        // stale analog values). Each match must re-dispatch the task.
        use crate::system::{lock_boot, test_dummy_system};
        let _g = lock_boot();
        let sys = test_dummy_system();
        sys.p.write(&sys, 0x40006510, 4, (3) | (21 << 8)); // GPIOTE CH0 task mode
        sys.p.write(&sys, 0x40008540, 4, 2); // TIMER0 CC0=2
        sys.p.write(&sys, 0x40008200, 4, 1); // SHORTS COMPARE0_CLEAR
        sys.p.write(&sys, 0x40008000, 4, 1); // START (prescaler 0: 4 core cy/tick)
        sys.p.write(&sys, 0x4001F510, 4, 0x40008140); // CH0.EEP = TIMER0 COMPARE0
        sys.p.write(&sys, 0x4001F514, 4, 0x40006000); // CH0.TEP = GPIOTE OUT0
        sys.p.write(&sys, 0x4001F504, 4, 1);
        // Match 1 (2 timer ticks = 8 core cycles): toggles OUT on.
        crate::system::INSTRUCTION_COUNT.fetch_add(8, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        assert!(sys.p.gpio.borrow().read_output_pin(0, 21), "match 1 dispatched");
        assert_eq!(sys.p.read(&sys, 0x40008140, 4), 1, "event latch stays set (firmware never clears)");
        // Match 2: must dispatch again (toggle back off).
        crate::system::INSTRUCTION_COUNT.fetch_add(8, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        assert!(!sys.p.gpio.borrow().read_output_pin(0, 21), "match 2 re-dispatched");
        // Match 3 while the channel is disabled: lost, not queued.
        sys.p.write(&sys, 0x4001F508, 4, 1); // CHENCLR0
        crate::system::INSTRUCTION_COUNT.fetch_add(8, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        sys.p.write(&sys, 0x4001F504, 4, 1); // re-enable
        sys.tick();
        assert!(!sys.p.gpio.borrow().read_output_pin(0, 21), "disabled-period match not replayed");
        // Match 4 after re-enable: dispatches again.
        crate::system::INSTRUCTION_COUNT.fetch_add(8, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        assert!(sys.p.gpio.borrow().read_output_pin(0, 21), "match 4 dispatched after re-enable");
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
}
