#include <rtthread.h>
#include <rthw.h>
#include "n32g45x.h"
#include "board.h"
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

static struct rt_semaphore g_fault_sem;
static volatile uint32_t g_crash_requested = 0u;

void USART1_IRQHandler(void) {
    if (USART_GetIntStatus(USART1, USART_INT_RXDNE) != RESET ||
        USART_GetFlagStatus(USART1, USART_FLAG_OREF) != RESET) {
        uint8_t b = (uint8_t)USART_ReceiveData(USART1);
        rt_interrupt_enter();
        g_rx_isr_count++;
        uint32_t next = (g_rx_head + 1u) % RX_RING_SIZE;
        if (next != g_rx_tail) {
            g_rx_ring[g_rx_head] = b;
            g_rx_head = next;
        } else {
            g_rx_drop_count++;
        }
        rt_interrupt_leave();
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
    rt_base_t lvl = rt_hw_interrupt_disable();
    uart1_write(s, len);
    rt_hw_interrupt_enable(lvl);
}

static void emit_both(const char *s, uint32_t len) {
    rt_base_t lvl = rt_hw_interrupt_disable();
    uart1_write(s, len);
    (void)rtt_min_write_up(0u, s, len);
    rt_hw_interrupt_enable(lvl);
}

__attribute__((noinline)) static uint32_t stack_burn_burst(void) {
    volatile uint8_t pad[700];
    uint32_t sum = 0u;
    for (uint32_t i = 0; i < sizeof(pad); ++i) {
        pad[i] = (uint8_t)(0x51u + (i & 0x3Fu));
    }
    for (uint32_t i = 0; i < sizeof(pad); ++i) {
        sum += pad[i];
    }
    g_stack_burn_sink = (uint8_t)sum;
    return sum;
}

__attribute__((noinline)) uint32_t faulty_task_div(void) {
    volatile uint32_t dividend = 1234U;
    volatile uint32_t divisor = 0U;
    g_fault_sink = (int32_t)(dividend / divisor); /* fault_line: dividend / divisor */
    return (uint32_t)g_fault_sink;
}

static void FaultTask(void *parameter) {
    (void)parameter;
    for (;;) {
        rt_sem_take(&g_fault_sem, rt_tick_from_millisecond(500));
        if (g_crash_requested != 0u) {
            SCB->CCR |= SCB_CCR_DIV_0_TRP_Msk;
            (void)faulty_task_div();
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
        emit_uart("RTTHREAD_PONG_UART\r\n", sizeof("RTTHREAD_PONG_UART\r\n") - 1u);
        (void)rtt_min_write_up(0u, "RTTHREAD_PONG_RTT\r\n", sizeof("RTTHREAD_PONG_RTT\r\n") - 1u);
    } else if (len == 8u && memcmp(line, "LOWSTACK", 8u) == 0) {
        (void)stack_burn_burst();
        g_lowstack_runs++;
        emit_both("RTTHREAD_LOWSTACK_DONE\r\n", sizeof("RTTHREAD_LOWSTACK_DONE\r\n") - 1u);
    } else if (len == 5u && memcmp(line, "CRASH", 5u) == 0) {
        emit_both("RTTHREAD_CRASH_ARMED FaultTask\r\n", sizeof("RTTHREAD_CRASH_ARMED FaultTask\r\n") - 1u);
        g_crash_requested = 1u;
        (void)rt_sem_release(&g_fault_sem);
    }
}

static void drain_stream(char *buf, uint32_t *len, const uint8_t *data, uint32_t n) {
    for (uint32_t i = 0; i < n; ++i) {
        uint8_t b = data[i];
        if (b == '\n') {
            handle_line(buf, *len);
            *len = 0u;
        } else if (b != '\r' && *len < 63u) {
            buf[(*len)++] = (char)b;
        }
    }
}

static void WorkerTask(void *parameter) {
    (void)parameter;
    char uart_line[64];
    uint32_t uart_len = 0u;
    char rtt_line[64];
    uint32_t rtt_len = 0u;
    for (;;) {
        uint8_t local[64];
        uint32_t cnt = 0u;
        __disable_irq();
        while (g_rx_tail != g_rx_head && cnt < sizeof(local)) {
            local[cnt++] = g_rx_ring[g_rx_tail];
            g_rx_tail = (g_rx_tail + 1u) % RX_RING_SIZE;
        }
        __enable_irq();
        if (cnt > 0u) {
            drain_stream(uart_line, &uart_len, local, cnt);
        }
        char rbuf[64];
        int32_t rn = rtt_min_read_down(0u, rbuf, sizeof(rbuf));
        if (rn > 0) {
            drain_stream(rtt_line, &rtt_len, (const uint8_t *)rbuf, (uint32_t)rn);
        }
        rt_thread_mdelay(5);
    }
}

static void SensorTask(void *parameter) {
    (void)parameter;
    rt_tick_t last_hb = rt_tick_get();
    for (;;) {
        g_sensor_count++;
        rt_tick_t now = rt_tick_get();
        if (now - last_hb >= rt_tick_from_millisecond(200)) {
            last_hb = now;
            char hb[80];
            int n = snprintf(hb, sizeof(hb), "RTTHREAD_HB tick=%lu sensor=%lu\r\n",
                             (unsigned long)(now * (1000u / RT_TICK_PER_SECOND)),
                             (unsigned long)g_sensor_count);
            if (n > 0) {
                emit_both(hb, (uint32_t)n);
            }
        }
        rt_thread_mdelay(50);
    }
}

static struct rt_thread s_sensor_tcb;
static struct rt_thread s_worker_tcb;
static struct rt_thread s_fault_tcb;
static rt_uint8_t s_sensor_stack[1024] __attribute__((aligned(8)));
static rt_uint8_t s_worker_stack[2048] __attribute__((aligned(8)));
static rt_uint8_t s_fault_stack[1024] __attribute__((aligned(8)));

/* SVC slot: RT-Thread cortex-m4 switches via PendSV; provide explicit SVC_Handler symbol
 * so vector slot 11 resolves to a named strong handler. */
void SVC_Handler(void) {
}

int main(void) {
    /* Follow rtthread_startup() order with our static tasks created after board/heap init. */
    rt_hw_local_irq_disable();
    extern void rt_hw_board_init(void);
    rt_hw_board_init();
    uart1_init();

    rt_sem_init(&g_fault_sem, "faultsem", 0, RT_IPC_FLAG_PRIO);

    if (rt_thread_init(&s_fault_tcb, "FaultTask", FaultTask, RT_NULL,
                       s_fault_stack, sizeof(s_fault_stack), 12, 10) != RT_EOK) {
        rt_kprintf("FaultTask init failed\r\n");
    }
    if (rt_thread_init(&s_sensor_tcb, "SensorTask", SensorTask, RT_NULL,
                       s_sensor_stack, sizeof(s_sensor_stack), 10, 10) != RT_EOK) {
        rt_kprintf("SensorTask init failed\r\n");
    }
    if (rt_thread_init(&s_worker_tcb, "WorkerTask", WorkerTask, RT_NULL,
                       s_worker_stack, sizeof(s_worker_stack), 8, 5) != RT_EOK) {
        rt_kprintf("WorkerTask init failed\r\n");
    }

    rt_system_timer_init();
    rt_system_scheduler_init();
    rt_thread_startup(&s_fault_tcb);
    rt_thread_startup(&s_sensor_tcb);
    rt_thread_startup(&s_worker_tcb);
    rt_system_timer_thread_init();
    rt_thread_idle_init();
    rt_thread_defunct_init();
    rt_system_scheduler_start();

    for (;;) {
    }
    return 0;
}
