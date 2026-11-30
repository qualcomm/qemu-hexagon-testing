// Copyright (c) Qualcomm Technologies, Inc. and/or its subsidiaries.
// SPDX-License-Identifier: BSD-3-Clause-Clear

//! Performance counter tests for Hexagon v85.
//!
//! Tests PCYCLE, PCYCLELO/HI, UPCYCLE, enable/disable via SYSCFG, and the
//! v85 PMU: the event counters PMUCNT0-7, PMUEVTCFG/1, PMUCFG and PMUSTID0/1,
//! and the GPMUCNT and UPMUCNT aliases of the counters.
//!
//! This test is for v85 only, and fails on any other core, as the PMU differs
//! from one core to another.  Run it on a v85 machine:
//!
//! ```text
//! QEMU_MACHINE=V85QA_1 ./run_tests.sh --qemu test_pmu
//! SIM_ARCH=85 ./run_tests.sh test_pmu
//! ```
//!
//! hexagon-sim only counts events with `--timing`, which run_tests.sh passes.
//!
//! The PMU tests only check that a counter that is counting an event
//! advances, and by at least as much as the work that was done must have
//! caused, so that they hold on an implementation that counts more than the
//! minimum, as a functional model or hardware does.  Counters 4-7 count only
//! some of the events, which are not the ones tested here, so they are only
//! tested for register access.

#![no_std]
#![no_main]
#![feature(asm_experimental_arch)]

use core::arch::asm;
use core::sync::atomic::{AtomicU32, Ordering};
use hexagon_arch_tests::*;

/// PCYCLE should increment: read, execute NOPs, read again, verify increased.
fn test_pcycle_incrementing() {
    let before = read_pcycle();
    busy_loop(100);
    let after = read_pcycle();
    check!(after > before);
}

/// PCYCLELO/PCYCLEHI: read individual halves and verify consistency.
fn test_pcycle_hilo() {
    let lo = read_pcyclelo();
    let hi = read_pcyclehi();
    // hi:lo should form a plausible counter value (non-zero since we've been running)
    let combined = ((hi as u64) << 32) | (lo as u64);
    check!(combined > 0);
}

/// PCYCLE enable/disable: clear SYSCFG bit 6, verify counter stops, re-enable.
fn test_pcycle_enable_disable() {
    // Disable pcycle
    let syscfg = read_syscfg();
    write_syscfg(syscfg & !SYSCFG_PCYCLE_EN);

    let before = read_pcycle();
    busy_loop(100);
    let after = read_pcycle();
    // Counter should NOT have advanced (or advanced very little)
    check!(after == before);

    // Re-enable
    write_syscfg(syscfg | SYSCFG_PCYCLE_EN);

    // Verify it's incrementing again
    let before2 = read_pcycle();
    busy_loop(100);
    let after2 = read_pcycle();
    check!(after2 > before2);
}

/// UPCYCLE: when SSR.CE=1, upcycle should be accessible and non-zero.
fn test_upcycle() {
    // Set CE bit to enable user pcycle access
    let ssr = read_ssr();
    write_ssr(ssr | SSR_CE);

    let upc = read_upcycle();
    // upcycle should be non-zero since pcycle is running
    check!(upc > 0);

    // Restore SSR
    write_ssr(ssr);
}

/// PCYCLE monotonicity: multiple reads should always increase.
fn test_pcycle_monotonic() {
    let a = read_pcycle();
    busy_loop(10);
    let b = read_pcycle();
    busy_loop(10);
    let c = read_pcycle();
    check!(b > a);
    check!(c > b);
}

/// PCYCLE 64-bit consistency: hi:lo from read_pcycle should match
/// individual reads (approximately, allowing for time between reads).
fn test_pcycle_64bit_consistency() {
    let combined = read_pcycle();
    let lo = read_pcyclelo();
    let hi = read_pcyclehi();

    // The combined value was read earlier, so lo/hi should be >= combined parts.
    // Just verify they're all non-zero and plausible
    let combined_lo = combined as u32;
    let combined_hi = (combined >> 32) as u32;

    // hi should match (counter shouldn't overflow 32-bit in a few instructions)
    check32!(hi, combined_hi);
    // lo should be >= combined_lo (it was read later)
    check!(lo >= combined_lo);
}

/// SYSCFG.PCYCLE_EN readback: verify the bit is set after enable.
fn test_pcycle_syscfg_bit() {
    let syscfg = read_syscfg();
    check!(syscfg & SYSCFG_PCYCLE_EN != 0);
}

// ---------------------------------------------------------------------------
// PMU registers
// ---------------------------------------------------------------------------

/// SYSCFG.PM: enables the PMU.
const SYSCFG_PM: u32 = 1 << 9;

/// v85 has PMUCNT0-7.
const NUM_PMU_CTRS: usize = 8;

/// REV[7:0] of a v85 core.
const ISA_V85: u32 = 0x85;

// Event numbers, from the PMU events reference.
const EV_NONE: u32 = 0x000;
const EV_COMMITTED_PKT_ANY: u32 = 0x003;
const EV_COMMITTED_LD: u32 = 0x030;
const EV_COMMITTED_ST: u32 = 0x031;
const EV_COMMITTED_MEMOP: u32 = 0x032;
const EV_HVX_PKT_THREAD: u32 = 0x112;
const EV_HVXPIPE_ALU: u32 = 0x128;

/// Read a system register by name.
macro_rules! read_sreg {
    ($name:literal) => {{
        let val: u32;
        unsafe {
            asm!(concat!("{0} = ", $name), out(reg) val,
                 options(nomem, nostack));
        }
        val
    }};
}

/// Write a system register by name.
macro_rules! write_sreg {
    ($name:literal, $val:expr) => {{
        let val: u32 = $val;
        unsafe {
            asm!(concat!($name, " = {0}"), in(reg) val, options(nostack));
        }
    }};
}

/// PMUCNT0-7.  The registers are not in the order of the counters: 4-7 come
/// first.
fn read_pmucnt(i: usize) -> u32 {
    match i {
        0 => read_sreg!("s48"),
        1 => read_sreg!("s49"),
        2 => read_sreg!("s50"),
        3 => read_sreg!("s51"),
        4 => read_sreg!("s44"),
        5 => read_sreg!("s45"),
        6 => read_sreg!("s46"),
        7 => read_sreg!("s47"),
        _ => panic!(),
    }
}

fn write_pmucnt(i: usize, val: u32) {
    match i {
        0 => write_sreg!("s48", val),
        1 => write_sreg!("s49", val),
        2 => write_sreg!("s50", val),
        3 => write_sreg!("s51", val),
        4 => write_sreg!("s44", val),
        5 => write_sreg!("s45", val),
        6 => write_sreg!("s46", val),
        7 => write_sreg!("s47", val),
        _ => panic!(),
    }
}

/// PMUEVTCFG and PMUEVTCFG1: one byte per counter, 4 counters per register.
fn read_pmuevtcfg(n: usize) -> u32 {
    match n {
        0 => read_sreg!("s52"),
        1 => read_sreg!("s54"),
        _ => panic!(),
    }
}

fn write_pmuevtcfg(n: usize, val: u32) {
    match n {
        0 => write_sreg!("s52", val),
        1 => write_sreg!("s54", val),
        _ => panic!(),
    }
}

fn read_pmucfg() -> u32 {
    read_sreg!("s58")
}

fn write_pmucfg(val: u32) {
    write_sreg!("s58", val)
}

/// Where PMUCFG holds the upper 2 bits of counter `i`'s 10-bit event.
fn pmucfg_msb_shift(i: usize) -> u32 {
    2 * i as u32
}

/// Make counter `i` count `event`.
fn pmu_select(i: usize, event: u32) {
    let reg = i / 4;
    let shift = 8 * (i % 4) as u32;
    let evtcfg = read_pmuevtcfg(reg) & !(0xff << shift);
    write_pmuevtcfg(reg, evtcfg | ((event & 0xff) << shift));

    let msb = pmucfg_msb_shift(i);
    let cfg = read_pmucfg() & !(0x3 << msb);
    write_pmucfg(cfg | (((event >> 8) & 0x3) << msb));
}

/// Stop all of the counters from counting, and clear them.
fn pmu_clear() {
    for n in 0..NUM_PMU_CTRS / 4 {
        write_pmuevtcfg(n, 0);
    }
    write_pmucfg(0);
    for i in 0..NUM_PMU_CTRS {
        write_pmucnt(i, 0);
    }
}

/// Run `f` with the PMU enabled, and restore SYSCFG, the counters' selection
/// and SSR.PE afterwards.
fn with_pmu(f: fn()) {
    let syscfg = read_syscfg();
    let ssr = read_ssr();

    // Clear the counters while the PMU is disabled, and then enable it
    write_syscfg(syscfg & !SYSCFG_PM);
    pmu_clear();
    write_syscfg(syscfg | SYSCFG_PM);
    write_ssr(ssr | SSR_PE);
    f();
    pmu_clear();
    write_ssr(ssr);
    write_syscfg(syscfg);
}

// ---------------------------------------------------------------------------
// Work for the counters to count
// ---------------------------------------------------------------------------

static mut PMU_SCRATCH: u32 = 0;

/// At least `n` packets: one per iteration.
fn do_packets(n: u32) {
    let mut x = 0u32;
    for i in 0..core::hint::black_box(n) {
        x = core::hint::black_box(x.wrapping_add(i));
    }
    core::hint::black_box(x);
}

/// At least `n` loads.
fn do_loads(n: u32) {
    let mut sum = 0u32;
    for _ in 0..core::hint::black_box(n) {
        sum = sum.wrapping_add(unsafe {
            core::ptr::read_volatile(core::ptr::addr_of!(PMU_SCRATCH))
        });
    }
    core::hint::black_box(sum);
}

/// At least `n` stores.
fn do_stores(n: u32) {
    for i in 0..core::hint::black_box(n) {
        unsafe {
            core::ptr::write_volatile(core::ptr::addr_of_mut!(PMU_SCRATCH), i);
        }
    }
}

/// `n` memops, `memw(Rs+#0) += #1`.
fn do_memops(n: u32) {
    let addr = core::ptr::addr_of_mut!(PMU_SCRATCH);
    for _ in 0..core::hint::black_box(n) {
        unsafe {
            asm!("memw({0} + #0) += #1", in(reg) addr, options(nostack));
        }
    }
}

/// HVX instructions, with an ALU op in every packet.  HVX is enabled only
/// while they run.
fn do_hvx_alu(n: u32) {
    let ssr = read_ssr();

    for _ in 0..core::hint::black_box(n) {
        unsafe {
            asm!(
                "ssr = {on}",
                "isync",
                "v1.w = vadd(v2.w, v3.w)",
                "ssr = {off}",
                "isync",
                on = in(reg) ssr | SSR_XE,
                off = in(reg) ssr & !SSR_XE,
                out("v1") _,
                options(nostack),
            );
        }
    }
}

const WORK: u32 = 200;

/// Straight-line packets, so that the counter is read again in the same
/// translation block of a model that translates, without a branch to end it.
const STRAIGHT_LINE: u32 = 32;

/// Read a counter, execute `STRAIGHT_LINE` packets without any branch, and
/// read it again.  The reads must see the packets in between.
#[inline(always)]
fn straight_line_delta(read: fn() -> u32) -> u32 {
    let before = read();
    unsafe {
        asm!(
            "nop", "nop", "nop", "nop", "nop", "nop", "nop", "nop",
            "nop", "nop", "nop", "nop", "nop", "nop", "nop", "nop",
            "nop", "nop", "nop", "nop", "nop", "nop", "nop", "nop",
            "nop", "nop", "nop", "nop", "nop", "nop", "nop", "nop",
            options(nomem, nostack),
        );
    }
    read().wrapping_sub(before)
}

// ---------------------------------------------------------------------------
// PMU tests: register access
// ---------------------------------------------------------------------------

/// The counters are read/write whether or not the PMU is enabled.
fn test_pmucnt_readwrite() {
    let syscfg = read_syscfg();

    write_syscfg(syscfg & !SYSCFG_PM);
    pmu_clear();
    for i in 0..NUM_PMU_CTRS {
        write_pmucnt(i, 0x1000 + i as u32);
    }
    // Each counter is its own register
    for i in 0..NUM_PMU_CTRS {
        check32!(read_pmucnt(i), 0x1000 + i as u32);
    }
    pmu_clear();
    write_syscfg(syscfg);
}

/// PMUEVTCFG/1/2 hold one event byte per counter.
fn test_pmuevtcfg_readback() {
    pmu_clear();
    for n in 0..NUM_PMU_CTRS / 4 {
        write_pmuevtcfg(n, 0x04_03_02_01);
        check32!(read_pmuevtcfg(n), 0x04_03_02_01);
        write_pmuevtcfg(n, 0);
    }
    pmu_clear();
}

/// Events above 255 take their top two bits from PMUCFG.
fn test_pmucfg_msbcnt() {
    pmu_clear();
    // The first and last counters, and in each of the two PMUEVTCFG registers
    for &i in &[0usize, 3, 4, 7] {
        pmu_select(i, EV_HVXPIPE_ALU);
        let cfg = read_pmucfg();
        check32!((cfg >> pmucfg_msb_shift(i)) & 0x3, EV_HVXPIPE_ALU >> 8);
        check32!(
            (read_pmuevtcfg(i / 4) >> (8 * (i % 4) as u32)) & 0xff,
            EV_HVXPIPE_ALU & 0xff
        );
        pmu_select(i, EV_NONE);
        check32!(read_pmucfg() >> pmucfg_msb_shift(i) & 0x3, 0);
    }
    pmu_clear();
}

/// PMUSTID0 and PMUSTID1 are read/write.
fn test_pmustid_readback() {
    write_sreg!("s53", 0x0403_0201);
    write_sreg!("s55", 0x0807_0605);
    check32!(read_sreg!("s53"), 0x0403_0201);
    check32!(read_sreg!("s55"), 0x0807_0605);
    write_sreg!("s53", 0);
    write_sreg!("s55", 0);
}

// ---------------------------------------------------------------------------
// PMU tests: counting
// ---------------------------------------------------------------------------

/// Run `work` and return how much counter `i` counted during it.
fn counted(i: usize, work: fn()) -> u32 {
    let before = read_pmucnt(i);
    work();
    read_pmucnt(i).wrapping_sub(before)
}

fn committed_packets_body() {
    pmu_select(0, EV_COMMITTED_PKT_ANY);
    check!(counted(0, || do_packets(WORK)) >= WORK);
    let first = read_pmucnt(0);
    check!(first > 0);
    // And it keeps counting: more work, more packets
    let second = counted(0, || do_packets(WORK));
    check!(second >= WORK);
    check!(read_pmucnt(0) > first);

    // A read sees the packets just before it
    check!(straight_line_delta(|| read_pmucnt(0)) >= STRAIGHT_LINE);
}

/// COMMITTED_PKT_ANY counts the packets of the work, at least.
fn test_committed_packets() {
    with_pmu(committed_packets_body);
}

/// A counter that is written counts on from the value written.
fn counter_write_body() {
    pmu_select(0, EV_COMMITTED_PKT_ANY);
    write_pmucnt(0, 0x8000_0000);
    do_packets(WORK);
    let val = read_pmucnt(0);
    check!(val >= 0x8000_0000 + WORK);
    check!(val < 0x9000_0000);
}

fn test_counter_write_then_count() {
    with_pmu(counter_write_body);
}

/// With no event selected, a counter doesn't move.
fn no_event_body() {
    write_pmucnt(0, 0x1234);
    do_packets(WORK);
    check32!(read_pmucnt(0), 0x1234);
}

fn test_no_event_no_count() {
    with_pmu(no_event_body);
}

/// SYSCFG.PM: counting only happens while it is set.
fn syscfg_pm_body() {
    let syscfg = read_syscfg();

    pmu_select(0, EV_COMMITTED_PKT_ANY);

    write_syscfg(syscfg & !SYSCFG_PM);
    let off = counted(0, || do_packets(WORK));
    check32!(off, 0);

    write_syscfg(syscfg | SYSCFG_PM);
    let on = counted(0, || do_packets(WORK));
    check!(on >= WORK);
}

fn test_syscfg_pm_gates_counting() {
    with_pmu(syscfg_pm_body);
}

fn loads_stores_body() {
    pmu_select(0, EV_COMMITTED_LD);
    pmu_select(1, EV_COMMITTED_ST);
    pmu_select(2, EV_COMMITTED_MEMOP);

    // Loads are loads, not stores: each kind of work moves its own counter
    let ld_before = read_pmucnt(0);
    do_loads(WORK);
    check!(read_pmucnt(0).wrapping_sub(ld_before) >= WORK);

    let st_before = read_pmucnt(1);
    do_stores(WORK);
    check!(read_pmucnt(1).wrapping_sub(st_before) >= WORK);

    let memop_before = read_pmucnt(2);
    do_memops(WORK);
    check!(read_pmucnt(2).wrapping_sub(memop_before) >= WORK);
}

/// COMMITTED_LD, COMMITTED_ST and COMMITTED_MEMOP.
fn test_loads_stores_memops() {
    with_pmu(loads_stores_body);
}

/// The counters that count the events that every core has: 4-7 only count
/// some of them, which are not the events that are tested here.
const NUM_COUNTING_CTRS: usize = 4;

fn all_counters_body() {
    for i in 0..NUM_COUNTING_CTRS {
        pmu_select(i, EV_COMMITTED_PKT_ANY);
        write_pmucnt(i, 0);
    }
    do_packets(WORK);
    for i in 0..NUM_COUNTING_CTRS {
        let val = read_pmucnt(i);
        if val < WORK {
            println!("FAIL: PMUCNT{} counted {}", i, val);
            record_error();
        }
    }
}

/// Each of counters 0-3 counts, through its own event selection.
fn test_counters_0_to_3_count() {
    with_pmu(all_counters_body);
}

fn hvx_body() {
    pmu_select(0, EV_HVX_PKT_THREAD);
    pmu_select(1, EV_HVXPIPE_ALU);
    let pkts = counted(0, || do_hvx_alu(WORK));
    let alu = read_pmucnt(1);
    check!(pkts >= WORK);
    check!(alu >= WORK);
}

/// HVX_PKT_THREAD (the packets of a thread with SSR.XE set) and HVXPIPE_ALU,
/// both of them events above 255.
fn test_hvx_events() {
    if !require_hvx_contexts(1) {
        return;
    }
    with_pmu(hvx_body);
}

// ---------------------------------------------------------------------------
// PMU tests: GPMUCNT and UPMUCNT
// ---------------------------------------------------------------------------

static GUEST_BEFORE: AtomicU32 = AtomicU32::new(0);
static GUEST_AFTER: AtomicU32 = AtomicU32::new(0);
static GUEST_STRAIGHT: AtomicU32 = AtomicU32::new(0);
static USER_BEFORE: AtomicU32 = AtomicU32::new(0);
static USER_AFTER: AtomicU32 = AtomicU32::new(0);
static USER_STRAIGHT: AtomicU32 = AtomicU32::new(0);
static USER_PAIR_LO: AtomicU32 = AtomicU32::new(0);
static USER_PAIR_HI: AtomicU32 = AtomicU32::new(0);

/// GPMUCNT0, the guest alias of PMUCNT0 (G26).
#[inline(always)]
fn read_gpmucnt0() -> u32 {
    read_sreg!("g26")
}

/// UPMUCNT0 (C20), the user alias of PMUCNT0.  The assembler doesn't know it:
/// this is `r0 = c20`.
#[inline(always)]
fn read_upmucnt0() -> u32 {
    let val: u32;
    unsafe {
        asm!(".word 0x6a14c000", out("r0") val, options(nomem, nostack));
    }
    val
}

/// UPMUCNT1:0 (C21:20), read together: `r1:0 = c21:20`.
#[inline(always)]
fn read_upmucnt1_0() -> (u32, u32) {
    let lo: u32;
    let hi: u32;
    unsafe {
        asm!(".word 0x6814c000", out("r0") lo, out("r1") hi,
             options(nomem, nostack));
    }
    (lo, hi)
}

fn guest_fn() {
    GUEST_BEFORE.store(read_gpmucnt0(), Ordering::Relaxed);
    do_packets(WORK);
    GUEST_AFTER.store(read_gpmucnt0(), Ordering::Relaxed);
    GUEST_STRAIGHT.store(straight_line_delta(read_gpmucnt0), Ordering::Relaxed);
    exit_user_mode();
}

fn guest_body() {
    pmu_select(0, EV_COMMITTED_PKT_ANY);
    enter_guest_mode(guest_fn);

    let before = GUEST_BEFORE.load(Ordering::Relaxed);
    let after = GUEST_AFTER.load(Ordering::Relaxed);
    check!(after.wrapping_sub(before) >= WORK);
    check!(GUEST_STRAIGHT.load(Ordering::Relaxed) >= STRAIGHT_LINE);
    // The guest sees what the monitor sees
    check!(read_pmucnt(0).wrapping_sub(after) < 0x1000_0000);
    check!(read_pmucnt(0) >= after);
}

/// A guest reads the counters through GPMUCNT, with SSR.PE set.
fn test_gpmucnt_guest_read() {
    with_pmu(guest_body);
}

fn user_fn() {
    USER_BEFORE.store(read_upmucnt0(), Ordering::Relaxed);
    do_packets(WORK);
    USER_AFTER.store(read_upmucnt0(), Ordering::Relaxed);
    USER_STRAIGHT.store(straight_line_delta(read_upmucnt0), Ordering::Relaxed);
    let (lo, hi) = read_upmucnt1_0();
    USER_PAIR_LO.store(lo, Ordering::Relaxed);
    USER_PAIR_HI.store(hi, Ordering::Relaxed);
    exit_user_mode();
}

fn user_body() {
    pmu_select(0, EV_COMMITTED_PKT_ANY);
    pmu_select(1, EV_COMMITTED_PKT_ANY);
    write_pmucnt(1, 0);
    enter_user_mode(user_fn);

    let before = USER_BEFORE.load(Ordering::Relaxed);
    let after = USER_AFTER.load(Ordering::Relaxed);
    check!(after.wrapping_sub(before) >= WORK);
    check!(USER_STRAIGHT.load(Ordering::Relaxed) >= STRAIGHT_LINE);
    // A pair read gives UPMUCNT0 in the low word, and UPMUCNT1 in the high
    check!(USER_PAIR_LO.load(Ordering::Relaxed) >= after);
    check!(USER_PAIR_HI.load(Ordering::Relaxed) >= WORK);
}

/// A user program reads the counters through UPMUCNT, with SSR.PE set.
fn test_upmucnt_user_read() {
    with_pmu(user_body);
}

#[no_mangle]
pub extern "C" fn rust_main() -> i32 {
    test_suite_begin("Performance Counters");

    // This tests the PMU of v85, and no other core's
    let isa = isa_version();
    if isa != ISA_V85 {
        println!(
            "FAIL: test_pmu is for v85, but REV says ISA 0x{:02x}; run it on \
             a v85 machine (e.g. QEMU's V85QA_1 or hexagon-sim --mv85)",
            isa
        );
        record_error();
        return test_suite_end() as i32;
    }

    run_test("pcycle_incrementing", test_pcycle_incrementing);
    run_test("pcycle_hilo", test_pcycle_hilo);
    run_test("pcycle_enable_disable", test_pcycle_enable_disable);
    run_test("upcycle", test_upcycle);
    run_test("pcycle_monotonic", test_pcycle_monotonic);
    run_test("pcycle_64bit_consistency", test_pcycle_64bit_consistency);
    run_test("pcycle_syscfg_bit", test_pcycle_syscfg_bit);

    run_test("pmucnt_readwrite", test_pmucnt_readwrite);
    run_test("pmuevtcfg_readback", test_pmuevtcfg_readback);
    run_test("pmucfg_msbcnt", test_pmucfg_msbcnt);
    run_test("pmustid_readback", test_pmustid_readback);
    run_test("committed_packets", test_committed_packets);
    run_test("counter_write_then_count", test_counter_write_then_count);
    run_test("no_event_no_count", test_no_event_no_count);
    run_test("syscfg_pm_gates_counting", test_syscfg_pm_gates_counting);
    run_test("loads_stores_memops", test_loads_stores_memops);
    run_test("counters_0_to_3_count", test_counters_0_to_3_count);
    run_test("hvx_events", test_hvx_events);
    run_test("gpmucnt_guest_read", test_gpmucnt_guest_read);
    run_test("upmucnt_user_read", test_upmucnt_user_read);

    test_suite_end() as i32
}
