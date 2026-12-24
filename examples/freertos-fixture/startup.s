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
    .word 0x20010000            /* [0] Initial MSP (top of 64 KiB SRAM) */
    .word Reset_Handler + 1     /* [1] Reset */
    .word NMI_Handler + 1       /* [2] NMI */
    .word HardFault_Handler + 1 /* [3] HardFault */
    .word MemManage_Handler + 1 /* [4] MemManage */
    .word BusFault_Handler + 1  /* [5] BusFault */
    .word UsageFault_Handler + 1/* [6] UsageFault */
    .word 0                     /* [7..10] Reserved */
    .word 0
    .word 0
    .word 0
    .word SVC_Handler + 1       /* [11] SVCall (FreeRTOS port SVC_Handler) */
    .word DebugMon_Handler + 1  /* [12] DebugMon */
    .word 0                     /* [13] Reserved */
    .word PendSV_Handler + 1    /* [14] PendSV (FreeRTOS port PendSV_Handler) */
    .word SysTick_Handler + 1   /* [15] SysTick (FreeRTOS port SysTick_Handler) */

    /* External IRQs for GD32F30X_HD (IRQn 0..=59, vector indices 16..75):
     * USART0_IRQn = 37 (vector index 16+37 = 53, byte offset 0xD4) wired to USART0_IRQHandler
     * implemented in main.c; all other external IRQ slots point to Default_Handler. */
    .word Default_Handler + 1   /* [16] IRQn 0  WWDGT */
    .word Default_Handler + 1   /* [17] IRQn 1  LVD */
    .word Default_Handler + 1   /* [18] IRQn 2  TAMPER */
    .word Default_Handler + 1   /* [19] IRQn 3  RTC */
    .word Default_Handler + 1   /* [20] IRQn 4  FMC */
    .word Default_Handler + 1   /* [21] IRQn 5  RCU_CTC */
    .word Default_Handler + 1   /* [22] IRQn 6  EXTI0 */
    .word Default_Handler + 1   /* [23] IRQn 7  EXTI1 */
    .word Default_Handler + 1   /* [24] IRQn 8  EXTI2 */
    .word Default_Handler + 1   /* [25] IRQn 9  EXTI3 */
    .word Default_Handler + 1   /* [26] IRQn 10 EXTI4 */
    .word Default_Handler + 1   /* [27] IRQn 11 DMA0_Channel0 */
    .word Default_Handler + 1   /* [28] IRQn 12 DMA0_Channel1 */
    .word Default_Handler + 1   /* [29] IRQn 13 DMA0_Channel2 */
    .word Default_Handler + 1   /* [30] IRQn 14 DMA0_Channel3 */
    .word Default_Handler + 1   /* [31] IRQn 15 DMA0_Channel4 */
    .word Default_Handler + 1   /* [32] IRQn 16 DMA0_Channel5 */
    .word Default_Handler + 1   /* [33] IRQn 17 DMA0_Channel6 */
    .word Default_Handler + 1   /* [34] IRQn 18 ADC0_1 */
    .word Default_Handler + 1   /* [35] IRQn 19 USBD_HP_CAN0_TX */
    .word Default_Handler + 1   /* [36] IRQn 20 USBD_LP_CAN0_RX0 */
    .word Default_Handler + 1   /* [37] IRQn 21 CAN0_RX1 */
    .word Default_Handler + 1   /* [38] IRQn 22 CAN0_EWMC */
    .word Default_Handler + 1   /* [39] IRQn 23 EXTI5_9 */
    .word Default_Handler + 1   /* [40] IRQn 24 TIMER0_BRK */
    .word Default_Handler + 1   /* [41] IRQn 25 TIMER0_UP */
    .word Default_Handler + 1   /* [42] IRQn 26 TIMER0_TRG_CMT */
    .word Default_Handler + 1   /* [43] IRQn 27 TIMER0_Channel */
    .word Default_Handler + 1   /* [44] IRQn 28 TIMER1 */
    .word Default_Handler + 1   /* [45] IRQn 29 TIMER2 */
    .word Default_Handler + 1   /* [46] IRQn 30 TIMER3 */
    .word Default_Handler + 1   /* [47] IRQn 31 I2C0_EV */
    .word Default_Handler + 1   /* [48] IRQn 32 I2C0_ER */
    .word Default_Handler + 1   /* [49] IRQn 33 I2C1_EV */
    .word Default_Handler + 1   /* [50] IRQn 34 I2C1_ER */
    .word Default_Handler + 1   /* [51] IRQn 35 SPI0 */
    .word Default_Handler + 1   /* [52] IRQn 36 SPI1 */
    .word USART0_IRQHandler + 1 /* [53] IRQn 37 USART0 */
    .word Default_Handler + 1   /* [54] IRQn 38 USART1 */
    .word Default_Handler + 1   /* [55] IRQn 39 USART2 */
    .word Default_Handler + 1   /* [56] IRQn 40 EXTI10_15 */
    .word Default_Handler + 1   /* [57] IRQn 41 RTC_Alarm */
    .word Default_Handler + 1   /* [58] IRQn 42 USBD_WKUP */
    .word Default_Handler + 1   /* [59] IRQn 43 TIMER7_BRK */
    .word Default_Handler + 1   /* [60] IRQn 44 TIMER7_UP */
    .word Default_Handler + 1   /* [61] IRQn 45 TIMER7_TRG_CMT */
    .word Default_Handler + 1   /* [62] IRQn 46 TIMER7_Channel */
    .word Default_Handler + 1   /* [63] IRQn 47 ADC2 */
    .word Default_Handler + 1   /* [64] IRQn 48 EXMC */
    .word Default_Handler + 1   /* [65] IRQn 49 SDIO */
    .word Default_Handler + 1   /* [66] IRQn 50 TIMER4 */
    .word Default_Handler + 1   /* [67] IRQn 51 SPI2 */
    .word Default_Handler + 1   /* [68] IRQn 52 UART3 */
    .word Default_Handler + 1   /* [69] IRQn 53 UART4 */
    .word Default_Handler + 1   /* [70] IRQn 54 TIMER5 */
    .word Default_Handler + 1   /* [71] IRQn 55 TIMER6 */
    .word Default_Handler + 1   /* [72] IRQn 56 DMA1_Channel0 */
    .word Default_Handler + 1   /* [73] IRQn 57 DMA1_Channel1 */
    .word Default_Handler + 1   /* [74] IRQn 58 DMA1_Channel2 */
    .word Default_Handler + 1   /* [75] IRQn 59 DMA1_Channel3_Channel4 */
g_vectors_end:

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
