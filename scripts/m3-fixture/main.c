#include "gd32f30x.h"
#include "rtt_min.h"
#include <stdint.h>

typedef struct {
    uint32_t timeout_ms;
    uint32_t retry_count;
    uint32_t mode;
    uint32_t flags;
} boot_config_t;

volatile int32_t g_wave = 0;
volatile uint32_t g_tick_count = 0;
volatile uint32_t g_boot_config_fields_touch = 0;
boot_config_t g_boot_config = {
    .timeout_ms = 1000u,
    .retry_count = 0u,
    .mode = 1u,
    .flags = 0xA5u,
};

static char g_uart_line[128];
static uint32_t g_uart_line_len = 0u;
static char g_rtt_line[128];
static uint32_t g_rtt_line_len = 0u;

static void uart0_init(void) {
    rcu_periph_clock_enable(RCU_GPIOA);
    rcu_periph_clock_enable(RCU_AF);
    rcu_periph_clock_enable(RCU_USART0);

    /* PA9 = USART0_TX (alternate push-pull), PA10 = USART0_RX (input pull-up). */
    gpio_init(GPIOA, GPIO_MODE_AF_PP, GPIO_OSPEED_50MHZ, GPIO_PIN_9);
    gpio_init(GPIOA, GPIO_MODE_IPU, GPIO_OSPEED_50MHZ, GPIO_PIN_10);
    gpio_bit_set(GPIOA, GPIO_PIN_10);

    usart_baudrate_set(USART0, 115200u);
    usart_word_length_set(USART0, USART_WL_8BIT);
    usart_stop_bit_set(USART0, USART_STB_1BIT);
    usart_parity_config(USART0, USART_PM_NONE);
    usart_hardware_flow_rts_config(USART0, USART_RTS_DISABLE);
    usart_hardware_flow_cts_config(USART0, USART_CTS_DISABLE);
    usart_receive_config(USART0, USART_RECEIVE_ENABLE);
    usart_transmit_config(USART0, USART_TRANSMIT_ENABLE);
    usart_enable(USART0);
}

static void uart0_write(const char *data, uint32_t len) {
    for (uint32_t i = 0; i < len; ++i) {
        while (usart_flag_get(USART0, USART_FLAG_TBE) == RESET) {
        }
        usart_data_transmit(USART0, (uint16_t)(uint8_t)data[i]);
    }
}

static uint32_t u32_to_dec(uint32_t v, char *buf) {
    char tmp[12];
    uint32_t n = 0u;
    do {
        tmp[n++] = (char)('0' + (v % 10u));
        v /= 10u;
    } while (v != 0u);
    for (uint32_t i = 0; i < n; ++i) {
        buf[i] = tmp[n - 1u - i];
    }
    return n;
}

static uint32_t i32_to_dec(int32_t v, char *buf) {
    if (v < 0) {
        buf[0] = '-';
        uint32_t mag = (uint32_t)(-(int64_t)v);
        return 1u + u32_to_dec(mag, buf + 1);
    }
    return u32_to_dec((uint32_t)v, buf);
}

static uint32_t cstr_len(const char *s) {
    uint32_t n = 0u;
    while (s[n] != '\0') {
        n++;
    }
    return n;
}

static void emit_both(const char *s, uint32_t len) {
    uart0_write(s, len);
    (void)rtt_min_write_up(0u, s, len);
}

static void emit_to_source(int from_uart, const char *s, uint32_t len) {
    if (from_uart) {
        uart0_write(s, len);
    } else {
        (void)rtt_min_write_up(0u, s, len);
    }
}

static void handle_command(char *line, uint32_t len, int from_uart) {
    while (len > 0u && (line[len - 1u] == '\r' || line[len - 1u] == ' ' || line[len - 1u] == '\t')) {
        len--;
    }
    uint32_t start = 0u;
    while (start < len && (line[start] == ' ' || line[start] == '\t')) {
        start++;
    }
    line += start;
    len -= start;
    if (len == 0u) {
        return;
    }

    if (len == 4u && line[0] == 'P' && line[1] == 'I' && line[2] == 'N' && line[3] == 'G') {
        static const char pong_u[] = "PONG_UART\n";
        static const char pong_r[] = "PONG_RTT\n";
        static const char src_u[] = "PING_SRC=UART\n";
        static const char src_r[] = "PING_SRC=RTT\n";
        uart0_write(pong_u, sizeof(pong_u) - 1u);
        (void)rtt_min_write_up(0u, pong_r, sizeof(pong_r) - 1u);
        emit_to_source(from_uart, from_uart ? src_u : src_r, sizeof(src_u) - 1u);
        return;
    }

    if (len == 5u && line[0] == 'B' && line[1] == 'U' && line[2] == 'R' && line[3] == 'S' && line[4] == 'T') {
        char burst[32];
        for (uint32_t i = 0u; i < 200u; ++i) {
            burst[0] = 'B';
            burst[1] = 'U';
            burst[2] = 'R';
            burst[3] = 'S';
            burst[4] = 'T';
            burst[5] = ' ';
            burst[6] = 'i';
            burst[7] = '=';
            uint32_t pos = 8u + u32_to_dec(i, burst + 8);
            burst[pos++] = '\n';
            (void)rtt_min_write_up(0u, burst, pos);
        }
        return;
    }

    char out[160];
    const char prefix[] = "ECHO:";
    for (uint32_t i = 0u; i < sizeof(prefix) - 1u; ++i) {
        out[i] = prefix[i];
    }
    uint32_t pos = sizeof(prefix) - 1u;
    uint32_t copy_len = len;
    if (copy_len > 140u) {
        copy_len = 140u;
    }
    for (uint32_t i = 0u; i < copy_len; ++i) {
        out[pos++] = line[i];
    }
    out[pos++] = '\n';
    emit_to_source(from_uart, out, pos);
}

void SysTick_Handler(void) {
    g_tick_count++;
    /* Triangle wave: period 2000 ms, range -500..500. */
    uint32_t phase = g_tick_count % 2000u;
    if (phase < 1000u) {
        g_wave = (int32_t)phase - 500;
    } else {
        g_wave = 500 - (int32_t)(phase - 1000u);
    }
    g_boot_config.retry_count = (g_tick_count / 1000u) % 10u;
    g_boot_config.flags = 0xA5u ^ (g_tick_count & 0xFu);
}

int main(void) {
    SystemCoreClockUpdate();
    uart0_init();
    rtt_min_init();
    g_boot_config.timeout_ms = 1000u;
    g_boot_config.retry_count = 0u;
    g_boot_config.mode = 1u;
    g_boot_config.flags = 0xA5u;

    /* SysTick 1 ms interrupt at SystemCoreClock (120 MHz after HXTAL=24 MHz PLL). */
    SysTick->LOAD = (SystemCoreClock / 1000u) - 1u;
    SysTick->VAL = 0u;
    SysTick->CTRL = SysTick_CTRL_CLKSOURCE_Msk | SysTick_CTRL_TICKINT_Msk | SysTick_CTRL_ENABLE_Msk;

    static const char boot_msg[] = "M3 fixture boot: USART0 PA9/PA10 115200 8N1, RTT CB ready\n";
    emit_both(boot_msg, sizeof(boot_msg) - 1u);

    uint32_t last_log_ms = g_tick_count;
    for (;;) {
        uint32_t now_ms = g_tick_count;
        if ((uint32_t)(now_ms - last_log_ms) >= 100u) {
            last_log_ms = now_ms;
            char msg[64];
            const char p1[] = "TICK seq=";
            for (uint32_t i = 0u; i < sizeof(p1) - 1u; ++i) {
                msg[i] = p1[i];
            }
            uint32_t pos = sizeof(p1) - 1u;
            pos += u32_to_dec(now_ms, msg + pos);
            const char p2[] = " wave=";
            for (uint32_t i = 0u; i < sizeof(p2) - 1u; ++i) {
                msg[pos++] = p2[i];
            }
            pos += i32_to_dec(g_wave, msg + pos);
            msg[pos++] = '\n';
            emit_both(msg, pos);
        }

        /* Poll UART0 RX (non-blocking). */
        while (usart_flag_get(USART0, USART_FLAG_RBNE) != RESET) {
            char ch = (char)(uint8_t)usart_data_receive(USART0);
            if (ch == '\n') {
                handle_command(g_uart_line, g_uart_line_len, 1);
                g_uart_line_len = 0u;
            } else if (g_uart_line_len < sizeof(g_uart_line)) {
                g_uart_line[g_uart_line_len++] = ch;
            } else {
                g_uart_line_len = 0u;
            }
        }

        /* Poll RTT Down channel 0 (non-blocking). */
        char down_tmp[32];
        int32_t dn;
        while ((dn = rtt_min_read_down(0u, down_tmp, sizeof(down_tmp))) > 0) {
            for (int32_t i = 0; i < dn; ++i) {
                char ch = down_tmp[i];
                if (ch == '\n') {
                    handle_command(g_rtt_line, g_rtt_line_len, 0);
                    g_rtt_line_len = 0u;
                } else if (g_rtt_line_len < sizeof(g_rtt_line)) {
                    g_rtt_line[g_rtt_line_len++] = ch;
                } else {
                    g_rtt_line_len = 0u;
                }
            }
        }
    }
}
