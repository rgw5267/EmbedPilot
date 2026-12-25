#include "rtt_min.h"

__attribute__((used, aligned(4))) rtt_control_block_t g_rtt_cb;
volatile uint32_t g_rtt_dropped_writes;
volatile uint32_t g_rtt_dropped_bytes;

static char g_rtt_up_buf0[1024] __attribute__((aligned(4)));
static char g_rtt_down_buf0[1024] __attribute__((aligned(4)));
static const char g_rtt_up_name[] = "Terminal";
static const char g_rtt_down_name[] = "Terminal";

void rtt_min_init(void) {
    const char id[16] = {'S', 'E', 'G', 'G', 'E', 'R', ' ', 'R', 'T', 'T', 0, 0, 0, 0, 0, 0};
    for (int i = 0; i < 16; ++i) {
        g_rtt_cb.acID[i] = id[i];
    }
    g_rtt_cb.MaxNumUpBuffers = 1u;
    g_rtt_cb.MaxNumDownBuffers = 1u;

    g_rtt_cb.aUp[0].sName = g_rtt_up_name;
    g_rtt_cb.aUp[0].pBuffer = g_rtt_up_buf0;
    g_rtt_cb.aUp[0].SizeOfBuffer = (int32_t)sizeof(g_rtt_up_buf0);
    g_rtt_cb.aUp[0].WrOff = 0u;
    g_rtt_cb.aUp[0].RdOff = 0u;
    g_rtt_cb.aUp[0].Flags = SEGGER_RTT_MODE_NO_BLOCK_SKIP;

    g_rtt_cb.aDown[0].sName = g_rtt_down_name;
    g_rtt_cb.aDown[0].pBuffer = g_rtt_down_buf0;
    g_rtt_cb.aDown[0].SizeOfBuffer = (int32_t)sizeof(g_rtt_down_buf0);
    g_rtt_cb.aDown[0].WrOff = 0u;
    g_rtt_cb.aDown[0].RdOff = 0u;
    g_rtt_cb.aDown[0].Flags = SEGGER_RTT_MODE_NO_BLOCK_SKIP;
}

static uint32_t rtt_free_space(const rtt_ring_buffer_t *rb) {
    uint32_t size = (uint32_t)rb->SizeOfBuffer;
    uint32_t wr = rb->WrOff;
    uint32_t rd = rb->RdOff;
    if (wr >= size || rd >= size || size == 0u) {
        return 0u;
    }
    /* Leave one byte gap so WrOff == RdOff unambiguously means empty. */
    return (rd > wr) ? (rd - wr - 1u) : (size - wr + rd - 1u);
}

uint32_t rtt_min_write_up(uint32_t channel, const char *data, uint32_t len) {
    if (channel >= g_rtt_cb.MaxNumUpBuffers || data == 0 || len == 0u) {
        return 0u;
    }
    rtt_ring_buffer_t *rb = &g_rtt_cb.aUp[channel];
    uint32_t size = (uint32_t)rb->SizeOfBuffer;
    uint32_t free_bytes = rtt_free_space(rb);
    uint32_t mode = rb->Flags & 3u;

    if (len > free_bytes) {
        if (mode == SEGGER_RTT_MODE_NO_BLOCK_TRIM) {
            len = free_bytes;
        } else if (mode == SEGGER_RTT_MODE_NO_BLOCK_SKIP) {
            g_rtt_dropped_writes++;
            g_rtt_dropped_bytes += len;
            return 0u;
        }
    }

    uint32_t written = 0u;
    uint32_t wr = rb->WrOff;
    for (uint32_t i = 0; i < len; ++i) {
        rb->pBuffer[wr] = data[i];
        wr++;
        if (wr >= size) {
            wr = 0u;
        }
        written++;
    }
    rb->WrOff = wr;
    return written;
}

int32_t rtt_min_read_down(uint32_t channel, char *out, uint32_t max_len) {
    if (channel >= g_rtt_cb.MaxNumDownBuffers || out == 0 || max_len == 0u) {
        return 0;
    }
    rtt_ring_buffer_t *rb = &g_rtt_cb.aDown[channel];
    uint32_t size = (uint32_t)rb->SizeOfBuffer;
    uint32_t rd = rb->RdOff;
    uint32_t wr = rb->WrOff;
    uint32_t n = 0u;
    while (n < max_len && rd != wr) {
        out[n++] = rb->pBuffer[rd];
        rd++;
        if (rd >= size) {
            rd = 0u;
        }
    }
    rb->RdOff = rd;
    return (int32_t)n;
}
