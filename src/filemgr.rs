//! TempleOS-style Graphical File Manager (FileMgr).
//!
//! A dual-pane file browser with mouse support, directory navigation, inline
//! viewing and editing — a movable, resizable WM window drawn in pixels on the
//! app's own palette-indexed surface.

use crate::keyboard::Key;
use crate::term;
use crate::vfs;
use crate::{fb, gfx};

use crate::wm::SURF_FILEMGR_ADDR;

struct State {
    dir_idx: usize,
    file_idx: usize,
    in_files: bool,
    viewing: bool,
    view_name: &'static str,
    view_content: &'static str,
}

static mut STATE: State = State {
    dir_idx: 0,
    file_idx: 0,
    in_files: false,
    viewing: false,
    view_name: "",
    view_content: "",
};

static mut LAST_W: usize = 0;
static mut LAST_H: usize = 0;
static mut LAST_FW: usize = 0;

pub fn win_size() -> (usize, usize) {
    (fb::font_w() * 76, fb::font_h() * 27)
}

pub fn win_surface() -> *mut u8 {
    SURF_FILEMGR_ADDR as *mut u8
}

/// Legacy entry point (menu / REPL command): open as a WM window.
pub fn run() {
    crate::wm::open(crate::wm::Kind::FileMgr);
}

pub fn win_open() {
    unsafe {
        let s = core::ptr::addr_of_mut!(STATE);
        (*s).dir_idx = 0;
        (*s).file_idx = 0;
        (*s).in_files = false;
        (*s).viewing = false;
        core::ptr::addr_of_mut!(LAST_W).write(gfx::width());
        core::ptr::addr_of_mut!(LAST_H).write(gfx::height());
        core::ptr::addr_of_mut!(LAST_FW).write(gfx::font_w());
    }
    draw_all();
}

/// One frame: process input and redraw on change/resize.
/// Returns false only when the user asked to close the window.
pub fn win_frame(
    focused: bool,
    key: Option<Key>,
    click: Option<(usize, usize)>,
) -> bool {
    unsafe {
        let sp = core::ptr::addr_of_mut!(STATE);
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
            changed = true;
        }

        // View overlay: any key or click dismisses it.
        if (*sp).viewing {
            if key.is_some() || click.is_some() {
                (*sp).viewing = false;
                changed = true;
            }
            if changed {
                draw_all();
            }
            return true;
        }

        if focused {
            if let Some(key) = key {
                match key {
                    Key::Esc | Key::Char(b'q') | Key::Char(b'Q') => return false,
                    Key::Tab => {
                        (*sp).in_files = !(*sp).in_files;
                        changed = true;
                    }
                    Key::Up => {
                        if !(*sp).in_files {
                            if (*sp).dir_idx > 0 {
                                (*sp).dir_idx -= 1;
                                (*sp).file_idx = 0;
                                changed = true;
                            }
                        } else if (*sp).file_idx > 0 {
                            (*sp).file_idx -= 1;
                            changed = true;
                        }
                    }
                    Key::Down => {
                        if !(*sp).in_files {
                            if (*sp).dir_idx + 1 < DIRS.len() {
                                (*sp).dir_idx += 1;
                                (*sp).file_idx = 0;
                                changed = true;
                            }
                        } else {
                            let count = files_in_dir_count(DIRS[(*sp).dir_idx]);
                            if (*sp).file_idx + 1 < count {
                                (*sp).file_idx += 1;
                                changed = true;
                            }
                        }
                    }
                    Key::Enter => {
                        if !(*sp).in_files {
                            (*sp).in_files = true;
                            (*sp).file_idx = 0;
                            changed = true;
                        } else if let Some(name) =
                            get_file_name_at(DIRS[(*sp).dir_idx], (*sp).file_idx)
                        {
                            crate::terminal::open_editor(name);
                            changed = true;
                        }
                    }
                    Key::Char(b'v') | Key::Char(b'V') => {
                        if let Some(name) = get_file_name_at(DIRS[(*sp).dir_idx], (*sp).file_idx)
                        {
                            if let Some(content) = vfs::read_file(name) {
                                (*sp).viewing = true;
                                (*sp).view_name = name;
                                (*sp).view_content = content;
                                changed = true;
                            }
                        }
                    }
                    Key::Char(b'e') | Key::Char(b'E') => {
                        if let Some(name) = get_file_name_at(DIRS[(*sp).dir_idx], (*sp).file_idx)
                        {
                            crate::terminal::open_editor(name);
                            changed = true;
                        }
                    }
                    _ => {}
                }
            }

            if let Some((px, py)) = click {
                let l = layout(gfx::width(), gfx::height());
                if py >= l.list_y && py < l.panel_y1 && px > 0 {
                    let row = (py - l.list_y) / l.fh;
                    if px < l.split_x {
                        if row < DIRS.len() {
                            (*sp).dir_idx = row;
                            (*sp).file_idx = 0;
                            (*sp).in_files = false;
                            changed = true;
                        }
                    } else if px > l.split_x && px < l.w.saturating_sub(1) {
                        let count = files_in_dir_count(DIRS[(*sp).dir_idx]);
                        if row < count {
                            (*sp).file_idx = row;
                            (*sp).in_files = true;
                            changed = true;
                        }
                    }
                }
            }
        }

        if changed {
            draw_all();
        }
        true
    }
}

const DIRS: &[&str] = &["C:/Home", "C:/Doc", "C:/Apps", "C:/Demo", "C:/"];

// --- pixel layout --------------------------------------------------------------

struct Layout {
    w: usize,
    h: usize,
    fw: usize,
    fh: usize,
    pad: usize,
    split_x: usize,
    panel_y1: usize,
    header_y: usize,
    list_y: usize,
    rows: usize,
}

fn layout(w: usize, h: usize) -> Layout {
    let fw = gfx::font_w().max(1);
    let fh = gfx::font_h().max(1);
    let pad = (fw / 2).max(2);
    let hint_h = fh + pad * 2;
    let (panel_y1, hint_h) = if h > hint_h + fh {
        (h - hint_h, hint_h)
    } else {
        (h, 0)
    };
    let split_x = ((w * 32) / 100)
        .max(6 * fw)
        .min(w.saturating_sub(6 * fw))
        .max(1);
    let header_y = pad;
    let list_y = pad + fh + pad / 2;
    let rows = panel_y1.saturating_sub(list_y) / fh;
    let _ = hint_h;
    Layout {
        w,
        h,
        fw,
        fh,
        pad,
        split_x,
        panel_y1,
        header_y,
        list_y,
        rows,
    }
}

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

// --- drawing -------------------------------------------------------------------

fn draw_all() {
    let w = gfx::width();
    let h = gfx::height();
    if w == 0 || h == 0 {
        return;
    }
    let bg = term::theme_bg();
    gfx::clear(bg);
    unsafe {
        let s = &*core::ptr::addr_of!(STATE);
        if s.viewing {
            draw_view(s);
            return;
        }
    }
    let l = layout(w, h);
    draw_chrome(&l);
    draw_panes(&l);
}

fn draw_chrome(l: &Layout) {
    let bg = term::theme_bg();
    let border = term::CYAN;
    if l.panel_y1 > 1 {
        gfx::stroke_rect(0, 0, l.w, l.panel_y1, 1, border);
        if l.split_x > 0 && l.split_x < l.w - 1 && l.panel_y1 > 2 {
            gfx::fill_rect(l.split_x, 1, 1, l.panel_y1 - 2, border);
        }
    }
    let hint_h = l.h.saturating_sub(l.panel_y1);
    if hint_h >= l.fh {
        gfx::fill_rect(0, l.panel_y1, l.w, hint_h, term::DARK_GRAY);
        let ty = l.panel_y1 + (hint_h - l.fh) / 2;
        let hint = "Tab: Switch Pane   Arrows: Select   Enter/E: Edit   V: View   Q: Exit";
        gfx::draw_text_clipped(
            l.pad,
            ty,
            l.w.saturating_sub(l.pad * 2),
            hint,
            term::WHITE,
            term::DARK_GRAY,
        );
    }
    let _ = bg;
}

fn draw_panes(l: &Layout) {
    let bg = term::theme_bg();
    let fw = l.fw;
    let fh = l.fh;
    let sp = unsafe { &*core::ptr::addr_of!(STATE) };
    let cur_dir_idx = sp.dir_idx.min(DIRS.len() - 1);

    if l.header_y + fh <= l.panel_y1 {
        let lw = l.split_x.saturating_sub(l.pad * 2);
        if lw >= fw {
            gfx::draw_text_clipped(
                l.pad,
                l.header_y,
                lw,
                "Folders",
                term::LIGHT_CYAN,
                bg,
            );
        }
        let rx = l.split_x + l.pad;
        let rw = l.w.saturating_sub(rx + l.pad);
        if rw >= fw {
            let mut x = rx;
            let drawn = gfx_text_advance(x, l.header_y, rw, "Files in ", term::LIGHT_CYAN, bg, fw);
            x += drawn;
            let rem = l.w.saturating_sub(x + l.pad);
            if x < l.w {
                gfx_text_advance(
                    x,
                    l.header_y,
                    rem,
                    DIRS[cur_dir_idx],
                    term::YELLOW,
                    bg,
                    fw,
                );
            }
        }
    }

    // Left pane: directories
    for (i, &d) in DIRS.iter().enumerate() {
        if i >= l.rows {
            break;
        }
        let y = l.list_y + i * fh;
        let is_sel = !sp.in_files && i == cur_dir_idx;
        let (fg, row_bg) = if is_sel {
            (term::BLACK, term::YELLOW)
        } else {
            (term::WHITE, bg)
        };
        if l.split_x > 1 {
            gfx::fill_rect(1, y, l.split_x - 1, fh, row_bg);
        }
        let max_w = l.split_x.saturating_sub(l.pad * 2);
        if max_w >= fw && l.pad < l.w {
            gfx::draw_text_clipped(l.pad, y, max_w, d, fg, row_bg);
        }
    }

    // Right pane: files in selected directory
    let dir = DIRS[cur_dir_idx];
    let count = vfs::entries_count();
    let mut file_row = 0usize;
    for i in 0..count {
        if let Some(e) = vfs::get_entry(i) {
            if e.ftype == vfs::FileType::File && e.path_str().eq_ignore_ascii_case(dir) {
                if file_row >= l.rows {
                    break;
                }
                let y = l.list_y + file_row * fh;
                let is_sel = sp.in_files && file_row == sp.file_idx;
                let (fg, row_bg) = if is_sel {
                    (term::BLACK, term::CYAN)
                } else if e.name_str().ends_with(".DD") {
                    (term::YELLOW, bg)
                } else if e.name_str().ends_with(".HC") {
                    (term::LIGHT_GREEN, bg)
                } else {
                    (term::WHITE, bg)
                };

                let pane_start = l.split_x + 1;
                if pane_start < l.w {
                    gfx::fill_rect(pane_start, y, l.w - pane_start, fh, row_bg);
                    let rx = l.split_x + l.pad;
                    let right_inner = l.w.saturating_sub(rx + l.pad);
                    if right_inner >= fw {
                        let mut sb = [0u8; 24];
                        let sn = push_num(&mut sb, e.size as u64);
                        sb[sn] = b' ';
                        sb[sn + 1] = b'B';
                        let size_str = core::str::from_utf8(&sb[..sn + 2]).unwrap_or("");
                        let size_w = size_str.len() * fw;
                        let name_w = right_inner.saturating_sub(size_w + fw);
                        if name_w >= fw {
                            gfx::draw_text_clipped(rx, y, name_w, e.name_str(), fg, row_bg);
                        }
                        let sx = l.w.saturating_sub(l.pad + size_w);
                        if sx >= rx && sx + size_w <= l.w.saturating_sub(1) + fw {
                            gfx::draw_text(sx, y, size_str, fg, row_bg);
                        }
                    }
                }
                file_row += 1;
            }
        }
    }
}

fn gfx_text_advance(
    x: usize,
    y: usize,
    max_w: usize,
    text: &str,
    fg: u8,
    bg: u8,
    fw: usize,
) -> usize {
    if fw == 0 || max_w < fw {
        return 0;
    }
    let chars = (max_w / fw).min(text.len());
    if let Ok(vis) = core::str::from_utf8(&text.as_bytes()[..chars]) {
        gfx::draw_text(x, y, vis, fg, bg);
    }
    chars * fw
}

fn draw_view(s: &State) {
    let w = gfx::width();
    let h = gfx::height();
    let fw = gfx::font_w().max(1);
    let fh = gfx::font_h().max(1);
    let pad = (fw / 2).max(2);
    let header_h = fh + pad * 2;
    gfx::fill_rect(0, 0, w, header_h, term::DARK_GRAY);
    let ty = pad;
    let mut x = pad;
    let mut rem = w.saturating_sub(x + pad);
    x += gfx_text_advance(x, ty, rem, "[ Viewing: ", term::YELLOW, term::DARK_GRAY, fw);
    rem = w.saturating_sub(x + pad);
    if x < w {
        x += gfx_text_advance(x, ty, rem, s.view_name, term::WHITE, term::DARK_GRAY, fw);
    }
    rem = w.saturating_sub(x + pad);
    if x < w {
        gfx_text_advance(
            x,
            ty,
            rem,
            " ] (Press any key to return)",
            term::YELLOW,
            term::DARK_GRAY,
            fw,
        );
    }

    let body_y = header_h + pad;
    if body_y + fh > h {
        return;
    }
    let max_cols = w.saturating_sub(pad * 2) / fw;
    let max_rows = (h - body_y).saturating_sub(pad) / fh;
    if max_cols == 0 || max_rows == 0 {
        return;
    }
    let mut cx = 0usize;
    let mut cy = 0usize;
    for &b in s.view_content.as_bytes() {
        if cy >= max_rows {
            break;
        }
        match b {
            b'\n' => {
                cx = 0;
                cy += 1;
            }
            b'\r' => {}
            b'\t' => {
                for _ in 0..4 {
                    if cx >= max_cols {
                        cx = 0;
                        cy += 1;
                        if cy >= max_rows {
                            break;
                        }
                    }
                    gfx::draw_char(
                        pad + cx * fw,
                        body_y + cy * fh,
                        b' ',
                        term::LIGHT_GRAY,
                        term::BLACK,
                    );
                    cx += 1;
                }
            }
            _ => {
                if cx >= max_cols {
                    cx = 0;
                    cy += 1;
                    if cy >= max_rows {
                        break;
                    }
                }
                let ch = if (32..=126).contains(&b) { b } else { b'?' };
                gfx::draw_char(
                    pad + cx * fw,
                    body_y + cy * fh,
                    ch,
                    term::LIGHT_GRAY,
                    term::BLACK,
                );
                cx += 1;
            }
        }
    }
}

fn files_in_dir_count(dir: &str) -> usize {
    let count = vfs::entries_count();
    let mut n = 0;
    for i in 0..count {
        if let Some(e) = vfs::get_entry(i) {
            if e.ftype == vfs::FileType::File && e.path_str().eq_ignore_ascii_case(dir) {
                n += 1;
            }
        }
    }
    n
}

fn get_file_name_at(dir: &str, target_idx: usize) -> Option<&'static str> {
    let count = vfs::entries_count();
    let mut n = 0;
    for i in 0..count {
        if let Some(e) = vfs::get_entry(i) {
            if e.ftype == vfs::FileType::File && e.path_str().eq_ignore_ascii_case(dir) {
                if n == target_idx {
                    return Some(e.name_str());
                }
                n += 1;
            }
        }
    }
    None
}
