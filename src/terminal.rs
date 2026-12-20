//! Terminal window: a REPL running inside a movable WM window.

use crate::keyboard::Key;
use crate::shell;
use crate::term::{self, Cell};
use crate::vfs;

pub const W: usize = 76;
pub const H: usize = 22;
const HISTORY: usize = 128;

static mut BUF: [Cell; W * H] = [Cell {
    ch: b' ',
    fg: term::LIGHT_GRAY,
    bg: term::BLACK,
}; W * H];

static mut VIEW: [Cell; W * H] = [Cell { ch: b' ', fg: term::LIGHT_GRAY, bg: term::BLACK }; W * H];
static mut HIST: [[Cell; W]; HISTORY] = [[Cell { ch: b' ', fg: term::LIGHT_GRAY, bg: term::BLACK }; W]; HISTORY];
static mut HIST_HEAD: usize = 0;
static mut HIST_LEN: usize = 0;
static mut VIEW_OFFSET: usize = 0;

pub fn capture_scrolled_line(ptr: *mut Cell) {
    unsafe {
        if ptr != core::ptr::addr_of_mut!(BUF) as *mut Cell { return; }
        let head = *core::ptr::addr_of!(HIST_HEAD);
        core::ptr::copy_nonoverlapping(ptr, (*core::ptr::addr_of_mut!(HIST)).as_mut_ptr().add(head).cast::<Cell>(), W);
        core::ptr::addr_of_mut!(HIST_HEAD).write((head + 1) % HISTORY);
        let len = *core::ptr::addr_of!(HIST_LEN);
        core::ptr::addr_of_mut!(HIST_LEN).write((len + 1).min(HISTORY));
    }
}

pub fn win_target_buffer() -> *mut Cell { core::ptr::addr_of_mut!(BUF) as *mut Cell }

/// Open (or focus) the Terminal window and launch Ted inside it.
pub fn open_editor(path: &str) {
    crate::wm::open(crate::wm::Kind::Terminal);
    unsafe {
        core::ptr::addr_of_mut!(VIEW_OFFSET).write(0);
    }
    term::begin_target(win_target_buffer(), W, H);
    crate::editor::open(path);
    term::end_target();
}

pub fn scroll_wheel(delta: i8) {
    unsafe {
        let off = *core::ptr::addr_of!(VIEW_OFFSET);
        let len = *core::ptr::addr_of!(HIST_LEN);
        // Traditional scroll direction: wheel down (delta > 0) moves the
        // view down (newer lines), wheel up (delta < 0) moves up (older).
        let next = if delta > 0 {
            off.saturating_sub((delta as usize) * 3)
        } else {
            off.saturating_add((delta.unsigned_abs() as usize) * 3).min(len)
        };
        core::ptr::addr_of_mut!(VIEW_OFFSET).write(next);
        refresh_view();
    }
}

unsafe fn refresh_view() {
    let off = *core::ptr::addr_of!(VIEW_OFFSET);
    let len = *core::ptr::addr_of!(HIST_LEN);
    let head = *core::ptr::addr_of!(HIST_HEAD);
    let hist = core::ptr::addr_of!(HIST);
    let view = core::ptr::addr_of_mut!(VIEW) as *mut Cell;
    let live = core::ptr::addr_of!(BUF) as *const Cell;
    let available = len.min(HISTORY);
    let first = available.saturating_sub(off);
    for row in 0..H {
        let logical = first + row;
        if logical < available {
            let idx = (head + HISTORY - available + logical) % HISTORY;
            core::ptr::copy_nonoverlapping((*hist)[idx].as_ptr(), view.add(row * W), W);
        } else {
            let live_row = logical - available;
            if live_row < H {
                core::ptr::copy_nonoverlapping(live.add(live_row * W), view.add(row * W), W);
            } else {
                for col in 0..W { *view.add(row * W + col) = Cell { ch:b' ', fg:term::LIGHT_GRAY, bg:term::BLACK }; }
            }
        }
    }
}

struct State {
    input: [u8; shell::MAX_LINE],
    len: usize,
    cx: usize,
    cy: usize,
    on: bool,
    last_blink: u64,
    ready: bool,
}

static mut ST: State = State {
    input: [0; shell::MAX_LINE],
    len: 0,
    cx: 0,
    cy: 0,
    on: true,
    last_blink: 0,
    ready: false,
};

pub fn win_size() -> (usize, usize) {
    (W, H)
}

pub fn win_buffer() -> *mut Cell {
    unsafe { refresh_view(); }
    core::ptr::addr_of_mut!(VIEW) as *mut Cell
}


fn fill_bg() {
    unsafe {
        let buf = win_target_buffer();
        for i in 0..W * H {
            *buf.add(i) = Cell {
                ch: b' ',
                fg: term::LIGHT_GRAY,
                bg: term::BLACK,
            };
        }
    }
}

fn prompt() {
    term::set_tgt_colors(term::LIGHT_GREEN, term::BLACK);
    term::print_str(vfs::cwd_str());
    term::set_tgt_colors(term::LIGHT_CYAN, term::BLACK);
    term::print_str(" $ ");
    term::set_tgt_colors(term::LIGHT_GRAY, term::BLACK);
}

pub fn win_open() {
    crate::editor::close();
    fill_bg();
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
        // banner
        term::set_tgt_colors(term::YELLOW, term::BLACK);
        term::print_str("TempleRust Terminal");
        term::set_tgt_colors(term::DARK_GRAY, term::BLACK);
        term::print_str("  -  type Help; for commands\n\n");
        prompt();
        let (cx, cy) = term::tgt_cursor();
        (*st).cx = cx;
        (*st).cy = cy;
    }
}

fn is_fullscreen_cmd(line: &[u8]) -> bool {
    // trim and strip trailing semicolon
    let mut s = line;
    while let Some((&b' ', rest)) = s.split_first() { s = rest; }
    while let Some((&b, rest)) = s.split_last() { if b == b';' || b == b' ' { s = rest; } else { break; } }
    // command token
    let end = s.iter().position(|&b| b == b' ' || b == b'(').unwrap_or(s.len());
    let cmd = &s[..end];
    fn eq(a: &[u8], b: &[u8]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x,y)| x.to_ascii_lowercase()==y.to_ascii_lowercase())
    }
    eq(cmd, b"snake") || eq(cmd, b"life") || eq(cmd, b"lines") || eq(cmd, b"graphics")
        || eq(cmd, b"bench")
}

fn run_fullscreen(st: &mut State, cmd: &[u8]) {
    // leave window buffer / compositor context, run on real screen
    term::end_target();
    crate::wm::reset_desktop();
    crate::shell::execute(cmd);
    // restore desktop for compositor and terminal buffer
    crate::wm::reset_desktop();
    term::begin_target(win_target_buffer(), W, H);
    fill_bg();
    unsafe { core::ptr::addr_of_mut!(VIEW_OFFSET).write(0); }
    term::set_tgt_cursor(0, 0);
    prompt();
    let (cx, cy) = term::tgt_cursor();
    st.cx = cx;
    st.cy = cy;
    st.len = 0;
    st.on = true;
    st.last_blink = crate::shell::now();
}
fn redraw_input(st: &mut State) {
    // cursor is positioned after prompt; caller manages cx/cy context
    // clear from current cx to end of line in buffer, print input
    let (cx, cy) = (st.cx, st.cy);
    term::set_tgt_cursor(cx, cy);
    term::set_tgt_colors(term::LIGHT_GRAY, term::BLACK);
    for &b in &st.input[..st.len] {
        term::put_char(b);
    }
    // clear rest of line
    let (ex, _) = term::tgt_cursor();
    for x in ex..W {
        term::put_at_colored(x, cy, b' ', term::LIGHT_GRAY, term::BLACK);
    }
    term::set_tgt_cursor(ex, cy);
}

pub fn win_frame(focused: bool, key: Option<Key>, _click: Option<(usize, usize)>) -> bool {
    unsafe {
        let st = &mut *core::ptr::addr_of_mut!(ST);
        if !st.ready {
            return false;
        }
        let mut changed = false;

        // If Ted is running inside the terminal, route keystrokes to it.
        if crate::editor::is_active() {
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
            let _ = changed;
            return true; // keep window open while Ted is active
        }

        // restore cursor context for this buffer
        term::set_tgt_cursor(st.cx, st.cy);
        term::set_tgt_colors(term::LIGHT_GRAY, term::BLACK);

        if focused {
            if let Some(key) = key {
                match key {
                    Key::Char(c) => {
                        if st.len < shell::MAX_LINE - 1 {
                            core::ptr::addr_of_mut!(VIEW_OFFSET).write(0);
                            st.input[st.len] = c;
                            st.len += 1;
                            redraw_input(st);
                            term::set_tgt_cursor(st.cx + st.len, st.cy);
                            changed = true;
                        }
                    }
                    Key::Backspace => {
                        if st.len > 0 {
                            core::ptr::addr_of_mut!(VIEW_OFFSET).write(0);
                            st.len -= 1;
                            redraw_input(st);
                            term::set_tgt_cursor(st.cx + st.len, st.cy);
                            changed = true;
                        }
                    }
                    Key::Enter => {
                        core::ptr::addr_of_mut!(VIEW_OFFSET).write(0);
                        // erase visible cursor
                        term::put_at_colored(
                            st.cx + st.len,
                            st.cy,
                            b' ',
                            term::LIGHT_GRAY,
                            term::BLACK,
                        );
                        term::set_tgt_cursor(st.cx + st.len, st.cy);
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
                                // Ted now owns the terminal buffer until exit.
                                core::ptr::addr_of_mut!(VIEW_OFFSET).write(0);
                                st.on = true;
                                st.last_blink = shell::now();
                                return true;
                            }
                            // after execute (may have run nested WM loops), repaint prompt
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
                                redraw_input(st);
                                term::set_tgt_cursor(st.cx + st.len, st.cy);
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
                            redraw_input(st);
                            term::set_tgt_cursor(st.cx + st.len, st.cy);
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
                        term::set_tgt_cursor(cx + st.len, cy);
                        changed = true;
                    }
                    Key::Ctrl(b'c') => {
                        core::ptr::addr_of_mut!(VIEW_OFFSET).write(0);
                        term::set_tgt_cursor(st.cx + st.len, st.cy);
                        term::print_str("^C\n");
                        st.len = 0;
                        shell::set_hist_view(-1);
                        prompt();
                        let (cx, cy) = term::tgt_cursor();
                        st.cx = cx;
                        st.cy = cy;
                        changed = true;
                    }
                    _ => {}
                }
                st.on = true;
                st.last_blink = shell::now();
            }
        }

        // cursor blink (draw into buffer)
        let t = shell::now();
        if t.wrapping_sub(st.last_blink) > shell::tsc_per_ms() * 450 {
            st.last_blink = t;
            st.on = !st.on;
            changed = true;
        }
        let cpos = st.cx + st.len;
        if cpos < W {
            if st.on && focused {
                term::put_at_colored(cpos, st.cy, 0xdb, term::LIGHT_GRAY, term::BLACK);
            } else {
                term::put_at_colored(cpos, st.cy, b' ', term::LIGHT_GRAY, term::BLACK);
            }
            changed = true;
        }

        changed
    }
}
