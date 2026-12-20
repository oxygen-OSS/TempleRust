//! Minimal overlapping-window server (icewm-simple) + desktop shell.
//!
//! Painter's-algorithm compositor over a static desktop (white bg + panel).
//! Apps live in movable windows with a one-cell title bar (drag to move,
//! `[X]` to close, click to focus/raise). Each app draws into its own
//! private cell buffer every frame via `term::begin_target()`, and the WM
//! recomposes desktop+windows each frame for smooth, trail-free movement.

use crate::keyboard::{self, Key};
use crate::mouse;
use crate::term::{self, Cell};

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

#[derive(Clone, Copy)]
pub struct Win {
    kind: Kind,
    x: isize, // pixel position
    y: isize, // pixel position
    w: usize,
    h: usize, // client area in cells (title bar is one extra row above)
    /// marks the buffer as needing a blit (app content changed)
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

/// drag state
static mut DRAG: bool = false;
static mut GRAB_DX: isize = 0;
static mut GRAB_DY: isize = 0;
static mut PREV_LEFT: bool = false;

struct AppApi {
    size: fn() -> (usize, usize),
    open: fn(),
    frame: fn(focused: bool, key: Option<Key>, click: Option<(usize, usize)>) -> bool,
    buffer: fn() -> *mut Cell,
    target: fn() -> *mut Cell,
}

fn api(kind: Kind) -> AppApi {
    match kind {
        Kind::Terminal => AppApi {
            size: crate::terminal::win_size,
            open: crate::terminal::win_open,
            frame: crate::terminal::win_frame,
            buffer: crate::terminal::win_buffer,
            target: crate::terminal::win_target_buffer,
        },
        Kind::Calc => AppApi {
            size: crate::calc_gui::win_size,
            open: crate::calc_gui::win_open,
            frame: crate::calc_gui::win_frame,
            buffer: crate::calc_gui::win_buffer,
            target: crate::calc_gui::win_buffer,
        },
        Kind::SysMon => AppApi {
            size: crate::sysmon::win_size,
            open: crate::sysmon::win_open,
            frame: crate::sysmon::win_frame,
            buffer: crate::sysmon::win_buffer,
            target: crate::sysmon::win_buffer,
        },
        Kind::FileMgr => AppApi {
            size: crate::filemgr::win_size,
            open: crate::filemgr::win_open,
            frame: crate::filemgr::win_frame,
            buffer: crate::filemgr::win_buffer,
            target: crate::filemgr::win_buffer,
        },
    }
}

/// Open or focus `kind` in the persistent desktop compositor.
pub fn open(kind: Kind) {
    unsafe {
        let n = *core::ptr::addr_of!(N);
        let wins = core::ptr::addr_of_mut!(WINS);
        // already open? raise + focus
        for i in 0..n {
            if (*wins)[i].kind == kind {
                raise(i);
                return;
            }
        }
        if n >= MAX_WINDOWS {
            return;
        }
        let a = api(kind);
        let (w, h) = (a.size)();
        let (x, y) = cascade(kind, n, w, h);
        (*wins)[n] = Win {
            kind,
            x,
            y,
            w,
            h,
            changed: true,
        };
        core::ptr::addr_of_mut!(N).write(n + 1);
        term::begin_target((a.target)(), w, h);
        (a.open)();
        term::end_target();
    }
}

unsafe fn cascade(kind: Kind, n: usize, w: usize, h: usize) -> (isize, isize) {
    let cw = crate::fb::cell_w().max(1) as isize;
    let ch = crate::fb::cell_h().max(1) as isize;
    if kind == Kind::Terminal && n == 0 {
        return (2 * cw, 2 * ch);
    }
    let step = 3isize * cw;
    let x = 2 * cw + (n % 5) as isize * step;
    let y = 2 * ch + (n % 5) as isize * ch;
    let max_x = (term::COLS as isize * cw - w as isize * cw).max(0);
    let max_y = (term::ROWS as isize * ch - h as isize * ch - ch).max(1 * ch);
    (
        x.clamp(0, max_x),
        y.clamp(1 * ch, max_y),
    )
}

/// move window `i` to the top of the z order (last = topmost + focused)
unsafe fn raise(i: usize) {
    let n = *core::ptr::addr_of!(N);
    if i >= n || i + 1 == n {
        return;
    }
    let wins = core::ptr::addr_of_mut!(WINS);
    let w = (*wins)[i];
    for j in i..n - 1 {
        (*wins)[j] = (*wins)[j + 1];
    }
    (*wins)[n - 1] = w;
    for k in 0..n {
        (*wins)[k].changed = true;
    }
}

unsafe fn close(i: usize) {
    let n = *core::ptr::addr_of!(N);
    if i >= n {
        return;
    }
    let wins = core::ptr::addr_of_mut!(WINS);
    for j in i..n - 1 {
        (*wins)[j] = (*wins)[j + 1];
    }
    core::ptr::addr_of_mut!(N).write(n - 1);
}

/// Desktop shell: white background, top panel, always-on compositor.
pub fn desktop_loop() -> ! {
    draw_desktop_base();
    term::snapshot_desktop();
    // start with a terminal window
    open(Kind::Terminal);
    loop {
        frame();
        term::frame_wait();
    }
}

pub fn reset_desktop() {
    draw_desktop_base();
    term::snapshot_desktop();
}

fn draw_desktop_base() {
    // white desktop everywhere
    let bg = term::WHITE;
    for y in 0..term::ROWS {
        for x in 0..term::COLS {
            term::put_at_colored(x, y, b' ', term::BLACK, bg);
        }
    }
    draw_panel();
}

fn draw_panel() {
    let bg = term::DARK_GRAY;
    let fg = term::WHITE;
    // panel bar on row 0
    for x in 0..term::COLS {
        term::put_at_colored(x, 0, b' ', fg, bg);
    }
    term::draw_text_at_colored(1, 0, "TempleRust", term::YELLOW, bg);
    // app launchers
    term::draw_text_at_colored(13, 0, "[ Term ]", term::LIGHT_GREEN, term::BLUE);
    term::draw_text_at_colored(23, 0, "[ Files ]", term::LIGHT_CYAN, term::BLUE);
    term::draw_text_at_colored(34, 0, "[ Calc ]", term::YELLOW, term::BLUE);
    term::draw_text_at_colored(44, 0, "[ Monitor ]", term::LIGHT_GREEN, term::BLUE);
    // right side: clock + fps
    let secs = crate::shell::uptime_ms() / 1000;
    let (h, m, s) = ((secs / 3600) % 100, (secs / 60) % 60, secs % 60);
    let mut tb = [0u8; 16];
    // HH:MM:SS
    tb[0] = b'0' + (h / 10) as u8;
    tb[1] = b'0' + (h % 10) as u8;
    tb[2] = b':';
    tb[3] = b'0' + (m / 10) as u8;
    tb[4] = b'0' + (m % 10) as u8;
    tb[5] = b':';
    tb[6] = b'0' + (s / 10) as u8;
    tb[7] = b'0' + (s % 10) as u8;
    if let Ok(ts) = core::str::from_utf8(&tb[..8]) {
        let mut info = [0u8; 32];
        let mut i = 0usize;
        for &c in b"UP " {
            info[i] = c;
            i += 1;
        }
        for &c in ts.as_bytes() {
            info[i] = c;
            i += 1;
        }
        for &c in b"  FPS " {
            info[i] = c;
            i += 1;
        }
        // fps
        let f = term::fps();
        let mut fb = [0u8; 10];
        let mut j = fb.len();
        let mut v = f;
        if v == 0 {
            j -= 1;
            fb[j] = b'0';
        }
        while v > 0 {
            j -= 1;
            fb[j] = b'0' + (v % 10) as u8;
            v /= 10;
        }
        for &c in &fb[j..] {
            info[i] = c;
            i += 1;
        }
        if let Ok(s) = core::str::from_utf8(&info[..i]) {
            let col = term::COLS.saturating_sub(s.len() + 1);
            term::draw_text_at_colored(col, 0, s, term::LIGHT_GRAY, bg);
        }
    }
}

fn handle_panel_click(col: usize) -> bool {
    // [ Term ] 13..21, [ Files ] 23..32, [ Calc ] 34..42, [ Monitor ] 44..55
    if col >= 13 && col <= 21 {
        open(Kind::Terminal);
        true
    } else if col >= 23 && col <= 32 {
        open(Kind::FileMgr);
        true
    } else if col >= 34 && col <= 42 {
        open(Kind::Calc);
        true
    } else if col >= 44 && col <= 55 {
        open(Kind::SysMon);
        true
    } else {
        false
    }
}

/// Draw a window's cell buffer directly to the framebuffer at a pixel
/// position — same approach the mouse cursor uses (fb::fill_rect at raw
/// pixels), so windows move freely instead of snapping to the cell grid.
fn draw_window_to_fb(x_px: isize, y_px: isize, buf: *const Cell, w: usize, h: usize) {
    let cw = crate::fb::cell_w().max(1) as isize;
    let ch = crate::fb::cell_h().max(1) as isize;
    let fw = term::COLS as isize * cw;
    let fh = term::ROWS as isize * ch;
    for row in 0..h {
        for col in 0..w {
            let cell = unsafe { *buf.add(row * w + col) };
            let px = x_px + col as isize * cw;
            let py = y_px + row as isize * ch;
            if px < 0 || px >= fw || py < 0 || py >= fh {
                continue;
            }
            let px = px as usize;
            let py = py as usize;
            crate::fb::fill_rect(px, py, cw as usize, ch as usize, cell.bg);
            if cell.ch != b' ' {
                crate::fb::draw_glyph_at_px(px, py, cell.ch, cell.fg);
            }
        }
    }
}

/// Fill desktop pixels below the panel bar that are not covered by any open
/// window. This avoids erasing active windows to white on the visible
/// framebuffer every frame (which caused windows to flash/disappear), while
/// still cleanly erasing trails left behind when a window moves or closes.
unsafe fn fill_uncovered_desktop(wins: *const Win, n: usize) {
    let cw = crate::fb::cell_w().max(1) as isize;
    let ch = crate::fb::cell_h().max(1) as isize;
    let fw = (term::COLS as isize * cw) as usize;
    let fh = (term::ROWS as isize * ch) as usize;
    let start_y = ch.max(0) as usize;

    let mut spans = [(0usize, 0usize); MAX_WINDOWS];
    for py in start_y..fh {
        let py_i = py as isize;
        let mut count = 0usize;
        for i in 0..n {
            let w = &*wins.add(i);
            let top = w.y;
            let bot = w.y + (w.h as isize + 1) * ch;
            if py_i >= top && py_i < bot {
                let x0 = w.x.clamp(0, fw as isize) as usize;
                let x1 = (w.x + w.w as isize * cw).clamp(0, fw as isize) as usize;
                if x0 < x1 {
                    spans[count] = (x0, x1);
                    count += 1;
                }
            }
        }
        if count == 0 {
            crate::fb::fill_rect(0, py, fw, 1, term::WHITE);
            continue;
        }
        // Insertion sort by start X (n <= MAX_WINDOWS = 6).
        for i in 1..count {
            let key = spans[i];
            let mut j = i;
            while j > 0 && spans[j - 1].0 > key.0 {
                spans[j] = spans[j - 1];
                j -= 1;
            }
            spans[j] = key;
        }
        let mut cur = 0usize;
        for &(x0, x1) in &spans[..count] {
            if x0 > cur {
                crate::fb::fill_rect(cur, py, x0 - cur, 1, term::WHITE);
            }
            if x1 > cur {
                cur = x1;
            }
        }
        if cur < fw {
            crate::fb::fill_rect(cur, py, fw - cur, 1, term::WHITE);
        }
    }
}

/// Draw a window title bar directly to the framebuffer at a pixel position.
fn draw_title_to_fb(kind: Kind, x_px: isize, y_px: isize, w: usize, focused: bool) {
    let cw = crate::fb::cell_w().max(1) as isize;
    let ch = crate::fb::cell_h().max(1) as isize;
    let fw = term::COLS as isize * cw;
    let fh = term::ROWS as isize * ch;
    if y_px < 0 || y_px >= fh {
        return;
    }
    let (fg, bg) = if focused {
        (term::WHITE, term::DARK_GRAY)
    } else {
        (term::LIGHT_GRAY, term::BLACK)
    };
    // Fill title bar background
    for i in 0..w as isize {
        let px = x_px + i * cw;
        if px >= 0 && px < fw {
            crate::fb::fill_rect(px as usize, y_px as usize, cw as usize, ch as usize, bg);
        }
    }
    // Title text
    let t = kind.title();
    for (i, b) in t.bytes().enumerate() {
        let px = x_px + (2 + i) as isize * cw;
        if px >= 0 && px < fw.saturating_sub(4 * cw) {
            crate::fb::draw_glyph_at_px(
                px as usize,
                y_px as usize,
                b,
                if focused { term::YELLOW } else { fg },
            );
        }
    }
    // Close button [X]
    let bx = x_px + (w as isize - 3) * cw;
    if bx >= 0 && bx < fw {
        for (offset, ch) in [b'[', b'X', b']'].iter().enumerate() {
            let gx = bx + offset as isize * cw;
            if gx >= 0 && gx < fw {
                crate::fb::draw_glyph_at_px(gx as usize, y_px as usize, *ch, term::LIGHT_RED);
            }
        }
    }
}

/// One compositor frame: input routing, app updates, compositing.
pub fn frame() {
    unsafe {
        let mut n = *core::ptr::addr_of!(N);
        let wins = core::ptr::addr_of_mut!(WINS) as *mut Win;
        let cw = crate::fb::cell_w().max(1) as isize;
        let ch = crate::fb::cell_h().max(1) as isize;

        // --- input -------------------------------------------------------
        let key = keyboard::poll();
        let mev = mouse::poll();

        let mut drag = *core::ptr::addr_of!(DRAG);
        let mut gdx = *core::ptr::addr_of!(GRAB_DX);
        let mut gdy = *core::ptr::addr_of!(GRAB_DY);

        // press edge detection
        let prev_left = *core::ptr::addr_of!(PREV_LEFT);
        let left_now = mev.map(|m| m.left).unwrap_or(false);
        let pressed = left_now && !prev_left;
        core::ptr::addr_of_mut!(PREV_LEFT).write(left_now);

        if let Some(mev) = mev {
            let mx = mev.x as isize;
            let my = mev.y as isize;
            let mcol = mx / cw;
            let mrow = my / ch;
            if mev.wheel != 0 {
                for i in (0..n).rev() {
                    let win = &*wins.add(i);
                    let wx = win.x;
                    let wy = win.y;
                    let ww_px = win.w as isize * cw;
                    let wh_px = win.h as isize * ch;
                    if win.kind == Kind::Terminal
                        && mx >= wx
                        && mx < wx + ww_px
                        && my >= wy + ch
                        && my < wy + ch + wh_px
                    {
                        crate::terminal::scroll_wheel(mev.wheel);
                        (*wins.add(i)).changed = true;
                        break;
                    }
                }
            }

            if left_now {
                if !drag && pressed {
                    // hit-test windows topmost first (in pixels, matching rendering)
                    let mut hit: usize = usize::MAX;
                    let mut window_hit = false;
                    for i in (0..n).rev() {
                        let w = &*wins.add(i);
                        let wx = w.x;
                        let wy = w.y;
                        let ww_px = w.w as isize * cw;
                        let wh_px = w.h as isize * ch;
                        // title bar
                        if my >= wy && my < wy + ch && mx >= wx && mx < wx + ww_px {
                            window_hit = true;
                            if mx >= wx + (w.w as isize - 3) * cw {
                                close(i);
                            } else {
                                hit = i;
                                drag = true;
                                // pixel offset from window left/top edge to mouse
                                gdx = mx - w.x;
                                gdy = my - w.y;
                                core::ptr::addr_of_mut!(GRAB_DX).write(gdx);
                                core::ptr::addr_of_mut!(GRAB_DY).write(gdy);
                                core::ptr::addr_of_mut!(DRAG).write(true);
                            }
                            break;
                        }
                        // client area (below the title bar)
                        if my >= wy + ch && my < wy + ch + wh_px && mx >= wx && mx < wx + ww_px {
                            window_hit = true;
                            hit = i;
                            break;
                        }
                    }
                    if hit != usize::MAX && hit < *core::ptr::addr_of!(N) {
                        raise(hit);
                    }
                    if !window_hit && mrow == 0 {
                        handle_panel_click(mcol as usize);
                    }
                } else if drag {
                    let nn = *core::ptr::addr_of!(N);
                    if nn > 0 {
                        let i = nn - 1;
                        let w = &mut *wins.add(i);
                        let max_x = (term::COLS as isize * cw - w.w as isize * cw).max(0);
                        let max_y = (term::ROWS as isize * ch - w.h as isize * ch - ch).max(1 * ch);
                        let nx = (mx - gdx).clamp(0, max_x);
                        let ny = (my - gdy).clamp(1 * ch, max_y);
                        if nx != w.x || ny != w.y {
                            w.x = nx;
                            w.y = ny;
                        }
                    }
                }
            } else if drag {
                drag = false;
                core::ptr::addr_of_mut!(DRAG).write(false);
            }
        }

        n = *core::ptr::addr_of!(N);

        // --- app frames --------------------------------------------------
        let focused = if n > 0 { n - 1 } else { 0 };
        for i in 0..n {
            let (kind, wx, wy, w, h) = {
                let wp = &*wins.add(i);
                (wp.kind, wp.x, wp.y, wp.w, wp.h)
            };
            let is_focus = n > 0 && i == focused && !drag;
            let a = api(kind);
            let click = if is_focus && pressed {
                mev.map(|m| {
                    (
                        m.x as isize - wx,
                        m.y as isize - (wy + ch),
                    )
                })
                .filter(|(dx, dy)| *dx >= 0 && *dy >= 0)
                .map(|(dx, dy)| ((dx / cw) as usize, (dy / ch) as usize))
                .filter(|(c, r)| *c < w && *r < h)
            } else {
                None
            };
            term::begin_target((a.target)(), w, h);
            let keep = (a.frame)(is_focus, if is_focus { key } else { None }, click);
            term::end_target();
            if !keep {
                close(i);
                break; // restart frame logic next tick (simple)
            } else {
                let wp = &mut *wins.add(i);
                wp.changed = true;
            }
        }

        // --- composite ----------------------------------------------------
        n = *core::ptr::addr_of!(N);
        // Update panel bar and fill only desktop pixels not covered by any
        // window so windows are never wiped to white before being redrawn.
        draw_panel();
        fill_uncovered_desktop(wins, n);
        // Draw each window client area below its one-cell title bar (bottom
        // to top, painter's algorithm).
        for i in 0..n {
            let (kind, x, y, w, h) = {
                let wp = &*wins.add(i);
                (wp.kind, wp.x, wp.y, wp.w, wp.h)
            };
            draw_window_to_fb(x, y + ch, (api(kind).buffer)(), w, h);
        }
        // Title bars sit at y..y+ch, directly above each client area.
        for i in 0..n {
            let (kind, x, y, w) = {
                let wp = &*wins.add(i);
                (wp.kind, wp.x, wp.y, wp.w)
            };
            draw_title_to_fb(kind, x, y, w, i == n.saturating_sub(1));
        }
        mouse::draw_cursor();
    }
}
