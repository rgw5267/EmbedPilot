#ifndef RTT_MIN_H
#define RTT_MIN_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* SEGGER RTT mode flags (low 2 bits of Flags). */
#define SEGGER_RTT_MODE_NO_BLOCK_SKIP 0u
#define SEGGER_RTT_MODE_NO_BLOCK_TRIM 1u
#define SEGGER_RTT_MODE_BLOCK_IF_FIFO_FULL 2u

/* 32-bit Cortex-M ring buffer descriptor: exactly 24 bytes, natural alignment. */
typedef struct {
    const char *sName;             /* +0  */
    char *pBuffer;                 /* +4  */
    int32_t SizeOfBuffer;          /* +8  */
    volatile uint32_t WrOff;       /* +12 */
    volatile uint32_t RdOff;       /* +16 */
    uint32_t Flags;                /* +20 */
} rtt_ring_buffer_t;

_Static_assert(sizeof(rtt_ring_buffer_t) == 24, "RTT ring buffer descriptor must be 24 bytes");

typedef struct {
    char acID[16];                 /* +0  */
    uint32_t MaxNumUpBuffers;      /* +16 */
    uint32_t MaxNumDownBuffers;    /* +20 */
    rtt_ring_buffer_t aUp[1];      /* +24 */
    rtt_ring_buffer_t aDown[1];    /* +48 */
} rtt_control_block_t;

_Static_assert(sizeof(rtt_control_block_t) == 72, "RTT control block (1 up + 1 down) must be 72 bytes");

/* Exported symbol for host RAM scan / ELF symbol lookup. */
extern rtt_control_block_t g_rtt_cb;

/* Diagnostic counters (target-side visibility into dropped RTT writes). */
extern volatile uint32_t g_rtt_dropped_writes;
extern volatile uint32_t g_rtt_dropped_bytes;

void rtt_min_init(void);
uint32_t rtt_min_write_up(uint32_t channel, const char *data, uint32_t len);
int32_t rtt_min_read_down(uint32_t channel, char *out, uint32_t max_len);

#ifdef __cplusplus
}
#endif

#endif /* RTT_MIN_H */
