//! Guest framebuffer shared by `etc/ramfb` and the RFB server.
//!
//! The window is reserved at the top of guest RAM. `0x50000000` is not a
//! framebuffer GPA on this machine: RAM now starts at 0, so that constant
//! sits in ordinary memory, below the PCI hole at `0xC0000000`.

pub mod keysym;
pub mod vnc;

use std::sync::Mutex;

pub const FB_WIDTH: u32 = 1280;
pub const FB_HEIGHT: u32 = 720;
pub const FB_BPP: u32 = 4;
/// Bound the reservation and any later guest geometry to 256 MiB.
pub const FB_MAX_BYTES: u64 = 256 * 1024 * 1024;
/// DRM_FORMAT_XRGB8888 (`XR24`).
pub const XRGB8888: u32 = 0x3432_5258;
pub const RAMFB_CFG_LEN: usize = 28;

const FB_PAGE: u64 = 4096;
/// Usable RAM below 1 MiB is the real-mode window. The carve stays above it.
const HIGH_RAM: u64 = 0x10_0000;
/// PCI MMIO starts here. The window must end at or before this GPA.
const PCI_HOLE: u64 = 0xC000_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FramebufferConfig {
    pub gpa: u64,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub reg_size: u64,
}

impl FramebufferConfig {
    pub fn pixel_bytes(&self) -> usize {
        self.stride as usize * self.height as usize
    }
}

/// Active geometry. The reserved window stays put when the guest moves the scanout.
pub struct Ramfb {
    ram_end: u64,
    reserved_base: u64,
    reserved_len: u64,
    active: Mutex<FramebufferConfig>,
    gpu: std::sync::OnceLock<std::sync::Arc<FramePublisher>>,
}

impl Ramfb {
    pub fn reserve(ram_size: u64, width: u32, height: u32) -> Result<Self, String> {
        let (stride, bytes) = geometry(width, height)?;
        let reg_size =
            page_align(bytes).ok_or_else(|| "framebuffer reservation overflow".to_string())?;
        if reg_size > ram_size || ram_size > PCI_HOLE {
            return Err("framebuffer reservation does not fit in guest RAM".into());
        }
        let gpa = ram_size - reg_size;
        // Leave a non-empty usable range above 1 MiB so e820 does not collapse.
        if gpa <= HIGH_RAM {
            return Err("framebuffer reservation does not fit in guest RAM".into());
        }
        let cfg = FramebufferConfig {
            gpa,
            width,
            height,
            stride,
            reg_size,
        };
        Ok(Self {
            ram_end: ram_size,
            reserved_base: gpa,
            reserved_len: reg_size,
            active: Mutex::new(cfg),
            gpu: Default::default(),
        })
    }

    pub fn enable_gpu(&self, width: u32, height: u32) -> std::sync::Arc<FramePublisher> {
        self.gpu.get_or_init(|| std::sync::Arc::new(FramePublisher::new(width, height))).clone()
    }

    pub fn read_pixels(&self, mem: &crate::memory::GuestMemory, cfg: FramebufferConfig, dest: &mut [u8]) -> Result<(), String> {
        if self.gpu.get().is_some_and(|frames| frames.copy_published(dest)) { return Ok(()); }
        mem.read(cfg.gpa, dest)
    }

    pub fn config(&self) -> FramebufferConfig {
        if let Some(frames) = self.gpu.get().filter(|frames| frames.published()) {
            let (width, height) = frames.geometry();
            return FramebufferConfig { width, height, stride: width * 4, gpa: self.reserved_base, reg_size: self.reserved_len };
        }
        match self.active.lock() {
            Ok(cfg) => *cfg,
            Err(poisoned) => *poisoned.into_inner(),
        }
    }

    pub fn reserved_base(&self) -> u64 {
        self.reserved_base
    }

    pub fn reserved_len(&self) -> u64 {
        self.reserved_len
    }

    /// Guest replaced the 28-byte `etc/ramfb` blob. Out-of-range values are ignored.
    pub fn guest_wrote(&self, bytes: &[u8]) {
        let Some(cfg) = parse_guest(bytes, self.ram_end) else {
            return;
        };
        // A poisoned lock means a previous update panicked. Skip this one.
        let Ok(mut active) = self.active.lock() else {
            return;
        };
        *active = cfg;
    }
}

/// One damaged rectangle in a published scanout, in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DamageRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

struct PublishedFrame {
    width: u32,
    height: u32,
    stride: usize,
    pixels: Vec<u8>,
    published: bool,
    damage: Vec<DamageRect>,
    cursor: Option<PublishedCursor>,
}

struct PublishedCursor {
    x: u32,
    y: u32,
    hot_x: u32,
    hot_y: u32,
    width: u32,
    height: u32,
    opaque: bool,
    pixels: Vec<u8>,
}

/// Host-side scanout. VNC and the native window read this when it has been
/// published; otherwise they keep scanning the simple framebuffer.
pub struct FramePublisher {
    inner: Mutex<PublishedFrame>,
}

impl FramePublisher {
    pub fn new(width: u32, height: u32) -> Self {
        let stride = width as usize * 4;
        let pixels = vec![0u8; stride * height as usize];
        Self {
            inner: Mutex::new(PublishedFrame {
                width,
                height,
                stride,
                pixels,
                published: false,
                damage: Vec::new(),
                cursor: None,
            }),
        }
    }

    pub fn published(&self) -> bool { self.inner.lock().unwrap().published }

    pub fn geometry(&self) -> (u32, u32) {
        let frame = self.inner.lock().unwrap();
        (frame.width, frame.height)
    }

    /// Copy `src` into the scanout at `rect` and remember the rectangle.
    /// `src_stride` is the byte stride of `src`.
    pub fn blit(&self, rect: DamageRect, src: &[u8], src_stride: usize) {
        if rect.width == 0 || rect.height == 0 {
            return;
        }
        let mut frame = self.inner.lock().unwrap();
        if rect.x >= frame.width || rect.y >= frame.height {
            return;
        }
        let width = rect.width.min(frame.width - rect.x) as usize;
        let height = rect.height.min(frame.height - rect.y) as usize;
        let row_bytes = width * 4;
        if src_stride < row_bytes || height == 0 {
            return;
        }
        let need = src_stride
            .saturating_mul(height - 1)
            .saturating_add(row_bytes);
        if src.len() < need {
            return;
        }
        for row in 0..height {
            let src_off = row * src_stride;
            let dst_off = (rect.y as usize + row) * frame.stride + rect.x as usize * 4;
            frame.pixels[dst_off..dst_off + row_bytes]
                .copy_from_slice(&src[src_off..src_off + row_bytes]);
        }
        frame.published = true;
        let damage = DamageRect {
            x: rect.x,
            y: rect.y,
            width: width as u32,
            height: height as u32,
        };
        if frame.damage.len() >= 64 {
            let full = DamageRect {
                x: 0,
                y: 0,
                width: frame.width,
                height: frame.height,
            };
            frame.damage.clear();
            frame.damage.push(full);
        } else {
            frame.damage.push(damage);
        }
    }

    /// Copy the scanout when a flush has published it.
    pub fn copy_published(&self, dest: &mut [u8]) -> bool {
        let frame = self.inner.lock().unwrap();
        if !frame.published || dest.len() != frame.pixels.len() {
            return false;
        }
        dest.copy_from_slice(&frame.pixels);
        if let Some(cursor) = &frame.cursor {
            composite_cursor(dest, frame.width, frame.height, frame.stride, cursor);
        }
        true
    }

    /// Install a BGRA/BGRX cursor image and mark its covered area damaged.
    #[allow(clippy::too_many_arguments)]
    pub fn set_cursor(
        &self,
        x: u32,
        y: u32,
        hot_x: u32,
        hot_y: u32,
        width: u32,
        height: u32,
        opaque: bool,
        pixels: &[u8],
    ) {
        let Some(bytes) = (width as usize)
            .checked_mul(height as usize)
            .and_then(|count| count.checked_mul(4))
        else {
            return;
        };
        if width == 0 || height == 0 || pixels.len() < bytes {
            return;
        }
        let mut frame = self.inner.lock().unwrap();
        let (frame_width, frame_height) = (frame.width, frame.height);
        if let Some(old) = frame.cursor.take() {
            push_cursor_damage(&mut frame.damage, frame_width, frame_height, &old);
        }
        let cursor = PublishedCursor {
            x,
            y,
            hot_x,
            hot_y,
            width,
            height,
            opaque,
            pixels: pixels[..bytes].to_vec(),
        };
        push_cursor_damage(&mut frame.damage, frame_width, frame_height, &cursor);
        frame.cursor = Some(cursor);
    }

    /// Move the current cursor, damaging both its old and new locations.
    pub fn move_cursor(&self, x: u32, y: u32) {
        let mut frame = self.inner.lock().unwrap();
        let (frame_width, frame_height) = (frame.width, frame.height);
        let Some(mut cursor) = frame.cursor.take() else {
            return;
        };
        push_cursor_damage(&mut frame.damage, frame_width, frame_height, &cursor);
        cursor.x = x;
        cursor.y = y;
        push_cursor_damage(&mut frame.damage, frame_width, frame_height, &cursor);
        frame.cursor = Some(cursor);
    }

    /// Hide the current cursor and damage its previous location.
    pub fn clear_cursor(&self) {
        let mut frame = self.inner.lock().unwrap();
        let (frame_width, frame_height) = (frame.width, frame.height);
        if let Some(cursor) = frame.cursor.take() {
            push_cursor_damage(&mut frame.damage, frame_width, frame_height, &cursor);
        }
    }

    /// Drop the published scanout so frontends fall back to guest memory.
    pub fn clear(&self) {
        let mut frame = self.inner.lock().unwrap();
        frame.pixels.fill(0);
        frame.published = false;
        frame.damage.clear();
        frame.cursor = None;
    }

    /// Damage since the last take. `None` means nothing has been published.
    pub fn take_damage(&self) -> Option<Vec<DamageRect>> {
        let mut frame = self.inner.lock().unwrap();
        if !frame.published {
            return None;
        }
        Some(std::mem::take(&mut frame.damage))
    }
}

fn cursor_rect(
    cursor: &PublishedCursor,
    frame_width: u32,
    frame_height: u32,
) -> Option<DamageRect> {
    let left = i64::from(cursor.x) - i64::from(cursor.hot_x);
    let top = i64::from(cursor.y) - i64::from(cursor.hot_y);
    let right = left + i64::from(cursor.width);
    let bottom = top + i64::from(cursor.height);
    let x0 = left.max(0).min(i64::from(frame_width));
    let y0 = top.max(0).min(i64::from(frame_height));
    let x1 = right.max(0).min(i64::from(frame_width));
    let y1 = bottom.max(0).min(i64::from(frame_height));
    (x1 > x0 && y1 > y0).then_some(DamageRect {
        x: x0 as u32,
        y: y0 as u32,
        width: (x1 - x0) as u32,
        height: (y1 - y0) as u32,
    })
}

fn push_cursor_damage(
    damage: &mut Vec<DamageRect>,
    frame_width: u32,
    frame_height: u32,
    cursor: &PublishedCursor,
) {
    if damage.len() >= 64 {
        damage.clear();
        damage.push(DamageRect {
            x: 0,
            y: 0,
            width: frame_width,
            height: frame_height,
        });
        return;
    }
    if let Some(rect) = cursor_rect(cursor, frame_width, frame_height) {
        damage.push(rect);
    }
}

fn composite_cursor(
    dest: &mut [u8],
    frame_width: u32,
    frame_height: u32,
    stride: usize,
    cursor: &PublishedCursor,
) {
    let Some(rect) = cursor_rect(cursor, frame_width, frame_height) else {
        return;
    };
    let left = i64::from(cursor.x) - i64::from(cursor.hot_x);
    let top = i64::from(cursor.y) - i64::from(cursor.hot_y);
    for y in rect.y..rect.y + rect.height {
        for x in rect.x..rect.x + rect.width {
            let cursor_x = (i64::from(x) - left) as usize;
            let cursor_y = (i64::from(y) - top) as usize;
            let src_at = (cursor_y * cursor.width as usize + cursor_x) * 4;
            let dst_at = y as usize * stride + x as usize * 4;
            let alpha = if cursor.opaque {
                255
            } else {
                cursor.pixels[src_at + 3]
            };
            for channel in 0..3 {
                let source = u32::from(cursor.pixels[src_at + channel]);
                let target = u32::from(dest[dst_at + channel]);
                dest[dst_at + channel] =
                    ((source * u32::from(alpha) + target * u32::from(255 - alpha) + 127) / 255)
                        as u8;
            }
            dest[dst_at + 3] = 255;
        }
    }
}

pub fn parse_size(value: &str) -> Result<(u32, u32), String> {
    let (width, height) = value
        .split_once(['x', 'X'])
        .ok_or_else(|| "expected WIDTHxHEIGHT".to_string())?;
    if width.is_empty() || height.is_empty() || height.contains(['x', 'X']) {
        return Err("expected WIDTHxHEIGHT".into());
    }
    let width = width
        .parse::<u32>()
        .map_err(|_| "width must be an integer".to_string())?;
    let height = height
        .parse::<u32>()
        .map_err(|_| "height must be an integer".to_string())?;
    geometry(width, height)?;
    Ok((width, height))
}

/// Little-endian `RAMFBCfg`. OVMF writes the same fields big-endian; [`parse_guest`]
/// accepts either, chosen by which endianness makes the fourcc `XRGB8888`.
pub fn descriptor_bytes(cfg: &FramebufferConfig) -> [u8; RAMFB_CFG_LEN] {
    let mut out = [0u8; RAMFB_CFG_LEN];
    out[0..8].copy_from_slice(&cfg.gpa.to_le_bytes());
    out[8..12].copy_from_slice(&XRGB8888.to_le_bytes());
    out[16..20].copy_from_slice(&cfg.width.to_le_bytes());
    out[20..24].copy_from_slice(&cfg.height.to_le_bytes());
    out[24..28].copy_from_slice(&cfg.stride.to_le_bytes());
    out
}

fn geometry(width: u32, height: u32) -> Result<(u32, u64), String> {
    if width == 0 || height == 0 {
        return Err("width and height must be nonzero".into());
    }
    if width > u16::MAX as u32 || height > u16::MAX as u32 {
        return Err(format!(
            "display dimensions must fit the VNC protocol limit of {}x{}",
            u16::MAX,
            u16::MAX
        ));
    }
    let stride = width
        .checked_mul(FB_BPP)
        .ok_or_else(|| "framebuffer stride overflow".to_string())?;
    let bytes = u64::from(stride)
        .checked_mul(u64::from(height))
        .ok_or_else(|| "framebuffer size overflow".to_string())?;
    if bytes > FB_MAX_BYTES {
        return Err(format!(
            "framebuffer requires {} MiB; maximum is {} MiB",
            bytes.div_ceil(1024 * 1024),
            FB_MAX_BYTES / (1024 * 1024)
        ));
    }
    Ok((stride, bytes))
}

fn page_align(bytes: u64) -> Option<u64> {
    bytes
        .checked_add(FB_PAGE - 1)
        .map(|value| value & !(FB_PAGE - 1))
}

fn parse_guest(bytes: &[u8], ram_end: u64) -> Option<FramebufferConfig> {
    if bytes.len() != RAMFB_CFG_LEN || ram_end > PCI_HOLE {
        return None;
    }
    let fourcc_le = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    let fourcc_be = u32::from_be_bytes(bytes[8..12].try_into().ok()?);
    let big_endian = match (fourcc_le == XRGB8888, fourcc_be == XRGB8888) {
        (true, false) => false,
        (false, true) => true,
        _ => return None,
    };
    let read_u32 = |off: usize| -> Option<u32> {
        let raw = bytes.get(off..off + 4)?.try_into().ok()?;
        Some(if big_endian {
            u32::from_be_bytes(raw)
        } else {
            u32::from_le_bytes(raw)
        })
    };
    let read_u64 = |off: usize| -> Option<u64> {
        let raw = bytes.get(off..off + 8)?.try_into().ok()?;
        Some(if big_endian {
            u64::from_be_bytes(raw)
        } else {
            u64::from_le_bytes(raw)
        })
    };
    let addr = read_u64(0)?;
    let width = read_u32(16)?;
    let height = read_u32(20)?;
    let stride = read_u32(24)?;
    let (min_stride, _) = geometry(width, height).ok()?;
    if stride < min_stride {
        return None;
    }
    let bytes_len = u64::from(stride).checked_mul(u64::from(height))?;
    if bytes_len == 0 || bytes_len > FB_MAX_BYTES {
        return None;
    }
    if addr.checked_add(bytes_len)? > ram_end {
        return None;
    }
    let reg_size = page_align(bytes_len)?;
    Some(FramebufferConfig {
        gpa: addr,
        width,
        height,
        stride,
        reg_size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserve_sits_at_the_top_of_ram_not_the_arm_gpa() {
        let ram = 64 * 1024 * 1024;
        let fb = Ramfb::reserve(ram, FB_WIDTH, FB_HEIGHT).unwrap();
        let cfg = fb.config();
        assert_eq!(cfg.width, 1280);
        assert_eq!(cfg.height, 720);
        assert_eq!(cfg.stride, 1280 * 4);
        assert_eq!(cfg.gpa + cfg.reg_size, ram);
        assert_ne!(cfg.gpa, 0x5000_0000);
        assert!(cfg.gpa > HIGH_RAM);
        assert_eq!(fb.reserved_base(), cfg.gpa);
        assert_eq!(fb.reserved_len(), cfg.reg_size);
        let raw = descriptor_bytes(&cfg);
        assert_eq!(u64::from_le_bytes(raw[0..8].try_into().unwrap()), cfg.gpa);
        assert_eq!(u32::from_le_bytes(raw[8..12].try_into().unwrap()), XRGB8888);
    }

    #[test]
    fn geometry_rejects_invalid_or_excessive_sizes() {
        assert!(parse_size("0x720").unwrap_err().contains("nonzero"));
        assert!(parse_size("65536x1").unwrap_err().contains("VNC"));
        assert!(
            parse_size("16384x16384")
                .unwrap_err()
                .contains("maximum is 256 MiB")
        );
        assert!(parse_size("1280").unwrap_err().contains("WIDTHxHEIGHT"));
        assert!(Ramfb::reserve(128 * 1024 * 1024, 8000, 8000).is_err());
        assert_eq!(parse_size("1920x1080").unwrap(), (1920, 1080));
    }

    #[test]
    fn guest_write_switches_endianness_only_when_the_fourcc_matches() {
        let ram = 8 * 1024 * 1024;
        let fb = Ramfb::reserve(ram, 64, 64).unwrap();
        let initial = fb.config();
        let mut le = descriptor_bytes(&initial);
        le[16..20].copy_from_slice(&32u32.to_le_bytes());
        le[20..24].copy_from_slice(&16u32.to_le_bytes());
        le[24..28].copy_from_slice(&128u32.to_le_bytes());
        le[0..8].copy_from_slice(&0x20_0000u64.to_le_bytes());
        fb.guest_wrote(&le);
        assert_eq!(fb.config().gpa, 0x20_0000);
        assert_eq!(fb.config().width, 32);
        assert_eq!(fb.config().stride, 128);

        let mut be = [0u8; 28];
        be[0..8].copy_from_slice(&0x30_0000u64.to_be_bytes());
        be[8..12].copy_from_slice(&XRGB8888.to_be_bytes());
        be[16..20].copy_from_slice(&8u32.to_be_bytes());
        be[20..24].copy_from_slice(&8u32.to_be_bytes());
        be[24..28].copy_from_slice(&32u32.to_be_bytes());
        fb.guest_wrote(&be);
        assert_eq!(fb.config().gpa, 0x30_0000);
        assert_eq!(fb.config().width, 8);

        be[8..12].copy_from_slice(&0u32.to_be_bytes());
        fb.guest_wrote(&be);
        assert_eq!(fb.config().gpa, 0x30_0000);
        be[0..8].copy_from_slice(&ram.to_be_bytes());
        be[8..12].copy_from_slice(&XRGB8888.to_be_bytes());
        fb.guest_wrote(&be);
        assert_eq!(fb.config().gpa, 0x30_0000);
        assert_eq!(fb.reserved_base(), initial.gpa);
    }
}
