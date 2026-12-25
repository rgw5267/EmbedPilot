#ifndef __RT_CONFIG_H__
#define __RT_CONFIG_H__

/* Minimal RT-Thread v5.2.2 configuration for N32G451VE fixture. */
#define RT_USING_NANO
#define RT_NAME_MAX                     32
#define RT_ALIGN_SIZE                   8
#define RT_CPUS_NR                      1
#define RT_BACKTRACE_LEVEL_MAX_NR       16
#define RT_THREAD_PRIORITY_MAX          32
#define RT_TICK_PER_SECOND              1000
#define RT_USING_OVERFLOW_CHECK
#define RT_USING_HOOK

/* Memory heap (small memory allocator) and IPC */
#define RT_USING_HEAP
#define RT_USING_SMALL_MEM
#define RT_USING_SMALL_MEM_AS_HEAP
#define RT_USING_SEMAPHORE
#define RT_USING_MUTEX
#define RT_USING_EVENT
#define RT_USING_MAILBOX
#define RT_USING_MESSAGEQUEUE

/* IPC flags */
#define RT_IPC_USING_FIFO
#define RT_USING_PRIORITY

/* Kernel console / kservice minimal: rt_kprintf outputs to UART1 via rt_hw_console_output */
#define RT_USING_CONSOLE
#define RT_CONSOLEBUF_SIZE              128
#define RT_KLIBC_USING_LIBC_VSNPRINTF

/* Timer configuration: hard timers only (avoid soft timer thread unless needed) */
#define RT_TIMER_SKIP_LIST_LEVEL        1
#define RT_TIMER_SKIP_LIST_MASK         0x3

/* User main / components: disabled so our own main() in main.c runs via Reset_Handler */
/* #undef RT_USING_USER_MAIN */
/* #undef RT_USING_COMPONENTS_INIT */
/* #undef RT_USING_FINSH */
/* #undef RT_USING_DEBUG */
/* #undef RT_USING_SMP */
/* #undef RT_USING_SIGNALS */

#endif /* __RT_CONFIG_H__ */
