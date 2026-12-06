// Copyright (c) Qualcomm Technologies, Inc. and/or its subsidiaries.
// SPDX-License-Identifier: BSD-3-Clause-Clear

//! User-DMA tests.
//!
//! The workloads model linked block movement, strided rectangles, gathers,
//! constant fills and the other descriptor types of the user-DMA engine,
//! without embedding application-level data structures or interfaces.  They
//! are gated on the DMA version the core reports, so each descriptor type is
//! only exercised on a core whose engine has it:
//!
//! * version 1 (v68): 16-byte linear and Type 0 2D descriptors
//! * version 2 (v73): Type 3 L2 fetch, Type 4 gather, Type 8 constant fill,
//!   a zero stride meaning 64KiB
//! * version 4 (v75): Type 9 wide 2D
//! * version 6 (v79): Type 14 peripheral command
//! * version 8 (v81): the 39-bit address types 2, 5, 10 and 15
//! * version 12 (v85): builds on version 8
//!
//! The expected behavior comes from the User DMA specification and from
//! hexagon-sim.  Run `run_dma_tests.sh` to build the test for each core and
//! run it on hexagon-sim, or run the same binary on `qemu-system-hexagon`.

#![no_std]
#![no_main]
#![feature(asm_experimental_arch)]

use core::arch::asm;
use core::sync::atomic::{AtomicU32, Ordering};
use hexagon_arch_tests::*;

const DESC_DONE: u32 = 0x8000_0000;
const DESC_ORDERED: u32 = 0x4000_0000;
const DESC_SOURCE_BYPASS: u32 = 0x2000_0000;
const DESC_DESTINATION_BYPASS: u32 = 0x1000_0000;
const DESC_SIZE_32: u32 = 0x0100_0000;

const ROW_BYTES: usize = 37;
const ROWS: usize = 7;
const SOURCE_STRIDE: usize = 61;
const DESTINATION_STRIDE: usize = 71;
const CHAIN_COUNT: usize = 17;
const CHAIN_BYTES: usize = 29;

#[repr(C)]
#[derive(Clone, Copy)]
struct Descriptor0 {
    next: u32,
    info: u32,
    source: u32,
    destination: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Descriptor32 {
    next: u32,
    info: u32,
    source: u32,
    destination: u32,
    attributes: u32,
    shape: u32,
    stride: u32,
    offsets: u32,
}

#[repr(C, align(8192))]
struct DescriptorChain([Descriptor0; CHAIN_COUNT]);

#[repr(C, align(8192))]
struct Descriptor32Slot(Descriptor32);

#[repr(align(128))]
struct AlignedBuffer<const N: usize>([u8; N]);

static mut SOURCE_1D: [u8; CHAIN_COUNT * CHAIN_BYTES] = [0; CHAIN_COUNT * CHAIN_BYTES];
static mut DESTINATION_1D: [u8; CHAIN_COUNT * CHAIN_BYTES] = [0; CHAIN_COUNT * CHAIN_BYTES];
static mut SOURCE_2D: [u8; ROWS * SOURCE_STRIDE] = [0; ROWS * SOURCE_STRIDE];
static mut DESTINATION_2D: [u8; ROWS * DESTINATION_STRIDE] = [0; ROWS * DESTINATION_STRIDE];
static mut CHAIN: DescriptorChain = DescriptorChain([Descriptor0 {
    next: 0,
    info: 0,
    source: 0,
    destination: 0,
}; CHAIN_COUNT]);
static mut RECTANGLE: Descriptor32Slot = Descriptor32Slot(Descriptor32 {
    next: 0, info: 0, source: 0, destination: 0, attributes: 0, shape: 0, stride: 0, offsets: 0,
});
static mut FILL_DESTINATION: AlignedBuffer<{ 4 * 128 }> = AlignedBuffer([0; 4 * 128]);

#[inline(always)]
unsafe fn release_descriptor(descriptor: *const u8) {
    asm!("release({descriptor}):at", descriptor = in(reg) descriptor, options(nostack));
}

#[inline(always)]
unsafe fn start_dma(descriptor: *const u8) {
    asm!("dmstart({descriptor})", descriptor = in(reg) descriptor, options(nostack));
}

#[inline(always)]
unsafe fn link_dma(tail: *const u8, descriptor: *const u8) {
    asm!(
        "dmlink({tail}, {descriptor})",
        tail = in(reg) tail,
        descriptor = in(reg) descriptor,
        options(nostack),
    );
}

/// DMWait, in a packet of its own: when the DMA reports an exception here,
/// crt0's handler resumes after the packet, so the packet must hold nothing
/// else.
#[inline(always)]
unsafe fn wait_dma() -> u32 {
    let status: u32;
    asm!("{{ {status} = dmwait }}", status = out(reg) status, options(nostack));
    status
}

/// DMPoll, in a packet of its own, for the same reason as `wait_dma`.
#[inline(always)]
unsafe fn poll_dma() -> u32 {
    let status: u32;
    asm!("{{ {status} = dmpoll }}", status = out(reg) status, options(nostack));
    status
}

/// DMPause, in a packet of its own: DMPause reports a pending DMA error
/// exception, so it needs the same treatment as `wait_dma`.
#[inline(always)]
unsafe fn pause_dma() -> u32 {
    let status: u32;
    asm!("{{ {status} = dmpause }}", status = out(reg) status, options(nostack));
    status
}

#[inline(always)]
unsafe fn resume_dma(state: u32) {
    asm!("dmresume({state})", state = in(reg) state, options(nostack));
}

// The monitor-mode DMA commands have no mnemonic in the assembler the Rust
// toolchain uses, so they are written as instruction words.  Each is a
// single-instruction packet; the register operands are fixed by the encoding.
const ENC_DMCFGRD_R0_R1: u32 = 0xa801_c0a0; // r0 = dmcfgrd(r1)
const ENC_DMCFGWR_R1_R2: u32 = 0xa801_c2c0; // dmcfgwr(r1, r2)
const ENC_DMSYNCHT_R0: u32 = 0xa800_c0e0; // r0 = dmsyncht
const ENC_DMTLBSYNCH_R0: u32 = 0xa800_c1e0; // r0 = dmtlbsynch

/// Read DM register `index` (monitor mode).
#[inline(always)]
unsafe fn cfg_read(index: u32) -> u32 {
    let value: u32;
    asm!(".word {encoding}", encoding = const ENC_DMCFGRD_R0_R1,
         out("r0") value, in("r1") index, options(nostack));
    value
}

/// Write DM register `index` (monitor mode).
#[inline(always)]
unsafe fn cfg_write(index: u32, value: u32) {
    asm!(".word {encoding}", encoding = const ENC_DMCFGWR_R1_R2,
         in("r1") index, in("r2") value, options(nostack));
}

#[inline(always)]
unsafe fn sync_dma() -> u32 {
    let status: u32;
    asm!(".word {encoding}", encoding = const ENC_DMSYNCHT_R0,
         out("r0") status, options(nostack));
    status
}

#[inline(always)]
unsafe fn tlb_sync_dma() -> u32 {
    let status: u32;
    asm!(".word {encoding}", encoding = const ENC_DMTLBSYNCH_R0,
         out("r0") status, options(nostack));
    status
}

unsafe fn fill(buffer: *mut u8, length: usize, salt: u8) {
    for index in 0..length {
        buffer
            .add(index)
            .write((index as u8).wrapping_mul(37).wrapping_add(salt));
    }
}

unsafe fn check_equal(left: *const u8, right: *const u8, length: usize) {
    for index in 0..length {
        check32!(left.add(index).read() as u32, right.add(index).read() as u32);
    }
}

fn test_linked_blocks() {
    unsafe {
        let source = core::ptr::addr_of_mut!(SOURCE_1D) as *mut u8;
        let destination = core::ptr::addr_of_mut!(DESTINATION_1D) as *mut u8;
        let chain = core::ptr::addr_of_mut!(CHAIN) as *mut Descriptor0;
        fill(source, CHAIN_COUNT * CHAIN_BYTES, 0x31);
        fill(destination, CHAIN_COUNT * CHAIN_BYTES, 0xc7);

        for index in 0..CHAIN_COUNT {
            let descriptor = chain.add(index);
            (*descriptor).next = 0;
            (*descriptor).info = ((index & 1 != 0) as u32 * DESC_SOURCE_BYPASS)
                | ((index & 1 == 0) as u32 * DESC_DESTINATION_BYPASS)
                | ((index + 1 == CHAIN_COUNT) as u32 * DESC_ORDERED)
                | CHAIN_BYTES as u32;
            (*descriptor).source = source.add(index * CHAIN_BYTES) as u32;
            (*descriptor).destination = destination.add(index * CHAIN_BYTES) as u32;
            release_descriptor(descriptor as *const u8);
        }
        start_dma(chain as *const u8);
        for index in 1..CHAIN_COUNT {
            link_dma(chain.add(index - 1) as *const u8, chain.add(index) as *const u8);
        }
        wait_dma();

        for index in 0..CHAIN_COUNT {
            check!((*chain.add(index)).info & DESC_DONE != 0);
            check_equal(source.add(index * CHAIN_BYTES), destination.add(index * CHAIN_BYTES), CHAIN_BYTES);
        }
    }
}

/// Addresses below the image that the TLB does not map until they are used.
/// The default miss handler maps a large page around the first one it is
/// given, so nothing may touch them from the CPU until the DMA has run.
const MISS_SOURCE: u32 = 0x9b40_0000;
const MISS_DESCRIPTOR: u32 = 0x9b50_0000;
const MISS_DESTINATION: u32 = 0x9b60_0000;
/// The CPU's views of the same memory, for writing it before the DMA runs
/// and reading it back after.
const ALIAS_SOURCE: u32 = 0x9b70_0000;
const ALIAS_DESCRIPTOR: u32 = 0x9b71_0000;
const ALIAS_DESTINATION: u32 = 0x9b72_0000;
/// TLB indices below crt0's `TLB_FIXED_ENTRIES` are never recycled by the
/// default miss handler, and index 0 maps the image.
const IDX_ALIAS_SOURCE: u32 = 1;
const IDX_ALIAS_DESCRIPTOR: u32 = 2;
const IDX_ALIAS_DESTINATION: u32 = 3;
const IDX_PIN_A: u32 = 4;
const IDX_PIN_B: u32 = 5;
const MISS_BYTES: usize = 200;

/// The TLB index that maps the address, if any.
fn probe(va: u32) -> i32 {
    tlb_probe(make_tlb_hi_4k(va))
}

fn map_4k(va: u32, pa: u32, idx: u32) {
    tlb_write(make_tlb_hi_4k(va), make_tlb_lo_4k(pa, TLB_PERM_XWRU, true), idx);
}

/// Drop what the default miss handler mapped for the address.
fn unmap_recycled(va: u32) {
    loop {
        let index = probe(va);
        if index < 0 {
            break;
        }
        check!(index as u32 >= TLB_FIXED_ENTRIES);
        if (index as u32) < TLB_FIXED_ENTRIES {
            break;
        }
        tlb_invalidate(index as u32);
    }
}

/// The DMA reads its descriptor and writes its destination through pages
/// that miss in the TLB.  The miss is taken by the thread that started the
/// DMA, handled by the default handler, which maps the page, and the DMA
/// instruction is executed again.  The replayed command must run the
/// descriptor, as the DMA waits for such a miss to be fixed rather than
/// failing.  `pin_descriptor` keeps the descriptor's page mapped so that
/// the miss is on the payload, and `pin_payload` the other way round.
fn run_translation_miss(pin_descriptor: bool, pin_payload: bool) {
    unsafe {
        let source = ALIAS_SOURCE as *mut u8;
        let destination = ALIAS_DESTINATION as *const u8;
        let descriptor = ALIAS_DESCRIPTOR as *mut Descriptor0;

        unmap_recycled(MISS_SOURCE);
        unmap_recycled(MISS_DESCRIPTOR);
        unmap_recycled(MISS_DESTINATION);

        map_4k(ALIAS_SOURCE, MISS_SOURCE, IDX_ALIAS_SOURCE);
        map_4k(ALIAS_DESCRIPTOR, MISS_DESCRIPTOR, IDX_ALIAS_DESCRIPTOR);
        map_4k(ALIAS_DESTINATION, MISS_DESTINATION, IDX_ALIAS_DESTINATION);
        fill(source, MISS_BYTES, 0x5b);
        fill(ALIAS_DESTINATION as *mut u8, MISS_BYTES, 0xc7);
        (*descriptor).next = 0;
        (*descriptor).info = MISS_BYTES as u32;
        (*descriptor).source = MISS_SOURCE;
        (*descriptor).destination = MISS_DESTINATION;
        release_descriptor(descriptor as *const u8);

        if pin_descriptor {
            map_4k(MISS_DESCRIPTOR, MISS_DESCRIPTOR, IDX_PIN_A);
        }
        if pin_payload {
            map_4k(MISS_SOURCE, MISS_SOURCE, IDX_PIN_A);
            map_4k(MISS_DESTINATION, MISS_DESTINATION, IDX_PIN_B);
        }
        check!((probe(MISS_DESCRIPTOR) >= 0) == pin_descriptor);
        check!((probe(MISS_SOURCE) >= 0) == pin_payload);
        check!((probe(MISS_DESTINATION) >= 0) == pin_payload);

        start_dma(MISS_DESCRIPTOR as *const u8);
        check32!(wait_dma(), 0);

        // Whatever was not pinned is mapped now.
        check!(probe(MISS_DESCRIPTOR) >= 0);
        check!(probe(MISS_SOURCE) >= 0);
        check!(probe(MISS_DESTINATION) >= 0);
        check!((*descriptor).info & DESC_DONE != 0);
        check_equal(source, destination, MISS_BYTES);

        tlb_invalidate(IDX_PIN_A);
        tlb_invalidate(IDX_PIN_B);
        tlb_invalidate(IDX_ALIAS_SOURCE);
        tlb_invalidate(IDX_ALIAS_DESCRIPTOR);
        tlb_invalidate(IDX_ALIAS_DESTINATION);
        unmap_recycled(MISS_SOURCE);
        unmap_recycled(MISS_DESCRIPTOR);
        unmap_recycled(MISS_DESTINATION);
    }
}

fn test_descriptor_translation_miss() {
    run_translation_miss(false, true);
}

fn test_payload_translation_miss() {
    run_translation_miss(true, false);
}

/// DMA specification Chapter 4 defines these commands to return DM0. An idle
/// DMA engine therefore returns state 0 for each command.
fn test_idle_commands() {
    unsafe {
        check32!(poll_dma() & 3, 0);
        check32!(wait_dma() & 3, 0);
        check32!(pause_dma() & 3, 0);
    }
}

fn test_resume_idle_state() {
    unsafe {
        // Chapter 4 defines DMResume as restoring DM0 while the engine is idle.
        resume_dma(0);
        check32!(poll_dma() & 3, 0);
    }
}

fn test_strided_blocks() {
    unsafe {
        let source = core::ptr::addr_of_mut!(SOURCE_2D) as *mut u8;
        let destination = core::ptr::addr_of_mut!(DESTINATION_2D) as *mut u8;
        let chain = core::ptr::addr_of_mut!(CHAIN) as *mut Descriptor0;
        fill(source, ROWS * SOURCE_STRIDE, 0x52);
        fill(destination, ROWS * DESTINATION_STRIDE, 0xa4);
        for row in 0..ROWS {
            let descriptor = chain.add(row);
            (*descriptor).next = if row + 1 == ROWS { 0 } else { chain.add(row + 1) as u32 };
            (*descriptor).info = DESC_SOURCE_BYPASS | DESC_DESTINATION_BYPASS | ROW_BYTES as u32;
            (*descriptor).source = source.add(row * SOURCE_STRIDE) as u32;
            (*descriptor).destination = destination.add(row * DESTINATION_STRIDE) as u32;
            release_descriptor(descriptor as *const u8);
        }
        start_dma(chain as *const u8);
        wait_dma();

        for row in 0..ROWS {
            check!((*chain.add(row)).info & DESC_DONE != 0);
            check_equal(source.add(row * SOURCE_STRIDE), destination.add(row * DESTINATION_STRIDE), ROW_BYTES);
            for column in ROW_BYTES..DESTINATION_STRIDE {
                let index = row * DESTINATION_STRIDE + column;
                check32!(destination.add(index).read() as u32,
                         (index as u8).wrapping_mul(37).wrapping_add(0xa4) as u32);
            }
        }
    }
}

fn test_standard_2d() {
    unsafe {
        let source = core::ptr::addr_of_mut!(SOURCE_2D) as *mut u8;
        let destination = core::ptr::addr_of_mut!(DESTINATION_2D) as *mut u8;
        let descriptor = core::ptr::addr_of_mut!(RECTANGLE) as *mut Descriptor32;
        fill(source, ROWS * SOURCE_STRIDE, 0x5a);
        fill(destination, ROWS * DESTINATION_STRIDE, 0xa5);
        (*descriptor).next = 0;
        (*descriptor).info = DESC_SIZE_32 | DESC_SOURCE_BYPASS | DESC_DESTINATION_BYPASS;
        (*descriptor).source = source as u32;
        (*descriptor).destination = destination as u32;
        (*descriptor).attributes = 0;
        (*descriptor).shape = ((ROWS as u32) << 16) | ROW_BYTES as u32;
        (*descriptor).stride = ((DESTINATION_STRIDE as u32) << 16) | SOURCE_STRIDE as u32;
        (*descriptor).offsets = 0;
        release_descriptor(descriptor as *const u8);
        start_dma(descriptor as *const u8);
        check32!(wait_dma() & 3, 0);
        check!((*descriptor).info & DESC_DONE != 0);
        for row in 0..ROWS {
            check_equal(source.add(row * SOURCE_STRIDE), destination.add(row * DESTINATION_STRIDE), ROW_BYTES);
        }
    }
}

fn test_constant_fill() {
    unsafe {
        let destination = core::ptr::addr_of_mut!(FILL_DESTINATION.0) as *mut u8;
        let descriptor = core::ptr::addr_of_mut!(RECTANGLE) as *mut Descriptor32;
        fill(destination, 4 * 128, 0x11);
        (*descriptor).next = 0;
        (*descriptor).info = DESC_SIZE_32 | DESC_DESTINATION_BYPASS;
        (*descriptor).source = 0;
        (*descriptor).destination = destination as u32;
        (*descriptor).attributes = (0x6d << 8) | 8;
        (*descriptor).shape = (4 << 16) | 64;
        (*descriptor).stride = 128 << 16;
        (*descriptor).offsets = 0;
        release_descriptor(descriptor as *const u8);
        start_dma(descriptor as *const u8);
        check32!(wait_dma() & 3, 0);
        check!((*descriptor).info & DESC_DONE != 0);
        for row in 0..4 {
            for byte in 0..64 {
                check32!(destination.add(row * 128 + byte).read() as u32, 0x6d);
            }
        }
    }
}


// ---------------------------------------------------------------------------
// Constants for the DM registers and the exception causes the DMA raises
// ---------------------------------------------------------------------------

const DM0_STATE_MASK: u32 = 3;
const DM0_RUN: u32 = 1;
const DM0_ERROR: u32 = 2;

const DM_STATE: u32 = 0;
const DM_CONTROL: u32 = 2;
const DM_SYNDROME: u32 = 4;

/// DM2 resets to "priority: inherit" and nothing else set.
const DM2_RESET: u32 = 0x40;
const DM2_ERROR_EXCEPTION: u32 = 1 << 9;
/// A DM2 value that sets a bit in each field the specification defines
/// below bit 10, a priority of 3, and distinct outstanding read and write
/// limits.
const DM2_PATTERN: u32 = 0x3412_037b;
const DM4_CAPTURED: u32 = 1;

const CAUSE_DMA_ERROR: u32 = 0x28;
const CAUSE_DMA_NO_READ: u32 = 0x22;
const CAUSE_DMA_NO_WRITE: u32 = 0x23;
const CAUSE_DMA_NO_USER_READ: u32 = 0x24;
const CAUSE_DMA_NO_USER_WRITE: u32 = 0x25;

// Descriptor types, the low byte of word 4 of a 32-byte descriptor.
const TYPE_2D: u32 = 0;
const TYPE_2D_EXT: u32 = 2;
const TYPE_L2FETCH: u32 = 3;
const TYPE_GATHER: u32 = 4;
const TYPE_GATHER_EXT: u32 = 5;
const TYPE_FILL: u32 = 8;
const TYPE_WIDE: u32 = 9;
const TYPE_WIDE_EXT: u32 = 10;
const TYPE_PERIPHERAL: u32 = 14;
const TYPE_PERIPHERAL_EXT: u32 = 15;

const BYPASS_BOTH: u32 = DESC_SOURCE_BYPASS | DESC_DESTINATION_BYPASS;

/// A source byte pattern never equals this, so an untouched destination
/// byte is recognizable.
const SENTINEL: u8 = 0xee;
const GUARD: usize = 64;

static VERSION: AtomicU32 = AtomicU32::new(0);

fn version() -> u32 {
    VERSION.load(Ordering::Relaxed)
}

/// Report a failure with a description of the case; counts as a test error.
macro_rules! fail {
    ($($arg:tt)*) => {{
        println!("FAIL at {}:{}: {}", file!(), line!(), format_args!($($arg)*));
        record_error();
    }};
}

// ---------------------------------------------------------------------------
// Memory for the tests
// ---------------------------------------------------------------------------

const BUF_BYTES: usize = 0x3_0000;

#[repr(C, align(4096))]
struct Buf([u8; BUF_BYTES]);

#[repr(C, align(64))]
struct Slots([[u32; 8]; 8]);

#[repr(C, align(64))]
struct List([u32; 64]);

const LONG_COUNT: usize = 1200;

#[repr(C, align(16))]
struct LongChain([Descriptor0; LONG_COUNT]);

static mut BIG_SRC: Buf = Buf([0; BUF_BYTES]);
static mut BIG_DST: Buf = Buf([0; BUF_BYTES]);
static mut SLOTS: Slots = Slots([[0; 8]; 8]);
static mut GATHER_LIST: List = List([0; 64]);
static mut LONG_CHAIN: LongChain = LongChain(
    [Descriptor0 { next: 0, info: 0, source: 0, destination: 0 }; LONG_COUNT],
);

unsafe fn big_src() -> *mut u8 {
    core::ptr::addr_of_mut!(BIG_SRC) as *mut u8
}

unsafe fn big_dst() -> *mut u8 {
    core::ptr::addr_of_mut!(BIG_DST) as *mut u8
}

/// The `index`th 32-byte descriptor slot.
unsafe fn slot(index: usize) -> *mut u32 {
    (core::ptr::addr_of_mut!(SLOTS) as *mut u32).add(index * 8)
}

unsafe fn put_descriptor(slot: *mut u32, words: [u32; 8]) {
    for (index, word) in words.iter().enumerate() {
        slot.add(index).write(*word);
    }
    release_descriptor(slot as *const u8);
}

unsafe fn descriptor_done(slot: *const u32) -> bool {
    slot.add(1).read() & DESC_DONE != 0
}

/// A Type 0 / Type 2 2D descriptor.  `ty` selects the 32-bit or the 39-bit
/// form; the extended address bytes are 0.
fn box_descriptor(
    ty: u32, flags: u32, src: u32, dst: u32, width: u32, height: u32,
    src_stride: u32, dst_stride: u32,
) -> [u32; 8] {
    [
        0, DESC_SIZE_32 | flags, src, dst, ty,
        (height << 16) | width, (dst_stride << 16) | src_stride, 0,
    ]
}

/// A Type 9 / Type 10 wide 2D descriptor: 24-bit width and strides, and a
/// height split across two bytes.
fn wide_descriptor(
    ty: u32, flags: u32, src: u32, dst: u32, width: u32, height: u32,
    src_stride: u32, dst_stride: u32,
) -> [u32; 8] {
    [
        0, DESC_SIZE_32 | flags | (dst_stride & 0xff_ffff), src, dst, ty,
        ((height & 0xff) << 24) | (width & 0xff_ffff),
        ((src_stride & 0xff_ffff) << 8) | (height >> 8), 0,
    ]
}

// ---------------------------------------------------------------------------
// Checking what a DMA moved against a software model
// ---------------------------------------------------------------------------

/// Fill `span` bytes of the source at `offset` with a position-dependent
/// pattern of odd bytes.
unsafe fn prepare_source(offset: usize, span: usize) {
    for index in 0..span {
        big_src().add(offset + index).write(
            ((offset + index) as u8).wrapping_mul(37).wrapping_add(0x1d) | 1,
        );
    }
}

/// Fill the destination, and `GUARD` bytes around it, with the sentinel.
unsafe fn prepare_destination(offset: usize, span: usize) {
    for index in 0..span + 2 * GUARD {
        big_dst().add(offset - GUARD + index).write(SENTINEL);
    }
}

/// The destination bytes the DMA must not have touched, `span` bytes at
/// `offset` and the guards around them, all still the sentinel.
unsafe fn check_untouched(tag: &str, offset: usize, span: usize) {
    for index in 0..span + 2 * GUARD {
        let at = offset - GUARD + index;
        if big_dst().add(at).read() != SENTINEL {
            fail!("{}: destination byte {:#x} was written", tag, at);
            return;
        }
    }
}

/// Check a `height` x `width` rectangle copied from `src_offset` to
/// `dst_offset`: every row arrived, nothing between the rows or around the
/// rectangle was written.
unsafe fn check_box(
    tag: &str, src_offset: usize, dst_offset: usize, width: usize, height: usize,
    src_stride: usize, dst_stride: usize,
) {
    for row in 0..height {
        for column in 0..width {
            let from = src_offset + row * src_stride + column;
            let to = dst_offset + row * dst_stride + column;
            let (got, want) = (big_dst().add(to).read(), big_src().add(from).read());
            if got != want {
                fail!("{}: row {} column {}: got {:#04x}, want {:#04x}", tag, row, column, got, want);
                return;
            }
        }
        if row + 1 != height {
            for column in width..dst_stride {
                let to = dst_offset + row * dst_stride + column;
                if big_dst().add(to).read() != SENTINEL {
                    fail!("{}: row {} gap byte {} was written", tag, row, column);
                    return;
                }
            }
        }
    }
    let end = dst_offset + (height - 1) * dst_stride + width;
    for index in 0..GUARD {
        if big_dst().add(dst_offset - GUARD + index).read() != SENTINEL
            || big_dst().add(end + index).read() != SENTINEL
        {
            fail!("{}: guard byte {} was written", tag, index);
            return;
        }
    }
}

/// Run one descriptor and require a clean finish: the engine idle, no error
/// captured, and the descriptor marked done.
unsafe fn run_clean(tag: &str, descriptor: *mut u32) {
    start_dma(descriptor as *const u8);
    let status = wait_dma();
    if status != 0 {
        fail!("{}: DMWait returned {:#x}, expected 0", tag, status);
    }
    if !descriptor_done(descriptor) {
        fail!("{}: descriptor not marked done", tag);
    }
    if cfg_read(DM_SYNDROME) & DM4_CAPTURED != 0 {
        fail!("{}: error captured in DM4: {:#x}", tag, cfg_read(DM_SYNDROME));
        clear_errors();
    }
}

/// Put the engine and the syndrome register back to idle and empty, without
/// letting an exception left over from an error run into the next test.
unsafe fn clear_errors() {
    for _ in 0..4 {
        let before = get_exception_count();
        let _ = pause_dma();
        if get_exception_count() == before {
            break;
        }
    }
    cfg_write(DM_SYNDROME, 0);
    reset_exception_state();
}

/// Wait for a started descriptor to leave the run state.  The engine may
/// need time to find the error, so DM0 is polled rather than assumed.
unsafe fn settle() -> u32 {
    for _ in 0..1_000_000 {
        let dm0 = cfg_read(DM_STATE);
        if dm0 & DM0_STATE_MASK != DM0_RUN {
            return dm0;
        }
    }
    cfg_read(DM_STATE)
}

// ---------------------------------------------------------------------------
// Registers and commands
// ---------------------------------------------------------------------------

/// DM2 resets to "priority inherit" (DM2[6:5] = 2) with every other field 0.
fn test_dm2_reset_value() {
    if version() < 12 {
        return;
    }
    unsafe { check32!(cfg_read(DM_CONTROL), DM2_RESET) }
}

/// DM2 holds what is written to its defined fields.
fn test_dm2_readback() {
    unsafe {
        let original = cfg_read(DM_CONTROL);
        cfg_write(DM_CONTROL, DM2_PATTERN);
        check32!(cfg_read(DM_CONTROL), DM2_PATTERN);
        cfg_write(DM_CONTROL, 0);
        check32!(cfg_read(DM_CONTROL), 0);
        cfg_write(DM_CONTROL, original);
        check32!(cfg_read(DM_CONTROL), original);
    }
}

/// DM1 is reserved: it reads 0 and ignores writes.
fn test_dm1_reserved() {
    unsafe {
        cfg_write(1, 0xffff_ffff);
        check32!(cfg_read(1), 0);
    }
}

/// DM0 is the engine's state, the same value DMPoll returns, and writes to
/// it are ignored.
fn test_dm0_matches_poll() {
    unsafe {
        check32!(cfg_read(DM_STATE), 0);
        cfg_write(DM_STATE, 0xffff_ffff);
        check32!(cfg_read(DM_STATE), 0);
        check32!(poll_dma(), 0);
        check32!(sync_dma(), 0);
        check32!(tlb_sync_dma(), 0);
    }
}

macro_rules! monitor_command_probe {
    ($name:ident, $encoding:expr) => {
        fn $name() {
            unsafe {
                asm!(".word {encoding}", encoding = const $encoding,
                     out("r0") _, in("r1") 0u32, in("r2") 0u32, options(nostack));
            }
            exit_user_mode();
        }
    };
}

monitor_command_probe!(user_cfg_read, ENC_DMCFGRD_R0_R1);
monitor_command_probe!(user_cfg_write, ENC_DMCFGWR_R1_R2);
monitor_command_probe!(user_sync, ENC_DMSYNCHT_R0);
monitor_command_probe!(user_tlb_sync, ENC_DMTLBSYNCH_R0);

/// DMCfgRd, DMCfgWr, DMSyncht and DMTLBSynch are monitor-mode commands.
/// From user or guest mode they are privileged instructions.
fn test_monitor_commands_are_privileged() {
    let probes: [(&str, fn()); 4] = [
        ("DMCfgRd", user_cfg_read),
        ("DMCfgWr", user_cfg_write),
        ("DMSyncht", user_sync),
        ("DMTLBSynch", user_tlb_sync),
    ];
    for (name, probe) in probes {
        reset_exception_state();
        enter_user_mode(probe);
        if get_exception_count() != 1 || get_exception_cause() != CAUSE_PRIV_INSN_IN_USER {
            fail!("{} in user mode: {} exceptions, cause {:#x}", name,
                  get_exception_count(), get_exception_cause());
        }
        reset_exception_state();
        enter_guest_mode(probe);
        if get_exception_count() != 1 || get_exception_cause() != CAUSE_PRIV_INSN_IN_USER {
            fail!("{} in guest mode: {} exceptions, cause {:#x}", name,
                  get_exception_count(), get_exception_cause());
        }
    }
    reset_exception_state();
}

/// DMStart(0) and DMResume(0) have nothing to run.
fn test_null_commands() {
    unsafe {
        start_dma(core::ptr::null());
        check32!(poll_dma(), 0);
        resume_dma(0);
        check32!(poll_dma(), 0);
        check32!(cfg_read(DM_SYNDROME) & DM4_CAPTURED, 0);
    }
}

// ---------------------------------------------------------------------------
// Rectangles of every kind
// ---------------------------------------------------------------------------

struct Shape {
    width: usize,
    height: usize,
    src_stride: usize,
    dst_stride: usize,
    src_offset: usize,
    dst_offset: usize,
}

const SHAPES: [Shape; 9] = [
    Shape { width: 1, height: 1, src_stride: 1, dst_stride: 1, src_offset: 0, dst_offset: 0 },
    Shape { width: 16, height: 2, src_stride: 64, dst_stride: 64, src_offset: 0, dst_offset: 0 },
    Shape { width: 37, height: 7, src_stride: 61, dst_stride: 71, src_offset: 1, dst_offset: 3 },
    Shape { width: 127, height: 3, src_stride: 128, dst_stride: 200, src_offset: 5, dst_offset: 9 },
    Shape { width: 129, height: 2, src_stride: 300, dst_stride: 300, src_offset: 0, dst_offset: 127 },
    Shape { width: 255, height: 5, src_stride: 300, dst_stride: 513, src_offset: 7, dst_offset: 1 },
    Shape { width: 4096, height: 2, src_stride: 4096, dst_stride: 5000, src_offset: 0, dst_offset: 0 },
    Shape { width: 100, height: 50, src_stride: 100, dst_stride: 100, src_offset: 3, dst_offset: 0 },
    Shape { width: 8, height: 100, src_stride: 8, dst_stride: 64, src_offset: 13, dst_offset: 31 },
];

/// Move each shape with `ty` and check the rectangle that arrives.  The
/// 39-bit types need both bypass bits set; the others take every
/// combination, rotated through the shapes.
unsafe fn run_shapes(ty: u32) {
    let wide = ty == TYPE_WIDE || ty == TYPE_WIDE_EXT;
    let extended = ty == TYPE_2D_EXT || ty == TYPE_WIDE_EXT;
    for (index, shape) in SHAPES.iter().enumerate() {
        let errors_before = error_count();
        let flags = if extended {
            BYPASS_BOTH
        } else {
            match index % 4 {
                0 => BYPASS_BOTH,
                1 => 0,
                2 => DESC_SOURCE_BYPASS,
                _ => DESC_DESTINATION_BYPASS,
            }
        };
        let src_offset = shape.src_offset;
        let dst_offset = GUARD + shape.dst_offset;
        let src_span = (shape.height - 1) * shape.src_stride + shape.width;
        let dst_span = (shape.height - 1) * shape.dst_stride + shape.width;
        prepare_source(src_offset, src_span);
        prepare_destination(dst_offset, dst_span);
        let (from, to) = (big_src().add(src_offset) as u32, big_dst().add(dst_offset) as u32);
        let (width, height) = (shape.width as u32, shape.height as u32);
        let (src_stride, dst_stride) = (shape.src_stride as u32, shape.dst_stride as u32);
        let words = if wide {
            wide_descriptor(ty, flags, from, to, width, height, src_stride, dst_stride)
        } else {
            box_descriptor(ty, flags, from, to, width, height, src_stride, dst_stride)
        };
        let descriptor = slot(0);
        put_descriptor(descriptor, words);
        let tag = "shape";
        run_clean(tag, descriptor);
        if error_count() != errors_before {
            println!("    (type {}, shape {})", ty, index);
        }
        check_box(tag, src_offset, dst_offset, shape.width, shape.height,
                  shape.src_stride, shape.dst_stride);
        if error_count() != errors_before {
            println!("    (type {}, shape {})", ty, index);
            return;
        }
    }
}

fn test_shapes_2d() {
    unsafe { run_shapes(TYPE_2D) }
}

fn test_shapes_wide() {
    if version() >= 4 {
        unsafe { run_shapes(TYPE_WIDE) }
    }
}

fn test_shapes_2d_extended() {
    if version() >= 8 {
        unsafe { run_shapes(TYPE_2D_EXT) }
    }
}

fn test_shapes_wide_extended() {
    if version() >= 8 {
        unsafe { run_shapes(TYPE_WIDE_EXT) }
    }
}

/// A stride of 0 means 64KiB for the 16-bit strides of version 2 and later,
/// for the source, the destination, and the fill.
fn test_zero_stride() {
    if version() < 2 {
        return;
    }
    unsafe {
        let span = 2 * 0x1_0000 + 16;
        prepare_source(0, span);
        prepare_destination(GUARD, span);
        let descriptor = slot(0);
        put_descriptor(descriptor, box_descriptor(
            TYPE_2D, BYPASS_BOTH, big_src() as u32, big_dst().add(GUARD) as u32, 16, 3, 0, 0));
        run_clean("zero strides", descriptor);
        check_box("zero strides", 0, GUARD, 16, 3, 0x1_0000, 0x1_0000);

        prepare_destination(GUARD, span);
        put_descriptor(descriptor, box_descriptor(
            TYPE_2D, BYPASS_BOTH, big_src() as u32, big_dst().add(GUARD) as u32, 16, 3, 32, 0));
        run_clean("zero destination stride", descriptor);
        check_box("zero destination stride", 0, GUARD, 16, 3, 32, 0x1_0000);

        prepare_destination(GUARD, span);
        put_descriptor(descriptor, [
            0, DESC_SIZE_32 | DESC_DESTINATION_BYPASS, 0, big_dst().add(GUARD) as u32,
            TYPE_FILL | (0x4b << 8), (3 << 16) | 16, 0, 0,
        ]);
        run_clean("zero fill stride", descriptor);
        for row in 0..3 {
            for column in 0..16 {
                check32!(big_dst().add(GUARD + row * 0x1_0000 + column).read() as u32, 0x4b);
            }
            check32!(big_dst().add(GUARD + row * 0x1_0000 + 16).read() as u32, SENTINEL as u32);
        }
    }
}

/// The wide descriptors take a 24-bit width, a 16-bit height split across
/// two fields, and 24-bit strides: dimensions the 16-bit fields cannot hold.
fn test_wide_dimensions() {
    if version() < 4 {
        return;
    }
    unsafe {
        let descriptor = slot(0);
        // A row longer than 16 bits can count.
        let width = 70_000usize;
        prepare_source(0, width);
        prepare_destination(GUARD, width);
        put_descriptor(descriptor, wide_descriptor(
            TYPE_WIDE, BYPASS_BOTH, big_src() as u32, big_dst().add(GUARD) as u32,
            width as u32, 1, width as u32, width as u32));
        run_clean("wide width", descriptor);
        check_box("wide width", 0, GUARD, width, 1, width, width);

        // More rows than the low height byte counts.
        for height in [256usize, 300, 1000] {
            let span = (height - 1) * 8 + 4;
            prepare_source(0, span);
            prepare_destination(GUARD, span);
            put_descriptor(descriptor, wide_descriptor(
                TYPE_WIDE, BYPASS_BOTH, big_src() as u32, big_dst().add(GUARD) as u32,
                4, height as u32, 8, 8));
            run_clean("wide height", descriptor);
            check_box("wide height", 0, GUARD, 4, height, 8, 8);
        }

        // Strides beyond 16 bits.
        let stride = 0x1_0010usize;
        prepare_source(0, stride + 16);
        prepare_destination(GUARD, stride + 32);
        put_descriptor(descriptor, wide_descriptor(
            TYPE_WIDE, BYPASS_BOTH, big_src() as u32, big_dst().add(GUARD) as u32,
            16, 2, stride as u32, stride as u32 + 16));
        run_clean("wide strides", descriptor);
        check_box("wide strides", 0, GUARD, 16, 2, stride, stride + 16);
    }
}

// ---------------------------------------------------------------------------
// Gather, L2 fetch, peripheral commands
// ---------------------------------------------------------------------------

/// The list of source addresses for the `rows` rows of a gather: entries
/// spread through the source, each 32-byte aligned.
unsafe fn gather_source(row: usize) -> usize {
    ((row * 7919 + 13) % 400) * 32
}

unsafe fn run_gather(ty: u32) {
    let extended = ty == TYPE_GATHER_EXT;
    let entry_bytes = if extended { 8 } else { 4 };
    let rows = 5usize;
    let list = core::ptr::addr_of_mut!(GATHER_LIST) as *mut u32;
    for width in [32usize, 64, 96, 128] {
        prepare_source(0, 400 * 32 + 128);
        prepare_destination(1024, rows * 128);
        for row in 0..rows {
            let address = big_src().add(gather_source(row)) as u32;
            list.add(row * entry_bytes / 4).write(address);
            if extended {
                list.add(row * 2 + 1).write(0);
            }
        }
        release_descriptor(list as *const u8);
        let descriptor = slot(0);
        put_descriptor(descriptor, [
            0, DESC_SIZE_32 | BYPASS_BOTH, list as u32, big_dst().add(1024) as u32, ty,
            ((rows as u32) << 16) | width as u32, (128 << 16) | entry_bytes as u32, 0,
        ]);
        run_clean("gather", descriptor);
        for row in 0..rows {
            for column in 0..width {
                let got = big_dst().add(1024 + row * 128 + column).read();
                let want = big_src().add(gather_source(row) + column).read();
                if got != want {
                    fail!("gather type {} width {} row {} column {}: got {:#04x}, want {:#04x}",
                          ty, width, row, column, got, want);
                    return;
                }
            }
            for column in width..128 {
                if big_dst().add(1024 + row * 128 + column).read() != SENTINEL {
                    fail!("gather type {} width {} row {}: padding {} was written",
                          ty, width, row, column);
                    return;
                }
            }
        }
    }
}

/// Type 4: rows named by a list of 32-bit source addresses, gathered into
/// rows of the destination.
fn test_gather() {
    if version() >= 2 {
        unsafe { run_gather(TYPE_GATHER) }
    }
}

/// Type 5: the same with a list of 64-bit entries holding 39-bit addresses.
fn test_gather_extended() {
    if version() >= 8 {
        unsafe { run_gather(TYPE_GATHER_EXT) }
    }
}

/// Type 3 prefetches into the cache: it has no destination, so it moves
/// nothing and leaves the source as it was.
fn test_l2_fetch() {
    if version() < 2 {
        return;
    }
    unsafe {
        prepare_source(0, 4096);
        prepare_destination(GUARD, 4096);
        let descriptor = slot(0);
        put_descriptor(descriptor, [
            0, DESC_SIZE_32, big_src() as u32, 0, TYPE_L2FETCH, (8 << 16) | 64, 128, 0,
        ]);
        run_clean("l2 fetch", descriptor);
        check_untouched("l2 fetch", GUARD, 4096);
        for index in 0..4096usize {
            let want = ((index as u8).wrapping_mul(37).wrapping_add(0x1d)) | 1;
            if big_src().add(index).read() != want {
                fail!("l2 fetch changed source byte {}", index);
                return;
            }
        }
    }
}

/// Type 14 and 15 send a command to the cache engine.  A cache clean over
/// an empty aperture has no effect on memory but still completes, marks the
/// descriptor done and leaves the engine idle.
fn test_peripheral_command() {
    if version() < 6 {
        return;
    }
    unsafe {
        let types: &[u32] = if version() >= 8 {
            &[TYPE_PERIPHERAL, TYPE_PERIPHERAL_EXT]
        } else {
            &[TYPE_PERIPHERAL]
        };
        for &ty in types {
            for command in [0u32, 1] {
                prepare_destination(GUARD, 256);
                let descriptor = slot(0);
                put_descriptor(descriptor, [0, DESC_SIZE_32 | command, 0, 0, ty, 0, 0, 0]);
                run_clean("peripheral command", descriptor);
                check_untouched("peripheral command", GUARD, 256);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Chains
// ---------------------------------------------------------------------------

/// A chain of three copies, each reading what the one before wrote: the
/// order bit holds a descriptor back until everything before it is done.
fn test_order_bit() {
    unsafe {
        let length = 1000usize;
        prepare_source(0, length);
        prepare_destination(GUARD, 3 * 2048);
        let chain = core::ptr::addr_of_mut!(CHAIN) as *mut Descriptor0;
        let hop = |index: usize| big_dst().add(GUARD + index * 2048) as u32;
        let stages = [
            (big_src() as u32, hop(0), 0),
            (hop(0), hop(1), DESC_ORDERED),
            (hop(1), hop(2), DESC_ORDERED),
        ];
        for (index, (from, to, order)) in stages.iter().enumerate() {
            let descriptor = chain.add(index);
            (*descriptor).next = if index + 1 == stages.len() { 0 } else { chain.add(index + 1) as u32 };
            (*descriptor).info = BYPASS_BOTH | order | length as u32;
            (*descriptor).source = *from;
            (*descriptor).destination = *to;
            release_descriptor(descriptor as *const u8);
        }
        start_dma(chain as *const u8);
        check32!(wait_dma(), 0);
        for index in 0..stages.len() {
            check!((*chain.add(index)).info & DESC_DONE != 0);
        }
        for index in 0..length {
            check32!(big_dst().add(GUARD + 2 * 2048 + index).read() as u32,
                     big_src().add(index).read() as u32);
        }
    }
}

/// DMLink stores the new descriptor's address in the tail's next pointer.
fn test_link_writes_next_pointer() {
    unsafe {
        let chain = core::ptr::addr_of_mut!(CHAIN) as *mut Descriptor0;
        prepare_source(0, 256);
        prepare_destination(GUARD, 256);
        for index in 0..2 {
            let descriptor = chain.add(index);
            (*descriptor).next = 0;
            (*descriptor).info = BYPASS_BOTH | 64;
            (*descriptor).source = big_src().add(index * 64) as u32;
            (*descriptor).destination = big_dst().add(GUARD + index * 64) as u32;
            release_descriptor(descriptor as *const u8);
        }
        start_dma(chain as *const u8);
        link_dma(chain as *const u8, chain.add(1) as *const u8);
        check32!(wait_dma(), 0);
        check32!((*chain).next, chain.add(1) as u32);
        check32!((*chain.add(1)).next, 0);
        check_box("link", 0, GUARD, 128, 1, 128, 128);
    }
}

/// The engine follows a chain far longer than any fixed buffer of descriptors.
/// hexagon-sim asserts in its descriptor tracker on a chain this long on the
/// cores before v85, so only the v85 engine is asked to run it.
fn test_long_chain() {
    if version() < 12 {
        return;
    }
    unsafe {
        let chain = core::ptr::addr_of_mut!(LONG_CHAIN) as *mut Descriptor0;
        let piece = 8usize;
        prepare_source(0, LONG_COUNT * piece);
        prepare_destination(GUARD, LONG_COUNT * piece);
        for index in 0..LONG_COUNT {
            let descriptor = chain.add(index);
            (*descriptor).next = if index + 1 == LONG_COUNT { 0 } else { chain.add(index + 1) as u32 };
            (*descriptor).info = BYPASS_BOTH | piece as u32;
            (*descriptor).source = big_src().add(index * piece) as u32;
            (*descriptor).destination = big_dst().add(GUARD + index * piece) as u32;
        }
        release_descriptor(chain as *const u8);
        start_dma(chain as *const u8);
        let status = wait_dma();
        if status != 0 {
            fail!("long chain: DMWait returned {:#x}", status);
            clear_errors();
            return;
        }
        check!((*chain.add(LONG_COUNT - 1)).info & DESC_DONE != 0);
        check_box("long chain", 0, GUARD, LONG_COUNT * piece, 1, LONG_COUNT * piece, LONG_COUNT * piece);
    }
}

/// The compression bits of a descriptor are masked off while DM2[7] leaves
/// DLBC disabled, so a descriptor that sets them is an ordinary copy.
fn test_dlbc_masked_when_disabled() {
    if version() < 6 {
        return;
    }
    unsafe {
        let dm2 = cfg_read(DM_CONTROL);
        cfg_write(DM_CONTROL, dm2 & !0x80);
        let src_bytes = 512usize;
        prepare_source(0, src_bytes);
        prepare_destination(256, src_bytes);
        let chain = core::ptr::addr_of_mut!(CHAIN) as *mut Descriptor0;
        (*chain).next = 0;
        (*chain).info = BYPASS_BOTH | 0x0c00_0000 | 256;
        (*chain).source = big_src() as u32;
        (*chain).destination = big_dst().add(256) as u32;
        release_descriptor(chain as *const u8);
        start_dma(chain as *const u8);
        check32!(wait_dma(), 0);
        check_box("dlbc 16-byte", 0, 256, 256, 1, 256, 256);

        prepare_destination(256, src_bytes);
        let descriptor = slot(0);
        put_descriptor(descriptor, box_descriptor(
            TYPE_2D, BYPASS_BOTH | 0x0c00_0000, big_src() as u32, big_dst().add(256) as u32,
            256, 1, 256, 256));
        run_clean("dlbc 2d", descriptor);
        check_box("dlbc 2d", 0, 256, 256, 1, 256, 256);
        cfg_write(DM_CONTROL, dm2);
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Run `body` with DM2[9] set, so that a DMA error raises the DMA error
/// exception, and with DM2 put back afterwards.
unsafe fn with_error_exceptions(body: unsafe fn()) {
    let dm2 = cfg_read(DM_CONTROL);
    cfg_write(DM_CONTROL, dm2 | DM2_ERROR_EXCEPTION);
    reset_exception_state();
    body();
    clear_errors();
    cfg_write(DM_CONTROL, dm2);
}

/// A descriptor the engine rejects: a size field of 2 names no descriptor.
unsafe fn bad_descriptor() -> *mut u32 {
    let descriptor = slot(1);
    put_descriptor(descriptor, box_descriptor(
        TYPE_2D, BYPASS_BOTH, big_src() as u32, big_dst().add(GUARD) as u32, 16, 2, 64, 64));
    descriptor.add(1).write(descriptor.add(1).read() & !0x0300_0000 | 0x0200_0000);
    release_descriptor(descriptor as *const u8);
    descriptor
}

unsafe fn good_descriptor() -> *mut u32 {
    let descriptor = slot(2);
    put_descriptor(descriptor, box_descriptor(
        TYPE_2D, BYPASS_BOTH, big_src().add(256) as u32, big_dst().add(GUARD + 256) as u32, 16, 2, 64, 64));
    descriptor
}

/// Start `descriptor`, let the engine react, and take the exception it
/// raises for the error, so that the commands that follow run normally.
unsafe fn start_and_settle(descriptor: *mut u32) -> u32 {
    start_dma(descriptor as *const u8);
    let dm0 = settle();
    let _ = poll_dma();
    reset_exception_state();
    dm0
}

unsafe fn error_state_body() {
    prepare_source(0, 1024);
    prepare_destination(GUARD, 1024);
    let bad = bad_descriptor();
    let dm0 = start_and_settle(bad);
    check32!(dm0 & DM0_STATE_MASK, DM0_ERROR);
    check32!(cfg_read(DM_SYNDROME) & DM4_CAPTURED, DM4_CAPTURED);
    check_untouched("error state", GUARD, 1024);
    clear_errors();
    check32!(cfg_read(DM_STATE), 0);
}

/// A descriptor the engine rejects puts it in the error state and captures
/// the error in DM4; DMPause leaves the error state.
fn test_error_state() {
    unsafe { with_error_exceptions(error_state_body) }
}

unsafe fn rejected_2d_body() {
    // Width 64 does not fit a source stride of 32: an error in the region of
    // interest, found before anything moves.
    prepare_source(0, 1024);
    prepare_destination(GUARD, 1024);
    let descriptor = slot(1);
    put_descriptor(descriptor, box_descriptor(
        TYPE_2D, BYPASS_BOTH, big_src() as u32, big_dst().add(GUARD) as u32, 64, 2, 32, 128));
    let dm0 = start_and_settle(descriptor);
    check32!(dm0 & DM0_STATE_MASK, DM0_ERROR);
    check32!(cfg_read(DM_SYNDROME) & DM4_CAPTURED, DM4_CAPTURED);
    check_untouched("rejected 2d", GUARD, 1024);
    clear_errors();

    // The same for a destination stride narrower than the width.
    prepare_destination(GUARD, 1024);
    put_descriptor(descriptor, box_descriptor(
        TYPE_2D, BYPASS_BOTH, big_src() as u32, big_dst().add(GUARD) as u32, 64, 2, 128, 32));
    let dm0 = start_and_settle(descriptor);
    check32!(dm0 & DM0_STATE_MASK, DM0_ERROR);
    check_untouched("rejected 2d destination stride", GUARD, 1024);
}

/// A rectangle wider than its stride is an error, whichever stride it is.
fn test_error_width_exceeds_stride() {
    unsafe { with_error_exceptions(rejected_2d_body) }
}

unsafe fn misaligned_body() {
    prepare_source(0, 1024);
    prepare_destination(GUARD, 1024);
    // A 32-byte descriptor must sit on a 32-byte boundary.
    let descriptor = slot(1).add(4);
    for (index, word) in box_descriptor(
        TYPE_2D, BYPASS_BOTH, big_src() as u32, big_dst().add(GUARD) as u32, 16, 2, 64, 64,
    ).iter().enumerate() {
        descriptor.add(index).write(*word);
    }
    release_descriptor(descriptor as *const u8);
    let dm0 = start_and_settle(descriptor);
    check32!(dm0 & DM0_STATE_MASK, DM0_ERROR);
    check32!(cfg_read(DM_SYNDROME) & DM4_CAPTURED, DM4_CAPTURED);
    check_untouched("misaligned descriptor", GUARD, 1024);
}

fn test_error_misaligned_descriptor() {
    unsafe { with_error_exceptions(misaligned_body) }
}

unsafe fn error_pointer_body() {
    let bad = bad_descriptor();
    let dm0 = start_and_settle(bad);
    check32!(dm0, bad as u32 | DM0_ERROR);
    let paused = pause_dma();
    check32!(paused, bad as u32 | DM0_ERROR);
    check32!(cfg_read(DM_STATE), 0);
}

/// DM0 in the error state holds the descriptor the error stopped at, and
/// DMPause returns it.
fn test_error_state_keeps_descriptor_pointer() {
    unsafe { with_error_exceptions(error_pointer_body) }
}

unsafe fn sticky_body() {
    prepare_source(0, 1024);
    prepare_destination(GUARD, 1024);
    let bad = bad_descriptor();
    let good = good_descriptor();
    let dm0 = start_and_settle(bad);
    check32!(dm0 & DM0_STATE_MASK, DM0_ERROR);
    // DMStart, DMLink and DMResume all leave the error state, and its
    // descriptor pointer, as they found it.
    start_dma(good as *const u8);
    check32!(cfg_read(DM_STATE), dm0);
    link_dma(bad as *const u8, good as *const u8);
    check32!(cfg_read(DM_STATE), dm0);
    resume_dma(good as u32);
    check32!(cfg_read(DM_STATE), dm0);
    check_untouched("sticky error", GUARD, 1024);
    clear_errors();

    // With the error cleared a new descriptor runs.
    run_clean("after error", good);
    check_box("after error", 256, GUARD + 256, 16, 2, 64, 64);
}

fn test_error_state_is_sticky() {
    unsafe { with_error_exceptions(sticky_body) }
}

unsafe fn restore_body() {
    let bad = bad_descriptor();
    let dm0 = start_and_settle(bad);
    check32!(dm0 & DM0_STATE_MASK, DM0_ERROR);
    let saved = pause_dma();
    cfg_write(DM_SYNDROME, 0);
    check32!(cfg_read(DM_STATE), 0);
    // Restoring the saved DM0 puts the engine back in the error state.
    resume_dma(saved);
    check32!(cfg_read(DM_STATE), saved);
    check32!(cfg_read(DM_STATE) & DM0_STATE_MASK, DM0_ERROR);
}

/// The error state survives a context save and restore: DMResume of the
/// DM0 that DMPause returned from the error state is the error state again.
fn test_error_state_context_restore() {
    unsafe { with_error_exceptions(restore_body) }
}

unsafe fn exception_body() {
    let bad = bad_descriptor();
    start_dma(bad as *const u8);
    let _ = settle();
    reset_exception_state();
    let _ = poll_dma();
    check32!(get_exception_count(), 1);
    check32!(get_exception_cause(), CAUSE_DMA_ERROR);
    // hexagon-sim raises it again for every DMPoll and DMWait that finds the
    // v85 engine still in the error state; earlier engines raise it once.
    if version() >= 12 {
        let _ = poll_dma();
        check32!(get_exception_count(), 2);
        let _ = wait_dma();
        check32!(get_exception_count(), 3);
    }
}

/// With DM2[9] set an error raises the DMA error exception, which DMPoll
/// reports.
fn test_error_exception() {
    unsafe { with_error_exceptions(exception_body) }
}

unsafe fn syndrome_body() {
    prepare_destination(GUARD, 1024);
    let bad = bad_descriptor();
    let _ = start_and_settle(bad);
    let captured = cfg_read(DM_SYNDROME);
    check32!(captured & DM4_CAPTURED, DM4_CAPTURED);
    // DMPause alone does not clear DM4.
    let _ = pause_dma();
    check32!(cfg_read(DM_SYNDROME), captured);
    // Clearing the captured bit re-arms the register.
    cfg_write(DM_SYNDROME, 0);
    check32!(cfg_read(DM_SYNDROME) & DM4_CAPTURED, 0);
    // And it can be cleared while the error is still pending.
    let _ = start_and_settle(bad);
    check32!(cfg_read(DM_SYNDROME) & DM4_CAPTURED, DM4_CAPTURED);
    cfg_write(DM_SYNDROME, 0);
    check32!(cfg_read(DM_SYNDROME) & DM4_CAPTURED, 0);
    check32!(cfg_read(DM_STATE) & DM0_STATE_MASK, DM0_ERROR);
}

fn test_error_syndrome_register() {
    unsafe { with_error_exceptions(syndrome_body) }
}

// ---------------------------------------------------------------------------
// Threads and privilege
// ---------------------------------------------------------------------------

static THREAD_DONE: AtomicU32 = AtomicU32::new(0);
static THREAD_STATE_BEFORE: AtomicU32 = AtomicU32::new(0xdead);
static THREAD_STATE_AFTER: AtomicU32 = AtomicU32::new(0xdead);
static THREAD_WAIT_STATUS: AtomicU32 = AtomicU32::new(0xdead);

extern "C" fn thread_dma() {
    unsafe {
        THREAD_STATE_BEFORE.store(cfg_read(DM_STATE), Ordering::SeqCst);
        let descriptor = good_descriptor();
        start_dma(descriptor as *const u8);
        THREAD_WAIT_STATUS.store(wait_dma(), Ordering::SeqCst);
        THREAD_STATE_AFTER.store(cfg_read(DM_STATE), Ordering::SeqCst);
    }
    THREAD_DONE.store(1, Ordering::SeqCst);
}

unsafe fn threads_body() {
    prepare_source(0, 1024);
    prepare_destination(GUARD, 1024);
    let bad = bad_descriptor();
    let dm0 = start_and_settle(bad);
    check32!(dm0 & DM0_STATE_MASK, DM0_ERROR);
    THREAD_DONE.store(0, Ordering::SeqCst);
    set_thread_entry(1, Some(thread_dma));
    start_threads(1 << 1);
    let mut spins = 0;
    while THREAD_DONE.load(Ordering::SeqCst) == 0 && spins < 100_000 {
        busy_loop(10);
        spins += 1;
    }
    check32!(THREAD_DONE.load(Ordering::SeqCst), 1);
    // Thread 1 has its own DM0, idle while thread 0's is in error, and runs
    // its own DMA to completion.
    check32!(THREAD_STATE_BEFORE.load(Ordering::SeqCst), 0);
    check32!(THREAD_WAIT_STATUS.load(Ordering::SeqCst), 0);
    check32!(THREAD_STATE_AFTER.load(Ordering::SeqCst), 0);
    check_box("thread 1", 256, GUARD + 256, 16, 2, 64, 64);
    check32!(cfg_read(DM_STATE), dm0);
}

/// Every hardware thread has its own DM0 and its own engine.
fn test_per_thread_engine() {
    unsafe { with_error_exceptions(threads_body) }
}

static USER_DESCRIPTOR: AtomicU32 = AtomicU32::new(0);
static USER_STATUS: AtomicU32 = AtomicU32::new(0xdead);

fn user_mode_dma() {
    unsafe {
        let descriptor = USER_DESCRIPTOR.load(Ordering::SeqCst) as *const u8;
        start_dma(descriptor);
        USER_STATUS.store(wait_dma(), Ordering::SeqCst);
    }
    exit_user_mode();
}

/// DMStart and DMWait are user-mode commands, and the DMA they run needs no
/// more than user permissions.
fn test_user_mode_dma() {
    unsafe {
        prepare_source(0, 1024);
        prepare_destination(GUARD, 1024);
        let descriptor = good_descriptor();
        USER_DESCRIPTOR.store(descriptor as u32, Ordering::SeqCst);
        USER_STATUS.store(0xdead, Ordering::SeqCst);
        reset_exception_state();
        enter_user_mode(user_mode_dma);
        check32!(get_exception_count(), 0);
        check32!(USER_STATUS.load(Ordering::SeqCst), 0);
        check!(descriptor_done(descriptor));
        check_box("user mode", 256, GUARD + 256, 16, 2, 64, 64);
    }
}

// ---------------------------------------------------------------------------
// Permissions
// ---------------------------------------------------------------------------

/// What a DMA that is refused a page must raise: the cause, and the address
/// it was accessing.
struct Refusal {
    cause: u32,
    address: u32,
}

/// The DMA reads the descriptor and the source, and writes the destination
/// and the descriptor's done bit, as the user: the source needs read and
/// user permission, the destination write and user, the descriptor all
/// three.  A page that lacks one makes the DMA raise the matching exception
/// and wait for the page to be fixed; the exception is reported to the
/// thread that issues DMWait.  Permissions the DMA does not use do not
/// matter.
unsafe fn run_permission_case(
    name: &str, source_perm: u32, destination_perm: u32, descriptor_perm: u32,
    refusal: Option<Refusal>,
) {
    unmap_recycled(MISS_SOURCE);
    unmap_recycled(MISS_DESCRIPTOR);
    unmap_recycled(MISS_DESTINATION);
    let map_all = |source: u32, destination: u32, descriptor: u32| {
        tlb_write(make_tlb_hi_4k(ALIAS_SOURCE), make_tlb_lo_4k(MISS_SOURCE, source, true), IDX_ALIAS_SOURCE);
        tlb_write(make_tlb_hi_4k(ALIAS_DESTINATION), make_tlb_lo_4k(MISS_DESTINATION, destination, true), IDX_ALIAS_DESTINATION);
        tlb_write(make_tlb_hi_4k(ALIAS_DESCRIPTOR), make_tlb_lo_4k(MISS_DESCRIPTOR, descriptor, true), IDX_ALIAS_DESCRIPTOR);
        isync();
    };
    map_all(TLB_PERM_XWRU, TLB_PERM_XWRU, TLB_PERM_XWRU);
    let source = ALIAS_SOURCE as *mut u8;
    let destination = ALIAS_DESTINATION as *mut u8;
    let descriptor = ALIAS_DESCRIPTOR as *mut u32;
    fill(source, 256, 0x2b);
    for index in 0..256 {
        destination.add(index).write(SENTINEL);
    }
    put_descriptor(descriptor, box_descriptor(
        TYPE_2D, BYPASS_BOTH, ALIAS_SOURCE, ALIAS_DESTINATION, 64, 2, 128, 128));

    map_all(source_perm, destination_perm, descriptor_perm);
    reset_exception_state();
    start_dma(descriptor as *const u8);
    let mut observed = None;
    for _ in 0..8 {
        let _ = wait_dma();
        if get_exception_count() != 0 && observed.is_none() {
            observed = Some((get_exception_cause(), get_exception_badva()));
            map_all(TLB_PERM_XWRU, TLB_PERM_XWRU, TLB_PERM_XWRU);
        }
        if observed.is_some() || refusal.is_none() {
            map_all(TLB_PERM_XWRU, TLB_PERM_XWRU, TLB_PERM_XWRU);
            if descriptor_done(descriptor) {
                break;
            }
        }
    }
    map_all(TLB_PERM_XWRU, TLB_PERM_XWRU, TLB_PERM_XWRU);
    match (&observed, &refusal) {
        (None, None) => {}
        (Some((cause, address)), Some(want)) => {
            if *cause != want.cause || *address != want.address {
                fail!("{}: exception cause {:#x} at {:#x}, expected cause {:#x} at {:#x}",
                      name, cause, address, want.cause, want.address);
            }
        }
        (None, Some(want)) => {
            fail!("{}: no exception, expected cause {:#x} at {:#x}", name, want.cause, want.address);
        }
        (Some((cause, address)), None) => {
            fail!("{}: unexpected exception cause {:#x} at {:#x}", name, cause, address);
        }
    }
    // Once the page is fixed the DMA finishes the job.
    if !descriptor_done(descriptor) {
        fail!("{}: descriptor not done", name);
    }
    for row in 0..2usize {
        for column in 0..64usize {
            if destination.add(row * 128 + column).read() != source.add(row * 128 + column).read() {
                fail!("{}: row {} column {} not copied", name, row, column);
                return;
            }
        }
    }
    clear_errors();
    tlb_invalidate(IDX_ALIAS_SOURCE);
    tlb_invalidate(IDX_ALIAS_DESCRIPTOR);
    tlb_invalidate(IDX_ALIAS_DESTINATION);
}

fn test_permission_faults() {
    unsafe {
        let source = ALIAS_SOURCE;
        let destination = ALIAS_DESTINATION;
        let descriptor = ALIAS_DESCRIPTOR;
        // XWRU bits: execute 8, write 4, read 2, user 1.
        let no_read = 0b1101;
        let no_write = 0b1011;
        let no_user = 0b1110;
        let only_read_user = TLB_PERM_RU;
        run_permission_case("source without read", 0b1001, TLB_PERM_XWRU, TLB_PERM_XWRU,
            Some(Refusal { cause: CAUSE_DMA_NO_READ, address: source }));
        run_permission_case("source without user", no_user, TLB_PERM_XWRU, TLB_PERM_XWRU,
            Some(Refusal { cause: CAUSE_DMA_NO_USER_READ, address: source }));
        run_permission_case("destination without write", TLB_PERM_XWRU, only_read_user, TLB_PERM_XWRU,
            Some(Refusal { cause: CAUSE_DMA_NO_WRITE, address: destination }));
        run_permission_case("destination without user", TLB_PERM_XWRU, no_user, TLB_PERM_XWRU,
            Some(Refusal { cause: CAUSE_DMA_NO_USER_WRITE, address: destination }));
        run_permission_case("descriptor without read", TLB_PERM_XWRU, TLB_PERM_XWRU, no_read,
            Some(Refusal { cause: CAUSE_DMA_NO_READ, address: descriptor }));
        run_permission_case("descriptor without write", TLB_PERM_XWRU, TLB_PERM_XWRU, only_read_user,
            Some(Refusal { cause: CAUSE_DMA_NO_WRITE, address: descriptor }));
        run_permission_case("descriptor without user", TLB_PERM_XWRU, TLB_PERM_XWRU, no_user,
            Some(Refusal { cause: CAUSE_DMA_NO_USER_READ, address: descriptor }));
        // A source needs no write permission, nor a destination read.
        run_permission_case("source read-only", no_write, TLB_PERM_XWRU, TLB_PERM_XWRU, None);
        run_permission_case("destination write-only", TLB_PERM_XWRU, no_read, TLB_PERM_XWRU, None);
    }
}

fn dma_version() -> u32 {
    let version = read_cfgtable_field(CFGTABLE_DMA_VERSION);
    if version != 0 {
        return version;
    }
    expected_dma_version_from_rev()
}

fn expected_dma_version_from_rev() -> u32 {
    match isa_version() {
        0x68 => 1,
        0x73 => 2,
        0x75 => 4,
        0x79 => 6,
        0x81 => 8,
        0x85 => 12,
        _ => 0,
    }
}

fn test_version_discovery() {
    let reported = read_cfgtable_field(CFGTABLE_DMA_VERSION);
    let expected = expected_dma_version_from_rev();

    check32!(reported, expected);
}

#[no_mangle]
pub extern "C" fn rust_main() -> i32 {
    let version = dma_version();
    VERSION.store(version, Ordering::Relaxed);
    test_suite_begin("DMA");
    check!(version != 0);
    println!("DMA version {}, REV 0x{:08x}", version, read_rev());
    run_test("version discovery", test_version_discovery);
    run_test("DM2 reset value", test_dm2_reset_value);
    run_test("idle commands", test_idle_commands);
    run_test("resume idle state", test_resume_idle_state);
    run_test("null commands", test_null_commands);
    run_test("DM0 matches DMPoll", test_dm0_matches_poll);
    run_test("DM1 reserved", test_dm1_reserved);
    run_test("DM2 readback", test_dm2_readback);
    run_test("monitor commands are privileged", test_monitor_commands_are_privileged);
    run_test("linked blocks", test_linked_blocks);
    run_test("DMLink writes next pointer", test_link_writes_next_pointer);
    run_test("order bit", test_order_bit);
    run_test("long chain", test_long_chain);
    run_test("strided blocks", test_strided_blocks);
    run_test("standard 2D", test_standard_2d);
    run_test("2D shapes", test_shapes_2d);
    run_test("DLBC masked when disabled", test_dlbc_masked_when_disabled);
    run_test("descriptor translation miss", test_descriptor_translation_miss);
    run_test("payload translation miss", test_payload_translation_miss);
    run_test("permission faults", test_permission_faults);
    run_test("user mode DMA", test_user_mode_dma);
    run_test("per-thread engine", test_per_thread_engine);
    run_test("error state", test_error_state);
    run_test("error: width exceeds stride", test_error_width_exceeds_stride);
    run_test("error: misaligned descriptor", test_error_misaligned_descriptor);
    run_test("error state keeps descriptor pointer", test_error_state_keeps_descriptor_pointer);
    run_test("error state is sticky", test_error_state_is_sticky);
    run_test("error state context restore", test_error_state_context_restore);
    run_test("error exception", test_error_exception);
    run_test("error syndrome register", test_error_syndrome_register);
    if version >= 2 {
        run_test("constant fill", test_constant_fill);
        run_test("zero stride", test_zero_stride);
        run_test("gather", test_gather);
        run_test("L2 fetch", test_l2_fetch);
    }
    if version >= 4 {
        run_test("wide 2D shapes", test_shapes_wide);
        run_test("wide 2D dimensions", test_wide_dimensions);
    }
    if version >= 6 {
        run_test("peripheral command", test_peripheral_command);
    }
    if version >= 8 {
        run_test("39-bit 2D shapes", test_shapes_2d_extended);
        run_test("39-bit wide 2D shapes", test_shapes_wide_extended);
        run_test("39-bit gather", test_gather_extended);
    }
    test_suite_end() as i32
}
