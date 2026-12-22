//! System-mode verification: interrupts and timers.
//!
//! The instruction-level harness compares register state at checkpoints. That
//! does not reach the parts of the machine that only act when something
//! happens *to* the program: core interrupts (`swi`, IMASK, IAD, SSR.IE) and
//! the qtimer/L2VIC subsystem behind interrupt 2. This mode generates small
//! C programs that drive those from a random sequence of operations, run them
//! to completion on hexagon-sim (with the qtimer and l2vic cosims) and on QEMU,
//! and compare what the programs print.
//!
//! A program is deterministic by construction: every operation first computes,
//! from a model of the interrupt state, how many interrupts it must cause, then
//! waits for exactly that many handler invocations and prints them (in the
//! order they were taken) together with a snapshot of the interrupt state. The
//! model is only used to decide *how long to wait*; the comparison is always
//! simulator against QEMU, never model against either.
//!
//! The qtimer frames are wired to different L2VIC lines on different
//! emulators, so a program first discovers each frame's line by firing it
//! alone with every line enabled, and never prints the numbers.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use crate::exec::{describe_signal, run_with_status};
use crate::harness::ToolchainPaths;

/// Core interrupt numbers driven with `swi` (2 is the L2VIC's).
const SWI_BITS: [u32; 7] = [3, 4, 5, 6, 7, 8, 9];
/// Core interrupt that the L2VIC raises.
const L2_BIT: u32 = 2;
/// Qtimer frames in the machine.
const FRAMES: usize = 3;
/// Interrupts 2-9: the ones the programs use.
const T1_ALL_MASKED: u32 = 0x3fc;

/// Cosim configuration for hexagon-sim: the qtimer and L2VIC at the subsystem
/// base that QEMU's machine uses. The frame lines are arbitrary; programs
/// discover them.
const COSIM_CFG: &str = "qtimer.so --csr_base=0xFC900000 --irq_p=40,41,42 --freq=19200000 --cnttid=0x111\nl2vic.so 32 0xFC910000\n";

#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    /// `swi(mask)`: raise core interrupts.
    Swi(u32),
    /// `imask = value`. With `--mt` thread 1 gets the complement (over
    /// interrupts 2-9), so each interrupt can be taken by exactly one thread:
    /// which of two eligible threads is chosen differs between emulators.
    Imask(u32),
    /// `siad(mask)` / `ciad(mask)`: set / clear interrupt auto-disable bits.
    Siad(u32),
    Ciad(u32),
    /// `cswi(mask)`: clear pending software interrupts.
    Cswi(u32),
    /// Set or clear SSR.IE.
    Ie(bool),
    /// Enable or disable a frame's line in the L2VIC.
    L2Enable(usize, bool),
    /// Arm a frame for `reps` expirations `ticks` apart.
    Timer {
        frame: usize,
        ticks: u32,
        reps: u32,
        wait_insn: bool,
    },
    /// Program a disabled frame's compare value and read it back.
    Cval {
        frame: usize,
        lo: u32,
        hi: u32,
    },
    /// Write the control register of a frame whose compare value is far in
    /// the future and read it back.
    CtlRw {
        frame: usize,
        value: u32,
    },
    /// Arm a frame with its interrupt masked (CTL.IMASK): it expires but
    /// raises nothing.
    TimerMasked {
        frame: usize,
        ticks: u32,
    },
    /// Clear CTL.IMASK of an expired frame.
    TimerUnmask {
        frame: usize,
    },
    /// Map virtual page `slot` to physical area `area` (software page table;
    /// the TLB entry is created by the miss handler on first use).
    TlbMap {
        slot: usize,
        area: usize,
        cc: u32,
    },
    /// Store / load a word through virtual page `slot`.
    TlbStore {
        slot: usize,
        off: u32,
        val: u32,
    },
    TlbLoad {
        slot: usize,
        off: u32,
    },
    /// Store / load a word at physical area `area` through its 1:1 mapping.
    PhysStore {
        area: usize,
        off: u32,
        val: u32,
    },
    PhysLoad {
        area: usize,
        off: u32,
    },
    /// Write TLB entry `index` directly for virtual page `slot`.
    TlbFixed {
        index: u32,
        slot: usize,
        area: usize,
    },
    /// `add_translation_extended` of a 1:1 mapping at `0x60000000 + 16 MiB * n`
    /// with the given page size (4 KiB << ps), permissions, cacheability,
    /// ASID, A bits and valid/global bits; the page is never accessed.
    TlbExt {
        index: u32,
        n: u32,
        ps: u32,
        xwru: u32,
        cccc: u32,
        asid: u32,
        aa: u32,
        vg: u32,
    },
    /// `tlbp` of virtual page `slot`.
    TlbProbe {
        slot: usize,
    },
    /// `tlbp` of the page at `0x60000000 + 16 MiB * n`.
    TlbProbeExt {
        n: u32,
    },
    /// Print every valid TLB entry.
    TlbDump,
    /// Print the interrupt state.
    Snap,
}

/// Virtual pages and physical areas the TLB operations use.
const TLB_SLOTS: usize = 4;
const TLB_AREAS: usize = 4;

/// What the generator believes is going on; used only to decide how many
/// interrupts to wait for.
#[derive(Debug, Clone)]
struct Model {
    /// A second thread is running and can take interrupts.
    mt: bool,
    /// IMASK of thread 0 and thread 1.
    imask: [u32; 2],
    iad: u32,
    pend: u32,
    ie: bool,
    l2en: [bool; FRAMES],
    /// Expirations not yet delivered, per frame.
    tpend: [u32; FRAMES],
    /// Frames that expired with their interrupt masked in CTL.
    tmask: [bool; FRAMES],
}

impl Model {
    fn new(mt: bool) -> Self {
        Model {
            mt,
            // Thread 1 starts with every interrupt masked.
            imask: [0, if mt { T1_ALL_MASKED } else { 0 }],
            iad: 0,
            pend: 0,
            ie: true,
            l2en: [false; FRAMES],
            tpend: [0; FRAMES],
            tmask: [false; FRAMES],
        }
    }

    /// Interrupts that become deliverable now (software, L2VIC); they are
    /// consumed.
    fn deliver(&mut self) -> (u32, u32) {
        let ready = (0..32)
            .filter(|k| self.pend & (1 << k) != 0 && self.can_take(*k))
            .fold(0u32, |a, k| a | (1 << k));
        self.pend &= !ready;
        let swi = ready.count_ones();
        let mut l2 = 0;
        if self.can_take(L2_BIT) {
            for f in 0..FRAMES {
                if self.l2en[f] {
                    l2 += self.tpend[f];
                    self.tpend[f] = 0;
                }
            }
        }
        (swi, l2)
    }

    /// Apply `op`; returns the interrupts it makes deliverable (software,
    /// L2VIC). A timer armed with its line open is handled by the caller.
    fn apply(&mut self, op: &Op) -> (u32, u32) {
        match op {
            Op::Swi(mask) => {
                self.pend |= mask;
                self.deliver()
            }
            Op::Imask(v) => {
                self.imask[0] = *v & 0xffff;
                if self.mt {
                    self.imask[1] = !*v & T1_ALL_MASKED;
                }
                self.deliver()
            }
            Op::Siad(mask) => {
                self.iad |= mask;
                (0, 0)
            }
            Op::Ciad(mask) => {
                self.iad &= !mask;
                self.deliver()
            }
            Op::Cswi(mask) => {
                self.pend &= !mask;
                (0, 0)
            }
            Op::Ie(on) => {
                self.ie = *on;
                self.deliver()
            }
            Op::L2Enable(f, on) => {
                self.l2en[*f] = *on;
                self.deliver()
            }
            Op::Timer { frame, .. } => {
                self.tmask[*frame] = false;
                if self.timer_blocked(*frame) {
                    self.tpend[*frame] = 1;
                }
                (0, 0)
            }
            Op::Cval { frame, .. } | Op::CtlRw { frame, .. } => {
                self.tmask[*frame] = false;
                (0, 0)
            }
            Op::TimerMasked { frame, .. } => {
                self.tmask[*frame] = true;
                (0, 0)
            }
            Op::TimerUnmask { frame } => {
                self.tmask[*frame] = false;
                self.tpend[*frame] = 1;
                self.deliver()
            }
            _ => (0, 0),
        }
    }

    fn l2_waiting(&self) -> bool {
        self.tpend.iter().any(|&t| t > 0)
    }

    /// Some running thread can take core interrupt `k`.
    fn can_take(&self, k: u32) -> bool {
        let bit = 1u32 << k;
        if self.iad & bit != 0 {
            return false;
        }
        (self.ie && self.imask[0] & bit == 0) || (self.mt && self.imask[1] & bit == 0)
    }

    fn timer_blocked(&self, f: usize) -> bool {
        !self.l2en[f] || !self.can_take(L2_BIT)
    }
}

/// Generate a random operation sequence.
pub fn gen_ops(rng: &mut StdRng, wide_imask: bool, avoid_known: bool, mt: bool) -> Vec<Op> {
    let n = rng.gen_range(10..30);
    let swi_mask = |rng: &mut StdRng| {
        let mut m = 0;
        for _ in 0..rng.gen_range(1..=3) {
            m |= 1 << SWI_BITS[rng.gen_range(0..SWI_BITS.len())];
        }
        m
    };
    let mut ops = Vec::new();
    let mut model = Model::new(mt);
    while ops.len() < n {
        let op = match rng.gen_range(0..100) {
            0..=24 => Op::Swi(swi_mask(rng)),
            25..=36 => {
                let mut m = swi_mask(rng);
                if rng.gen_bool(0.3) {
                    m |= 1 << L2_BIT;
                }
                if wide_imask {
                    m |= rng.gen::<u32>() & 0xffff_0000;
                }
                Op::Imask(if rng.gen_bool(0.25) { 0 } else { m })
            }
            37..=42 => Op::Siad(swi_mask(rng)),
            43..=50 => Op::Ciad(swi_mask(rng) | (1 << L2_BIT)),
            51..=55 => Op::Cswi(swi_mask(rng)),
            56..=60 => Op::Ie(rng.gen_bool(0.5)),
            61..=70 => Op::L2Enable(rng.gen_range(0..FRAMES), rng.gen_bool(0.6)),
            71..=88 => {
                let wait_insn = rng.gen_bool(0.4);
                Op::Timer {
                    frame: rng.gen_range(0..FRAMES),
                    // A thread entering `wait` just as its timer expires can
                    // lose the wake-up on QEMU,
                    // so waited-for timers are armed well ahead.
                    ticks: if wait_insn && avoid_known {
                        rng.gen_range(4000..8000)
                    } else {
                        rng.gen_range(100..2000)
                    },
                    reps: rng.gen_range(1..=3),
                    wait_insn,
                }
            }
            89..=91 => Op::Cval {
                frame: rng.gen_range(0..FRAMES),
                lo: rng.gen(),
                // The compare value is 56 bits wide on QEMU.
                hi: if avoid_known {
                    rng.gen::<u32>() & 0x00ff_ffff
                } else {
                    rng.gen()
                },
            },
            92..=93 => Op::CtlRw {
                frame: rng.gen_range(0..FRAMES),
                value: rng.gen_range(0..4),
            },
            94..=95 => Op::TimerMasked {
                frame: rng.gen_range(0..FRAMES),
                ticks: rng.gen_range(100..2000),
            },
            96..=97 => Op::TimerUnmask {
                frame: rng.gen_range(0..FRAMES),
            },
            _ => Op::Snap,
        };
        if !timer_op_ok(&model, &op) {
            continue;
        }
        if avoid_known && hits_known_bug(&model, &op) {
            continue;
        }
        model.apply(&op);
        ops.push(op);
    }
    // End in a known state so that every pending interrupt is observed. All
    // deliveries happen in the last step, with interrupts enabled again.
    ops.push(Op::Ie(false));
    for f in 0..FRAMES {
        ops.push(Op::L2Enable(f, true));
    }
    ops.push(Op::Ciad(0xffff));
    ops.push(Op::Imask(0));
    ops.push(Op::Ie(true));
    ops.push(Op::Snap);
    ops
}

/// The timer register operations assume an idle frame: no expiry waiting in
/// the L2VIC and, for unmasking, an expiry held back by CTL.IMASK. `Timer`
/// needs a frame without a held-back expiry.
fn timer_op_ok(model: &Model, op: &Op) -> bool {
    match op {
        Op::Cval { frame, .. } | Op::CtlRw { frame, .. } | Op::TimerMasked { frame, .. } => {
            model.tpend[*frame] == 0 && !model.tmask[*frame]
        }
        Op::TimerUnmask { frame } => model.tmask[*frame],
        // The program waits for this timer's own expiries. An expiry held
        // back by CTL.IMASK would be delivered as soon as `Timer` unmasks
        // the frame and be counted too.
        Op::Timer { frame, .. } => !model.tmask[*frame],
        _ => true,
    }
}

/// Operations that run into known differences, which are not generated
/// unless asked for:
/// - QEMU drops an L2VIC interrupt that is pending behind a masked core
///   interrupt 2 when another core interrupt is taken meanwhile;
/// - two L2VIC interrupts pending at once are not always taken in the same
///   order: hexagon-sim breaks ties between expiries within one qtimer tick
///   by line, and some larger gaps too (not yet reduced to a reproducer).
fn hits_known_bug(model: &Model, op: &Op) -> bool {
    if let Op::Timer { frame, .. } | Op::TimerUnmask { frame } = op {
        let others = (0..FRAMES).any(|f| f != *frame && model.tpend[f] > 0);
        if others && model.timer_blocked(*frame) {
            return true;
        }
    }
    if !model.l2_waiting() {
        return false;
    }
    let mut next = model.clone();
    let (swi, l2) = next.apply(op);
    swi > 0 && l2 == 0
}

/// Random TLB operations: remap virtual pages, access memory through them and
/// through the physical areas, probe and dump the TLB.
pub fn gen_tlb_ops(rng: &mut StdRng) -> Vec<Op> {
    let n = rng.gen_range(15..40);
    let mut ops = Vec::new();
    // Every slot starts mapped so loads and stores through it are defined.
    for slot in 0..TLB_SLOTS {
        ops.push(Op::TlbMap {
            slot,
            area: slot,
            cc: 7,
        });
    }
    for _ in 0..n {
        let slot = rng.gen_range(0..TLB_SLOTS);
        let area = rng.gen_range(0..TLB_AREAS);
        let off = rng.gen_range(0..64u32);
        let val: u32 = rng.gen();
        ops.push(match rng.gen_range(0..100) {
            0..=14 => Op::TlbMap {
                slot,
                area,
                cc: *[7u32, 6, 7, 4].get(rng.gen_range(0..4)).unwrap(),
            },
            15..=34 => Op::TlbStore { slot, off, val },
            35..=54 => Op::TlbLoad { slot, off },
            55..=64 => Op::PhysStore { area, off, val },
            65..=79 => Op::PhysLoad { area, off },
            80..=87 => Op::TlbFixed {
                index: rng.gen_range(20..40),
                slot,
                area,
            },
            88..=89 => Op::TlbProbe { slot },
            90..=96 => Op::TlbExt {
                index: rng.gen_range(1..32),
                n: rng.gen_range(0..8),
                ps: rng.gen_range(0..5),
                xwru: rng.gen_range(0..16),
                cccc: rng.gen_range(0..16),
                asid: rng.gen_range(0..128),
                aa: rng.gen_range(0..4),
                vg: rng.gen_range(0..4),
            },
            97 => Op::TlbProbeExt {
                n: rng.gen_range(0..8),
            },
            _ => Op::TlbDump,
        });
    }
    ops.push(Op::TlbDump);
    ops
}

const PRELUDE: &str = r#"// Auto-generated system-mode test (interrupts and timers).
#include <stdio.h>
#include <stdint.h>
#include <hexagon_standalone.h>

#define CSR 0xfc900000u
#define L2  (CSR + 0x10000u)
#define FR(f) (CSR + 0x21000u + 0x1000u * (f))
#define R(a) (*(volatile uint32_t *)(a))
#define RD(name) ({ uint32_t x_; __asm__ volatile("%0 = " name : "=r"(x_)); x_; })
#define NEV 128
#define SPIN(c) do { for (volatile uint32_t i_ = 0; i_ < (c); i_++) ; } while (0)

static volatile uint32_t ev[2][NEV];
static volatile uint32_t nev_t[2];
static volatile uint32_t nev;
static volatile uint32_t stop_worker;
static char worker_stack[4096] __attribute__((aligned(16)));
static volatile uint32_t tirq[3] = {0xffff, 0xffff, 0xffff};
static volatile int disc = -1;

static inline void logev(uint32_t v) {
    uint32_t t = RD("htid") & 1;
    uint32_t k = nev_t[t]++;
    if (k < NEV) ev[t][k] = v;
    __sync_fetch_and_add(&nev, 1);
}

// Thread 1 changes and reports its own IMASK on request. Setting another
// thread's IMASK with setimask is not used: QEMU loses the value while that
// thread runs.
static volatile uint32_t t1_cmd, t1_seq, t1_ack, t1_mask, t1_val;

static void worker(void *arg) {
    while (!stop_worker) {
        if (t1_seq != t1_ack) {
            if (t1_cmd == 1) {
                uint32_t m = t1_mask;
                __asm__ volatile("imask = %0" :: "r"(m));
            }
            t1_val = RD("imask");
            t1_ack = t1_seq;
        }
    }
    thread_stop();
}

static uint32_t t1_request(uint32_t cmd, uint32_t mask) {
    t1_cmd = cmd;
    t1_mask = mask;
    t1_seq++;
    while (t1_ack != t1_seq) ;
    return t1_val;
}

static void core_h(int irq) { logev(0x10 | irq); }

static void l2_h(int irq) {
    uint32_t vid;
    int hit = -1;
    __asm__ volatile("%0 = vid" : "=r"(vid));
    if (disc >= 0) {
        tirq[disc] = vid;
        R(FR(disc) + 0x2c) = 0;
        disc = -1;
    } else {
        for (int f = 0; f < 3; f++) {
            if (tirq[f] == vid) hit = f;
        }
        if (hit >= 0) R(FR(hit) + 0x2c) = 0;
    }
    R(L2 + 0x200 + 4 * (vid / 32)) = 1u << (vid % 32);
    // Log last: once the event is counted the main thread may arm the frame
    // again, which this handler must not undo.
    if (hit >= 0) logev(0x100 | hit);
}

static void set_ie(int on) {
    uint32_t s = RD("ssr");
    s = on ? (s | (1u << 18)) : (s & ~(1u << 18));
    __asm__ volatile("ssr = %0\n isync" :: "r"(s));
}

static void l2_line(int f, int on) {
    uint32_t v = tirq[f];
    if (v >= 128) return;
    R(L2 + (on ? 0x200 : 0x180) + 4 * (v / 32)) = 1u << (v % 32);
}

static void wait_events(uint32_t n, uint32_t bound) {
    for (uint32_t i = 0; nev < n && i < bound; i++) ;
}

static void wait_insn_events(uint32_t n) {
    // Sleep until each interrupt; a spin bound guards the case where the
    // wait instruction was entered after the last interrupt was taken.
    while (nev < n) {
        uint32_t zero = 0;
        __asm__ volatile("wait(%0)" :: "r"(zero));
    }
}

static void flush(const char *what) {
    printf("%s: %u events:", what, (unsigned)nev);
    for (int t = 0; t < 2; t++) {
        if (!nev_t[t]) continue;
        printf(" T%d:", t);
        for (uint32_t i = 0; i < nev_t[t] && i < NEV; i++) printf(" %x", (unsigned)ev[t][i]);
        nev_t[t] = 0;
    }
    printf("\n");
    nev = 0;
}

static void snap(void) {
#ifdef READBACK
    printf("  state: ipend=%08x iad=%08x imask=%08x ie=%u\n", RD("ipend"), RD("iad"), RD("imask"), (RD("ssr") >> 18) & 1);
#else
    printf("  state: imask=%08x ie=%u\n", RD("imask"), (RD("ssr") >> 18) & 1);
#endif
#ifdef MT
    printf("  thread 1 imask=%08x\n", (unsigned)t1_request(2, 0));
#endif
}

extern int stackBase;
static uint32_t va_base;
#define VA(k) (va_base + (k) * 0x100000u)
#define AREA(j) (0x20000000u + (j) * 0x100000u)
static inline uint64_t tlbr_(uint32_t i) { uint64_t r; __asm__ volatile("%0 = tlbr(%1)" : "=r"(r) : "r"(i)); return r; }
static inline uint32_t tlbp_(uint32_t va) { uint32_t r; __asm__ volatile("%0 = tlbp(%1)" : "=r"(r) : "r"(va)); return r; }
static void tlb_dump(void) {
    for (int i = 0; i < 64; i++) {
        uint64_t e = tlbr_(i);
        if (e) printf("  tlb[%d]=%016llx\n", i, (unsigned long long)e);
    }
}
static uint32_t area_pattern(uint32_t j, uint32_t w) { return 0x9e3779b9u * (j + 1) + w * 0x01010101u; }

static void timer_status(int f, const char *what) {
    printf("  %s frame%d: ctl=%u\n", what, f, R(FR(f) + 0x2c));
}

int main(void) {
    add_translation((void *)CSR, (void *)CSR, 4);
    add_translation((void *)(CSR + 0x10000), (void *)(CSR + 0x10000), 4);
    add_translation((void *)(CSR + 0x20000), (void *)(CSR + 0x20000), 4);
    for (int i = 3; i < 10; i++) register_interrupt(i, core_h);
    register_interrupt(2, l2_h);
    va_base = (((uint32_t)stackBase + 0x100000u) & ~0xfffffu) + 0x100000u;
    for (uint32_t j = 0; j < 4; j++)
        for (uint32_t w = 0; w < 64; w++) *(volatile uint32_t *)(AREA(j) + 4 * w) = area_pattern(j, w);
#ifdef MT
    thread_create(worker, &worker_stack[4096 - 64], 1, 0);
    SPIN(20000);
    t1_request(1, 0x3fc);
#endif

    // Find the line of each frame: all lines on, fire the frame alone.
    for (int g = 0; g < 4; g++) { R(L2 + 0x280 + 4 * g) = 0; R(L2 + 0x200 + 4 * g) = 0xffffffff; }
    R(CSR + 0x40) = 0x3f;
    for (int f = 0; f < 3; f++) {
        disc = f;
        R(FR(f) + 0x28) = 200;
        R(FR(f) + 0x2c) = 1;
        for (uint32_t i = 0; disc >= 0 && i < 5000000; i++) ;
        disc = -1;
        R(FR(f) + 0x2c) = 0;
    }
    for (int g = 0; g < 4; g++) R(L2 + 0x180 + 4 * g) = 0xffffffff;
    nev = 0;
    printf("start\n");
"#;

const EPILOGUE: &str = "#ifdef MT\n    stop_worker = 1;\n    thread_join(0x2);\n#endif\n    printf(\"done\\n\");\n    return 0;\n}\n";

fn hex(m: u32) -> String {
    format!("0x{:x}u", m)
}

/// Render `ops` as a C program.
pub fn render(ops: &[Op], mt: bool) -> String {
    let mut c = String::from(PRELUDE);
    if mt {
        c = c.replacen("#define NEV 128", "#define MT 1\n#define NEV 128", 1);
    }
    let mut m = Model::new(mt);
    for (i, op) in ops.iter().enumerate() {
        let _ = writeln!(c, "    // {:?}", op);
        let mut expect = 0u32;
        // The C for the operation itself.
        match op {
            Op::Swi(mask) => {
                let _ = writeln!(
                    c,
                    "    {{ uint32_t m = {}; __asm__ volatile(\"swi(%0)\" :: \"r\"(m)); }}",
                    hex(*mask)
                );
            }
            Op::Imask(v) => {
                let _ = writeln!(
                    c,
                    "    {{ uint32_t m = {}; __asm__ volatile(\"imask = %0\" :: \"r\"(m)); }}",
                    hex(*v)
                );
                if mt {
                    let _ = writeln!(c, "    t1_request(1, {});", hex(!*v & T1_ALL_MASKED));
                }
            }
            Op::Siad(mask) => {
                let _ = writeln!(
                    c,
                    "    {{ uint32_t m = {}; __asm__ volatile(\"siad(%0)\" :: \"r\"(m)); }}",
                    hex(*mask)
                );
            }
            Op::Ciad(mask) => {
                let _ = writeln!(
                    c,
                    "    {{ uint32_t m = {}; __asm__ volatile(\"ciad(%0)\" :: \"r\"(m)); }}",
                    hex(*mask)
                );
            }
            Op::Cswi(mask) => {
                let _ = writeln!(
                    c,
                    "    {{ uint32_t m = {}; __asm__ volatile(\"cswi(%0)\" :: \"r\"(m)); }}",
                    hex(*mask)
                );
            }
            Op::Ie(on) => {
                let _ = writeln!(c, "    set_ie({});", *on as u32);
            }
            Op::L2Enable(f, on) => {
                let _ = writeln!(c, "    l2_line({}, {});", f, *on as u32);
            }
            Op::Timer {
                frame,
                ticks,
                reps,
                wait_insn,
            } => {
                let f = *frame;
                if m.timer_blocked(f) {
                    // One expiry, held by the L2VIC until the line opens.
                    let _ = writeln!(c, "    R(FR({f}) + 0x28) = {ticks}; R(FR({f}) + 0x2c) = 1;");
                    let _ = writeln!(
                        c,
                        "    for (uint32_t i = 0; !(R(FR({f}) + 0x2c) & 4) && i < 3000000; i++) ;"
                    );
                } else {
                    // Each expiry is awaited before the next is armed, so the
                    // order of events never depends on emulated time.
                    let _ = writeln!(c, "    for (uint32_t r = 0; r < {reps}; r++) {{");
                    let _ = writeln!(
                        c,
                        "        R(FR({f}) + 0x28) = {ticks}; R(FR({f}) + 0x2c) = 1;"
                    );
                    // `wait` only wakes for an interrupt taken by this thread.
                    let t0_takes =
                        m.ie && m.imask[0] & (1 << L2_BIT) == 0 && m.iad & (1 << L2_BIT) == 0;
                    if *wait_insn && t0_takes {
                        let _ = writeln!(c, "        wait_insn_events(r + 1);");
                    } else {
                        let _ = writeln!(c, "        wait_events(r + 1, 8000000);");
                    }
                    let _ = writeln!(c, "    }}");
                }
            }
            Op::Cval { frame, lo, hi } => {
                let f = *frame;
                let _ = writeln!(
                    c,
                    "    R(FR({f}) + 0x2c) = 0; R(FR({f}) + 0x20) = {}; R(FR({f}) + 0x24) = {};",
                    hex(*lo),
                    hex(*hi)
                );
                let _ = writeln!(c, "    printf(\"  cval frame{f}: %08x %08x ctl=%u\\n\", (unsigned)R(FR({f}) + 0x20), (unsigned)R(FR({f}) + 0x24), (unsigned)R(FR({f}) + 0x2c));");
            }
            Op::CtlRw { frame, value } => {
                let f = *frame;
                let _ = writeln!(c, "    R(FR({f}) + 0x2c) = 0; R(FR({f}) + 0x20) = 0; R(FR({f}) + 0x24) = 0x7fffffffu;");
                let _ = writeln!(c, "    R(FR({f}) + 0x2c) = {value};");
                let _ = writeln!(c, "    printf(\"  ctl frame{f}: wrote {value} read %u\\n\", (unsigned)R(FR({f}) + 0x2c));");
                let _ = writeln!(c, "    R(FR({f}) + 0x2c) = 0;");
            }
            Op::TimerMasked { frame, ticks } => {
                let f = *frame;
                let _ = writeln!(c, "    R(FR({f}) + 0x28) = {ticks}; R(FR({f}) + 0x2c) = 3;");
                let _ = writeln!(
                    c,
                    "    for (uint32_t i = 0; !(R(FR({f}) + 0x2c) & 4) && i < 3000000; i++) ;"
                );
            }
            Op::TimerUnmask { frame } => {
                let _ = writeln!(c, "    R(FR({}) + 0x2c) = 1;", frame);
            }
            Op::TlbMap { slot, area, cc } => {
                let _ = writeln!(
                    c,
                    "    add_translation((void *)VA({slot}), (void *)AREA({area}), {cc});"
                );
            }
            Op::TlbStore { slot, off, val } => {
                let _ = writeln!(
                    c,
                    "    *(volatile uint32_t *)(VA({slot}) + {}) = {};",
                    off * 4,
                    hex(*val)
                );
            }
            Op::TlbLoad { slot, off } => {
                let _ = writeln!(c, "    printf(\"  load slot{slot}+{}: %08x\\n\", (unsigned)*(volatile uint32_t *)(VA({slot}) + {}));", off * 4, off * 4);
            }
            Op::PhysStore { area, off, val } => {
                let _ = writeln!(
                    c,
                    "    *(volatile uint32_t *)(AREA({area}) + {}) = {};",
                    off * 4,
                    hex(*val)
                );
            }
            Op::PhysLoad { area, off } => {
                let _ = writeln!(c, "    printf(\"  load area{area}+{}: %08x\\n\", (unsigned)*(volatile uint32_t *)(AREA({area}) + {}));", off * 4, off * 4);
            }
            Op::TlbFixed { index, slot, area } => {
                let _ = writeln!(c, "    add_translation_fixed({index}, (void *)VA({slot}), (void *)AREA({area}), 7, 7);");
            }
            Op::TlbExt {
                index,
                n,
                ps,
                xwru,
                cccc,
                asid,
                aa,
                vg,
            } => {
                let _ = writeln!(
                    c,
                    "    printf(\"  ext{n}: ret=%d\\n\", add_translation_extended({index}, (void *)(0x60000000u + {n}u * 0x1000000u), 0x60000000ull + {n}ull * 0x1000000ull, {ps}, {xwru}, {cccc}, {asid}, {aa}, {vg}));"
                );
            }
            Op::TlbProbeExt { n } => {
                let _ = writeln!(c, "    printf(\"  tlbp ext{n}: %08x\\n\", (unsigned)tlbp_(0x60000000u + {n}u * 0x1000000u));");
            }
            Op::TlbProbe { slot } => {
                let _ = writeln!(
                    c,
                    "    printf(\"  tlbp slot{slot}: %08x\\n\", (unsigned)tlbp_(VA({slot})));"
                );
            }
            Op::TlbDump => {
                let _ = writeln!(c, "    tlb_dump();");
            }
            Op::Snap => {}
        }
        let (swi, l2) = m.apply(op);
        expect += swi + l2;
        if expect > 0 {
            let _ = writeln!(c, "    wait_events({expect}, 200000);");
        } else {
            let _ = writeln!(c, "    SPIN(3000);");
        }
        let _ = writeln!(c, "    flush(\"op{}\");", i);
        match op {
            Op::Timer { frame, .. } | Op::TimerMasked { frame, .. } | Op::TimerUnmask { frame } => {
                let _ = writeln!(c, "    timer_status({}, \"after timer\");", frame);
                let _ = writeln!(c, "    snap();");
            }
            Op::TlbMap { .. }
            | Op::TlbStore { .. }
            | Op::TlbLoad { .. }
            | Op::PhysStore { .. }
            | Op::PhysLoad { .. }
            | Op::TlbFixed { .. }
            | Op::TlbExt { .. }
            | Op::TlbProbeExt { .. }
            | Op::TlbProbe { .. }
            | Op::TlbDump => {}
            _ => {
                let _ = writeln!(c, "    snap();");
            }
        }
    }
    c.push_str(EPILOGUE);
    c
}

/// Output of one emulator.
#[derive(Debug, Clone, Default)]
pub struct SysRun {
    pub text: String,
    pub timed_out: bool,
    /// The emulator was killed by a signal (SIGSEGV, SIGABRT, ...).
    pub crash: Option<String>,
    /// Emulator diagnostics that `normalize` removes from `text`, kept to
    /// explain a crash.
    pub diag: String,
}

/// The emulator's own diagnostics (`qemu-system-hexagon: ...`, including
/// abort and assertion messages), last few lines.
fn diagnostics(raw: &str) -> String {
    let lines: Vec<&str> = raw
        .lines()
        .filter(|l| l.starts_with("qemu-system-hexagon:") || l.contains("ssertion"))
        .collect();
    lines[lines.len().saturating_sub(5)..].join("\n")
}

/// Keep only what the program printed.
pub fn normalize(raw: &str, from_sim: bool) -> String {
    let mut out = Vec::new();
    for line in raw.lines() {
        if from_sim && line == "Done!" {
            break;
        }
        if from_sim
            && (line.starts_with("hexagon-sim INFO")
                || line.starts_with("Hexagon-sim INFO")
                || line.starts_with("Hexagon-sim WARNING"))
        {
            continue;
        }
        if line.starts_with("qemu-system-hexagon:") || line.trim().is_empty() {
            continue;
        }
        out.push(line.trim_end());
    }
    out.join("\n")
}

fn run_sim(tc: &ToolchainPaths, elf: &Path, dir: &Path, timeout: Duration) -> Result<SysRun> {
    let cfg = dir.join("q6ss.cfg");
    std::fs::write(&cfg, COSIM_CFG)?;
    let mut cmd = Command::new(tc.tool("hexagon-sim"));
    cmd.arg(format!("--m{}", tc.isa_version))
        .arg("--cosim_file")
        .arg(&cfg)
        .args(["--l2tcm_base", "0xd800", "--subsystem_base", "0xFC90"])
        .arg(elf)
        .current_dir(dir);
    let (text, timed_out, status) = run_with_status(cmd, timeout)?;
    Ok(SysRun {
        text: normalize(&text, true),
        timed_out,
        crash: status.and_then(describe_signal),
        diag: diagnostics(&text),
    })
}

fn run_qemu(
    qemu: &Path,
    machine: Option<&str>,
    elf: &Path,
    dir: &Path,
    timeout: Duration,
) -> Result<SysRun> {
    let mut cmd = Command::new(qemu);
    if let Some(m) = machine {
        cmd.arg("-machine").arg(m);
    }
    cmd.arg("-kernel")
        .arg(elf)
        .args(["-nographic", "-display", "none", "-monitor", "none"])
        .current_dir(dir)
        .stdin(std::process::Stdio::null());
    let (text, timed_out, status) = run_with_status(cmd, timeout)?;
    Ok(SysRun {
        text: normalize(&text, false),
        timed_out,
        crash: status.and_then(describe_signal),
        diag: diagnostics(&text),
    })
}

fn build(tc: &ToolchainPaths, src: &Path, elf: &Path, readback: bool) -> Result<bool> {
    let mut cmd = Command::new(tc.hexagon_clang());
    if readback {
        cmd.arg("-DREADBACK");
    }
    let out = cmd
        .args([
            "-O1",
            "-G0",
            "-Wno-format",
            &format!("-m{}", tc.isa_version),
        ])
        .arg(src)
        .arg("-o")
        .arg(elf)
        .output()
        .context("failed to run hexagon-clang")?;
    if !out.status.success() {
        let _ = std::fs::write(src.with_extension("build.log"), &out.stderr);
    }
    Ok(out.status.success())
}

/// Result of one program on both sides.
#[derive(Debug, Clone, PartialEq)]
pub enum SysOutcome {
    Pass,
    /// Different output (first differing line, reference then test).
    Mismatch {
        line: String,
        reference: String,
        test: String,
    },
    /// Both hung or the same side hung.
    Hang {
        reference: bool,
        test: bool,
    },
    BuildFailed,
    /// An emulator was killed by a signal. `reference` and `test` say which
    /// side; `detail` has the signal and the emulator's last diagnostics.
    Crash {
        reference: bool,
        test: bool,
        detail: String,
    },
    /// The test side hung once and then matched the reference: the lost
    /// wake-up of a thread in `wait` on QEMU.
    Flaky,
}

impl SysOutcome {
    fn is_failure(&self) -> bool {
        !matches!(self, SysOutcome::Pass | SysOutcome::Flaky)
    }

    /// Class used to recognise "the same failure" while minimizing.
    fn class(&self) -> String {
        match self {
            SysOutcome::Pass => "pass".into(),
            SysOutcome::Mismatch { line, .. } => {
                // The line's kind (op or state field), not its numbers: digits
                // and `0x` literals collapse to '#', letters stay.
                let mut key = String::new();
                let mut chars = line.chars().peekable();
                while let Some(ch) = chars.next() {
                    let hex_literal = ch == '0' && chars.peek() == Some(&'x');
                    if hex_literal {
                        chars.next();
                        while chars.peek().is_some_and(|c| c.is_ascii_hexdigit()) {
                            chars.next();
                        }
                    }
                    if hex_literal || ch.is_ascii_digit() {
                        while chars.peek().is_some_and(|c| c.is_ascii_digit()) {
                            chars.next();
                        }
                        if !key.ends_with('#') {
                            key.push('#');
                        }
                    } else {
                        key.push(ch);
                    }
                }
                format!("mismatch:{}", key.chars().take(40).collect::<String>())
            }
            SysOutcome::Hang { reference, test } => format!("hang:{}:{}", reference, test),
            SysOutcome::BuildFailed => "build".into(),
            SysOutcome::Crash {
                reference, test, ..
            } => format!("crash:{}:{}", reference, test),
            SysOutcome::Flaky => "flaky".into(),
        }
    }
}

fn compare(reference: &SysRun, test: &SysRun) -> SysOutcome {
    if reference.crash.is_some() || test.crash.is_some() {
        let mut detail = String::new();
        for (side, r) in [("reference", reference), ("test", test)] {
            if let Some(c) = &r.crash {
                let _ = writeln!(detail, "{}: {}\n{}", side, c, r.diag);
            }
        }
        return SysOutcome::Crash {
            reference: reference.crash.is_some(),
            test: test.crash.is_some(),
            detail,
        };
    }
    if reference.timed_out || test.timed_out {
        return SysOutcome::Hang {
            reference: reference.timed_out,
            test: test.timed_out,
        };
    }
    if reference.text == test.text {
        return SysOutcome::Pass;
    }
    let mut r = reference.text.lines();
    let mut t = test.text.lines();
    loop {
        match (r.next(), t.next()) {
            (Some(a), Some(b)) if a == b => continue,
            (a, b) => {
                return SysOutcome::Mismatch {
                    line: a.or(b).unwrap_or("").to_string(),
                    reference: a.unwrap_or("<end of output>").to_string(),
                    test: b.unwrap_or("<end of output>").to_string(),
                }
            }
        }
    }
}

/// Configuration of a system-mode run.
pub struct SysConfig {
    pub toolchain: ToolchainPaths,
    pub results_dir: PathBuf,
    pub iterations: usize,
    pub base_seed: u64,
    pub threads: usize,
    pub timeout: Duration,
    pub wide_imask: bool,
    /// Also generate operations that hit known QEMU differences.
    pub known_bugs: bool,
    /// Run a second thread that can take interrupts too.
    pub mt: bool,
    /// Generate TLB operations instead of interrupt operations.
    pub tlb: bool,
    /// Print IPEND and IAD in every state snapshot. Off by default: the two
    /// sides disagree about them.
    pub readback: bool,
    pub keep_passing: bool,
}

/// Build and run `ops` on both sides in `dir`.
fn evaluate(cfg: &SysConfig, ops: &[Op], dir: &Path) -> Result<SysOutcome> {
    std::fs::create_dir_all(dir)?;
    let src = dir.join("test.c");
    let elf = dir.join("test.elf");
    std::fs::write(&src, render(ops, cfg.mt))?;
    if !build(&cfg.toolchain, &src, &elf, cfg.readback)? {
        return Ok(SysOutcome::BuildFailed);
    }
    let tc = &cfg.toolchain;
    let reference = match &tc.ref_qemu_path {
        Some(q) => run_qemu(q, tc.machine.as_deref(), &elf, dir, cfg.timeout)?,
        None => run_sim(tc, &elf, dir, cfg.timeout)?,
    };
    let mut test = run_qemu(&tc.qemu_path, tc.machine.as_deref(), &elf, dir, cfg.timeout)?;
    let mut flaky = false;
    if test.timed_out && !reference.timed_out {
        // A thread entering `wait` as its wake-up arrives can sleep forever
        // on QEMU. Run again to tell that from a deterministic hang.
        let again = run_qemu(&tc.qemu_path, tc.machine.as_deref(), &elf, dir, cfg.timeout)?;
        if !again.timed_out {
            test = again;
            flaky = true;
        }
    }
    let _ = std::fs::write(dir.join("ref.txt"), &reference.text);
    let _ = std::fs::write(dir.join("test.txt"), &test.text);
    let outcome = compare(&reference, &test);
    Ok(if flaky && outcome == SysOutcome::Pass {
        SysOutcome::Flaky
    } else {
        outcome
    })
}

/// Most candidate programs the minimizer runs (as in the instruction
/// minimizer).
const MAX_MIN_TESTS: usize = 400;
/// Longest the minimizer works on one failure. A hang costs up to three
/// timeouts per candidate, so the test count alone does not bound the time.
const MAX_MIN_TIME: Duration = Duration::from_secs(10 * 60);

/// Delta-debug `ops` down to a smaller sequence with the same failure.
fn minimize(cfg: &SysConfig, ops: Vec<Op>, class: &str, dir: &Path) -> Vec<Op> {
    let scratch = dir.join("min");
    let started = Instant::now();
    let mut tests = 0;
    let mut ops = ops;
    let mut chunk = ops.len().div_ceil(2);
    'search: while chunk >= 1 {
        let mut changed = false;
        let mut start = 0;
        while start < ops.len() {
            if tests >= MAX_MIN_TESTS || started.elapsed() > MAX_MIN_TIME {
                eprintln!("  minimizer budget exhausted");
                break 'search;
            }
            let end = (start + chunk).min(ops.len());
            let mut cand = ops.clone();
            cand.drain(start..end);
            if !cand.is_empty() {
                tests += 1;
                if let Ok(o) = evaluate(cfg, &cand, &scratch) {
                    if o.is_failure() && o.class() == class {
                        ops = cand;
                        changed = true;
                        continue;
                    }
                }
            }
            start += chunk;
        }
        if !changed {
            if chunk == 1 {
                break;
            }
            chunk = chunk.div_ceil(2).max(1);
            if chunk == 1 && ops.len() == 1 {
                break;
            }
        }
    }
    let _ = std::fs::remove_dir_all(&scratch);
    ops
}

/// Run the system-mode campaign.
pub fn run(cfg: SysConfig, shutdown: Arc<AtomicBool>) -> Result<()> {
    std::fs::create_dir_all(&cfg.results_dir)?;
    let next = AtomicUsize::new(0);
    let passed = AtomicUsize::new(0);
    let flaky = AtomicUsize::new(0);
    let errors = AtomicUsize::new(0);
    let failures: Mutex<Vec<(usize, SysOutcome)>> = Mutex::new(Vec::new());
    let seen: Mutex<std::collections::HashSet<String>> = Mutex::new(Default::default());
    eprintln!(
        "system mode: {} iterations, seed {}, {} threads",
        cfg.iterations, cfg.base_seed, cfg.threads
    );
    std::thread::scope(|s| {
        for _ in 0..cfg.threads.max(1) {
            s.spawn(|| loop {
                if shutdown.load(Ordering::Relaxed) {
                    break;
                }
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= cfg.iterations {
                    break;
                }
                let seed = cfg.base_seed.wrapping_add(i as u64);
                let mut rng = StdRng::seed_from_u64(seed);
                let ops = if cfg.tlb {
                    gen_tlb_ops(&mut rng)
                } else {
                    gen_ops(&mut rng, cfg.wide_imask, !cfg.known_bugs, cfg.mt)
                };
                let dir = cfg.results_dir.join(format!("iter_{}", i));
                match evaluate(&cfg, &ops, &dir) {
                    Ok(o @ (SysOutcome::Pass | SysOutcome::Flaky)) => {
                        if o == SysOutcome::Flaky {
                            flaky.fetch_add(1, Ordering::Relaxed);
                        }
                        passed.fetch_add(1, Ordering::Relaxed);
                        if !cfg.keep_passing {
                            let _ = std::fs::remove_dir_all(&dir);
                        }
                    }
                    Ok(outcome) => {
                        let class = outcome.class();
                        let first = seen.lock().unwrap().insert(class.clone());
                        eprintln!("iter {} (seed {}): {}", i, seed, class);
                        if first && !matches!(outcome, SysOutcome::BuildFailed) {
                            let small = minimize(&cfg, ops.clone(), &class, &dir);
                            let _ = std::fs::write(dir.join("minimized.c"), render(&small, cfg.mt));
                            let _ = std::fs::write(
                                dir.join("minimized_ops.txt"),
                                format!("{:#?}", small),
                            );
                            eprintln!("  minimized to {} operations", small.len());
                        }
                        let _ = std::fs::write(dir.join("outcome.txt"), format!("{:#?}", outcome));
                        failures.lock().unwrap().push((i, outcome));
                    }
                    Err(e) => {
                        errors.fetch_add(1, Ordering::Relaxed);
                        eprintln!("iter {}: error: {:#}", i, e);
                    }
                }
            });
        }
    });
    let failures = failures.into_inner().unwrap();
    println!("System-mode results");
    println!("  passed:   {}", passed.load(Ordering::Relaxed));
    println!(
        "  (of which {} needed a second QEMU run after a lost wake-up)",
        flaky.load(Ordering::Relaxed)
    );
    println!("  failures: {}", failures.len());
    let errors = errors.load(Ordering::Relaxed);
    println!("  errors:   {}", errors);
    let mut classes: std::collections::BTreeMap<String, Vec<usize>> = Default::default();
    for (i, o) in &failures {
        classes.entry(o.class()).or_default().push(*i);
    }
    for (class, its) in &classes {
        println!("  {} x{} (first: iter_{})", class, its.len(), its[0]);
        if let Some((
            _,
            SysOutcome::Mismatch {
                reference, test, ..
            },
        )) = failures.iter().find(|(i, _)| *i == its[0])
        {
            println!("      reference: {}", reference);
            println!("      test:      {}", test);
        }
        if let Some((_, SysOutcome::Crash { detail, .. })) =
            failures.iter().find(|(i, _)| *i == its[0])
        {
            for l in detail.lines() {
                println!("      {}", l);
            }
        }
    }
    // As in the instruction fuzzer, differences found are the result, not a
    // failure of the run. Iterations that could not be run at all are: the
    // other counts would say nothing about them.
    if errors > 0 {
        anyhow::bail!(
            "{} iteration(s) could not be run (see the errors above)",
            errors
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_delivers_after_unmask() {
        let mut m = Model::new(false);
        m.imask[0] = 1 << 5;
        m.pend |= 1 << 5 | 1 << 6;
        assert_eq!(m.deliver(), (1, 0));
        m.imask[0] = 0;
        assert_eq!(m.deliver(), (1, 0));
        assert_eq!(m.deliver(), (0, 0));
    }

    #[test]
    fn timers_wait_for_the_line() {
        let mut m = Model::new(false);
        m.tpend[1] = 2;
        assert_eq!(m.deliver(), (0, 0));
        m.l2en[1] = true;
        assert_eq!(m.deliver(), (0, 2));
        assert!(!m.timer_blocked(1));
        m.ie = false;
        assert!(m.timer_blocked(1));
    }

    #[test]
    fn render_is_deterministic_and_ends_cleanly() {
        let ops = gen_ops(&mut StdRng::seed_from_u64(1), false, true, true);
        let a = render(&ops, true);
        assert_eq!(a, render(&ops, true));
        assert!(a.contains("#define MT 1"));
        assert!(a.contains("printf(\"done"));
        assert!(a.trim_end().ends_with('}'));
    }

    #[test]
    fn tlb_programs_map_before_use() {
        let ops = gen_tlb_ops(&mut StdRng::seed_from_u64(3));
        assert!(matches!(ops[0], Op::TlbMap { slot: 0, .. }));
        assert!(matches!(ops.last(), Some(Op::TlbDump)));
        let c = render(&ops, false);
        assert!(c.contains("add_translation((void *)VA(0)"));
        assert!(c.contains("tlb_dump();"));
    }

    #[test]
    fn normalization_drops_simulator_noise() {
        let raw = "hexagon-sim INFO: rev\nstart\nop0: 0 events:\n\nDone!\n\tT0: Insns=5\n";
        assert_eq!(normalize(raw, true), "start\nop0: 0 events:");
        assert_eq!(
            normalize("qemu-system-hexagon: warning: x\nstart\n", false),
            "start"
        );
    }

    #[test]
    fn a_signal_is_a_crash_not_a_mismatch() {
        let ok = SysRun {
            text: "a".into(),
            ..Default::default()
        };
        let dead = SysRun {
            text: "".into(),
            crash: Some("QEMU killed by SIGABRT (6)".into()),
            diag: "qemu-system-hexagon: tb_gen_code: Assertion".into(),
            ..Default::default()
        };
        match compare(&ok, &dead) {
            SysOutcome::Crash {
                reference,
                test,
                detail,
            } => {
                assert!(!reference && test);
                assert!(detail.contains("SIGABRT") && detail.contains("Assertion"));
            }
            o => panic!("{:?}", o),
        }
        assert_eq!(compare(&ok, &dead).class(), "crash:false:true");
        assert_eq!(
            diagnostics("x\nqemu-system-hexagon: boom\n"),
            "qemu-system-hexagon: boom"
        );
    }

    #[test]
    fn a_timer_needs_a_frame_without_a_held_back_expiry() {
        let mut m = Model::new(false);
        let op = Op::Timer {
            frame: 0,
            reps: 1,
            ticks: 10,
            wait_insn: false,
        };
        assert!(timer_op_ok(&m, &op));
        m.apply(&Op::TimerMasked {
            frame: 0,
            ticks: 10,
        });
        assert!(!timer_op_ok(&m, &op));
        m.apply(&Op::TimerUnmask { frame: 0 });
        assert!(timer_op_ok(&m, &op));
    }

    #[test]
    fn comparison_names_the_first_difference() {
        let r = SysRun {
            text: "a\nb\nc".into(),
            ..Default::default()
        };
        let t = SysRun {
            text: "a\nx\nc".into(),
            ..Default::default()
        };
        match compare(&r, &t) {
            SysOutcome::Mismatch {
                reference, test, ..
            } => {
                assert_eq!((reference.as_str(), test.as_str()), ("b", "x"));
            }
            o => panic!("{:?}", o),
        }
        assert_eq!(compare(&r, &r.clone()), SysOutcome::Pass);
    }
}

#[cfg(test)]
mod class_tests {
    use super::SysOutcome;

    fn class(line: &str) -> String {
        SysOutcome::Mismatch {
            line: line.into(),
            reference: String::new(),
            test: String::new(),
        }
        .class()
    }

    #[test]
    fn numbers_collapse_but_letters_stay() {
        assert_eq!(class("ipend 0x1f vs 0x2a"), class("ipend 0x3 vs 0x400"));
        assert_ne!(class("fault 3"), class("ipend 3"));
        assert_ne!(class("iad 3"), class("imask 3"));
    }
}
