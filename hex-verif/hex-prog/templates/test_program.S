// Auto-generated Hexagon test program
// Do not edit manually

.text
.globl main
.type main, @function
main:
    { allocframe(#64) }
    { memd(r29+#56) = r17:16 }
    { memd(r29+#48) = r19:18 }
    { memd(r29+#40) = r21:20 }
    { memd(r29+#32) = r23:22 }
    { memd(r29+#24) = r25:24 }
    { memd(r29+#16) = r27:26 }
{% if threads > 1 -%}
// Start the extra hardware threads before `init` (thread_create clobbers
// r28) and wait for them: their results are in memory by the first checkpoint.
{% for t in 1..threads -%}
    { r0 = ##thread_main }
    { r1 = ##tstack+{{ t * 4096 - 64 }} }
    { r2 = #{{ t }} }
    { r3 = #{{ t }} }
    { call thread_create }
{% endfor -%}
    { r0 = #{{ thread_mask }} }
    { call thread_join }
{% endif -%}
    { call init }
    { call body }
    { r17:16 = memd(r29+#56) }
    { r19:18 = memd(r29+#48) }
    { r21:20 = memd(r29+#40) }
    { r23:22 = memd(r29+#32) }
    { r25:24 = memd(r29+#24) }
    { r27:26 = memd(r29+#16) }
    { r0 = #0 }
    { dealloc_return }

.globl init
.type init, @function
init:
{% if hlx -%}
// Enable the HLX coprocessor (CCR.XE3).
    { r0 = ccr }
    { r0 = setbit(r0,#28) }
    { ccr = r0 }
{% endif -%}
{% if hmx -%}
// Enable the HMX coprocessor (SSR.XE2).
    { r0 = ssr }
    { r0 = setbit(r0,#26) }
    { ssr = r0 }
{% endif -%}
{% if hlx || hmx -%}
    { isync }
{% endif -%}
{% if hlx -%}
// HLX memory accesses must be in VTCM: copy the seed-derived initial values
// there, then load L0-L14 from the copy. L15 is the scratch register of
// `hlx_dump_all`.
    { r0 = ##hlx_src }
    { r1 = ##{{ hlx_init_addr }} }
    { r4 = #{{ 15 * 2048 / 8 }} }
.Lhlx_copy:
    { r3:2 = memd(r0++#8) ; r4 = add(r4,#-1) }
    { memd(r1++#8) = r3:2 ; p0 = cmp.gt(r4,#0) }
    { if (p0) jump .Lhlx_copy }
// The checksummed dump area starts out as zeros: VTCM contents at reset are
// implementation-defined.
    { r1 = ##{{ hlx_dump_addr }} }
    { r3:2 = combine(#0,#0) ; r4 = #{{ 23 * 2048 / 8 }} }
.Lhlx_zero:
    { memd(r1++#8) = r3:2 ; r4 = add(r4,#-1) }
    { p0 = cmp.gt(r4,#0) }
    { if (p0) jump .Lhlx_zero }
    { r0 = ##{{ hlx_init_addr }} }
{% for k in 0..15 -%}
    { L{{ k }}.tmp = mem(r0) ; L{{ k }} = or(L{{ k }},L{{ k }}) }
    { r0 = add(r0,#2048) }
{% endfor -%}
{% endif -%}
{% if hmx -%}
// The HMX window: seed data for the operands, zeros for the results.
    { r0 = ##hmx_src }
    { r1 = ##{{ hmx_base }} }
    { r4 = #{{ hmx_image_dwords }} }
.Lhmx_copy:
    { r3:2 = memd(r0++#8) ; r4 = add(r4,#-1) }
    { memd(r1++#8) = r3:2 ; p0 = cmp.gt(r4,#0) }
    { if (p0) jump .Lhmx_copy }
    { r3:2 = combine(#0,#0) ; r4 = #{{ hmx_zero_dwords }} }
.Lhmx_zero:
    { memd(r1++#8) = r3:2 ; r4 = add(r4,#-1) }
    { p0 = cmp.gt(r4,#0) }
    { if (p0) jump .Lhmx_zero }
{% endif -%}
{% if vtcm_window > 0 -%}
// VTCM contents at reset are implementation-defined (hexagon-sim and QEMU
// differ), and the checkpoint checksums the window: write it explicitly.
    { r0 = ##{{ vtcm_base }} }
    { r1 = #{{ vtcm_window }} }
    { r3:2 = combine(##0x9e3779b9,#-1) }
.Lvtcm_init:
    { memd(r0++#8) = r3:2 ; r1 = add(r1,#-1) }
    { r3 = add(r3,#0x61c8) }
    { p0 = cmp.gt(r1,#0) }
    { if (p0) jump .Lvtcm_init }
{% endif -%}
{{ state_code }}// init values (the minimizer zeroes the lines below)
{% for entry in init_regs -%}
    { r{{ entry.num }} = ##0x{{ entry.hex }} }
{% endfor -%}
{% if !state_preds -%}
    { p0 = cmp.eq(r0,r0) }
    { p1 = cmp.gt(r0,r1) }
    { p2 = cmp.eq(r2,r3) }
    { p3 = cmp.gt(r4,r5) }
{% endif -%}
    { r28 = #{{ num_iterations }} }
    { r27 = ##mem_region }
{% if hvx_mem -%}
    { r26 = ##hvx_mem_region+4096 }
{% endif -%}
{% if hvx && !state_vecs -%}
    { v0 = vsplat(r0) }
    { v1 = vsplat(r1) }
    { v2 = vsplat(r2) }
    { v3 = vsplat(r3) }
{% endif -%}
    { jumpr r31 }

.globl body
.type body, @function
body:
    { allocframe(#0) }
.Lbody_loop:
    { call steps }
{% if hlx -%}
    { call hlx_dump_all }
{% endif -%}
    { call crc_all }
// The harness stops here once per iteration: `steps` has run and the
// memory checksums in `mem_crc` are up to date.
.globl checkpoint
checkpoint:
{{ dump_code }}    { r28 = add(r28,#-1) }
    { if (r28 != #0) jump:t .Lbody_loop }
    { dealloc_return }

.globl steps
.type steps, @function
steps:
{% if framed -%}
    { allocframe(#8) }
{% endif -%}
{% for pkt in packets -%}
{{ pkt }}
{% endfor -%}
.globl test_end
test_end:
{% if framed -%}
    { dealloc_return }
{% else -%}
    { jumpr r31 }
{% endif -%}
{% for f in functions -%}
{{ f }}
{% endfor -%}
{% if threads > 1 -%}

// Entry point of the extra hardware threads: r0 = thread index (1..).
// Runs its own register-only packets from its own initial registers, bumps a
// shared counter with locked accesses, dumps r0-r27, p3:0 and usr into
// `thread_dump` and stops.
.globl thread_main
.type thread_main, @function
thread_main:
    { r28 = r0 }
    { r1 = #0 }
    { usr = r1 }
    { r27 = ##thread_init }
    { r27 = addasl(r27,r28,#7) }
    { r27 = add(r27,#-128) }
{% for k in 0..13 -%}
    { r{{ 2 * k + 1 }}:{{ 2 * k }} = memd(r27+#{{ 8 * k }}) }
{% endfor -%}
    { r26 = memw(r27+#104) }
    { r27 = memw(r27+#108) }
    { p0 = cmp.eq(r0,r0) }
    { p1 = cmp.gt(r0,r1) }
    { p2 = cmp.eq(r2,r3) }
    { p3 = cmp.gt(r4,r5) }
{% for pkt in thread_packets -%}
{{ pkt }}
{% endfor -%}
    { r28 = add(r28,#-1) }
    { r28 = asl(r28,#7) }
    { r28 = add(r28,##thread_dump) }
{% for k in 0..14 -%}
    { memd(r28+#{{ 8 * k }}) = r{{ 2 * k + 1 }}:{{ 2 * k }} }
{% endfor -%}
    { r0 = p3:0 }
    { memw(r28+#112) = r0 }
    { r0 = usr }
    { memw(r28+#116) = r0 }
    { r2 = ##shared_counter }
    { r3 = #50 }
.Lthr_inc:
    { r0 = memw_locked(r2) }
    { r0 = add(r0,#1) }
    { memw_locked(r2,p0) = r0 }
    { if (!p0) jump .Lthr_inc }
    { r3 = add(r3,#-1) }
    { p0 = cmp.gt(r3,#0) }
    { if (p0) jump .Lthr_inc }
    { jump thread_stop }
{% endif -%}

{% if hlx -%}
// Copy L0-L14 to the VTCM dump area and checksum the 2 KiB blocks of that
// area (the registers, then the scratch vectors of the `hlx_mem` blocks) into
// `hlx_crc`, one word each. Preserves every register but r31 and L15.
.globl hlx_dump_all
.type hlx_dump_all, @function
hlx_dump_all:
    { memd(##hlx_save) = r1:0 }
    { memd(##hlx_save+8) = r3:2 }
    { memd(##hlx_save+16) = r5:4 }
    { memd(##hlx_save+24) = r7:6 }
    { r0 = ##{{ hlx_dump_addr }} }
{% for k in 0..15 -%}
    { L15 = or(L{{ k }},L{{ k }}) ; mem(r0) = L15.new }
    { r0 = add(r0,#2048) }
{% endfor -%}
    { r0 = ##{{ hlx_dump_addr }} }
    { r6 = ##hlx_crc }
    { r7 = #{{ hlx_crc_words }} }
.Lhlx_crc_blk:
    { r1 = #256 ; r2 = #0 ; r3 = #0 }
.Lhlx_crc_dw:
    { r5:4 = memd(r0++#8) ; r1 = add(r1,#-1) }
    { r2 = add(r2,r4) ; r3 = add(r3,r5) }
    { r2 = rol(r2,#5) ; r3 = rol(r3,#7) }
    { if (r1 != #0) jump:t .Lhlx_crc_dw }
    { r2 = add(r2,r3) ; r7 = add(r7,#-1) }
    { memw(r6++#4) = r2 }
    { if (r7 != #0) jump:t .Lhlx_crc_blk }
    { r1:0 = memd(##hlx_save) }
    { r3:2 = memd(##hlx_save+8) }
    { r5:4 = memd(##hlx_save+16) }
    { r7:6 = memd(##hlx_save+24) }
    { jumpr r31 }

{% endif -%}
// Checksum the data regions into `mem_crc` (two words per region),
// preserving every register but r31.
.globl crc_all
.type crc_all, @function
crc_all:
    { memd(##crc_save) = r1:0 }
    { memd(##crc_save+8) = r3:2 }
    { memd(##crc_save+16) = r5:4 }
{% for r in crc_regions -%}
    { r0 = ##{{ r.sym }} }
    { r1 = ##{{ r.dwords }} }
    { r2 = #0 ; r3 = #0 }
.Lcrc_{{ loop.index0 }}:
    { r5:4 = memd(r0++#8) ; r1 = add(r1,#-1) }
    { r2 = add(r2,r4) ; r3 = add(r3,r5) }
    { r2 = rol(r2,#5) ; r3 = rol(r3,#7) }
    { if (r1 != #0) jump:t .Lcrc_{{ loop.index0 }} }
    { memw(##mem_crc+{{ r.slot * 8 }}) = r2 }
    { memw(##mem_crc+{{ r.slot * 8 + 4 }}) = r3 }
{% endfor -%}
    { r1:0 = memd(##crc_save) }
    { r3:2 = memd(##crc_save+8) }
    { r5:4 = memd(##crc_save+16) }
    { jumpr r31 }

.data
{{ dump_data }}.balign 8
.globl mem_crc
mem_crc:
    .space {{ crc_words * 4 }}
{% if hlx -%}
// One checksum word per 2 KiB block of the HLX dump area, read together with
// `mem_crc` by the harness (contiguous).
.globl hlx_crc
hlx_crc:
    .space {{ hlx_crc_words * 4 }}
{% endif -%}
{% if threads > 1 -%}
// Read together with `mem_crc` by the harness (contiguous).
.globl thread_dump
thread_dump:
    .space {{ (threads - 1) * 128 }}
.globl shared_counter
shared_counter:
    .word 0
    .word 0
.balign 16
tstack:
    .space {{ threads * 4096 }}
.balign 8
thread_init:
{% for t in thread_init -%}
{% for w in t.words -%}
    .word {{ w }}
{% endfor -%}
    .space 16
{% endfor -%}
{% endif -%}
.balign 8
crc_save:
    .space 24
{% if hlx -%}
.balign 8
hlx_save:
    .space 32
.balign 8
.globl hlx_src
hlx_src:
    .set lcg3, {{ hlx_seed }}
    .rept {{ 15 * 2048 / 4 }}
    .word lcg3
    .set lcg3, (lcg3 * 1664525 + 1013904223) & 0xffffffff
    .endr
{% endif -%}
{% if hmx -%}
.balign 8
.globl hmx_src
hmx_src:
{{ hmx_data }}
{% endif -%}
{% if !dma_data.is_empty() -%}
{{ dma_data }}
{% endif -%}
{{ state_data }}
// 64 KiB-aligned so bit-reversed addressing stays inside the region.
.balign 65536
.globl mem_region
mem_region:
    .set lcg, 0x2545f491
    .rept 16384
    .word lcg
    .set lcg, (lcg * 1664525 + 1013904223) & 0xffffffff
    .endr
{% if hvx || hvx_mem -%}

.balign 4096
.globl hvx_mem_region
hvx_mem_region:
    .set lcg2, 0x1badb002
    .rept 65536
    .word lcg2
    .set lcg2, (lcg2 * 1664525 + 1013904223) & 0xffffffff
    .endr
{% endif -%}
