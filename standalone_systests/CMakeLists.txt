cmake_minimum_required(VERSION 3.16)
project(HexagonStandaloneSysTests C ASM)

# Set default values for toolchain variables if not already set
if(NOT HEXAGON_ARCH)
    set(HEXAGON_ARCH "v68" CACHE STRING "Hexagon DSP version")
endif()

# SDK version for install paths
set(SDK_VERSION "6.7.0.0" CACHE STRING "Hexagon SDK version")
set(HEXAGON_TOOLS_VER "21.0.04" CACHE STRING "Hexagon tools version")

# Determine install subdirectory based on build type
set(INSTALL_SUBDIR "StandaloneSysTests_${SDK_VERSION}_${HEXAGON_ARCH}")

# Add architecture-specific flags to all targets
if(HEXAGON_ARCH)
    add_compile_options(-m${HEXAGON_ARCH})
    add_link_options(-m${HEXAGON_ARCH})
endif()

# Only build for Standalone OS toolchain
if(NOT CMAKE_SYSTEM_NAME STREQUAL "StandaloneOS")
    message(FATAL_ERROR "Standalone system tests only support StandaloneOS toolchain. Current system: ${CMAKE_SYSTEM_NAME}")
endif()

# Include directories
include_directories(${CMAKE_CURRENT_SOURCE_DIR}/include)
# Add parent directory to include path for "../hex_test.h" references
include_directories(${CMAKE_CURRENT_SOURCE_DIR})

# Add toolchain-specific includes
if(DEFINED HEXAGON_COMMON_INCLUDES)
    include_directories(${HEXAGON_COMMON_INCLUDES})
endif()

# Add SDK header paths
if(DEFINED HEXAGON_TOOLS_ROOT)
    include_directories(${HEXAGON_TOOLS_ROOT}/target/hexagon/include)
endif()

# Programs that should have main functions (standalone executables)
set(HLX_PROGRAMS
    hlx_sys_ccr
    hlx_sys_enable
    hlx_sys_persist
    hlx_sys_vsp
    hlx_sys_vtcm
)

set(STANDALONE_PROGRAMS
    access
    badva
    bestwait
    checkforpriv
    ciad-siad
    dirent
    double_ex
    fastint
    fastl2vic
    float_excp
    fopen
    framelimit
    ftrunc
    getcwd
    gregs
    hmx
    ${HLX_PROGRAMS}
    hsv39_tlb
    hvx_64b
    hvx_ext
    hvx-multi
    hvx_nocoproc
    inf-loop
    int_range
    invalid_hmx
    invalid_insn_for_rev
    invalid_opcode
    k0lock-syscfg
    k0lock
    k0locklock
    levelint
    llsc_on_excp
    lock_timer_test
    lock_verify
    memcpy
    mmu_asids
    mmu_cacheops
    mmu_multi_tlb
    mmu_overlap
    mmu_page_size
    mmu_permissions
    mttcg_imask
    mttcg_tlb
    multiple_writes
    nmi_cross_thread
    pend_wake_wait
    pendalot
    pcycle
    packet_tests
    pmu
    qfloat_test
    qtimer
    qtimer_test
    reg-reads
    reg-writes
    rev
    semihost
    standalone_hw
    standalone_vec
    start
    swi
    swi2
    swi_fs
    swi_touch_memory
    swi_wait
    sys_atomics
    sys_reg_mut
    test-thread
    thread_scheduling
    timer_reg
    tlblock
    tlblocklock
    udma
    unaligned
    vid-group
    vid_reg
    vm_test
    vtcm_error
    # vwctrl                 # Disabled: missing Q6_mxmem2_bias_A intrinsic
    sa8797p_nsp_multicore
)

# Support/utility source files that are not main programs
set(SUPPORT_SOURCES
    src/thread_common.c
    src/util.c
    src/mcw.c
)

# Assembly files needed for some programs
set(COMMON_ASM_SOURCES
    src/boot.S
    src/dummy_mutex.S
    src/hvx-multi-asm.S
    src/monitor_insts.S
    src/simple-assign.S
    src/single_step_asm.S
    src/tlb-miss-tlblock.S
)

# Create a support library with common functionality
add_library(systest_support STATIC ${SUPPORT_SOURCES})
target_include_directories(systest_support PUBLIC ${CMAKE_CURRENT_SOURCE_DIR}/include)

# Function to build a standalone system test
function(add_systest_program PROGRAM_NAME)
    # Check if source file exists
    set(SOURCE_FILE src/${PROGRAM_NAME}.c)
    if(EXISTS ${CMAKE_CURRENT_SOURCE_DIR}/${SOURCE_FILE})
        # Create executable
        add_executable(${PROGRAM_NAME} ${SOURCE_FILE})

        # Link with support library and system libraries
        target_link_libraries(${PROGRAM_NAME}
            systest_support
            hexagon
        )

        # Set output properties
        set_target_properties(${PROGRAM_NAME} PROPERTIES
            RUNTIME_OUTPUT_DIRECTORY ${CMAKE_BINARY_DIR}/bin
            OUTPUT_NAME ${PROGRAM_NAME}
        )

        # Install the executable
        install(TARGETS ${PROGRAM_NAME}
            RUNTIME DESTINATION ${INSTALL_SUBDIR}/bin
        )

        message(STATUS "Added system test: ${PROGRAM_NAME}")
    else()
        message(WARNING "Source file not found for program: ${PROGRAM_NAME} (${SOURCE_FILE})")
    endif()
endfunction()

# Build all standalone programs
foreach(PROGRAM ${STANDALONE_PROGRAMS})
    add_systest_program(${PROGRAM})
endforeach()

target_compile_options(packet_tests PRIVATE -O2 -mv85 -mhmx -mhlx
    -mhvx -mhvx-length=128B)
target_link_options(packet_tests PRIVATE -mv85)

# Keep the inline assembly intrinsics at the same optimization level as QEMU's
# TCG tests. The compiler does not track their L-register state.
set(HLX_PACKAGE_FILES "")
foreach(PROGRAM ${HLX_PROGRAMS})
    target_compile_options(${PROGRAM} PRIVATE -O0 -mv85 -mhlx)
    target_link_options(${PROGRAM} PRIVATE -mv85)
    list(APPEND HLX_PACKAGE_FILES bin/${PROGRAM})
endforeach()

find_program(GZIP_EXECUTABLE gzip)
if(NOT GZIP_EXECUTABLE)
    message(FATAL_ERROR "gzip is required to package the HLX system tests")
endif()

add_custom_target(package_hlx_systests
    COMMAND ${CMAKE_COMMAND} -E tar cf
        ${CMAKE_BINARY_DIR}/hlx_systests.tar
        --format=gnutar "--mtime=1970-01-01 00:00:00 UTC"
        ${HLX_PACKAGE_FILES}
    COMMAND ${GZIP_EXECUTABLE} -n -f ${CMAKE_BINARY_DIR}/hlx_systests.tar
    WORKING_DIRECTORY ${CMAKE_BINARY_DIR}
    DEPENDS ${HLX_PROGRAMS}
    COMMENT "Packaging HLX standalone system tests"
    VERBATIM
)

# standalone_hw needs the test_set_prio symbol from monitor_insts.S.
if(TARGET standalone_hw)
    target_sources(standalone_hw PRIVATE src/monitor_insts.S)
endif()

# mmu_permissions and mmu_cacheops need dummy_mutex.S to bypass the
# CRT0 mutex implementation; sys_Mtxlock reads htid in user mode and
# crashes under QEMU's privilege check.
if(TARGET mmu_permissions)
    target_sources(mmu_permissions PRIVATE src/dummy_mutex.S)
endif()

if(TARGET mmu_cacheops)
    target_sources(mmu_cacheops PRIVATE src/dummy_mutex.S)
endif()

# hsv39_tlb uses tlbp with a 64-bit register pair (Y2_tlbpp), which requires
# -mv81 or higher even though the rest of the test suite targets v68.
if(TARGET hsv39_tlb)
    target_compile_options(hsv39_tlb PRIVATE -mv81)
    target_link_options(hsv39_tlb PRIVATE -mv81)
endif()

# QEMU builds both hmx and neg-no-hmx from hmx.c with HMX enabled.
# The negative behavior is selected at QEMU runtime by not using a
# coprocessor-enabled machine, not by compiling without -mhmx.
# neg-no-hmx also leaves out the check for an HMX unit, so that it faults.
set(HMX_FLAGS -mhmx -mv81)

if(TARGET hmx)
    target_compile_options(hmx PRIVATE ${HMX_FLAGS})
    target_link_options(hmx PRIVATE ${HMX_FLAGS})
endif()

if(EXISTS ${CMAKE_CURRENT_SOURCE_DIR}/src/hmx.c)
    add_executable(neg-no-hmx src/hmx.c)
    target_link_libraries(neg-no-hmx
        systest_support
        hexagon
    )
    target_compile_options(neg-no-hmx PRIVATE ${HMX_FLAGS})
    target_compile_definitions(neg-no-hmx PRIVATE HMX_EXPECT_FAULT)
    target_link_options(neg-no-hmx PRIVATE ${HMX_FLAGS})
    set_target_properties(neg-no-hmx PROPERTIES
        RUNTIME_OUTPUT_DIRECTORY ${CMAKE_BINARY_DIR}/bin
        OUTPUT_NAME neg-no-hmx
    )
    install(TARGETS neg-no-hmx
        RUNTIME DESTINATION ${INSTALL_SUBDIR}/bin
    )
    message(STATUS "Added system test: neg-no-hmx")
endif()

# Special handling for programs that need assembly files
# boot - needs special linker script handling (disabled - assembly-only, no main function)
# if(EXISTS ${CMAKE_CURRENT_SOURCE_DIR}/src/boot.S)
#     add_executable(boot_test src/boot.S)
#     set_target_properties(boot_test PROPERTIES
#         RUNTIME_OUTPUT_DIRECTORY ${CMAKE_BINARY_DIR}/bin
#         OUTPUT_NAME boot_test.exe
#     )
#     target_link_libraries(boot_test hexagon)
#     install(TARGETS boot_test RUNTIME DESTINATION ${INSTALL_SUBDIR}/bin)
# endif()

# Programs that might need special assembly support
set(SPECIAL_ASM_PROGRAMS
    dtg_interrupt
    guest_state
    single_step
    tlb-miss-tlblock
)

foreach(PROGRAM ${SPECIAL_ASM_PROGRAMS})
    # Try both naming conventions: program-asm.S and program_asm.S
    set(ASM_FILE_HYPHEN src/${PROGRAM}-asm.S)
    set(ASM_FILE_UNDERSCORE src/${PROGRAM}_asm.S)
    set(C_FILE src/${PROGRAM}.c)
    
    set(ASM_FILE "")
    if(EXISTS ${CMAKE_CURRENT_SOURCE_DIR}/${ASM_FILE_HYPHEN})
        set(ASM_FILE ${ASM_FILE_HYPHEN})
    elseif(EXISTS ${CMAKE_CURRENT_SOURCE_DIR}/${ASM_FILE_UNDERSCORE})
        set(ASM_FILE ${ASM_FILE_UNDERSCORE})
    endif()
    
    if(ASM_FILE AND EXISTS ${CMAKE_CURRENT_SOURCE_DIR}/${C_FILE})
        add_executable(${PROGRAM} ${C_FILE} ${ASM_FILE})
        target_link_libraries(${PROGRAM} systest_support hexagon)
        set_target_properties(${PROGRAM} PROPERTIES
            RUNTIME_OUTPUT_DIRECTORY ${CMAKE_BINARY_DIR}/bin
            OUTPUT_NAME ${PROGRAM}
        )
        install(TARGETS ${PROGRAM} RUNTIME DESTINATION ${INSTALL_SUBDIR}/bin)
        message(STATUS "Added special assembly program: ${PROGRAM}")
    endif()
endforeach()

# Add custom target to run all tests
add_custom_target(run_systests
    COMMENT "Running all standalone system tests"
)

# Create a README for the installed package
set(BUILD_TYPE "Standalone System Tests")

# Create program list for README
set(PROGRAM_LIST "")
foreach(PROGRAM ${STANDALONE_PROGRAMS})
    set(PROGRAM_LIST "${PROGRAM_LIST}\n- ${PROGRAM}")
endforeach()

# Install additional files
install(DIRECTORY ${CMAKE_CURRENT_SOURCE_DIR}/include/
    DESTINATION ${INSTALL_SUBDIR}/include
    FILES_MATCHING PATTERN "*.h"
)

# Install any reference files or test data
if(EXISTS ${CMAKE_CURRENT_SOURCE_DIR}/expected-gregs-warnings.txt)
    install(FILES expected-gregs-warnings.txt
        DESTINATION ${INSTALL_SUBDIR}/share
    )
endif()

if(EXISTS ${CMAKE_CURRENT_SOURCE_DIR}/qfloat.out.ref)
    install(FILES qfloat.out.ref
        DESTINATION ${INSTALL_SUBDIR}/share
    )
endif()

# Print configuration summary
message(STATUS "")
message(STATUS "Hexagon Standalone System Tests Configuration:")
message(STATUS "  System: ${CMAKE_SYSTEM_NAME}")
message(STATUS "  SDK Version: ${SDK_VERSION}")
message(STATUS "  Hexagon Version: ${HEXAGON_ARCH}")
message(STATUS "  Install Prefix: ${CMAKE_INSTALL_PREFIX}")
message(STATUS "  Install Directory: ${INSTALL_SUBDIR}")
message(STATUS "")
message(STATUS "Programs to build:")
foreach(PROGRAM ${STANDALONE_PROGRAMS})
    set(SOURCE_FILE src/${PROGRAM}.c)
endforeach()
message(STATUS "")
