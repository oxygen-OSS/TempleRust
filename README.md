# TempleRust

A tiny TempleOS-inspired operating system prototype written in Rust. It boots
from a hand-written BIOS bootloader into 64-bit long mode and drops you into a
windowed desktop: a persistent compositor, movable app windows, a HolyC
terminal, DolDoc documents, PC speaker audio, and an in-memory RedSea filesystem.

![screenshot](docs/screenshot.png)

An AOT-compiled HolyC app running in ring 0 (`Run Plasma;` — straight to the
1920×1080 framebuffer) and, below, what the shell prints afterwards:

![plasma](docs/screenshot_plasma.png)

No libc. No allocator. No preemptive scheduler. No processes. No permissions.
No networking. Ring 0, single address space — just a screen, a keyboard, sound,
and a HolyC REPL.

## Is it ready for daily driving?

No. See [DAILY_DRIVING_ANALYSIS.md](DAILY_DRIVING_ANALYSIS.md) for a full
source-code audit and readiness scorecard (~24% across booting, text editing,
file management, security, networking, hardware compatibility, multitasking,
and more). TempleRust is a hobby operating system prototype, not a daily-driver
OS.

## Build

Requires a Rust toolchain (the host target is fine), `gcc` for the 16-bit
bootloader, `ld.lld`, `objcopy`, `dd`, and `python3` (regenerates the embedded
app manifest).

```sh
./build.sh
```

This produces `build/temple-rust.img`, a raw legacy-BIOS disk image.

## Run

### QEMU

```sh
qemu-system-x86_64 -m 64 -drive format=raw,file=build/temple-rust.img -audiodev pa,id=snd0 -machine pcspk-audiodev=snd0
```

*(The `-audiodev` and `-machine pcspk-audiodev` flags enable the PC speaker sound under QEMU).*

### GNOME Boxes

```sh
gnome-boxes build/temple-rust.img
```

## Special Thanks

- [OpenAI](https://github.com/OPENAI) - for providing the developer with an AI tool empowering the development of the OS.
- [caqqxd](https://github.com/caqqxd) - lead developer and owner of Oxygen-OSS.

## TempleRust Features

### 1. DolDoc Hypertext Markup Engine
All text output is rendered through a DolDoc engine supporting dollar-sign commands:
- `$FG,col$` and `$BG,col$`: text and background colors (0–15 or standard color names)
- `$TX+CX,"..."$` and `$TX+RD,"..."$`: center- and right-aligned text
- `$IV,1$` / `$IV,0$`: inverted video
- `$MA,"label",LM="cmd"$`: macro buttons
- `$$`: literal dollar sign
- `<CTRL-T>`: toggles between formatted view and raw DolDoc source text in real time.

### 2. HolyC Command Line Syntax
Commands follow HolyC function call conventions:
- Trailing semicolons are standard (e.g. `Dir;`, `Cd("C:/Doc");`, `Beep;`).
- Zero-argument functions can omit parentheses (`Dir;`, `Cls;`, `Help;`).
- Forgiving parser also supports standard command line input without semicolons.

### 3. PC Speaker Audio Subsystem
- `Beep;` / `Beep(freq, ms);`: emits standard TempleOS tones.
- `Snd(freq);` / `Snd;`: generates square-wave audio via PIT Channel 2 (`Snd;` silences).
- `Play("score");`: TempleOS music macro player supporting octaves (`O1`–`O7`), note lengths (`L1`–`L16`), notes (`A`–`G`), accidentals (`#`, `+`, `-`), dotted notes, and relative octave shifts (`>`, `<`).

### 4. RedSea Virtual Filesystem
Hierarchical in-memory virtual filesystem structured as `C:/`:
- `C:/Home/`: user workspace and scratchpad (`Notes.DD`).
- `C:/Doc/`: technical charters and documentation (`Charter.DD`, `DolDoc.DD`, `HolyC.DD`, `Help.DD`).
- `C:/Apps/`: applications and code headers (`Snake.HC`, `Life.HC`).
- `C:/Demo/`: audio and demo scripts (`Speaker.HC`).

### 5. Interactive DolDoc Editor (`Ted`)
Launch with `Ted("filename");` to edit files in full-screen:
- Arrow keys, Home, End navigation.
- Typing, Enter, Backspace editing.
- `<ESC>` saves changes to the VFS and exits; `<CTRL-Q>` aborts.

### 6. Windowed Desktop
- A persistent WM owns the screen and composites the desktop panel, windows, and pointer.
- Terminal, File Manager, Calculator, and System Monitor use independent cell buffers.
- Windows can overlap, move, focus, and close without a second full-screen shell renderer.
- The legacy full-screen menu, command-line frame, status bar, and theme switcher are removed.

### 7. HolyC AOT Compiler (`hcc/`)
TempleOS compiles HolyC sources with a JIT inside the OS; this prototype keeps
the same flat-binary spirit but does the compilation **ahead of time on the
host**, so no compiler has to live in the kernel:

```sh
./build.sh            # two-pass: harvest HC_* addresses, compile apps, embed
rustc tools/blobhost.rs -o tools/blobhost   # one-time host harness build
hcc/target/release/hcc apps/Hello.HC build/apps/Hello.bin --api build/kernel_api.nm
./tools/blobhost build/apps/Hello.bin build/kernel_api.nm   # host-side test run
```

- `apps/*.HC` → flat `HC01` blobs (16-byte header: magic, entry offset, total
  length, data offset; code, string literals and zero-init globals). No linker,
  no relocations, no syscalls — code is generated for its load address.
- Apps run in ring 0 exactly like TempleOS binaries: `Run Hello;` copies the
  blob to 0x200000 and `CALL`s its `Main` straight into the kernel image.
- Kernel services are fixed-address API symbols (`HC_Print`, `HC_Fill`,
  `HC_Key`, framebuffer statics at 0x68000…) emitted in a `.hcapi` section and
  resolved at compile time to plain `CALL rel32`s against the linked kernel.
- `hcc/` is a single-file Rust compiler: lexer, recursive-descent parser and
  an x86-64 code generator that value-tracks in rax with a push-pop discipline
  that keeps every call site 16-byte aligned.
- The generated language subset: `I64/U64/U8/U0` types (everything moves in
  64-bit halves), local/global variables, `+ - * / % & | ^ << >>` and
  comparison logic, `if/while/for`, internal function calls, pointer
  loads/stores with `*p`, `p[i]` and compound assignment, `%d %x %X %c %s`
  format strings, and bare string statements (implicit `Print`).

## Commands

| Command | Description |
| --- | --- |
| `FileMgr;` / `FM;` | dual-pane graphical file manager with mouse support |
| `CalcGui;` / `Calc;` | interactive desktop calculator window |
| `SysMon;` | live system monitor: uptime, FPS, IRQ counters, memory |
| `Dir;` / `Dir("path");` | list directory contents with color-coded DolDoc links |
| `Cd;` / `Cd("path");` | change working directory |
| `Pwd;` | print current directory |
| `Type("file");` / `Cat("file");` | render text or DolDoc file |
| `Ted("file");` | open interactive DolDoc text editor |
| `Del("file");` | delete a file |
| `MkDir("path");` | create a directory |
| `Beep;` | play system beep |
| `Snd(freq);` / `Snd;` | set PC speaker frequency (`Snd;` to stop) |
| `Play("notes");` | play music macro score on PC speaker |
| `MemRep;` / `Mem;` | display memory report and boot tables |
| `CpuRep;` / `Cpu;` | display CPU registers, TSC, and long-mode state |
| `Date;` / `Time;` | display system uptime and TSC timestamp |
| `Who;` | task status report |
| `DocToggle;` | toggle raw DolDoc display (`<CTRL-T>`) |
| `Cls;` / `Clear;` | clear the screen |
| `Help;` / `Man;` | master command and documentation index (`<F1>`) |
| `About;` / `Ver;` | system information |
| `Bench;` | measure fill and text-repaint speed |
| `Fps(n);` | set the main-loop frame-rate cap (1..120, default 60); `Fps;` shows cap and measured rate (also live in the desktop panel) |
| `Video(1280x800);` | change screen resolution at runtime (LFB modes; also `Video(1280,800);`) |
| `Snake;` | play snake arcade game |
| `Life;` | Conway's Game of Life simulation |
| `Lines;` / `Graphics;` | 16-color geometric line demo |
| `Run;` | list embedded AOT-compiled HolyC apps with sizes |
| `Run Name;` | load a compiled HolyC app to 0x200000 and run it in ring 0 |
| `Hello;` / `Plasma;` | bare app names are shorthand for `Run Name;` |
| `Reboot;` | reboot the machine |
| `Halt;` | power off via ACPI (S5) |

Bare integer expressions are evaluated directly (e.g. `(2+3)*4;`).

## Hotkeys

| Hotkey | Action |
| --- | --- |
| `<F1>` | Open master help and documentation |
| `<Up>` / `<Down>` | Recall previous / next command from REPL history |
| `<CTRL-T>` | Toggle between formatted DolDoc and raw markup |
| `<CTRL-L>` | Clear screen |
| `<CTRL-C>` | Cancel current input line |

## Layout

| Path | What it does |
| --- | --- |
| `boot/boot.S` | 512-byte MBR; loads stage 2 with INT 13h LBA reads |
| `boot/stage2.S` | A20, VBE mode selection, kernel load, 4 GiB page tables, long mode |
| `src/main.rs` | entry point, `BootInfo`, freestanding `mem*` and `bcmp` |
| `src/fb.rs` | linear framebuffer + planar fallback, scaled 8×16 glyphs |
| `src/vga.rs` | planar VGA mode 12h fallback driver |
| `src/term.rs` | 80×30 cell renderer and framebuffer compositor surface |
| `src/doldoc.rs` | DolDoc hypertext markup parser and renderer |
| `src/sound.rs` | PC speaker sound driver and music macro interpreter |
| `src/vfs.rs` | contiguous RedSea-style virtual filesystem and docs |
| `src/editor.rs` | full-screen DolDoc text editor (`Ted`) |
| `src/keyboard.rs` | PS/2 keyboard driver (IRQ-fed ring buffer, scancode set 1, Ctrl/Alt/F-keys) |
| `src/int.rs` | IDT, remapped 8259 PIC, PS/2 IRQ rings, and the PIT one-shot that wakes the idle loop |
| `src/shell.rs` | HolyC REPL, command dispatcher, and mini-games |
| `src/expr.rs` | recursive-descent integer evaluator |
| `src/hcapi.rs` | fixed-address kernel ABI at 0x68000 (`HC_*` functions + FB statics) |
| `src/hcapps.rs` | blob registry and `Run` loader (`Run;` / `Run Name;`) |
| `hcc/src/main.rs` | host-side AOT HolyC compiler (lexer/parser/x86-64 codegen) |
| `apps/*.HC` | HolyC app sources, compiled to flat blobs at build time |
| `tools/blobhost.rs` | runs a compiled blob natively for host-side validation |
| `build/kernel_api.nm` | generated `HC_*` symbol/address table from pass-1 link |
| `build/hcapps_data.rs` | generated manifest embedding app blobs in the kernel |
| `src/font.rs` | complete 256-glyph CP437 VGA font |
| `tools/mkfont.rs` | extracts 256 glyphs from `alt-8x16` console font |
