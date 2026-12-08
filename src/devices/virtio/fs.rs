//! Read-only virtio-fs over PCI with a separate confined FUSE helper per export.
use super::transport::{PciIdent, VirtioPciDev};
use super::*;
use crate::memory::GuestMemory;
use crate::shared_fs::{Backend, MAX_MESSAGE, ShareConfig};
use std::sync::Arc;
const FEATURES: u64 = VIRTIO_F_VERSION_1 | VIRTIO_RING_F_INDIRECT_DESC;
const QUEUE_MAX: u32 = 128;

const HEADER: usize = 40;

const FUSE_LOOKUP: u32 = 1;
const FUSE_FORGET: u32 = 2;
const FUSE_GETATTR: u32 = 3;
const FUSE_OPEN: u32 = 14;
const FUSE_READ: u32 = 15;
const FUSE_STATFS: u32 = 17;
const FUSE_INIT: u32 = 26;
const FUSE_OPENDIR: u32 = 27;
const FUSE_READDIR: u32 = 28;
const FUSE_INTERRUPT: u32 = 36;
const FUSE_DESTROY: u32 = 38;
const FUSE_BATCH_FORGET: u32 = 42;

fn min_reply(opcode: u32) -> Option<usize> {
    match opcode {
        FUSE_FORGET | FUSE_INTERRUPT | FUSE_DESTROY | FUSE_BATCH_FORGET => None,
        FUSE_INIT => Some(80),
        FUSE_LOOKUP => Some(144),
        FUSE_GETATTR => Some(120),
        FUSE_STATFS => Some(96),
        FUSE_OPEN | FUSE_OPENDIR => Some(32),
        _ => Some(16),
    }
}

fn config_space(tag: &str) -> Vec<u8> {
    let mut config = vec![0u8; 40];
    let n = tag.len().min(35);
    config[..n].copy_from_slice(&tag.as_bytes()[..n]);
    config[36..40].copy_from_slice(&1u32.to_le_bytes());
    config
}

pub struct VirtioFs {
    mem: Arc<GuestMemory>,
    io: Backend,
    config: Vec<u8>,
    queues: [VirtQueue; 2],
    status: u32,
    features: u64,
    config_irq: bool,
}

impl VirtioFs {
    pub fn open(config: &ShareConfig, mem: Arc<GuestMemory>) -> Result<Self, String> {
        if !config.read_only || config.tag.len() > 35 {
            return Err(
                "virtiofs requires a read-only export and a tag of at most 35 bytes".into(),
            );
        }
        Ok(Self {
            mem,
            io: Backend::start(config)?,
            config: config_space(&config.tag),
            queues: [Self::fresh(); 2],
            status: 0,
            features: 0,
            config_irq: false,
        })
    }
    fn fresh() -> VirtQueue {
        VirtQueue {
            size: QUEUE_MAX,
            max_size: QUEUE_MAX,
            ..Default::default()
        }
    }
    fn request(&mut self, index: usize) -> Result<(), String> {
        let q = &mut self.queues[index];
        let mem = &self.mem;
        let head =
            mem.read_u16(q.avail_ring + 4 + 2 * (q.last_avail_idx as u64 % q.size as u64))?;
        let descs = q.descriptors(
            mem,
            head,
            self.features & VIRTIO_RING_F_INDIRECT_DESC != 0,
            MAX_MESSAGE,
        )?;
        let mut bytes = Vec::new();
        let mut output = Vec::new();
        let mut writing = false;
        for d in descs {
            if d.flags & VRING_DESC_F_WRITE != 0 {
                writing = true;
                output.push(d);
            } else if writing {
                return Err("virtiofs readable descriptor after writable".into());
            } else {
                if bytes.len().saturating_add(d.len as usize) > MAX_MESSAGE {
                    return Err("virtiofs request exceeds the message cap".into());
                }
                let start = bytes.len();
                bytes.resize(start + d.len as usize, 0);
                if d.len > 0 {
                    mem.read(d.addr, &mut bytes[start..])?;
                }
            }
        }
        if bytes.len() < HEADER {
            return Err("virtiofs request is shorter than a FUSE header".into());
        }
        let declared = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as usize;
        if declared != bytes.len() || declared > MAX_MESSAGE {
            return Err("virtiofs FUSE length does not match the descriptor chain".into());
        }
        let opcode = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        let reply = min_reply(opcode);
        let capacity: usize = output.iter().map(|d| d.len as usize).sum();
        if let Some(need) = reply {
            if capacity < need {
                return Err(format!(
                    "virtiofs response buffer is too small for FUSE opcode {opcode}: {capacity} < {need}"
                ));
            }
        }
        if matches!(opcode, FUSE_READ | FUSE_READDIR) && bytes.len() >= 60 {
            let fit = capacity.saturating_sub(16).min(65536) as u32;
            let size = u32::from_le_bytes(bytes[56..60].try_into().unwrap());
            if size > fit {
                bytes[56..60].copy_from_slice(&fit.to_le_bytes());
            }
        }

        let need_reply = reply.is_some();
        let reply = self.io.request(&bytes)?;
        let written = if need_reply {
            if reply.len() < 16 || reply.len() > capacity {
                return Err("invalid FUSE helper reply length".into());
            }
            let mut offset = 0;
            for d in &output {
                let n = (reply.len() - offset).min(d.len as usize);
                mem.write(d.addr, &reply[offset..offset + n])?;
                offset += n;
                if offset == reply.len() {
                    break;
                }
            }
            reply.len() as u32
        } else {
            0
        };
        publish_used(mem, q, head, written);
        q.last_avail_idx = q.last_avail_idx.wrapping_add(1);
        Ok(())
    }
}

impl VirtioPciDev for VirtioFs {
    fn pci_ident(&self) -> PciIdent {
        PciIdent {
            device_id: 0x105a,
            subsystem_id: 0x1100,
            class: 0x01,
            subclass: 0x80,
            config_len: 40,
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
            0 => FEATURES as u32,
            1 => (FEATURES >> 32) as u32,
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
            if self.io.request(&[]).is_err() {
                self.status = VIRTIO_STATUS_NEEDS_RESET;
                self.config_irq = true;
            }
            return;
        }
        self.status |= status;
        if self.features & !FEATURES != 0 || self.features & VIRTIO_F_VERSION_1 == 0 {
            self.status &= !VIRTIO_STATUS_FEATURES_OK;
        }
        if self.status & VIRTIO_STATUS_FEATURES_OK == 0 {
            self.status &= !VIRTIO_STATUS_DRIVER_OK;
        }
    }
    fn read_config(&self, offset: usize, size: usize) -> u64 {
        let mut bytes = [0; 8];
        if size <= 8
            && offset
                .checked_add(size)
                .is_some_and(|end| end <= self.config.len())
        {
            bytes[..size].copy_from_slice(&self.config[offset..offset + size]);
        }
        u64::from_le_bytes(bytes)
    }
    fn process_queue(&mut self, index: u16) -> bool {
        let Some(q) = self.queue(index) else {
            return false;
        };
        if !q.ready
            || self.status
                & (VIRTIO_STATUS_DRIVER_OK | VIRTIO_STATUS_NEEDS_RESET | VIRTIO_STATUS_FAILED)
                != VIRTIO_STATUS_DRIVER_OK
        {
            return false;
        }
        let avail = q.avail_ring;
        let mut published = false;
        let result = q.pending_count(&self.mem).and_then(|count| {
            for _ in 0..count {
                self.request(index as usize)?;
                published = true;
            }
            Ok(())
        });
        if let Err(err) = result {
            eprintln!("[virtiofs] {err}");
            self.status |= VIRTIO_STATUS_NEEDS_RESET;
            self.config_irq = true;
        }
        published && avail_wants_interrupt(&self.mem, avail)
    }
    fn consume_config_isr(&mut self) -> bool {
        std::mem::take(&mut self.config_irq)
    }
}
