    .syntax unified
    .thumb
    .cpu cortex-m4
    .fpu fpv4-sp-d16

    .global Reset_Handler
    .global __initial_sp
    .equ __initial_sp, 0x20010000

    .section RESET, "a", %progbits
    .align 2
    .global g_vectors
g_vectors:
    .word 0x20010000            /* Initial MSP (top of 64 KiB SRAM) */
    .word Reset_Handler + 1     /* Reset */
    .word NMI_Handler + 1       /* NMI */
    .word HardFault_Handler + 1 /* HardFault */
    .word MemManage_Handler + 1 /* MemManage */
    .word BusFault_Handler + 1  /* BusFault */
    .word UsageFault_Handler + 1/* UsageFault */
    .word 0
    .word 0
    .word 0
    .word 0
    .word SVC_Handler + 1       /* Overridden by FreeRTOS port SVC_Handler */
    .word DebugMon_Handler + 1
    .word 0
    .word PendSV_Handler + 1    /* Overridden by FreeRTOS port PendSV_Handler */
    .word SysTick_Handler + 1   /* Overridden by FreeRTOS port SysTick_Handler */

    .section .text.Reset_Handler, "ax", %progbits
    .thumb_func
Reset_Handler:
    ldr r0, =Image$$RW_IRAM1$$Base
    ldr r1, =Load$$RW_IRAM1$$Base
    ldr r2, =Image$$RW_IRAM1$$Length
copy_rw:
    cmp r2, #0
    beq copy_zi
    ldrb r3, [r1], #1
    strb r3, [r0], #1
    subs r2, r2, #1
    b copy_rw
copy_zi:
    ldr r0, =Image$$RW_IRAM1$$ZI$$Base
    ldr r1, =Image$$RW_IRAM1$$ZI$$Length
    movs r2, #0
zero_zi:
    cmp r1, #0
    beq call_main
    strb r2, [r0], #1
    subs r1, r1, #1
    b zero_zi
call_main:
    bl SystemInit
    bl main
hang:
    b hang

    .section .text.Default_Handler, "ax", %progbits
    .weak NMI_Handler
    .thumb_func
NMI_Handler:
    b Default_Handler
    .weak MemManage_Handler
    .thumb_func
MemManage_Handler:
    b Default_Handler
    .weak BusFault_Handler
    .thumb_func
BusFault_Handler:
    b Default_Handler
    .weak UsageFault_Handler
    .thumb_func
UsageFault_Handler:
    b Default_Handler
    .weak SVC_Handler
    .thumb_func
SVC_Handler:
    b Default_Handler
    .weak DebugMon_Handler
    .thumb_func
DebugMon_Handler:
    b Default_Handler
    .weak PendSV_Handler
    .thumb_func
PendSV_Handler:
    b Default_Handler
    .weak SysTick_Handler
    .thumb_func
SysTick_Handler:
    b Default_Handler
    .thumb_func
Default_Handler:
    b Default_Handler

    .weak HardFault_Handler
    .thumb_func
HardFault_Handler:
    b HardFault_Handler
