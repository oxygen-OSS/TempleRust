//! Minimal interrupt support: a 64-bit IDT, a remapped 8259 PIC, and the PS/2
//! keyboard / mouse lines feeding driver ring buffers. The PIT runs in
//! one-shot mode to wake the idle loop at the frame deadline.
//!
//! After `init()` the CPU runs with interrupts enabled (IF=1). The handlers
//! are deliberately tiny: they only drain one byte from the PS/2 controller
//! into a single-producer/single-consumer ring, ack the PIC, and return.
//! Everything else (translation, packet assembly, cursor logic) stays in the
//! polled driver code, which pops bytes from the rings in `cli` windows.

// --- port helpers ------------------------------------------------------------

use core::sync::atomic::{AtomicU32, Ordering};

#[inline]
fn outb(port: u16, val: u8) {
    unsafe {
        core::arch::asm!("out dx, al", in("dx") port, in("al") val,
                         options(nomem, nostack, preserves_flags));
    }
}

#[inline]
unsafe fn inb(port: u16) -> u8 {
    let v: u8;
    core::arch::asm!("in al, dx", in("dx") port, out("al") v,
                     options(nostack, preserves_flags));
    v
}

#[inline]
fn io_wait() {
    // ~1us on port 0x80, the classic ISA delay
    outb(0x80, 0);
}

// --- IDT ---------------------------------------------------------------------

#[repr(C, align(8))]
#[derive(Clone, Copy)]
struct Gate {
    lo: u16,
    sel: u16,
    ist: u8,
    attr: u8,
    mid: u16,
    hi: u32,
    zero: u32,
}

const VEC_KBD: usize = 33; // IRQ 1
const VEC_MOUSE: usize = 44; // IRQ 12
const VEC_PIT: usize = 32; // IRQ 0

static mut IDT: [Gate; 256] = [Gate {
    lo: 0,
    sel: 0,
    ist: 0,
    attr: 0,
    mid: 0,
    hi: 0,
    zero: 0,
}; 256];

#[repr(packed(1))]
struct IdtPtr {
    limit: u16,
    base: u64,
}

static mut IDT_PTR: IdtPtr = IdtPtr { limit: 0, base: 0 };

fn set_gate(n: usize, fnaddr: usize) {
    unsafe {
        let g = core::ptr::addr_of_mut!(IDT).cast::<Gate>().add(n);
        core::ptr::write(
            g,
            Gate {
                lo: (fnaddr & 0xffff) as u16,
                sel: 0x18, // stage2 GDT: 0x18 = 64-bit kernel code
                ist: 0,
                attr: 0x8e,
                mid: ((fnaddr >> 16) & 0xffff) as u16,
                hi: (fnaddr >> 32) as u32,
                zero: 0,
            },
        );
    }
}

// --- interrupt stubs ---------------------------------------------------------
//
// IRQs can arrive at any instruction, so their entry path must not rely on
// the interrupted stack's alignment. The stubs save the volatile GPRs and
// the legacy x87/SSE state, switch to a 16-byte-aligned call stack, then
// restore the exact interrupted state before iretq.
//
// The kernel is built with -C no-redzone=yes (see .cargo/config.toml): an
// interrupt frame itself is written below RSP and would otherwise corrupt
// compiler temporaries in the SysV red zone.

core::arch::global_asm!(
    r#"
.section .text.irq,"ax"

.macro IRQ_STUB name, vector
.globl \name
\name:
    push rax
    push rcx
    push rdx
    push rsi
    push rdi
    push r8
    push r9
    push r10
    push r11
    push r12
    mov r12, rsp
    and rsp, -16
    sub rsp, 512
    fxsave64 [rsp]
    mov edi, \vector
    call irq_common
    fxrstor64 [rsp]
    mov rsp, r12
    pop r12
    pop r11
    pop r10
    pop r9
    pop r8
    pop rdi
    pop rsi
    pop rdx
    pop rcx
    pop rax
    iretq
.endm

IRQ_STUB irq0_stub, {pit}
IRQ_STUB irq1_stub, {kbd}
IRQ_STUB irq12_stub, {mouse}

# Reserved/unconfigured vectors must at least return without touching a
# nonexistent error-code frame. All architectural exceptions 0..31 are
# replaced below with their dedicated stubs during IDT setup.
.globl irq_default_stub
irq_default_stub:
    iretq

# Exceptions without a hardware error code get a synthetic zero so the
# common handler always sees [vector, error_code, RIP, CS, RFLAGS, ...].
.macro EXC_NOERR vector
.globl exception_\vector\()_stub
exception_\vector\()_stub:
    push 0
    push \vector
    jmp exception_common
.endm

# The CPU already pushed an error code for these exception vectors.
.macro EXC_ERR vector
.globl exception_\vector\()_stub
exception_\vector\()_stub:
    push \vector
    jmp exception_common
.endm

EXC_NOERR 0
EXC_NOERR 1
EXC_NOERR 2
EXC_NOERR 3
EXC_NOERR 4
EXC_NOERR 5
EXC_NOERR 6
EXC_NOERR 7
EXC_ERR   8
EXC_NOERR 9
EXC_ERR   10
EXC_ERR   11
EXC_ERR   12
EXC_ERR   13
EXC_ERR   14
EXC_NOERR 15
EXC_NOERR 16
EXC_ERR   17
EXC_NOERR 18
EXC_NOERR 19
EXC_ERR   20
EXC_ERR   21
EXC_NOERR 22
EXC_NOERR 23
EXC_NOERR 24
EXC_NOERR 25
EXC_NOERR 26
EXC_NOERR 27
EXC_NOERR 28
EXC_ERR   29
EXC_ERR   30
EXC_NOERR 31

.globl exception_common
exception_common:
    # Fatal path: preserve enough state for a normal ABI call. It never
    # returns, so the interrupted register/FPU context does not need restore.
    push rax
    push rbx
    push rcx
    push rdx
    push rbp
    push rsi
    push rdi
    push r8
    push r9
    push r10
    push r11
    push r12
    push r13
    push r14
    push r15
    mov rdi, [rsp + 120]   # vector
    mov rsi, [rsp + 128]   # error code
    and rsp, -16
    call exception_fatal
.Lexception_halt:
    cli
    hlt
    jmp .Lexception_halt
"#,
    pit = const VEC_PIT,
    kbd = const VEC_KBD,
    mouse = const VEC_MOUSE,
);

extern "C" {
    fn irq_default_stub();
    fn irq0_stub();
    fn irq1_stub();
    fn irq12_stub();
    fn exception_0_stub(); fn exception_1_stub(); fn exception_2_stub();
    fn exception_3_stub(); fn exception_4_stub(); fn exception_5_stub();
    fn exception_6_stub(); fn exception_7_stub(); fn exception_8_stub();
    fn exception_9_stub(); fn exception_10_stub(); fn exception_11_stub();
    fn exception_12_stub(); fn exception_13_stub(); fn exception_14_stub();
    fn exception_15_stub(); fn exception_16_stub(); fn exception_17_stub();
    fn exception_18_stub(); fn exception_19_stub(); fn exception_20_stub();
    fn exception_21_stub(); fn exception_22_stub(); fn exception_23_stub();
    fn exception_24_stub(); fn exception_25_stub(); fn exception_26_stub();
    fn exception_27_stub(); fn exception_28_stub(); fn exception_29_stub();
    fn exception_30_stub(); fn exception_31_stub();
}

fn exception_stub_ptrs() -> [usize; 32] {
    [
        exception_0_stub as *const () as usize, exception_1_stub as *const () as usize,
        exception_2_stub as *const () as usize, exception_3_stub as *const () as usize,
        exception_4_stub as *const () as usize, exception_5_stub as *const () as usize,
        exception_6_stub as *const () as usize, exception_7_stub as *const () as usize,
        exception_8_stub as *const () as usize, exception_9_stub as *const () as usize,
        exception_10_stub as *const () as usize, exception_11_stub as *const () as usize,
        exception_12_stub as *const () as usize, exception_13_stub as *const () as usize,
        exception_14_stub as *const () as usize, exception_15_stub as *const () as usize,
        exception_16_stub as *const () as usize, exception_17_stub as *const () as usize,
        exception_18_stub as *const () as usize, exception_19_stub as *const () as usize,
        exception_20_stub as *const () as usize, exception_21_stub as *const () as usize,
        exception_22_stub as *const () as usize, exception_23_stub as *const () as usize,
        exception_24_stub as *const () as usize, exception_25_stub as *const () as usize,
        exception_26_stub as *const () as usize, exception_27_stub as *const () as usize,
        exception_28_stub as *const () as usize, exception_29_stub as *const () as usize,
        exception_30_stub as *const () as usize, exception_31_stub as *const () as usize,
    ]
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn irq_common(vec: usize) {
    if vec == VEC_KBD {
        // keyboard byte waiting at the controller
        let st = inb(0x64);
        if st & 1 != 0 && st & 0x20 == 0 {
            kb_push(inb(0x60));
            KBD_BYTES.fetch_add(1, Ordering::Relaxed);
        }
        outb(0x20, 0x20); // EOI
    } else if vec == VEC_MOUSE {
        let st = inb(0x64);
        if st & 1 != 0 && st & 0x20 != 0 {
            mouse_push(inb(0x60));
        }
        outb(0xa0, 0x20); // EOI slave + master
        outb(0x20, 0x20);
    } else {
        PIT_TICKS.fetch_add(1, Ordering::Relaxed);
        outb(0x20, 0x20);
    }
}


/// Stop on a CPU exception instead of attempting to iretq through an
/// exception frame (which may contain a hardware-pushed error code).
#[unsafe(no_mangle)]
pub extern "C" fn exception_fatal(vector: usize, error_code: usize) -> ! {
    unsafe { core::arch::asm!("cli", options(nomem, nostack)); }
    panic!("CPU exception: vector={} error={:#x}", vector, error_code);
}

// --- PS/2 ring buffers -------------------------------------------------------

const RING: usize = 256;
// IRQ activity counters, read by SysMon. Atomics: written from IRQ context,
// read from the main loop — and `static mut` read-modify-write gets
// miscompiled under optimization (counter never incremented).
static PIT_TICKS: AtomicU32 = AtomicU32::new(0);
static KBD_BYTES: AtomicU32 = AtomicU32::new(0);
static MOUSE_BYTES: AtomicU32 = AtomicU32::new(0);
static mut KBUF: [u8; RING] = [0; RING];
static mut KHEAD: u8 = 0; // written by the IRQ only
static mut KTAIL: u8 = 0; // written by the main loop only
static mut MBUF: [u8; RING] = [0; RING];
static mut MHEAD: u8 = 0;
static mut MTAIL: u8 = 0;

unsafe fn kb_push(b: u8) {
    let (h, t) = (*core::ptr::addr_of!(KHEAD), *core::ptr::addr_of!(KTAIL));
    if h.wrapping_sub(t) != (RING - 1) as u8 {
        KBUF[h as usize % RING] = b;
        KHEAD = h.wrapping_add(1);
    }
}

unsafe fn mouse_push(b: u8) {
    MOUSE_BYTES.fetch_add(1, Ordering::Relaxed);
    let (h, t) = (*core::ptr::addr_of!(MHEAD), *core::ptr::addr_of!(MTAIL));
    if h.wrapping_sub(t) != (RING - 1) as u8 {
        MBUF[h as usize % RING] = b;
        MHEAD = h.wrapping_add(1);
    }
}

/// Read one keyboard byte (or None); critical section is IF-transparent.
pub fn kb_pop() -> Option<u8> {
    unsafe {
        let mut flags: u64;
        core::arch::asm!("pushfq; cli; pop {}", out(reg) flags);
        let t = *core::ptr::addr_of!(KTAIL);
        let out = if *core::ptr::addr_of!(KHEAD) != t {
            let b = KBUF[t as usize % RING];
            KTAIL = t.wrapping_add(1);
            Some(b)
        } else {
            None
        };
        core::arch::asm!("push {}; popfq", in(reg) flags);
        out
    }
}

/// Frame-polled mouse drain. IRQ12 is masked; each `mouse::poll()` (once per
/// frame) pulls every byte waiting at the 8042 straight into the ring under
/// `cli` so no IRQ handler can race us on the shared output buffer.
pub fn mouse_drain() {
    unsafe {
        let mut flags: u64;
        core::arch::asm!("pushfq; cli; pop {}", out(reg) flags);
        // cap the work per frame; coalescing means dropped packets are
        // harmless (the cursor just moves straight to the newer position)
        for _ in 0..128 {
            let st = inb(0x64);
            if st & 1 == 0 {
                break;
            }
            let b = inb(0x60);
            if st & 0x20 != 0 {
                mouse_push(b);
            } else {
                // rare: a keyboard byte arrived between IRQs — route it right
                kb_push(b);
            }
        }
        core::arch::asm!("push {}; popfq", in(reg) flags);
    }
}

pub fn mouse_pop() -> Option<u8> {
    unsafe {
        let mut flags: u64;
        core::arch::asm!("pushfq; cli; pop {}", out(reg) flags);
        let t = *core::ptr::addr_of!(MTAIL);
        let out = if *core::ptr::addr_of!(MHEAD) != t {
            let b = MBUF[t as usize % RING];
            MTAIL = t.wrapping_add(1);
            Some(b)
        } else {
            None
        };
        core::arch::asm!("push {}; popfq", in(reg) flags);
        out
    }
}

/// Whether a keyboard byte is waiting in the ring buffer.
pub fn kb_pending() -> bool {
    unsafe { *core::ptr::addr_of!(KHEAD) != *core::ptr::addr_of!(KTAIL) }
}

/// (PIT ticks, keyboard bytes, mouse bytes) since boot — live IRQ activity
/// for SysMon.
pub fn irq_stats() -> (u32, u32, u32) {
    (
        PIT_TICKS.load(Ordering::Relaxed),
        KBD_BYTES.load(Ordering::Relaxed),
        MOUSE_BYTES.load(Ordering::Relaxed),
    )
}

/// Mouse byte availability, for callers that want to distinguish the two
/// rings (the frame wait only early-releases on keyboard).
#[allow(dead_code)]
pub fn mouse_pending() -> bool {
    unsafe {
        *core::ptr::addr_of!(MHEAD) != *core::ptr::addr_of!(MTAIL)
    }
}

// --- PIT (channel 0, one-shot) -----------------------------------------------

pub const PIT_HZ: u64 = 1_193_182;

/// Arm IRQ0 to fire once after `count` PIT ticks (max 65535).
pub fn pit_oneshot(count: u16) {
    outb(0x43, 0x30); // channel 0, mode 0 (countdown), binary
    outb(0x40, (count & 0xff) as u8);
    outb(0x40, (count >> 8) as u8);
}

/// Atomically check for queued keyboard input, arm the PIT, and sleep.
///
/// IF stays clear from the queue check through PIT programming. The final
/// `sti; hlt` pair is deliberate: x86 defers maskable interrupt delivery
/// until after the instruction following STI, so an IRQ arriving in this
/// window cannot be consumed just before HLT and leave the CPU asleep.
pub fn pit_wait(count: u16) -> bool {
    unsafe {
        // events_on() has enabled IF before the desktop loop starts.
        core::arch::asm!("cli");

        if kb_pending() {
            core::arch::asm!("sti");
            return false;
        }

        pit_oneshot(count);
        core::arch::asm!("sti", "hlt", options(nostack));
    }
    true
}

/// Bring IF up. Everything before this runs as it always did (IF off).
pub fn events_on() {
    unsafe {
        core::arch::asm!("sti", options(nomem, nostack));
    }
}

// --- bring-up ----------------------------------------------------------------

type StubFn = unsafe extern "C" fn();

fn irq_default_stub_ptr() -> usize {
    let f: StubFn = irq_default_stub;
    f as usize
}

fn irq0_stub_ptr() -> usize {
    let f: StubFn = irq0_stub;
    f as usize
}

fn irq1_stub_ptr() -> usize {
    let f: StubFn = irq1_stub;
    f as usize
}

fn irq12_stub_ptr() -> usize {
    let f: StubFn = irq12_stub;
    f as usize
}

pub fn init() {
    unsafe {
        core::arch::asm!("cli", options(nomem, nostack));

        // default gate first, then the real handlers
        let dflt = irq_default_stub_ptr();
        let st0 = irq0_stub_ptr();
        let st1 = irq1_stub_ptr();
        let st12 = irq12_stub_ptr();
        for i in 0..256 {
            set_gate(i, dflt);
        }
        // CPU exceptions need vector-specific entry stubs because a
        // subset of them arrive with a hardware-pushed error code.
        for (vector, stub) in exception_stub_ptrs().iter().enumerate() {
            set_gate(vector, *stub);
        }
        set_gate(VEC_PIT, st0);
        set_gate(VEC_KBD, st1);
        set_gate(VEC_MOUSE, st12);

        let idtp = core::ptr::addr_of_mut!(IDT_PTR);
        (*idtp).limit = core::mem::size_of::<[Gate; 256]>() as u16 - 1;
        (*idtp).base = core::ptr::addr_of!(IDT) as *const _ as u64;
        core::arch::asm!("lidt [{}]",
            in(reg) core::ptr::addr_of!(IDT_PTR) as *const IdtPtr,
            options(readonly, nostack));

        // remap the 8259 pair: master -> 0x20..0x27, slave -> 0x28..0x2f
        outb(0x20, 0x11);
        io_wait();
        outb(0xa0, 0x11);
        io_wait();
        outb(0x21, 0x20);
        io_wait();
        outb(0xa1, 0x28);
        io_wait();
        outb(0x21, 0x04); // slave on IRQ2
        io_wait();
        outb(0xa1, 0x02);
        io_wait();
        outb(0x21, 0x01);
        io_wait();
        outb(0xa1, 0x01);
        io_wait();
        // master: unmask PIT (0), keyboard (1) and the cascade (2)
        outb(0x21, 0xf8);
        // slave: all masked — the mouse is drained by frame-polled code
        // (mouse::poll -> int::mouse_drain). A streaming host mouse can
        // emit hundreds of packets/second; per-byte IRQs would flood the
        // CPU for zero gain since packets coalesce per frame anyway.
        outb(0xa1, 0xff);
    }
}
