//! Live System Monitor (SysMon) — a movable, resizable WM window.
//!
//! All numbers on this dashboard are measured at runtime — IRQ counters,
//! TSC-derived uptime/clock, the real frame-rate meter — nothing here is a
//! hardcoded prop. Layout and drawing happen directly in pixels on the app's
//! surface, so the dashboard reflows with the window size.

use crate::keyboard::Key;
use crate::sound;
use crate::term;
use crate::{fb, gfx};

use crate::wm::SURF_SYSMON_ADDR;

static mut LAST_W: usize = 0;
static mut LAST_H: usize = 0;
static mut LAST_FW: usize = 0;

pub fn win_size() -> (usize, usize) {
    (fb::font_w() * 62, fb::font_h() * 24)
}

pub fn win_surface() -> *mut u8 {
    SURF_SYSMON_ADDR as *mut u8
}

/// Legacy entry point (menu / REPL command): open as a WM window.
pub fn run() {
    crate::wm::open(crate::wm::Kind::SysMon);
}

pub fn win_open() {
    unsafe {
        core::ptr::addr_of_mut!(LAST_W).write(gfx::width());
        core::ptr::addr_of_mut!(LAST_H).write(gfx::height());
        core::ptr::addr_of_mut!(LAST_FW).write(gfx::font_w());
    }
    draw_chrome();
    update();
}

/// One frame: refresh the live fields into the window surface.
/// Returns false only when the user asked to close the window.
pub fn win_frame(
    focused: bool,
    key: Option<Key>,
    click: Option<(usize, usize)>,
) -> bool {
    let mut beeped = false;
    let m = metrics();
    if focused {
        match key {
            Some(Key::Esc) | Some(Key::Char(b'q')) | Some(Key::Char(b'Q')) => {
                return false;
            }
            Some(Key::Char(b'b')) | Some(Key::Char(b'B')) => {
                sound::beep(600, 100, crate::shell::tsc_per_ms());
                beeped = true;
            }
            _ => {}
        }
        if let Some((px, py)) = click {
            let (bx, by, bw, bh) = beep_rect(&m);
            if px >= bx && px < bx + bw && py >= by && py < by + bh {
                if !beeped {
                    sound::beep(600, 100, crate::shell::tsc_per_ms());
                }
            } else if let Some((mx, my, mw, mh)) = melody_rect(&m) {
                if px >= mx && px < mx + mw && py >= my && py < my + mh {
                    sound::play(
                        "O4 L4 E E F G G F E D C C D E E. D8 D2",
                        crate::shell::tsc_per_ms(),
                    );
                }
            }
        }
    }

    let w = gfx::width();
    let h = gfx::height();
    let fw = gfx::font_w();
    unsafe {
        if w != *core::ptr::addr_of!(LAST_W)
            || h != *core::ptr::addr_of!(LAST_H)
            || fw != *core::ptr::addr_of!(LAST_FW)
        {
            core::ptr::addr_of_mut!(LAST_W).write(w);
            core::ptr::addr_of_mut!(LAST_H).write(h);
            core::ptr::addr_of_mut!(LAST_FW).write(fw);
            draw_chrome();
        }
    }
    update();
    true
}

// --- pixel layout helpers ------------------------------------------------------

struct Metrics {
    w: usize,
    h: usize,
    fw: usize,
    fh: usize,
    top: usize,
    left_x: usize,
    value_x: usize,
    field_w: usize,
    rows: usize,
    btn_y: usize,
}

fn metrics() -> Metrics {
    let w = gfx::width();
    let h = gfx::height();
    let fw = gfx::font_w().max(1);
    let fh = gfx::font_h().max(1);
    let top = fh / 2 + 2;
    let left_x = 2 * fw;
    let value_x = ((w * 42) / 100)
        .max(left_x + 8 * fw)
        .min(w.saturating_sub(2 * fw))
        .max(left_x);
    let field_w = w.saturating_sub(2 * fw).saturating_sub(value_x);
    let rows = h.saturating_sub(top) / fh;
    let btn_y = h.saturating_sub(fh + (fh / 4).max(2));
    Metrics {
        w,
        h,
        fw,
        fh,
        top,
        left_x,
        value_x,
        field_w,
        rows,
        btn_y,
    }
}

fn row_y(m: &Metrics, row: usize) -> usize {
    m.top + row * m.fh
}

fn beep_rect(m: &Metrics) -> (usize, usize, usize, usize) {
    let y = m.btn_y;
    let bw = (14 * m.fw).min(m.w.saturating_sub(m.left_x + 2 * m.fw));
    (m.left_x, y, bw, m.fh)
}

fn melody_rect(m: &Metrics) -> Option<(usize, usize, usize, usize)> {
    let (bx, by, bw, bh) = beep_rect(m);
    let x = bx + bw + m.fw;
    let avail = m.w.saturating_sub(x + 2 * m.fw);
    let w = (15 * m.fw).min(avail);
    if w >= 4 * m.fw {
        Some((x, by, w, bh))
    } else {
        None
    }
}

// --- small text helpers --------------------------------------------------------

fn push_num(buf: &mut [u8], mut n: u64) -> usize {
    let mut tmp = [0u8; 20];
    let mut d = 0;
    if n == 0 {
        tmp[0] = b'0';
        d = 1;
    }
    while n > 0 {
        tmp[d] = b'0' + (n % 10) as u8;
        n /= 10;
        d += 1;
    }
    for j in 0..d {
        buf[j] = tmp[d - 1 - j];
    }
    d
}

fn push_2digit(buf: &mut [u8], n: u64) -> usize {
    buf[0] = b'0' + (n / 10) as u8;
    buf[1] = b'0' + (n % 10) as u8;
    2
}

fn draw_label(m: &Metrics, row: usize, text: &str, color: u8) {
    let y = row_y(m, row);
    if y + m.fh > m.h {
        return;
    }
    let max_w = m.value_x.saturating_sub(m.left_x + m.fw);
    if max_w >= m.fw {
        gfx::draw_text_clipped(m.left_x, y, max_w, text, color, term::theme_bg());
    }
}

fn draw_header(m: &Metrics, row: usize, text: &str) {
    let y = row_y(m, row);
    if y + m.fh > m.h {
        return;
    }
    let max_w = m.w.saturating_sub(m.left_x + m.fw);
    if max_w >= m.fw {
        gfx::draw_text_clipped(m.left_x, y, max_w, text, term::YELLOW, term::theme_bg());
    }
}

fn draw_field(m: &Metrics, row: usize, text: &str, fg: u8) {
    let y = row_y(m, row);
    if y + m.fh > m.h || m.field_w < m.fw {
        return;
    }
    let bg = term::theme_bg();
    gfx::fill_rect(m.value_x, y, m.field_w, m.fh, bg);
    gfx::draw_text_clipped(m.value_x, y, m.field_w, text, fg, bg);
}

fn draw_button(rect: Option<(usize, usize, usize, usize)>, label: &str, fg: u8, bg: u8) {
    if let Some((x, y, w, h)) = rect {
        if w < 2 || h < 2 || y + h > gfx::height() {
            return;
        }
        gfx::fill_rect(x, y, w, h, bg);
        let fh = gfx::font_h();
        if h >= fh {
            gfx::draw_text_clipped(x, y + (h - fh) / 2, w, label, fg, bg);
        }
    }
}

// --- live field painting -------------------------------------------------------

fn update() {
    let m = metrics();
    let live = term::LIGHT_GREEN;
    let secs = crate::shell::uptime_ms() / 1000;
    let mut ub = [0u8; 12];
    let mut un = 0usize;
    un += push_num(&mut ub[un..], (secs / 3600) % 1000);
    ub[un] = b':';
    un += 1;
    un += push_2digit(&mut ub[un..], (secs / 60) % 60);
    ub[un] = b':';
    un += 1;
    un += push_2digit(&mut ub[un..], secs % 60);
    draw_field(&m, 1, core::str::from_utf8(&ub[..un]).unwrap_or("?"), live);

    let mut cb = [0u8; 10];
    let cn = push_num(&mut cb, term::logical_cpus() as u64);
    draw_field(&m, 2, core::str::from_utf8(&cb[..cn]).unwrap_or("?"), live);

    let mut fc = [0u8; 10];
    let fcn = push_num(&mut fc, term::fps_cap());
    draw_field(&m, 3, core::str::from_utf8(&fc[..fcn]).unwrap_or("?"), live);

    let mut fb_n = [0u8; 10];
    let fbn = push_num(&mut fb_n, term::fps());
    draw_field(&m, 4, core::str::from_utf8(&fb_n[..fbn]).unwrap_or("?"), live);

    let mut bb = [0u8; 10];
    let bn = push_num(&mut bb, term::frame_busy());
    let mut busy = [0u8; 16];
    busy[..bn].copy_from_slice(&bb[..bn]);
    busy[bn] = b'%';
    draw_field(&m, 5, core::str::from_utf8(&busy[..bn + 1]).unwrap_or("?"), live);

    let mut tb = [0u8; 10];
    let tn = push_num(&mut tb, crate::shell::tsc_per_ms() / 1000);
    let mut mhz = [0u8; 16];
    mhz[..tn].copy_from_slice(&tb[..tn]);
    mhz[tn] = b' ';
    mhz[tn + 1] = b'M';
    mhz[tn + 2] = b'H';
    mhz[tn + 3] = b'z';
    draw_field(&m, 6, core::str::from_utf8(&mhz[..tn + 4]).unwrap_or("?"), live);

    let (pit, kbd, mse) = crate::int::irq_stats();
    let mut pb = [0u8; 10];
    let pn = push_num(&mut pb, pit as u64);
    draw_field(&m, 9, core::str::from_utf8(&pb[..pn]).unwrap_or("?"), live);

    let mut kb = [0u8; 10];
    let kn = push_num(&mut kb, kbd as u64);
    draw_field(&m, 10, core::str::from_utf8(&kb[..kn]).unwrap_or("?"), live);

    let mut mb = [0u8; 10];
    let mn = push_num(&mut mb, mse as u64);
    draw_field(&m, 11, core::str::from_utf8(&mb[..mn]).unwrap_or("?"), live);

    let (vw, vh) = (crate::fb::width(), crate::fb::height());
    let vbpp = crate::fb::bpp();
    let pitch = crate::fb::pitch();
    let mut vb = [0u8; 20];
    let mut vn = 0usize;
    vn += push_num(&mut vb[vn..], vw as u64);
    vb[vn] = b'x';
    vn += 1;
    vn += push_num(&mut vb[vn..], vh as u64);
    vb[vn] = b'x';
    vn += 1;
    vn += push_num(&mut vb[vn..], vbpp as u64);
    draw_field(&m, 14, core::str::from_utf8(&vb[..vn]).unwrap_or("?"), live);

    let kern = crate::boot_info().kernel_bytes as u64 / 1024;
    let bss = crate::bss_size() as u64 / 1024;
    let vram = (vw * pitch / 1024) as u64;
    let mut mem = [0u8; 40];
    let mut mn2 = 0usize;
    mn2 += push_num(&mut mem[mn2..], kern);
    mem[mn2] = b'K';
    mn2 += 1;
    mn2 += push_num(&mut mem[mn2..], bss);
    mem[mn2] = b'K';
    mn2 += 1;
    mn2 += push_num(&mut mem[mn2..], vram);
    mem[mn2] = b'K';
    mn2 += 1;
    draw_field(&m, 15, core::str::from_utf8(&mem[..mn2]).unwrap_or("?"), live);

    // live frame-rate bar in pixels
    if m.rows > 17 && m.field_w >= m.fw {
        let y = row_y(&m, 17);
        let bg = term::theme_bg();
        gfx::fill_rect(m.value_x, y, m.field_w, m.fh, bg);
        let cap = term::fps_cap().max(1);
        let f = term::fps().min(cap);
        let bar_w = m.field_w.min(m.fw * 20).max(1);
        let bar_h = m.fh.saturating_sub(4).max(2);
        let bar_y = y + (m.fh.saturating_sub(bar_h)) / 2;
        gfx::fill_rect(m.value_x, bar_y, bar_w, bar_h, term::DARK_GRAY);
        let filled = (f as usize * bar_w / cap as usize).min(bar_w);
        if filled > 0 {
            gfx::fill_rect(m.value_x, bar_y, filled, bar_h, term::GREEN);
        }
        let sx = m.value_x + bar_w + m.fw;
        if sx + 4 * m.fw <= m.value_x + m.field_w {
            gfx::draw_text(sx, y, "/sec", term::DARK_GRAY, bg);
        }
    }
}

fn draw_chrome() {
    let m = metrics();
    if m.w == 0 || m.h == 0 {
        return;
    }
    let bg = term::theme_bg();
    let border = term::LIGHT_CYAN;
    let dim = term::LIGHT_GRAY;

    gfx::clear(bg);
    gfx::stroke_rect(0, 0, m.w, m.h, 1, border);

    draw_header(&m, 0, "CPU & Main Loop");
    draw_label(&m, 1, "Uptime:", dim);
    draw_label(&m, 2, "Logical CPUs:", dim);
    draw_label(&m, 3, "Frame cap (Fps;):", dim);
    draw_label(&m, 4, "Measured FPS:", dim);
    draw_label(&m, 5, "Loop busy:", dim);
    draw_label(&m, 6, "TSC clock:", dim);

    draw_header(&m, 8, "Interrupts (since boot)");
    draw_label(&m, 9, "PIT ticks (IRQ0):", dim);
    draw_label(&m, 10, "Key bytes (IRQ1):", dim);
    draw_label(&m, 11, "Mouse bytes (polled):", dim);

    draw_header(&m, 13, "Video & Memory");
    draw_label(&m, 14, "Mode:", dim);
    draw_label(&m, 15, "Kernel/BSS/VRAM KiB:", dim);

    draw_label(&m, 17, "Frames:", dim);

    draw_button(Some(beep_rect(&m)), "[ Beep Sound ]", term::BLACK, term::YELLOW);
    draw_button(melody_rect(&m), "[ Play Melody ]", term::BLACK, term::GREEN);
}
