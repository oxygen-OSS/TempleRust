//! Unified graphics layer.
//!
//! Prefers the VBE linear framebuffer chosen by the bootloader (16/24/32 bpp)
//! and falls back to the planar VGA mode 12h driver if VBE was unavailable.
//! Everything here works in raw pixels; text is drawn with a scaled bitmap
//! font whose metrics are derived from the current screen resolution.

use core::cell::UnsafeCell;

use crate::boot_info;
use crate::font;
use crate::vga;

/// Pick an integer bitmap-font scale for the resolution: 2x on HD/FHD
/// screens (>= 1280x720), native 1x on smaller screens.
fn compute_font_scale(w: usize, h: usize) -> usize {
    if w >= 1280 && h >= 720 { 2 } else { 1 }
}

/// Standard VGA 16-colour palette as 0x00RRGGBB.
const PALETTE: [u32; 16] = [
    0x000000, 0x0000aa, 0x00aa00, 0x00aaaa, 0xaa0000, 0xaa00aa, 0xaa5500, 0xaaaaaa,
    0x555555, 0x5555ff, 0x55ff55, 0x55ffff, 0xff5555, 0xff55ff, 0xffff55, 0xffffff,
];

/// Dedicated 16 MiB pixel backbuffer in identity-mapped RAM above 16 MiB
/// (QEMU boots with 64 MiB; stage 2 identity-maps 4 GiB).
const BACKBUF_ADDR: usize = 0x0100_0000;
const BACKBUF_BYTES: usize = 0x0100_0000;

struct Mode {
    addr: usize,
    draw_addr: usize,
    width: usize,
    height: usize,
    pitch: usize,
    bpp: usize,
    scale: usize,
    linear: bool,
    backbuf_on: bool,
}

struct SyncCell<T>(UnsafeCell<T>);
unsafe impl<T> Sync for SyncCell<T> {}

static MODE: SyncCell<Mode> = SyncCell(UnsafeCell::new(Mode {
    addr: 0,
    draw_addr: 0,
    width: 640,
    height: 480,
    pitch: 80,
    bpp: 4,
    scale: 1,
    linear: false,
    backbuf_on: false,
}));

fn m() -> *mut Mode {
    MODE.0.get()
}

pub fn init() {
    let bi = boot_info();
    unsafe {
        let p = m();
        if bi.flags & 1 != 0 && bi.fb_addr != 0 && bi.fb_bpp != 0 {
            (*p).addr = bi.fb_addr as usize;
            (*p).draw_addr = bi.fb_addr as usize;
            (*p).width = bi.fb_width as usize;
            (*p).height = bi.fb_height as usize;
            (*p).pitch = bi.fb_pitch as usize;
            (*p).bpp = bi.fb_bpp as usize;
            (*p).linear = true;
            (*p).backbuf_on = false;
        } else {
            (*p).addr = 0xa0000;
            (*p).draw_addr = 0xa0000;
            (*p).width = vga::WIDTH;
            (*p).height = vga::HEIGHT;
            (*p).pitch = vga::WIDTH / 8;
            (*p).bpp = 4;
            (*p).linear = false;
            (*p).backbuf_on = false;
        }
        (*p).scale = compute_font_scale((*p).width, (*p).height);
    }

    if unsafe { (*m()).linear } {
        fill_rect(0, 0, width(), height(), 1); // blue
    } else {
        vga::init();
    }
}

pub fn width() -> usize {
    unsafe { (*m()).width }
}

pub fn height() -> usize {
    unsafe { (*m()).height }
}

/// Integer scale factor of the bitmap font (1 or 2).
pub fn font_scale() -> usize {
    unsafe { (*m()).scale }
}

/// Width in pixels of one monospaced glyph.
pub fn font_w() -> usize {
    font_scale() * 8
}

/// Height in pixels of one monospaced glyph.
pub fn font_h() -> usize {
    font_scale() * 16
}

/// Height of desktop panel / window title bars in pixels.
pub fn bar_h() -> usize {
    font_h() + 8
}

pub fn is_linear() -> bool {
    unsafe { (*m()).linear }
}

pub fn bpp() -> usize {
    unsafe { (*m()).bpp }
}

pub fn pitch() -> usize {
    unsafe { (*m()).pitch }
}

pub fn begin_frame() {
    unsafe {
        let p = m();
        if (*p).linear && (*p).bpp == 32 && (*p).height.saturating_mul((*p).width * 4) <= BACKBUF_BYTES {
            (*p).draw_addr = BACKBUF_ADDR;
            (*p).backbuf_on = true;
        }
    }
}

pub fn present() {
    unsafe {
        let p = m();
        if (*p).backbuf_on {
            let w_bytes = (*p).width * 4;
            let src_pitch = w_bytes;
            let dst_pitch = (*p).pitch;
            for y in 0..(*p).height {
                let src = (BACKBUF_ADDR + y * src_pitch) as *const u8;
                let dst = ((*p).addr + y * dst_pitch) as *mut u8;
                core::ptr::copy_nonoverlapping(src, dst, w_bytes);
            }
            (*p).draw_addr = (*p).addr;
            (*p).backbuf_on = false;
        }
    }
}

unsafe fn fill_span(x: usize, y: usize, w: usize, rgb: u32) {
    let p = m();
    if w == 0 || y >= (*p).height {
        return;
    }
    let x0 = x.min((*p).width);
    let x1 = x.saturating_add(w).min((*p).width);
    if x0 >= x1 {
        return;
    }
    let stride = if (*p).backbuf_on { (*p).width * 4 } else { (*p).pitch };
    let base = (*p).draw_addr + y * stride;
    match (*p).bpp {
        32 => {
            let dst = (base + x0 * 4) as *mut u32;
            for i in 0..(x1 - x0) {
                core::ptr::write_unaligned(dst.add(i), rgb);
            }
        }
        24 => {
            let dst = (base + x0 * 3) as *mut u8;
            let b = rgb as u8;
            let g = (rgb >> 8) as u8;
            let r = (rgb >> 16) as u8;
            for i in 0..(x1 - x0) {
                let o = i * 3;
                core::ptr::write_unaligned(dst.add(o), b);
                core::ptr::write_unaligned(dst.add(o + 1), g);
                core::ptr::write_unaligned(dst.add(o + 2), r);
            }
        }
        16 => {
            let r = (rgb >> 16) & 0xff;
            let g = (rgb >> 8) & 0xff;
            let b = rgb & 0xff;
            let v = (((r >> 3) << 11) | ((g >> 2) << 5) | (b >> 3)) as u16;
            let dst = (base + x0 * 2) as *mut u16;
            for i in 0..(x1 - x0) {
                core::ptr::write_unaligned(dst.add(i), v);
            }
        }
        _ => {}
    }
}

pub fn fill_rect(x: usize, y: usize, w: usize, h: usize, color: u8) {
    let p = unsafe { &*m() };
    if !p.linear {
        vga::fill_rect(x, y, w, h, color);
        return;
    }
    if w == 0 || h == 0 {
        return;
    }
    let rgb = PALETTE[(color & 0x0f) as usize];
    let y0 = y.min(p.height);
    let y1 = y.saturating_add(h).min(p.height);
    for yy in y0..y1 {
        unsafe {
            fill_span(x, yy, w, rgb);
        }
    }
}

/// Blit an 8-bit palette-indexed surface (row stride `w`) at framebuffer
/// pixel position (`x`, `y`). Negative positions are clipped.
pub fn blit_indexed(x: isize, y: isize, w: usize, h: usize, src: *const u8) {
    if w == 0 || h == 0 || src.is_null() {
        return;
    }
    let p = unsafe { &*m() };
    let fw = p.width as isize;
    let fh = p.height as isize;
    let sx0 = (-x).max(0).min(w as isize) as usize;
    let sy0 = (-y).max(0).min(h as isize) as usize;
    let sx1 = (fw - x).max(0).min(w as isize) as usize;
    let sy1 = (fh - y).max(0).min(h as isize) as usize;
    if sx0 >= sx1 || sy0 >= sy1 {
        return;
    }

    if !p.linear {
        // Planar VGA fallback: emit horizontal runs of equal palette index.
        for row in sy0..sy1 {
            let dy = (y + row as isize) as usize;
            let srow = unsafe { src.add(row * w) };
            let mut col = sx0;
            while col < sx1 {
                let c = unsafe { *srow.add(col) } & 0x0f;
                let start = col;
                col += 1;
                while col < sx1 && (unsafe { *srow.add(col) } & 0x0f) == c {
                    col += 1;
                }
                let dx = (x + start as isize) as usize;
                vga::fill_rect(dx, dy, col - start, 1, c);
            }
        }
        return;
    }

    let stride = if p.backbuf_on { p.width * 4 } else { p.pitch };
    let dst_x = (x + sx0 as isize) as usize;
    let row_bytes = sx1 - sx0;

    match p.bpp {
        32 => {
            for row in sy0..sy1 {
                let dy = (y + row as isize) as usize;
                let srow = unsafe { src.add(row * w + sx0) };
                let dst = (p.draw_addr + dy * stride + dst_x * 4) as *mut u32;
                for i in 0..row_bytes {
                    let c = (unsafe { *srow.add(i) } & 0x0f) as usize;
                    unsafe { core::ptr::write_unaligned(dst.add(i), PALETTE[c]) };
                }
            }
        }
        24 => {
            for row in sy0..sy1 {
                let dy = (y + row as isize) as usize;
                let srow = unsafe { src.add(row * w + sx0) };
                let dst = (p.draw_addr + dy * stride + dst_x * 3) as *mut u8;
                for i in 0..row_bytes {
                    let c = (unsafe { *srow.add(i) } & 0x0f) as usize;
                    let rgb = PALETTE[c];
                    let o = i * 3;
                    unsafe {
                        core::ptr::write_unaligned(dst.add(o), rgb as u8);
                        core::ptr::write_unaligned(dst.add(o + 1), (rgb >> 8) as u8);
                        core::ptr::write_unaligned(dst.add(o + 2), (rgb >> 16) as u8);
                    }
                }
            }
        }
        16 => {
            let mut pal16 = [0u16; 16];
            for (i, &rgb) in PALETTE.iter().enumerate() {
                let r = (rgb >> 16) & 0xff;
                let g = (rgb >> 8) & 0xff;
                let b = rgb & 0xff;
                pal16[i] = (((r >> 3) << 11) | ((g >> 2) << 5) | (b >> 3)) as u16;
            }
            for row in sy0..sy1 {
                let dy = (y + row as isize) as usize;
                let srow = unsafe { src.add(row * w + sx0) };
                let dst = (p.draw_addr + dy * stride + dst_x * 2) as *mut u16;
                for i in 0..row_bytes {
                    let c = (unsafe { *srow.add(i) } & 0x0f) as usize;
                    unsafe { core::ptr::write_unaligned(dst.add(i), pal16[c]) };
                }
            }
        }
        _ => {}
    }
}

// --- runtime mode change ------------------------------------------------------
//
// The Bochs/QEMU VBE "dispi" registers (port 0x1CE index / 0x1CF data) can be
// reprogrammed directly from ring 0, no BIOS round-trip needed. The linear
// framebuffer base stays fixed, so only the scanout geometry and pitch change.

const DISPI_INDEX: u16 = 0x1ce;
const DISPI_DATA: u16 = 0x1cf;
const DISPI_XRES: u16 = 1;
const DISPI_YRES: u16 = 2;
const DISPI_BPP: u16 = 3;
const DISPI_ENABLE: u16 = 4;
const DISPI_VIRT_W: u16 = 6;
const DISPI_VIRT_H: u16 = 7;
const DISPI_ENABLED: u16 = 0x01;
// keep fb contents & tell the LFB is the visible region
const DISPI_NOCLEARMEM: u16 = 0x20;
const DISPI_LFB: u16 = 0x40;

fn dispi_write(index: u16, val: u16) {
    unsafe {
        // The Bochs/QEMU VBE dispi ports are 16-bit registers (outw), even
        // for the index port; byte-wide index writes are ignored by QEMU.
        core::arch::asm!("out dx, ax",
            in("dx") DISPI_INDEX, in("ax") index,
            options(nomem, nostack, preserves_flags));
        core::arch::asm!("out dx, ax",
            in("dx") DISPI_DATA, in("ax") val,
            options(nomem, nostack, preserves_flags));
    }
}

/// Clamp requested resolution to the supported linear framebuffer range;
/// keep the width a multiple of 8 as the hardware expects.
pub const MIN_W: usize = 320;
pub const MAX_W: usize = 1920;
pub const MIN_H: usize = 200;
pub const MAX_H: usize = 1080;

/// Reset the stored cursor position to a valid spot on the current screen.
pub fn clamp_mouse() {
    crate::mouse::clamp_to_screen();
}

/// Switch the linear framebuffer backend to `w`x`h` at runtime. Returns false
/// when unsupported (planar VGA fallback) or out of the supported range.
pub fn set_resolution(w: usize, h: usize) -> bool {
    if !(unsafe { (*m()).linear }) {
        return false;
    }
    let w = w.clamp(MIN_W, MAX_W) & !7;
    let h = h.clamp(MIN_H, MAX_H);
    if w < MIN_W || h < MIN_H {
        return false;
    }
    unsafe {
        let p = m();
        if (*p).width == w && (*p).height == h {
            return true;
        }
        // disable, program, re-enable: the sequence the hardware expects
        dispi_write(DISPI_ENABLE, 0);
        dispi_write(DISPI_XRES, w as u16);
        dispi_write(DISPI_YRES, h as u16);
        dispi_write(DISPI_BPP, 32);
        dispi_write(DISPI_VIRT_W, w as u16);
        dispi_write(DISPI_VIRT_H, h as u16);
        dispi_write(DISPI_ENABLE, DISPI_ENABLED | DISPI_NOCLEARMEM | DISPI_LFB);

        (*p).width = w;
        (*p).height = h;
        (*p).pitch = w * 4;
        (*p).bpp = 32;
        (*p).scale = compute_font_scale(w, h);
    }
    // Keep the HolyC app ABI in sync so blobs see the new geometry.
    unsafe {
        crate::hcapi::HC_FBW = w as u32;
        crate::hcapi::HC_FBH = h as u32;
        crate::hcapi::HC_FBPITCH = (w * 4) as u32;
    }
    true
}

/// Width of `text` in pixels at the current font scale.
pub fn text_width_px(text: &str) -> usize {
    text.len() * font_w()
}

/// Draw `text` at pixel position (`x`, `y`) in the foreground colour,
/// leaving the existing background pixels untouched.
pub fn draw_text_px(x: usize, y: usize, text: &str, color: u8) {
    let fw = font_w();
    for (i, b) in text.bytes().enumerate() {
        draw_glyph_px(x + i * fw, y, b, color);
    }
}

/// Draw at most `max_w` pixels worth of text at (`x`, `y`).
pub fn draw_text_clipped_px(x: usize, y: usize, max_w: usize, text: &str, color: u8) {
    let fw = font_w();
    if fw == 0 || max_w < fw {
        return;
    }
    let n = (max_w / fw).min(text.len());
    for (i, b) in text.bytes().take(n).enumerate() {
        draw_glyph_px(x + i * fw, y, b, color);
    }
}

/// Right-align `text` so it ends at `right_x`.
pub fn draw_text_right_px(right_x: usize, y: usize, text: &str, color: u8) {
    let w = text_width_px(text);
    let x = right_x.saturating_sub(w);
    draw_text_px(x, y, text, color);
}

/// Draw one glyph at text-grid position (`col`, `row`). Used by the
/// fullscreen console and the HolyC `Glyph` API.
pub fn draw_glyph(col: usize, row: usize, ch: u8, color: u8) {
    draw_glyph_px(col * font_w(), row * font_h(), ch, color);
}

/// Draw one glyph at exact pixel coordinates (`x`, `y`) in the foreground
/// colour. The caller is responsible for painting the background.
pub fn draw_glyph_px(x: usize, y: usize, ch: u8, color: u8) {
    let p = unsafe { &*m() };
    if !p.linear {
        if x % 8 == 0 && y % 16 == 0 {
            vga::draw_glyph(x, y, ch, color);
        } else {
            let g = font::glyph(ch);
            for gy in 0..16 {
                let bits = g[gy];
                if bits == 0 {
                    continue;
                }
                for gx in 0..8 {
                    if bits & (0x80 >> gx) != 0 {
                        vga::fill_rect(x + gx, y + gy, 1, 1, color);
                    }
                }
            }
        }
        return;
    }
    if x >= p.width || y >= p.height {
        return;
    }
    let scale = p.scale.max(1);
    let rgb = PALETTE[(color & 0x0f) as usize];
    let g = font::glyph(ch);
    for gy in 0..16 {
        let bits = g[gy];
        if bits == 0 {
            continue;
        }
        let py = y + gy * scale;
        if py >= p.height {
            break;
        }
        for gx in 0..8 {
            if bits & (0x80 >> gx) != 0 {
                let px = x + gx * scale;
                if px >= p.width {
                    continue;
                }
                let y_end = (py + scale).min(p.height);
                for yy in py..y_end {
                    unsafe {
                        fill_span(px, yy, scale, rgb);
                    }
                }
            }
        }
    }
}
