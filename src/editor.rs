//! Non-blocking DolDoc text editor ("Ted") running inside the Terminal window.
//!
//! Controls:
//!   Arrow keys / Home / End / PageUp / PageDown: navigate
//!   Typing / Enter / Tab: insert text
//!   Backspace / Delete: delete characters
//!   <ESC>: save changes to VFS and exit
//!   <CTRL-Q>: exit without saving
//!   <CTRL-S>: save and keep editing
//!   <CTRL-T>: toggle raw DolDoc display

use crate::keyboard::Key;
use crate::term;
use crate::vfs;

const EDIT_MAX: usize = 2048;
const MAX_PATH: usize = 128;

const EDIT_TOP: usize = 1;

struct EditorState {
    active: bool,
    path: [u8; MAX_PATH],
    path_len: usize,
    buf: [u8; EDIT_MAX],
    len: usize,
    cursor_idx: usize,
    scroll_line: usize,
    scroll_col: usize,
    dirty: bool,
    status_msg: [u8; 24],
    status_len: usize,
    status_fg: u8,
}

static mut ED: EditorState = EditorState {
    active: false,
    path: [0; MAX_PATH],
    path_len: 0,
    buf: [0; EDIT_MAX],
    len: 0,
    cursor_idx: 0,
    scroll_line: 0,
    scroll_col: 0,
    dirty: false,
    status_msg: [0; 24],
    status_len: 0,
    status_fg: term::YELLOW,
};

pub fn is_active() -> bool {
    unsafe { (*core::ptr::addr_of!(ED)).active }
}

pub fn close() {
    unsafe {
        (*core::ptr::addr_of_mut!(ED)).active = false;
    }
}

/// Re-render Ted after the Terminal window changes size.
pub fn refresh() {
    unsafe {
        let ed = &mut *core::ptr::addr_of_mut!(ED);
        if ed.active {
            render(ed);
        }
    }
}

/// Activate Ted inside the active Terminal console text model.
pub fn open(path: &str) {
    unsafe {
        let ed = &mut *core::ptr::addr_of_mut!(ED);
        ed.active = true;
        ed.path = [0; MAX_PATH];
        let pb = path.as_bytes();
        ed.path_len = pb.len().min(MAX_PATH);
        ed.path[..ed.path_len].copy_from_slice(&pb[..ed.path_len]);

        ed.buf = [0; EDIT_MAX];
        ed.len = 0;
        if let Some(content) = vfs::read_file(path) {
            let bytes = content.as_bytes();
            ed.len = bytes.len().min(EDIT_MAX);
            ed.buf[..ed.len].copy_from_slice(&bytes[..ed.len]);
        }

        ed.cursor_idx = ed.len;
        ed.scroll_line = 0;
        ed.scroll_col = 0;
        ed.dirty = false;
        ed.status_len = 0;
        ed.status_fg = term::YELLOW;

        render(ed);
    }
}

/// Process one keystroke while Ted is active in the Terminal buffer.
/// Returns `true` if Ted is still active, or `false` if it exited (after
/// printing its save/cancel message into the Terminal buffer).
pub fn handle_key(key: Key) -> bool {
    unsafe {
        let ed = &mut *core::ptr::addr_of_mut!(ED);
        if !ed.active {
            return false;
        }

        // Clear transient status notice on the next keypress.
        ed.status_len = 0;

        match key {
            Key::Esc => {
                let path = path_str(ed);
                let ok = save_file(path, &ed.buf[..ed.len]);
                term::clear();
                term::set_tgt_cursor(0, 0);
                if ok {
                    term::set_tgt_colors(term::GREEN, term::BLACK);
                    term::print_str("Saved \"");
                    term::print_str(path);
                    term::print_str("\"\n");
                } else {
                    term::set_tgt_colors(term::LIGHT_RED, term::BLACK);
                    term::print_str("Save failed: \"");
                    term::print_str(path);
                    term::print_str("\"\n");
                }
                term::set_tgt_colors(term::theme_fg(), term::theme_bg());
                ed.active = false;
                return false;
            }
            Key::Ctrl(b'q') => {
                ed.active = false;
                term::clear();
                term::set_tgt_cursor(0, 0);
                term::set_tgt_colors(term::YELLOW, term::BLACK);
                term::print_str("Edit cancelled.\n");
                term::set_tgt_colors(term::theme_fg(), term::theme_bg());
                return false;
            }
            Key::Ctrl(b's') => {
                let ok = {
                    let path = path_str(ed);
                    save_file(path, &ed.buf[..ed.len])
                };
                if ok {
                    ed.dirty = false;
                    set_status(ed, "Saved.", term::LIGHT_GREEN);
                } else {
                    set_status(ed, "Save failed!", term::LIGHT_RED);
                }
            }
            Key::Ctrl(b't') => {
                crate::doldoc::toggle_raw();
                set_status(
                    ed,
                    if crate::doldoc::is_raw() { "DolDoc: Raw" } else { "DolDoc: Fmt" },
                    term::LIGHT_CYAN,
                );
            }
            Key::Char(c) => {
                insert_byte(ed, c);
            }
            Key::Enter => {
                insert_byte(ed, b'\n');
            }
            Key::Tab => {
                insert_byte(ed, b'\t');
            }
            Key::Backspace => {
                if ed.cursor_idx > 0 {
                    ed.cursor_idx -= 1;
                    for i in ed.cursor_idx..ed.len - 1 {
                        ed.buf[i] = ed.buf[i + 1];
                    }
                    ed.len -= 1;
                    ed.dirty = true;
                }
            }
            Key::Delete => {
                if ed.cursor_idx < ed.len {
                    for i in ed.cursor_idx..ed.len - 1 {
                        ed.buf[i] = ed.buf[i + 1];
                    }
                    ed.len -= 1;
                    ed.dirty = true;
                }
            }
            Key::Left => {
                if ed.cursor_idx > 0 {
                    ed.cursor_idx -= 1;
                }
            }
            Key::Right => {
                if ed.cursor_idx < ed.len {
                    ed.cursor_idx += 1;
                }
            }
            Key::Up => {
                ed.cursor_idx = move_up(&ed.buf[..ed.len], ed.cursor_idx);
            }
            Key::Down => {
                ed.cursor_idx = move_down(&ed.buf[..ed.len], ed.cursor_idx);
            }
            Key::Home => {
                ed.cursor_idx = line_start(&ed.buf[..ed.len], ed.cursor_idx);
            }
            Key::End => {
                ed.cursor_idx = line_end(&ed.buf[..ed.len], ed.cursor_idx);
            }
            Key::PageUp => {
                let page = term::tgt_h().saturating_sub(2).max(1);
                for _ in 0..page {
                    ed.cursor_idx = move_up(&ed.buf[..ed.len], ed.cursor_idx);
                }
            }
            Key::PageDown => {
                let page = term::tgt_h().saturating_sub(2).max(1);
                for _ in 0..page {
                    ed.cursor_idx = move_down(&ed.buf[..ed.len], ed.cursor_idx);
                }
            }
            _ => {}
        }

        render(ed);
        true
    }
}

fn insert_byte(ed: &mut EditorState, c: u8) {
    if ed.len >= EDIT_MAX - 1 {
        return;
    }
    let mut i = ed.len;
    while i > ed.cursor_idx {
        ed.buf[i] = ed.buf[i - 1];
        i -= 1;
    }
    ed.buf[ed.cursor_idx] = c;
    ed.len += 1;
    ed.cursor_idx += 1;
    ed.dirty = true;
}

fn set_status(ed: &mut EditorState, msg: &str, fg: u8) {
    let b = msg.as_bytes();
    ed.status_len = b.len().min(ed.status_msg.len());
    ed.status_msg[..ed.status_len].copy_from_slice(&b[..ed.status_len]);
    ed.status_fg = fg;
}

fn path_str(ed: &EditorState) -> &str {
    core::str::from_utf8(&ed.path[..ed.path_len]).unwrap_or("")
}

fn save_file(path: &str, content: &[u8]) -> bool {
    let content_str = core::str::from_utf8(content).unwrap_or("");
    let (parent, name) = vfs::resolve_path(path);
    vfs::add_file(parent.as_str(), name.as_str(), content_str)
}

fn line_start(buf: &[u8], idx: usize) -> usize {
    let mut i = idx;
    while i > 0 && buf[i - 1] != b'\n' {
        i -= 1;
    }
    i
}

fn line_end(buf: &[u8], idx: usize) -> usize {
    let mut i = idx;
    while i < buf.len() && buf[i] != b'\n' {
        i += 1;
    }
    i
}

fn move_up(buf: &[u8], idx: usize) -> usize {
    let start = line_start(buf, idx);
    if start == 0 {
        return 0;
    }
    let col = idx - start;
    let prev_start = line_start(buf, start - 1);
    let prev_len = (start - 1) - prev_start;
    prev_start + col.min(prev_len)
}

fn move_down(buf: &[u8], idx: usize) -> usize {
    let start = line_start(buf, idx);
    let end = line_end(buf, idx);
    if end >= buf.len() {
        return buf.len();
    }
    let col = idx - start;
    let next_start = end + 1;
    let next_end = line_end(buf, next_start);
    let next_len = next_end - next_start;
    next_start + col.min(next_len)
}

fn draw_chrome(ed: &EditorState) {
    let cols = term::tgt_w().max(1);
    let path = path_str(ed);
    for x in 0..cols {
        term::put_at_colored(x, 0, b' ', term::LIGHT_GRAY, term::DARK_GRAY);
    }
    term::draw_text_at_colored(1, 0, "Ted: ", term::YELLOW, term::DARK_GRAY);
    let max_path_show = cols.saturating_sub(20);
    let shown = &path[..path.len().min(max_path_show)];
    term::draw_text_at_colored(6, 0, shown, term::WHITE, term::DARK_GRAY);

    if ed.dirty {
        let mark_x = 6 + shown.len();
        if cols > mark_x + 4 {
            term::draw_text_at_colored(mark_x, 0, " [+]", term::YELLOW, term::DARK_GRAY);
        }
    }

    let right = "Terminal";
    if cols > right.len() + 2 {
        term::draw_text_at_colored(cols - right.len() - 1, 0, right, term::LIGHT_CYAN, term::DARK_GRAY);
    }
}

fn update_status(ed: &EditorState, line: usize, col: usize) {
    let cols = term::tgt_w().max(1);
    let status_row = term::tgt_h().saturating_sub(1);
    for x in 0..cols {
        term::put_at_colored(x, status_row, b' ', term::WHITE, term::DARK_GRAY);
    }
    if ed.status_len > 0 {
        let msg = core::str::from_utf8(&ed.status_msg[..ed.status_len]).unwrap_or("");
        term::draw_text_at_colored(1, status_row, msg, ed.status_fg, term::DARK_GRAY);
    } else {
        let hints = "ESC:Save  ^Q:Quit  ^S:Save  ^T:Raw";
        term::draw_text_at_colored(1, status_row, hints, term::WHITE, term::DARK_GRAY);
    }

    let mut pos_buf = [0u8; 32];
    let mut i = 0;
    i += copy_str(&mut pos_buf[i..], "Ln ");
    i += put_num(&mut pos_buf[i..], line as u64);
    i += copy_str(&mut pos_buf[i..], ", Col ");
    i += put_num(&mut pos_buf[i..], col as u64);
    let s = core::str::from_utf8(&pos_buf[..i]).unwrap_or("");
    if cols > s.len() + 2 {
        term::draw_text_at_colored(cols - s.len() - 1, status_row, s, term::YELLOW, term::DARK_GRAY);
    }
}

fn copy_str(dst: &mut [u8], src: &str) -> usize {
    let b = src.as_bytes();
    let n = b.len().min(dst.len());
    dst[..n].copy_from_slice(&b[..n]);
    n
}

fn put_num(buf: &mut [u8], mut v: u64) -> usize {
    let mut tmp = [0u8; 20];
    let mut i = tmp.len();
    if v == 0 {
        i -= 1;
        tmp[i] = b'0';
    }
    while v > 0 {
        i -= 1;
        tmp[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    let s = &tmp[i..];
    let n = s.len().min(buf.len());
    buf[..n].copy_from_slice(s);
    n
}

fn render(ed: &mut EditorState) {
    let cols = term::tgt_w().max(1);
    let rows = term::tgt_h().max(1);
    let edit_rows = rows.saturating_sub(2).max(1);
    let buf = &ed.buf[..ed.len];
    let cursor_idx = ed.cursor_idx;

    // Compute current line and col of cursor
    let mut cur_line = 0usize;
    let mut cur_col = 0usize;
    let mut line_starts = [0usize; 256];
    let mut num_lines = 1usize;
    line_starts[0] = 0;

    for (i, &b) in buf.iter().enumerate() {
        if i == cursor_idx {
            cur_line = num_lines - 1;
            cur_col = i - line_starts[cur_line];
        }
        if b == b'\n' && num_lines < line_starts.len() {
            line_starts[num_lines] = i + 1;
            num_lines += 1;
        }
    }
    if cursor_idx == buf.len() {
        cur_line = num_lines - 1;
        cur_col = buf.len() - line_starts[cur_line];
    }

    // Adjust vertical scroll to follow cursor
    if cur_line < ed.scroll_line {
        ed.scroll_line = cur_line;
    } else if cur_line >= ed.scroll_line + edit_rows {
        ed.scroll_line = cur_line - edit_rows + 1;
    }

    // Adjust horizontal scroll to follow cursor
    if cur_col < ed.scroll_col {
        ed.scroll_col = cur_col;
    } else if cur_col >= ed.scroll_col.saturating_add(cols) {
        ed.scroll_col = cur_col.saturating_sub(cols - 1);
    }

    draw_chrome(ed);

    let bg = term::theme_bg();
    let fg = term::theme_fg();

    for row in 0..edit_rows {
        let scr_y = EDIT_TOP + row;
        if scr_y >= rows {
            break;
        }
        let line_num = ed.scroll_line + row;
        for x in 0..cols {
            term::put_at_colored(x, scr_y, b' ', fg, bg);
        }

        if line_num < num_lines {
            let start = line_starts[line_num];
            let end = if line_num + 1 < num_lines {
                line_starts[line_num + 1].saturating_sub(1)
            } else {
                buf.len()
            };
            let line_bytes = &buf[start..end];
            let visible_start = ed.scroll_col;
            for (abs_col, &b) in line_bytes.iter().enumerate().skip(visible_start).take(cols) {
                let x = abs_col - visible_start;
                if (32..=126).contains(&b) {
                    term::put_at_colored(x, scr_y, b, fg, bg);
                } else if b == b'\t' {
                    term::put_at_colored(x, scr_y, b' ', fg, bg);
                }
            }
        }
    }

    // Draw inverted-color cursor block
    if cur_line >= ed.scroll_line && cur_line < ed.scroll_line + edit_rows {
        let scr_y = EDIT_TOP + (cur_line - ed.scroll_line);
        if scr_y < rows {
            let scr_x = cur_col.saturating_sub(ed.scroll_col).min(cols - 1);
            let ch = if cursor_idx < buf.len() && buf[cursor_idx] != b'\n' {
                buf[cursor_idx]
            } else {
                b' '
            };
            term::put_at_colored(scr_x, scr_y, ch, bg, fg);
        }
    }

    update_status(ed, cur_line + 1, cur_col + 1);
}
