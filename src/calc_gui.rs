//! Graphical interactive Calculator (CalcGui) — a movable, resizable WM window.
//!
//! Everything is laid out in pixels on the app's palette-indexed surface; the
//! border, display box and 4x4 keypad reflow to whatever client size the WM
//! gives the window.

use crate::expr;
use crate::keyboard::Key;
use crate::term;
use crate::{fb, gfx};

use crate::wm::SURF_CALC_ADDR;

struct State {
    expr: [u8; 32],
    expr_len: usize,
    result: Option<i64>,
}

static mut STATE: State = State {
    expr: [0; 32],
    expr_len: 0,
    result: None,
};

static mut LAST_W: usize = 0;
static mut LAST_H: usize = 0;
static mut LAST_FW: usize = 0;

pub fn win_size() -> (usize, usize) {
    (fb::font_w() * 30, fb::font_h() * 18)
}

pub fn win_surface() -> *mut u8 {
    SURF_CALC_ADDR as *mut u8
}

/// Legacy entry point (menu / REPL command): open as a WM window.
pub fn run() {
    crate::wm::open(crate::wm::Kind::Calc);
}

pub fn win_open() {
    unsafe {
        let s = core::ptr::addr_of_mut!(STATE);
        (*s).expr = [0; 32];
        (*s).expr_len = 0;
        (*s).result = None;
        core::ptr::addr_of_mut!(LAST_W).write(gfx::width());
        core::ptr::addr_of_mut!(LAST_H).write(gfx::height());
        core::ptr::addr_of_mut!(LAST_FW).write(gfx::font_w());
    }
    draw_all();
}

/// One frame: process input, draw into the pixel surface. Returns false only
/// when the user asked to close the window.
pub fn win_frame(
    focused: bool,
    key: Option<Key>,
    click: Option<(usize, usize)>,
) -> bool {
    unsafe {
        let s = core::ptr::addr_of_mut!(STATE);
        let mut changed = false;

        let w = gfx::width();
        let h = gfx::height();
        let fw = gfx::font_w();
        if w != *core::ptr::addr_of!(LAST_W)
            || h != *core::ptr::addr_of!(LAST_H)
            || fw != *core::ptr::addr_of!(LAST_FW)
        {
            core::ptr::addr_of_mut!(LAST_W).write(w);
            core::ptr::addr_of_mut!(LAST_H).write(h);
            core::ptr::addr_of_mut!(LAST_FW).write(fw);
            draw_all();
        }

        if focused {
            if let Some(key) = key {
                match key {
                    Key::Esc | Key::Char(b'q') | Key::Char(b'Q') => return false,
                    Key::Char(c) => match c {
                        b'0'..=b'9' | b'+' | b'-' | b'*' | b'/' | b'(' | b')' => {
                            if (*s).expr_len < (*s).expr.len() - 1 {
                                (*s).expr[(*s).expr_len] = c;
                                (*s).expr_len += 1;
                                (*s).result = None;
                                changed = true;
                            }
                        }
                        b'=' => {
                            eval(&mut *s);
                            changed = true;
                        }
                        b'c' | b'C' => {
                            (*s).expr_len = 0;
                            (*s).result = None;
                            changed = true;
                        }
                        _ => {}
                    },
                    Key::Enter => {
                        eval(&mut *s);
                        changed = true;
                    }
                    Key::Backspace => {
                        if (*s).expr_len > 0 {
                            (*s).expr_len -= 1;
                            (*s).result = None;
                            changed = true;
                        }
                    }
                    _ => {}
                }
            }

            if let Some((px, py)) = click {
                'outer: for r in 0..4 {
                    for c in 0..4 {
                        if let Some((bx, by, bw, bh)) = button_rect(w, h, r, c) {
                            if px >= bx && px < bx + bw && py >= by && py < by + bh {
                                let label = BTNS[r][c];
                                match label {
                                    "=" => eval(&mut *s),
                                    "C" => {
                                        (*s).expr_len = 0;
                                        (*s).result = None;
                                    }
                                    _ => {
                                        if (*s).expr_len < (*s).expr.len() - 1 {
                                            (*s).expr[(*s).expr_len] = label.as_bytes()[0];
                                            (*s).expr_len += 1;
                                            (*s).result = None;
                                        }
                                    }
                                }
                                changed = true;
                                break 'outer;
                            }
                        }
                    }
                }
            }
        }

        if changed {
            let l = layout(w, h);
            draw_display(&l);
        }
        true
    }
}

unsafe fn eval(s: &mut State) {
    if let Ok(txt) = core::str::from_utf8(&s.expr[..s.expr_len]) {
        s.result = expr::eval(txt);
    }
}

// --- pixel layout --------------------------------------------------------------

struct Layout {
    inner_x: usize,
    inner_w: usize,
    disp_y: usize,
    disp_h: usize,
    keys_y: usize,
    keys_h: usize,
    gap: usize,
}

fn layout(w: usize, h: usize) -> Layout {
    let fw = gfx::font_w().max(1);
    let fh = gfx::font_h().max(1);
    let pad = (fw / 2).max(2);
    let inner_x = 1 + pad;
    let inner_w = w.saturating_sub(inner_x * 2);
    let disp_y = 1 + pad;
    let disp_h = (fh + pad * 2)
        .min(h.saturating_sub(disp_y + 1 + pad))
        .max(0);
    let keys_y = disp_y + disp_h + pad / 2;
    let keys_h = h.saturating_sub(1 + pad).saturating_sub(keys_y);
    Layout {
        inner_x,
        inner_w,
        disp_y,
        disp_h,
        keys_y,
        keys_h,
        gap: (pad / 2).max(2),
    }
}

fn button_rect(w: usize, h: usize, r: usize, c: usize) -> Option<(usize, usize, usize, usize)> {
    let l = layout(w, h);
    if l.inner_w == 0 || l.keys_h == 0 || r >= 4 || c >= 4 {
        return None;
    }
    let col_w = l.inner_w / 4;
    let row_h = l.keys_h / 4;
    if col_w <= l.gap || row_h <= l.gap {
        return None;
    }
    let bx = l.inner_x + c * col_w + l.gap / 2;
    let by = l.keys_y + r * row_h + l.gap / 2;
    let bw = col_w - l.gap;
    let bh = row_h - l.gap;
    Some((bx, by, bw, bh))
}

// --- drawing (all coordinates surface-relative pixels) -------------------------

fn draw_all() {
    let w = gfx::width();
    let h = gfx::height();
    if w == 0 || h == 0 {
        return;
    }
    let bg = term::LIGHT_GRAY;
    let border = term::DARK_GRAY;
    gfx::clear(bg);
    gfx::stroke_rect(0, 0, w, h, 1, border);

    let l = layout(w, h);
    if l.inner_w > 0 && l.disp_h > 0 {
        gfx::fill_rect(l.inner_x, l.disp_y, l.inner_w, l.disp_h, term::WHITE);
        gfx::stroke_rect(l.inner_x, l.disp_y, l.inner_w, l.disp_h, 1, border);
    }
    draw_display(&l);

    let fw = gfx::font_w();
    let fh = gfx::font_h();
    for r in 0..4 {
        for c in 0..4 {
            if let Some((bx, by, bw, bh)) = button_rect(w, h, r, c) {
                gfx::fill_rect(bx, by, bw, bh, term::CYAN);
                gfx::stroke_rect(bx, by, bw, bh, 1, border);
                let label = BTNS[r][c];
                let tw = label.len() * fw;
                if tw + 4 <= bw && fh + 2 <= bh {
                    let tx = bx + (bw - tw) / 2;
                    let ty = by + (bh - fh) / 2;
                    gfx::draw_text(tx, ty, label, term::BLACK, term::CYAN);
                }
            }
        }
    }
}

fn draw_display(l: &Layout) {
    let fh = gfx::font_h();
    let fw = gfx::font_w();
    if l.inner_w < 4 || l.disp_h < fh + 4 || fw == 0 {
        return;
    }
    let border = 1;
    let pad = (fw / 2).max(2);
    let box_x = l.inner_x + border;
    let box_w = l.inner_w.saturating_sub(border * 2);
    let box_y = l.disp_y + border;
    let box_h = l.disp_h.saturating_sub(border * 2);
    if box_w == 0 || box_h == 0 {
        return;
    }
    gfx::fill_rect(box_x, box_y, box_w, box_h, term::WHITE);
    let max_w = box_w.saturating_sub(pad * 2);
    if max_w < fw {
        return;
    }
    let text_y = box_y + (box_h.saturating_sub(fh)) / 2;

    unsafe {
        let s = &*core::ptr::addr_of!(STATE);
        if let Some(v) = s.result {
            let mut buf = [0u8; 24];
            let len = put_i64(v, &mut buf);
            let txt = core::str::from_utf8(&buf[..len]).unwrap_or("0");
            draw_right_tail(box_x + pad, text_y, max_w, txt, term::BLUE);
        } else {
            let txt = core::str::from_utf8(&s.expr[..s.expr_len]).unwrap_or("");
            draw_right_tail(box_x + pad, text_y, max_w, txt, term::BLACK);
        }
    }
}

fn draw_right_tail(x: usize, y: usize, max_w: usize, text: &str, fg: u8) {
    let fw = gfx::font_w();
    if fw == 0 || max_w < fw {
        return;
    }
    let max_chars = max_w / fw;
    let bytes = text.as_bytes();
    let start = bytes.len().saturating_sub(max_chars);
    if let Ok(vis) = core::str::from_utf8(&bytes[start..]) {
        let tx = x + max_w - vis.len() * fw;
        gfx::draw_text(tx, y, vis, fg, term::WHITE);
    }
}

fn put_i64(v: i64, buf: &mut [u8]) -> usize {
    let mut tmp = [0u8; 20];
    let mut n = 0usize;
    let mut u = v.unsigned_abs();
    if u == 0 {
        tmp[0] = b'0';
        n = 1;
    }
    while u > 0 {
        tmp[n] = b'0' + (u % 10) as u8;
        n += 1;
        u /= 10;
    }
    let mut i = 0usize;
    if v < 0 {
        buf[0] = b'-';
        i = 1;
    }
    for j in (0..n).rev() {
        buf[i] = tmp[j];
        i += 1;
    }
    i
}

const BTNS: [[&str; 4]; 4] = [
    ["7", "8", "9", "/"],
    ["4", "5", "6", "*"],
    ["1", "2", "3", "-"],
    ["0", "C", "=", "+"],
];
