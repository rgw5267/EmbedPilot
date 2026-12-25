#include <zephyr/kernel.h>
#include <zephyr/drivers/uart.h>
#include <zephyr/drivers/gpio.h>
#include <zephyr/sys/printk.h>
#include <zephyr/sys/ring_buffer.h>
#include <zephyr/sys/util.h>
#include <zephyr/arch/cpu.h>
#include <stdint.h>
#include <string.h>

volatile uint32_t g_sensor_count = 0u;
volatile int32_t g_fault_sink = 0;
volatile uint32_t g_lowstack_runs = 0u;
volatile uint8_t g_stack_burn_sink = 0u;

/* Debugger mailbox: 1=PING, 2=LOWSTACK, 3=CRASH */
volatile uint32_t g_cmd = 0u;
volatile uint32_t g_cmd_ack = 0u;

#define RX_RING_SIZE 128u
static volatile uint8_t g_rx_ring[RX_RING_SIZE];
static volatile uint32_t g_rx_head = 0u;
static volatile uint32_t g_rx_tail = 0u;
volatile uint32_t g_rx_isr_count = 0u;
volatile uint32_t g_rx_drop_count = 0u;

static const struct device *const uart0_dev = DEVICE_DT_GET(DT_NODELABEL(usart0));

static struct k_sem g_fault_sem;
static volatile uint32_t g_crash_requested = 0u;
static struct k_mutex g_out_lock;

/* UART IRQ RX ISR: push received bytes into 128-byte ring buffer. */
static void uart_rx_isr(const struct device *dev, void *user_data) {
    ARG_UNUSED(user_data);
    while (uart_irq_update(dev) && uart_irq_is_pending(dev)) {
        if (uart_irq_rx_ready(dev)) {
            uint8_t buf[32];
            int n = uart_fifo_read(dev, buf, sizeof(buf));
            if (n > 0) {
                for (int i = 0; i < n; ++i) {
                    uint32_t head = g_rx_head;
                    uint32_t next = (head + 1u) % RX_RING_SIZE;
                    g_rx_isr_count++;
                    if (next != g_rx_tail) {
                        g_rx_ring[head] = buf[i];
                        g_rx_head = next;
                    } else {
                        g_rx_drop_count++;
                    }
                }
            }
        }
    }
}

static void uart_write_line(const char *s, size_t len) {
    for (size_t i = 0; i < len; ++i) {
        uart_poll_out(uart0_dev, (unsigned char)s[i]);
    }
}

static void emit_line(const char *s) {
    size_t len = strlen(s);
    if (k_mutex_lock(&g_out_lock, K_MSEC(20)) == 0) {
        uart_write_line(s, len);
        k_mutex_unlock(&g_out_lock);
    } else {
        uart_write_line(s, len);
    }
}

/* Consume ~700 bytes of WorkerTask's stack with non-0xAA data. */
__attribute__((noinline)) static uint32_t stack_burn_burst(void) {
    volatile uint8_t pad[700];
    uint32_t sum = 0u;
    for (uint32_t i = 0; i < sizeof(pad); ++i) {
        pad[i] = (uint8_t)(0x37u + (i & 0x5Fu));
        if (pad[i] == 0xAAu) {
            pad[i] = 0x55u;
        }
    }
    for (uint32_t i = 0; i < sizeof(pad); ++i) {
        sum += pad[i];
    }
    g_stack_burn_sink = (uint8_t)sum;
    return sum;
}

__attribute__((noinline)) uint32_t faulty_task_div(void) {
    SCB->CCR |= (1u << 4); /* DIV_0_TRP */
    volatile uint32_t dividend = 1234U;
    volatile uint32_t divisor = 0U;
    g_fault_sink = (int32_t)(dividend / divisor); /* fault_line: dividend / divisor */
    return (uint32_t)g_fault_sink;
}

static void FaultTask(void *p1, void *p2, void *p3) {
    ARG_UNUSED(p1);
    ARG_UNUSED(p2);
    ARG_UNUSED(p3);
    for (;;) {
        (void)k_sem_take(&g_fault_sem, K_MSEC(500));
        if (g_crash_requested != 0u) {
            emit_line("ZEP_CRASH_ARMED FaultTask\r\n");
            SCB->CCR |= (1u << 4);
            (void)faulty_task_div();
        }
    }
}

static void handle_command(uint32_t cmd, int from_uart, const char *line, size_t len) {
    (void)from_uart;
    (void)line;
    (void)len;
    if (cmd == 1u) {
        emit_line("ZEP_PONG_UART\r\n");
    } else if (cmd == 2u) {
        (void)stack_burn_burst();
        g_lowstack_runs++;
        emit_line("ZEP_LOWSTACK_DONE\r\n");
    } else if (cmd == 3u) {
        g_crash_requested = 1u;
        (void)k_sem_give(&g_fault_sem);
    }
}

static void drain_uart_commands(void) {
    char line[64];
    uint32_t len = 0u;
    uint8_t local[64];
    uint32_t cnt = 0u;

    unsigned int key = irq_lock();
    while (g_rx_tail != g_rx_head && cnt < sizeof(local)) {
        local[cnt++] = g_rx_ring[g_rx_tail];
        g_rx_tail = (g_rx_tail + 1u) % RX_RING_SIZE;
    }
    irq_unlock(key);

    for (uint32_t i = 0; i < cnt; ++i) {
        uint8_t b = local[i];
        if (b == '\n') {
            while (len > 0u && (line[len - 1u] == '\r' || line[len - 1u] == ' ')) {
                len--;
            }
            if (len == 4u && memcmp(line, "PING", 4u) == 0) {
                handle_command(1u, 1, line, len);
            } else if (len == 8u && memcmp(line, "LOWSTACK", 8u) == 0) {
                handle_command(2u, 1, line, len);
            } else if (len == 5u && memcmp(line, "CRASH", 5u) == 0) {
                handle_command(3u, 1, line, len);
            }
            len = 0u;
        } else if (b != '\r' && len < sizeof(line)) {
            line[len++] = (char)b;
        }
    }
}

static void WorkerTask(void *p1, void *p2, void *p3) {
    ARG_UNUSED(p1);
    ARG_UNUSED(p2);
    ARG_UNUSED(p3);
    for (;;) {
        drain_uart_commands();
        uint32_t c = g_cmd;
        if (c != 0u) {
            g_cmd = 0u;
            handle_command(c, 0, NULL, 0u);
            g_cmd_ack = c;
        }
        k_msleep(5);
    }
}

static void SensorTask(void *p1, void *p2, void *p3) {
    ARG_UNUSED(p1);
    ARG_UNUSED(p2);
    ARG_UNUSED(p3);
    int64_t last_hb = k_uptime_get();
    for (;;) {
        g_sensor_count++;
        int64_t now = k_uptime_get();
        if (now - last_hb >= 200) {
            last_hb = now;
            char hb[80];
            int n = snprintk(hb, sizeof(hb), "ZEP_HB tick=%lld sensor=%lu\r\n",
                             (long long)now, (unsigned long)g_sensor_count);
            if (n > 0) {
                emit_line(hb);
            }
        }
        k_msleep(50);
    }
}

/* Static thread stacks and TCBs. Priority: Sensor=8, Worker=6, Fault=10 (lower = higher prio). */
K_THREAD_STACK_DEFINE(sensor_stack, 1024);
K_THREAD_STACK_DEFINE(worker_stack, 2048);
K_THREAD_STACK_DEFINE(fault_stack, 1024);

static struct k_thread sensor_tcb;
static struct k_thread worker_tcb;
static struct k_thread fault_tcb;

/* Deterministic PA9 (USART0 TX, AF push-pull 50MHz = 0xB) / PA10 (RX, floating input = 0x4) pinmux. */
static void usart0_pins_ensure_afio(void) {
    volatile uint32_t *rcu_apb2en = (volatile uint32_t *)0x40021018u;
    volatile uint32_t *afio_pcf0  = (volatile uint32_t *)0x40010004u;
    volatile uint32_t *gpioa_ctl1 = (volatile uint32_t *)0x40010804u;
    *rcu_apb2en |= (1u << 0) | (1u << 2); /* AFIOEN + IOPAEN */
    *afio_pcf0 &= ~(3u << 2);              /* USART0 no remap (PA9/PA10) */
    uint32_t ctl1 = *gpioa_ctl1;
    ctl1 = (ctl1 & ~((0xFu << 4) | (0xFu << 8))) | (0xBu << 4) | (0x4u << 8);
    *gpioa_ctl1 = ctl1;
}

int main(void) {
    usart0_pins_ensure_afio();
    k_sem_init(&g_fault_sem, 0, 1);
    k_mutex_init(&g_out_lock);
    SCB->CCR |= (1u << 4);

    if (device_is_ready(uart0_dev)) {
        (void)uart_irq_callback_user_data_set(uart0_dev, uart_rx_isr, NULL);
        uart_irq_rx_enable(uart0_dev);
    }

    k_thread_create(&fault_tcb, fault_stack, K_THREAD_STACK_SIZEOF(fault_stack),
                    FaultTask, NULL, NULL, NULL, 10, 0, K_NO_WAIT);
    k_thread_name_set(&fault_tcb, "FaultTask");

    k_thread_create(&sensor_tcb, sensor_stack, K_THREAD_STACK_SIZEOF(sensor_stack),
                    SensorTask, NULL, NULL, NULL, 8, 0, K_NO_WAIT);
    k_thread_name_set(&sensor_tcb, "SensorTask");

    k_thread_create(&worker_tcb, worker_stack, K_THREAD_STACK_SIZEOF(worker_stack),
                    WorkerTask, NULL, NULL, NULL, 6, 0, K_NO_WAIT);
    k_thread_name_set(&worker_tcb, "WorkerTask");

    /* Keep main() thread alive and sleeping so _kernel.threads has clean lifecycle. */
    for (;;) {
        k_msleep(1000);
    }
    return 0;
}

