// Bare-metal aarch64 guest for the reset_timer test: arms the virtual
// timer (PPI 27), takes its interrupt and stays in the handler forever
// without ending the interrupt. Built as an arm64 Image (text_offset 0x80000):
//   as -o g.o timer_handler_guest.S && ld -Ttext=0 -o g.elf g.o && objcopy -O binary g.elf timer_handler_guest.bin
// Counter of handler entries: 0x80100000 (guest RAM).
    .text
    .globl _start
_start:
    b       start               // code0
    nop                         // code1
    .quad   0x80000             // text_offset
    .quad   0x2000              // image_size
    .quad   0                   // flags
    .quad   0, 0, 0
    .long   0x644d5241          // "ARM\x64"
    .long   0
start:
    ldr     x9, =0x80100008
    mov     x8, #1
    str     x8, [x9]
    adr     x0, vectors
    msr     vbar_el1, x0
    mov     x0, #7
    msr     icc_sre_el1, x0
    isb
    mov     x0, #0xff
    msr     icc_pmr_el1, x0
    mov     x0, #1
    msr     icc_igrpen1_el1, x0
    // Distributor: ARE_NS and EnableGrp1NS.
    ldr     x1, =0x3fff0000
    mov     w0, #0x12
    str     w0, [x1]
    // Redistributor 0 SGI frame: group 1 and enable PPI 27.
    ldr     x1, =0x3ffe0000
    mov     w0, #(1 << 27)
    str     w0, [x1, #0x80]
    str     w0, [x1, #0x100]
    mov     x8, #2
    str     x8, [x9]
    // Virtual timer: fire soon.
    mov     x0, #0x2000
    msr     cntv_tval_el0, x0
    mov     x0, #1
    msr     cntv_ctl_el0, x0
    isb
    mov     x8, #3
    str     x8, [x9]
    msr     daifclr, #2
spin:
    b       spin

    .balign 0x800
vectors:
    .org vectors + 0x280
irq:
    mrs     x0, icc_iar1_el1    // acknowledge: PPI 27 becomes active
    ldr     x1, =0x80100000
    ldr     x2, [x1]
    add     x2, x2, #1
    str     x2, [x1]
    msr     daifclr, #2         // allow a (wrong) nested delivery
hang:
    b       hang
    .ltorg
    .balign 0x800
