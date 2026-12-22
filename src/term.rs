//! Shared text console renderer for fullscreen tools/demos and the Terminal
//! window backend. Fullscreen output uses a dynamically sized character grid
//! derived from the framebuffer pixel size; WM windows use pixel surfaces and
//! route text through the Terminal console backend while `begin_console` is
//! active.

use core::cell::UnsafeCell;
use core::fmt;

use crate::fb;
use crate::terminal;

/// Backing buffer ceiling for the fullscreen text grid.
pub const MAX_COLS: usize = 128;
pub const MAX_ROWS: usize = 48;

#[inline]
pub fn cols() -> usize {
    (fb::width() / fb::font_w().max(1)).clamp(1, MAX_COLS)
}

#[inline]
pub fn rows() -> usize {
    (fb::height() / fb::font_h().max(1)).clamp(1, MAX_ROWS)
}

// Standard TempleOS 16-color palette indices
pub const BLACK: u8 = 0;
pub const BLUE: u8 = 1;
pub const GREEN: u8 = 2;
pub const CYAN: u8 = 3;
pub const RED: u8 = 4;
pub const PURPLE: u8 = 5;
pub const BROWN: u8 = 6;
pub const LIGHT_GRAY: u8 = 7;
pub const DARK_GRAY: u8 = 8;
pub const LIGHT_BLUE: u8 = 9;
pub const LIGHT_GREEN: u8 = 10;
pub const LIGHT_CYAN: u8 = 11;
pub const LIGHT_RED: u8 = 12;
pub const LIGHT_PURPLE: u8 = 13;
pub const YELLOW: u8 = 14;
pub const WHITE: u8 = 15;

// --- frame pacing & measured FPS ---------------------------------------------

/// Frame-rate limit of the OS main loop. Default: 60 FPS.
static mut FPS_CAP: u64 = 60;
/// FPS measurement: sliding window of recent frame stamps.
static mut FRAME_TS: [u64; 128] = [0; 128];
static mut FRAME_N: usize = 0;
static mut FRAME_P: usize = 0;

fn record_frame(ts: u64) {
    unsafe {
        let p = core::ptr::addr_of_mut!(FRAME_P);
        let arr = core::ptr::addr_of_mut!(FRAME_TS);
        let n = core::ptr::addr_of_mut!(FRAME_N);
        (*arr)[*p] = ts;
        *p = (*p + 1) % (*arr).len();
        if *n < (*arr).len() {
            *n += 1;
        }
    }
}

pub fn fps() -> u64 {
    let pm = crate::shell::tsc_per_ms();
    if pm == 0 {
        return 0;
    }
    let cutoff = crate::shell::now().wrapping_sub(pm * 1000);
    unsafe {
        let n = *core::ptr::addr_of!(FRAME_N);
        if n == 0 {
            return fps_cap();
        }
        let arr = core::ptr::addr_of!(FRAME_TS) as *const [u64; 128];
        let p = *core::ptr::addr_of!(FRAME_P);
        let mut count = 0u64;
        for i in 0..n {
            if (*arr)[(p + (*arr).len() - 1 - i) % (*arr).len()].wrapping_sub(cutoff)
                < (1u64 << 63)
            {
                count += 1;
            }
        }
        count
    }
}

/// TSC stamp of the end of the previous frame.
static mut LAST_FRAME: u64 = 0;

pub fn fps_cap() -> u64 {
    unsafe { *core::ptr::addr_of!(FPS_CAP) }
}

/// Set the frame-rate cap (clamped to 1..120). `Fps(n);` shell command.
pub fn set_fps_cap(n: u64) {
    let cap = n.clamp(1, 120);
    unsafe {
        core::ptr::addr_of_mut!(FPS_CAP).write(cap);
        core::ptr::addr_of_mut!(FRAME_TS).write([0; 128]);
        core::ptr::addr_of_mut!(FRAME_N).write(0);
        core::ptr::addr_of_mut!(FRAME_P).write(0);
        core::ptr::addr_of_mut!(LAST_FRAME).write(0);
    }
}

static mut FRAME_BUSY: u32 = 100;

/// Percentage of the last paced frame spent doing work instead of sleeping.
pub fn frame_busy() -> u64 {
    unsafe { *core::ptr::addr_of!(FRAME_BUSY) as u64 }
}

pub fn frame_wait() {
    let cap = fps_cap();
    let tsc_pm = crate::shell::tsc_per_ms();
    unsafe {
        let last_p = core::ptr::addr_of_mut!(LAST_FRAME);
        let t0 = *last_p;
        let interval = tsc_pm * 1000 / cap;
        let t_wake0 = crate::shell::now();
        if t0 != 0 && interval > 0 {
            let elapsed = crate::shell::now().wrapping_sub(t0);
            if elapsed < interval {
                wait_early_released(interval - elapsed);
            }
        }
        let waited = crate::shell::now().wrapping_sub(t_wake0);
        let t = crate::shell::now();
        let dt_total = t.wrapping_sub(t0);
        if t0 != 0 && dt_total > 0 && dt_total < tsc_pm * 2000 {
            record_frame(t);
        }
        if waited > 0 && dt_total > 0 && dt_total < tsc_pm * 2000 {
            let busy = ((dt_total - waited) * 100 / dt_total) as u32;
            core::ptr::addr_of_mut!(FRAME_BUSY).write(busy.min(100));
        }
        *last_p = t;
    }
}

/// Idle from now until `remaining` TSC ticks have passed (`hlt`-based) or a
/// keystroke is queued.
fn wait_early_released(remaining_start: u64) {
    if remaining_start == 0 {
        return;
    }
    let tsc_pm = crate::shell::tsc_per_ms().max(1);
    let t0 = unsafe { *core::ptr::addr_of!(LAST_FRAME) };
    let mut remaining = remaining_start;
    while remaining > 0 {
        let pit_ticks = (remaining * crate::int::PIT_HZ / (tsc_pm * 1000)).min(65535) as u16;
        if pit_ticks > 2 {
            if !crate::int::pit_wait(pit_ticks) {
                return;
            }
        }
        let elapsed = crate::shell::now().wrapping_sub(t0);
        remaining = remaining_start.saturating_sub(elapsed);
    }
}

// Layout rows reserved by temporary fullscreen tools (demos).
pub const APP_CONTENT_TOP: usize = 2;

#[inline]
pub fn app_content_bottom() -> usize {
    rows().saturating_sub(2)
}

#[inline]
pub fn app_status_row() -> usize {
    rows().saturating_sub(1)
}

#[derive(Clone, Copy)]
pub struct Cell {
    pub ch: u8,
    pub fg: u8,
    pub bg: u8,
}

const EMPTY_CELL: Cell = Cell {
    ch: b' ',
    fg: LIGHT_GRAY,
    bg: BLACK,
};

struct Screen {
    cells: [[Cell; MAX_COLS]; MAX_ROWS],
    x: usize,
    y: usize,
    fg: u8,
    bg: u8,
    cur_x: usize,
    cur_y: usize,
}

struct SyncCell<T>(UnsafeCell<T>);
unsafe impl<T> Sync for SyncCell<T> {}

static SCREEN: SyncCell<Screen> = SyncCell(UnsafeCell::new(Screen {
    cells: [[EMPTY_CELL; MAX_COLS]; MAX_ROWS],
    x: 0,
    y: 0,
    fg: LIGHT_GRAY,
    bg: BLACK,
    cur_x: 0,
    cur_y: 0,
}));

fn s() -> *mut Screen {
    SCREEN.0.get()
}

// --- Terminal-window console routing -----------------------------------------

static mut CONSOLE_ON: bool = false;

pub fn begin_console() {
    unsafe {
        core::ptr::addr_of_mut!(CONSOLE_ON).write(true);
    }
}

pub fn end_console() {
    unsafe {
        core::ptr::addr_of_mut!(CONSOLE_ON).write(false);
    }
}

pub fn in_console() -> bool {
    unsafe { core::ptr::addr_of!(CONSOLE_ON).read() }
}

/// Active text-grid width: Terminal console columns while routed there,
/// otherwise fullscreen console columns.
pub fn active_cols() -> usize {
    if in_console() {
        terminal::con_cols()
    } else {
        cols()
    }
}

pub fn theme_fg() -> u8 {
    LIGHT_GRAY
}

pub fn theme_bg() -> u8 {
    BLACK
}

static MODE_TEXT: SyncCell<([u8; 24], usize)> =
    SyncCell(UnsafeCell::new(([0; 24], 0)));

fn put_uint(buf: &mut [u8], mut value: u64) -> usize {
    let mut tmp = [0u8; 20];
    let mut i = tmp.len();
    if value == 0 {
        i -= 1;
        tmp[i] = b'0';
    }
    while value > 0 {
        i -= 1;
        tmp[i] = b'0' + (value % 10) as u8;
        value /= 10;
    }
    let digits = &tmp[i..];
    buf[..digits.len()].copy_from_slice(digits);
    digits.len()
}

/// Current framebuffer dimensions and pixel depth, e.g. "1280x800x32".
pub fn mode_text() -> &'static str {
    unsafe {
        let (buf, len) = &mut *MODE_TEXT.0.get();
        let mut i = 0;
        i += put_uint(&mut buf[i..], fb::width() as u64);
        buf[i] = b'x';
        i += 1;
        i += put_uint(&mut buf[i..], fb::height() as u64);
        buf[i] = b'x';
        i += 1;
        i += put_uint(
            &mut buf[i..],
            if fb::is_linear() { fb::bpp() as u64 } else { 16 },
        );
        *len = i;
        core::str::from_utf8(&buf[..*len]).unwrap_or("?")
    }
}

/// Number of logical CPUs reported by CPUID (falls back to one if unavailable).
pub fn logical_cpus() -> u32 {
    let r = core::arch::x86_64::__cpuid(1);
    ((r.ebx >> 16) & 0xffff).max(1)
}

pub unsafe fn draw_cell(x: usize, y: usize) {
    let p = s();
    let cell = (*p).cells[y][x];
    let fw = fb::font_w();
    let fh = fb::font_h();
    fb::fill_rect(x * fw, y * fh, fw, fh, cell.bg);
    if cell.ch != b' ' {
        fb::draw_glyph_px(x * fw, y * fh, cell.ch, cell.fg);
    }
}

pub fn put_at_colored(x: usize, y: usize, ch: u8, fg: u8, bg: u8) {
    if in_console() {
        terminal::con_put_at(x, y, ch, fg, bg);
        return;
    }
    if x >= cols() || y >= rows() {
        return;
    }
    unsafe {
        (*s()).cells[y][x] = Cell { ch, fg, bg };
        draw_cell(x, y);
    }
}

#[allow(dead_code)]
pub fn put_at(x: usize, y: usize, ch: u8, fg: u8) {
    if in_console() {
        let bg = terminal::con_colors().1;
        terminal::con_put_at(x, y, ch, fg, bg);
        return;
    }
    unsafe {
        if x >= cols() || y >= rows() {
            return;
        }
        let bg = (*s()).cells[y][x].bg;
        put_at_colored(x, y, ch, fg, bg);
    }
}

pub fn draw_text_at_colored(x: usize, y: usize, text: &str, fg: u8, bg: u8) {
    for (i, b) in text.bytes().enumerate() {
        put_at_colored(x + i, y, b, fg, bg);
    }
}

#[allow(dead_code)]
pub fn draw_text_at(x: usize, y: usize, text: &str, fg: u8) {
    for (i, b) in text.bytes().enumerate() {
        put_at(x + i, y, b, fg);
    }
}

pub fn init() {
    let r = rows();
    let c = cols();
    unsafe {
        let p = s();
        for y in 0..r {
            for x in 0..c {
                (*p).cells[y][x] = EMPTY_CELL;
            }
        }
        (*p).x = 0;
        (*p).y = 0;
        (*p).fg = LIGHT_GRAY;
        (*p).bg = BLACK;
        (*p).cur_x = 0;
        (*p).cur_y = 0;
    }
    repaint();
}

pub fn repaint() {
    if in_console() {
        terminal::mark_dirty();
        return;
    }
    let r = rows();
    let c = cols();
    unsafe {
        for y in 0..r {
            for x in 0..c {
                draw_cell(x, y);
            }
        }
    }
}

pub fn set_fg(fg: u8) {
    if in_console() {
        terminal::con_set_fg(fg);
    } else {
        unsafe {
            (*s()).fg = fg;
        }
    }
}

pub fn set_bg(bg: u8) {
    if in_console() {
        terminal::con_set_bg(bg);
    } else {
        unsafe {
            (*s()).bg = bg;
        }
    }
}

pub fn newline() {
    if in_console() {
        terminal::con_newline();
        return;
    }
    unsafe {
        let p = s();
        (*p).x = 0;
        if (*p).y >= rows().saturating_sub(1) {
            scroll();
        } else {
            (*p).y += 1;
        }
    }
}

pub fn scroll() {
    if in_console() {
        terminal::con_scroll();
        return;
    }
    unsafe {
        let p = s();
        let def_bg = (*p).bg;
        let def_fg = (*p).fg;
        let r = rows();
        let c = cols();
        for y in 0..r.saturating_sub(1) {
            for x in 0..c {
                (*p).cells[y][x] = (*p).cells[y + 1][x];
            }
        }
        let last = r.saturating_sub(1);
        for x in 0..c {
            (*p).cells[last][x] = Cell {
                ch: b' ',
                fg: def_fg,
                bg: def_bg,
            };
        }
        (*p).y = last;
        (*p).x = 0;
    }
    repaint();
}

pub fn backspace() {
    if in_console() {
        let (fg, bg) = terminal::con_colors();
        terminal::con_backspace(fg, bg);
        return;
    }
    unsafe {
        let p = s();
        if (*p).x > 0 {
            (*p).x -= 1;
            (*p).cells[(*p).y][(*p).x] = Cell {
                ch: b' ',
                fg: (*p).fg,
                bg: (*p).bg,
            };
            draw_cell((*p).x, (*p).y);
        }
    }
}

pub fn put_char_colored(c: u8, fg: u8, bg: u8) {
    if in_console() {
        terminal::con_put_char_colored(c, fg, bg);
        return;
    }
    match c {
        b'\n' => newline(),
        b'\r' => unsafe {
            (*s()).x = 0;
        },
        b'\t' => {
            for _ in 0..4 {
                put_char_colored(b' ', fg, bg);
            }
        }
        8 => backspace(),
        _ => unsafe {
            let p = s();
            if (*p).y >= rows() || (*p).x >= cols() {
                return;
            }
            (*p).cells[(*p).y][(*p).x] = Cell { ch: c, fg, bg };
            draw_cell((*p).x, (*p).y);
            (*p).x += 1;
            if (*p).x >= cols() {
                newline();
            }
        },
    }
}

pub fn put_char(c: u8) {
    let (fg, bg) = if in_console() {
        terminal::con_colors()
    } else {
        unsafe { ((*s()).fg, (*s()).bg) }
    };
    put_char_colored(c, fg, bg);
}

pub fn print_str(text: &str) {
    for b in text.bytes() {
        put_char(b);
    }
}

pub fn print_num(n: i64) {
    if n < 0 {
        put_char(b'-');
    }
    let mut u = n.unsigned_abs();
    if u == 0 {
        put_char(b'0');
        return;
    }
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    while u > 0 {
        i -= 1;
        buf[i] = b'0' + (u % 10) as u8;
        u /= 10;
    }
    for &b in &buf[i..] {
        put_char(b);
    }
}

pub fn print_hex32(v: u32) {
    print_str("0x");
    for shift in (0..8).rev() {
        let nib = ((v >> (shift * 4)) & 0xf) as u8;
        let c = if nib < 10 { b'0' + nib } else { b'a' + nib - 10 };
        put_char(c);
    }
}

pub fn print_hex64(v: u64) {
    print_str("0x");
    for shift in (0..16).rev() {
        let nib = ((v >> (shift * 4)) & 0xf) as u8;
        let c = if nib < 10 { b'0' + nib } else { b'a' + nib - 10 };
        put_char(c);
    }
}

pub fn clear() {
    if in_console() {
        terminal::con_clear();
        return;
    }
    unsafe {
        let p = s();
        let r = rows();
        let c = cols();
        for y in 0..r {
            for x in 0..c {
                (*p).cells[y][x] = EMPTY_CELL;
            }
        }
        (*p).x = 0;
        (*p).y = 0;
        (*p).fg = LIGHT_GRAY;
        (*p).bg = BLACK;
        (*p).cur_x = 0;
        (*p).cur_y = 0;
    }
    repaint();
}

// --- target cursor/color helpers used by Ted inside Terminal -----------------

pub fn tgt_w() -> usize {
    if in_console() {
        terminal::con_cols()
    } else {
        cols()
    }
}

pub fn tgt_h() -> usize {
    if in_console() {
        terminal::con_rows()
    } else {
        rows()
    }
}

pub fn tgt_cursor() -> (usize, usize) {
    if in_console() {
        terminal::con_cursor()
    } else {
        (0, 0)
    }
}

pub fn set_tgt_cursor(x: usize, y: usize) {
    if in_console() {
        terminal::con_set_cursor(x, y);
    }
}

pub fn set_tgt_colors(fg: u8, bg: u8) {
    if in_console() {
        terminal::con_set_colors(fg, bg);
    }
}

// --- core::fmt support ---

pub struct Writer;

impl fmt::Write for Writer {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        print_str(text);
        Ok(())
    }
}

pub fn _print(args: fmt::Arguments) {
    use core::fmt::Write;
    let _ = Writer.write_fmt(args);
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => {
        $crate::term::_print(core::format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! println {
    () => {
        $crate::print!("\n")
    };
    ($($arg:tt)*) => {
        $crate::print!("{}\n", core::format_args!($($arg)*))
    };
}
