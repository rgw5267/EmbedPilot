#include "tx_api.h"
#include "n32g45x.h"
#include "rtt_min.h"
#include <stdint.h>
#include <stdio.h>
#include <string.h>

volatile uint32_t g_sensor_count = 0u;
volatile int32_t g_fault_sink = 0;
volatile uint32_t g_lowstack_runs = 0u;
volatile uint8_t g_stack_burn_sink = 0u;
volatile uint32_t g_rx_drop_count = 0u;
volatile uint32_t g_rx_isr_count = 0u;

#define RX_RING_SIZE 128u
static volatile uint8_t g_rx_ring[RX_RING_SIZE];
static volatile uint32_t g_rx_head = 0u;
static volatile uint32_t g_rx_tail = 0u;

static char g_uart_line[64];
static uint32_t g_uart_line_len = 0u;
static char g_rtt_line[64];
static uint32_t g_rtt_line_len = 0u;

static TX_THREAD tcb_sensor;
static TX_THREAD tcb_worker;
static TX_THREAD tcb_fault;
static TX_SEMAPHORE sem_crash;
static UCHAR stack_sensor[1024] __attribute__((aligned(8)));
static UCHAR stack_worker[2048] __attribute__((aligned(8)));
static UCHAR stack_fault[1024] __attribute__((aligned(8)));

void USART1_IRQHandler(void) {
    if (USART_GetIntStatus(USART1, USART_INT_RXDNE) != RESET ||
        USART_GetFlagStatus(USART1, USART_FLAG_OREF) != RESET) {
        uint8_t b = (uint8_t)USART_ReceiveData(USART1);
        g_rx_isr_count++;
        uint32_t next = (g_rx_head + 1u) % RX_RING_SIZE;
        if (next != g_rx_tail) {
            g_rx_ring[g_rx_head] = b;
            g_rx_head = next;
        } else {
            g_rx_drop_count++;
        }
    }
}

static void uart1_init(void) {
    GPIO_InitType gpio_init;
    USART_InitType usart_init;

    RCC_EnableAPB2PeriphClk(RCC_APB2_PERIPH_GPIOA | RCC_APB2_PERIPH_AFIO | RCC_APB2_PERIPH_USART1, ENABLE);
    GPIO_ConfigPinRemap(GPIO_RMP_SW_JTAG_SW_ENABLE, ENABLE);

    GPIO_InitStruct(&gpio_init);
    gpio_init.Pin = GPIO_PIN_9;
    gpio_init.GPIO_Mode = GPIO_Mode_AF_PP;
    gpio_init.GPIO_Speed = GPIO_Speed_50MHz;
    GPIO_InitPeripheral(GPIOA, &gpio_init);

    gpio_init.Pin = GPIO_PIN_10;
    gpio_init.GPIO_Mode = GPIO_Mode_IPU;
    GPIO_InitPeripheral(GPIOA, &gpio_init);

    USART_StructInit(&usart_init);
    usart_init.BaudRate = 115200u;
    usart_init.WordLength = USART_WL_8B;
    usart_init.StopBits = USART_STPB_1;
    usart_init.Parity = USART_PE_NO;
    usart_init.Mode = USART_MODE_TX | USART_MODE_RX;
    USART_Init(USART1, &usart_init);

    NVIC_SetPriority(USART1_IRQn, 5u);
    NVIC_EnableIRQ(USART1_IRQn);
    USART_ConfigInt(USART1, USART_INT_RXDNE, ENABLE);
    USART_Enable(USART1, ENABLE);
}

static void uart1_write(const char *s, uint32_t len) {
    for (uint32_t i = 0; i < len; ++i) {
        while (USART_GetFlagStatus(USART1, USART_FLAG_TXDE) == RESET) {
        }
        USART_SendData(USART1, (uint16_t)(uint8_t)s[i]);
    }
    while (USART_GetFlagStatus(USART1, USART_FLAG_TXC) == RESET) {
    }
}

static void emit_uart(const char *s, uint32_t len) {
    UINT old = tx_interrupt_control(TX_INT_DISABLE);
    uart1_write(s, len);
    tx_interrupt_control(old);
}

static void emit_both(const char *s, uint32_t len) {
    UINT old = tx_interrupt_control(TX_INT_DISABLE);
    uart1_write(s, len);
    (void)rtt_min_write_up(0u, s, len);
    tx_interrupt_control(old);
}

__attribute__((noinline)) static uint32_t stack_burn_burst(void) {
    volatile uint8_t pad[768];
    uint32_t sum = 0u;
    for (uint32_t i = 0; i < sizeof(pad); ++i) {
        pad[i] = (uint8_t)(0x31u + (i & 0x3Fu));
    }
    for (uint32_t i = 0; i < sizeof(pad); ++i) {
        sum += pad[i];
    }
    g_stack_burn_sink = (uint8_t)sum;
    return sum;
}

__attribute__((noinline)) int faulty_task_div(int a, int b) {
    volatile int dividend = a;
    volatile int divisor = b;
    int quotient = dividend / divisor;
    return quotient;
}

static void FaultTask_entry(ULONG arg) {
    (void)arg;
    for (;;) {
        /* 100-tick bounded wait keeps thread in timeout state (not suspended forever);
           only divide by zero when CRASH actually released the semaphore. */
        UINT st = tx_semaphore_get(&sem_crash, 100u);
        if (st == TX_SUCCESS) {
            int r = faulty_task_div(1234, 0);
            g_fault_sink = r;
        }
    }
}

static void handle_line(char *line, uint32_t len) {
    while (len > 0u && (line[len - 1u] == '\r' || line[len - 1u] == '\n' ||
                        line[len - 1u] == ' ' || line[len - 1u] == '\t')) {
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
    if (len == 4u && memcmp(line, "PING", 4u) == 0) {
        emit_uart("TX_PONG_UART\r\n", sizeof("TX_PONG_UART\r\n") - 1u);
        (void)rtt_min_write_up(0u, "TX_PONG_RTT\r\n", sizeof("TX_PONG_RTT\r\n") - 1u);
    } else if (len == 8u && memcmp(line, "LOWSTACK", 8u) == 0) {
        (void)stack_burn_burst();
        g_lowstack_runs++;
        emit_both("TX_LOWSTACK_DONE\r\n", sizeof("TX_LOWSTACK_DONE\r\n") - 1u);
    } else if (len == 5u && memcmp(line, "CRASH", 5u) == 0) {
        emit_both("TX_CRASH_ARMED FaultTask\r\n", sizeof("TX_CRASH_ARMED FaultTask\r\n") - 1u);
        (void)tx_semaphore_put(&sem_crash);
    }
}

static void WorkerTask_entry(ULONG arg) {
    (void)arg;
    for (;;) {
        while (g_rx_tail != g_rx_head) {
            char ch = (char)g_rx_ring[g_rx_tail];
            g_rx_tail = (g_rx_tail + 1u) % RX_RING_SIZE;
            if (ch == '\n') {
                g_uart_line[g_uart_line_len] = '\0';
                handle_line(g_uart_line, g_uart_line_len);
                g_uart_line_len = 0u;
            } else if (ch != '\r') {
                if (g_uart_line_len < sizeof(g_uart_line) - 1u) {
                    g_uart_line[g_uart_line_len++] = ch;
                } else {
                    g_uart_line_len = 0u;
                }
            }
        }
        char dbuf[32];
        int32_t dn;
        while ((dn = rtt_min_read_down(0u, dbuf, (uint32_t)sizeof(dbuf))) > 0) {
            for (int32_t i = 0; i < dn; ++i) {
                char ch = dbuf[i];
                if (ch == '\n') {
                    g_rtt_line[g_rtt_line_len] = '\0';
                    handle_line(g_rtt_line, g_rtt_line_len);
                    g_rtt_line_len = 0u;
                } else if (ch != '\r') {
                    if (g_rtt_line_len < sizeof(g_rtt_line) - 1u) {
                        g_rtt_line[g_rtt_line_len++] = ch;
                    } else {
                        g_rtt_line_len = 0u;
                    }
                }
            }
        }
        tx_thread_sleep(5u);
    }
}

static void SensorTask_entry(ULONG arg) {
    (void)arg;
    uint32_t last_hb = tx_time_get();
    for (;;) {
        g_sensor_count++;
        uint32_t now = tx_time_get();
        if (now - last_hb >= 200u) {
            last_hb = now;
            char hb[64];
            int n = snprintf(hb, sizeof(hb), "TX_HB tick=%lu sensor=%lu\r\n",
                             (unsigned long)now, (unsigned long)g_sensor_count);
            if (n > 0) {
                uint32_t len = (uint32_t)n < sizeof(hb) ? (uint32_t)n : (uint32_t)sizeof(hb);
                emit_both(hb, len);
            }
        }
        tx_thread_sleep(50u);
    }
}

void tx_application_define(void *first_unused_memory) {
    (void)first_unused_memory;
    (void)tx_semaphore_create(&sem_crash, "CrashSem", 0u);
    (void)tx_thread_create(&tcb_sensor, "SensorTask", SensorTask_entry, 0u,
                           stack_sensor, sizeof(stack_sensor), 10u, 10u, 0u, TX_AUTO_START);
    (void)tx_thread_create(&tcb_worker, "WorkerTask", WorkerTask_entry, 0u,
                           stack_worker, sizeof(stack_worker), 5u, 5u, 0u, TX_AUTO_START);
    (void)tx_thread_create(&tcb_fault, "FaultTask", FaultTask_entry, 0u,
                           stack_fault, sizeof(stack_fault), 15u, 15u, 0u, TX_AUTO_START);
}

int main(void) {
    SCB->CCR |= SCB_CCR_DIV_0_TRP_Msk;
    uart1_init();
    rtt_min_init();
    emit_uart("TX_BOOT_OK\r\n", sizeof("TX_BOOT_OK\r\n") - 1u);
    tx_kernel_enter();
    for (;;) {
    }
}
