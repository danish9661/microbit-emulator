use std::cell::Cell;

pub trait Memory {
    /// Driver-side erase fill (raw 0xFF, bypasses AND-only programming).
    fn erase_flash(&mut self, addr: u32, len: u32);
    fn read8(&self, addr: u32) -> u8;
    fn read16(&self, addr: u32) -> u16;
    fn read32(&self, addr: u32) -> u32;
    /// Instruction fetch (exactly like read16, except an unmapped fetch
    /// pends an execute-class bus fault instead of a data-class one, and
    /// no MPU data check runs — the loop-top XN check owns execute
    /// permission, which is also the more correct fault class there).
    fn fetch16(&self, addr: u32) -> u16;
    /// Mapped for any access (peripheral space, flash, RAM, extras).
    /// The run loop pre-checks fetches with this so a wild PC faults
    /// precisely instead of executing a dummy NOP (which would advance PC
    /// and let the re-fault clobber BFAR).
    fn is_mapped(&self, addr: u32) -> bool;
    /// Mapped-fetch fusion for the run loop's hot path: `Some(halfword)`
    /// when the fetch address is mapped (identical value and side effects
    /// to `fetch16`, including the straddle-region dummy-0 with its
    /// already-pended deferred fault), `None` when unmapped (no fetch
    /// side effects, exactly like the loop's old is_mapped pre-check).
    /// Default keeps the two-call shape; FlatMemory overrides to one call.
    fn fetch16_checked(&self, addr: u32) -> Option<u16> {
        if self.is_mapped(addr) { Some(self.fetch16(addr)) } else { None }
    }
    fn write8(&mut self, addr: u32, v: u8);
    fn write16(&mut self, addr: u32, v: u16);
    fn write32(&mut self, addr: u32, v: u32);
}

pub struct MemRegion {
    pub base: u32,
    pub data: Vec<u8>,
}

fn is_periph(addr: u32) -> bool {
    (addr >= 0x40000000 && addr < 0x51000000)
        // nRF52833: FICR/UICR factory+customer regs (boot reads these early)
        || (addr >= 0x10000000 && addr < 0x10002000)
        // nRF52833: GPIO P0/P1 live above the classic 0x40000000 window
        || (addr >= 0x50000000 && addr < 0x50001000)
        // ARM CoreSight PID/CID space (0xF0000FE0+): Nordic's own
        // system_nrf52.c reads PID_REGS there at boot (part/rev errata
        // checks). Real silicon answers; holes read-as-0 like the
        // documented-reserved peripheral gaps. Found 2026-09-11 via
        // Espruino boot (BFAR 0xF0000FE0 -> HardFault without it).
        || (addr >= 0xF0000000 && addr < 0xF0001000)
        // Full FSMC window (banks 1-4 every 0x10000000 up to 0xA0000000):
        // untapped banks must reach the model (inert 0), not the bus-fault
        // arms — the fsmc_test BANK4 probe depends on it.
        || (addr >= 0x60000000 && addr < 0xA0000000)
        || (addr >= 0xA0000000 && addr < 0xA2000000)
        || (addr >= 0xE0000000 && addr < 0xE1000000)
}

/// Flat guest memory for the WASM-native CPU: flash + main SRAM + any number
/// of extra RAM/ROM regions (doom's EXTRAM at 0xC0000000, the WAD image at
/// 0xB8000000, ...). Peripheral addresses route into the Rust model via the
/// process-wide `SYS` instance (which `init`/`init_svd` installs before any
/// `WasmCpu` is created).
///
/// Flash is execute/read-only for the guest unless NVMC.CONFIG is WEN (1)
/// or EEN (2): with REN (0) normal `write8` stores are ignored (real flash
/// needs an erase/program sequence); with WEN they program the byte in
/// place (MicroPython's filesystem relies on this). `load()` bypasses the
/// protection and is the only way to get firmware into flash.
pub struct FlatMemory {
    pub flash: Vec<u8>,
    pub ram: Vec<u8>,
    pub extra: Vec<MemRegion>,
    pub flash_base: u32,
    pub ram_base: u32,
    /// Last unmapped access (read or write), for diagnostics. Reads of
    /// unmapped memory return 0; writes are dropped.
    pub bad: Cell<Option<u32>>,
}

impl FlatMemory {
    pub fn new(flash_size: usize, ram_size: usize) -> Self {
        Self {
            flash: vec![0; flash_size],
            ram: vec![0; ram_size],
            extra: Vec::new(),
            flash_base: 0x00000000,
            ram_base: 0x20000000,
            bad: Cell::new(None),
        }
    }

    fn in_flash(&self, addr: u32) -> bool {
        addr.wrapping_sub(self.flash_base) < self.flash.len() as u32
    }
    /// Flash backing offset (flash_base = 0x00000000 on nRF52833).
    fn flash_offset(&self, addr: u32) -> Option<usize> {
        if addr.wrapping_sub(self.flash_base) < self.flash.len() as u32 {
            Some(addr.wrapping_sub(self.flash_base) as usize)
        } else {
            None
        }
    }
    fn in_ram(&self, addr: u32) -> bool {
        addr >= self.ram_base && (addr - self.ram_base) < self.ram.len() as u32
    }
    fn extra_idx(&self, addr: u32) -> Option<usize> {
        self.extra
            .iter()
            .position(|r| addr >= r.base && (addr - r.base) < r.data.len() as u32)
    }

    /// Host erase fill: set a flash range to 0xFF directly. This is the
    /// driver-side erase path (take_erase -> fill -> complete_erase); it
    /// bypasses the guest's AND-only program semantics deliberately.
    pub fn flash_fill(&mut self, addr: u32, len: usize, val: u8) {
        if let Some(off) = self.flash_offset(addr) {
            let end = off.saturating_add(len).min(self.flash.len());
            for b in &mut self.flash[off..end] { *b = val; }
        }
    }

    /// Map a zeroed extra region in bulk. `load()` builds regions byte by
    /// byte (quadratic for megabyte images); pre-mapping makes WAD/EXTRAM
    /// setup O(size) with a fast fill. Matches the JS driver, which zeroes
    /// every extra_ram region at map time.
    pub fn map_extra(&mut self, base: u32, size: usize) {
        self.extra.push(MemRegion { base, data: vec![0; size] });
    }

    /// Load `data` at `base`, writing through flash protection. Bytes landing
    /// in flash or RAM go there; bytes landing anywhere else create (or
    /// extend) an extra region, so ELF segments / WAD images just work.
    pub fn load(&mut self, data: &[u8], base: u32) {
        for (i, &b) in data.iter().enumerate() {
            let a = base.wrapping_add(i as u32);
            if let Some(off) = self.flash_offset(a) {
                self.flash[off] = b;
            } else if self.in_ram(a) {
                self.ram[(a - self.ram_base) as usize] = b;
            } else if is_periph(a) {
                // never load firmware into MMIO
            } else if let Some(idx) = self.extra_idx(a) {
                let r = &mut self.extra[idx];
                r.data[(a - r.base) as usize] = b;
            } else {
                // extend backwards into a touching region, else create one
                let mut done = false;
                for r in self.extra.iter_mut() {
                    if a.wrapping_add(1) == r.base {
                        r.base = a;
                        r.data.insert(0, b);
                        done = true;
                        break;
                    }
                    if a == r.base.wrapping_add(r.data.len() as u32) {
                        r.data.push(b);
                        done = true;
                        break;
                    }
                }
                if !done {
                    self.extra.push(MemRegion { base: a, data: vec![b] });
                }
            }
        }
    }

    fn read_ram_byte(&self, addr: u32) -> u8 {
        if self.in_ram(addr) {
            self.ram[(addr - self.ram_base) as usize]
        } else if let Some(idx) = self.extra_idx(addr) {
            self.extra[idx].data[(addr - self.extra[idx].base) as usize]
        } else {
            0
        }
    }

    fn write_ram_byte(&mut self, addr: u32, v: u8) {
        if self.in_ram(addr) {
            self.ram[(addr - self.ram_base) as usize] = v;
        } else if let Some(idx) = self.extra_idx(addr) {
            let r = &mut self.extra[idx];
            r.data[(addr - r.base) as usize] = v;
        }
        // Flash/unmapped destinations are skipped (matches the JS driver,
        // whose mem_write there throws and is ignored before completion).
    }

    /// Synchronously complete staged memory-to-memory DMA transfers.
    /// Real mem-to-mem DMA runs at bus rate while the guest continues, but
    /// polling firmware (edge_test, periph_test) checks NDTR/dst/flags on
    /// the very next instructions — only an inline move satisfies that, the
    /// way the pre-latch model behaved. Peripheral transfers stay staged:
    /// their data path lives in the JS driver.
    fn service_sync_dma(&mut self) {
        loop {
            let t = match crate::sys().take_memcopy_dma_transfer() {
                Some(t) => t,
                None => break,
            };
            // memmove semantics via a temp buffer (src/dst may overlap).
            let mut buf = Vec::with_capacity(t.size);
            for i in 0..t.size {
                buf.push(self.read_ram_byte(t.src.wrapping_add(i as u32)));
            }
            for (i, b) in buf.iter().enumerate() {
                self.write_ram_byte(t.dst.wrapping_add(i as u32), *b);
            }
            crate::sys().mark_dma_completed(t.stream_idx, true);
        }
    }
    /// Fetch one byte without any MPU check (execute permission belongs to
    /// the loop-top XN check). Unmapped bytes pend an execute-class bus
    /// fault (first-wins keeps the lowest faulting address).
    fn fetch_byte(&self, addr: u32) -> Option<u8> {        if let Some(off) = self.flash_offset(addr) {
            Some(self.flash[off])
        } else if self.in_ram(addr) {
            Some(self.ram[(addr - self.ram_base) as usize])
        } else if let Some(idx) = self.extra_idx(addr) {
            let r = &self.extra[idx];
            Some(r.data[(addr - r.base) as usize])
        } else if let Some(b) = crate::peripherals::qspi_nrf::xip_byte(addr) {
            Some(b)
        } else {
            self.bad.set(Some(addr));
            crate::system::pend_bus_fault(addr, true);
            None
        }
    }

    /// True for mapped normal memory (flash/RAM/extra). Periph accesses
    /// return earlier; anything else falls to the bus-fault bad-arms.
    #[inline]
    fn mapped(&self, addr: u32) -> bool {
        is_periph(addr) || self.in_flash(addr) || self.in_ram(addr) || self.extra_idx(addr).is_some()
            || crate::peripherals::qspi_nrf::xip_mapped(addr)
    }

    /// CCR.UNALIGN_TRP gate for multi-byte normal-memory accesses. Skipped
    /// when unmapped (the bus-fault arms own those) and on the periph path
    /// (Device-memory unaligned stays lenient). Unaligned *Device* access
    /// faults regardless of the trap (the one observable MPU type rule).
    /// Like the MPU data path the faulting access completes dropped and
    /// raises before the next fetch (flags exact, PC deferred by one).
    #[inline]
    fn unaligned_deny(&self, addr: u32, size: u32) -> bool {
        if !self.mapped(addr) {
            return false;
        }
        if size <= 1 || (addr & (size - 1)) == 0 {
            return false;
        }
        // Order matters: unalign_trp() is a single Relaxed atomic load
        // (false in every aligned-only test); mpu_is_device() walks the
        // peripheral table + borrows the MPU slot, so only consult it
        // when the trap is clear. try_sys() (not sys()) skips the
        // installed-SYS deref when no system is installed — sd_ble unit
        // tests run on test_dummy_system() without installing SYS, and
        // the old unconditional deref panicked "not initialized" there.
        if crate::system::unalign_trp() {
            crate::system::pend_align_fault(addr);
            true
        } else if matches!(crate::try_sys(), Some(sys) if sys.p.mpu_is_device(addr)) {
            crate::system::pend_align_fault(addr);
            true
        } else {
            false
        }
    }

    /// MPU gate for one CPU access (size bytes at addr). Returns true when
    /// denied (violation latched for the run loop; caller returns dummy /
    /// drops the access). Fast path is a single predictable-false branch
    /// when the MPU is off; unmapped addresses never reach here (callers
    /// check mapped-ness first and keep the legacy bad-address behavior).
    #[inline]
    fn mpu_deny(&self, addr: u32, size: u32, write: bool) -> bool {
        if !crate::system::is_mpu_enabled() {
            return false;
        }
        match crate::sys().p.mpu_check(addr, size, write, false) {
            Some(_) => {
                crate::system::pend_mpu_fault(addr, false);
                true
            }
            None => false,
        }
    }
}

impl FlatMemory {
    /// MWU watch hook: one atomic load when disarmed; full region check
    /// only while a watch is armed. Called on every successful data
    /// access (never on MPU-denied or unmapped faults, which silicon
    /// would not put on the bus either).
    #[inline]
    fn watch(&self, addr: u32, is_write: bool) {
        if crate::system::mwu_armed() {
            if let Some(sys) = crate::try_sys() {
                crate::peripherals::mwu_nrf::mwu_note(sys, addr, is_write);
            }
        }
    }
    /// ACL read gate: one atomic load when disarmed (zero cost, same
    /// MWU pattern — no src/cpu/ decoder changes, just this layer's
    /// existing hook shape). While armed, a hit pends a bus fault like
    /// silicon's read-blocked region (precise fault, dummy 0 return).
    /// Flash + RAM + extra only (peripheral space is MMIO, never ACL).
    #[inline]
    fn acl_deny(&self, addr: u32) -> bool {
        if !crate::system::acl_armed() {
            return false;
        }
        match crate::try_sys() {
            Some(sys) => {
                if crate::peripherals::nvmc_nrf::acl_read_deny(sys, addr) {
                    crate::system::pend_bus_fault(addr, false);
                    true
                } else {
                    false
                }
            }
            None => false,
        }
    }
}

impl Memory for FlatMemory {
    fn erase_flash(&mut self, addr: u32, len: u32) { self.flash_fill(addr, len as usize, 0xff); }
    fn read8(&self, addr: u32) -> u8 {
        if is_periph(addr) {
            // MPU first: a faulting access must not reach model side
            // effects (UART TX, RXNE clears, ...).
            if self.mpu_deny(addr, 1, false) {
                return 0;
            }
            // Single width-1 model read (mirrors the JS memReadHook, which
            // takes the low byte). The model aligns internally.
            self.watch(addr, false);
            return crate::sys().p.read(crate::sys(), addr, 1) as u8;
        }
        // Unmapped addresses keep the legacy behavior (bad-address latch
        // + 0) and never raise MPU faults; only mapped memory is checked.
        // ACL read-block sits after MPU (both deny, either faults) and
        // before the watch (silicon would not put a blocked read on the
        // bus either).
        if let Some(off) = self.flash_offset(addr) {
            if self.mpu_deny(addr, 1, false) {
                return 0;
            }
            if self.acl_deny(addr) {
                return 0;
            }
            self.watch(addr, false);
            self.flash[off]
        } else if self.in_ram(addr) {
            if self.mpu_deny(addr, 1, false) {
                return 0;
            }
            if self.acl_deny(addr) {
                return 0;
            }
            self.watch(addr, false);
            self.ram[(addr - self.ram_base) as usize]
        } else if let Some(idx) = self.extra_idx(addr) {
            if self.mpu_deny(addr, 1, false) {
                return 0;
            }
            if self.acl_deny(addr) {
                return 0;
            }
            self.watch(addr, false);
            let r = &self.extra[idx];
            r.data[(addr - r.base) as usize]
        } else if let Some(b) = crate::peripherals::qspi_nrf::xip_byte(addr) {
            // QSPI memory-mapped (XIP) read from the registered external
            // flash image (52840-IP window model; see qspi_nrf).
            if self.mpu_deny(addr, 1, false) {
                return 0;
            }
            if self.acl_deny(addr) {
                return 0;
            }
            self.watch(addr, false);
            b
        } else {
            // Unmapped memory: legacy bad-address latch plus a precise
            // BusFault (silicon faults wild accesses; the 0-return alone
            // used to hide null derefs and overruns). Peripheral-space
            // holes never reach here (the model returns 0 for those).
            self.bad.set(Some(addr));
            crate::system::pend_bus_fault(addr, false);
            0
        }
    }
    fn fetch16(&self, addr: u32) -> u16 {
        if is_periph(addr) {
            // No MPU data check: the loop-top XN check owns execute
            // permission (and reports the correct IACCVIOL-class fault).
            return crate::sys().p.read(crate::sys(), addr, 2) as u16;
        }
        // Bounds-checked per byte (a fetch straddling a region end faults
        // on the first unmapped byte instead of panicking the host).
        match (self.fetch_byte(addr), self.fetch_byte(addr.wrapping_add(1))) {
            (Some(lo), Some(hi)) => (lo as u16) | ((hi as u16) << 8),
            _ => 0,
        }
    }
    fn is_mapped(&self, addr: u32) -> bool {
        self.mapped(addr)
    }
    fn fetch16_checked(&self, addr: u32) -> Option<u16> {
        if is_periph(addr) {
            return Some(crate::sys().p.read(crate::sys(), addr, 2) as u16);
        }
        if !self.mapped(addr) {
            return None;
        }
        // Straddle (second byte unmapped): dummy 0 like fetch16, with the
        // deferred bus fault already pended by fetch_byte — the run loop
        // executes the dummy and raises at the next iteration top.
        match (self.fetch_byte(addr), self.fetch_byte(addr.wrapping_add(1))) {
            (Some(lo), Some(hi)) => Some((lo as u16) | ((hi as u16) << 8)),
            _ => Some(0),
        }
    }
    fn read16(&self, addr: u32) -> u16 {
        if is_periph(addr) {
            if self.mpu_deny(addr, 2, false) {
                return 0;
            }
            return crate::sys().p.read(crate::sys(), addr, 2) as u16;
        }
        if self.unaligned_deny(addr, 2) {
            return 0;
        }
        let lo = self.read8(addr) as u16;
        let hi = self.read8(addr + 1) as u16;
        lo | (hi << 8)
    }
    fn read32(&self, addr: u32) -> u32 {
        if is_periph(addr) {
            if self.mpu_deny(addr, 4, false) {
                return 0;
            }
            return crate::sys().p.read(crate::sys(), addr, 4);
        }
        if self.unaligned_deny(addr, 4) {
            return 0;
        }
        let b0 = self.read8(addr) as u32;
        let b1 = self.read8(addr + 1) as u32;
        let b2 = self.read8(addr + 2) as u32;
        let b3 = self.read8(addr + 3) as u32;
        b0 | (b1 << 8) | (b2 << 16) | (b3 << 24)
    }
    fn write8(&mut self, addr: u32, v: u8) {
        if is_periph(addr) {
            if self.mpu_deny(addr, 1, true) {
                return;
            }
            // Single width-1 model write. Never split a wider guest store
            // into byte RMWs here: each model write can have side effects
            // (a USART DR write emits a UART char), so one guest store must
            // equal exactly one model call, like the JS memWriteHook.
            self.watch(addr, true);
            crate::sys().p.write(crate::sys(), addr, 1, v as u32);
            self.service_sync_dma();
            return;
        }
        if self.in_flash(addr) {
            // MPU first (an RX-mapped flash write faults on silicon).
            if self.mpu_deny(addr, 1, true) {
                return;
            }
            // Lazy page erase: NVMC.ERASEPAGE staged a page but the
            // model reports READY=1 immediately, so guest code can
            // program the page before the host pump drains take_erase.
            // Apply the erase on first access to that page to keep
            // erase->program ordering deterministic.
            let ep = crate::system::NVMC_ERASE_PENDING.load(std::sync::atomic::Ordering::Relaxed);
            if ep != 0xFFFF_FFFF && addr >= ep && addr.wrapping_sub(ep) < 4096 {
                // Bounds-checked (defense in depth): NVMC staging now
                // validates the page is inside flash, but a stale/global
                // pending value must never slice-panic the host (wasm
                // trap = instance DoS from guest-controlled ERASEPAGE).
                let base = (ep.wrapping_sub(self.flash_base)) as usize;
                if let Some(page) = self.flash.get_mut(base..base.saturating_add(4096)) {
                    for b in page { *b = 0xff; }
                }
                crate::system::NVMC_ERASE_PENDING.store(0xFFFF_FFFF, std::sync::atomic::Ordering::Relaxed);
            }
            self.watch(addr, true);
            // Flash program pass (NVMC.CONFIG != REN). MicroPython's MBFS
            // issues ordinary stores to flash with CONFIG=WEN; without
            // this arm they were silently dropped, so `open(...,'w')`
            // reported success but `os.listdir()`/`import` saw nothing.
            // REN keeps the legacy read-only behavior (real flash needs
            // an erase/program sequence), so ordinary firmware stores
            // into its own image are still ignored.
            if crate::system::nvmc_write_open() {
                let off = self.flash_offset(addr).unwrap();
                // Flash programs with AND semantics: a 1 bit cannot be
                // set again. `flash_write_byte()` writes 0xFFFFFFxx to an
                // aligned word to touch one byte; writing raw bytes here
                // erased the other bytes (and the FILE_START marker), so
                // MicroPython's filesystem never saw its own files.
                self.flash[off] &= v;
            }
        } else if self.in_ram(addr) {
            if self.mpu_deny(addr, 1, true) {
                return;
            }
            self.watch(addr, true);
            self.ram[(addr - self.ram_base) as usize] = v;
        } else if let Some(idx) = self.extra_idx(addr) {
            if self.mpu_deny(addr, 1, true) {
                return;
            }
            self.watch(addr, true);
            let r = &mut self.extra[idx];
            r.data[(addr - r.base) as usize] = v;
        } else {
            // Unmapped store: bad-address latch plus a precise BusFault
            // (read arm documents the split with peripheral holes).
            self.bad.set(Some(addr));
            crate::system::pend_bus_fault(addr, false);
        }
    }
    fn write16(&mut self, addr: u32, v: u16) {
        if is_periph(addr) {
            if self.mpu_deny(addr, 2, true) {
                return;
            }
            crate::sys().p.write(crate::sys(), addr, 2, v as u32);
            self.service_sync_dma();
            return;
        }
        if self.unaligned_deny(addr, 2) {
            return;
        }
        self.write8(addr, (v & 0xFF) as u8);
        self.write8(addr + 1, (v >> 8) as u8);
    }
    fn write32(&mut self, addr: u32, v: u32) {
        if is_periph(addr) {
            if self.mpu_deny(addr, 4, true) {
                return;
            }
            crate::sys().p.write(crate::sys(), addr, 4, v);
            self.service_sync_dma();
            return;
        }
        if self.unaligned_deny(addr, 4) {
            return;
        }
        self.write8(addr, (v & 0xFF) as u8);
        self.write8(addr + 1, ((v >> 8) & 0xFF) as u8);
        self.write8(addr + 2, ((v >> 16) & 0xFF) as u8);
        self.write8(addr + 3, ((v >> 24) & 0xFF) as u8);
    }
}
