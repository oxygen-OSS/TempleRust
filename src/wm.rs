//! Pixel-based window manager and compositor.
//!
//! Windows have raw pixel geometry: `x`/`y` is the top-left of the title bar,
//! `w`/`h` is the client area in pixels. Each app draws into its own
//! palette-indexed pixel surface; the WM paints desktop + title bars + client
//! surfaces through the shared RAM backbuffer.

use crate::keyboard::{self, Key};
use crate::mouse;
use crate::term;
use crate::{fb, gfx};

/// High-RAM arenas for window pixel surfaces and Terminal text storage
/// (identity-mapped above 32 MiB, outside the kernel's static .bss budget).
/// Each surface gets 2 MiB, enough for a full 1920x1080 client (2,073,600 B).
pub const SURF_CALC_ADDR: usize = 0x0200_0000;
pub const SURF_FILEMGR_ADDR: usize = 0x0220_0000;
pub const SURF_SYSMON_ADDR: usize = 0x0240_0000;
pub const SURF_TERM_ADDR: usize = 0x0260_0000;
pub const TERM_TEXT_ADDR: usize = 0x0280_0000;
pub const TERM_HIST_ADDR: usize = 0x0282_0000;

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Terminal,
    Calc,
    SysMon,
    FileMgr,
}

impl Kind {
    fn title(self) -> &'static str {
        match self {
            Kind::Terminal => "Terminal",
            Kind::Calc => "Calculator",
            Kind::SysMon => "System Monitor",
            Kind::FileMgr => "File Manager",
        }
    }
}

const PANEL_ITEMS: [(&str, u8, Kind); 4] = [
    ("[ Term ]", term::LIGHT_GREEN, Kind::Terminal),
    ("[ Files ]", term::LIGHT_CYAN, Kind::FileMgr),
    ("[ Calc ]", term::YELLOW, Kind::Calc),
    ("[ Monitor ]", term::LIGHT_GREEN, Kind::SysMon),
];

// Resize edge flags (bitmask)
const RESIZE_NONE: usize = 0;
const RESIZE_LEFT: usize = 1;
const RESIZE_RIGHT: usize = 2;
const RESIZE_TOP: usize = 4;
const RESIZE_BOTTOM: usize = 8;
/// Resize grip: mostly outside the window edge so app clicks stay clean.
const RESIZE_GRIP_OUT: isize = 7;
const RESIZE_GRIP_IN: isize = 2;

#[derive(Clone, Copy)]
struct Win {
    kind: Kind,
    x: isize,
    y: isize,
    w: isize,
    h: isize,
    changed: bool,
}

const MAX_WINDOWS: usize = 6;
static mut WINS: [Win; MAX_WINDOWS] = [Win {
    kind: Kind::Calc,
    x: 0,
    y: 0,
    w: 0,
    h: 0,
    changed: false,
}; MAX_WINDOWS];
static mut N: usize = 0;

// Drag state (move window)
static mut DRAG: bool = false;
static mut DRAG_DX: isize = 0;
static mut DRAG_DY: isize = 0;
static mut PREV_LEFT: bool = false;

// Resize state
static mut RESIZING: bool = false;
static mut RESIZE_EDGE: usize = RESIZE_NONE;
static mut RESIZE_ORIG_X: isize = 0;
static mut RESIZE_ORIG_Y: isize = 0;
static mut RESIZE_ORIG_W: isize = 0;
static mut RESIZE_ORIG_H: isize = 0;
static mut RESIZE_GRAB_MX: isize = 0;
static mut RESIZE_GRAB_MY: isize = 0;

// Last framebuffer size seen by the compositor (for resolution changes).
static mut LAST_FB_W: usize = 0;
static mut LAST_FB_H: usize = 0;

struct AppApi {
    size: fn() -> (usize, usize),
    open: fn(),
    frame: fn(focused: bool, key: Option<Key>, click: Option<(usize, usize)>) -> bool,
    surface: fn() -> *mut u8,
}

fn api(kind: Kind) -> AppApi {
    match kind {
        Kind::Terminal => AppApi {
            size: crate::terminal::win_size,
            open: crate::terminal::win_open,
            frame: crate::terminal::win_frame,
            surface: crate::terminal::win_surface,
        },
        Kind::Calc => AppApi {
            size: crate::calc_gui::win_size,
            open: crate::calc_gui::win_open,
            frame: crate::calc_gui::win_frame,
            surface: crate::calc_gui::win_surface,
        },
        Kind::SysMon => AppApi {
            size: crate::sysmon::win_size,
            open: crate::sysmon::win_open,
            frame: crate::sysmon::win_frame,
            surface: crate::sysmon::win_surface,
        },
        Kind::FileMgr => AppApi {
            size: crate::filemgr::win_size,
            open: crate::filemgr::win_open,
            frame: crate::filemgr::win_frame,
            surface: crate::filemgr::win_surface,
        },
    }
}

fn panel_h() -> isize {
    fb::bar_h() as isize
}

fn title_h() -> isize {
    fb::bar_h() as isize
}

fn min_client_w() -> isize {
    (fb::font_w() * 16) as isize
}

fn min_client_h() -> isize {
    (fb::font_h() * 8) as isize
}

fn close_width(w: isize) -> isize {
    let fw = fb::font_w() as isize;
    (fw * 3 + 16).min(w).max(1)
}

fn find_kind(kind: Kind) -> Option<usize> {
    unsafe {
        let n = *core::ptr::addr_of!(N);
        let wins = core::ptr::addr_of!(WINS) as *const Win;
        for i in 0..n {
            if (*wins.add(i)).kind == kind {
                return Some(i);
            }
        }
        None
    }
}

fn clamp_window(w: &mut Win) {
    let sw = fb::width() as isize;
    let sh = fb::height() as isize;
    let top = panel_h();
    let minw = min_client_w().min(sw).max(1);
    let minh = min_client_h().min((sh - top - title_h()).max(1)).max(1);
    let maxw = sw.max(minw);
    let maxh = (sh - top - title_h()).max(minh);
    w.w = w.w.clamp(minw, maxw);
    w.h = w.h.clamp(minh, maxh);
    let max_x = (sw - w.w).max(0);
    let max_y = (sh - title_h() - w.h).max(top);
    w.x = w.x.clamp(0, max_x);
    w.y = w.y.clamp(top, max_y);
}

fn clamp_all_windows() {
    unsafe {
        let n = *core::ptr::addr_of!(N);
        let wins = core::ptr::addr_of_mut!(WINS) as *mut Win;
        for i in 0..n {
            let mut w = *wins.add(i);
            clamp_window(&mut w);
            if w.x != (*wins.add(i)).x
                || w.y != (*wins.add(i)).y
                || w.w != (*wins.add(i)).w
                || w.h != (*wins.add(i)).h
            {
                w.changed = true;
            }
            *wins.add(i) = w;
        }
    }
}

/// Open or focus `kind` in the persistent desktop compositor.
pub fn open(kind: Kind) {
    unsafe {
        if let Some(i) = find_kind(kind) {
            raise(i);
            return;
        }
        let n = *core::ptr::addr_of!(N);
        if n >= MAX_WINDOWS {
            return;
        }
        let a = api(kind);
        let (pw, ph) = (a.size)();
        let mut win = Win {
            kind,
            x: 0,
            y: 0,
            w: pw as isize,
            h: ph as isize,
            changed: true,
        };
        clamp_window(&mut win);
        let (x, y) = cascade(kind, n, win.w, win.h);
        win.x = x;
        win.y = y;
        clamp_window(&mut win);
        let wins = core::ptr::addr_of_mut!(WINS) as *mut Win;
        *wins.add(n) = win;
        core::ptr::addr_of_mut!(N).write(n + 1);

        let saved = gfx::save();
        gfx::begin((a.surface)(), win.w as usize, win.h as usize);
        (a.open)();
        gfx::restore(saved);
    }
}

fn cascade(kind: Kind, n: usize, w: isize, h: isize) -> (isize, isize) {
    let sw = fb::width() as isize;
    let sh = fb::height() as isize;
    let top = panel_h();
    let pad = (fb::font_w() as isize * 2).max(8);
    let step_x = pad * 2;
    let step_y = pad;
    let (mut x, mut y) = if kind == Kind::Terminal && n == 0 {
        (pad, top + pad)
    } else {
        (
            pad + (n % 5) as isize * step_x,
            top + pad + (n % 5) as isize * step_y,
        )
    };
    let max_x = (sw - w).max(0);
    let max_y = (sh - title_h() - h).max(top);
    x = x.clamp(0, max_x);
    y = y.clamp(top, max_y);
    (x, y)
}

/// Move window `i` to the top of the z order (last = topmost + focused).
unsafe fn raise(i: usize) {
    let n = *core::ptr::addr_of!(N);
    if i >= n || i + 1 == n {
        return;
    }
    let wins = core::ptr::addr_of_mut!(WINS) as *mut Win;
    let w = *wins.add(i);
    for j in i..n - 1 {
        *wins.add(j) = *wins.add(j + 1);
    }
    *wins.add(n - 1) = w;
}

unsafe fn close(i: usize) {
    let n = *core::ptr::addr_of!(N);
    if i >= n {
        return;
    }
    let wins = core::ptr::addr_of_mut!(WINS) as *mut Win;
    for j in i..n - 1 {
        *wins.add(j) = *wins.add(j + 1);
    }
    core::ptr::addr_of_mut!(N).write(n - 1);
}

/// Desktop shell: white background, top panel, always-on compositor.
pub fn desktop_loop() -> ! {
    draw_desktop_base();
    open(Kind::Terminal);
    loop {
        frame();
        term::frame_wait();
    }
}

pub fn reset_desktop() {
    draw_desktop_base();
}

fn draw_desktop_base() {
    fb::fill_rect(0, 0, fb::width(), fb::height(), term::WHITE);
    draw_panel();
}

fn panel_metrics() -> (usize, usize, usize, usize) {
    let bar = fb::bar_h();
    let fh = fb::font_h();
    let fw = fb::font_w();
    let pad = (fw / 2).max(4);
    let text_y = (bar.saturating_sub(fh)) / 2;
    let start_x = pad + fb::text_width_px("TempleRust") + pad * 3;
    (bar, text_y, pad, start_x)
}

fn push_num(buf: &mut [u8], i: &mut usize, mut v: u64) {
    let mut tmp = [0u8; 20];
    let mut n = 0usize;
    if v == 0 {
        tmp[0] = b'0';
        n = 1;
    }
    while v > 0 {
        tmp[n] = b'0' + (v % 10) as u8;
        v /= 10;
        n += 1;
    }
    for j in (0..n).rev() {
        if *i < buf.len() {
            buf[*i] = tmp[j];
            *i += 1;
        }
    }
}

fn push_2(buf: &mut [u8], i: &mut usize, v: u64) {
    if *i + 1 < buf.len() {
        buf[*i] = b'0' + (v / 10) as u8;
        buf[*i + 1] = b'0' + (v % 10) as u8;
        *i += 2;
    }
}

fn draw_panel() {
    let bg = term::DARK_GRAY;
    let fw = fb::width();
    let (bar, text_y, pad, mut x) = panel_metrics();
    let fh = fb::font_h();
    fb::fill_rect(0, 0, fw, bar, bg);
    fb::draw_text_px(pad, text_y, "TempleRust", term::YELLOW);

    let box_h = fh + 4;
    let box_y = bar.saturating_sub(box_h) / 2;
    let fw_px = fb::font_w();
    for (label, fg, _) in PANEL_ITEMS.iter() {
        let bw = label.len() * fw_px + pad * 2;
        fb::fill_rect(x, box_y, bw, box_h, term::BLUE);
        fb::draw_text_px(x + pad, text_y, label, *fg);
        x += bw + pad;
    }

    // right side: uptime + FPS
    let secs = crate::shell::uptime_ms() / 1000;
    let (h, m, s) = ((secs / 3600) % 100, (secs / 60) % 60, secs % 60);
    let mut buf = [0u8; 32];
    let mut i = 0usize;
    for &c in b"UP " {
        buf[i] = c;
        i += 1;
    }
    push_2(&mut buf, &mut i, h);
    buf[i] = b':';
    i += 1;
    push_2(&mut buf, &mut i, m);
    buf[i] = b':';
    i += 1;
    push_2(&mut buf, &mut i, s);
    for &c in b"  FPS " {
        buf[i] = c;
        i += 1;
    }
    push_num(&mut buf, &mut i, term::fps());
    if let Ok(info) = core::str::from_utf8(&buf[..i]) {
        fb::draw_text_right_px(fw.saturating_sub(pad), text_y, info, term::LIGHT_GRAY);
    }
}

fn panel_hit(mx: isize) -> Option<Kind> {
    if mx < 0 {
        return None;
    }
    let (_, _, pad, mut x) = panel_metrics();
    let fw_px = fb::font_w();
    for (label, _, kind) in PANEL_ITEMS.iter() {
        let bw = label.len() * fw_px + pad * 2;
        if mx >= x as isize && mx < (x + bw) as isize {
            return Some(*kind);
        }
        x += bw + pad;
    }
    None
}

fn draw_title(kind: Kind, x: isize, y: isize, w: isize, focused: bool) {
    if w <= 0 {
        return;
    }
    let bar = title_h();
    let fh = fb::font_h() as isize;
    let fw = fb::font_w() as isize;
    let (fg, bg) = if focused {
        (term::WHITE, term::DARK_GRAY)
    } else {
        (term::LIGHT_GRAY, term::BLACK)
    };
    fb::fill_rect(x as usize, y as usize, w as usize, bar as usize, bg);

    let pad = 8isize;
    let text_y = y + (bar - fh) / 2;
    let cw = close_width(w);
    let max_title_w = (w - cw - pad * 2).max(0) as usize;
    if max_title_w > 0 && text_y >= 0 {
        fb::draw_text_clipped_px(
            (x + pad).max(0) as usize,
            text_y as usize,
            max_title_w,
            kind.title(),
            if focused { term::YELLOW } else { fg },
        );
    }

    let cx = x + w - cw;
    let tw = fb::text_width_px("[X]") as isize;
    let tx = cx + (cw - tw) / 2;
    if tx >= 0 && text_y >= 0 {
        fb::draw_text_px(tx as usize, text_y as usize, "[X]", term::LIGHT_RED);
    }
    let _ = fw;
}

fn draw_window(win: &Win, focused: bool) {
    if win.w <= 0 || win.h <= 0 {
        return;
    }
    let surf = (api(win.kind).surface)();
    fb::blit_indexed(
        win.x,
        win.y + title_h(),
        win.w as usize,
        win.h as usize,
        surf,
    );
    draw_title(win.kind, win.x, win.y, win.w, focused);
}

/// One compositor frame: input routing, app updates, compositing.
pub fn frame() {
    unsafe {
        let wins = core::ptr::addr_of_mut!(WINS) as *mut Win;

        // Reflow windows if the framebuffer resolution changed.
        let fw_now = fb::width();
        let fh_now = fb::height();
        let last_w = *core::ptr::addr_of!(LAST_FB_W);
        let last_h = *core::ptr::addr_of!(LAST_FB_H);
        if fw_now != last_w || fh_now != last_h {
            core::ptr::addr_of_mut!(LAST_FB_W).write(fw_now);
            core::ptr::addr_of_mut!(LAST_FB_H).write(fh_now);
            if last_w != 0 || last_h != 0 {
                clamp_all_windows();
                mouse::clamp_to_screen();
            }
        }

        let key = keyboard::poll();
        let mev = mouse::poll();

        let mut drag = *core::ptr::addr_of!(DRAG);
        let mut drag_dx = *core::ptr::addr_of!(DRAG_DX);
        let mut drag_dy = *core::ptr::addr_of!(DRAG_DY);
        let mut resizing = *core::ptr::addr_of!(RESIZING);
        let mut resize_edge = *core::ptr::addr_of!(RESIZE_EDGE);

        let prev_left = *core::ptr::addr_of!(PREV_LEFT);
        // Mouse packets only arrive on movement/button changes; keep the
        // previous button state when no packet was polled this frame.
        let left_now = mev.map(|m| m.left).unwrap_or(prev_left);
        let pressed = left_now && !prev_left;
        core::ptr::addr_of_mut!(PREV_LEFT).write(left_now);

        let top = panel_h();
        let bar = title_h();

        if let Some(mev) = mev {
            let mx = mev.x as isize;
            let my = mev.y as isize;

            if mev.wheel != 0 {
                let n = *core::ptr::addr_of!(N);
                for i in (0..n).rev() {
                    let win = &*wins.add(i);
                    if win.kind == Kind::Terminal
                        && mx >= win.x
                        && mx < win.x + win.w
                        && my >= win.y + bar
                        && my < win.y + bar + win.h
                    {
                        crate::terminal::scroll_wheel(mev.wheel);
                        (*wins.add(i)).changed = true;
                        break;
                    }
                }
            }

            if left_now {
                if !drag && !resizing && pressed {
                    // Resize grips first (topmost window first).
                    let mut edge_found = RESIZE_NONE;
                    let mut edge_hit = usize::MAX;
                    let n = *core::ptr::addr_of!(N);
                    for i in (0..n).rev() {
                        let w = &*wins.add(i);
                        let wx = w.x;
                        let wy = w.y;
                        let total_h = bar + w.h;
                        let in_v = my >= wy - RESIZE_GRIP_OUT && my < wy + total_h + RESIZE_GRIP_OUT;
                        let in_h = mx >= wx - RESIZE_GRIP_OUT && mx < wx + w.w + RESIZE_GRIP_OUT;

                        let at_left = mx >= wx - RESIZE_GRIP_OUT && mx < wx + RESIZE_GRIP_IN;
                        let at_right = mx >= wx + w.w - RESIZE_GRIP_IN
                            && mx < wx + w.w + RESIZE_GRIP_OUT;
                        let top_grip_start = (wy - RESIZE_GRIP_OUT).max(top);
                        let at_top = my >= top_grip_start && my < wy + RESIZE_GRIP_IN;
                        let at_bottom =
                            my >= wy + total_h - RESIZE_GRIP_IN && my < wy + total_h + RESIZE_GRIP_OUT;

                        let mut edge = RESIZE_NONE;
                        if at_left && in_v {
                            edge |= RESIZE_LEFT;
                        }
                        if at_right && in_v {
                            edge |= RESIZE_RIGHT;
                        }
                        if at_top && in_h {
                            edge |= RESIZE_TOP;
                        }
                        if at_bottom && in_h {
                            edge |= RESIZE_BOTTOM;
                        }
                        if edge != RESIZE_NONE {
                            edge_found = edge;
                            edge_hit = i;
                            break;
                        }
                    }

                    if edge_found != RESIZE_NONE {
                        let i = edge_hit;
                        let w = *wins.add(i);
                        resizing = true;
                        resize_edge = edge_found;
                        core::ptr::addr_of_mut!(RESIZING).write(true);
                        core::ptr::addr_of_mut!(RESIZE_EDGE).write(resize_edge);
                        core::ptr::addr_of_mut!(RESIZE_ORIG_X).write(w.x);
                        core::ptr::addr_of_mut!(RESIZE_ORIG_Y).write(w.y);
                        core::ptr::addr_of_mut!(RESIZE_ORIG_W).write(w.w);
                        core::ptr::addr_of_mut!(RESIZE_ORIG_H).write(w.h);
                        core::ptr::addr_of_mut!(RESIZE_GRAB_MX).write(mx);
                        core::ptr::addr_of_mut!(RESIZE_GRAB_MY).write(my);
                        raise(i);
                    } else {
                        // Hit-test windows topmost first.
                        let n = *core::ptr::addr_of!(N);
                        let mut hit: usize = usize::MAX;
                        let mut window_hit = false;
                        for i in (0..n).rev() {
                            let w = &*wins.add(i);
                            if my >= w.y
                                && my < w.y + bar
                                && mx >= w.x
                                && mx < w.x + w.w
                            {
                                window_hit = true;
                                let cw = close_width(w.w);
                                if mx >= w.x + w.w - cw {
                                    close(i);
                                } else {
                                    hit = i;
                                    drag = true;
                                    drag_dx = mx - w.x;
                                    drag_dy = my - w.y;
                                    core::ptr::addr_of_mut!(DRAG).write(true);
                                    core::ptr::addr_of_mut!(DRAG_DX).write(drag_dx);
                                    core::ptr::addr_of_mut!(DRAG_DY).write(drag_dy);
                                }
                                break;
                            }
                            if my >= w.y + bar
                                && my < w.y + bar + w.h
                                && mx >= w.x
                                && mx < w.x + w.w
                            {
                                window_hit = true;
                                hit = i;
                                break;
                            }
                        }
                        if hit != usize::MAX && hit < *core::ptr::addr_of!(N) {
                            raise(hit);
                        }
                        if !window_hit && my < top {
                            if let Some(kind) = panel_hit(mx) {
                                open(kind);
                            }
                        }
                    }
                } else if drag {
                    let n = *core::ptr::addr_of!(N);
                    if n > 0 {
                        let w = &mut *wins.add(n - 1);
                        let sw = fb::width() as isize;
                        let sh = fb::height() as isize;
                        let nx = (mx - drag_dx).clamp(0, (sw - w.w).max(0));
                        let ny = (my - drag_dy).clamp(top, (sh - bar - w.h).max(top));
                        if nx != w.x || ny != w.y {
                            w.x = nx;
                            w.y = ny;
                            w.changed = true;
                        }
                    }
                } else if resizing {
                    let n = *core::ptr::addr_of!(N);
                    if n > 0 {
                        let w = &mut *wins.add(n - 1);
                        let sw = fb::width() as isize;
                        let sh = fb::height() as isize;
                        let minw = min_client_w().min(sw).max(1);
                        let minh = min_client_h().max(1);

                        let orig_x = *core::ptr::addr_of!(RESIZE_ORIG_X);
                        let orig_y = *core::ptr::addr_of!(RESIZE_ORIG_Y);
                        let orig_w = *core::ptr::addr_of!(RESIZE_ORIG_W);
                        let orig_h = *core::ptr::addr_of!(RESIZE_ORIG_H);
                        let grab_mx = *core::ptr::addr_of!(RESIZE_GRAB_MX);
                        let grab_my = *core::ptr::addr_of!(RESIZE_GRAB_MY);

                        let mut new_x = orig_x;
                        let mut new_y = orig_y;
                        let mut new_w = orig_w;
                        let mut new_h = orig_h;

                        if resize_edge & RESIZE_LEFT != 0 {
                            let right = orig_x + orig_w;
                            let nx = (orig_x + (mx - grab_mx)).clamp(0, (right - minw).max(0));
                            new_x = nx;
                            new_w = right - nx;
                        }
                        if resize_edge & RESIZE_RIGHT != 0 {
                            let max_w = (sw - new_x).max(minw);
                            new_w = (orig_w + (mx - grab_mx)).clamp(minw, max_w);
                        }
                        if resize_edge & RESIZE_TOP != 0 {
                            let bottom = orig_y + bar + orig_h;
                            let max_y = (bottom - bar - minh).max(top);
                            let ny = (orig_y + (my - grab_my)).clamp(top, max_y);
                            new_y = ny;
                            new_h = (bottom - bar - ny).max(minh);
                        }
                        if resize_edge & RESIZE_BOTTOM != 0 {
                            let max_h = (sh - new_y - bar).max(minh);
                            new_h = (orig_h + (my - grab_my)).clamp(minh, max_h);
                        }

                        if new_x != w.x || new_y != w.y || new_w != w.w || new_h != w.h {
                            w.x = new_x;
                            w.y = new_y;
                            w.w = new_w;
                            w.h = new_h;
                            w.changed = true;
                        }
                    }
                }
            } else if drag {
                drag = false;
                core::ptr::addr_of_mut!(DRAG).write(false);
            } else if resizing {
                resizing = false;
                core::ptr::addr_of_mut!(RESIZING).write(false);
            }
        }

        // --- app frames --------------------------------------------------
        // Snapshot the initial window set; apps may open/raise windows while
        // running (e.g. File Manager launching Ted inside Terminal).
        let initial_n = *core::ptr::addr_of!(N);
        let mut kinds = [Kind::Terminal; MAX_WINDOWS];
        for i in 0..initial_n {
            kinds[i] = (*wins.add(i)).kind;
        }
        for k in 0..initial_n {
            let kind = kinds[k];
            let idx = match find_kind(kind) {
                Some(i) => i,
                None => continue,
            };
            let wp = *wins.add(idx);
            let n_now = *core::ptr::addr_of!(N);
            let is_focus = n_now > 0 && idx == n_now - 1;
            let input_ok = is_focus && !drag && !resizing;
            let a = api(kind);
            let click = if input_ok && pressed {
                mev.and_then(|m| {
                    let dx = m.x as isize - wp.x;
                    let dy = m.y as isize - (wp.y + bar);
                    if dx >= 0 && dy >= 0 && dx < wp.w && dy < wp.h {
                        Some((dx as usize, dy as usize))
                    } else {
                        None
                    }
                })
            } else {
                None
            };
            gfx::begin((a.surface)(), wp.w as usize, wp.h as usize);
            let keep = (a.frame)(is_focus, if input_ok { key } else { None }, click);
            gfx::end();
            if !keep {
                if let Some(i) = find_kind(kind) {
                    close(i);
                }
            } else if let Some(i) = find_kind(kind) {
                (*wins.add(i)).changed = true;
            }
        }

        // --- composite ---------------------------------------------------
        let n = *core::ptr::addr_of!(N);
        fb::begin_frame();
        draw_desktop_base();
        for i in 0..n {
            let wp = *wins.add(i);
            draw_window(&wp, i == n - 1);
        }
        mouse::draw_cursor();
        fb::present();
    }
}
