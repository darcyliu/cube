//! Single-port modern VirtIO console with receive and transmit queues.
use super::transport::{PciIdent,VirtioPciDev};
use super::*;
use crate::memory::GuestMemory;
use crate::devices::serial::Ns16550;
use std::collections::VecDeque;
use std::sync::Arc;

const OFFERED: u64 = VIRTIO_F_VERSION_1 | 1;

pub struct VirtioConsole {
    queues: [VirtQueue; 2],
    status: u32,
    features: u64,
    config_irq: bool,
    generation: u8,
    size: [u16; 2],
    mem: Arc<GuestMemory>,
    output: Arc<Ns16550>,
    input: VecDeque<u8>,
}

impl VirtioConsole {
    pub fn new(mem: Arc<GuestMemory>, output: Arc<Ns16550>) -> Self {
        let size = crate::terminal::get_terminal_size();
        Self { queues: [Self::fresh(); 2], features: 0, status: 0, config_irq: false,
            generation: 0, size: [size.ws_col, size.ws_row], mem, output, input: VecDeque::new() }
    }
    fn fresh() -> VirtQueue { VirtQueue { size: 64, max_size: 64, ..Default::default() } }
    fn ready(&self) -> bool {
        self.status & (VIRTIO_STATUS_DRIVER_OK | VIRTIO_STATUS_FAILED | VIRTIO_STATUS_NEEDS_RESET) == VIRTIO_STATUS_DRIVER_OK
    }
    fn drain_queue(&mut self, index: usize) -> Result<bool,String> {
        if !self.ready() { return Ok(false); }
        let q = &mut self.queues[index];
        if !q.ready { return Ok(false); }
        let mut processed = false;
        for _ in 0..q.pending_count(&self.mem)? {
            if index == 0 && self.input.is_empty() { break; }
            let slot = u64::from(q.last_avail_idx) % u64::from(q.size);
            let head = self.mem.read_u16(q.avail_ring + 4 + 2*slot)?;
            let desc = q.descriptors(&self.mem, head, false, MAX_CHAIN_BYTES)?;
            if desc.iter().any(|d| (d.flags & VRING_DESC_F_WRITE != 0) != (index == 0)) {
                return Err("invalid console buffer direction".into());
            }
            let mut used = 0;
            for d in desc {
                if index == 0 {
                    let n = self.input.len().min(d.len as usize);
                    self.mem.write(d.addr, &self.input.make_contiguous()[..n])?;
                    self.input.drain(..n);
                    used += n as u32;
                    if self.input.is_empty() { break; }
                } else {
                    let mut buf = [0; 4096];
                    let mut off = 0;
                    while off < d.len {
                        let n = buf.len().min((d.len-off) as usize);
                        self.mem.read(d.addr + u64::from(off), &mut buf[..n])?;
                        self.output.emit_tx(&buf[..n]);
                        off += n as u32;
                    }
                }
            }
            publish_used(&self.mem, q, head, used);
            q.last_avail_idx = q.last_avail_idx.wrapping_add(1);
            processed = true;
        }
        Ok(processed && avail_wants_interrupt(&self.mem, q.avail_ring))
    }
}
impl VirtioPciDev for VirtioConsole {
    fn pci_ident(&self) -> PciIdent {
        PciIdent {
            device_id: 0x1043,
            subsystem_id: 0x1100,
            class: 0x07,
            subclass: 0x80,
            config_len: 12,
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
            0 => OFFERED as u32,
            1 => (OFFERED >> 32) as u32,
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
            self.input.clear();
            return;
        }
        self.status |= status;
        if self.features & !OFFERED != 0 || self.features & VIRTIO_F_VERSION_1 == 0 {
            self.status &= !VIRTIO_STATUS_FEATURES_OK;
        }
        if self.status & VIRTIO_STATUS_FEATURES_OK == 0 {
            self.status &= !VIRTIO_STATUS_DRIVER_OK;
        }
    }
    fn read_config(&self, offset: usize, size: usize) -> u64 {
        let mut cfg = [0u8;12];
        cfg[..2].copy_from_slice(&self.size[0].to_le_bytes());
        cfg[2..4].copy_from_slice(&self.size[1].to_le_bytes());
        let mut bytes = [0;8];
        if size <= 8 && offset+size <= cfg.len() { bytes[..size].copy_from_slice(&cfg[offset..offset+size]); }
        u64::from_le_bytes(bytes)
    }
    fn process_queue(&mut self, i: u16) -> bool {
        if i >= 2 { return false; }
        match self.drain_queue(i as usize) {
            Ok(irq) => irq, Err(_) => { self.status |= VIRTIO_STATUS_NEEDS_RESET; self.config_irq=true; false }
        }
    }
    fn console_input(&mut self, data: &[u8]) -> (bool,bool) {
        if !self.ready() { return (false,false); }
        self.input.extend(data.iter().take(4096-self.input.len()).copied());
        (true,self.process_queue(0))
    }
    fn resize_console(&mut self, cols: u16, rows: u16) -> bool {
        if self.size == [cols,rows] { return false; }
        self.size = [cols,rows]; self.generation = self.generation.wrapping_add(1);
        self.ready() && self.features & 1 != 0
    }
    fn config_generation(&self) -> u8 { self.generation }
    fn consume_config_isr(&mut self) -> bool { std::mem::take(&mut self.config_irq) }
}
