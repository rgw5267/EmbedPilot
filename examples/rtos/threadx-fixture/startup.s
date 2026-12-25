    .syntax unified
    .thumb
    .cpu cortex-m4
    .fpu fpv4-sp-d16

    .global Reset_Handler
    .global __initial_sp
    .equ __initial_sp, 0x20018000

    .section .vector_table, "a", %progbits
    .align 2
    .global g_vectors
    .global __Vectors
g_vectors:
__Vectors:
    .word 0x20018000            /* [0] Initial MSP (top of 96 KiB SRAM) */
    .word Reset_Handler         /* [1] Reset_Handler */
    .word NMI_Handler + 1       /* [2] NMI */
    .word HardFault_Handler + 1 /* [3] HardFault */
    .word MemManage_Handler + 1 /* [4] MemManage */
    .word BusFault_Handler + 1  /* [5] BusFault */
    .word UsageFault_Handler + 1/* [6] UsageFault */
    .word 0                     /* [7..10] Reserved */
    .word 0
    .word 0
    .word 0
    .word __tx_SVCallHandler + 1            /* [11] SVCall */
    .word DebugMon_Handler + 1  /* [12] DebugMon */
    .word 0                     /* [13] Reserved */
    .word PendSV_Handler + 1           /* [14] PendSV */
    .word SysTick_Handler + 1           /* [15] SysTick */

    .word WWDG_IRQHandler + 1       /* [16] IRQn 0 */
    .word PVD_IRQHandler + 1       /* [17] IRQn 1 */
    .word TAMPER_IRQHandler + 1       /* [18] IRQn 2 */
    .word RTC_WKUP_IRQHandler + 1       /* [19] IRQn 3 */
    .word FLASH_IRQHandler + 1       /* [20] IRQn 4 */
    .word RCC_IRQHandler + 1       /* [21] IRQn 5 */
    .word EXTI0_IRQHandler + 1       /* [22] IRQn 6 */
    .word EXTI1_IRQHandler + 1       /* [23] IRQn 7 */
    .word EXTI2_IRQHandler + 1       /* [24] IRQn 8 */
    .word EXTI3_IRQHandler + 1       /* [25] IRQn 9 */
    .word EXTI4_IRQHandler + 1       /* [26] IRQn 10 */
    .word DMA1_Channel1_IRQHandler + 1       /* [27] IRQn 11 */
    .word DMA1_Channel2_IRQHandler + 1       /* [28] IRQn 12 */
    .word DMA1_Channel3_IRQHandler + 1       /* [29] IRQn 13 */
    .word DMA1_Channel4_IRQHandler + 1       /* [30] IRQn 14 */
    .word DMA1_Channel5_IRQHandler + 1       /* [31] IRQn 15 */
    .word DMA1_Channel6_IRQHandler + 1       /* [32] IRQn 16 */
    .word DMA1_Channel7_IRQHandler + 1       /* [33] IRQn 17 */
    .word ADC1_2_IRQHandler + 1       /* [34] IRQn 18 */
    .word USB_HP_CAN1_TX_IRQHandler + 1       /* [35] IRQn 19 */
    .word USB_LP_CAN1_RX0_IRQHandler + 1       /* [36] IRQn 20 */
    .word CAN1_RX1_IRQHandler + 1       /* [37] IRQn 21 */
    .word CAN1_SCE_IRQHandler + 1       /* [38] IRQn 22 */
    .word EXTI9_5_IRQHandler + 1       /* [39] IRQn 23 */
    .word TIM1_BRK_IRQHandler + 1       /* [40] IRQn 24 */
    .word TIM1_UP_IRQHandler + 1       /* [41] IRQn 25 */
    .word TIM1_TRG_COM_IRQHandler + 1       /* [42] IRQn 26 */
    .word TIM1_CC_IRQHandler + 1       /* [43] IRQn 27 */
    .word TIM2_IRQHandler + 1       /* [44] IRQn 28 */
    .word TIM3_IRQHandler + 1       /* [45] IRQn 29 */
    .word TIM4_IRQHandler + 1       /* [46] IRQn 30 */
    .word I2C1_EV_IRQHandler + 1       /* [47] IRQn 31 */
    .word I2C1_ER_IRQHandler + 1       /* [48] IRQn 32 */
    .word I2C2_EV_IRQHandler + 1       /* [49] IRQn 33 */
    .word I2C2_ER_IRQHandler + 1       /* [50] IRQn 34 */
    .word SPI1_IRQHandler + 1       /* [51] IRQn 35 */
    .word SPI2_IRQHandler + 1       /* [52] IRQn 36 */
    .word USART1_IRQHandler + 1       /* [53] IRQn 37 */
    .word USART2_IRQHandler + 1       /* [54] IRQn 38 */
    .word USART3_IRQHandler + 1       /* [55] IRQn 39 */
    .word EXTI15_10_IRQHandler + 1       /* [56] IRQn 40 */
    .word RTCAlarm_IRQHandler + 1       /* [57] IRQn 41 */
    .word USBWakeUp_IRQHandler + 1       /* [58] IRQn 42 */
    .word TIM8_BRK_IRQHandler + 1       /* [59] IRQn 43 */
    .word TIM8_UP_IRQHandler + 1       /* [60] IRQn 44 */
    .word TIM8_TRG_COM_IRQHandler + 1       /* [61] IRQn 45 */
    .word TIM8_CC_IRQHandler + 1       /* [62] IRQn 46 */
    .word ADC3_4_IRQHandler + 1       /* [63] IRQn 47 */
    .word RESERVE48_IRQHandler + 1       /* [64] IRQn 48 */
    .word SDIO_IRQHandler + 1       /* [65] IRQn 49 */
    .word TIM5_IRQHandler + 1       /* [66] IRQn 50 */
    .word SPI3_IRQHandler + 1       /* [67] IRQn 51 */
    .word UART4_IRQHandler + 1       /* [68] IRQn 52 */
    .word UART5_IRQHandler + 1       /* [69] IRQn 53 */
    .word TIM6_IRQHandler + 1       /* [70] IRQn 54 */
    .word TIM7_IRQHandler + 1       /* [71] IRQn 55 */
    .word DMA2_Channel1_IRQHandler + 1       /* [72] IRQn 56 */
    .word DMA2_Channel2_IRQHandler + 1       /* [73] IRQn 57 */
    .word DMA2_Channel3_IRQHandler + 1       /* [74] IRQn 58 */
    .word DMA2_Channel4_IRQHandler + 1       /* [75] IRQn 59 */
    .word DMA2_Channel5_IRQHandler + 1       /* [76] IRQn 60 */
    .word ETH_IRQHandler + 1       /* [77] IRQn 61 */
    .word ETH_WKUP_IRQHandler + 1       /* [78] IRQn 62 */
    .word CAN2_TX_IRQHandler + 1       /* [79] IRQn 63 */
    .word CAN2_RX0_IRQHandler + 1       /* [80] IRQn 64 */
    .word CAN2_RX1_IRQHandler + 1       /* [81] IRQn 65 */
    .word CAN2_SCE_IRQHandler + 1       /* [82] IRQn 66 */
    .word QSPI_IRQHandler + 1       /* [83] IRQn 67 */
    .word DMA2_Channel6_IRQHandler + 1       /* [84] IRQn 68 */
    .word DMA2_Channel7_IRQHandler + 1       /* [85] IRQn 69 */
    .word I2C3_EV_IRQHandler + 1       /* [86] IRQn 70 */
    .word I2C3_ER_IRQHandler + 1       /* [87] IRQn 71 */
    .word I2C4_EV_IRQHandler + 1       /* [88] IRQn 72 */
    .word I2C4_ER_IRQHandler + 1       /* [89] IRQn 73 */
    .word UART6_IRQHandler + 1       /* [90] IRQn 74 */
    .word UART7_IRQHandler + 1       /* [91] IRQn 75 */
    .word DMA1_Channel8_IRQHandler + 1       /* [92] IRQn 76 */
    .word DMA2_Channel8_IRQHandler + 1       /* [93] IRQn 77 */
    .word DVP_IRQHandler + 1       /* [94] IRQn 78 */
    .word SAC_IRQHandler + 1       /* [95] IRQn 79 */
    .word MMU_IRQHandler + 1       /* [96] IRQn 80 */
    .word TSC_IRQHandler + 1       /* [97] IRQn 81 */
    .word COMP_1_2_3_IRQHandler + 1       /* [98] IRQn 82 */
    .word COMP_4_5_6_IRQHandler + 1       /* [99] IRQn 83 */
    .word COMP7_IRQHandler + 1       /* [100] IRQn 84 */
    .word RSRAM_IRQHandler + 1       /* [101] IRQn 85 */
g_vectors_end:
__Vectors_End:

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
    .thumb_func
Default_Handler:
    b Default_Handler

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
    .weak DebugMon_Handler
    .thumb_func
DebugMon_Handler:
    b Default_Handler
    .weak SVC_Handler
    .thumb_func
SVC_Handler:
    b Default_Handler
    .weak WWDG_IRQHandler
    .thumb_func
WWDG_IRQHandler:
    b Default_Handler
    .weak PVD_IRQHandler
    .thumb_func
PVD_IRQHandler:
    b Default_Handler
    .weak TAMPER_IRQHandler
    .thumb_func
TAMPER_IRQHandler:
    b Default_Handler
    .weak RTC_WKUP_IRQHandler
    .thumb_func
RTC_WKUP_IRQHandler:
    b Default_Handler
    .weak FLASH_IRQHandler
    .thumb_func
FLASH_IRQHandler:
    b Default_Handler
    .weak RCC_IRQHandler
    .thumb_func
RCC_IRQHandler:
    b Default_Handler
    .weak EXTI0_IRQHandler
    .thumb_func
EXTI0_IRQHandler:
    b Default_Handler
    .weak EXTI1_IRQHandler
    .thumb_func
EXTI1_IRQHandler:
    b Default_Handler
    .weak EXTI2_IRQHandler
    .thumb_func
EXTI2_IRQHandler:
    b Default_Handler
    .weak EXTI3_IRQHandler
    .thumb_func
EXTI3_IRQHandler:
    b Default_Handler
    .weak EXTI4_IRQHandler
    .thumb_func
EXTI4_IRQHandler:
    b Default_Handler
    .weak DMA1_Channel1_IRQHandler
    .thumb_func
DMA1_Channel1_IRQHandler:
    b Default_Handler
    .weak DMA1_Channel2_IRQHandler
    .thumb_func
DMA1_Channel2_IRQHandler:
    b Default_Handler
    .weak DMA1_Channel3_IRQHandler
    .thumb_func
DMA1_Channel3_IRQHandler:
    b Default_Handler
    .weak DMA1_Channel4_IRQHandler
    .thumb_func
DMA1_Channel4_IRQHandler:
    b Default_Handler
    .weak DMA1_Channel5_IRQHandler
    .thumb_func
DMA1_Channel5_IRQHandler:
    b Default_Handler
    .weak DMA1_Channel6_IRQHandler
    .thumb_func
DMA1_Channel6_IRQHandler:
    b Default_Handler
    .weak DMA1_Channel7_IRQHandler
    .thumb_func
DMA1_Channel7_IRQHandler:
    b Default_Handler
    .weak ADC1_2_IRQHandler
    .thumb_func
ADC1_2_IRQHandler:
    b Default_Handler
    .weak USB_HP_CAN1_TX_IRQHandler
    .thumb_func
USB_HP_CAN1_TX_IRQHandler:
    b Default_Handler
    .weak USB_LP_CAN1_RX0_IRQHandler
    .thumb_func
USB_LP_CAN1_RX0_IRQHandler:
    b Default_Handler
    .weak CAN1_RX1_IRQHandler
    .thumb_func
CAN1_RX1_IRQHandler:
    b Default_Handler
    .weak CAN1_SCE_IRQHandler
    .thumb_func
CAN1_SCE_IRQHandler:
    b Default_Handler
    .weak EXTI9_5_IRQHandler
    .thumb_func
EXTI9_5_IRQHandler:
    b Default_Handler
    .weak TIM1_BRK_IRQHandler
    .thumb_func
TIM1_BRK_IRQHandler:
    b Default_Handler
    .weak TIM1_UP_IRQHandler
    .thumb_func
TIM1_UP_IRQHandler:
    b Default_Handler
    .weak TIM1_TRG_COM_IRQHandler
    .thumb_func
TIM1_TRG_COM_IRQHandler:
    b Default_Handler
    .weak TIM1_CC_IRQHandler
    .thumb_func
TIM1_CC_IRQHandler:
    b Default_Handler
    .weak TIM2_IRQHandler
    .thumb_func
TIM2_IRQHandler:
    b Default_Handler
    .weak TIM3_IRQHandler
    .thumb_func
TIM3_IRQHandler:
    b Default_Handler
    .weak TIM4_IRQHandler
    .thumb_func
TIM4_IRQHandler:
    b Default_Handler
    .weak I2C1_EV_IRQHandler
    .thumb_func
I2C1_EV_IRQHandler:
    b Default_Handler
    .weak I2C1_ER_IRQHandler
    .thumb_func
I2C1_ER_IRQHandler:
    b Default_Handler
    .weak I2C2_EV_IRQHandler
    .thumb_func
I2C2_EV_IRQHandler:
    b Default_Handler
    .weak I2C2_ER_IRQHandler
    .thumb_func
I2C2_ER_IRQHandler:
    b Default_Handler
    .weak SPI1_IRQHandler
    .thumb_func
SPI1_IRQHandler:
    b Default_Handler
    .weak SPI2_IRQHandler
    .thumb_func
SPI2_IRQHandler:
    b Default_Handler
    .weak USART1_IRQHandler
    .thumb_func
USART1_IRQHandler:
    b Default_Handler
    .weak USART2_IRQHandler
    .thumb_func
USART2_IRQHandler:
    b Default_Handler
    .weak USART3_IRQHandler
    .thumb_func
USART3_IRQHandler:
    b Default_Handler
    .weak EXTI15_10_IRQHandler
    .thumb_func
EXTI15_10_IRQHandler:
    b Default_Handler
    .weak RTCAlarm_IRQHandler
    .thumb_func
RTCAlarm_IRQHandler:
    b Default_Handler
    .weak USBWakeUp_IRQHandler
    .thumb_func
USBWakeUp_IRQHandler:
    b Default_Handler
    .weak TIM8_BRK_IRQHandler
    .thumb_func
TIM8_BRK_IRQHandler:
    b Default_Handler
    .weak TIM8_UP_IRQHandler
    .thumb_func
TIM8_UP_IRQHandler:
    b Default_Handler
    .weak TIM8_TRG_COM_IRQHandler
    .thumb_func
TIM8_TRG_COM_IRQHandler:
    b Default_Handler
    .weak TIM8_CC_IRQHandler
    .thumb_func
TIM8_CC_IRQHandler:
    b Default_Handler
    .weak ADC3_4_IRQHandler
    .thumb_func
ADC3_4_IRQHandler:
    b Default_Handler
    .weak RESERVE48_IRQHandler
    .thumb_func
RESERVE48_IRQHandler:
    b Default_Handler
    .weak SDIO_IRQHandler
    .thumb_func
SDIO_IRQHandler:
    b Default_Handler
    .weak TIM5_IRQHandler
    .thumb_func
TIM5_IRQHandler:
    b Default_Handler
    .weak SPI3_IRQHandler
    .thumb_func
SPI3_IRQHandler:
    b Default_Handler
    .weak UART4_IRQHandler
    .thumb_func
UART4_IRQHandler:
    b Default_Handler
    .weak UART5_IRQHandler
    .thumb_func
UART5_IRQHandler:
    b Default_Handler
    .weak TIM6_IRQHandler
    .thumb_func
TIM6_IRQHandler:
    b Default_Handler
    .weak TIM7_IRQHandler
    .thumb_func
TIM7_IRQHandler:
    b Default_Handler
    .weak DMA2_Channel1_IRQHandler
    .thumb_func
DMA2_Channel1_IRQHandler:
    b Default_Handler
    .weak DMA2_Channel2_IRQHandler
    .thumb_func
DMA2_Channel2_IRQHandler:
    b Default_Handler
    .weak DMA2_Channel3_IRQHandler
    .thumb_func
DMA2_Channel3_IRQHandler:
    b Default_Handler
    .weak DMA2_Channel4_IRQHandler
    .thumb_func
DMA2_Channel4_IRQHandler:
    b Default_Handler
    .weak DMA2_Channel5_IRQHandler
    .thumb_func
DMA2_Channel5_IRQHandler:
    b Default_Handler
    .weak ETH_IRQHandler
    .thumb_func
ETH_IRQHandler:
    b Default_Handler
    .weak ETH_WKUP_IRQHandler
    .thumb_func
ETH_WKUP_IRQHandler:
    b Default_Handler
    .weak CAN2_TX_IRQHandler
    .thumb_func
CAN2_TX_IRQHandler:
    b Default_Handler
    .weak CAN2_RX0_IRQHandler
    .thumb_func
CAN2_RX0_IRQHandler:
    b Default_Handler
    .weak CAN2_RX1_IRQHandler
    .thumb_func
CAN2_RX1_IRQHandler:
    b Default_Handler
    .weak CAN2_SCE_IRQHandler
    .thumb_func
CAN2_SCE_IRQHandler:
    b Default_Handler
    .weak QSPI_IRQHandler
    .thumb_func
QSPI_IRQHandler:
    b Default_Handler
    .weak DMA2_Channel6_IRQHandler
    .thumb_func
DMA2_Channel6_IRQHandler:
    b Default_Handler
    .weak DMA2_Channel7_IRQHandler
    .thumb_func
DMA2_Channel7_IRQHandler:
    b Default_Handler
    .weak I2C3_EV_IRQHandler
    .thumb_func
I2C3_EV_IRQHandler:
    b Default_Handler
    .weak I2C3_ER_IRQHandler
    .thumb_func
I2C3_ER_IRQHandler:
    b Default_Handler
    .weak I2C4_EV_IRQHandler
    .thumb_func
I2C4_EV_IRQHandler:
    b Default_Handler
    .weak I2C4_ER_IRQHandler
    .thumb_func
I2C4_ER_IRQHandler:
    b Default_Handler
    .weak UART6_IRQHandler
    .thumb_func
UART6_IRQHandler:
    b Default_Handler
    .weak UART7_IRQHandler
    .thumb_func
UART7_IRQHandler:
    b Default_Handler
    .weak DMA1_Channel8_IRQHandler
    .thumb_func
DMA1_Channel8_IRQHandler:
    b Default_Handler
    .weak DMA2_Channel8_IRQHandler
    .thumb_func
DMA2_Channel8_IRQHandler:
    b Default_Handler
    .weak DVP_IRQHandler
    .thumb_func
DVP_IRQHandler:
    b Default_Handler
    .weak SAC_IRQHandler
    .thumb_func
SAC_IRQHandler:
    b Default_Handler
    .weak MMU_IRQHandler
    .thumb_func
MMU_IRQHandler:
    b Default_Handler
    .weak TSC_IRQHandler
    .thumb_func
TSC_IRQHandler:
    b Default_Handler
    .weak COMP_1_2_3_IRQHandler
    .thumb_func
COMP_1_2_3_IRQHandler:
    b Default_Handler
    .weak COMP_4_5_6_IRQHandler
    .thumb_func
COMP_4_5_6_IRQHandler:
    b Default_Handler
    .weak COMP7_IRQHandler
    .thumb_func
COMP7_IRQHandler:
    b Default_Handler
    .weak RSRAM_IRQHandler
    .thumb_func
RSRAM_IRQHandler:
    b Default_Handler

    .weak HardFault_Handler
    .thumb_func
HardFault_Handler:
    b HardFault_Handler
