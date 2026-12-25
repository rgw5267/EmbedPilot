@ ThreadX v6.4.2 AC6 low-level board init for N32G451VE (fixture-local, MIT compatible).
@ Provides _tx_initialize_low_level, __tx_SVCallHandler, __tx_SysTickHandler and SysTick_Handler.

    .syntax unified
    .thumb
    .cpu cortex-m4
    .fpu fpv4-sp-d16

    .text
    .align 2

    .global _tx_initialize_low_level
    .thumb_func
_tx_initialize_low_level:
    PUSH    {r4, lr}
    CPSID   i

    /* Save initial MSP (top of stack from vector[0]) for ThreadX system stack pointer. */
    LDR     r0, =g_vectors
    LDR     r1, [r0]
    LDR     r0, =_tx_thread_system_stack_ptr
    STR     r1, [r0]

    /* Vector Table Offset Register -> 0x08000000 */
    LDR     r0, =0xE000ED08
    LDR     r1, =g_vectors
    STR     r1, [r0]

    /* Enable DWT cycle counter for timing helpers */
    LDR     r0, =0xE0001000
    LDR     r1, [r0]
    ORR     r1, r1, #1
    STR     r1, [r0]

    /* Store first unused memory pointer (end of ZI in RW_IRAM1) */
    LDR     r0, =_tx_initialize_unused_memory
    LDR     r1, =Image$$RW_IRAM1$$ZI$$Limit
    STR     r1, [r0]

    /* Configure SysTick for TX_TIMER_TICKS_PER_SECOND using SystemCoreClock (144 MHz) */
    LDR     r0, =SystemCoreClock
    LDR     r0, [r0]
    #ifndef TX_TIMER_TICKS_PER_SECOND
#define TX_TIMER_TICKS_PER_SECOND 1000
#endif
    LDR     r1, =TX_TIMER_TICKS_PER_SECOND
    UDIV    r0, r0, r1
    SUBS    r0, r0, #1
    LDR     r2, =0xE000E010
    STR     r0, [r2, #4]        @ LOAD
    MOV     r3, #0
    STR     r3, [r2, #8]        @ VAL
    MOV     r3, #7
    STR     r3, [r2]            @ CTRL = ENABLE | TICKINT | CLKSOURCE

    /* Priorities: SVC = 0xFF, PendSV = 0xFF, SysTick = 0xFF (lowest, non-preempting timer) */
    LDR     r0, =0xE000E000
    LDR     r1, =0xFF000000
    STR     r1, [r0, #0xD1C]    @ SHPR2 (0xE000ED1C): byte 3 = SVC priority = 0xFF
    LDR     r1, =0x40FF0000
    STR     r1, [r0, #0xD20]    @ SHPR3 (0xE000ED20): byte 2 = PendSV = 0xFF, byte 3 = SysTick = 0x40 (preempts PendSV wait loop, per ThreadX ref port)

    /* Return with interrupts still disabled; ThreadX scheduler enables them. */
    POP     {r4, pc}

    .global __tx_SVCallHandler
    .thumb_func
__tx_SVCallHandler:
    BX      LR

    .global __tx_SysTickHandler
    .thumb_func
__tx_SysTickHandler:
    .global SysTick_Handler
    .thumb_func
SysTick_Handler:
    PUSH    {r0, lr}
    BL      _tx_timer_interrupt
    POP     {r0, lr}
    BX      LR

    .end
