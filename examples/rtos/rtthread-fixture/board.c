#include <rtthread.h>
#include <rthw.h>
#include "n32g45x.h"
#include "board.h"
#include "rtt_min.h"

/* 96 KiB SRAM on N32G451VE: static 24 KiB heap for RT-Thread dynamic TCBs */
static rt_uint8_t g_heap_buf[24 * 1024] __attribute__((aligned(8)));

static rt_uint32_t systick_ms_counter = 0u;

rt_uint32_t board_millis(void) {
    return (rt_uint32_t)rt_tick_get();
}

void rt_hw_board_init(void) {
    extern void SystemCoreClockUpdate(void);
    SystemCoreClockUpdate();
    rtt_min_init();

    /* SysTick 1ms tick */
    SysTick->LOAD = (SystemCoreClock / RT_TICK_PER_SECOND) - 1u;
    SysTick->VAL = 0u;
    SysTick->CTRL = SysTick_CTRL_CLKSOURCE_Msk | SysTick_CTRL_TICKINT_Msk | SysTick_CTRL_ENABLE_Msk;
    NVIC_SetPriority(SysTick_IRQn, 0x0Fu);
    NVIC_SetPriority(PendSV_IRQn, 0x0Fu);

    rt_system_heap_init(g_heap_buf, g_heap_buf + sizeof(g_heap_buf));

    /* CCR.DIV_0_TRP so divide-by-zero raises UsageFault */
    SCB->CCR |= SCB_CCR_DIV_0_TRP_Msk;
}

void SysTick_Handler(void) {
    rt_interrupt_enter();
    systick_ms_counter++;
    rt_tick_increase();
    rt_interrupt_leave();
}

void rt_hw_console_output(const char *str) {
    if (str == RT_NULL) {
        return;
    }
    while (*str != '\0') {
        while (USART_GetFlagStatus(USART1, USART_FLAG_TXDE) == RESET) {
        }
        USART_SendData(USART1, (uint16_t)(uint8_t)*str++);
    }
}
