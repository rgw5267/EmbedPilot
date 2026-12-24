#include "gd32f30x.h"
#include "FreeRTOS.h"
#include "task.h"
#include "rtt_min.h"
#include <stdint.h>

volatile uint32_t g_sensor_count = 0u;
volatile int32_t g_sensor_wave = 0;
volatile int32_t g_fault_sink = 0;
volatile uint32_t g_lowstack_runs = 0u;
volatile uint8_t g_stack_burn_sink = 0u;

static TaskHandle_t g_fault_task_handle = NULL;
static volatile uint32_t g_lowstack_pending = 0u;

static char g_uart_line[64];
static uint32_t g_uart_line_len = 0u;
static char g_rtt_line[64];
static uint32_t g_rtt_line_len = 0u;

/* USART0 RX interrupt ring buffer: absorbs 115200-baud bursts (~87us/byte) between
 * WorkerTask wakeups without losing bytes to the 1-byte hardware UART buffer. */
#define RX_RING_SIZE 128u
static volatile uint8_t g_rx_ring[RX_RING_SIZE];
static volatile uint16_t g_rx_head = 0u;
static volatile uint16_t g_rx_tail = 0u;
volatile uint32_t g_rx_drop_count = 0u;
volatile uint32_t g_rx_isr_count = 0u;

/* Non-static symbol referenced directly by vector[16 + USART0_IRQn] in startup.s. */
void USART0_IRQHandler(void) {
    if (usart_flag_get(USART0, USART_FLAG_RBNE) != RESET ||
        usart_flag_get(USART0, USART_FLAG_ORERR) != RESET) {
        uint8_t ch = (uint8_t)usart_data_receive(USART0);
        g_rx_isr_count++;
        uint16_t next_head = (uint16_t)((g_rx_head + 1u) % RX_RING_SIZE);
        if (next_head == g_rx_tail) {
            g_rx_drop_count++;
        } else {
            g_rx_ring[g_rx_head] = ch;
            g_rx_head = next_head;
        }
    }
}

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

    /* RBNE RX interrupt at NVIC priority 6 (numeric >= configMAX_SYSCALL_INTERRUPT_PRIORITY>>4 = 5).
     * ISR only touches local ring buffer and never calls FreeRTOS API. */
    usart_interrupt_enable(USART0, USART_INT_RBNE);
    NVIC_SetPriority(USART0_IRQn, 6u);
    NVIC_EnableIRQ(USART0_IRQn);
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

static void emit_both(const char *s, uint32_t len) {
    /* uxCriticalNesting is 0xFFFFFFFF before vTaskStartScheduler; avoid taskENTER_CRITICAL
     * before scheduler starts so BASEPRI is never left masking SysTick/port interrupts. */
    if (xTaskGetSchedulerState() == taskSCHEDULER_RUNNING) {
        taskENTER_CRITICAL();
        uart0_write(s, len);
        (void)rtt_min_write_up(0u, s, len);
        taskEXIT_CRITICAL();
    } else {
        uart0_write(s, len);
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
        static const char pong_u[] = "PONG_UART\r\n";
        static const char pong_r[] = "PONG_RTT\r\n";
        (void)from_uart;
        uart0_write(pong_u, sizeof(pong_u) - 1u);
        (void)rtt_min_write_up(0u, pong_r, sizeof(pong_r) - 1u);
        return;
    }

    if (len == 5u && line[0] == 'C' && line[1] == 'R' && line[2] == 'A' && line[3] == 'S' && line[4] == 'H') {
        static const char ack[] = "CRASH_ARMED FaultTask\r\n";
        emit_both(ack, sizeof(ack) - 1u);
        if (g_fault_task_handle != NULL) {
            xTaskNotifyGive(g_fault_task_handle);
        }
        return;
    }

    if (len == 8u && line[0] == 'L' && line[1] == 'O' && line[2] == 'W' &&
        line[3] == 'S' && line[4] == 'T' && line[5] == 'A' && line[6] == 'C' && line[7] == 'K') {
        static const char ack[] = "LOWSTACK_ARMED WorkerTask\r\n";
        emit_both(ack, sizeof(ack) - 1u);
        g_lowstack_pending = 1u;
        return;
    }
}

/* Intentional divide-by-zero executed in FaultTask context (PSP in FaultTask stack). */
__attribute__((noinline)) int faulty_task_div(int a, int b) {
    volatile int dividend = a;
    volatile int divisor = b;
    /* Faulting source line: integer division by zero triggers DIVBYZERO -> HardFault. */
    int quotient = dividend / divisor;
    return quotient;
}

static void FaultTask(void *argument) {
    (void)argument;
    for (;;) {
        /* 500 ms bounded wait keeps TCB in delayed list (rtos tasks state="blocked")
         * instead of portMAX_DELAY parking on xSuspendedTaskList ("suspended"). */
        uint32_t notified = ulTaskNotifyTake(pdTRUE, pdMS_TO_TICKS(500u));
        if (notified > 0u) {
            g_fault_sink = faulty_task_div(1234, 0);
        }
    }
}

__attribute__((noinline)) static void burn_worker_stack_once(void) {
    volatile uint8_t pad[900];
    volatile uint32_t sum = 0u;
    for (uint32_t i = 0u; i < sizeof(pad); ++i) {
        pad[i] = (uint8_t)((i * 7u) ^ 0x5Au);
    }
    for (uint32_t i = 0u; i < sizeof(pad); ++i) {
        sum += pad[i];
    }
    g_stack_burn_sink = (uint8_t)(sum & 0xFFu);
    g_lowstack_runs++;
}

static void poll_uart_rx(void) {
    for (;;) {
        /* Pop one byte from ISR ring atomically (short PRIMASK critical section). */
        uint32_t primask = __get_PRIMASK();
        __disable_irq();
        uint16_t tail = g_rx_tail;
        int has_byte = (tail != g_rx_head);
        uint8_t byte = 0u;
        if (has_byte) {
            byte = g_rx_ring[tail];
            g_rx_tail = (uint16_t)((tail + 1u) % RX_RING_SIZE);
        }
        __set_PRIMASK(primask);

        if (!has_byte) {
            break;
        }
        char ch = (char)byte;
        if (ch == '\n') {
            handle_command(g_uart_line, g_uart_line_len, 1);
            g_uart_line_len = 0u;
        } else if (g_uart_line_len < sizeof(g_uart_line)) {
            g_uart_line[g_uart_line_len++] = ch;
        } else {
            g_uart_line_len = 0u;
        }
    }
}

static void poll_rtt_down(void) {
    char tmp[32];
    int32_t n;
    while ((n = rtt_min_read_down(0u, tmp, sizeof(tmp))) > 0) {
        for (int32_t i = 0; i < n; ++i) {
            char ch = tmp[i];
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

/* WorkerTask: 512 words (2048 bytes) stack leaves room for 900-byte pad[900] burst. */
static void WorkerTask(void *argument) {
    (void)argument;
    for (;;) {
        (void)ulTaskNotifyTake(pdTRUE, pdMS_TO_TICKS(5u));
        if (g_lowstack_pending != 0u) {
            g_lowstack_pending = 0u;
            burn_worker_stack_once();
        }
        poll_uart_rx();
        poll_rtt_down();
    }
}

static void SensorTask(void *argument) {
    (void)argument;
    TickType_t last_wake = xTaskGetTickCount();
    for (;;) {
        vTaskDelayUntil(&last_wake, pdMS_TO_TICKS(50u));
        g_sensor_count++;
        uint32_t phase = g_sensor_count % 40u;
        g_sensor_wave = (phase < 20u) ? (int32_t)phase : (int32_t)(40u - phase);

        if ((g_sensor_count % 4u) == 0u) {
            char line[64];
            const char p1[] = "TASK_HB tick=";
            const char p2[] = " sensor=";
            uint32_t pos = 0u;
            for (uint32_t i = 0u; i < sizeof(p1) - 1u; ++i) {
                line[pos++] = p1[i];
            }
            pos += u32_to_dec(xTaskGetTickCount(), line + pos);
            for (uint32_t i = 0u; i < sizeof(p2) - 1u; ++i) {
                line[pos++] = p2[i];
            }
            pos += u32_to_dec(g_sensor_count, line + pos);
            line[pos++] = '\r';
            line[pos++] = '\n';
            emit_both(line, pos);
        }
    }
}

int main(void) {
    /* Enable divide-by-zero trap so integer /0 escalates UsageFault -> HardFault. */
    *(volatile uint32_t *)0xE000ED14u |= (1u << 4);

    SystemCoreClockUpdate();
    uart0_init();
    rtt_min_init();

    static const char boot_msg[] = "FreeRTOS fixture boot: GD32F303VE 120MHz USART0 115200 8N1\r\n";
    emit_both(boot_msg, sizeof(boot_msg) - 1u);

    (void)xTaskCreate(SensorTask, "SensorTask", 256u, NULL, 2u, NULL);
    (void)xTaskCreate(WorkerTask, "WorkerTask", 512u, NULL, 3u, NULL);
    (void)xTaskCreate(FaultTask, "FaultTask", 256u, NULL, 1u, &g_fault_task_handle);

    vTaskStartScheduler();
    for (;;) {
    }
}
