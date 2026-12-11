/*
 * Copyright (c) Qualcomm Technologies, Inc. and/or its subsidiaries.
 * SPDX-License-Identifier: BSD-3-Clause-Clear
 */

#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static int err;
#include "hex_test.h"
#include "hmx_ref.h"

#define __HVXDBL__ 1
#include <hexagon_standalone.h>

uint8_t activations[2048] __attribute__((aligned(2048)));
int32_t bias[64] __attribute__((aligned(256)));
int8_t weights[128] __attribute__((aligned(128)));

#define OUTPUT_SZ 2048

/* Configuration table offsets */
#define CFG_COPROC_PRESENT 0x30
#define CFG_VTCM_BASE 0x38
#define CFG_HMX_INT8_RATE 0x78
#define CFG_HMX_FP16_RATE 0x7c
#define CFG_COPROC_HMX (1 << 2)

/* Exit status when the core has no HMX unit and nothing was tested */
#define EXIT_SKIP 77

_Static_assert(sizeof(reference) == OUTPUT_SZ, "short reference data");
_Static_assert(sizeof(f8_reference) == OUTPUT_SZ, "short reference data");

uint8_t *vtcm;
uint8_t *va_vtcm = (uint8_t *)0xf0000000;

static uint32_t read_cfg_table(uint32_t offset)
{
    uint32_t val;
    asm volatile("r1 = cfgbase\n"
                 "r1 = asl(r1, #5)\n"
                 "%0 = memw_phys(%1, r1)\n"
                 : "=r"(val)
                 : "r"(offset)
                 : "r1");
    return val;
}

uint8_t *get_vtcm_base()
{
    return (uint8_t *)(read_cfg_table(CFG_VTCM_BASE) << 16);
}

#ifndef HMX_EXPECT_FAULT
/*
 * Newer cores flag HMX in the coprocessor mask.  Older ones leave that bit
 * clear and only report a non-zero INT8 rate.
 */
static int have_hmx(void)
{
    return (read_cfg_table(CFG_COPROC_PRESENT) & CFG_COPROC_HMX) ||
           read_cfg_table(CFG_HMX_INT8_RATE) != 0;
}

/* The revisions the reference data has been checked against */
static int have_reference_data(uint32_t arch_rev)
{
    switch (arch_rev) {
    case 0x68:
    case 0x69:
    case 0x73:
    case 0x75:
    case 0x79:
    case 0x81:
    case 0x85:
        return 1;
    default:
        return 0;
    }
}
#endif

void do_mxclracc()
{
    asm volatile("mxclracc\n");
}

static uint32_t get_arch_rev(void)
{
    uint32_t rev;
    asm volatile("%0 = rev\n" : "=r"(rev));
    return rev & 0xff;
}

void do_bias_mxmem2(uintptr_t bias_vtcm)
{
    asm volatile("bias = mxmem2(%0)\n" : : "r"(bias_vtcm));
}

void do_activation_weight(uintptr_t activations_vtcm,
                          unsigned activations_range, uintptr_t weights_vtcm,
                          unsigned weights_range)
{
   asm volatile("{\n"
                "    activation.ub = mxmem(%0,%1):cm\n"
                "    weight.b = mxmem(%2,%3)\n"
                "}\n"
                :
                : "r"(activations_vtcm), "r"(activations_range),
                  "r"(weights_vtcm), "r"(weights_range));
}

void do_mxmem_after_cm_sat_ub(uintptr_t output_vtcm, unsigned spatialMask)
{
    asm volatile("mxmem(%0,%1):after:cm:sat.ub = acc\n"
                 :
                 : "r"(output_vtcm), "r"(spatialMask));
}

/* F8 needs v81; the rest of the test is built for older cores too. */
__attribute__((target("arch=hexagonv81")))
void do_cvt_and_mxmem_f8(uintptr_t output_vtcm, unsigned spatialMask)
{
    asm volatile("r0 = #0\n"
                 "cvt.f8 = acc(r0)\n"
                 "mxmem(%0,%1).f8 = cvt\n"
                 :
                 : "r"(output_vtcm), "r"(spatialMask)
                 : "r0");
}

int main()
{
    assert((uintptr_t)activations % 2048 == 0);
    for (int i = 0; i < ARRAY_SIZE(activations); i++) {
        activations[i] = i % 2;
    }

    assert((uintptr_t)weights % 128 == 0);
    for (int i = 0; i < ARRAY_SIZE(weights); i++) {
        weights[i] = i;
    }

    assert((uintptr_t)bias % 256 == 0);
    for (int i = 0; i < ARRAY_SIZE(bias); i++) {
        bias[i] = i << 10;
    }

    unsigned dY = 0;
    unsigned dW = 0;
    unsigned channelStop = 3;
    unsigned spatialMask = 0xe0;
    unsigned activations_range = dY | spatialMask | channelStop;
    unsigned weights_range = dW;
    unsigned vtcmPageSize = 4 * 1024 * 1024;
    unsigned pageSizeEnum = 32;
    unsigned perms = 7;
    unsigned cachability = 6;
    unsigned asid = 0;
    unsigned aa = 0;
    unsigned vg = 3;
    uint32_t arch_rev = get_arch_rev();

    /*
     * neg-no-hmx is this file built to run into the fault on a core without
     * HMX, so it must not check first.
     */
#ifndef HMX_EXPECT_FAULT
    if (!have_hmx()) {
        puts("SKIP: no HMX unit");
        return EXIT_SKIP;
    }
    if (!have_reference_data(arch_rev)) {
        printf("FAIL: no HMX reference data for v%lx\n", arch_rev);
        return 1;
    }
#endif

    vtcm = get_vtcm_base();
    add_translation_extended(1, va_vtcm, (uint64_t)vtcm, pageSizeEnum, perms,
                             cachability, asid, aa, vg);
    add_translation_extended(2, va_vtcm + vtcmPageSize,
                             (uint64_t)(vtcm + vtcmPageSize), pageSizeEnum,
                             perms, cachability, asid, aa, vg);
    printf("vtcm at  %p\n", vtcm);

    /* acquire HMX coprocessor */
    asm volatile("R6=SSR\n"
                 "R6=setbit(R6, #26)\n"
                 "SSR = R6\n"
                 "{ nop; }\n"
                 "{ nop; }\n"
                 "isync;\n"
                 :
                 :
                 : "r6");

    uint8_t *activations_vtcm = va_vtcm;
    uint8_t *output_vtcm = activations_vtcm + sizeof(activations);
    uint8_t *bias_vtcm = output_vtcm + OUTPUT_SZ;
    uint8_t *weights_vtcm = bias_vtcm + sizeof(bias);

    assert((uintptr_t)activations_vtcm % 2048 == 0);
    assert((uintptr_t)output_vtcm % 2048 == 0);
    assert((uintptr_t)weights_vtcm % 128 == 0);
    assert((uintptr_t)bias_vtcm % 256 == 0);

    memcpy(activations_vtcm, activations, sizeof(activations));
    memcpy(weights_vtcm, weights, sizeof(weights));
    memcpy(bias_vtcm, bias, sizeof(bias));

    do_mxclracc();
    do_bias_mxmem2((uintptr_t)bias_vtcm);
    do_activation_weight((uintptr_t)activations_vtcm, activations_range,
                         (uintptr_t)weights_vtcm, weights_range);

    memset(output_vtcm, 0, OUTPUT_SZ);
    do_mxmem_after_cm_sat_ub((uintptr_t)output_vtcm, spatialMask);
    for (int i = 0; i < OUTPUT_SZ; i++) {
        check32(output_vtcm[i], reference[i]);
    }

    /* Some v81 cores have an HMX unit with no floating point */
    if (arch_rev >= 0x81 && read_cfg_table(CFG_HMX_FP16_RATE) != 0) {
        do_mxclracc();
        memset(output_vtcm, 0, OUTPUT_SZ);
        do_cvt_and_mxmem_f8((uintptr_t)output_vtcm, spatialMask);
        for (int i = 0; i < OUTPUT_SZ; i++) {
            check32(output_vtcm[i], f8_reference[i]);
        }
    } else {
        puts("no HMX F8 on this core: convert not tested");
    }

    puts(err ? "FAIL" : "PASS");
    return err;
}
