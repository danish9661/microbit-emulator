use crate::system::System;
use super::Peripheral;

/// PPI @ 0x4001F000. Channel graph (CHEN/CHENSET/CHENCLR, CH[n].EEP/TEP,
/// FORK[n].TEP, CHG groups) + direct dispatch: every tick, each enabled
/// channel whose event fires its task register AND its FORK task
/// register (SVD FORK[%s] at 0x910+4n — the second task endpoint per
/// channel; the old "no FORK" note predates the SVD read and was wrong).
/// Edge-triggered on the event register (once per set; firmware clears
/// the event as usual). NOTE: TIMER COMPARE channels whose firmware
/// never clears EVENTS_COMPARE (e.g. CODAL's TIMER2->SAADC SAMPLE scan)
/// therefore fire only once per latch set with this model; per-match
/// pulse dispatch was implemented, measured against CODAL display boot
/// (all-dark matrix) and reverted — see FEATURES Edge connector.
/// Without this, SDK examples routing TIMER->GPIOTE stall.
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
}

impl Default for Ppi {
    fn default() -> Self {
        Self { chen: 0, eep: [0; 20], tep: [0; 20], fork: [0; 32], chg: [0; 6], last: [false; 20],
               eep_slot: [u16::MAX; 20], tep_slot: [u16::MAX; 20], fork_slot: [u16::MAX; 20], }
    }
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
        // Fast path: no channel enabled (bits >=20 in CHEN via CHENSET
        // do not fire — the loop is 0..20). Disabled channels reset
        // their edge latch, exactly as the per-channel branch below.
        if self.chen & 0x000F_FFFF == 0 {
            self.last = [false; 20];
            return;
        }
        for ch in 0..20 {
            if self.chen & (1 << ch) == 0 {
                self.last[ch] = false;
                continue;
            }
            let (eep, tep) = (self.eep[ch], self.tep[ch]);
            if eep == 0 || tep == 0 || in_ppi(eep) || in_ppi(tep) {
                continue;
            }
            let ev = if self.eep_slot[ch] != u16::MAX {
                fast_read(sys, self.eep_slot[ch], eep)
            } else {
                sys.p.read(sys, eep, 4)
            };
            if ev != 0 {
                if !self.last[ch] {
                    self.last[ch] = true;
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
        match offset {
            // TASKS_CHG[n].EN/DIS: enable/disable every channel in group n.
            0x000..=0x02C if offset % 8 == 0 => {
                self.chen |= self.chg[(offset >> 3) as usize];
            }
            0x004..=0x02C if offset % 8 == 4 => {
                self.chen &= !self.chg[(offset >> 3) as usize];
            }
            0x500 => self.chen = value & 0xF_FFFF,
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
            0x800..=0x814 => self.chg[((offset - 0x800) >> 2) as usize] = value & 0xF_FFFF,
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
    fn timer_compare_register_edge_fires_once_while_latched() {
        // Current documented behaviour (reverted pulse dispatch broke
        // CODAL display boot — see module doc): a TIMER COMPARE channel
        // whose firmware never clears EVENTS_COMPARE fires once (the
        // latch edge), then stays latched. SAADC SAMPLE staging proves
        // exactly one dispatch across multiple match periods.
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
        for _ in 0..6 {
            crate::system::INSTRUCTION_COUNT.fetch_add(2000, std::sync::atomic::Ordering::Relaxed);
            sys.tick();
            if let Some((_ptr, amt)) = crate::peripherals::saadc_nrf::take_result(&sys) {
                crate::peripherals::saadc_nrf::complete_result(&sys, amt);
                takes += 1;
            }
        }
        assert_eq!(takes, 1, "register-edge fires once while latch stays set, takes={takes}");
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
}
