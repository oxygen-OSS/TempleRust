# TempleRust: Readiness for Daily Driving

## A Technical Assessment of a TempleOS-Inspired Operating System Prototype

**Repository:** `https://github.com/oxygen-OSS/TempleRust`  
**Commit analyzed:** `c428ebe` (HEAD of `main`, with uncommitted working-tree changes)  
**Kernel size:** 363,314 bytes (710 sectors)  
**Disk image:** `build/temple-rust.img` (365,568 bytes)  
**Toolchain:** `rustc` (host target), `gcc`, `ld.lld`, `python3`  
**Date:** December 2026

---

## Abstract

TempleRust is a freestanding, TempleOS-inspired operating system prototype written entirely in Rust with zero external dependencies. It boots from a hand-written BIOS/MBR bootloader through a two-stage loader into 64-bit long mode, executing in ring 0 within a single address space. The system provides a DolDoc hypertext document engine, a HolyC-style REPL with command history, a **pixel-based compositing window manager with movable and resizable application windows**, a PC speaker audio subsystem with music macro playback, an in-memory RedSea-style virtual filesystem, and an ahead-of-time compiled HolyC subset (`hcc`) whose flat `HC01` blobs run directly in ring 0.

This report evaluates TempleRust's suitability for **daily driving** — defined as routine, productive, personal computing use (document editing, file management, software development, media consumption, networking, multitasking, and system administration). Based on a complete source-code audit of 27 kernel modules (~7,400 lines), two bootloader stages, the host-side AOT compiler, and two host-side validation tools, TempleRust is **not ready for daily driving**. It is a functional, architecturally consistent, and technically interesting hobby operating system, but it lacks networking, persistent multi-user storage, memory protection, preemptive scheduling, a security model, modern hardware support, and a usable application ecosystem beyond its own demo apps and shell builtins.

**Since the previous audit, the desktop architecture was rewritten from a fixed cell-based pipeline to a pixel-based compositor with double buffering, window resizing, and dynamic terminal geometry.** This makes the system meaningfully more pleasant to use interactively, but it does not touch the hard daily-driving blockers (no networking, no persistent storage, no security model, no preemptive multitasking, no USB/SATA/NVMe drivers).

---

## 1. Introduction

TempleRust positions itself as "a tiny TempleOS-inspired operating system prototype." TempleOS itself was explicitly not designed for daily driving — it was a single-user, ring-0, no-networking, no-security-multiuser system built around the HolyC language and DolDoc documents. TempleRust inherits TempleOS's philosophical constraints while reimplementing them in Rust with `no_std`, `no_main`, and a freestanding runtime.

The question of "daily driving" readiness is therefore both technical and philosophical. Technically: can a user boot this system, edit documents, manage files, compile code, and use it productively every day? Philosophically: is the system's design compatible with the expectations of modern personal computing?

This report answers both questions through exhaustive source-code analysis.

---

## 2. System Architecture

### 2.1 Boot Process

The boot chain consists of three stages:

1. **Stage 1 (MBR, `boot/boot.S`)**: A 512-byte Master Boot Record that uses INT 13h LBA disk reads to load Stage 2 and jumps to `0x8000`.
2. **Stage 2 (`boot/stage2.S`)**: Enables A20, probes VBE modes and selects the largest linear framebuffer up to 1920×1080 (falling back to VGA mode 12h, 640×480×16 planar), writes a `BootInfo` structure at physical `0x5000`, loads the kernel at `0x10000`, builds identity-mapped 4 GiB page tables with 2 MiB pages at `0x90000`, enables PAE + long mode, and jumps to the kernel entry point.
3. **Kernel (`src/main.rs`)**: A freestanding Rust binary (`#![no_std]`, `#![no_main]`) linked at `0x10000` via a custom linker script (`linker.ld`). It clears `.bss`, initializes the IDT/PIC/PS/2 subsystem, framebuffer, HolyC API statics, virtual filesystem, and mouse, then enters the window manager's desktop loop.

### 2.2 Memory Model

- **Identity-mapped 4 GiB**: Every virtual address equals its physical address (page tables at `0x90000`, PML4 → PDPT → four PDs with 2 MiB pages).
- **Kernel at `0x10000`**: Limited to ~512 KiB (`0x80000 - 0x10000`) by `build.sh` before page tables at `0x90000`.
- **Backbuffer at `0x0100_0000`**: A dedicated 16 MiB identity-mapped pixel backbuffer for double-buffered compositing (linear 32-bpp modes only). `fb::begin_frame()` redirects drawing here; `fb::present()` copies it to the visible framebuffer.
- **HC01 app blobs at `0x200000`**: AOT-compiled HolyC programs are copied here and called directly in ring 0.
- **HolyC API at `0x68000`**: Fixed-address kernel services (`HC_Print`, `HC_Fill`, `HC_Key`, `HC_FBADDR`, etc.) placed in `.hcapi` / `.hcapi.data` sections by `linker.ld`, resolvable by `hcc` as absolute `CALL rel32` targets.
- **High-RAM window surfaces (above 32 MiB)**: Identity-mapped arenas outside the kernel's `.bss` budget, each 2 MiB:
  - `0x0200_0000` — Calculator pixel surface
  - `0x0220_0000` — File Manager pixel surface
  - `0x0240_0000` — System Monitor pixel surface
  - `0x0260_0000` — Terminal pixel surface
  - `0x0280_0000` — Terminal live text model (up to 256×128 cells)
  - `0x0282_0000` — Terminal scrollback history (256 lines)
- **Fake framebuffer statics at `0x300000`**: Used by `blobhost` (host tool); on real hardware, `HC_FBADDR` points at the VBE framebuffer.

### 2.3 Concurrency Model

There is **no preemptive scheduler**, **no processes**, and **no threads**. The system runs a single main loop (`wm::desktop_loop()`) that:

1. Polls keyboard and mouse once per frame.
2. Runs each open window's `frame()` callback.
3. Composites desktop + windows directly to the framebuffer (via backbuffer).
4. Calls `term::frame_wait()`, which sleeps via `hlt` until the next frame deadline (default 60 FPS cap) or a keystroke arrives.

Applications that block (e.g. `HC_WaitKey`, `snake()`, `demo_life()`, `demo_lines()`) block the entire system. There is no way to run two long-running computations concurrently.

Within those limits, cooperative multitasking is genuinely usable: multiple WM windows (Terminal, Calculator, File Manager, System Monitor) are live and redrawn every frame, can be arranged by dragging and resizing, and switching focus between them is immediate — you can keep a terminal, calculator, and system monitor open at the same time. Multiple WM windows (Terminal, Calculator, File Manager, System Monitor) can be open and redrawn simultaneously, but they are cooperatively scheduled within the single compositor frame.

### 2.4 Security Model

There is **none**. The system runs in ring 0, single address space, with:

- No memory protection between kernel and apps.
- No user/kernel privilege split.
- No filesystem permissions.
- No ASLR, no stack canaries, no NX enforcement on data pages (app blobs are RWX).
- No sandboxing.

Any HolyC app (`Run Plasma;`) can overwrite kernel memory, framebuffer statics, IDT, page tables, or I/O ports at will. This is by design (TempleOS compatibility) but is fundamentally incompatible with daily driving on shared or networked hardware.

---

## 3. Component Audit

### 3.1 Bootloader (`boot/boot.S`, `boot/stage2.S`)

**Status:** Functional and well-engineered for a hobby OS.

Strengths:
- VBE mode selection with scoring (area × 4 + bpp, tie-break to 32 bpp), capped at 1920×1080.
- Graceful fallback to VGA mode 12h planar if VBE is unavailable.
- Correct PAE + long mode transition with identity page tables.
- `BootInfo` struct at `0x5000` communicates framebuffer geometry, boot drive, and kernel size to the kernel.

Weaknesses:
- Legacy BIOS only; no UEFI support.
- No RAM detection beyond VBE framebuffer address; assumes identity-mapped 4 GiB is sufficient.

### 3.2 Kernel Entry and Runtime (`src/main.rs`)

**Status:** Functional freestanding Rust.

Strengths:
- Correct `.bss` clearing (objcopy does not emit NOBITS).
- Volatile `mem*`/`bcmp`/`strlen` implementations prevent LLVM from misoptimizing.
- `panic_handler` prints to the terminal and halts with `cli; hlt`.
- `rust_eh_personality` is a no-op (no unwinding, `panic = "abort"`).
- `-C no-redzone=yes` (`.cargo/config.toml`) so interrupt entry on the current stack is safe.

Weaknesses:
- A panic halts the entire system; there is no recovery, no coredump, no debugger interface.
- No stack overflow guard pages (single kernel stack at Stage 2's `0x87ff8`).

### 3.3 Interrupts and Input (`src/int.rs`, `src/keyboard.rs`, `src/mouse.rs`)

**Status:** Functional but architecturally minimal.

Strengths:
- 64-bit IDT with all 256 vectors initialized; exception stubs handle error-code vs no-error-code vectors correctly.
- 8259 PIC remapped (master: 0x20–0x27, slave: 0x28–0x2f).
- PS/2 keyboard on IRQ1 feeds a 256-byte ring buffer; single-producer (IRQ) / single-consumer (main loop) with `cli`/`pushf`/`popf` critical sections.
- PIT channel 0 in one-shot mode wakes the idle loop at frame deadlines.
- PS/2 mouse on IRQ12 is **masked** and frame-polled via `mouse_drain()` to avoid IRQ flooding; IntelliMouse wheel negotiation supported.
- TempleOS-style 12×18 yellow arrow cursor drawn directly to the framebuffer.

Weaknesses:
- No USB HID support; only legacy PS/2 keyboard and mouse. Most modern motherboards and laptops lack PS/2 ports entirely.
- No touchpad gestures, no multi-button beyond left/right, no touchscreen.
- Mouse is polled once per frame; rapid movements are coalesced (acceptable for a cursor, less so for precise selection).

### 3.4 Graphics (`src/fb.rs`, `src/vga.rs`, `src/term.rs`, `src/gfx.rs`)

**Status:** Functional, dual-backend, now pixel-based with double buffering.

Strengths:
- VBE linear framebuffer (16/24/32 bpp) with `dispi_write` runtime mode switching.
- Planar VGA mode 12h (640×480×16) fallback using set/reset and write-mode-2 hardware tricks.
- **Double buffering**: 16 MiB backbuffer at `0x0100_0000`; `begin_frame()`/`present()` copy to scanout on each compositor frame, eliminating tearing during window drag and resize.
- CP437 256-glyph font (`src/font.rs`, 16 rows per glyph, aspect-corrected centering).
- Dynamic font scaling: 2× on ≥720p screens, 1× below; derived from framebuffer geometry (no fixed 80×30 grid).
- Pixel-level text primitives: `draw_text_px()`, `draw_text_clipped_px()`, `draw_text_right_px()`, `draw_glyph_px()`.
- `src/gfx.rs`: palette-indexed pixel surface API (`fill_rect`, `clear`, `draw_char`, `draw_text`, `stroke_rect`, `save()`/`restore()`) used by all WM app windows.
- Frame pacing with measured FPS, configurable cap (1–120 FPS), `hlt`-based idle.

Weaknesses:
- No anti-aliasing, no subpixel rendering, no cursor blinking in the WM (only in terminal).
- No double buffering at the cell level (the backbuffer is whole-framebuffer only).
- Fixed palette of 16 colors; no truecolor beyond the VBE mode selection.

### 3.5 Window Manager (`src/wm.rs`)

**Status:** Functional pixel-based compositor with movable **and resizable** windows; flicker fixed.

Strengths:
- Painter's-algorithm compositor over a white desktop with top panel (clock + FPS).
- **Movable windows with pixel-precise dragging** (no grid snap; pixel-relative `DRAG_DX/DY` offset).
- **Window resizing** with edge grips (left/right/top/bottom), minimum size clamping, and aspect-preserving reflow of app content.
- Title bars with `[X]` close button, focus/raise on click, z-order management.
- Up to 6 concurrent windows.
- Terminal, Calculator, File Manager, System Monitor as WM windows, each drawing into its own 2 MiB pixel surface in high RAM.
- `fb::blit_indexed()` composites each window surface to the framebuffer, clipped to the window rectangle.
- Desktop base is drawn once per frame before windows (one pass), eliminating the flicker that previously flashed windows to white during drag.
- Window reflow on framebuffer resolution change (clamp + reposition all windows).
- Pixel-accurate hit-testing for title bars, close buttons, resize grips, and client areas.
- Panel launched apps via mouse click on top-panel buttons.

Weaknesses:
- No window minimize, no maximize, no window decorations beyond `[X]`.
- No window menu, no Alt+Tab, no taskbar beyond the top panel launchers.
- No transparency, no shadows, no animations.
- Windows are not persistent across resolution changes beyond clamping.

### 3.6 Shell and REPL (`src/shell.rs`, `src/expr.rs`)

**Status:** Functional HolyC-style REPL.

Strengths:
- HolyC command syntax: `Command("arg");`, optional parentheses for zero-arg functions, trailing semicolons optional.
- Bash-style command history with Up/Down recall and dedupe.
- Integer expression evaluator with `+ - * / % & | ^ << >>`, parentheses, unary `-`, checked arithmetic.
- Builtins: `Dir`, `Cd`, `Pwd`, `Type`/`Cat`, `Ted`, `Del`, `MkDir`, `Beep`, `Snd`, `Play`, `MemRep`, `CpuRep`, `Date`/`Time`, `Who`, `DocToggle`, `Cls`, `Help`, `About`, `Ver`, `Bench`, `Fps`, `Video`, `Snake`, `Life`, `Lines`, `Run`, `Reboot`, `Halt`, `Calc`, `Echo`.
- Fullscreen commands (`Snake`, `Life`, `Lines`, `Bench`) temporarily leave the WM and draw to the raw screen.
- `hcapps::cmd_run()` validates HC01 headers (magic, lengths, entry/data offsets) before copying to `0x200000` and calling entry in ring 0.
- Demos are now resolution-adaptive: Snake and Life size to `term::cols()`/`term::rows()` instead of hardcoded 80×30.

Weaknesses:
- No command piping, no redirection (`>`, `|`, `<`), no backgrounding (`&`).
- No variables, no scripting, no `.HC` auto-execution on boot.
- Expression evaluator is integers only; no floats, no strings.
- `parse_command` is simplistic; nested parentheses or quotes in arguments can break parsing.

### 3.7 Virtual Filesystem (`src/vfs.rs`)

**Status:** In-memory only; no persistence.

Strengths:
- RedSea-style contiguous allocation (fixed `data: [u8; 2048]` per entry).
- Hierarchical paths (`C:/Home`, `C:/Doc`, `C:/Apps`, `C:/Demo`).
- `MAX_FILES = 32`, `MAX_FILE_SIZE = 2048` bytes, `MAX_NAME = 32`, `MAX_PATH = 64`.
- Case-insensitive lookup, `resolve_path()` handles relative, absolute, `~`, `..`.
- Pre-populated with documentation (`Charter.DD`, `DolDoc.DD`, `HolyC.DD`, `Help.DD`) and demo apps (`Snake.HC`, `Life.HC`, `Speaker.HC`).

Weaknesses:
- **Volatile**: All files are lost on reboot. No disk driver, no filesystem serialization to the disk image.
- **32-file limit**: Hard cap with no dynamic expansion.
- **2 KiB file limit**: Hard cap per file; no support for larger documents.
- No subdirectories beyond the four predefined roots.
- No file metadata (timestamps, ownership, permissions).

### 3.8 DolDoc (`src/doldoc.rs`)

**Status:** Functional markup engine.

Strengths:
- `$FG,col$`, `$BG,col$`, `$TX+CX,"..."$`, `$TX+RD,"..."$`, `$IV,1/0$`, `$$` escape, `$MA,"...",LM="..."$` macro buttons, `$LK,...$` hyperlinks.
- Raw mode toggle (`<CTRL-T>` / `DocToggle;`) shows source markup.
- Color names and numeric indices (0–15).
- Used for `Dir`, `Help`, `About`, VFS documents, and editor content.
- `$TX+CX`/`$TX+RD` centering uses `term::active_cols()` (adapts to current console width).

Weaknesses:
- No image embedding, no tables, no lists, no document linking beyond `$LK`.
- Parser is line-oriented; complex nested markup may behave unexpectedly.

### 3.9 Editor (`src/editor.rs`)

**Status:** Functional inline editor ("Ted") running inside the Terminal window.

Strengths:
- Non-blocking state machine; keystrokes routed from the Terminal window frame loop.
- Arrow/Home/End/PageUp/PageDown navigation with line-aware column preservation; page size adapts to terminal height.
- Insert/Enter/Tab/Backspace/Delete; 2 KiB buffer limit.
- Dirty mark (`[+]`), status bar (`Ln X, Col Y`), save (Ctrl-S / Esc), abort (Ctrl-Q), raw DolDoc toggle (Ctrl-T).
- Horizontal scroll for lines wider than the window.
- Dynamic sizing via `term::tgt_w()`/`term::tgt_h()` (no fixed 76×22 assumption).
- `refresh()` re-renders after the Terminal window changes size.

Weaknesses:
- **2 KiB buffer limit**: Unsuitable for any document longer than a few screens.
- Runs inside the Terminal window; no fullscreen mode.
- No cut/copy/paste, no search/replace, no syntax highlighting, no undo/redo.
- Saves to the volatile VFS; lost on reboot.

### 3.10 Audio (`src/sound.rs`)

**Status:** Functional PC speaker driver.

Strengths:
- PIT channel 2 square-wave generation via port 0x61 / 0x42 / 0x43.
- `Beep;` (500 Hz, 120 ms), `Snd(freq);`, `Play("music macro")` with TempleOS music macro syntax (octaves `O1–O7`, lengths `L1–L64`, notes `A–G`, accidentals `#`/`-`, dotted notes, relative `>`/`<`).
- `sleep_ms()` uses TSC spin-loop (blocks CPU during playback).

Weaknesses:
- PC speaker only; no sound card, no USB audio, no HDMI audio, no mixer.
- Playback is CPU-blocking spin-loop; nothing else runs during `Play()`.

### 3.11 AOT HolyC Compiler (`hcc/src/main.rs`)

**Status:** Functional host-side compiler.

Strengths:
- Lexer, recursive-descent parser, x86-64 code generator.
- Emits flat `HC01` blobs (16-byte header: magic, entry offset, total length, data offset).
- `CALL rel32` to fixed `.hcapi` kernel addresses; no linker, no relocations.
- Data model: 64-bit integers in `rax`; push/pop discipline with stack alignment tracking.
- Locals at fixed RBP offsets; `I64/U64/U8/U0` types.
- Value-tracking compiler; deterministic codegen.
- Constant folding optimization.

Weaknesses:
- **Host-only**: Cannot compile inside the OS; requires a Rust toolchain on the host.
- Single file (`main.rs`); no separate lexer/parser/codegen crates.
- No optimizer beyond constant folding; no dead-code elimination.
- Language subset is small; no structs, no arrays, no function pointers, no floats.

---

## 4. Critical Gaps for Daily Driving

The following are **hard blockers** for daily driving, not polish issues:

| Category | Missing Capability | Impact |
|----------|-------------------|--------|
| **Networking** | No TCP/IP stack, no NIC driver, no Wi-Fi, no Ethernet | Cannot browse the web, check email, install packages, or sync files. |
| **Storage** | No disk driver, no filesystem serialization, in-memory VFS only | All user data is lost on reboot. Cannot install software or save work persistently. |
| **Security** | No memory protection, no user accounts, no permissions, ring-0 for everything | Any app can destroy the system; unsuitable for multi-user or networked environments. |
| **Multitasking** | No preemptive scheduler, no processes | Cannot run a download while editing a document; any blocking app freezes the system. |
| **Hardware** | PS/2 only (no USB), PC speaker only, VBE framebuffer only | Incompatible with most modern hardware (no PS/2 ports, no built-in speakers). |
| **Applications** | No browser, no email client, no media player, no IDE, no office suite | Only the four built-in WM apps and two HolyC demo blobs exist. |
| **Filesystem** | 32 files max, 2 KiB per file, no timestamps | Cannot store a photo, a song, or a substantial document collection. |
| **Boot** | Legacy BIOS only, no UEFI, no Secure Boot path | Will not boot on most modern PCs manufactured after ~2015. |

---

## 5. What Works Well (Within Scope)

Despite not being daily-driver ready, TempleRust achieves notable internal consistency:

1. **Zero external dependencies**: `Cargo.lock` contains only `temple-rust` itself. The kernel compiles with `rustc` alone.
2. **Clean ring-0 ABI**: `.hcapi` fixed-address symbols allow AOT-compiled apps to call kernel services with plain `CALL rel32`, exactly as TempleOS intended.
3. **Working pixel compositor**: Movable, focusable, closable, **resizable** windows with pixel-precise dragging, double-buffered compositing, and a persistent desktop panel.
4. **Functional input stack**: PS/2 keyboard with scancode translation, mouse with wheel support, cursor drawn at pixel precision.
5. **Audio**: PC speaker beeps and TempleOS music macro playback work.
6. **Dynamic terminal**: Terminal window resizes with the framebuffer, supports scrollback history (256 lines), dirty rendering, and wheel scrollback.
7. **Build pipeline**: `build.sh` performs a two-pass kernel link (harvest `HC_*` addresses, compile apps, embed blobs, relink) reliably.

---

## 6. Readiness Scorecard

| Criterion | % Ready | Notes |
|-----------|---------|-------|
| Boots reliably | 80% | BIOS/VBE works; no UEFI |
| Text editing | 45% | Ted works with dynamic sizing, dirty rendering, and horizontal scroll, but 2 KiB buffer, volatile storage |
| File management | 25% | FileMgr is now a proper resizable pixel WM window with inline view/edit, but in-memory VFS, 32 files, 2 KiB each, lost on reboot |
| Software development | 20% | hcc is host-only; no in-OS compiler |
| Multimedia | 20% | PC speaker only; no codecs, no containers |
| Gaming | 45% | Snake, Life, Lines demos are functional and now resolution-adaptive |
| System administration | 20% | MemRep, CpuRep, Date, Who exist; no package manager, no logs |
| Security | 0% | No model whatsoever |
| Networking | 0% | Not present |
| Hardware compatibility | 20% | BIOS + PS/2 + VBE only |
| Multitasking | 35% | Multiple WM windows (Terminal, Calculator, File Manager, System Monitor) run concurrently within one compositor frame; all are live and redrawn every frame, movable and resizable with flicker-free pixel-precise drag, focus/raise on click, and windows can spawn other windows (File Manager launching Ted inside Terminal). Cooperative only — no preemptive scheduler, no processes, no background execution. Fullscreen apps (`Snake`, `Life`, `Lines`, `Bench`) and `HC_WaitKey`/`HC_Sleep` still block the entire system, and any app can corrupt the kernel since everything runs in ring 0. |

**Overall readiness: ~28% — Not ready for daily driving.**

---

## 7. Conclusion

TempleRust is a **hobby operating system prototype** that successfully implements a TempleOS-inspired design in Rust: ring 0, single address space, DolDoc documents, HolyC commands, a pixel-based compositing WM, PC speaker audio, and an AOT HolyC compiler. It is architecturally coherent, dependency-free, and bootable.

The desktop experience has improved substantially since the last audit: windows are now resizable, dragging is flicker-free, the terminal is dynamic with scrollback, all apps draw into pixel surfaces, and the whole thing is double-buffered. However, **it is not suitable for daily driving** in any conventional sense. It lacks networking, persistent storage, memory protection, preemptive multitasking, modern hardware drivers (USB, SATA/NVMe, audio codecs, Wi-Fi), a security model, and a usable application ecosystem. Every file created is lost on reboot; any application can corrupt the kernel; the system cannot connect to the internet.

For a user seeking a daily-driver operating system, TempleRust is not a candidate. For a user interested in operating systems internals, TempleOS nostalgia, or freestanding Rust systems programming, it is a valuable and functional platform.

**Recommendation:** Continue development as a research/hobby project. Do not attempt to use it for personal productivity, software development, or any task where data persistence, security, or hardware compatibility matters.

---

### Appendix A: Source File Inventory

| File | Lines | Role |
|------|-------|------|
| `src/main.rs` | 189 | Kernel entry, freestanding runtime, panic handler |
| `src/int.rs` | 541 | IDT, 8259 PIC, PS/2 rings, PIT one-shot |
| `src/keyboard.rs` | 206 | PS/2 scancode set 1 translation |
| `src/mouse.rs` | 254 | PS/2 mouse, IntelliMouse wheel, cursor rendering |
| `src/fb.rs` | 495 | Framebuffer, VBE dispi, glyph rendering, backbuffer, blit_indexed |
| `src/vga.rs` | 141 | Planar VGA mode 12h fallback |
| `src/term.rs` | 658 | Shared text console renderer, frame pacing, fmt macros |
| `src/gfx.rs` | 190 | Pixel surface drawing for WM app windows |
| `src/doldoc.rs` | 231 | DolDoc markup parser/renderer |
| `src/vfs.rs` | 450 | In-memory RedSea VFS |
| `src/editor.rs` | 473 | Ted inline editor (Terminal window) |
| src/terminal.rs | 834 | Terminal window (pixel surface, dynamic geometry, scrollback) |
| `src/wm.rs` | 750 | Pixel-based compositing window manager |
| `src/filemgr.rs` | 561 | Dual-pane graphical file manager (pixel WM window) |
| `src/calc_gui.rs` | 333 | Graphical calculator window (pixel WM window) |
| `src/sysmon.rs` | 377 | Live system monitor window (pixel WM window) |
| `src/hcapi.rs` | 265 | Fixed-address HolyC kernel ABI (`HC_*`) |
| `src/hcapps.rs` | 113 | HC01 blob loader (`Run Name;`) |
| `src/shell.rs` | 1278 | HolyC REPL, command dispatcher, demos |
| `src/expr.rs` | 122 | Recursive-descent integer evaluator |
| `src/sound.rs` | 191 | PC speaker, music macro player |
| `src/font.rs` | ~264 | CP437 256-glyph font data |
| `boot/boot.S` | 54 | Stage 1 MBR |
| `boot/stage2.S` | 411 | Stage 2 VBE loader, long mode entry |
| `hcc/src/main.rs` | ~1,200 | Host-side AOT HolyC compiler |
| `tools/blobhost.rs` | 433 | Host blob runner for testing |
| `tools/mkfont.rs` | 77 | Host font extractor |
| `build.sh` | 135 | Two-pass build pipeline |
