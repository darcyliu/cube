//! Intel CFI flash (QEMU pflash_cfi01 subset) for an OVMF variable store.
//!
//! `QemuFlashDetected` accepts the device only when clear-status (`0x50`)
//! leaves the following status read (`0x70`) as `0x00`, not the ready bit.

use super::MmioDevice;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::FileExt;

const CMD_READ_ARRAY: u8 = 0xff;
const CMD_READ_ARRAY_ALT: u8 = 0x00;
const CMD_PROGRAM: u8 = 0x10;
const CMD_PROGRAM_ALT: u8 = 0x40;
const CMD_ERASE: u8 = 0x20;
const CMD_CLEAR_STATUS: u8 = 0x50;
const CMD_STATUS: u8 = 0x70;
const CMD_DEVICE_ID: u8 = 0x90;
const CMD_CFI_QUERY: u8 = 0x98;
const CMD_WRITE_BUFFER: u8 = 0xe8;
const CMD_CONFIRM: u8 = 0xd0;

const STATUS_READY: u8 = 0x80;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cycle {
    Read,
    ProgramData,
    EraseConfirm { offset: u64 },
    BufCount,
    BufData { remaining: u32 },
    BufConfirm,
}

pub struct CfiPflash {
    storage: Vec<u8>,
    cmd: u8,
    status: u8,
    cycle: Cycle,
    cfi: [u8; 0x60],
    block_size: u32,
    backing: Option<File>,
    durable: Vec<u8>,
    persistence_error: Option<String>,
    buffered_range: Option<(usize, usize)>,
}

impl Drop for CfiPflash {
    fn drop(&mut self) {
        if let Some(file) = &self.backing {
            let _ = file.unlock();
        }
    }
}

impl CfiPflash {
    pub fn new(storage: Vec<u8>, block_size: u32) -> Self {
        assert!(block_size != 0, "cfi block size");
        let len = storage.len() as u32;
        let blocks_per_device = (len / block_size).max(1);
        let mut cfi = [0u8; 0x60];
        cfi[0x10] = b'Q';
        cfi[0x11] = b'R';
        cfi[0x12] = b'Y';
        // Primary algorithm: Intel (1)
        cfi[0x13] = 0x01;
        cfi[0x14] = 0x00;
        cfi[0x1b] = 0x27;
        cfi[0x1c] = 0x36;
        cfi[0x1f] = 0x07;
        cfi[0x20] = 0x07;
        cfi[0x21] = 0x0a;
        cfi[0x23] = 0x04;
        cfi[0x24] = 0x04;
        cfi[0x25] = 0x04;
        // JEDEC device size is log2. 540672 is not a power of two; floor(log2)
        // is 19. next_power_of_two would claim 1 MiB and overlap the code flash.
        let size_log2 = if len == 0 {
            0
        } else {
            (31 - len.leading_zeros()) as u8
        };
        cfi[0x27] = size_log2;
        cfi[0x28] = 0x02; // x8/x16
        cfi[0x2a] = 0x08; // max buffered write = 256 bytes
        cfi[0x2c] = 0x01; // one erase region
        let nblocks = blocks_per_device.saturating_sub(1);
        cfi[0x2d] = (nblocks & 0xff) as u8;
        cfi[0x2e] = ((nblocks >> 8) & 0xff) as u8;
        let bsz = block_size / 256;
        cfi[0x2f] = (bsz & 0xff) as u8;
        cfi[0x30] = ((bsz >> 8) & 0xff) as u8;

        Self {
            storage,
            cmd: CMD_READ_ARRAY,
            status: STATUS_READY,
            cycle: Cycle::Read,
            cfi,
            block_size,
            backing: None,
            durable: Vec::new(),
            persistence_error: None,
            buffered_range: None,
        }
    }

    /// Keep the template immutable; each VM owns a separately locked store.
    pub fn open(
        path: &std::path::Path,
        template: Vec<u8>,
        block_size: u32,
    ) -> Result<Self, String> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|e| format!("EFI variables {}: {e}", path.display()))?;
        file.try_lock()
            .map_err(|e| format!("EFI variable store is in use: {e}"))?;
        let len = file.metadata().map_err(|e| e.to_string())?.len();
        let storage = if len == 0 {
            file.write_all(&template)
                .and_then(|_| file.sync_all())
                .map_err(|e| e.to_string())?;
            template
        } else {
            if len != template.len() as u64 {
                return Err("EFI variable store has incorrect size".into());
            }
            let mut bytes = vec![0; template.len()];
            file.read_exact(&mut bytes).map_err(|e| e.to_string())?;
            bytes
        };
        let mut flash = Self::new(storage, block_size);
        flash.durable = flash.storage.clone();
        flash.backing = Some(file);
        Ok(flash)
    }

    fn persist(&mut self, start: usize, end: usize) {
        if let Some(file) = &self.backing {
            // OVMF programs long runs of erased bytes one word at a time.
            // Only skip writes known to match the last successful sync.
            if self.persistence_error.is_none()
                && self.durable[start..end] == self.storage[start..end]
            {
                return;
            }
            if let Err(e) = file
                .write_all_at(&self.storage[start..end], start as u64)
                .and_then(|_| file.sync_data())
            {
                self.status |= 0x30;
                self.persistence_error = Some(format!("EFI variable write failed: {e}"));
            } else {
                self.durable[start..end].copy_from_slice(&self.storage[start..end]);
            }
        }
    }

    fn set_read_array(&mut self) {
        self.cmd = CMD_READ_ARRAY;
        self.cycle = Cycle::Read;
    }

    fn write_storage(&mut self, offset: u64, data: u64, size: usize) {
        let off = offset as usize;
        if off >= self.storage.len() {
            self.status |= STATUS_READY | 0x10;
            return;
        }
        let bytes = data.to_le_bytes();
        for i in 0..size {
            if off + i < self.storage.len() {
                // NOR: programming only clears bits.
                self.storage[off + i] &= bytes[i];
            }
        }
        let end = (off + size).min(self.storage.len());
        if matches!(self.cycle, Cycle::BufData { .. }) {
            self.buffered_range = Some(match self.buffered_range {
                Some((start, previous_end)) => (start.min(off), previous_end.max(end)),
                None => (off, end),
            });
        } else {
            self.persist(off, end);
        }
        if self.persistence_error.is_none() {
            self.status = STATUS_READY;
        } else {
            self.status |= STATUS_READY;
        }
    }

    fn erase_block(&mut self, offset: u64) {
        let Some(off) = usize::try_from(offset).ok() else {
            self.status = STATUS_READY | 0x20;
            return;
        };
        let bs = self.block_size as usize;
        if bs == 0 || off >= self.storage.len() {
            self.status = STATUS_READY | 0x20;
            return;
        }
        let base = (off / bs) * bs;
        let Some(end) = base.checked_add(bs) else {
            self.status = STATUS_READY | 0x20;
            return;
        };
        // One confirm erases one block. A span past the image is not a partial erase.
        if end > self.storage.len() {
            self.status = STATUS_READY | 0x20;
            return;
        }
        for b in &mut self.storage[base..end] {
            *b = 0xff;
        }
        self.persist(base, end);
        if self.persistence_error.is_none() {
            self.status = STATUS_READY;
        } else {
            self.status |= STATUS_READY;
        }
    }

    fn cfi_byte(&self, offset: u64) -> u8 {
        let idx = (offset as usize) & 0xff;
        if idx < self.cfi.len() {
            self.cfi[idx]
        } else {
            0
        }
    }

    fn replicate_byte(val: u8, size: usize) -> u64 {
        let mut r = 0u64;
        for i in 0..size {
            r |= (val as u64) << (8 * i);
        }
        r
    }

    fn read_data(&self, offset: u64, size: usize) -> u64 {
        let off = offset as usize;
        let mut buf = [0u8; 8];
        for i in 0..size {
            if off + i < self.storage.len() {
                buf[i] = self.storage[off + i];
            }
        }
        u64::from_le_bytes(buf)
    }
}

impl MmioDevice for CfiPflash {
    fn shutdown(&mut self) -> Result<(), String> {
        if let Some(e) = &self.persistence_error {
            return Err(e.clone());
        }
        if let Some(file) = &self.backing {
            file.sync_all().map_err(|e| e.to_string())?;
        }
        Ok(())
    }
    fn read(&mut self, offset: u64, size: usize) -> u64 {
        let size = size.clamp(1, 8);
        match self.cmd {
            CMD_READ_ARRAY | CMD_READ_ARRAY_ALT => self.read_data(offset, size),
            CMD_STATUS | CMD_PROGRAM | CMD_PROGRAM_ALT | CMD_ERASE | CMD_WRITE_BUFFER => {
                Self::replicate_byte(self.status, size)
            }
            CMD_CFI_QUERY => Self::replicate_byte(self.cfi_byte(offset), size),
            CMD_DEVICE_ID => {
                let boff = (offset as usize) & 0xff;
                let b = match boff {
                    0 => 0x89, // Intel
                    1 => 0x18,
                    _ => 0x00,
                };
                Self::replicate_byte(b, size)
            }
            _ => self.read_data(offset, size),
        }
    }

    fn write(&mut self, offset: u64, data: u64, size: usize) {
        let size = size.clamp(1, 8);
        let cmd = (data & 0xff) as u8;

        match self.cycle {
            Cycle::ProgramData => {
                self.write_storage(offset, data, size);
                self.cmd = CMD_STATUS;
                self.cycle = Cycle::Read;
                return;
            }
            Cycle::EraseConfirm { offset: erase_off } => {
                if cmd == CMD_CONFIRM {
                    self.erase_block(erase_off);
                    self.cmd = CMD_STATUS;
                    self.cycle = Cycle::Read;
                } else if cmd == CMD_READ_ARRAY || cmd == CMD_READ_ARRAY_ALT {
                    self.set_read_array();
                } else {
                    self.status |= 0x20;
                    self.cmd = CMD_STATUS;
                    self.cycle = Cycle::Read;
                }
                return;
            }
            Cycle::BufCount => {
                let count = ((data & 0xffff) as u32).saturating_add(1);
                self.cycle = Cycle::BufData { remaining: count };
                self.cmd = CMD_WRITE_BUFFER;
                return;
            }
            Cycle::BufData { remaining } => {
                self.write_storage(offset, data, size);
                let done = remaining.saturating_sub(1);
                if done == 0 {
                    self.cycle = Cycle::BufConfirm;
                } else {
                    self.cycle = Cycle::BufData { remaining: done };
                }
                return;
            }
            Cycle::BufConfirm => {
                if cmd == CMD_CONFIRM {
                    // A buffered-program command is one durable operation.
                    // Syncing every word makes EDK2 variable initialization
                    // spend minutes in host fsync calls before BDS starts.
                    if let Some((start, end)) = self.buffered_range.take() {
                        self.persist(start, end);
                    }
                    self.status |= STATUS_READY;
                } else {
                    self.status |= 0x10;
                }
                self.cmd = CMD_STATUS;
                self.cycle = Cycle::Read;
                return;
            }
            Cycle::Read => {}
        }

        match cmd {
            CMD_READ_ARRAY | CMD_READ_ARRAY_ALT => self.set_read_array(),
            CMD_PROGRAM | CMD_PROGRAM_ALT => {
                self.cmd = cmd;
                self.cycle = Cycle::ProgramData;
            }
            CMD_ERASE => {
                self.cmd = cmd;
                self.cycle = Cycle::EraseConfirm { offset };
            }
            CMD_CLEAR_STATUS => {
                // OVMF reads the array byte back, then 0x70, and wants 0x00.
                self.status = 0x00;
                self.set_read_array();
            }
            CMD_STATUS => {
                self.cmd = CMD_STATUS;
                self.cycle = Cycle::Read;
            }
            CMD_DEVICE_ID => {
                self.cmd = CMD_DEVICE_ID;
                self.cycle = Cycle::Read;
            }
            CMD_CFI_QUERY => {
                self.cmd = CMD_CFI_QUERY;
                self.cycle = Cycle::Read;
            }
            CMD_WRITE_BUFFER => {
                self.buffered_range = None;
                self.cmd = CMD_WRITE_BUFFER;
                self.cycle = Cycle::BufCount;
            }
            0xf0 => self.set_read_array(),
            _ => self.set_read_array(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn buffered_program_persists_on_confirm_at_data_addresses() {
        let dir = crate::test_support::TestDir::new();
        let path = dir.path("buffered-vars");
        let mut flash = CfiPflash::open(&path, vec![0xff; 0x40000], 4096).unwrap();
        // Two x16 chips: EDK2 duplicates the command/count in both lanes.
        flash.write(0, 0x00e8_00e8, 4);
        flash.write(0, 0x0001_0001, 4); // two words
        flash.write(0x100, 0x12345678, 4);
        flash.write(0x104, 0xabcdef01, 4);
        let before = std::fs::read(&path).unwrap();
        assert_eq!(&before[0x100..0x108], &[0xff; 8]);
        flash.write(0, 0x00d0_00d0, 4);
        let after = std::fs::read(&path).unwrap();
        assert_eq!(&after[0..8], &[0xff; 8]);
        assert_eq!(
            &after[0x100..0x108],
            &[0x78, 0x56, 0x34, 0x12, 0x01, 0xef, 0xcd, 0xab]
        );
        flash.shutdown().unwrap();
        drop(flash);
        let mut reopened = CfiPflash::open(&path, vec![0xff; 0x40000], 4096).unwrap();
        assert_eq!(reopened.read(0x100, 8), 0xabcdef0112345678);
    }

    #[test]
    fn variables_survive_reopen_and_store_is_exclusive() {
        let dir = crate::test_support::TestDir::new();
        let path = dir.path("vars");
        let mut flash = CfiPflash::open(&path, vec![0xff; 0x40000], 4096).unwrap();
        assert!(CfiPflash::open(&path, vec![0xff; 0x40000], 4096).is_err());
        flash.write(0, CMD_PROGRAM as u64, 4);
        flash.write(0x100, 0x12345678, 4);
        flash.shutdown().unwrap();
        drop(flash);
        let mut flash = CfiPflash::open(&path, vec![0xff; 0x40000], 4096).unwrap();
        assert_eq!(flash.read(0x100, 4), 0x12345678);
        flash.write(0, CMD_ERASE as u64, 4);
        flash.write(0, CMD_CONFIRM as u64, 4);
        drop(flash);
        let mut flash = CfiPflash::open(&path, vec![0xff; 0x40000], 4096).unwrap();
        assert_eq!(flash.read(0x100, 4), 0xffffffff);
    }

    #[test]
    fn programmed_byte_survives_reopen_and_4k_erase_keeps_fv_header() {
        const VARS_LEN: usize = 540672;
        let dir = crate::test_support::TestDir::new();
        let path = dir.path("ovmf.vars.fd");
        let mut template = vec![0xff; VARS_LEN];
        // EFI firmware-volume signature. It lives in the first 4 KiB block.
        template[0x28..0x2c].copy_from_slice(b"_FVH");
        let mut flash = CfiPflash::open(&path, template, 4096).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), VARS_LEN as u64);
        flash.write(0x2100, CMD_PROGRAM as u64, 1);
        flash.write(0x2100, 0x3c, 1);
        flash.shutdown().unwrap();
        drop(flash);

        let mut flash = CfiPflash::open(&path, vec![0xff; VARS_LEN], 4096).unwrap();
        assert_eq!(flash.read(0x2100, 1) & 0xff, 0x3c);
        let header = flash.storage[..0x1000].to_vec();
        assert_eq!(&header[0x28..0x2c], b"_FVH");
        flash.write(0x1000, CMD_ERASE as u64, 1);
        flash.write(0x1000, CMD_CONFIRM as u64, 1);
        flash.shutdown().unwrap();
        drop(flash);

        let image = std::fs::read(&path).unwrap();
        assert_eq!(&image[..0x1000], header.as_slice());
        assert_eq!(image[0x1000..0x2000].len(), 4096);
        assert!(image[0x1000..0x2000].iter().all(|&b| b == 0xff));
        assert_eq!(image[0x2100], 0x3c);
        let mut flash = CfiPflash::open(&path, vec![0xff; VARS_LEN], 4096).unwrap();
        assert_eq!(flash.read(0x2100, 1) & 0xff, 0x3c);
        assert_eq!(
            flash.read(0x28, 4) & 0xffff_ffff,
            u32::from_le_bytes(*b"_FVH") as u64
        );
    }

    #[test]
    fn erase_clears_one_4k_block_of_ovmf_vars() {
        const VARS_LEN: usize = 540672;
        let mut flash = CfiPflash::new(vec![0xa5; VARS_LEN], 4096);
        assert_eq!(flash.block_size, 4096);
        flash.write(0, 0x98, 1);
        assert_eq!(flash.read(0x27, 1), 19);
        assert_eq!(flash.read(0x2c, 1), 1);
        assert_eq!(flash.read(0x2d, 1), 0x83);
        assert_eq!(flash.read(0x2e, 1), 0x00);
        assert_eq!(flash.read(0x2f, 1), 0x10);
        assert_eq!(flash.read(0x30, 1), 0x00);
        let blocks = (flash.read(0x2d, 1) as u32 | ((flash.read(0x2e, 1) as u32) << 8)) + 1;
        let region = (flash.read(0x2f, 1) as u32 | ((flash.read(0x30, 1) as u32) << 8)) * 256;
        assert_eq!(blocks, 132);
        assert_eq!(blocks * region, VARS_LEN as u32);
        assert_eq!(blocks * flash.block_size, VARS_LEN as u32);

        flash.write(0x1000, 0x20, 1);
        flash.write(0x1000, 0xd0, 1);
        assert!(flash.storage[0x1000..0x2000].iter().all(|&b| b == 0xff));
        assert!(flash.storage[..0x1000].iter().all(|&b| b == 0xa5));
        assert!(flash.storage[0x2000..].iter().all(|&b| b == 0xa5));
        assert_eq!(flash.status & 0xa0, 0x80);
    }

    #[test]
    fn qemu_flash_detected_accepts_clear_status_and_program() {
        let mut flash = CfiPflash::new(vec![0xff; 540672], 4096);
        assert_eq!(flash.read(0, 1), 0xff);
        flash.write(0, 0x50, 1);
        assert_eq!(flash.read(0, 1), 0xff);
        assert_eq!(flash.storage[0], 0xff);
        flash.write(0, 0x70, 1);
        assert_eq!(flash.read(0, 1), 0x00);
        flash.write(0, 0x10, 1);
        flash.write(0, 0xff, 1);
        flash.write(0, 0x70, 1);
        let status = flash.read(0, 1);
        assert_eq!(status & 0x10, 0);
        assert_eq!(status & 0x80, 0x80);
        flash.write(0, 0xff, 1);
        assert_eq!(flash.read(0, 1), 0xff);
    }
}
