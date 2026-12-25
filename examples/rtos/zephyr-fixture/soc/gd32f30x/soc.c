/* SPDX-License-Identifier: Apache-2.0 */
/*
 * GD32F303VE SoC early clock initialization.
 *
 * Uses internal IRC8M (8 MHz) / 2 = 4 MHz -> PLL x16 = 64 MHz.
 * Rationale:
 *  - GD32F30x places PLLMF[4] at RCU_CFG0 bit 27 (per GD32F30x_HD.svd), whereas
 *    hal_gigadevice's gd32f403_rcu.c (compiled with CONFIG_SOC_SERIES_GD32F403)
 *    decodes PLLMF[4] from bit 29. Choosing multiplier 16 (PLLMF field = 14 in
 *    bits 21:18, PLLMF_4/5 bits = 0) makes hardware and rcu_clock_freq_get() agree
 *    exactly (4 MHz * 16 = 64 MHz) without touching bit 27 or bit 29.
 *  - AHB = 64 MHz, APB2 = 64 MHz, APB1 = 32 MHz. Both rcu_clock_freq_get(CK_APB2)
 *    and clock_control_gd32.c (DTS cpu0 clock-frequency = 64 MHz) derive exact
 *    bus frequencies -> exact 115200 baud on USART0 regardless of HXTAL crystal.
 */
#include <zephyr/device.h>
#include <zephyr/init.h>
#include <zephyr/kernel.h>
#include <soc.h>
#include <gd32f403_rcu.h>
#include <gd32f403_pmu.h>

extern uint32_t SystemCoreClock;

/* GD32F30x flash wait-state register (FMC_WS), WSCNT bits [2:0]. */
#define SOC30X_FMC_WS REG32(0x40022000U)

void soc_early_init_hook(void)
{
    /* Enable FPU CP10/CP11 full access. */
    SCB->CPACR |= ((3UL << (10U * 2U)) | (3UL << (11U * 2U)));

    /* Ensure IRC8M is enabled and stable. */
    RCU_CTL |= RCU_CTL_IRC8MEN;
    uint32_t timeout = 100000U;
    while (((RCU_CTL & RCU_CTL_IRC8MSTB) == 0U) && (--timeout > 0U)) {
    }
    if ((RCU_CTL & RCU_CTL_IRC8MSTB) == 0U) {
        SystemCoreClock = 8000000U;
        return;
    }

    /* Switch SYSCLK to IRC8M before touching PLL. */
    RCU_CFG0 = RCU_CFG0 & ~RCU_CFG0_SCS;
    timeout = 100000U;
    while (((RCU_CFG0 & RCU_CFG0_SCSS) != RCU_SCSS_IRC8M) && (--timeout > 0U)) {
    }

    /* PMU LDO voltage high mode and 2 flash wait states for 64 MHz. */
    RCU_APB1EN |= RCU_APB1EN_PMUEN;
    PMU_CTL = (PMU_CTL & ~PMU_CTL_LDOVS) | PMU_LDOVS_HIGH;
    SOC30X_FMC_WS = (SOC30X_FMC_WS & ~7UL) | 2UL;

    /* AHB = SYSCLK, APB2 = AHB/1, APB1 = AHB/2. */
    RCU_CFG0 = (RCU_CFG0 & ~(RCU_CFG0_AHBPSC | RCU_CFG0_APB1PSC | RCU_CFG0_APB2PSC))
               | RCU_AHB_CKSYS_DIV1 | RCU_APB2_CKAHB_DIV1 | RCU_APB1_CKAHB_DIV2;

    /* PLL source = IRC8M/2 (4 MHz), multiplier = x16 (PLLMF field = 14 -> 14+2 = 16). */
    RCU_CTL &= ~RCU_CTL_PLLEN;
    RCU_CFG0 = (RCU_CFG0 & ~(RCU_CFG0_PLLSEL | RCU_CFG0_PLLMF | RCU_CFG0_PLLMF_4 | (1UL << 30) | (1UL << 27)))
               | RCU_PLLSRC_IRC8M_DIV2 | (14UL << 18);

    RCU_CTL |= RCU_CTL_PLLEN;
    timeout = 1000000U;
    while (((RCU_CTL & RCU_CTL_PLLSTB) == 0U) && (--timeout > 0U)) {
    }
    if ((RCU_CTL & RCU_CTL_PLLSTB) == 0U) {
        SystemCoreClock = 8000000U;
        return;
    }

    RCU_CFG0 = (RCU_CFG0 & ~RCU_CFG0_SCS) | RCU_CKSYSSRC_PLL;
    timeout = 1000000U;
    while (((RCU_CFG0 & RCU_CFG0_SCSS) != RCU_SCSS_PLL) && (--timeout > 0U)) {
    }

    if ((RCU_CFG0 & RCU_CFG0_SCSS) == RCU_SCSS_PLL) {
        SystemCoreClock = 64000000U;
    } else {
        SystemCoreClock = 8000000U;
    }
}
