# TempleRust

A tiny TempleOS-inspired operating system prototype written in Rust. It boots
from a hand-written BIOS bootloader into 64-bit long mode and drops you into a
windowed desktop: a persistent compositor, movable app windows, a HolyC
terminal, DolDoc documents, PC speaker audio, and an in-memory RedSea filesystem.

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

### GNOME Boxes

```sh
gnome-boxes build/temple-rust.img
```
