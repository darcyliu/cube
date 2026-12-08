//! PCI CAM at ports `0xCF8`/`0xCFC`, the PIIX4 PM block, virtio-blk, virtio-net,
//! virtio-9p, and xHCI. No ECAM and no MCFG. Host-bridge and PIIX BARs do not decode.
//! Virtio and xHCI BAR0 do, inside the 32-bit PCI hole.

use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use super::usb::xhci::{MMIO_XHCI_SIZE, XhciController};
use super::virtio::block::VirtioBlock;
use super::virtio::net::{NetIrqHook, TxSubmit, VirtioNet};
use super::virtio::transport::{
    NET_BAR, PCI_HOLE_END, PCI_HOLE_START, PCI_MMIO_LOW, VIRTIO_BAR_SIZE, VirtioPciDev,
    VirtioPciTransport,
};

pub use super::virtio::transport::PciIrq;

/// PM timer frequency, 3.579545 MHz, low 24 bits.
pub const PM_TIMER_HZ: u64 = 3_579_545;

pub const PMBA_DEFAULT: u32 = 0xB000;

/// `00:0a.0`. Not a virtio slot: disks use `00:02.0` and `00:04.0`–`00:08.0`,
/// net is `00:03.0`, and 9p keeps `00:09` free with GSI 18.
pub const XHCI_DEV: u8 = 10;
/// Next pin after extra-disk GSI 23. Not shared with 16–23.
pub const XHCI_GSI: u32 = 24;
const RNG_DEV: u8 = 18;
pub const MAX_SHARES: usize = 8;
/// Default BAR0, clear of virtio-blk (`0xC0000000` + n * 16 KiB) and net (`0xC0100000`).
pub const XHCI_BAR_DEFAULT: u32 = 0xC020_0000;

const CMD_MEM: u16 = 1 << 1;
const CMD_MASTER: u16 = 1 << 2;
const CMD_INTX_DISABLE: u16 = 1 << 10;
const XHCI_BAR_MASK: u32 = !(MMIO_XHCI_SIZE as u32 - 1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PciAction {
    None,
    Shutdown,
    Reboot,
}

/// `(PMBA & ~1) + 8`. FADT `PM_TMR_BLK` uses this same function.
pub fn pm_timer_port(pmba: u32) -> u32 {
    (pmba & !1) + 8
}

pub fn pm_timer_ticks(now_ns: u64) -> u32 {
    ((now_ns as u128).saturating_mul(PM_TIMER_HZ as u128) / 1_000_000_000) as u32 & 0x00ff_ffff
}

/// SLP_TYP 0 with SLP_EN. SLP_EN is bit 13 and SLP_TYP is bits 12:10.
pub fn pm1_cnt_is_shutdown(value: u16) -> bool {
    value & (1 << 13) != 0 && (value >> 10) & 7 == 0
}

/// Apply the captured INTx delta, then `vmnet_write`. Another vCPU can
/// deassert during the send; delivering this delta afterwards sticks an
/// active-low pin. The caller has already dropped `PciHost`.
pub fn deliver_intx_then_send(
    irqs: Vec<PciIrq>,
    tx: Option<TxSubmit>,
    deliver: impl FnOnce(Vec<PciIrq>),
) {
    deliver(irqs);
    if let Some(tx) = tx {
        tx.send();
    }
}

struct Slot {
    cfg: [u8; 256],
}

pub struct PciHost {
    address: u32,
    host: Slot,
    isa: Slot,
    pm: Slot,
    pmba: u32,
    pmiose: bool,
    pm1_sts: u16,
    pm1_en: u16,
    pm1_cnt: u16,
    cf9: u8,
    action: PciAction,
    clock: Instant,
    blks: Vec<VirtioPciTransport>,
    net: Option<VirtioPciTransport>,
    devices: Vec<VirtioPciTransport>,
    xhci: Option<XhciFn>,
    xhci_link: Option<XhciLink>,
    pending_irqs: Vec<PciIrq>,
    pending_tx: Option<TxSubmit>,
}

impl PciHost {
    pub fn new() -> Self {
        let mut host = Slot { cfg: [0; 256] };
        put_id(&mut host, 0x8086, 0x1237, 0x06, 0x00, false);
        let mut isa = Slot { cfg: [0; 256] };
        // Function 0 of a multi-function device. Otherwise 00:01.3 is never scanned.
        put_id(&mut isa, 0x8086, 0x7000, 0x06, 0x01, true);
        let mut pm = Slot { cfg: [0; 256] };
        put_id(&mut pm, 0x8086, 0x7113, 0x06, 0x80, false);
        pm.cfg[0x40] = (PMBA_DEFAULT & 0xff) as u8;
        pm.cfg[0x41] = ((PMBA_DEFAULT >> 8) & 0xff) as u8;
        Self {
            address: 0,
            host,
            isa,
            pm,
            pmba: PMBA_DEFAULT,
            pmiose: false,
            pm1_sts: 0,
            pm1_en: 0,
            pm1_cnt: 0,
            cf9: 0,
            action: PciAction::None,
            clock: Instant::now(),
            blks: Vec::new(),
            net: None,
            devices: Vec::new(),
            xhci: None,
            xhci_link: None,
            pending_irqs: Vec::new(),
            pending_tx: None,
        }
    }

    /// First function is `00:02.0` (GSI 16). Later disks start at `00:04.0`
    /// so `00:03.0` stays free for net. Extra-disk GSIs start at 19: 17 is
    /// net and 18 is 9p. At most six disks (GSI 23).
    pub fn add_block(&mut self, block: VirtioBlock) -> Result<(), String> {
        if !self.devices.is_empty() {
            return Err("virtio-blk must be added before the shared folder".into());
        }
        let index = self.blks.len();
        let (dev, gsi) = virtio_blk_bdf(index)?;
        let bar = (PCI_HOLE_START as u32)
            .wrapping_add((index as u32).wrapping_mul(VIRTIO_BAR_SIZE as u32));
        self.blks
            .push(VirtioPciTransport::new(dev, gsi, bar, block));
        Ok(())
    }

    /// One NIC at `00:03.0`, INTx GSI 17. GSI 18 stays free for 9p.
    pub fn add_net(&mut self, net: VirtioNet) -> Result<(), String> {
        if self.net.is_some() {
            return Err("virtio-net is already attached".into());
        }
        self.net = Some(VirtioPciTransport::new_net(3, 17, NET_BAR, net));
        Ok(())
    }

    /// One 9p function after the disks. GSI 18. `00:03.0` stays free for net.
    pub fn add_share(&mut self, share: Box<dyn VirtioPciDev>) -> Result<(), String> {
        let index = self
            .devices
            .iter()
            .filter(|device| device.dev() < RNG_DEV)
            .count();
        if index >= MAX_SHARES {
            return Err("too many shared folders".into());
        }
        let disks = self.blks.len();
        let (dev, gsi) = if index == 0 {
            virtio_9p_bdf(disks)?
        } else {
            // Additional functions start after xHCI with dedicated INTx pins.
            (XHCI_DEV + index as u8, XHCI_GSI + index as u32)
        };
        let bar = PCI_HOLE_START as u32 + (disks + index) as u32 * VIRTIO_BAR_SIZE as u32;
        self.devices
            .push(VirtioPciTransport::from_device(dev, gsi, bar, share));
        eprintln!("[Cube] shared filesystem PCI 00:{dev:02x}.0 GSI {gsi}");
        Ok(())
    }

    pub fn add_rng(&mut self, rng: crate::devices::virtio::rng::VirtioRng) -> Result<(), String> {
        if self.devices.iter().any(|device| device.dev() == RNG_DEV) {
            return Err("virtio-rng is already attached".into());
        }
        self.devices.push(VirtioPciTransport::from_device(
            RNG_DEV,
            32,
            0xC030_0000,
            Box::new(rng),
        ));
        Ok(())
    }

    pub fn add_input(&mut self, keyboard: super::virtio::input::VirtioInput, tablet: super::virtio::input::VirtioInput) {
        self.devices.push(VirtioPciTransport::from_device(22, 36, 0xC031_0000, Box::new(keyboard)));
        self.devices.push(VirtioPciTransport::from_device(23, 37, 0xC031_4000, Box::new(tablet)));
    }
    pub fn host_input(&mut self, event: super::virtio::input::HostEvent) -> Vec<PciIrq> {
        let slot = match event { super::virtio::input::HostEvent::Key(..) => 22, _ => 23 };
        self.devices.iter_mut().find(|dev| dev.dev() == slot).map_or_else(Vec::new, |dev|dev.host_input(event))
    }

    pub fn add_console(&mut self, device: super::virtio::console::VirtioConsole) {
        self.devices.push(VirtioPciTransport::from_device(24, 38, 0xC031_8000, Box::new(device)));
    }
    pub fn console_input(&mut self, data: &[u8], size: Option<(u16,u16)>) -> (bool,Vec<PciIrq>) {
        self.devices.iter_mut().find(|dev| dev.dev() == 24).map_or_else(|| (false,Vec::new()),|dev|dev.console_input(data,size))
    }
    pub fn add_gpu(&mut self, device: crate::devices::virtio::gpu::VirtioGpu) {
        self.devices.push(VirtioPciTransport::from_device(21, 35, 0xC030_C000, Box::new(device)));
    }

    pub fn add_vsock(&mut self, device: crate::devices::virtio::vsock::VirtioVsock) {
        self.devices.push(VirtioPciTransport::from_device(20, 34, 0xC030_8000, Box::new(device)));
    }
    pub fn latch_vsock_irq(&mut self) -> Vec<PciIrq> {
        self.devices.iter_mut().find(|dev| dev.dev() == 20).map_or_else(Vec::new, |dev| dev.latch_irq())
    }
    pub fn balloon_config_change(&mut self) -> Vec<PciIrq> {
        self.devices.iter_mut().find(|dev| dev.dev() == RNG_DEV + 1)
            .map_or_else(Vec::new, |dev| dev.signal_config_change())
    }

    pub fn add_balloon(&mut self, balloon: crate::devices::virtio::balloon::VirtioBalloon) {
        self.devices.push(VirtioPciTransport::from_device(
            RNG_DEV + 1, 33, 0xC030_4000, Box::new(balloon)));
    }

    /// One xHCI at [`XHCI_DEV`], INTx [`XHCI_GSI`]. The controller is shared
    /// with the VNC thread; BAR ops lock it only after `PciHost` is dropped.
    pub fn add_xhci(&mut self, ctrl: Arc<Mutex<XhciController>>) -> Result<(), String> {
        if self.xhci.is_some() {
            return Err("xHCI is already attached".into());
        }
        let irq_status = {
            let mut ctrl = lock_ctrl(&ctrl);
            ctrl.set_pci_flags(false, false);
            ctrl.irq_status_flag()
        };
        self.xhci = Some(XhciFn::new(ctrl, irq_status));
        Ok(())
    }

    pub fn xhci_controller(&self) -> Option<Arc<Mutex<XhciController>>> {
        self.xhci.as_ref().map(|xhci| Arc::clone(&xhci.ctrl))
    }

    /// Command-bit change to apply after `PciHost` is dropped. Applying it
    /// here would walk guest memory under the host lock.
    pub fn take_xhci_link(&mut self) -> Option<XhciLink> {
        self.xhci_link.take()
    }

    pub fn set_net_hook(&mut self, hook: NetIrqHook) {
        if let Some(net) = &mut self.net { net.set_irq_hook(hook.clone()); }
        for block in &mut self.blks { block.set_irq_hook(hook.clone()); }
    }

    pub fn latch_net_irq(&mut self) -> Vec<PciIrq> {
        let mut irqs = Vec::new();
        for block in &mut self.blks { irqs.extend(block.latch_irq()); }
        if let Some(net) = &mut self.net { irqs.extend(net.latch_irq()); }
        irqs
    }

    pub fn take_block_workers(&mut self) -> Vec<JoinHandle<()>> {
        self.blks.iter_mut().filter_map(|block| block.take_worker()).collect()
    }

    pub fn take_net_worker(&mut self) -> Option<JoinHandle<()>> {
        self.net.as_mut().and_then(|net| net.take_worker())
    }

    #[cfg(test)]
    pub fn inject_net_frame(&mut self, frame: &[u8]) -> Vec<PciIrq> {
        self.net
            .as_mut()
            .map(|net| net.inject_rx(frame))
            .unwrap_or_default()
    }

    pub fn prt(&self) -> Vec<(u32, u32)> {
        let mut entries: Vec<_> = self.blks.iter().map(VirtioPciTransport::prt).collect();
        if let Some(net) = &self.net {
            entries.push(net.prt());
        }
        for p9 in &self.devices {
            entries.push(p9.prt());
        }
        if let Some(xhci) = &self.xhci {
            entries.push(xhci.prt());
        }
        entries
    }

    pub fn virtio_gsis(&self) -> Vec<u32> {
        let mut gsis: Vec<_> = self.blks.iter().map(VirtioPciTransport::gsi).collect();
        if let Some(net) = &self.net {
            gsis.push(net.gsi());
        }
        for p9 in &self.devices {
            gsis.push(p9.gsi());
        }
        gsis
    }

    pub fn intx_gsis(&self) -> Vec<u32> {
        let mut gsis = self.virtio_gsis();
        if self.xhci.is_some() {
            gsis.push(XHCI_GSI);
        }
        gsis
    }

    pub fn take_intx(&mut self) -> Vec<PciIrq> {
        std::mem::take(&mut self.pending_irqs)
    }

    /// TX frames collected under this lock. The caller sends them after dropping it.
    pub fn take_tx(&mut self) -> Option<TxSubmit> {
        self.pending_tx.take()
    }

    /// xHCI BAR hit. The caller drops `PciHost` before locking the controller
    /// so a HID report copy does not run under the host mutex.
    pub fn xhci_mmio_target(
        &self,
        gpa: u64,
        size: usize,
    ) -> Option<(Arc<Mutex<XhciController>>, u64)> {
        if !matches!(size, 1 | 2 | 4 | 8) {
            return None;
        }
        let xhci = self.xhci.as_ref()?;
        let offset = bar_window(xhci.mapped_base(), gpa, size as u64, MMIO_XHCI_SIZE)?;
        Some((Arc::clone(&xhci.ctrl), offset))
    }

    pub fn mmio_read(&mut self, gpa: u64, size: usize) -> Option<u64> {
        let (hit, offset) = self.bar_hit(gpa, size)?;
        let (value, irqs) = match hit {
            BarHit::Blk(index) => self.blks[index].bar_read(offset, size),
            BarHit::Net => self.net.as_mut().unwrap().bar_read(offset, size),
            BarHit::Device(index) => self.devices[index].bar_read(offset, size),
        };
        self.pending_irqs.extend(irqs);
        Some(value)
    }

    pub fn mmio_write(&mut self, gpa: u64, data: u64, size: usize) -> bool {
        let Some((hit, offset)) = self.bar_hit(gpa, size) else {
            return false;
        };
        let (irqs, tx) = match hit {
            BarHit::Blk(index) => self.blks[index].bar_write(offset, data, size),
            BarHit::Net => self.net.as_mut().unwrap().bar_write(offset, data, size),
            BarHit::Device(index) => self.devices[index].bar_write(offset, data, size),
        };
        self.pending_irqs.extend(irqs);
        self.pending_tx = tx;
        true
    }

    fn bar_hit(&self, gpa: u64, size: usize) -> Option<(BarHit, u64)> {
        if !matches!(size, 1 | 2 | 4 | 8) {
            return None;
        }
        let len = size as u64;
        for (index, blk) in self.blks.iter().enumerate() {
            if let Some(offset) = bar_window(blk.mapped_base(), gpa, len, VIRTIO_BAR_SIZE) {
                return Some((BarHit::Blk(index), offset));
            }
        }
        if let Some(net) = &self.net
            && let Some(offset) = bar_window(net.mapped_base(), gpa, len, VIRTIO_BAR_SIZE)
        {
            return Some((BarHit::Net, offset));
        }
        for (index, p9) in self.devices.iter().enumerate() {
            if let Some(offset) = bar_window(p9.mapped_base(), gpa, len, VIRTIO_BAR_SIZE) {
                return Some((BarHit::Device(index), offset));
            }
        }
        None
    }

    pub fn pm_timer_port(&self) -> u32 {
        pm_timer_port(self.pmba)
    }

    pub fn pmiose(&self) -> bool {
        self.pmiose
    }

    pub fn take_action(&mut self) -> PciAction {
        let action = self.action;
        self.action = PciAction::None;
        action
    }

    pub fn try_in(&mut self, port: u16, size: usize) -> Option<u64> {
        if !matches!(size, 1 | 2 | 4) {
            return None;
        }
        if port == 0xCF9 && size == 1 {
            return Some(u64::from(self.cf9));
        }
        if config_span(port, size) {
            return Some(if port < 0xCFC {
                read_le(self.address, (port - 0xCF8) as usize, size)
            } else if self.address & (1 << 31) == 0 {
                ones(size)
            } else {
                self.config_read(port, size)
            });
        }
        if let Some(off) = self.pm_off(port, size) {
            return Some(self.pm_read(off, size));
        }
        if !self.pmiose && covers(port, size, 0xB000, 12) {
            return Some(ones(size));
        }
        None
    }

    pub fn try_out(&mut self, port: u16, data: u64, size: usize) -> bool {
        if !matches!(size, 1 | 2 | 4) {
            return false;
        }
        if port == 0xCF9 && size == 1 {
            self.cf9 = data as u8;
            // Bit 1 is the system reset (0x06 and 0x0E).
            if data & 0x02 != 0 {
                self.action = PciAction::Reboot;
            }
            return true;
        }
        if config_span(port, size) {
            if port < 0xCFC {
                self.address = write_le(self.address, (port - 0xCF8) as usize, data, size);
            } else if self.address & (1 << 31) != 0 {
                self.config_write(port, data, size);
            }
            return true;
        }
        if let Some(off) = self.pm_off(port, size) {
            self.pm_write(off, data, size);
            return true;
        }
        if !self.pmiose && covers(port, size, 0xB000, 12) {
            return true;
        }
        false
    }

    fn config_read(&self, port: u16, size: usize) -> u64 {
        let off = ((self.address & 0xfc) as usize) + (port - 0xCFC) as usize;
        if let Some(hit) = self.addressed_dev() {
            let value = match hit {
                Hit::Blk(index) => self.blks[index].cfg_read(off, size),
                Hit::Net => self.net.as_ref().unwrap().cfg_read(off, size),
                Hit::Device(index) => self.devices[index].cfg_read(off, size),
                Hit::Xhci => {
                    let xhci = self.xhci.as_ref().unwrap();
                    let requested = xhci.irq_status.load(Ordering::Acquire);
                    xhci.cfg_read(off, size, requested)
                }
            };
            return value;
        }
        let Some(slot) = self.slot() else {
            return ones(size);
        };
        read_le_bytes(&slot.cfg, off, size)
    }

    fn config_write(&mut self, port: u16, data: u64, size: usize) {
        let off = ((self.address & 0xfc) as usize) + (port - 0xCFC) as usize;
        let bus = ((self.address >> 16) & 0xff) as u8;
        let dev = ((self.address >> 11) & 0x1f) as u8;
        let func = ((self.address >> 8) & 7) as u8;
        if bus != 0 {
            return;
        }
        if let Some(hit) = self.addressed_dev() {
            match hit {
                Hit::Blk(index) => {
                    let irqs = self.blks[index].cfg_write(off, data, size);
                    self.pending_irqs.extend(irqs);
                }
                Hit::Net => {
                    let irqs = self.net.as_mut().unwrap().cfg_write(off, data, size);
                    self.pending_irqs.extend(irqs);
                }
                Hit::Device(index) => {
                    let irqs = self.devices[index].cfg_write(off, data, size);
                    self.pending_irqs.extend(irqs);
                }
                Hit::Xhci => {
                    if self.xhci.as_mut().unwrap().cfg_write(off, data, size) {
                        self.note_xhci_link();
                    }
                }
            }
            return;
        }
        {
            let slot = match (dev, func) {
                (0, 0) => &mut self.host,
                (1, 0) => &mut self.isa,
                (1, 3) => &mut self.pm,
                _ => return,
            };
            write_bytes(&mut slot.cfg, off, data, size);
        }
        if dev == 1 && func == 3 {
            self.pmba = u32::from_le_bytes(self.pm.cfg[0x40..0x44].try_into().unwrap());
            self.pmiose = self.pm.cfg[0x80] & 1 != 0;
        }
    }

    fn addressed_dev(&self) -> Option<Hit> {
        let bus = ((self.address >> 16) & 0xff) as u8;
        let dev = ((self.address >> 11) & 0x1f) as u8;
        let func = ((self.address >> 8) & 7) as u8;
        if bus != 0 || func != 0 {
            return None;
        }
        if self.xhci.is_some() && dev == XHCI_DEV {
            return Some(Hit::Xhci);
        }
        if self.net.as_ref().is_some_and(|net| net.dev() == dev) {
            return Some(Hit::Net);
        }
        if let Some(index) = self.devices.iter().position(|p9| p9.dev() == dev) {
            return Some(Hit::Device(index));
        }
        self.blks
            .iter()
            .position(|blk| blk.dev() == dev)
            .map(Hit::Blk)
    }

    fn note_xhci_link(&mut self) {
        let Some(xhci) = &self.xhci else {
            return;
        };
        let new = xhci.command;
        let old = xhci.cmd_bits.swap(new, Ordering::AcqRel);
        // A link already taken re-reads `cmd_bits`. Queue another only when
        // bus master or Interrupt Disable changed, so the later write is applied.
        if (old ^ new) & (CMD_MASTER | CMD_INTX_DISABLE) == 0 {
            return;
        }
        self.xhci_link = Some(XhciLink {
            ctrl: Arc::clone(&xhci.ctrl),
            cmd_bits: Arc::clone(&xhci.cmd_bits),
        });
    }

    fn slot(&self) -> Option<&Slot> {
        let bus = ((self.address >> 16) & 0xff) as u8;
        let dev = ((self.address >> 11) & 0x1f) as u8;
        let func = ((self.address >> 8) & 7) as u8;
        if bus != 0 {
            return None;
        }
        match (dev, func) {
            (0, 0) => Some(&self.host),
            (1, 0) => Some(&self.isa),
            (1, 3) => Some(&self.pm),
            _ => None,
        }
    }

    fn pm_off(&self, port: u16, size: usize) -> Option<usize> {
        if !self.pmiose {
            return None;
        }
        let base = (self.pmba & !1) as u16;
        if covers(port, size, base, 12) {
            Some((port - base) as usize)
        } else {
            None
        }
    }

    fn pm_read(&self, off: usize, size: usize) -> u64 {
        let mut raw = [0u8; 12];
        raw[0..2].copy_from_slice(&self.pm1_sts.to_le_bytes());
        raw[2..4].copy_from_slice(&self.pm1_en.to_le_bytes());
        raw[4..6].copy_from_slice(&self.pm1_cnt.to_le_bytes());
        let ticks = pm_timer_ticks(self.clock.elapsed().as_nanos() as u64);
        raw[8..12].copy_from_slice(&ticks.to_le_bytes());
        read_le_bytes(&raw, off, size)
    }

    fn pm_write(&mut self, off: usize, data: u64, size: usize) {
        for i in 0..size {
            let at = off + i;
            let byte = ((data >> (8 * i)) & 0xff) as u8;
            match at {
                0 | 1 => poke(&mut self.pm1_sts, at, byte),
                2 | 3 => poke(&mut self.pm1_en, at - 2, byte),
                4 | 5 => poke(&mut self.pm1_cnt, at - 4, byte),
                _ => {}
            }
        }
        if pm1_cnt_is_shutdown(self.pm1_cnt) {
            self.action = PciAction::Shutdown;
        }
    }
}

impl Default for PciHost {
    fn default() -> Self {
        Self::new()
    }
}

fn put_id(slot: &mut Slot, vendor: u16, device: u16, class: u8, subclass: u8, multi: bool) {
    slot.cfg[0..2].copy_from_slice(&vendor.to_le_bytes());
    slot.cfg[2..4].copy_from_slice(&device.to_le_bytes());
    slot.cfg[0x0b] = class;
    slot.cfg[0x0a] = subclass;
    if multi {
        slot.cfg[0x0e] = 0x80;
    }
}

fn config_span(port: u16, size: usize) -> bool {
    covers(port, size, 0xCF8, 8)
}

fn covers(port: u16, size: usize, base: u16, len: u16) -> bool {
    let end = port as u32 + size as u32;
    port >= base && end <= u32::from(base) + u32::from(len)
}

fn ones(size: usize) -> u64 {
    match size {
        1 => 0xff,
        2 => 0xffff,
        _ => 0xffff_ffff,
    }
}

fn read_le(value: u32, off: usize, size: usize) -> u64 {
    let raw = value.to_le_bytes();
    read_le_bytes(&raw, off, size)
}

fn read_le_bytes(raw: &[u8], off: usize, size: usize) -> u64 {
    let mut v = 0u64;
    for i in 0..size {
        v |= u64::from(raw[off + i]) << (8 * i);
    }
    v
}

fn write_le(value: u32, off: usize, data: u64, size: usize) -> u32 {
    let mut raw = value.to_le_bytes();
    write_bytes(&mut raw, off, data, size);
    u32::from_le_bytes(raw)
}

fn write_bytes(raw: &mut [u8], off: usize, data: u64, size: usize) {
    for i in 0..size {
        if off + i < raw.len() {
            raw[off + i] = ((data >> (8 * i)) & 0xff) as u8;
        }
    }
}

enum Hit {
    Blk(usize),
    Net,
    Device(usize),
    Xhci,
}

/// Virtio BAR targets. xHCI is not here; callers use [`PciHost::xhci_mmio_target`].
enum BarHit {
    Blk(usize),
    Net,
    Device(usize),
}

fn bar_window(base: Option<u64>, gpa: u64, len: u64, window: u64) -> Option<u64> {
    let base = base?;
    let offset = gpa.checked_sub(base)?;
    if offset < window && len <= window - offset {
        Some(offset)
    } else {
        None
    }
}

fn lock_ctrl(ctrl: &Mutex<XhciController>) -> std::sync::MutexGuard<'_, XhciController> {
    ctrl.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct XhciFn {
    command: u16,
    bar_raw: u32,
    interrupt_line: u8,
    ctrl: Arc<Mutex<XhciController>>,
    template: [u8; 256],
    /// Latest command word. Apply loads this under the controller lock.
    cmd_bits: Arc<AtomicU16>,
    /// Set by the IRQ hook. Config reads load it and do not lock `ctrl`.
    irq_status: Arc<AtomicBool>,
}

impl XhciFn {
    fn new(ctrl: Arc<Mutex<XhciController>>, irq_status: Arc<AtomicBool>) -> Self {
        Self {
            command: 0,
            bar_raw: XHCI_BAR_DEFAULT,
            interrupt_line: 0,
            ctrl,
            template: xhci_template(),
            cmd_bits: Arc::new(AtomicU16::new(0)),
            irq_status,
        }
    }

    fn prt(&self) -> (u32, u32) {
        (u32::from(XHCI_DEV) << 16, XHCI_GSI)
    }

    fn mapped_base(&self) -> Option<u64> {
        if self.command & CMD_MEM == 0 {
            return None;
        }
        let base = u64::from(self.bar_raw & XHCI_BAR_MASK);
        let end = base.checked_add(MMIO_XHCI_SIZE)?;
        if base < PCI_MMIO_LOW || end > PCI_HOLE_END {
            return None;
        }
        Some(base)
    }

    fn cfg_read(&self, off: usize, size: usize, requested: bool) -> u64 {
        if size == 0 || off >= 256 || size > 256 - off {
            return 0;
        }
        read_le_bytes(&self.cfg_image(requested), off, size)
    }

    fn cfg_write(&mut self, off: usize, data: u64, size: usize) -> bool {
        let mut command_changed = false;
        for i in 0..size {
            let at = off + i;
            if at >= 256 {
                break;
            }
            let byte = ((data >> (8 * i)) & 0xff) as u8;
            match at {
                0x04 | 0x05 => {
                    let mut raw = self.command.to_le_bytes();
                    raw[at - 0x04] = byte;
                    self.command = u16::from_le_bytes(raw);
                    command_changed = true;
                }
                0x10..=0x13 => {
                    let mut raw = self.bar_raw.to_le_bytes();
                    raw[at - 0x10] = byte;
                    self.bar_raw = u32::from_le_bytes(raw);
                }
                0x3c => self.interrupt_line = byte,
                _ => {}
            }
        }
        command_changed
    }

    fn cfg_image(&self, requested: bool) -> [u8; 256] {
        let mut cfg = self.template;
        cfg[0x04..0x06].copy_from_slice(&self.command.to_le_bytes());
        // Status bit 3 follows the request. Interrupt Disable does not clear it.
        let mut status = 0u16;
        if requested {
            status |= 1 << 3;
        }
        cfg[0x06..0x08].copy_from_slice(&status.to_le_bytes());
        let bar = self.bar_raw & XHCI_BAR_MASK;
        cfg[0x10..0x14].copy_from_slice(&bar.to_le_bytes());
        cfg[0x3c] = self.interrupt_line;
        cfg
    }
}

/// Applies the current PCI command word after `PciHost` is dropped.
/// The word is loaded under the controller lock, not from the write that queued
/// this link, so an older apply cannot leave DMA running or INTx asserted.
pub struct XhciLink {
    ctrl: Arc<Mutex<XhciController>>,
    cmd_bits: Arc<AtomicU16>,
}

impl XhciLink {
    pub fn apply(self) {
        let mut ctrl = lock_ctrl(&self.ctrl);
        let bits = self.cmd_bits.load(Ordering::Acquire);
        ctrl.set_pci_flags(bits & CMD_MASTER != 0, bits & CMD_INTX_DISABLE != 0);
    }
}

fn xhci_template() -> [u8; 256] {
    let mut cfg = [0u8; 256];
    // qemu-xhci: Red Hat 1b36:000d, class 0x0c0330, INTA, no MSI.
    cfg[0..2].copy_from_slice(&0x1b36u16.to_le_bytes());
    cfg[2..4].copy_from_slice(&0x000du16.to_le_bytes());
    cfg[0x08] = 0x01;
    cfg[0x09] = 0x30;
    cfg[0x0a] = 0x03;
    cfg[0x0b] = 0x0c;
    cfg[0x3d] = 1;
    cfg
}

fn virtio_blk_bdf(index: usize) -> Result<(u8, u32), String> {
    // 00:03.0 / GSI 17 is virtio-net. GSI 18 is 9p. Extra disks are 19..=23.
    if index >= 6 {
        return Err("too many virtio-blk devices".into());
    }
    if index == 0 {
        return Ok((2, 16));
    }
    Ok((3 + index as u8, 18 + index as u32))
}

fn virtio_9p_bdf(disk_count: usize) -> Result<(u8, u32), String> {
    // After every disk function. Dev 3 stays free for net, so zero disks still
    // land on 00:04.0 rather than the blk or net slot. GSI is fixed at 18.
    if disk_count > 6 {
        return Err("too many virtio-blk devices".into());
    }
    let dev = if disk_count == 0 {
        4
    } else {
        3 + disk_count as u8
    };
    Ok((dev, 18))
}

fn poke(reg: &mut u16, off: usize, byte: u8) {
    let mut raw = reg.to_le_bytes();
    raw[off] = byte;
    *reg = u16::from_le_bytes(raw);
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use crate::devices::virtio::net::{NetBackend, VirtioNet};
    use crate::memory::GuestMemory;

    use super::*;

    /// `send_packet` stands in for a blocking `vmnet_write`.
    struct DuringSend {
        hook: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
    }

    impl NetBackend for DuringSend {
        fn send_packet(&mut self, _packet: &[u8]) -> Result<(), String> {
            let hook = self.hook.lock().unwrap().take();
            if let Some(hook) = hook {
                hook();
            }
            Ok(())
        }
    }

    #[test]
    fn deassert_during_tx_send_beats_the_saved_assert() {
        const BAR: u64 = 0xC010_0000;
        let mem = Arc::new(GuestMemory::from_buffer(0, &vec![0u8; 0x1_0000]).unwrap());
        let hook = Arc::new(Mutex::new(None));
        let net = VirtioNet::from_backend(
            [0x52, 0x54, 0x00, 0x12, 0x34, 0x56],
            mem.clone(),
            Box::new(DuringSend {
                hook: Arc::clone(&hook),
            }),
        );
        let mut pci = PciHost::new();
        pci.add_net(net).unwrap();
        cfg(&mut pci, 0x1810, BAR, 4);
        cfg(&mut pci, 0x1804, 0x6, 2);
        assert!(pci.mmio_write(BAR + 0x16, 1, 2));
        assert!(pci.mmio_write(BAR + 0x18, 128, 2));
        assert!(pci.mmio_write(BAR + 0x20, 0x5000, 4));
        assert!(pci.mmio_write(BAR + 0x24, 0, 4));
        assert!(pci.mmio_write(BAR + 0x28, 0x6000, 4));
        assert!(pci.mmio_write(BAR + 0x2c, 0, 4));
        assert!(pci.mmio_write(BAR + 0x30, 0x7000, 4));
        assert!(pci.mmio_write(BAR + 0x34, 0, 4));
        mem.write(0x8000, &[0u8; 12]).unwrap();
        mem.write(0x800c, &[0x11, 0x22, 0x33, 0x44]).unwrap();
        mem.write_u64(0x5000, 0x8000).unwrap();
        mem.write_u32(0x5008, 16).unwrap();
        mem.write_u16(0x500c, 0).unwrap();
        mem.write_u16(0x6002, 1).unwrap();
        mem.write_u16(0x6004, 0).unwrap();
        assert!(pci.mmio_write(BAR + 0x1c, 1, 2));
        let _ = pci.take_intx();
        let _ = pci.take_tx();

        // Idle pin is high, matching `idle_intx` before the notify.
        let pin = Arc::new(AtomicBool::new(true));
        let pci = Arc::new(Mutex::new(pci));
        let ran = Arc::new(AtomicBool::new(false));
        let during_pci = Arc::clone(&pci);
        let during_pin = Arc::clone(&pin);
        let ran_send = Arc::clone(&ran);
        *hook.lock().unwrap() = Some(Box::new(move || {
            assert!(
                !during_pin.load(Ordering::Relaxed),
                "TX assert is delivered before vmnet_write"
            );
            let mut pci = during_pci.lock().unwrap();
            let isr = pci.mmio_read(BAR + 0x2000, 1).unwrap();
            assert_eq!(isr, 1, "other vCPU observes the pending ISR during send");
            let irqs = pci.take_intx();
            drop(pci);
            assert_eq!(
                irqs,
                vec![PciIrq {
                    gsi: 17,
                    high: true
                }]
            );
            for irq in irqs {
                during_pin.store(irq.high, Ordering::Relaxed);
            }
            ran_send.store(true, Ordering::Relaxed);
        }));

        let (irqs, tx) = {
            let mut pci = pci.lock().unwrap();
            assert!(pci.mmio_write(BAR + 0x1000, 1, 2));
            (pci.take_intx(), pci.take_tx())
        };
        let deliver_pin = Arc::clone(&pin);
        deliver_intx_then_send(irqs, tx, move |irqs| {
            assert_eq!(
                irqs,
                vec![PciIrq {
                    gsi: 17,
                    high: false
                }]
            );
            for irq in irqs {
                deliver_pin.store(irq.high, Ordering::Relaxed);
            }
        });
        assert!(
            ran.load(Ordering::Relaxed),
            "send ran after PciHost was dropped"
        );
        assert!(
            pin.load(Ordering::Relaxed),
            "deassert during send must win over the saved assert"
        );
    }

    #[test]
    fn pm_timer_port_follows_pmba_and_iose() {
        let mut pci = PciHost::new();
        assert_eq!(pm_timer_port(0xB000), 0xB008);
        assert_eq!(pm_timer_port(0xB001), 0xB008);
        assert_eq!(pci.pm_timer_port(), 0xB008);
        assert!(!pci.pmiose());
        assert_eq!(pci.try_in(0xB000, 1), Some(0xff));
        assert_eq!(pci.try_in(0xB008, 4), Some(0xffff_ffff));
        assert_eq!(pci.try_in(0xB00B, 1), Some(0xff));

        pci.try_out(0xCF8, 0x8000_0000, 4);
        assert_eq!(pci.try_in(0xCFC, 4), Some(0x1237_8086));
        pci.try_out(0xCF8, 0x8000_1000, 4);
        assert_eq!(pci.try_in(0xCFC, 4), Some(0xffff_ffff));

        // 00:01.0 stores a BAR and does not decode it.
        pci.try_out(0xCF8, 0x8000_0810, 4);
        pci.try_out(0xCFC, 0x1234_5678, 4);
        assert_eq!(pci.try_in(0xCFC, 4), Some(0x1234_5678));

        // 00:01.3 PMBA at 0x40, PMIOSE at 0x80 bit 0.
        pci.try_out(0xCF8, 0x8000_0B40, 4);
        pci.try_out(0xCFC, 0xB000, 4);
        pci.try_out(0xCF8, 0x8000_0B80, 4);
        pci.try_out(0xCFC, 1, 1);
        assert!(pci.pmiose());
        assert_eq!(pci.pm_timer_port(), 0xB008);
        let ticks = pci.try_in(0xB008, 4).unwrap();
        assert_eq!(ticks & 0xff00_0000, 0);
        assert_ne!(ticks, 0xffff_ffff);

        pci.try_out(0xB004, 0x2000, 2);
        assert_eq!(pci.take_action(), PciAction::Shutdown);
        assert!(pm1_cnt_is_shutdown(0x2000));
        assert!(!pm1_cnt_is_shutdown(0x2400));

        pci.try_out(0xCF9, 0x06, 1);
        assert_eq!(pci.take_action(), PciAction::Reboot);
    }

    #[test]
    fn virtio_blk_bdfs_skip_the_net_slot() {
        assert_eq!(virtio_blk_bdf(0).unwrap(), (2, 16));
        assert_eq!(virtio_blk_bdf(1).unwrap(), (4, 19));
        assert_eq!(virtio_blk_bdf(2).unwrap(), (5, 20));
        assert_eq!(virtio_blk_bdf(5).unwrap(), (8, 23));
        assert!(virtio_blk_bdf(6).is_err());
    }

    #[test]
    fn virtio_pci_read_lands_in_guest_buffer() {
        use std::sync::Arc;

        use crate::devices::virtio::block::VirtioBlock;
        use crate::memory::GuestMemory;
        use crate::test_support::{TestDir, name};

        let dir = TestDir::new();
        let pattern: Vec<u8> = (0..512u16)
            .map(|i| (i.wrapping_mul(17) + 3) as u8)
            .collect();
        let path = dir.file("disk", &pattern);
        let mem = Arc::new(GuestMemory::from_buffer(0, &vec![0u8; 0x8000]).unwrap());
        let block = VirtioBlock::from_raw(name(&path), true, 0, "vtbd0", mem.clone()).unwrap();
        let mut pci = PciHost::new();
        pci.add_block(block).unwrap();

        assert_eq!(cfg_in(&mut pci, 0x0000, 4), 0x1237_8086);
        assert_eq!(cfg_in(&mut pci, 0x1000, 4), 0x1042_1af4);
        assert_eq!(cfg_in(&mut pci, 0x1008, 4), 0x0100_0001);
        assert_eq!(cfg_in(&mut pci, 0x102c, 4), 0x1100_1af4);
        assert_eq!((cfg_in(&mut pci, 0x103c, 4) >> 8) & 0xff, 1);
        assert_eq!((cfg_in(&mut pci, 0x1004, 4) >> 16) & 0x10, 0x10);
        // 00:03.0 stays empty. This host has no net function.
        assert_eq!(cfg_in(&mut pci, 0x1800, 4), 0xffff_ffff);

        let mut ptr = cfg_in(&mut pci, 0x1034, 1) as u8;
        let mut types = Vec::new();
        for _ in 0..8 {
            assert_ne!(ptr, 0);
            let hdr = cfg_in(&mut pci, 0x1000 | u32::from(ptr), 4);
            let id = (hdr & 0xff) as u8;
            let next = ((hdr >> 8) & 0xff) as u8;
            let cfg_type = ((hdr >> 24) & 0xff) as u8;
            assert_eq!(id, 0x09);
            types.push(cfg_type);
            if next == 0 {
                break;
            }
            ptr = next;
        }
        assert_eq!(types, vec![1, 2, 3, 4]);
        assert_eq!(cfg_in(&mut pci, 0x1060, 4), 0);

        cfg(&mut pci, 0x1010, 0xffff_ffff, 4);
        assert_eq!(cfg_in(&mut pci, 0x1010, 4), 0xffff_c000);
        // OVMF places the first BAR at 2 GiB when RAM is 1 GiB.
        cfg(&mut pci, 0x1010, 0x8000_0000, 4);
        cfg(&mut pci, 0x1004, 0x6, 2);
        assert!(pci.mmio_read(0x8000_0004, 4).is_some());
        cfg(&mut pci, 0x1010, 0x4000_0000, 4);
        assert!(pci.mmio_read(0x4000_0004, 4).is_none());
        cfg(&mut pci, 0x1010, 0xC000_0000, 4);

        let low = pci.mmio_read(0xC000_0004, 4).unwrap() as u32;
        let offered = (1 << 1) | (1 << 2) | (1 << 5) | (1 << 6) | (1 << 9) | (1 << 28);
        assert_eq!(low, offered);
        assert!(pci.mmio_write(0xC000_0000, 1, 4));
        assert_eq!(pci.mmio_read(0xC000_0004, 4).unwrap(), 1);
        assert!(pci.mmio_write(0xC000_0000, 0, 4));
        assert_eq!(pci.mmio_read(0xC000_3000, 8).unwrap(), 1);

        desc(&mem, 0, 0x4000, 16, 1, 1);
        desc(&mem, 1, 0x5000, 512, 1 | 2, 2);
        desc(&mem, 2, 0x6000, 1, 2, 0);
        mem.write_u32(0x4000, 0).unwrap();
        mem.write_u64(0x4008, 0).unwrap();
        mem.write_u16(0x2002, 1).unwrap();
        mem.write_u16(0x2004, 0).unwrap();
        mem.write(0x6000, &[0xff]).unwrap();

        let bar = 0xC000_0000u64;
        assert!(pci.mmio_write(bar + 0x14, 0x3, 1));
        assert!(pci.mmio_write(bar + 0x08, 0, 4));
        assert!(pci.mmio_write(bar + 0x0c, u64::from(offered), 4));
        assert!(pci.mmio_write(bar + 0x08, 1, 4));
        assert!(pci.mmio_write(bar + 0x0c, 1, 4));
        assert!(pci.mmio_write(bar + 0x14, 0xb, 1));
        assert!(pci.mmio_write(bar + 0x16, 0, 2));
        assert!(pci.mmio_write(bar + 0x18, 128, 2));
        assert!(pci.mmio_write(bar + 0x20, 0x1000, 4));
        assert!(pci.mmio_write(bar + 0x24, 0, 4));
        assert!(pci.mmio_write(bar + 0x28, 0x2000, 4));
        assert!(pci.mmio_write(bar + 0x2c, 0, 4));
        assert!(pci.mmio_write(bar + 0x30, 0x3000, 4));
        assert!(pci.mmio_write(bar + 0x34, 0, 4));
        assert!(pci.mmio_write(bar + 0x1c, 1, 2));
        assert!(pci.mmio_write(bar + 0x14, 0xf, 1));
        assert_eq!(pci.mmio_read(bar + 0x18, 2).unwrap(), 128);
        assert_eq!(pci.mmio_read(bar + 0x1c, 2).unwrap(), 1);
        let _ = pci.take_intx();

        assert!(pci.mmio_write(bar + 0x1000, 0, 2));
        let mut got = [0u8; 512];
        mem.read(0x5000, &mut got).unwrap();
        assert_eq!(got.as_slice(), pattern.as_slice());
        let mut status = [0u8; 1];
        mem.read(0x6000, &mut status).unwrap();
        assert_eq!(status[0], 0);
        assert_eq!(mem.read_u16(0x3002).unwrap(), 1);
        assert_eq!(mem.read_u32(0x3004).unwrap(), 0);
        assert_eq!(mem.read_u32(0x3008).unwrap(), 513);
        assert_eq!(
            pci.take_intx(),
            vec![PciIrq {
                gsi: 16,
                high: false
            }]
        );
        assert_eq!(pci.mmio_read(bar + 0x2000, 1).unwrap(), 1);
        assert_eq!(
            pci.take_intx(),
            vec![PciIrq {
                gsi: 16,
                high: true
            }]
        );
        assert_eq!(pci.mmio_read(bar + 0x2000, 1).unwrap(), 0);
        assert!(pci.take_intx().is_empty());
        assert_eq!(std::fs::read(path).unwrap(), pattern);
    }

    #[test]
    fn virtio_net_uses_pci_intx_and_strips_the_header() {
        use std::sync::Arc;

        use crate::devices::virtio::block::VirtioBlock;
        use crate::devices::virtio::net::{CaptureBackend, VirtioNet};
        use crate::devices::virtio::{
            VIRTIO_NET_F_MAC, VIRTIO_NET_F_STATUS, VIRTIO_NET_HDR_SIZE, VIRTIO_RING_F_INDIRECT_DESC,
        };
        use crate::memory::GuestMemory;
        use crate::test_support::{TestDir, name};

        let dir = TestDir::new();
        let path = dir.file("disk", &[0u8; 512]);
        let mem = Arc::new(GuestMemory::from_buffer(0, &vec![0u8; 0x1_0000]).unwrap());
        let block = VirtioBlock::from_raw(name(&path), true, 0, "vtbd0", mem.clone()).unwrap();
        let mac = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
        let (capture, sent) = CaptureBackend::new();
        let net = VirtioNet::from_backend(mac, mem.clone(), Box::new(capture));
        let mut pci = PciHost::new();
        pci.add_block(block).unwrap();
        pci.add_net(net).unwrap();
        let (extra, _) = CaptureBackend::new();
        assert!(
            pci.add_net(VirtioNet::from_backend(mac, mem.clone(), Box::new(extra)))
                .is_err()
        );

        assert_eq!(cfg_in(&mut pci, 0x1800, 4), 0x1041_1af4);
        assert_eq!(cfg_in(&mut pci, 0x1808, 4), 0x0200_0001);
        assert_eq!(cfg_in(&mut pci, 0x182c, 4), 0x1100_1af4);
        assert_eq!((cfg_in(&mut pci, 0x183c, 4) >> 8) & 0xff, 1);
        let mut ptr = cfg_in(&mut pci, 0x1834, 1) as u8;
        let mut types = Vec::new();
        for _ in 0..8 {
            let hdr = cfg_in(&mut pci, 0x1800 | u32::from(ptr), 4);
            assert_eq!(hdr & 0xff, 0x09);
            types.push(((hdr >> 24) & 0xff) as u8);
            ptr = ((hdr >> 8) & 0xff) as u8;
            if ptr == 0 {
                break;
            }
        }
        assert_eq!(types, vec![1, 2, 3, 4]);

        let prt = pci.prt();
        assert!(prt.contains(&(2 << 16, 16)));
        assert!(prt.contains(&(3 << 16, 17)));
        assert!(!prt.iter().any(|(_, gsi)| *gsi == 18));
        assert!(!pci.virtio_gsis().contains(&18));

        cfg(&mut pci, 0x1810, 0xffff_ffff, 4);
        assert_eq!(cfg_in(&mut pci, 0x1810, 4), 0xffff_c000);
        cfg(&mut pci, 0x1810, 0xC010_0000, 4);
        cfg(&mut pci, 0x1804, 0x6, 2);
        cfg(&mut pci, 0x1010, 0xC000_0000, 4);
        cfg(&mut pci, 0x1004, 0x6, 2);

        let bar = 0xC010_0000u64;
        assert_eq!(pci.mmio_read(bar + 0x12, 2).unwrap(), 2);
        assert_eq!(pci.mmio_read(bar + 0x18, 2).unwrap(), 128);
        assert_eq!(
            pci.mmio_read(bar + 0x04, 4).unwrap(),
            VIRTIO_NET_F_MAC | VIRTIO_NET_F_STATUS | VIRTIO_RING_F_INDIRECT_DESC
        );
        assert!(pci.mmio_write(bar, 1, 4));
        assert_eq!(pci.mmio_read(bar + 0x04, 4).unwrap(), 1);
        assert!(pci.mmio_write(bar, 2, 4));
        assert_eq!(pci.mmio_read(bar + 0x04, 4).unwrap(), 0);
        assert!(pci.mmio_write(bar, 0, 4));
        let devcfg = pci.mmio_read(bar + 0x3000, 8).unwrap();
        assert_eq!(devcfg & 0xffff_ffff_ffff, 0x5634_1200_5452);
        assert_eq!((devcfg >> 48) & 0xffff, 1);

        let offered = (VIRTIO_NET_F_MAC | VIRTIO_NET_F_STATUS | VIRTIO_RING_F_INDIRECT_DESC) as u32;
        assert!(pci.mmio_write(bar + 0x14, 0x3, 1));
        assert!(pci.mmio_write(bar + 0x08, 0, 4));
        assert!(pci.mmio_write(bar + 0x0c, u64::from(offered), 4));
        assert!(pci.mmio_write(bar + 0x08, 1, 4));
        assert!(pci.mmio_write(bar + 0x0c, 1, 4));
        assert!(pci.mmio_write(bar + 0x14, 0xb, 1));

        // RX queue 0.
        assert!(pci.mmio_write(bar + 0x16, 0, 2));
        assert!(pci.mmio_write(bar + 0x18, 128, 2));
        assert!(pci.mmio_write(bar + 0x20, 0x1000, 4));
        assert!(pci.mmio_write(bar + 0x24, 0, 4));
        assert!(pci.mmio_write(bar + 0x28, 0x2000, 4));
        assert!(pci.mmio_write(bar + 0x2c, 0, 4));
        assert!(pci.mmio_write(bar + 0x30, 0x3000, 4));
        assert!(pci.mmio_write(bar + 0x34, 0, 4));
        desc(&mem, 0, 0x3800, 16, 4, 0);
        mem.write_u64(0x3800, 0x4000).unwrap();
        mem.write_u32(0x3808, 64).unwrap();
        mem.write_u16(0x380c, 2).unwrap();
        mem.write_u16(0x2002, 1).unwrap();
        mem.write_u16(0x2004, 0).unwrap();
        assert!(pci.mmio_write(bar + 0x1c, 1, 2));

        // TX queue 1: one device-read descriptor, 12-byte header plus 4 bytes.
        assert!(pci.mmio_write(bar + 0x16, 1, 2));
        assert!(pci.mmio_write(bar + 0x18, 128, 2));
        assert!(pci.mmio_write(bar + 0x20, 0x5000, 4));
        assert!(pci.mmio_write(bar + 0x24, 0, 4));
        assert!(pci.mmio_write(bar + 0x28, 0x6000, 4));
        assert!(pci.mmio_write(bar + 0x2c, 0, 4));
        assert!(pci.mmio_write(bar + 0x30, 0x7000, 4));
        assert!(pci.mmio_write(bar + 0x34, 0, 4));
        let tx = 0x8000u64;
        mem.write(tx, &[0u8; VIRTIO_NET_HDR_SIZE]).unwrap();
        mem.write(tx + VIRTIO_NET_HDR_SIZE as u64, &[0x11, 0x22, 0x33, 0x44])
            .unwrap();
        mem.write_u64(0x5000, tx).unwrap();
        mem.write_u32(0x5008, (VIRTIO_NET_HDR_SIZE as u32) + 4)
            .unwrap();
        mem.write_u16(0x500c, 0).unwrap();
        mem.write_u16(0x6002, 1).unwrap();
        mem.write_u16(0x6004, 0).unwrap();
        assert!(pci.mmio_write(bar + 0x1c, 1, 2));
        assert!(pci.mmio_write(bar + 0x14, 0xf, 1));
        let _ = pci.take_intx();

        assert!(pci.mmio_write(bar + 0x1000, 1, 2));
        if let Some(tx) = pci.take_tx() {
            tx.send();
        }
        assert_eq!(
            sent.lock().unwrap().as_slice(),
            &[&[0x11, 0x22, 0x33, 0x44][..]]
        );
        assert_eq!(mem.read_u32(0x7008).unwrap(), 0);
        assert_eq!(
            pci.take_intx(),
            vec![PciIrq {
                gsi: 17,
                high: false
            }]
        );
        assert_eq!(pci.mmio_read(bar + 0x2000, 1).unwrap(), 1);
        assert_eq!(
            pci.take_intx(),
            vec![PciIrq {
                gsi: 17,
                high: true
            }]
        );

        let frame = [0xaa, 0xbb, 0xcc, 0xdd];
        assert_eq!(
            pci.inject_net_frame(&frame),
            vec![PciIrq {
                gsi: 17,
                high: false
            }]
        );
        let mut got = [0u8; 16];
        mem.read(0x4000, &mut got).unwrap();
        assert_eq!(&got[..VIRTIO_NET_HDR_SIZE], &[0u8; VIRTIO_NET_HDR_SIZE]);
        assert_eq!(&got[VIRTIO_NET_HDR_SIZE..VIRTIO_NET_HDR_SIZE + 4], &frame);
        assert_eq!(
            mem.read_u32(0x3008).unwrap(),
            (VIRTIO_NET_HDR_SIZE + frame.len()) as u32
        );
        assert_eq!(pci.mmio_read(bar + 0x2000, 1).unwrap(), 1);
        assert_eq!(
            pci.take_intx(),
            vec![PciIrq {
                gsi: 17,
                high: true
            }]
        );

        assert!(pci.mmio_write(bar + 0x14, 0, 1));
        assert_eq!(pci.mmio_read(bar + 0x18, 2).unwrap(), 128);
        assert!(pci.take_intx().is_empty());
    }

    #[test]
    fn xhci_bar0_hits_caplength_and_pointer_changes_the_hid_report() {
        use std::sync::{Arc, Mutex};

        use crate::devices::MmioDevice;
        use crate::devices::usb::xhci::XhciController;
        use crate::memory::GuestMemory;

        let mem = Arc::new(GuestMemory::allocate(0, 0x1_0000).unwrap());
        let ctrl = Arc::new(Mutex::new(XhciController::new(XHCI_GSI, mem, 1280, 720)));
        let mut pci = PciHost::new();
        assert!(pci.prt().iter().all(|(_, gsi)| *gsi != XHCI_GSI));
        assert!(!pci.intx_gsis().contains(&XHCI_GSI));
        pci.add_xhci(Arc::clone(&ctrl)).unwrap();
        assert!(pci.add_xhci(Arc::clone(&ctrl)).is_err());
        assert_eq!(pci.prt(), vec![(u32::from(XHCI_DEV) << 16, XHCI_GSI)]);
        assert!(pci.intx_gsis().contains(&XHCI_GSI));
        assert!(!pci.virtio_gsis().contains(&XHCI_GSI));
        for reserved in 16..=23 {
            assert!(!pci.prt().iter().any(|(_, gsi)| *gsi == reserved));
        }

        assert_eq!(cfg_in(&mut pci, 0x5000, 4), 0x000d_1b36);
        assert_eq!(cfg_in(&mut pci, 0x5008, 4), 0x0c03_3001);
        assert_eq!(cfg_in(&mut pci, 0x503c, 2) >> 8, 1);

        cfg(&mut pci, 0x5010, 0xffff_ffff, 4);
        assert_eq!(cfg_in(&mut pci, 0x5010, 4), 0xffff_0000);
        cfg(&mut pci, 0x5010, u64::from(XHCI_BAR_DEFAULT), 4);
        assert!(
            pci.xhci_mmio_target(u64::from(XHCI_BAR_DEFAULT), 4)
                .is_none()
        );
        cfg(&mut pci, 0x5004, 0x6, 2);
        if let Some(link) = pci.take_xhci_link() {
            link.apply();
        }
        // Virtio BAR dispatch does not complete xHCI. The peel does.
        assert!(pci.mmio_read(u64::from(XHCI_BAR_DEFAULT), 4).is_none());
        let (dev, offset) = pci
            .xhci_mmio_target(u64::from(XHCI_BAR_DEFAULT), 4)
            .unwrap();
        assert_eq!(offset, 0);
        assert_eq!(dev.lock().unwrap().read(offset, 4), 0x0100_0040);

        let before = ctrl.lock().unwrap().tablet_report();
        ctrl.lock().unwrap().pointer_event(100, 200, 1);
        let after = ctrl.lock().unwrap().tablet_report();
        assert_ne!(before, after);
        assert_eq!(after[0] & 1, 1);
    }

    #[test]
    fn later_xhci_command_write_beats_an_earlier_link() {
        use std::sync::{Arc, Mutex};

        use crate::devices::usb::xhci::XhciController;
        use crate::memory::GuestMemory;

        let mem = Arc::new(GuestMemory::allocate(0, 0x1_0000).unwrap());
        let ctrl = Arc::new(Mutex::new(XhciController::new(XHCI_GSI, mem, 1280, 720)));
        let mut pci = PciHost::new();
        pci.add_xhci(Arc::clone(&ctrl)).unwrap();
        // Bus master and Interrupt Disable both set, then both cleared.
        cfg(&mut pci, 0x5004, 0x404, 2);
        let stale = pci.take_xhci_link().unwrap();
        cfg(&mut pci, 0x5004, 0, 2);
        let later = pci.take_xhci_link().unwrap();
        later.apply();
        stale.apply();
        assert_eq!(ctrl.lock().unwrap().pci_flags(), (false, false));
    }

    #[test]
    fn intx_disable_keeps_status_bit_and_idles_the_pin() {
        use std::sync::{Arc, Mutex};

        use crate::devices::MmioDevice;
        use crate::devices::usb::xhci::XhciController;
        use crate::memory::GuestMemory;

        let mem = Arc::new(GuestMemory::allocate(0, 0x1_0000).unwrap());
        mem.write_u64(0x1000, 0x2000).unwrap();
        mem.write_u32(0x1008, 16).unwrap();
        let ctrl = Arc::new(Mutex::new(XhciController::new(XHCI_GSI, mem, 1280, 720)));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut pci = PciHost::new();
        pci.add_xhci(Arc::clone(&ctrl)).unwrap();
        {
            let seen = Arc::clone(&seen);
            ctrl.lock().unwrap().set_irq_hook(Arc::new(move |high| {
                seen.lock().unwrap().push(high);
            }));
        }
        cfg(&mut pci, 0x5010, u64::from(XHCI_BAR_DEFAULT), 4);
        cfg(&mut pci, 0x5004, 0x6, 2);
        pci.take_xhci_link().unwrap().apply();
        let bar = u64::from(XHCI_BAR_DEFAULT);
        let write = |pci: &PciHost, gpa: u64, data: u64| {
            let (dev, off) = pci.xhci_mmio_target(gpa, 4).unwrap();
            dev.lock().unwrap().write(off, data, 4);
        };
        write(&pci, bar + 0x1028, 1); // ERSTSZ
        write(&pci, bar + 0x1030, 0x1000); // ERSTBA
        write(&pci, bar + 0x1038, 0x2000); // ERDP
        write(&pci, bar + 0x1020, 2); // IMAN.IE
        // Status is the high half of the dword at 0x04. A CFC read of address
        // 0x06 is still offset 0x04 because the index is masked to a dword.
        let status_bit = |pci: &mut PciHost| (cfg_in(pci, 0x5004, 4) >> 16) & 8;
        assert_eq!(status_bit(&mut pci), 0);
        write(&pci, bar + 0x40, 5); // USBCMD RS|INTE, posts port events
        assert_eq!(status_bit(&mut pci), 8);
        assert_eq!(seen.lock().unwrap().last().copied(), Some(false));
        cfg(&mut pci, 0x5004, 0x406, 2);
        pci.take_xhci_link().unwrap().apply();
        assert_eq!(status_bit(&mut pci), 8);
        assert_eq!(seen.lock().unwrap().last().copied(), Some(true));
    }

    fn cfg(pci: &mut PciHost, addr: u32, data: u64, size: usize) {
        assert!(pci.try_out(0xCF8, u64::from(0x8000_0000 | addr), 4));
        assert!(pci.try_out(0xCFC, data, size));
    }

    fn cfg_in(pci: &mut PciHost, addr: u32, size: usize) -> u64 {
        assert!(pci.try_out(0xCF8, u64::from(0x8000_0000 | addr), 4));
        pci.try_in(0xCFC, size).unwrap()
    }

    fn desc(
        mem: &crate::memory::GuestMemory,
        idx: u64,
        addr: u64,
        len: u32,
        flags: u16,
        next: u16,
    ) {
        let at = 0x1000 + idx * 16;
        mem.write_u64(at, addr).unwrap();
        mem.write_u32(at + 8, len).unwrap();
        mem.write_u16(at + 12, flags).unwrap();
        mem.write_u16(at + 14, next).unwrap();
    }
}
