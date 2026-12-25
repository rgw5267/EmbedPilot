#include "cmsis_os2.h"
#include "rtx_os.h"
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

static osThreadId_t g_fault_task_id = NULL;
static volatile uint32_t g_crash_requested = 0u;

#define RX_RING_SIZE 128u
static volatile uint8_t g_rx_ring[RX_RING_SIZE];
static volatile uint32_t g_rx_head = 0u;
static volatile uint32_t g_rx_tail = 0u;

static char g_uart_line[64];
static uint32_t g_uart_line_len = 0u;
static char g_rtt_line[64];
static uint32_t g_rtt_line_len = 0u;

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
    __disable_irq();
    uart1_write(s, len);
    __enable_irq();
}

static void emit_both(const char *s, uint32_t len) {
    __disable_irq();
    uart1_write(s, len);
    (void)rtt_min_write_up(0u, s, len);
    __enable_irq();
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

static void FaultTask(void *arg) {
    (void)arg;
    for (;;) {
        (void)osThreadFlagsWait(0x1u, osFlagsWaitAny, 500u);
        if (g_crash_requested != 0u) {
            g_crash_requested = 0u;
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
        emit_uart("RTX5_PONG_UART\r\n", sizeof("RTX5_PONG_UART\r\n") - 1u);
        (void)rtt_min_write_up(0u, "RTX5_PONG_RTT\r\n", sizeof("RTX5_PONG_RTT\r\n") - 1u);
    } else if (len == 8u && memcmp(line, "LOWSTACK", 8u) == 0) {
        (void)stack_burn_burst();
        g_lowstack_runs++;
        emit_both("RTX5_LOWSTACK_DONE\r\n", sizeof("RTX5_LOWSTACK_DONE\r\n") - 1u);
    } else if (len == 5u && memcmp(line, "CRASH", 5u) == 0) {
        emit_both("RTX5_CRASH_ARMED FaultTask\r\n", sizeof("RTX5_CRASH_ARMED FaultTask\r\n") - 1u);
        g_crash_requested = 1u;
        if (g_fault_task_id != NULL) {
            (void)osThreadFlagsSet(g_fault_task_id, 0x1u);
        }
    }
}

static void WorkerTask(void *arg) {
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
        osDelay(5u);
    }
}

static void SensorTask(void *arg) {
    (void)arg;
    uint32_t last_hb = osKernelGetTickCount();
    for (;;) {
        g_sensor_count++;
        uint32_t now = osKernelGetTickCount();
        if (now - last_hb >= 200u) {
            last_hb = now;
            char hb[64];
            int n = snprintf(hb, sizeof(hb), "RTX5_HB tick=%lu sensor=%lu\r\n",
                             (unsigned long)now, (unsigned long)g_sensor_count);
            if (n > 0) {
                uint32_t len = (uint32_t)n < sizeof(hb) ? (uint32_t)n : (uint32_t)sizeof(hb);
                emit_both(hb, len);
            }
        }
        osDelay(50u);
    }
}

void osRtxIdleThread(void *argument) {
    (void)argument;
    for (;;) {
        __asm volatile ("wfi");
    }
}

uint32_t osRtxErrorNotify(uint32_t code, void *object_id) {
    (void)object_id;
    volatile uint32_t sink = code;
    (void)sink;
    return 0u;
}

__attribute__((noinline)) void emit_rtx5_dwarf_layout(void) {
    volatile osRtxThread_t *t = NULL;
    volatile osRtxInfo_t *i = &osRtxInfo;
    if (t != NULL) {
        t->stack_mem = (void *)0;
        t->stack_size = 0u;
        t->sp = 0u;
        t->name = (const char *)0;
        t->priority = 0;
        t->state = 0u;
        t->thread_next = (osRtxThread_t *)0;
        t->delay_next = (osRtxThread_t *)0;
    }
    if (i != NULL && i->thread.run.curr == t) {
        volatile void *p = (void *)i->thread.ready.thread_list;
        (void)p;
        volatile void *d = (void *)i->thread.delay_list;
        (void)d;
        volatile void *w = (void *)i->thread.wait_list;
        (void)w;
        volatile void *k = (void *)i->kernel.tick;
        (void)k;
        volatile const char *oid = i->os_id;
        (void)oid;
    }
}

int main(void) {
    SCB->CCR |= SCB_CCR_DIV_0_TRP_Msk;
    if (SCB->CCR == 0xDEADBEEFu) { emit_rtx5_dwarf_layout(); }
    uart1_init();
    rtt_min_init();
    emit_uart("RTX5_BOOT_OK\r\n", sizeof("RTX5_BOOT_OK\r\n") - 1u);

    (void)osKernelInitialize();

    const osThreadAttr_t sensor_attr = {
        .name = "SensorTask", .priority = (osPriority_t)20, .stack_size = 1024u,
    };
    const osThreadAttr_t worker_attr = {
        .name = "WorkerTask", .priority = (osPriority_t)28, .stack_size = 2048u,
    };
    const osThreadAttr_t fault_attr = {
        .name = "FaultTask", .priority = (osPriority_t)12, .stack_size = 1024u,
    };

    (void)osThreadNew(SensorTask, NULL, &sensor_attr);
    (void)osThreadNew(WorkerTask, NULL, &worker_attr);
    g_fault_task_id = osThreadNew(FaultTask, NULL, &fault_attr);

    (void)osKernelStart();
    for (;;) {
    }
}
