/* Minimal Cortex-M4 firmware fixture with full DWARF debug info.
 * Built with Keil ARM Compiler 6 (armclang) -g -O0; no C library required.
 */

typedef struct {
    unsigned int timeout_ms;
    unsigned int retry_count;
    unsigned char enable;
    unsigned char mode;
    unsigned short flags;
} boot_config_t;

typedef enum {
    MODE_IDLE = 0,
    MODE_ACTIVE = 1,
    MODE_FAULT = 2
} run_mode_t;

boot_config_t g_boot_config = { 5000u, 3u, 1u, 2u, 0x00A5u };
volatile int g_counter = 42;
volatile unsigned int g_array[4] = { 10u, 20u, 30u, 40u };
volatile int *g_counter_ptr = &g_counter;
volatile run_mode_t g_mode = MODE_ACTIVE;

__attribute__((noinline)) int helper_compute(int a, int b)
{
    int sum = a + b;
    int diff = a - b;
    return sum * 2 + diff;
}

__attribute__((noinline)) int unwind_mid(int value)
{
    volatile int local_mid = value + 1;
    return helper_compute(local_mid, 3) + local_mid;
}

__attribute__((noinline)) void trigger_hardfault(int mode)
{
    volatile int numerator = 100;
    volatile int denominator = 0;
    volatile unsigned int *bad_ptr = (volatile unsigned int *)0xFFFFFFF0u;

    if (mode == 0) {
        volatile int result = numerator / denominator;
        (void)result;
    } else if (mode == 1) {
        *bad_ptr = 0x12345678u;
    } else if (mode == 2) {
        __asm volatile("udf #0");
    } else {
        g_counter += mode;
    }
}

int main(void)
{
    volatile int acc = 0;
    acc += unwind_mid(g_counter);
    acc += helper_compute((int)g_boot_config.timeout_ms, (int)g_boot_config.retry_count);
    acc += (int)g_array[0] + *g_counter_ptr;
    if (g_mode == MODE_FAULT) {
        trigger_hardfault(0);
    }
    while (1) {
        g_counter++;
        if (g_counter > 1000000) {
            g_counter = 0;
        }
    }
    return acc;
}
