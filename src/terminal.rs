//! Terminal window: a REPL running inside a resizable pixel WM window.
//!
//! The window surface is an 8-bit palette pixel buffer owned by the WM. The
//! terminal itself keeps a text model (characters with fg/bg colors plus
//! scrollback history) sized dynamically from the current surface pixels and
//! font metrics, then renders that model into the pixel surface when dirty.

use crate::keyboard::Key;
use crate::shell;
use crate::term;
use crate::vfs;
use crate::{fb, gfx};

const MAX_COLS: usize = 256;
const MAX_ROWS: usize = 128;
const HISTORY: usize = 256;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct TCell {
    ch: u8,
    fg: u8,
    bg: u8,
    _pad: u8,
}

const fn blank() -> TCell {
    TCell {
        ch: b' ',
        fg: term::LIGHT_GRAY,
        bg: term::BLACK,
        _pad: 0,
    }
}

#[inline]
fn live_ptr() -> *mut TCell {
    crate::wm::TERM_TEXT_ADDR as *mut TCell
}

#[inline]
fn hist_ptr() -> *mut TCell {
    crate::wm::TERM_HIST_ADDR as *mut TCell
}

pub fn win_surface() -> *mut u8 {
    crate::wm::SURF_TERM_ADDR as *mut u8
}

pub fn win_size() -> (usize, usize) {
    // Preferred pixel size; the WM clamps it to the available desktop.
    (84 * fb::font_w(), 24 * fb::font_h())
}

struct Console {
    cols: usize,
    rows: usize,
    cx: usize,
    cy: usize,
    fg: u8,
    bg: u8,
}

static mut CON: Console = Console {
    cols: 0,
    rows: 0,
    cx: 0,
    cy: 0,
    fg: term::LIGHT_GRAY,
    bg: term::BLACK,
};

static mut HIST_HEAD: usize = 0;
static mut HIST_LEN: usize = 0;
static mut VIEW_OFFSET: usize = 0;
static mut DIRTY: bool = true;
static mut SURF_W: usize = 0;
static mut SURF_H: usize = 0;

pub fn mark_dirty() {
    unsafe {
        core::ptr::addr_of_mut!(DIRTY).write(true);
    }
}

// --- terminal text model (console backend used by term::...) ----------------

pub fn con_cols() -> usize {
    unsafe { (*core::ptr::addr_of!(CON)).cols.max(1) }
}

pub fn con_rows() -> usize {
    unsafe { (*core::ptr::addr_of!(CON)).rows.max(1) }
}

pub fn con_set_cursor(x: usize, y: usize) {
    unsafe {
        let c = &mut *core::ptr::addr_of_mut!(CON);
        c.cx = x.min(c.cols.saturating_sub(1));
        c.cy = y.min(c.rows.saturating_sub(1));
    }
}

pub fn con_cursor() -> (usize, usize) {
    unsafe {
        let c = &*core::ptr::addr_of!(CON);
        (c.cx, c.cy)
    }
}

pub fn con_set_colors(fg: u8, bg: u8) {
    unsafe {
        let c = &mut *core::ptr::addr_of_mut!(CON);
        c.fg = fg;
        c.bg = bg;
    }
}

pub fn con_set_fg(fg: u8) {
    unsafe {
        (*core::ptr::addr_of_mut!(CON)).fg = fg;
    }
}

pub fn con_set_bg(bg: u8) {
    unsafe {
        (*core::ptr::addr_of_mut!(CON)).bg = bg;
    }
}

pub fn con_colors() -> (u8, u8) {
    unsafe {
        let c = &*core::ptr::addr_of!(CON);
        (c.fg, c.bg)
    }
}

pub fn con_put_at(x: usize, y: usize, ch: u8, fg: u8, bg: u8) {
    unsafe {
        let c = &*core::ptr::addr_of!(CON);
        if x < c.cols && y < c.rows {
            *live_ptr().add(y * MAX_COLS + x) = TCell { ch, fg, bg, _pad: 0 };
            mark_dirty();
        }
    }
}

fn capture_row(row: usize) {
    unsafe {
        let c = &*core::ptr::addr_of!(CON);
        if c.cols == 0 || c.rows == 0 {
            return;
        }
        let head = *core::ptr::addr_of!(HIST_HEAD);
        let dst = hist_ptr().add(head * MAX_COLS);
        let src = live_ptr().add(row * MAX_COLS);
        for col in 0..MAX_COLS {
            *dst.add(col) = if col < c.cols { *src.add(col) } else { blank() };
        }
        core::ptr::addr_of_mut!(HIST_HEAD).write((head + 1) % HISTORY);
        let len = *core::ptr::addr_of!(HIST_LEN);
        core::ptr::addr_of_mut!(HIST_LEN).write((len + 1).min(HISTORY));
    }
}

fn scroll_up() {
    unsafe {
        let c = &*core::ptr::addr_of!(CON);
        if c.rows == 0 || c.cols == 0 {
            return;
        }
        capture_row(0);
        let live = live_ptr();
        for row in 0..c.rows - 1 {
            let src = live.add((row + 1) * MAX_COLS);
            let dst = live.add(row * MAX_COLS);
            for col in 0..MAX_COLS {
                *dst.add(col) = *src.add(col);
            }
        }
        let last = live.add((c.rows - 1) * MAX_COLS);
        for col in 0..MAX_COLS {
            *last.add(col) = blank();
        }
        let cm = &mut *core::ptr::addr_of_mut!(CON);
        cm.cy = cm.rows - 1;
        cm.cx = 0;
        mark_dirty();
    }
}

fn newline_inner() {
    unsafe {
        let scroll;
        {
            let c = &mut *core::ptr::addr_of_mut!(CON);
            c.cx = 0;
            scroll = c.cy + 1 >= c.rows;
            if !scroll {
                c.cy += 1;
            }
        }
        if scroll {
            // scroll_up already placed cursor on the last row.
            scroll_up();
        }
        let c = &mut *core::ptr::addr_of_mut!(CON);
        if c.cy >= c.rows {
            c.cy = c.rows.saturating_sub(1);
        }
    }
}

pub fn con_newline() {
    newline_inner();
}

pub fn con_backspace(fg: u8, bg: u8) {
    unsafe {
        let c = &mut *core::ptr::addr_of_mut!(CON);
        if c.cx > 0 {
            c.cx -= 1;
            let x = c.cx;
            let y = c.cy;
            *live_ptr().add(y * MAX_COLS + x) = TCell { ch: b' ', fg, bg, _pad: 0 };
            mark_dirty();
        }
    }
}

pub fn con_put_char_colored(ch: u8, fg: u8, bg: u8) {
    unsafe {
        let c = &mut *core::ptr::addr_of_mut!(CON);
        c.fg = fg;
        c.bg = bg;
        if c.cols == 0 || c.rows == 0 {
            return;
        }
        match ch {
            b'\n' => newline_inner(),
            b'\r' => c.cx = 0,
            b'\t' => {
                for _ in 0..4 {
                    con_put_char_colored(b' ', fg, bg);
                }
            }
            8 => con_backspace(fg, bg),
            _ => {
                let x = c.cx;
                let y = c.cy;
                *live_ptr().add(y * MAX_COLS + x) = TCell { ch, fg, bg, _pad: 0 };
                mark_dirty();
                let nx = x + 1;
                if nx >= c.cols {
                    newline_inner();
                } else {
                    c.cx = nx;
                }
            }
        }
    }
}

pub fn con_scroll() {
    scroll_up();
}

pub fn con_clear() {
    unsafe {
        let c = &mut *core::ptr::addr_of_mut!(CON);
        let b = blank();
        let live = live_ptr();
        for row in 0..c.rows {
            let base = live.add(row * MAX_COLS);
            for col in 0..MAX_COLS {
                *base.add(col) = b;
            }
        }
        c.cx = 0;
        c.cy = 0;
        c.fg = term::LIGHT_GRAY;
        c.bg = term::BLACK;
        mark_dirty();
    }
}

// --- geometry / rendering ----------------------------------------------------

fn sync_geometry() -> bool {
    unsafe {
        let sw = gfx::width();
        let sh = gfx::height();
        if sw == 0 || sh == 0 {
            return false;
        }
        core::ptr::addr_of_mut!(SURF_W).write(sw);
        core::ptr::addr_of_mut!(SURF_H).write(sh);
        let fw = fb::font_w().max(1);
        let fh = fb::font_h().max(1);
        let new_cols = (sw / fw).clamp(1, MAX_COLS);
        let new_rows = (sh / fh).clamp(1, MAX_ROWS);
        let c = &mut *core::ptr::addr_of_mut!(CON);
        if new_cols == c.cols && new_rows == c.rows {
            return false;
        }
        let old_cols = c.cols;
        let old_rows = c.rows;
        let live = live_ptr();
        for r in 0..new_rows {
            for col in 0..new_cols {
                let cell = if r < old_rows && col < old_cols {
                    *live.add(r * MAX_COLS + col)
                } else {
                    blank()
                };
                *live.add(r * MAX_COLS + col) = cell;
            }
        }
        c.cols = new_cols;
        c.rows = new_rows;
        c.cx = c.cx.min(new_cols.saturating_sub(1));
        c.cy = c.cy.min(new_rows.saturating_sub(1));
        core::ptr::addr_of_mut!(DIRTY).write(true);
        true
    }
}

fn reset_geometry() {
    unsafe {
        let sw = gfx::width().max(1);
        let sh = gfx::height().max(1);
        core::ptr::addr_of_mut!(SURF_W).write(sw);
        core::ptr::addr_of_mut!(SURF_H).write(sh);
        let fw = fb::font_w().max(1);
        let fh = fb::font_h().max(1);
        let cols = (sw / fw).clamp(1, MAX_COLS);
        let rows = (sh / fh).clamp(1, MAX_ROWS);
        let c = &mut *core::ptr::addr_of_mut!(CON);
        c.cols = cols;
        c.rows = rows;
        c.cx = 0;
        c.cy = 0;
        c.fg = term::LIGHT_GRAY;
        c.bg = term::BLACK;
        let live = live_ptr();
        for r in 0..rows {
            let base = live.add(r * MAX_COLS);
            for col in 0..MAX_COLS {
                *base.add(col) = blank();
            }
        }
    }
}

fn render_model() {
    unsafe {
        let sw = gfx::width();
        let sh = gfx::height();
        if sw == 0 || sh == 0 {
            return;
        }
        let fw = fb::font_w().max(1);
        let fh = fb::font_h().max(1);
        let c = &*core::ptr::addr_of!(CON);
        let cols = c.cols.min((sw / fw).max(1));
        let rows = c.rows.min((sh / fh).max(1));
        gfx::clear(term::BLACK);

        let avail = (*core::ptr::addr_of!(HIST_LEN)).min(HISTORY);
        let off = (*core::ptr::addr_of!(VIEW_OFFSET)).min(avail);
        let first = avail.saturating_sub(off);
        let head = *core::ptr::addr_of!(HIST_HEAD);
        let live = live_ptr();
        let hist = hist_ptr();
        let fixed_blank = blank();

        for row in 0..rows {
            let logical = first + row;
            let row_src: *const TCell = if logical < avail {
                let idx = (head + HISTORY - avail + logical) % HISTORY;
                hist.add(idx * MAX_COLS)
            } else {
                let live_row = logical - avail;
                if live_row < c.rows {
                    live.add(live_row * MAX_COLS)
                } else {
                    &fixed_blank as *const TCell
                }
            };
            let py = row * fh;
            for col in 0..cols {
                let cell = *row_src.add(col);
                if cell.bg != term::BLACK {
                    gfx::fill_rect(col * fw, py, fw, fh, cell.bg);
                }
                if cell.ch != b' ' {
                    gfx::draw_char(col * fw, py, cell.ch, cell.fg, cell.bg);
                } else if cell.bg == term::BLACK {
                    // already cleared to black
                }
            }
        }
        core::ptr::addr_of_mut!(DIRTY).write(false);
    }
}

pub fn render_if_dirty() {
    unsafe {
        if *core::ptr::addr_of!(DIRTY) {
            render_model();
        }
    }
}

// --- terminal window state ---------------------------------------------------

struct State {
    input: [u8; shell::MAX_LINE],
    len: usize,
    cx: usize,
    cy: usize,
    on: bool,
    last_blink: u64,
    ready: bool,
    last_focused: bool,
}

static mut ST: State = State {
    input: [0; shell::MAX_LINE],
    len: 0,
    cx: 0,
    cy: 0,
    on: true,
    last_blink: 0,
    ready: false,
    last_focused: false,
};

fn prompt() {
    term::set_tgt_colors(term::LIGHT_GREEN, term::BLACK);
    term::print_str(vfs::cwd_str());
    term::set_tgt_colors(term::LIGHT_CYAN, term::BLACK);
    term::print_str(" $ ");
    term::set_tgt_colors(term::LIGHT_GRAY, term::BLACK);
}

fn fill_bg() {
    con_clear();
}

fn input_capacity(st: &State) -> usize {
    let cols = con_cols();
    let start = st.cx.min(cols.saturating_sub(1));
    cols.saturating_sub(start).saturating_sub(1)
}

fn input_cursor(st: &State) -> (usize, usize) {
    let cols = con_cols();
    let start = st.cx.min(cols.saturating_sub(1));
    let shown = st.len.min(input_capacity(st));
    let x = (start + shown).min(cols.saturating_sub(1));
    (x, st.cy.min(con_rows().saturating_sub(1)))
}

fn redraw_input(st: &mut State) {
    let cols = con_cols();
    let rows = con_rows();
    if st.cy >= rows {
        st.cy = rows.saturating_sub(1);
    }
    if st.cx >= cols {
        st.cx = cols.saturating_sub(1);
    }
    let cap = input_capacity(st);
    let start = st.len.saturating_sub(cap);
    term::set_tgt_cursor(st.cx, st.cy);
    term::set_tgt_colors(term::LIGHT_GRAY, term::BLACK);
    for &b in &st.input[start..st.len] {
        term::put_char(b);
    }
    let (ex, ey) = term::tgt_cursor();
    if ey == st.cy {
        for x in ex..cols {
            term::put_at_colored(x, st.cy, b' ', term::LIGHT_GRAY, term::BLACK);
        }
    }
    let (cx, cy) = input_cursor(st);
    term::set_tgt_cursor(cx, cy);
}

fn draw_input_cursor(st: &State, focused: bool, lit: bool) {
    let (cx, cy) = input_cursor(st);
    let ch = if lit { 0xdb } else { b' ' };
    term::put_at_colored(cx, cy, ch, term::LIGHT_GRAY, term::BLACK);
    let _ = (st, focused);
}

/// Open (or focus) the Terminal window and launch Ted inside it.
pub fn open_editor(path: &str) {
    crate::wm::open(crate::wm::Kind::Terminal);
    let saved = gfx::save();
    unsafe {
        let w = (*core::ptr::addr_of!(SURF_W)).max(1);
        let h = (*core::ptr::addr_of!(SURF_H)).max(1);
        gfx::begin(win_surface(), w, h);
    }
    term::begin_console();
    unsafe {
        core::ptr::addr_of_mut!(VIEW_OFFSET).write(0);
    }
    let resized = sync_geometry();
    if resized {
        unsafe {
            let st = &mut *core::ptr::addr_of_mut!(ST);
            st.cx = st.cx.min(con_cols().saturating_sub(1));
            st.cy = st.cy.min(con_rows().saturating_sub(1));
        }
    }
    crate::editor::open(path);
    mark_dirty();
    render_if_dirty();
    term::end_console();
    gfx::restore(saved);
}

pub fn scroll_wheel(delta: i8) {
    unsafe {
        let off = *core::ptr::addr_of!(VIEW_OFFSET);
        let len = *core::ptr::addr_of!(HIST_LEN);
        let next = if delta > 0 {
            off.saturating_sub((delta as usize) * 3)
        } else {
            off.saturating_add((delta.unsigned_abs() as usize) * 3).min(len)
        };
        core::ptr::addr_of_mut!(VIEW_OFFSET).write(next);
        mark_dirty();
    }
}

pub fn win_open() {
    crate::editor::close();
    reset_geometry();
    unsafe {
        core::ptr::addr_of_mut!(HIST_HEAD).write(0);
        core::ptr::addr_of_mut!(HIST_LEN).write(0);
        core::ptr::addr_of_mut!(VIEW_OFFSET).write(0);
        let st = core::ptr::addr_of_mut!(ST);
        (*st).len = 0;
        (*st).input = [0; shell::MAX_LINE];
        (*st).cx = 0;
        (*st).cy = 0;
        (*st).on = true;
        (*st).last_blink = shell::now();
        (*st).ready = true;
        (*st).last_focused = false;
    }
    term::begin_console();
    term::set_tgt_colors(term::YELLOW, term::BLACK);
    term::print_str("TempleRust Terminal");
    term::set_tgt_colors(term::DARK_GRAY, term::BLACK);
    term::print_str("  -  type Help; for commands\n\n");
    prompt();
    let (cx, cy) = term::tgt_cursor();
    unsafe {
        let st = &mut *core::ptr::addr_of_mut!(ST);
        st.cx = cx;
        st.cy = cy;
    }
    mark_dirty();
    render_if_dirty();
    term::end_console();
}

fn is_fullscreen_cmd(line: &[u8]) -> bool {
    let mut s = line;
    while let Some((&b' ', rest)) = s.split_first() {
        s = rest;
    }
    while let Some((&b, rest)) = s.split_last() {
        if b == b';' || b == b' ' {
            s = rest;
        } else {
            break;
        }
    }
    let end = s.iter().position(|&b| b == b' ' || b == b'(').unwrap_or(s.len());
    let cmd = &s[..end];
    fn eq(a: &[u8], b: &[u8]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_ascii_lowercase() == y.to_ascii_lowercase())
    }
    eq(cmd, b"snake")
        || eq(cmd, b"life")
        || eq(cmd, b"lines")
        || eq(cmd, b"graphics")
        || eq(cmd, b"bench")
}

fn run_fullscreen(st: &mut State, cmd: &[u8]) {
    term::end_console();
    crate::wm::reset_desktop();
    crate::shell::execute(cmd);
    crate::wm::reset_desktop();
    term::begin_console();
    fill_bg();
    unsafe {
        core::ptr::addr_of_mut!(VIEW_OFFSET).write(0);
    }
    term::set_tgt_cursor(0, 0);
    prompt();
    let (cx, cy) = term::tgt_cursor();
    st.cx = cx;
    st.cy = cy;
    st.len = 0;
    st.on = true;
    st.last_blink = shell::now();
    st.last_focused = false;
    mark_dirty();
}

pub fn win_frame(focused: bool, key: Option<Key>, _click: Option<(usize, usize)>) -> bool {
    unsafe {
        let resized = sync_geometry();
        term::begin_console();

        let st = &mut *core::ptr::addr_of_mut!(ST);
        if !st.ready {
            term::end_console();
            return false;
        }
        let mut changed = false;

        if resized {
            st.cx = st.cx.min(con_cols().saturating_sub(1));
            st.cy = st.cy.min(con_rows().saturating_sub(1));
            mark_dirty();
            changed = true;
        }

        // If Ted is running inside the terminal, route keystrokes to it.
        if crate::editor::is_active() {
            if resized {
                crate::editor::refresh();
            }
            if focused {
                if let Some(k) = key {
                    core::ptr::addr_of_mut!(VIEW_OFFSET).write(0);
                    let still_active = crate::editor::handle_key(k);
                    if !still_active {
                        st.len = 0;
                        shell::set_hist_view(-1);
                        term::set_tgt_colors(term::LIGHT_GRAY, term::BLACK);
                        prompt();
                        let (cx, cy) = term::tgt_cursor();
                        st.cx = cx;
                        st.cy = cy;
                        st.on = true;
                        st.last_blink = shell::now();
                    }
                    changed = true;
                }
            }
            if changed {
                mark_dirty();
            }
            render_if_dirty();
            term::end_console();
            return true;
        }

        if changed {
            redraw_input(st);
        }

        if focused {
            if let Some(key) = key {
                match key {
                    Key::Char(c) => {
                        if st.len < shell::MAX_LINE - 1 {
                            core::ptr::addr_of_mut!(VIEW_OFFSET).write(0);
                            st.input[st.len] = c;
                            st.len += 1;
                            redraw_input(st);
                            changed = true;
                        }
                    }
                    Key::Backspace => {
                        if st.len > 0 {
                            core::ptr::addr_of_mut!(VIEW_OFFSET).write(0);
                            st.len -= 1;
                            redraw_input(st);
                            changed = true;
                        }
                    }
                    Key::Enter => {
                        core::ptr::addr_of_mut!(VIEW_OFFSET).write(0);
                        let (ccx, ccy) = input_cursor(st);
                        term::set_tgt_cursor(ccx, ccy);
                        term::put_at_colored(ccx, ccy, b' ', term::LIGHT_GRAY, term::BLACK);
                        term::print_str("\n");
                        shell::set_hist_view(-1);
                        if st.len > 0 {
                            shell::hist_push(&st.input[..st.len]);
                        }
                        let mut cmd = [0u8; shell::MAX_LINE];
                        cmd[..st.len].copy_from_slice(&st.input[..st.len]);
                        let n = st.len;
                        if is_fullscreen_cmd(&cmd[..n]) {
                            run_fullscreen(st, &cmd[..n]);
                            changed = true;
                        } else {
                            st.len = 0;
                            shell::execute(&cmd[..n]);
                            if crate::editor::is_active() {
                                core::ptr::addr_of_mut!(VIEW_OFFSET).write(0);
                                st.on = true;
                                st.last_blink = shell::now();
                                mark_dirty();
                                render_if_dirty();
                                term::end_console();
                                return true;
                            }
                            term::set_tgt_colors(term::LIGHT_GRAY, term::BLACK);
                            prompt();
                            let (cx, cy) = term::tgt_cursor();
                            st.cx = cx;
                            st.cy = cy;
                            st.on = true;
                            st.last_blink = shell::now();
                            changed = true;
                        }
                    }
                    Key::Up => {
                        let hn = shell::hist_count();
                        if hn > 0 {
                            let view = shell::hist_view();
                            let newv = if view < 0 {
                                shell::draft_set(&st.input[..st.len]);
                                (hn - 1) as isize
                            } else if view > 0 {
                                view - 1
                            } else {
                                view
                            };
                            if newv != view {
                                shell::set_hist_view(newv);
                                let row = shell::hist_get(newv as usize);
                                let l = row.len().min(st.input.len());
                                st.input[..l].copy_from_slice(&row[..l]);
                                st.len = l;
                                core::ptr::addr_of_mut!(VIEW_OFFSET).write(0);
                                redraw_input(st);
                                changed = true;
                            }
                        }
                    }
                    Key::Down => {
                        let view = shell::hist_view();
                        if view >= 0 {
                            let hn = shell::hist_count();
                            let next = view + 1;
                            if (next as usize) < hn {
                                shell::set_hist_view(next);
                                let row = shell::hist_get(next as usize);
                                let l = row.len().min(st.input.len());
                                st.input[..l].copy_from_slice(&row[..l]);
                                st.len = l;
                            } else {
                                shell::set_hist_view(-1);
                                let d = shell::draft_get();
                                let l = d.len().min(st.input.len());
                                st.input[..l].copy_from_slice(&d[..l]);
                                st.len = l;
                            }
                            core::ptr::addr_of_mut!(VIEW_OFFSET).write(0);
                            redraw_input(st);
                            changed = true;
                        }
                    }
                    Key::Ctrl(b'l') => {
                        core::ptr::addr_of_mut!(VIEW_OFFSET).write(0);
                        fill_bg();
                        term::set_tgt_cursor(0, 0);
                        prompt();
                        let (cx, cy) = term::tgt_cursor();
                        st.cx = cx;
                        st.cy = cy;
                        redraw_input(st);
                        changed = true;
                    }
                    Key::Ctrl(b'c') => {
                        core::ptr::addr_of_mut!(VIEW_OFFSET).write(0);
                        let (ccx, ccy) = input_cursor(st);
                        term::set_tgt_cursor(ccx, ccy);
                        term::print_str("^C\n");
                        st.len = 0;
                        shell::set_hist_view(-1);
                        prompt();
                        let (cx, cy) = term::tgt_cursor();
                        st.cx = cx;
                        st.cy = cy;
                        st.on = true;
                        st.last_blink = shell::now();
                        changed = true;
                    }
                    _ => {}
                }
                st.on = true;
                st.last_blink = shell::now();
            }
        }

        // cursor blink
        let t = shell::now();
        if t.wrapping_sub(st.last_blink) > shell::tsc_per_ms() * 450 {
            st.last_blink = t;
            st.on = !st.on;
            changed = true;
        }
        if st.last_focused != focused {
            st.last_focused = focused;
            changed = true;
        }
        if changed || key.is_some() {
            let (ccx, ccy) = input_cursor(st);
            term::set_tgt_cursor(ccx, ccy);
            draw_input_cursor(st, focused, st.on && focused);
            mark_dirty();
        }

        render_if_dirty();
        term::end_console();
        true
    }
}
