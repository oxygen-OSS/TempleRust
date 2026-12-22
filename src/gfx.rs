//! Pixel surface drawing for WM application windows.
//!
//! A surface is a flat 8-bit palette-index buffer with its own pixel width
//! and height. Apps draw in raw pixel coordinates; the WM blits the surface
//! into the composited framebuffer and clips it to the window rectangle.

use crate::fb;
use crate::font;

static mut TGT: *mut u8 = core::ptr::null_mut();
static mut TGT_W: usize = 0;
static mut TGT_H: usize = 0;

#[inline]
fn tgt() -> *mut u8 {
    unsafe { core::ptr::addr_of!(TGT).read() }
}

#[inline]
fn dims() -> (usize, usize) {
    unsafe {
        (
            *core::ptr::addr_of!(TGT_W),
            *core::ptr::addr_of!(TGT_H),
        )
    }
}

pub fn begin(ptr: *mut u8, w: usize, h: usize) {
    unsafe {
        core::ptr::addr_of_mut!(TGT).write(ptr);
        core::ptr::addr_of_mut!(TGT_W).write(w);
        core::ptr::addr_of_mut!(TGT_H).write(h);
    }
}

pub fn end() {
    unsafe {
        core::ptr::addr_of_mut!(TGT).write(core::ptr::null_mut());
        core::ptr::addr_of_mut!(TGT_W).write(0);
        core::ptr::addr_of_mut!(TGT_H).write(0);
    }
}

/// Snapshot the current target so nested UI work (opening another window
/// from inside an app frame) can restore it afterwards.
pub fn save() -> (*mut u8, usize, usize) {
    let (w, h) = dims();
    (tgt(), w, h)
}

pub fn restore(saved: (*mut u8, usize, usize)) {
    begin(saved.0, saved.1, saved.2);
}

pub fn width() -> usize {
    dims().0
}

pub fn height() -> usize {
    dims().1
}

pub fn font_w() -> usize {
    fb::font_w()
}

pub fn font_h() -> usize {
    fb::font_h()
}

pub fn fill_rect(x: usize, y: usize, w: usize, h: usize, color: u8) {
    let ptr = tgt();
    if ptr.is_null() || w == 0 || h == 0 {
        return;
    }
    let (sw, sh) = dims();
    if x >= sw || y >= sh {
        return;
    }
    let x0 = x;
    let x1 = x.saturating_add(w).min(sw);
    let y0 = y;
    let y1 = y.saturating_add(h).min(sh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let c = color & 0x0f;
    for yy in y0..y1 {
        unsafe {
            core::ptr::write_bytes(ptr.add(yy * sw + x0), c, x1 - x0);
        }
    }
}

pub fn clear(color: u8) {
    let (w, h) = dims();
    fill_rect(0, 0, w, h, color);
}

fn glyph_pixels(x: usize, y: usize, ch: u8, color: u8) {
    let ptr = tgt();
    if ptr.is_null() {
        return;
    }
    let (sw, sh) = dims();
    if x >= sw || y >= sh {
        return;
    }
    let scale = fb::font_scale().max(1);
    let c = color & 0x0f;
    let g = font::glyph(ch);
    for gy in 0..16 {
        let bits = g[gy];
        if bits == 0 {
            continue;
        }
        let py = y + gy * scale;
        if py >= sh {
            break;
        }
        for gx in 0..8 {
            if bits & (0x80 >> gx) == 0 {
                continue;
            }
            let px = x + gx * scale;
            if px >= sw {
                continue;
            }
            let y_end = (py + scale).min(sh);
            for yy in py..y_end {
                let row = unsafe { ptr.add(yy * sw) };
                let x_end = (px + scale).min(sw);
                for xx in px..x_end {
                    unsafe {
                        *row.add(xx) = c;
                    }
                }
            }
        }
    }
}

/// Draw one glyph and paint its glyph rectangle with `bg` first.
pub fn draw_char(x: usize, y: usize, ch: u8, fg: u8, bg: u8) {
    let fw = fb::font_w();
    let fh = fb::font_h();
    fill_rect(x, y, fw, fh, bg);
    if ch != b' ' {
        glyph_pixels(x, y, ch, fg);
    }
}

/// Draw text at pixel position (`x`, `y`), one monospaced glyph per byte.
pub fn draw_text(x: usize, y: usize, text: &str, fg: u8, bg: u8) {
    let fw = fb::font_w();
    if fw == 0 {
        return;
    }
    let (sw, _) = dims();
    if x >= sw {
        return;
    }
    let max_chars = (sw - x) / fw;
    for (i, b) in text.bytes().take(max_chars).enumerate() {
        draw_char(x + i * fw, y, b, fg, bg);
    }
}

/// Draw at most `max_w` pixels worth of text, clipping to the available width.
pub fn draw_text_clipped(x: usize, y: usize, max_w: usize, text: &str, fg: u8, bg: u8) {
    let fw = fb::font_w();
    if fw == 0 || max_w < fw {
        return;
    }
    let n = (max_w / fw).min(text.len());
    for (i, b) in text.bytes().take(n).enumerate() {
        draw_char(x + i * fw, y, b, fg, bg);
    }
}

pub fn stroke_rect(x: usize, y: usize, w: usize, h: usize, t: usize, color: u8) {
    if w == 0 || h == 0 || t == 0 {
        return;
    }
    fill_rect(x, y, w, t, color);
    fill_rect(x, y + h.saturating_sub(t), w, t, color);
    fill_rect(x, y, t, h, color);
    fill_rect(x + w.saturating_sub(t), y, t, h, color);
}
