//! tools/blobhost.rs — run an HC01 blob natively on Linux to test hcc output
//! before booting the real kernel.
//!
//! Usage:
//!   rustc tools/blobhost.rs -o tools/blobhost
//!   ./tools/blobhost app.bin build/kernel_api.nm
//!
//! 1. mmaps the blob RWX at 0x200000 (the kernel PROG_BASE),
//! 2. mmaps a scratch page RWX at 0x68000 and plants a `jmp real_impl`
//!    stub at every HC_* address from kernel_api.nm,
//! 3. fills the HC_FB* statics with a small fake framebuffer,
//! 4. calls the blob entry and returns its value.

use std::env;
use std::fs;
use std::io::{self, Write};
use std::ptr;

const PROG_BASE: usize = 0x200_000;
const API_BASE: usize = 0x68_000;
const API_LEN: usize = 0x10_000;
const FB_ADDR: usize = 0x30_0000;
const FB_LEN: usize = 0x80_000;

// libc FFI declarations (no `libc` crate dependency for a host tool)
#[link(name = "c")]
extern "C" {
    fn mmap(
        addr: *mut u8,
        len: usize,
        prot: i32,
        flags: i32,
        fd: i32,
        offset: i64,
    ) -> *mut u8;
    fn nanosleep(req: *const timespec, rem: *mut timespec) -> i32;
}

#[repr(C)]
struct timespec {
    tv_sec: i64,
    tv_nsec: i64,
}

const PROT_READ: i32 = 0x1;
const PROT_WRITE: i32 = 0x2;
const PROT_EXEC: i32 = 0x4;
const MAP_PRIVATE: i32 = 0x2;
const MAP_ANONYMOUS: i32 = 0x20;
const MAP_FIXED: i32 = 0x10;

type EntryFn = extern "C" fn() -> i64;

static mut N_KEYPOLLS: i32 = 0;
static mut FB_WRITES: i64 = 0;
static mut FILL_COLORS: [i64; 16] = [0; 16];
static mut FILL_BAD: i64 = 0;

unsafe extern "C" fn h_print(fmt: i64, a0: i64, a1: i64, a2: i64, a3: i64, a4: i64) -> i64 {
    let f_ptr = fmt as *const u8;
    let mut len = 0usize;
    while *f_ptr.add(len) != 0 {
        len += 1;
    }
    let f_bytes = std::slice::from_raw_parts(f_ptr, len);
    let f_str = std::str::from_utf8(f_bytes).unwrap_or("");
    let args: [i64; 5] = [a0, a1, a2, a3, a4];
    let mut nx = 0usize;
    let b = f_str.as_bytes();
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'%' && i + 1 < b.len() {
            i += 1;
            let v = args[nx.min(4)];
            nx += 1;
            match b[i] {
                b'd' | b'i' => {
                    print!("{}", v as i64);
                }
                b'x' => {
                    print!("{:x}", v as u64);
                }
                b'X' => {
                    print!("{:X}", v as u64);
                }
                b'c' => {
                    print!("{}", v as u8 as char);
                }
                b's' => {
                    let s_ptr = v as *const u8;
                    let mut slen = 0usize;
                    while *s_ptr.add(slen) != 0 {
                        slen += 1;
                    }
                    let s_bytes = std::slice::from_raw_parts(s_ptr, slen);
                    let s_str = std::str::from_utf8(s_bytes).unwrap_or("");
                    print!("{}", s_str);
                }
                b'%' => {
                    print!("%");
                }
                other => {
                    print!("%{}", other as char);
                }
            }
        } else {
            print!("{}", b[i] as char);
        }
        i += 1;
    }
    let _ = io::stdout().flush();
    nx as i64
}

unsafe extern "C" fn h_putc(c: i64, _: i64, _: i64, _: i64, _: i64, _: i64) -> i64 {
    print!("{}", c as u8 as char);
    let _ = io::stdout().flush();
    0
}

unsafe extern "C" fn h_cls(_: i64, _: i64, _: i64, _: i64, _: i64, _: i64) -> i64 {
    println!("[CLS]");
    0
}

unsafe extern "C" fn h_beep(_: i64, _: i64, _: i64, _: i64, _: i64, _: i64) -> i64 {
    println!("[BEEP]");
    0
}

unsafe extern "C" fn h_snd(f: i64, _: i64, _: i64, _: i64, _: i64, _: i64) -> i64 {
    println!("[SND {f}]");
    0
}

unsafe extern "C" fn h_sleep(ms: i64, _: i64, _: i64, _: i64, _: i64, _: i64) -> i64 {
    let ts = timespec {
        tv_sec: 0,
        tv_nsec: ms * 1_000_000,
    };
    unsafe { nanosleep(&ts, ptr::null_mut()) };
    0
}

unsafe extern "C" fn h_key(_: i64, _: i64, _: i64, _: i64, _: i64, _: i64) -> i64 {
    unsafe { N_KEYPOLLS += 1 };
    if unsafe { N_KEYPOLLS } > 200 {
        b'Q' as i64
    } else {
        -1
    }
}

unsafe extern "C" fn h_waitkey(_: i64, _: i64, _: i64, _: i64, _: i64, _: i64) -> i64 {
    let ts = timespec {
        tv_sec: 0,
        tv_nsec: 1_000_000,
    };
    loop {
        let k = unsafe { h_key(0, 0, 0, 0, 0, 0) };
        if k != -1 {
            return k;
        }
        unsafe { nanosleep(&ts, ptr::null_mut()) };
    }
}

unsafe extern "C" fn h_dir(p: i64, _: i64, _: i64, _: i64, _: i64, _: i64) -> i64 {
    let ptr = p as *const u8;
    let mut len = 0usize;
    while *ptr.add(len) != 0 {
        len += 1;
    }
    let s = std::slice::from_raw_parts(ptr, len);
    let s_str = std::str::from_utf8(s).unwrap_or("");
    println!("[DIR {s_str}]");
    0
}

unsafe extern "C" fn h_type(p: i64, _: i64, _: i64, _: i64, _: i64, _: i64) -> i64 {
    let ptr = p as *const u8;
    let mut len = 0usize;
    while *ptr.add(len) != 0 {
        len += 1;
    }
    let s = std::slice::from_raw_parts(ptr, len);
    let s_str = std::str::from_utf8(s).unwrap_or("");
    println!("[TYPE {s_str}]");
    0
}

unsafe extern "C" fn h_snake(_: i64, _: i64, _: i64, _: i64, _: i64, _: i64) -> i64 {
    println!("[SNAKE]");
    0
}

unsafe extern "C" fn h_life(_: i64, _: i64, _: i64, _: i64, _: i64, _: i64) -> i64 {
    println!("[LIFE]");
    0
}

unsafe extern "C" fn h_lines(_: i64, _: i64, _: i64, _: i64, _: i64, _: i64) -> i64 {
    println!("[LINES]");
    0
}

unsafe extern "C" fn h_pixel(x: i64, y: i64, c: i64, _: i64, _: i64, _: i64) -> i64 {
    let w: i64 = 64;
    let h: i64 = 16;
    if x < 0 || y < 0 || x >= w || y >= h {
        return -1;
    }
    let fb = FB_ADDR as *mut u8;
    let idx = (y * w * 4 + x * 4) as usize;
    unsafe {
        *fb.add(idx) = c as u8;
    }
    unsafe { FB_WRITES += 1 };
    0
}

unsafe extern "C" fn h_fill(x: i64, y: i64, wd: i64, ht: i64, c: i64, _: i64) -> i64 {
    unsafe {
        if c < 0 || c > 15 {
            FILL_BAD += 1;
        } else {
            FILL_COLORS[c as usize] += 1;
        }
        for j in 0..ht {
            for i in 0..wd {
                h_pixel(x + i, y + j, c, 0, 0, 0);
            }
        }
    }
    0
}

unsafe extern "C" fn h_glyph(col: i64, row: i64, ch: i64, colr: i64, _: i64, _: i64) -> i64 {
    print!("[GLYPH {} at {},{} col {}]", ch as u8 as char, col, row, colr);
    0
}

// Function pointer table: name -> address. Stored as *const () to avoid ABI
// cast issues between Rust fn and extern "C" fn types.
const IMPLS: &[(&[u8], *const ())] = &[
    (b"HC_Print", h_print as *const ()),
    (b"HC_Putc", h_putc as *const ()),
    (b"HC_Cls", h_cls as *const ()),
    (b"HC_Beep", h_beep as *const ()),
    (b"HC_Snd", h_snd as *const ()),
    (b"HC_Sleep", h_sleep as *const ()),
    (b"HC_KEY", h_key as *const ()),
    (b"HC_WaitKey", h_waitkey as *const ()),
    (b"HC_Dir", h_dir as *const ()),
    (b"HC_Type", h_type as *const ()),
    (b"HC_Snake", h_snake as *const ()),
    (b"HC_Life", h_life as *const ()),
    (b"HC_Lines", h_lines as *const ()),
    (b"HC_Pixel", h_pixel as *const ()),
    (b"HC_Fill", h_fill as *const ()),
    (b"HC_Glyph", h_glyph as *const ()),
];

fn read_file(path: &str) -> io::Result<Vec<u8>> {
    fs::read(path)
}

fn parse_api_nm(path: &str) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    let Ok(content) = fs::read_to_string(path) else {
        return out;
    };
    for line in content.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() == 2 && parts[0].starts_with("HC_") {
            if let Ok(addr) = usize::from_str_radix(parts[1].trim_start_matches("0x"), 16) {
                out.push((parts[0].to_string(), addr));
            }
        }
    }
    out
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: blobhost <blob.bin> <kernel_api.nm>");
        std::process::exit(1);
    }

    let blob_path = &args[1];
    let api_path = &args[2];

    let buf = match read_file(blob_path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("blobhost: reading {blob_path}: {e}");
            std::process::exit(1);
        }
    };

    if buf.len() < 16 || &buf[0..4] != b"HC01" {
        eprintln!("blobhost: bad magic");
        std::process::exit(1);
    }

    let entry_off = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
    let total = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]) as usize;
    let data_off = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]) as usize;

    unsafe {
        // mmap program blob at PROG_BASE (RWX)
        let p = mmap(
            PROG_BASE as *mut u8,
            0x100_000,
            PROT_READ | PROT_WRITE | PROT_EXEC,
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
            -1,
            0,
        );
        if p != PROG_BASE as *mut u8 {
            eprintln!("blobhost: mmap prog failed");
            std::process::exit(1);
        }
        ptr::copy_nonoverlapping(buf.as_ptr(), p, buf.len());

        // mmap fake framebuffer at FB_ADDR
        let p = mmap(
            FB_ADDR as *mut u8,
            FB_LEN,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
            -1,
            0,
        );
        if p != FB_ADDR as *mut u8 {
            eprintln!("blobhost: mmap fb failed");
            std::process::exit(1);
        }

        // mmap API page at API_BASE (RWX)
        let p = mmap(
            API_BASE as *mut u8,
            API_LEN,
            PROT_READ | PROT_WRITE | PROT_EXEC,
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
            -1,
            0,
        );
        if p != API_BASE as *mut u8 {
            eprintln!("blobhost: mmap api failed");
            std::process::exit(1);
        }

        let api_entries = parse_api_nm(api_path);

        // If no .nm was readable, still fill the canonical HC_FB* statics so
        // apps that only read framebuffer geometry see sane values.
        if api_entries.is_empty() {
            *(API_BASE as *mut u64) = FB_ADDR as u64; // HC_FBADDR
            *((API_BASE + 8) as *mut u32) = 16;       // HC_FBH
            *((API_BASE + 12) as *mut u32) = 256;     // HC_FBPITCH
            *((API_BASE + 16) as *mut u32) = 64;      // HC_FBW
        }

        // Plant jmp stubs at HC_* function addresses and write the data statics
        // at the addresses the .nm file actually gives us.
        for (name, addr) in &api_entries {
            match name.as_str() {
                "HC_FBADDR" => {
                    *(*addr as *mut u64) = FB_ADDR as u64;
                    continue;
                }
                "HC_FBH" => {
                    *(*addr as *mut u32) = 16;
                    continue;
                }
                "HC_FBPITCH" => {
                    *(*addr as *mut u32) = 256;
                    continue;
                }
                "HC_FBW" => {
                    *(*addr as *mut u32) = 64;
                    continue;
                }
                _ => {}
            }
            let mut real: Option<*const ()> = None;
            for (imp_name, imp_ptr) in IMPLS {
                if *imp_name == name.as_bytes() {
                    real = Some(*imp_ptr);
                    break;
                }
            }
            let Some(real) = real else {
                continue;
            };
            let site = *addr as *mut u8;
            // Absolute indirect jmp, since rustc produces a PIE binary far
            // beyond rel32 reach of 0x68000:
            //   ff 25 00 00 00 00   jmp qword ptr [rip+0]
            //   <8-byte target>
            // 14 bytes, fits before the next HC_* entry (slots are >= 16 apart).
            // Clobbers no registers, so calling-convention args stay intact.
            *site.add(0) = 0xFF;
            *site.add(1) = 0x25;
            *site.add(2) = 0x00;
            *site.add(3) = 0x00;
            *site.add(4) = 0x00;
            *site.add(5) = 0x00;
            ptr::write_unaligned(site.add(6) as *mut u64, real as usize as u64);
        }

        println!(
            "blob: entry={entry_off} total={total} data={data_off} code={}",
            data_off - 16
        );
        println!("--- running entry ---");

        let entry: EntryFn = std::mem::transmute(PROG_BASE + entry_off);
        let r = entry();
        let fb_writes = FB_WRITES;
        let fill_bad = FILL_BAD;
        let fill_colors = FILL_COLORS;
        println!("--- exit rax={r}, fb writes={} ---", fb_writes);
        print!("fill rainbow: ");
        for i in 0..16 {
            print!("{} ", fill_colors[i]);
        }
        println!(" bad:{}", fill_bad);
        std::process::exit((r & 0xFF) as i32);
    }
}
