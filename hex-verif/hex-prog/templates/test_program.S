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
// init values (the minimizer zeroes the lines below)
{% for entry in init_regs -%}
    { r{{ entry.num }} = ##0x{{ entry.hex }} }
{% endfor -%}
    { p0 = cmp.eq(r0,r0) }
    { p1 = cmp.gt(r0,r1) }
    { p2 = cmp.eq(r2,r3) }
    { p3 = cmp.gt(r4,r5) }
    { r28 = #{{ num_iterations }} }
    { r27 = ##mem_region }
{% if hvx_mem -%}
    { r26 = ##hvx_mem_region+4096 }
{% endif -%}
{% if hvx -%}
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
    .space 64
crc_save:
    .space 24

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
