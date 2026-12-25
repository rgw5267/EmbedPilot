/*!
    \file    main.h
    \brief   n32g45x_led_demo 应用层对外接口

    板级约定：
      HSE 8MHz -> PLL 8MHz/1 x18 = 144MHz（PLL 参数由 system_n32g45x.c 按
      HSE_VALUE / SYSCLK_FREQ 自动推导，见 CMakeLists.txt 的编译宏）
      LED：PA8、PB4、PB5
*/

#ifndef MAIN_H
#define MAIN_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* SysTick 1ms 计数，定义在 src/n32g45x_it.c 的 SysTick_Handler 里累加 */
extern volatile uint32_t g_systick_ms;

/*! 基于 SysTick 的毫秒延时 */
void delay_ms(uint32_t ms);

#ifdef __cplusplus
}
#endif

#endif /* MAIN_H */
