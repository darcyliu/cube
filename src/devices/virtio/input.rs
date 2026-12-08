//! PCI virtio-input keyboard and absolute tablet.
use super::*;
use super::transport::{PciIdent, VirtioPciDev};
use crate::memory::GuestMemory;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy)]
pub enum HostEvent { Key(u16, bool), Pointer(u16, u16, u8) }

pub trait HostInput: Send + Sync {
    fn event(&self, event: HostEvent);
    fn key_event(&self, code: u16, down: bool) { self.event(HostEvent::Key(code, down)); }
    fn pointer_event(&self, x: u16, y: u16, buttons: u8) { self.event(HostEvent::Pointer(x, y, buttons)); }
}

impl HostInput for Mutex<crate::devices::usb::xhci::XhciController> {
    fn event(&self, event: HostEvent) {
        let mut usb = self.lock().unwrap_or_else(|e| e.into_inner());
        match event {
            HostEvent::Key(code, down) => usb.key_event(code, down),
            HostEvent::Pointer(x,y,buttons) => usb.pointer_event(x,y,buttons),
        }
    }
}

impl<F: Fn(HostEvent) + Send + Sync> HostInput for F {
    fn event(&self, event: HostEvent) { self(event); }
}

const QUEUE_SIZE: u32 = 64;
pub const VIRTIO_DEV_INPUT: u32 = 18;

const CFG_ID_NAME: u8 = 0x01;
const CFG_ID_SERIAL: u8 = 0x02;
const CFG_ID_DEVIDS: u8 = 0x03;
const CFG_PROP_BITS: u8 = 0x10;
const CFG_EV_BITS: u8 = 0x11;
const CFG_ABS_INFO: u8 = 0x12;

pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_ABS: u16 = 0x03;
pub const SYN_REPORT: u16 = 0;
pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;
pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
const INPUT_PROP_DIRECT: u16 = 0x01;

#[derive(Clone, Copy, Debug)]
pub struct InputEvent {
    pub type_: u16,
    pub code: u16,
    pub value: i32,
}

impl InputEvent {
    fn to_bytes(self) -> [u8; 8] {
        let mut b = [0u8; 8];
        b[0..2].copy_from_slice(&self.type_.to_le_bytes());
        b[2..4].copy_from_slice(&self.code.to_le_bytes());
        b[4..8].copy_from_slice(&self.value.to_le_bytes());
        b
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputKind {
    Keyboard,
    Tablet { abs_max_x: u16, abs_max_y: u16 },
}

pub struct VirtioInput {
    kind: InputKind,
    name: &'static str,
    queues: [VirtQueue; 2],
    features: u64,
    status: u32,
    config_irq: bool,
    mem: Arc<GuestMemory>,
    pending: VecDeque<Vec<InputEvent>>,
    cfg_select: u8,
    cfg_subsel: u8,
    cfg_size: u8,
    cfg_data: [u8; 128],
}

impl VirtioInput {
    pub fn new(kind: InputKind, mem: Arc<GuestMemory>) -> Self {
        let name = match kind { InputKind::Keyboard => "vmm-keyboard", InputKind::Tablet{..} => "vmm-tablet" };
        Self { kind, name, mem, queues: [Self::fresh(); 2], features: 0, status: 0, config_irq: false,
            pending: VecDeque::new(), cfg_select: 0, cfg_subsel: 0, cfg_size: 0, cfg_data: [0;128] }
    }

    fn fresh() -> VirtQueue {
        VirtQueue { size: QUEUE_SIZE, max_size: QUEUE_SIZE, ..Default::default() }
    }

    fn push_events(&mut self, events: &[InputEvent]) {
        if self.pending.len() == 64 { self.pending.pop_front(); }
        self.pending.push_back(events.to_vec());
    }
    pub fn key_event(&mut self, linux_keycode: u16, down: bool) {
        self.push_events(&[
            InputEvent {
                type_: EV_KEY,
                code: linux_keycode,
                value: if down { 1 } else { 0 },
            },
            InputEvent {
                type_: EV_SYN,
                code: SYN_REPORT,
                value: 0,
            },
        ]);
    }

    pub fn pointer_event(&mut self, x: u16, y: u16, buttons: u8) {
        let (max_x, max_y) = match self.kind {
            InputKind::Tablet {
                abs_max_x,
                abs_max_y,
            } => (abs_max_x, abs_max_y),
            InputKind::Keyboard => return,
        };
        // rate-limit logs: only when buttons change or first move would be noisy;
        // log buttoned events always

        let x = x.min(max_x);
        let y = y.min(max_y);
        self.push_events(&[
            InputEvent {
                type_: EV_ABS,
                code: ABS_X,
                value: x as i32,
            },
            InputEvent {
                type_: EV_ABS,
                code: ABS_Y,
                value: y as i32,
            },
            InputEvent {
                type_: EV_KEY,
                code: BTN_LEFT,
                value: i32::from(buttons & 1 != 0),
            },
            InputEvent {
                type_: EV_KEY,
                code: BTN_MIDDLE,
                value: i32::from(buttons & 2 != 0),
            },
            InputEvent {
                type_: EV_KEY,
                code: BTN_RIGHT,
                value: i32::from(buttons & 4 != 0),
            },
            InputEvent {
                type_: EV_SYN,
                code: SYN_REPORT,
                value: 0,
            },
        ]);
    }

    fn drain_queue(&mut self, index: usize) -> Result<bool, String> {
        let q = &mut self.queues[index];
        if !q.ready || self.status & (VIRTIO_STATUS_DRIVER_OK | VIRTIO_STATUS_NEEDS_RESET | VIRTIO_STATUS_FAILED) != VIRTIO_STATUS_DRIVER_OK {
            return Ok(false);
        }
        let mut available = q.pending_count(&self.mem)? as usize;
        let mut completed = false;
        while available > 0 {
            let events = if index == 0 {
                if self.pending.front().is_none_or(|events| events.len() > available) { break; }
                self.pending.pop_front().unwrap()
            } else {
                Vec::new()
            };
            let count = events.len().max(1);
            for n in 0..count {
                let slot = u64::from(q.last_avail_idx) % u64::from(q.size);
                let head = self.mem.read_u16(q.avail_ring + 4 + slot*2)?;
                let desc = q.descriptors(&self.mem, head, false, usize::MAX)?;
                if desc.iter().any(|d| (d.flags & VRING_DESC_F_WRITE != 0) != (index == 0)) ||
                    desc.iter().map(|d| u64::from(d.len)).sum::<u64>() < 8 {
                    return Err("invalid virtio-input event buffer".into());
                }
                let mut written = 0;
                if let Some(event) = events.get(n) {
                    let bytes = event.to_bytes();
                    for d in desc {
                        let len = (8-written).min(d.len as usize);
                        self.mem.write(d.addr, &bytes[written..written+len])?;
                        written += len;
                        if written == 8 { break; }
                    }
                }
                publish_used(&self.mem, q, head, written as u32);
                q.last_avail_idx = q.last_avail_idx.wrapping_add(1);
            }
            available -= count;
            completed = true;
        }
        Ok(completed && avail_wants_interrupt(&self.mem, q.avail_ring))
    }
    fn refresh_config(&mut self) {
        self.cfg_data = [0u8; 128];
        self.cfg_size = 0;
        match self.cfg_select {
            CFG_ID_NAME => {
                let b = self.name.as_bytes();
                let n = b.len().min(127);
                self.cfg_data[..n].copy_from_slice(&b[..n]);
                self.cfg_size = n as u8;
            }
            CFG_ID_SERIAL => {
                self.cfg_data[..4].copy_from_slice(b"vmm0");
                self.cfg_size = 4;
            }
            CFG_ID_DEVIDS => {
                // bustype=BUS_VIRTUAL(0x06), vendor, product, version
                self.cfg_data[0..2].copy_from_slice(&0x06u16.to_le_bytes());
                self.cfg_data[2..4].copy_from_slice(&0x001fu16.to_le_bytes());
                let product: u16 = match self.kind {
                    InputKind::Keyboard => 1,
                    InputKind::Tablet { .. } => 2,
                };
                self.cfg_data[4..6].copy_from_slice(&product.to_le_bytes());
                self.cfg_data[6..8].copy_from_slice(&0x0001u16.to_le_bytes());
                self.cfg_size = 8;
            }
            CFG_PROP_BITS => {
                if matches!(self.kind, InputKind::Tablet { .. }) {
                    let bit = INPUT_PROP_DIRECT as usize;
                    self.cfg_data[bit / 8] |= 1 << (bit % 8);
                    self.cfg_size = (bit / 8 + 1) as u8;
                }
            }
            CFG_EV_BITS => {
                let sub = self.cfg_subsel as u16;
                match (self.kind, sub) {
                    (InputKind::Keyboard, EV_KEY) => {
                        for b in &mut self.cfg_data[..96] {
                            *b = 0xff;
                        }
                        self.cfg_size = 96;
                    }
                    (InputKind::Tablet { .. }, EV_KEY) => {
                        for code in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE] {
                            let c = code as usize;
                            self.cfg_data[c / 8] |= 1 << (c % 8);
                            self.cfg_size = self.cfg_size.max((c / 8 + 1) as u8);
                        }
                    }
                    (InputKind::Tablet { .. }, EV_ABS) => {
                        self.cfg_data[0] |= (1 << ABS_X) | (1 << ABS_Y);
                        self.cfg_size = 1;
                    }
                    (_, EV_SYN) => {
                        self.cfg_data[0] |= 1 << SYN_REPORT;
                        self.cfg_size = 1;
                    }
                    _ => {}
                }
            }
            CFG_ABS_INFO => {
                if let InputKind::Tablet {
                    abs_max_x,
                    abs_max_y,
                } = self.kind
                {
                    let max = match self.cfg_subsel as u16 {
                        ABS_X => abs_max_x as u32,
                        ABS_Y => abs_max_y as u32,
                        _ => return,
                    };
                    self.cfg_data[0..4].copy_from_slice(&0u32.to_le_bytes());
                    self.cfg_data[4..8].copy_from_slice(&max.to_le_bytes());
                    self.cfg_data[8..12].copy_from_slice(&0u32.to_le_bytes());
                    self.cfg_data[12..16].copy_from_slice(&0u32.to_le_bytes());
                    self.cfg_data[16..20].copy_from_slice(&0u32.to_le_bytes());
                    self.cfg_size = 20;
                }
            }
            _ => {}
        }
    }

    fn cfg_read(&self, offset: u64, size: usize) -> u64 {
        let mut buf = [0u8; 8];
        match offset {
            0 => {
                buf[0] = self.cfg_select;
                if size > 1 {
                    buf[1] = self.cfg_subsel;
                }
                if size > 2 {
                    buf[2] = self.cfg_size;
                }
            }
            1 => buf[0] = self.cfg_subsel,
            2 => buf[0] = self.cfg_size,
            o if (8..136).contains(&o) => {
                let start = (o - 8) as usize;
                for i in 0..size.min(8) {
                    if start + i < self.cfg_data.len() {
                        buf[i] = self.cfg_data[start + i];
                    }
                }
            }
            _ => {}
        }
        let mut val = 0u64;
        for i in 0..size.min(8) {
            val |= (buf[i] as u64) << (8 * i);
        }
        val
    }

    fn cfg_write(&mut self, offset: u64, data: u64, size: usize) {
        match offset {
            0 => {
                self.cfg_select = (data & 0xff) as u8;
                if size > 1 {
                    self.cfg_subsel = ((data >> 8) & 0xff) as u8;
                }
                self.refresh_config();
            }
            1 => {
                self.cfg_subsel = (data & 0xff) as u8;
                self.refresh_config();
            }
            _ => {}
        }
    }
}

impl VirtioPciDev for VirtioInput {
    fn pci_ident(&self) -> PciIdent {
        PciIdent {
            device_id: 0x1052,
            subsystem_id: 0x1100,
            class: 0x09,
            subclass: if self.kind == InputKind::Keyboard { 0 } else { 2 },
            config_len: 136,
        }
    }
    fn num_queues(&self) -> u16 {
        2
    }
    fn queue(&self, i: u16) -> Option<&VirtQueue> {
        self.queues.get(i as usize)
    }
    fn queue_mut(&mut self, i: u16) -> Option<&mut VirtQueue> {
        self.queues.get_mut(i as usize)
    }
    fn set_queue_ready(&mut self, i: u16, ready: bool) {
        if let Some(q) = self.queue_mut(i) {
            q.ready = ready;
        }
    }
    fn device_feature_word(&self, i: u32) -> u32 {
        match i {
            0 => VIRTIO_F_VERSION_1 as u32,
            1 => (VIRTIO_F_VERSION_1 >> 32) as u32,
            _ => 0,
        }
    }
    fn driver_feature_word(&self, i: u32) -> u32 {
        match i {
            0 => self.features as u32,
            1 => (self.features >> 32) as u32,
            _ => 0,
        }
    }
    fn set_driver_feature_word(&mut self, i: u32, word: u32) {
        if i < 2 && self.status & VIRTIO_STATUS_FEATURES_OK == 0 {
            let shift = i * 32;
            self.features =
                (self.features & !(0xffff_ffffu64 << shift)) | (u64::from(word) << shift);
        }
    }
    fn status(&self) -> u32 {
        self.status
    }
    fn set_status(&mut self, status: u32) {
        if status == 0 {
            self.queues.fill(Self::fresh());
            self.features = 0;
            self.status = 0;
            self.config_irq = false;
            self.pending.clear(); self.cfg_select = 0; self.cfg_subsel = 0; self.refresh_config();
            return;
        }
        self.status |= status;
        if self.features & !VIRTIO_F_VERSION_1 != 0 || self.features & VIRTIO_F_VERSION_1 == 0 {
            self.status &= !VIRTIO_STATUS_FEATURES_OK;
        }
        if self.status & VIRTIO_STATUS_FEATURES_OK == 0 {
            self.status &= !VIRTIO_STATUS_DRIVER_OK;
        }
    }
    fn read_config(&self, offset: usize, size: usize) -> u64 { self.cfg_read(offset as u64, size) }
    fn write_config(&mut self, offset: usize, size: usize, data: u64) { self.cfg_write(offset as u64, data, size); }
    fn process_queue(&mut self, index: u16) -> bool {
        if index >= 2 { return false; }
        match self.drain_queue(index as usize) {
            Ok(raised) => raised,
            Err(_) => { self.status |= VIRTIO_STATUS_NEEDS_RESET; self.config_irq = true; false }
        }
    }
    fn host_input(&mut self, event: HostEvent) -> bool {
        match event {
            HostEvent::Key(code, down) => self.key_event(code, down),
            HostEvent::Pointer(x,y,b) => self.pointer_event(x,y,b),
        }
        self.process_queue(0)
    }
    fn consume_config_isr(&mut self) -> bool { std::mem::take(&mut self.config_irq) }
}
