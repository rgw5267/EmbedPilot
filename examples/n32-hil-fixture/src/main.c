/*!
    \file    main.c
    \brief   N32G45x LED + USART1 HIL test firmware (PA9/PA10 115200 8N1, RXNE ring buffer)
*/

#include <stdio.h>
#include <string.h>
#include "n32g45x.h"
#include "main.h"
#include "rtt_min.h"

#define LED1_PORT   GPIOA
#define LED1_PIN    GPIO_PIN_8

#define LED2_PORT   GPIOB
#define LED2_PIN    GPIO_PIN_4

#define LED3_PORT   GPIOB
#define LED3_PIN    GPIO_PIN_5

#define LED_ON(port, pin)   GPIO_SetBits((port), (pin))
#define LED_OFF(port, pin)  GPIO_ResetBits((port), (pin))

volatile uint32_t g_systick_ms = 0U;
volatile uint32_t g_fault_sink = 0U;

#define RX_RING_SIZE 128U
static volatile uint8_t s_rx_ring[RX_RING_SIZE];
static volatile uint32_t s_rx_head = 0U;
static volatile uint32_t s_rx_tail = 0U;

void delay_ms(uint32_t ms)
{
    uint32_t start = g_systick_ms;
    while ((g_systick_ms - start) < ms) {
    }
}

static void systick_config(void)
{
    (void)SysTick_Config(SystemCoreClock / 1000U);
}

static void led_gpio_init(void)
{
    GPIO_InitType gpio_init;

    RCC_EnableAPB2PeriphClk(RCC_APB2_PERIPH_AFIO | RCC_APB2_PERIPH_GPIOA | RCC_APB2_PERIPH_GPIOB, ENABLE);
    GPIO_ConfigPinRemap(GPIO_RMP_SW_JTAG_SW_ENABLE, ENABLE);

    GPIO_InitStruct(&gpio_init);
    gpio_init.GPIO_Mode  = GPIO_Mode_Out_PP;
    gpio_init.GPIO_Speed = GPIO_Speed_50MHz;

    gpio_init.Pin = LED1_PIN;
    GPIO_InitPeripheral(LED1_PORT, &gpio_init);

    gpio_init.Pin = LED2_PIN | LED3_PIN;
    GPIO_InitPeripheral(LED2_PORT, &gpio_init);

    LED_OFF(LED1_PORT, LED1_PIN);
    LED_OFF(LED2_PORT, LED2_PIN);
    LED_OFF(LED3_PORT, LED3_PIN);
}

static void uart1_gpio_and_periph_init(void)
{
    GPIO_InitType gpio_init;
    USART_InitType usart_init;

    /* USART1 default mapping (no AFIO remap): PA9 TX AF_PP, PA10 RX IPU */
    RCC_EnableAPB2PeriphClk(RCC_APB2_PERIPH_GPIOA | RCC_APB2_PERIPH_AFIO | RCC_APB2_PERIPH_USART1, ENABLE);

    GPIO_InitStruct(&gpio_init);
    gpio_init.Pin = GPIO_PIN_9;
    gpio_init.GPIO_Mode = GPIO_Mode_AF_PP;
    gpio_init.GPIO_Speed = GPIO_Speed_50MHz;
    GPIO_InitPeripheral(GPIOA, &gpio_init);

    gpio_init.Pin = GPIO_PIN_10;
    gpio_init.GPIO_Mode = GPIO_Mode_IPU;
    GPIO_InitPeripheral(GPIOA, &gpio_init);

    USART_StructInit(&usart_init);
    usart_init.BaudRate = 115200U;
    usart_init.WordLength = USART_WL_8B;
    usart_init.StopBits = USART_STPB_1;
    usart_init.Parity = USART_PE_NO;
    usart_init.Mode = USART_MODE_TX | USART_MODE_RX;
    USART_Init(USART1, &usart_init);

    NVIC_SetPriority(USART1_IRQn, 2U);
    NVIC_EnableIRQ(USART1_IRQn);
    USART_ConfigInt(USART1, USART_INT_RXDNE, ENABLE);
    USART_Enable(USART1, ENABLE);
}

void USART1_IRQHandler(void)
{
    if (USART_GetIntStatus(USART1, USART_INT_RXDNE) != RESET) {
        uint8_t b = (uint8_t)USART_ReceiveData(USART1);
        uint32_t next = (s_rx_head + 1U) % RX_RING_SIZE;
        if (next != s_rx_tail) {
            s_rx_ring[s_rx_head] = b;
            s_rx_head = next;
        }
    }
}

static void uart1_write_bytes(const char *data, uint32_t len)
{
    uint32_t i;
    for (i = 0U; i < len; i++) {
        while (USART_GetFlagStatus(USART1, USART_FLAG_TXDE) == RESET) {
        }
        USART_SendData(USART1, (uint16_t)(uint8_t)data[i]);
    }
    while (USART_GetFlagStatus(USART1, USART_FLAG_TXC) == RESET) {
    }
}

static void uart1_write_str(const char *s)
{
    uart1_write_bytes(s, (uint32_t)strlen(s));
}

__attribute__((noinline)) static uint32_t trigger_div0(void)
{
    volatile uint32_t dividend = 0x12345678U;
    volatile uint32_t divisor = 0U;
    __asm volatile("" : "+r"(dividend), "+r"(divisor));
    g_fault_sink = dividend / divisor;
    return g_fault_sink;
}

static void handle_command_line(char *line, int from_rtt)
{
    size_t n = strlen(line);
    while (n > 0U && (line[n - 1U] == '\r' || line[n - 1U] == '\n' || line[n - 1U] == ' ')) {
        line[n - 1U] = '\0';
        n--;
    }
    while (*line == ' ') {
        line++;
    }
    if (strcmp(line, "PING") == 0) {
        uart1_write_str("N32_PONG\r\n");
        if (from_rtt) {
            const char rtt_pong[] = "N32_RTT_PONG\r\n";
            (void)rtt_min_write_up(0u, rtt_pong, (uint32_t)(sizeof(rtt_pong) - 1u));
        }
    } else if (strcmp(line, "CRASH") == 0 || strcmp(line, "SELFTEST") == 0) {
        uart1_write_str("N32_CRASH_NOW\r\n");
        uint32_t result = trigger_div0();
        /* Only reached when the divisor bug is patched so no HardFault fires. */
        char out[64];
        int m = snprintf(out, sizeof(out), "SELFTEST PASS value=%lu\r\n", (unsigned long)result);
        if (m > 0) {
            uart1_write_bytes(out, (uint32_t)m);
            (void)rtt_min_write_up(0u, out, (uint32_t)m);
        }
    }
}

int main(void)
{
    char line_buf[64];
    uint32_t line_len = 0U;
    uint32_t last_hb = 0U;
    uint32_t phase_start = 0U;
    uint32_t led_phase = 0U;

    /* Enable DIV_0_TRP (SCB->CCR bit 4) */
    SCB->CCR |= SCB_CCR_DIV_0_TRP_Msk;

    systick_config();
    led_gpio_init();
    uart1_gpio_and_periph_init();
    uart1_write_str("N32_BOOT_OK\r\n");
    rtt_min_init();
    { const char rb[] = "N32_RTT boot\r\n"; (void)rtt_min_write_up(0u, rb, (uint32_t)(sizeof(rb) - 1u)); }

    last_hb = g_systick_ms;
    phase_start = g_systick_ms;

    while (1) {
        while (s_rx_tail != s_rx_head) {
            uint8_t b = s_rx_ring[s_rx_tail];
            s_rx_tail = (s_rx_tail + 1U) % RX_RING_SIZE;
            if (b == '\n') {
                line_buf[line_len] = '\0';
                handle_command_line(line_buf, 0);
                line_len = 0U;
            } else if (b != '\r') {
                if (line_len < sizeof(line_buf) - 1U) {
                    line_buf[line_len++] = (char)b;
                } else {
                    line_len = 0U;
                }
            }
        }

        /* Poll RTT Down channel 0 (non-blocking) so `rtt write` closes the loop. */
        {
            char down_tmp[32];
            int32_t dn;
            static char s_rtt_line[64];
            static uint32_t s_rtt_line_len = 0U;
            while ((dn = rtt_min_read_down(0u, down_tmp, (uint32_t)sizeof(down_tmp))) > 0) {
                for (int32_t i = 0; i < dn; ++i) {
                    char ch = down_tmp[i];
                    if (ch == '\n') {
                        s_rtt_line[s_rtt_line_len] = '\0';
                        handle_command_line(s_rtt_line, 1);
                        s_rtt_line_len = 0U;
                    } else if (ch != '\r') {
                        if (s_rtt_line_len < sizeof(s_rtt_line) - 1U) {
                            s_rtt_line[s_rtt_line_len++] = ch;
                        } else {
                            s_rtt_line_len = 0U;
                        }
                    }
                }
            }
        }

        uint32_t now = g_systick_ms;
        if ((now - last_hb) >= 500U) {
            char hb[48];
            int n = snprintf(hb, sizeof(hb), "N32_HB ms=%lu\r\n", (unsigned long)now);
            if (n > 0) {
                uart1_write_bytes(hb, (uint32_t)n);
            { char rh[64]; static uint32_t s_rtt_seq = 0; s_rtt_seq++; int rn = snprintf(rh, sizeof(rh), "N32_RTT seq=%lu ms=%lu\r\n", (unsigned long)s_rtt_seq, (unsigned long)now); if (rn > 0) (void)rtt_min_write_up(0u, rh, (uint32_t)rn); }
            }
            last_hb = now;
        }

        uint32_t elapsed = now - phase_start;
        if (led_phase == 0U) {
            LED_ON(LED1_PORT, LED1_PIN);
            if (elapsed >= 250U) {
                LED_OFF(LED1_PORT, LED1_PIN);
                led_phase = 1U;
                phase_start = now;
            }
        } else if (led_phase == 1U) {
            LED_ON(LED2_PORT, LED2_PIN);
            if (elapsed >= 250U) {
                LED_OFF(LED2_PORT, LED2_PIN);
                led_phase = 2U;
                phase_start = now;
            }
        } else if (led_phase == 2U) {
            LED_ON(LED3_PORT, LED3_PIN);
            if (elapsed >= 250U) {
                LED_OFF(LED3_PORT, LED3_PIN);
                led_phase = 3U;
                phase_start = now;
            }
        } else {
            if (elapsed >= 250U) {
                led_phase = 0U;
                phase_start = now;
            }
        }
    }
}
