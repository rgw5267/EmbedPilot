//! Host-side SEGGER RTT: pure control-block/descriptor parsing, ring buffer
//! math, CB scanning and `RdOff` consumption (IO injected via closures).

use serde::{Deserialize, Serialize};

use ep_core::{codes, ErrorCategory, ErrorInfo, TargetInfo};

/// Length of `"SEGGER RTT"` signature in `acID[0..10]`.
pub const RTT_ID_PREFIX: &[u8; 10] = b"SEGGER RTT";
/// Bytes in the RTT control block fixed header (`acID` + 2 u32 counts).
pub const RTT_CB_HEADER_BYTES: usize = 24;
/// Bytes in each SEGGER RTT ring buffer descriptor on 32-bit Cortex-M.
pub const RTT_DESC_BYTES: usize = 24;
/// Offset of `Up[0]` descriptor relative to CB start.
pub const RTT_UP_DESC_OFFSET: usize = 24;

/// Scan chunk size (2 KiB) with 64-byte overlap (>= 24B header + 24B descriptor)
/// so a candidate CB header+Up[0] descriptor is never skipped at chunk seams.
pub const CB_SCAN_CHUNK: usize = 2048;
pub const CB_SCAN_OVERLAP: usize = 64;

/// SEGGER RTT buffer mode decoded from `Flags & 3`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RttMode {
    #[serde(rename = "NO_BLOCK_SKIP")]
    NoBlockSkip,
    #[serde(rename = "NO_BLOCK_TRIM")]
    NoBlockTrim,
    #[serde(rename = "BLOCK_IF_FIFO_FULL")]
    BlockIfFifoFull,
    #[serde(rename = "UNKNOWN")]
    Unknown(u32),
}

impl RttMode {
    pub fn from_flags(flags: u32) -> Self {
        match flags & 3 {
            0 => Self::NoBlockSkip,
            1 => Self::NoBlockTrim,
            2 => Self::BlockIfFifoFull,
            other => Self::Unknown(other),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoBlockSkip => "NO_BLOCK_SKIP",
            Self::NoBlockTrim => "NO_BLOCK_TRIM",
            Self::BlockIfFifoFull => "BLOCK_IF_FIFO_FULL",
            Self::Unknown(_) => "UNKNOWN",
        }
    }
}

/// Validated control block summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RttControlBlockInfo {
    pub address: u32,
    pub max_up_buffers: u32,
    pub max_down_buffers: u32,
}

/// Validated 24-byte Up channel descriptor (`+0`..`+23` offsets).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpDescriptor {
    pub s_name: u32,         // +0
    pub p_buffer: u32,       // +4
    pub size_of_buffer: u32, // +8
    pub wr_off: u32,         // +12
    pub rd_off: u32,         // +16
    pub flags: u32,          // +20
}

impl UpDescriptor {
    pub fn rtt_mode(&self) -> RttMode {
        RttMode::from_flags(self.flags)
    }

    /// Readable byte count in `[RdOff, WrOff)` modulo ring size.
    pub fn available(&self) -> u32 {
        if self.wr_off >= self.rd_off {
            self.wr_off - self.rd_off
        } else {
            self.size_of_buffer - self.rd_off + self.wr_off
        }
    }
}

fn read_u32_le(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn valid_acid_tail(tail: &[u8]) -> bool {
    // SEGGER pads acID[10..16] with NUL bytes; tolerate printable ASCII tail.
    tail.iter()
        .all(|b| *b == 0 || b.is_ascii_graphic() || *b == b' ')
}

/// Parse and validate the 24-byte CB header (`MaxNumUpBuffers` in `1..=32`).
pub fn parse_control_block_header(
    cb_address: u32,
    header: &[u8],
) -> Result<RttControlBlockInfo, String> {
    if header.len() < RTT_CB_HEADER_BYTES {
        return Err(format!("控制块头长度不足（{} < 24）", header.len()));
    }
    if &header[0..10] != RTT_ID_PREFIX {
        return Err("acID[0..10] 不是 \"SEGGER RTT\"".to_owned());
    }
    if !valid_acid_tail(&header[10..16]) {
        return Err("acID[10..16] 包含非法非零填充字节".to_owned());
    }
    let max_up = read_u32_le(header, 16);
    let max_down = read_u32_le(header, 20);
    if !(1..=32).contains(&max_up) {
        return Err(format!("MaxNumUpBuffers={max_up} 超出 1..=32 合法范围"));
    }
    if max_down > 32 {
        return Err(format!("MaxNumDownBuffers={max_down} 超出 0..=32 合法范围"));
    }
    Ok(RttControlBlockInfo {
        address: cb_address,
        max_up_buffers: max_up,
        max_down_buffers: max_down,
    })
}

/// Parse and validate a 24-byte Up channel descriptor against target RAM bounds.
pub fn parse_up_descriptor(bytes: &[u8], target: &TargetInfo) -> Result<UpDescriptor, String> {
    if bytes.len() < RTT_DESC_BYTES {
        return Err(format!("通道描述符长度不足（{} < 24）", bytes.len()));
    }
    let desc = UpDescriptor {
        s_name: read_u32_le(bytes, 0),
        p_buffer: read_u32_le(bytes, 4),
        size_of_buffer: read_u32_le(bytes, 8),
        wr_off: read_u32_le(bytes, 12),
        rd_off: read_u32_le(bytes, 16),
        flags: read_u32_le(bytes, 20),
    };
    if !(16..=1_048_576).contains(&desc.size_of_buffer) {
        return Err(format!(
            "SizeOfBuffer={} 非法（须在 16..=1048576 内）",
            desc.size_of_buffer
        ));
    }
    if !target.contains_ram(desc.p_buffer, desc.size_of_buffer as usize) {
        return Err(format!(
            "pBuffer=0x{:08X}（大小 {}）不在目标 RAM 0x{:08X}..0x{:08X} 内",
            desc.p_buffer,
            desc.size_of_buffer,
            target.ram_base,
            target.ram_end()
        ));
    }
    if desc.wr_off >= desc.size_of_buffer || desc.rd_off >= desc.size_of_buffer {
        return Err(format!(
            "WrOff={} 或 RdOff={} 超出缓冲区大小 {}",
            desc.wr_off, desc.rd_off, desc.size_of_buffer
        ));
    }
    Ok(desc)
}

/// Validate candidate CB address in RAM (4-byte aligned, room for header + Up[0]).
pub fn is_plausible_cb_address(target: &TargetInfo, addr: u32) -> bool {
    addr % 4 == 0 && target.contains_ram(addr, RTT_CB_HEADER_BYTES + RTT_DESC_BYTES)
}

/// Validated 24-byte Down channel descriptor (`+0`..`+23` offsets).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownDescriptor {
    pub s_name: u32,         // +0
    pub p_buffer: u32,       // +4
    pub size_of_buffer: u32, // +8
    pub wr_off: u32,         // +12
    pub rd_off: u32,         // +16
    pub flags: u32,          // +20
}

impl DownDescriptor {
    pub fn rtt_mode(&self) -> RttMode {
        RttMode::from_flags(self.flags)
    }

    /// Used byte count in `[RdOff, WrOff)` modulo ring size.
    pub fn used(&self) -> u32 {
        if self.wr_off >= self.rd_off {
            self.wr_off - self.rd_off
        } else {
            self.size_of_buffer - self.rd_off + self.wr_off
        }
    }

    /// Free space for producer (reserves 1 byte to distinguish full from empty).
    pub fn free_space(&self) -> u32 {
        self.size_of_buffer
            .saturating_sub(self.used())
            .saturating_sub(1)
    }
}

/// Parse and validate a 24-byte Down descriptor for host producer writes:
/// `SizeOfBuffer` in `16..=65536`, `pBuffer` and full buffer inside target RAM,
/// and `WrOff`/`RdOff` within `SizeOfBuffer`.
pub fn parse_down_descriptor(bytes: &[u8], target: &TargetInfo) -> Result<DownDescriptor, String> {
    if bytes.len() < RTT_DESC_BYTES {
        return Err(format!("Down 描述符长度不足（{} < 24）", bytes.len()));
    }
    let desc = DownDescriptor {
        s_name: read_u32_le(bytes, 0),
        p_buffer: read_u32_le(bytes, 4),
        size_of_buffer: read_u32_le(bytes, 8),
        wr_off: read_u32_le(bytes, 12),
        rd_off: read_u32_le(bytes, 16),
        flags: read_u32_le(bytes, 20),
    };
    if !(16..=65_536).contains(&desc.size_of_buffer) {
        return Err(format!(
            "Down SizeOfBuffer={} 非法（须在 16..=65536 内）",
            desc.size_of_buffer
        ));
    }
    if desc.p_buffer == 0 || !target.contains_ram(desc.p_buffer, desc.size_of_buffer as usize) {
        return Err(format!(
            "Down pBuffer=0x{:08X}（大小 {}）不在目标 RAM 0x{:08X}..0x{:08X} 内",
            desc.p_buffer,
            desc.size_of_buffer,
            target.ram_base,
            target.ram_end()
        ));
    }
    if desc.wr_off >= desc.size_of_buffer || desc.rd_off >= desc.size_of_buffer {
        return Err(format!(
            "Down WrOff={} 或 RdOff={} 超出缓冲区大小 {}",
            desc.wr_off, desc.rd_off, desc.size_of_buffer
        ));
    }
    Ok(desc)
}

/// Pure plan for producer write into a Down ring buffer (never overwrites unread data).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RingWritePlan {
    pub segments: Vec<(u32, usize, usize)>, // (target_addr, data_offset, len)
    pub bytes_planned: usize,
    pub new_wr_off: u32,
    pub free_before: u32,
    pub free_after: u32,
    pub wr_off_addr: u32,
}

pub fn plan_ring_write(
    desc_addr: u32,
    desc: &DownDescriptor,
    data_len: usize,
) -> Result<RingWritePlan, ErrorInfo> {
    let size = desc.size_of_buffer;
    let free = desc.free_space();
    if data_len > free as usize {
        return Err(ErrorInfo::new(
            codes::RTT_DOWN_FULL,
            ErrorCategory::Target,
            format!(
                "RTT Down 环形缓冲剩余空间不足：需要 {data_len} 字节，当前空闲 {free} 字节（SizeOfBuffer={size}）"
            ),
        )
        .retryable(true)
        .with_detail("free_bytes", free)
        .with_detail("buffer_size", size)
        .with_detail("requested_bytes", data_len)
        .next_action("稍后待目标消费推进 RdOff 后重试，或减少单次写入字节数 / 在固件中增大 Down 缓冲区"));
    }
    let wr = desc.wr_off as usize;
    let size_usize = size as usize;
    let first = data_len.min(size_usize - wr);
    let mut segments = Vec::new();
    if first > 0 {
        segments.push((desc.p_buffer + wr as u32, 0, first));
    }
    if data_len > first {
        segments.push((desc.p_buffer, first, data_len - first));
    }
    let new_wr_off = ((wr + data_len) % size_usize) as u32;
    Ok(RingWritePlan {
        segments,
        bytes_planned: data_len,
        new_wr_off,
        free_before: free,
        free_after: free - data_len as u32,
        wr_off_addr: desc_addr + 12,
    })
}

/// Shared CB resolution helper: explicit `--cb-address` -> cached CB -> RAM scan.
/// `validate_at` checks channel validity and descriptor health for the caller.
fn resolve_cb_with<R, V>(
    target: &TargetInfo,
    cb_cache: &mut Option<u32>,
    cb_address: Option<u32>,
    use_cache: bool,
    read_mem: &mut R,
    mut validate_at: V,
) -> Result<u32, ErrorInfo>
where
    R: FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
    V: FnMut(&TargetInfo, u32, &mut R) -> Result<u32, ErrorInfo>,
{
    if let Some(explicit) = cb_address {
        return validate_at(target, explicit, read_mem);
    }
    if use_cache {
        if let Some(cached) = *cb_cache {
            if let Ok(cb) = validate_at(target, cached, read_mem) {
                return Ok(cb);
            }
            *cb_cache = None;
        }
    }
    let candidates = scan_rtt_control_blocks(target, &mut *read_mem)?;
    let mut first_err = None;
    for cand in candidates {
        match validate_at(target, cand, read_mem) {
            Ok(cb) => {
                *cb_cache = Some(cb);
                return Ok(cb);
            }
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }
    if let Some(err) = first_err {
        return Err(err);
    }
    Err(ErrorInfo::rtt_control_block_not_found(format!(
        "已扫描 RAM 0x{:08X}..0x{:08X} 未找到满足通道要求且描述符合法的控制块",
        target.ram_base,
        target.ram_end()
    )))
}

/// Locate and validate a Down channel descriptor and its CB, returning
/// `(cb_address, desc_address, descriptor)`.
pub fn locate_down_channel<R>(
    target: &TargetInfo,
    cb_cache: &mut Option<u32>,
    channel: u16,
    cb_address: Option<u32>,
    read_mem: &mut R,
) -> Result<(u32, u32, DownDescriptor), ErrorInfo>
where
    R: FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
{
    let validate_cb_and_down = |t: &TargetInfo, cb: u32, rm: &mut R| -> Result<u32, ErrorInfo> {
        down_desc_addr(t, cb, channel, rm)?;
        Ok(cb)
    };
    let cb = resolve_cb_with(
        target,
        cb_cache,
        cb_address,
        true,
        read_mem,
        validate_cb_and_down,
    )?;
    let off = down_desc_offset(target, cb, channel, read_mem)?;
    let desc_addr = cb
        .checked_add(off)
        .ok_or_else(|| ErrorInfo::invalid_argument("CB + Down 通道偏移溢出"))?;
    let raw = read_mem(desc_addr, RTT_DESC_BYTES)?;
    let desc = parse_down_descriptor(&raw, target).map_err(|reason| {
        ErrorInfo::new(
            codes::RTT_CONTROL_BLOCK_NOT_FOUND,
            ErrorCategory::Target,
            format!("RTT Down[{channel}] 描述符校验失败：{reason}"),
        )
        .next_action(
            "确认 --channel 小于固件 MaxNumDownBuffers、固件已初始化 RTT Down，或检查 --cb-address",
        )
    })?;
    Ok((cb, desc_addr, desc))
}

fn down_desc_offset<R>(
    _target: &TargetInfo,
    cb: u32,
    channel: u16,
    read_mem: &mut R,
) -> Result<u32, ErrorInfo>
where
    R: FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
{
    let header = read_mem(cb, RTT_CB_HEADER_BYTES)?;
    let info = parse_control_block_header(cb, &header).map_err(|reason| {
        ErrorInfo::rtt_control_block_not_found(format!("CB@0x{cb:08X} 校验失败：{reason}"))
    })?;
    if usize::from(channel) >= info.max_down_buffers as usize {
        return Err(ErrorInfo::new(
            codes::RTT_CONTROL_BLOCK_NOT_FOUND,
            ErrorCategory::Target,
            format!(
                "RTT 通道 {channel} 超出控制块 MaxNumDownBuffers={} 范围（aDown[channel] 不存在）",
                info.max_down_buffers
            ),
        )
        .next_action("确认 --channel 小于固件 MaxNumDownBuffers，或检查 --cb-address 指向的地址"));
    }
    Ok((RTT_CB_HEADER_BYTES as u32)
        + info.max_up_buffers * (RTT_DESC_BYTES as u32)
        + u32::from(channel) * (RTT_DESC_BYTES as u32))
}

fn down_desc_addr<R>(
    target: &TargetInfo,
    cb: u32,
    channel: u16,
    read_mem: &mut R,
) -> Result<u32, ErrorInfo>
where
    R: FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
{
    if !is_plausible_cb_address(target, cb) {
        return Err(ErrorInfo::rtt_control_block_not_found(format!(
            "CB 地址 0x{cb:08X} 未按 4 字节对齐或不在目标 RAM 内"
        )));
    }
    let off = down_desc_offset(target, cb, channel, read_mem)?;
    let desc_addr = cb
        .checked_add(off)
        .ok_or_else(|| ErrorInfo::invalid_argument("CB + Down 通道偏移溢出"))?;
    if desc_addr % 4 != 0 || !target.contains_ram(desc_addr, RTT_DESC_BYTES) {
        return Err(ErrorInfo::new(
            codes::RTT_CONTROL_BLOCK_NOT_FOUND,
            ErrorCategory::Target,
            format!("RTT Down[{channel}] 描述符地址 0x{desc_addr:08X} 非法"),
        ));
    }
    let raw = read_mem(desc_addr, RTT_DESC_BYTES)?;
    parse_down_descriptor(&raw, target).map_err(|reason| {
        ErrorInfo::new(
            codes::RTT_CONTROL_BLOCK_NOT_FOUND,
            ErrorCategory::Target,
            format!("RTT Down[{channel}] 描述符校验失败：{reason}"),
        )
    })?;
    Ok(desc_addr)
}

/// Perform one host producer write into RTT Down ring buffer:
/// data bytes first (two segments on wrap), then a single aligned 4-byte `WrOff` update.
pub fn write_rtt_down_once<R, W>(
    target: &TargetInfo,
    cb_cache: &mut Option<u32>,
    channel: u16,
    data: &[u8],
    cb_address: Option<u32>,
    mut read_mem: R,
    mut write_mem: W,
) -> Result<RttDownWriteOutcome, ErrorInfo>
where
    R: FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
    W: FnMut(u32, &[u8]) -> Result<(), ErrorInfo>,
{
    if data.is_empty() {
        return Err(ErrorInfo::invalid_argument("rtt write 写入数据不能为空"));
    }
    let (cb, desc_addr, desc) =
        locate_down_channel(target, cb_cache, channel, cb_address, &mut read_mem)?;
    let plan = plan_ring_write(desc_addr, &desc, data.len())?;
    if plan.wr_off_addr % 4 != 0 || !target.contains_ram(plan.wr_off_addr, 4) {
        return Err(ErrorInfo::memory_out_of_range(
            plan.wr_off_addr,
            4,
            "RTT Down WrOff 字段地址未 4 字节对齐或不在目标 RAM 描述符内，已拒绝写入",
        ));
    }
    for (addr, data_off, len) in &plan.segments {
        write_mem(*addr, &data[*data_off..*data_off + *len])?;
    }
    write_mem(plan.wr_off_addr, &plan.new_wr_off.to_le_bytes())?;
    Ok(RttDownWriteOutcome {
        cb_address: cb,
        desc_address: desc_addr,
        channel,
        bytes_written: data.len(),
        down_wr_off_before: desc.wr_off,
        down_wr_off_after: plan.new_wr_off,
        down_rd_off_before: desc.rd_off,
        down_free_before: plan.free_before,
        down_free_after: plan.free_after,
        flags: desc.flags,
        rtt_mode: desc.rtt_mode(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RttDownWriteOutcome {
    pub cb_address: u32,
    pub desc_address: u32,
    pub channel: u16,
    pub bytes_written: usize,
    pub down_wr_off_before: u32,
    pub down_wr_off_after: u32,
    pub down_rd_off_before: u32,
    pub down_free_before: u32,
    pub down_free_after: u32,
    pub flags: u32,
    pub rtt_mode: RttMode,
}

/// Scan target RAM through injected `read_memory` closure in 2 KiB chunks with
/// 64-byte overlap, returning validated CB addresses (first match first).
pub fn scan_rtt_control_blocks<F>(
    target: &TargetInfo,
    mut read_mem: F,
) -> Result<Vec<u32>, ErrorInfo>
where
    F: FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
{
    let mut found = Vec::new();
    let ram_start = target.ram_base as u64;
    let ram_end = target.ram_end();
    let mut cursor = ram_start;
    while cursor + (RTT_CB_HEADER_BYTES + RTT_DESC_BYTES) as u64 <= ram_end {
        let want = ((ram_end - cursor) as usize).min(CB_SCAN_CHUNK);
        let chunk_addr = u32::try_from(cursor).map_err(|_| ErrorInfo::internal("RAM 地址溢出"))?;
        let chunk = read_mem(chunk_addr, want)?;
        let max_off = chunk
            .len()
            .saturating_sub(RTT_CB_HEADER_BYTES + RTT_DESC_BYTES);
        let mut off = 0usize;
        while off <= max_off {
            let abs = chunk_addr as usize + off;
            // Only check 4-byte aligned candidates with signature prefix.
            if abs % 4 == 0
                && off + 10 <= chunk.len()
                && &chunk[off..off + 10] == RTT_ID_PREFIX
                && valid_acid_tail(&chunk[off + 10..off + 16])
            {
                let cand_addr = chunk_addr + off as u32;
                let desc_ok = if off + RTT_UP_DESC_OFFSET + RTT_DESC_BYTES <= chunk.len() {
                    read_descriptor_from_chunk(&chunk, off + RTT_UP_DESC_OFFSET).is_some_and(
                        |(up_bytes, ok)| ok && parse_up_descriptor(up_bytes, target).is_ok(),
                    )
                } else {
                    // Header/descriptor straddles chunk boundary: read descriptor directly.
                    read_mem(cand_addr + RTT_UP_DESC_OFFSET as u32, RTT_DESC_BYTES)
                        .ok()
                        .is_some_and(|raw| parse_up_descriptor(&raw, target).is_ok())
                };
                if is_plausible_cb_address(target, cand_addr)
                    && parse_control_block_header(cand_addr, &chunk[off..]).is_ok()
                    && desc_ok
                    && !found.contains(&cand_addr)
                {
                    found.push(cand_addr);
                }
            }
            off += 4;
        }
        if cursor + want as u64 >= ram_end {
            break;
        }
        cursor += (want - CB_SCAN_OVERLAP) as u64;
    }
    Ok(found)
}

fn read_descriptor_from_chunk(chunk: &[u8], offset: usize) -> Option<(&[u8], bool)> {
    if offset + RTT_DESC_BYTES <= chunk.len() {
        Some((&chunk[offset..offset + RTT_DESC_BYTES], true))
    } else {
        None
    }
}

/// Pure calculation for an Up channel read: splits `[RdOff, min(WrOff, RdOff+max))`
/// into up to two contiguous buffer segments and computes new `RdOff`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RingReadPlan {
    pub segments: Vec<(u32, usize)>,
    pub bytes_planned: usize,
    pub new_rd_off: u32,
    pub available_before: u32,
    pub rd_off_addr: u32,
}

pub fn plan_ring_read(desc_addr: u32, desc: &UpDescriptor, max_bytes: usize) -> RingReadPlan {
    let available = desc.available();
    let to_read = (available as usize).min(max_bytes);
    let size = desc.size_of_buffer as usize;
    let rd = desc.rd_off as usize;
    let first = to_read.min(size - rd);
    let mut segments = Vec::new();
    if first > 0 {
        segments.push((desc.p_buffer + rd as u32, first));
    }
    if to_read > first {
        segments.push((desc.p_buffer, to_read - first));
    }
    let new_rd = ((rd + to_read) % size) as u32;
    RingReadPlan {
        segments,
        bytes_planned: to_read,
        new_rd_off: new_rd,
        available_before: available,
        rd_off_addr: desc_addr + 16,
    }
}

/// Result of one host RTT channel consumption round.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RttReadOutcome {
    pub cb_address: u32,
    pub channel: u16,
    pub rtt_mode: RttMode,
    pub bytes: Vec<u8>,
    pub overflow_suspected: bool,
    pub dropped_bytes_estimate: Option<u64>,
    pub warnings: Vec<String>,
}

/// Per-(session, channel) cursor tracking for anomaly detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RttCursorState {
    pub last_wr_off: u32,
    pub last_rd_off_written: u32,
    pub overflow_count: u64,
    pub discontinuity_count: u64,
}

/// Evaluate mode warnings, overflow/discontinuity signals, and cursor update.
pub fn evaluate_read_warnings(
    prev: Option<&RttCursorState>,
    desc: &UpDescriptor,
    available_before: u32,
    bytes_read: usize,
) -> (bool, Option<u64>, Vec<String>, u64) {
    let mut warnings = Vec::new();
    let mut overflow_suspected = false;
    let mut dropped_estimate = None;
    let mut discontinuity_count = prev.map(|p| p.discontinuity_count).unwrap_or(0);

    let mode = desc.rtt_mode();
    match mode {
        RttMode::NoBlockSkip => warnings.push(
            "目标 RTT 为 NO_BLOCK_SKIP 模式，缓冲区满时目标静默丢弃新写入，主机无法精确统计目标侧丢弃字节数"
                .to_owned(),
        ),
        RttMode::NoBlockTrim => warnings.push(
            "目标 RTT 为 NO_BLOCK_TRIM 模式，缓冲区满时新写入会被截断，主机无法精确统计截断字节数"
                .to_owned(),
        ),
        RttMode::BlockIfFifoFull => {}
        RttMode::Unknown(_) => warnings.push(format!(
            "目标 RTT Flags=0x{:X} 低 2 位为未知模式，请注意潜在的阻塞或丢数据行为",
            desc.flags
        )),
    }

    if available_before >= desc.size_of_buffer.saturating_sub(1) && desc.size_of_buffer > 1 {
        overflow_suspected = true;
        warnings.push(format!(
            "RTT 缓冲本轮可读字节数已达上限边缘（available={}，SizeOfBuffer={}，接近 size-1），疑似发生缓冲积压或回绕覆盖；被覆盖/跳过的精确字节数在 {} 模式下不可精确统计",
            available_before,
            desc.size_of_buffer,
            mode.as_str()
        ));
    }

    if let Some(p) = prev {
        if desc.rd_off != p.last_rd_off_written {
            overflow_suspected = true;
            discontinuity_count += 1;
            let skipped = if desc.rd_off >= p.last_rd_off_written {
                desc.rd_off - p.last_rd_off_written
            } else {
                desc.size_of_buffer - p.last_rd_off_written + desc.rd_off
            };
            dropped_estimate = Some(u64::from(skipped));
            warnings.push(format!(
                "检测到 RdOff 相对上次主机回写游标发生外部跳变（预期 {}，实际 {}，估计跳过约 {skipped} 字节，为估计值），可能存在并发消费者或回绕覆盖",
                p.last_rd_off_written, desc.rd_off
            ));
        } else {
            // Compare WrOff progression against previous observation:
            // If WrOff wrapped around while unread data existed and available dropped abruptly
            // without us consuming in between, flag possible overwrite.
            let wr_delta = if desc.wr_off >= p.last_wr_off {
                desc.wr_off - p.last_wr_off
            } else {
                desc.size_of_buffer - p.last_wr_off + desc.wr_off
            };
            let consumed_prev = desc.available(); // current unread after target writes
            if wr_delta > 0 && wr_delta as u64 >= u64::from(desc.size_of_buffer) {
                overflow_suspected = true;
            }
            let _ = consumed_prev;
            // If WrOff moved backwards in linear terms without reaching current RdOff wrap-around,
            // and unread available is tiny after previously seeing large unread backlog, warn of overwrite.
            if p.last_wr_off > desc.wr_off
                && p.last_wr_off.wrapping_sub(desc.wr_off) < desc.size_of_buffer / 4
                && available_before < desc.size_of_buffer / 4
            {
                discontinuity_count += 1;
                warnings.push(format!(
                    "本轮轮询间隔内 WrOff 回跳幅度异常（last_WrOff={} -> WrOff={}，SizeOfBuffer={}），疑似写入回绕覆盖旧数据（不连续告警）",
                    p.last_wr_off, desc.wr_off, desc.size_of_buffer
                ));
                overflow_suspected = true;
            }
        }
    }

    let _ = bytes_read;
    (
        overflow_suspected,
        dropped_estimate,
        warnings,
        discontinuity_count,
    )
}

/// Locate/validate CB and read one snapshot of Up channel `channel`, writing
/// back the updated `RdOff` through `write_mem`.
#[allow(clippy::too_many_arguments)]
fn read_attempt_inner<R, W>(
    target: &TargetInfo,
    cb_cache: &mut Option<u32>,
    cursors: &mut std::collections::HashMap<usize, RttCursorState>,
    channel: u16,
    max_bytes: usize,
    cb_address: Option<u32>,
    read_mem: &mut R,
    write_mem: &mut W,
    use_cache: bool,
) -> Result<RttReadOutcome, ErrorInfo>
where
    R: FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
    W: FnMut(u32, &[u8]) -> Result<(), ErrorInfo>,
{
    let cb = if let Some(explicit) = cb_address {
        validate_cb_at(target, explicit, channel, read_mem)?
    } else if use_cache {
        if let Some(cached) = *cb_cache {
            match validate_cb_at(target, cached, channel, read_mem) {
                Ok(cb) => cb,
                Err(_) => {
                    *cb_cache = None;
                    let found = find_first_cb(target, channel, read_mem)?;
                    *cb_cache = Some(found);
                    found
                }
            }
        } else {
            let found = find_first_cb(target, channel, read_mem)?;
            *cb_cache = Some(found);
            found
        }
    } else {
        let found = find_first_cb(target, channel, read_mem)?;
        *cb_cache = Some(found);
        found
    };

    let ch = usize::from(channel);
    let desc_addr = cb
        .checked_add((RTT_UP_DESC_OFFSET + ch * RTT_DESC_BYTES) as u32)
        .ok_or_else(|| ErrorInfo::invalid_argument("CB + 通道偏移溢出"))?;
    let desc_raw = read_mem(desc_addr, RTT_DESC_BYTES)?;
    let desc = parse_up_descriptor(&desc_raw, target).map_err(|reason| {
        ErrorInfo::new(
            codes::RTT_CONTROL_BLOCK_NOT_FOUND,
            ErrorCategory::Target,
            format!("RTT Up[{channel}] 描述符校验失败：{reason}"),
        )
        .next_action("确认 --channel 小于固件 MaxNumUpBuffers，或检查 --cb-address 指向的地址")
    })?;
    let plan = plan_ring_read(desc_addr, &desc, max_bytes);
    let mut bytes = Vec::with_capacity(plan.bytes_planned);
    for (addr, len) in &plan.segments {
        let part = read_mem(*addr, *len)?;
        if part.len() != *len {
            return Err(ErrorInfo::gdb_rsp(format!(
                "RTT 环形缓冲分段读取长度不足：地址 0x{addr:08X} 期望 {len} 实得 {}",
                part.len()
            )));
        }
        bytes.extend_from_slice(&part);
    }

    let prev = cursors.get(&ch).copied();
    let (overflow_suspected, dropped_estimate, warnings, disc) =
        evaluate_read_warnings(prev.as_ref(), &desc, plan.available_before, bytes.len());

    // Consume: write back new RdOff ONLY after data bytes are read, and only to
    // a verified 4-byte aligned Up[ch].RdOff descriptor address inside target RAM.
    if !bytes.is_empty() {
        let rd_addr = plan.rd_off_addr;
        if rd_addr % 4 != 0 || !target.contains_ram(rd_addr, 4) {
            return Err(ErrorInfo::memory_out_of_range(
                rd_addr,
                4,
                "RTT RdOff 回写地址不在合法 RAM 描述符范围内，已拒绝写入",
            ));
        }
        write_mem(rd_addr, &plan.new_rd_off.to_le_bytes())?;
    }
    let overflow_inc = u64::from(overflow_suspected);
    cursors.insert(
        ch,
        RttCursorState {
            last_wr_off: desc.wr_off,
            last_rd_off_written: if bytes.is_empty() {
                desc.rd_off
            } else {
                plan.new_rd_off
            },
            overflow_count: prev.map(|p| p.overflow_count).unwrap_or(0) + overflow_inc,
            discontinuity_count: disc,
        },
    );

    Ok(RttReadOutcome {
        cb_address: cb,
        channel,
        rtt_mode: desc.rtt_mode(),
        bytes,
        overflow_suspected,
        dropped_bytes_estimate: dropped_estimate,
        warnings,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn read_rtt_channel_once<R, W>(
    target: &TargetInfo,
    cb_cache: &mut Option<u32>,
    cursors: &mut std::collections::HashMap<usize, RttCursorState>,
    channel: u16,
    max_bytes: usize,
    cb_address: Option<u32>,
    mut read_mem: R,
    mut write_mem: W,
) -> Result<RttReadOutcome, ErrorInfo>
where
    R: FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
    W: FnMut(u32, &[u8]) -> Result<(), ErrorInfo>,
{
    match read_attempt_inner(
        target,
        cb_cache,
        cursors,
        channel,
        max_bytes,
        cb_address,
        &mut read_mem,
        &mut write_mem,
        true,
    ) {
        Ok(out) => Ok(out),
        Err(err)
            if cb_address.is_none()
                && matches!(
                    err.code.as_str(),
                    codes::RTT_CONTROL_BLOCK_NOT_FOUND | codes::GDB_RSP_ERROR | codes::PROBE_ERROR
                ) =>
        {
            *cb_cache = None;
            read_attempt_inner(
                target,
                cb_cache,
                cursors,
                channel,
                max_bytes,
                cb_address,
                &mut read_mem,
                &mut write_mem,
                false,
            )
        }
        Err(err) => Err(err),
    }
}

fn validate_cb_at<R>(
    target: &TargetInfo,
    cb: u32,
    channel: u16,
    read_mem: &mut R,
) -> Result<u32, ErrorInfo>
where
    R: FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
{
    if !is_plausible_cb_address(target, cb) {
        return Err(ErrorInfo::rtt_control_block_not_found(format!(
            "CB 地址 0x{cb:08X} 未按 4 字节对齐或不在目标 RAM 内"
        )));
    }
    let header = read_mem(cb, RTT_CB_HEADER_BYTES)?;
    let info = parse_control_block_header(cb, &header).map_err(|reason| {
        ErrorInfo::rtt_control_block_not_found(format!("CB@0x{cb:08X} 校验失败：{reason}"))
    })?;
    if usize::from(channel) >= info.max_up_buffers as usize {
        return Err(ErrorInfo::invalid_argument(format!(
            "RTT 通道 {channel} 超出控制块 MaxNumUpBuffers={} 范围",
            info.max_up_buffers
        )));
    }
    Ok(cb)
}

fn find_first_cb<R>(target: &TargetInfo, channel: u16, read_mem: &mut R) -> Result<u32, ErrorInfo>
where
    R: FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
{
    let candidates = scan_rtt_control_blocks(target, &mut *read_mem)?;
    for cb in candidates {
        if let Ok(valid_cb) = validate_cb_at(target, cb, channel, read_mem) {
            return Ok(valid_cb);
        }
    }
    Err(ErrorInfo::rtt_control_block_not_found(format!(
        "已扫描 RAM 0x{:08X}..0x{:08X}（目标通道 {channel}）未找到匹配的有效控制块",
        target.ram_base,
        target.ram_end()
    )))
}

/// Compile a regex filter (usage error exit 1 on invalid pattern).
pub fn compile_regex(pattern: &str) -> Result<regex::Regex, ErrorInfo> {
    regex::Regex::new(pattern).map_err(|err| {
        ErrorInfo::invalid_argument(format!("非法正则表达式 `{pattern}`：{err}"))
            .next_action("修正 --regex 语法（使用 Rust `regex` 线性时间语法，非 PCRE）后重试")
    })
}

/// Filter UTF-8 lossy lines by regex; returns joined matched lines and match count.
pub fn filter_lines_regex(raw: &[u8], re: &regex::Regex) -> (Vec<u8>, usize) {
    let text = String::from_utf8_lossy(raw);
    let mut out = String::new();
    let mut count = 0usize;
    for line in text.split_inclusive('\n') {
        let trimmed_nl = line.trim_end_matches(['\r', '\n']);
        if re.is_match(trimmed_nl) {
            out.push_str(line);
            if !line.ends_with('\n') {
                out.push('\n');
            }
            count += 1;
        }
    }
    (out.into_bytes(), count)
}

/// Truncate preview to at most `max_bytes` UTF-8-safe lossy characters.
pub fn utf8_preview(bytes: &[u8], max_bytes: usize) -> String {
    let slice = if bytes.len() > max_bytes {
        &bytes[..max_bytes]
    } else {
        bytes
    };
    String::from_utf8_lossy(slice).into_owned()
}

pub fn hex_encode_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0F) as usize] as char);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    fn make_cb_image(size: u32, wr: u32, rd: u32, flags: u32) -> Vec<u8> {
        let mut cb = vec![0u8; 72];
        cb[0..10].copy_from_slice(b"SEGGER RTT");
        cb[16..20].copy_from_slice(&1u32.to_le_bytes());
        cb[20..24].copy_from_slice(&1u32.to_le_bytes());
        cb[24 + 4..24 + 8].copy_from_slice(&0x2000_1000u32.to_le_bytes());
        cb[24 + 8..24 + 12].copy_from_slice(&size.to_le_bytes());
        cb[24 + 12..24 + 16].copy_from_slice(&wr.to_le_bytes());
        cb[24 + 16..24 + 20].copy_from_slice(&rd.to_le_bytes());
        cb[24 + 20..24 + 24].copy_from_slice(&flags.to_le_bytes());
        cb
    }

    #[test]
    fn cb_and_descriptor_offsets_match_segger_abi() {
        let target = TargetInfo::gd32f303ve();
        let cb = make_cb_image(1024, 100, 10, 0);
        let info = parse_control_block_header(0x2000_0000, &cb).unwrap();
        assert_eq!(info.max_up_buffers, 1);
        let desc = parse_up_descriptor(&cb[24..48], &target).unwrap();
        assert_eq!(desc.p_buffer, 0x2000_1000); // +4
        assert_eq!(desc.size_of_buffer, 1024); // +8
        assert_eq!(desc.wr_off, 100); // +12
        assert_eq!(desc.rd_off, 10); // +16
        assert_eq!(desc.flags, 0); // +20
        assert_eq!(desc.available(), 90);
        assert_eq!(desc.rtt_mode(), RttMode::NoBlockSkip);
    }

    #[test]
    fn cb_scan_finds_control_block_across_chunk_boundary_and_caches() {
        let target = TargetInfo::gd32f303ve();
        // Place CB so its header + Up[0] straddles the 2048-byte chunk boundary at offset 2048-20.
        let cb_addr = target.ram_base + 2048 - 20;
        let buf_addr = 0x2000_8000u32;
        let mut ram = vec![0u8; target.ram_size as usize];
        let mut cb = make_cb_image(256, 5, 0, 0);
        cb[28..32].copy_from_slice(&buf_addr.to_le_bytes());
        let off = (cb_addr - target.ram_base) as usize;
        ram[off..off + 72].copy_from_slice(&cb);
        ram[(buf_addr - target.ram_base) as usize..(buf_addr - target.ram_base) as usize + 5]
            .copy_from_slice(b"hello");

        let found = scan_rtt_control_blocks(&target, |addr, len| {
            let o = (addr - target.ram_base) as usize;
            Ok(ram[o..o + len].to_vec())
        })
        .unwrap();
        assert_eq!(found, vec![cb_addr]);
    }

    #[test]
    fn corrupt_descriptors_are_rejected_without_panic() {
        let target = TargetInfo::gd32f303ve();
        let mut cb = make_cb_image(8, 0, 0, 0); // size 8 < 16
        assert!(parse_up_descriptor(&cb[24..48], &target).is_err());

        cb = make_cb_image(2_000_000, 0, 0, 0); // size > 1MB
        assert!(parse_up_descriptor(&cb[24..48], &target).is_err());

        cb = make_cb_image(1024, 0, 0, 0);
        cb[28..32].copy_from_slice(&0x4000_0000u32.to_le_bytes()); // pBuffer outside RAM
        assert!(parse_up_descriptor(&cb[24..48], &target).is_err());

        cb = make_cb_image(1024, 5000, 0, 0); // WrOff out of bounds
        assert!(parse_up_descriptor(&cb[24..48], &target).is_err());

        // Truncated input never panics.
        assert!(parse_up_descriptor(&[0u8; 5], &target).is_err());
        assert!(parse_control_block_header(0x2000_0000, &[0u8; 3]).is_err());
    }

    #[test]
    fn wrap_around_splits_into_two_segments_and_updates_rdoff() {
        let target = TargetInfo::gd32f303ve();
        // size 64, rd=50, wr=10 -> available = 64 - 50 + 10 = 24.
        // max_bytes=20 -> first seg len 14 (50..64), second seg len 6 (0..6), new rd = 70%64 = 6.
        let desc_bytes = make_cb_image(64, 10, 50, 1);
        let desc = parse_up_descriptor(&desc_bytes[24..48], &target).unwrap();
        let plan = plan_ring_read(0x2000_0018, &desc, 20);
        assert_eq!(plan.bytes_planned, 20);
        assert_eq!(plan.segments, vec![(0x2000_1032, 14), (0x2000_1000, 6)]);
        assert_eq!(plan.new_rd_off, 6);
        assert_eq!(plan.rd_off_addr, 0x2000_0018 + 16);
    }

    #[test]
    fn end_to_end_wrap_ring_consumption_with_in_memory_ram() {
        use std::cell::RefCell;
        let target = TargetInfo::gd32f303ve();
        let cb_addr = 0x2000_E000u32;
        let buf_addr = 0x2000_1000u32;
        let mut ram = vec![0u8; 0x10000];
        let mut cb = make_cb_image(64, 0, 0, 0);
        cb[28..32].copy_from_slice(&buf_addr.to_le_bytes());
        ram[(cb_addr - target.ram_base) as usize..(cb_addr - target.ram_base) as usize + 72]
            .copy_from_slice(&cb);

        let ram_rc = RefCell::new(ram);
        {
            let mut r = ram_rc.borrow_mut();
            for i in 0..56u32 {
                r[(buf_addr - target.ram_base) as usize + i as usize] = b'A' + (i % 26) as u8;
            }
            let base = (cb_addr - target.ram_base) as usize;
            r[base + 36..base + 40].copy_from_slice(&56u32.to_le_bytes());
        }

        let mut cache = None;
        let mut cursors: HashMap<usize, RttCursorState> = HashMap::new();

        let o1 = read_rtt_channel_once(
            &target,
            &mut cache,
            &mut cursors,
            0,
            50,
            Some(cb_addr),
            &mut |addr, len| {
                let r = ram_rc.borrow();
                let off = (addr - target.ram_base) as usize;
                Ok(r[off..off + len].to_vec())
            },
            &mut |addr, data: &[u8]| {
                let mut r = ram_rc.borrow_mut();
                let off = (addr - target.ram_base) as usize;
                r[off..off + data.len()].copy_from_slice(data);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(o1.bytes.len(), 50);
        assert!(o1.warnings.iter().any(|w| w.contains("NO_BLOCK_SKIP")));

        // Target writes 16 bytes starting at wr=56 -> wraps to wr=8.
        {
            let mut r = ram_rc.borrow_mut();
            let payload = b"0123456789abcdef";
            let base = (cb_addr - target.ram_base) as usize;
            let mut wr =
                u32::from_le_bytes([r[base + 36], r[base + 37], r[base + 38], r[base + 39]])
                    as usize;
            for b in payload {
                r[(buf_addr - target.ram_base) as usize + wr] = *b;
                wr = (wr + 1) % 64;
            }
            r[base + 36..base + 40].copy_from_slice(&(wr as u32).to_le_bytes());
        }
        assert_eq!(wr_of(&ram_rc.borrow(), &target, cb_addr), 8);

        let o2 = read_rtt_channel_once(
            &target,
            &mut cache,
            &mut cursors,
            0,
            100,
            None,
            &mut |addr, len| {
                let r = ram_rc.borrow();
                let off = (addr - target.ram_base) as usize;
                Ok(r[off..off + len].to_vec())
            },
            &mut |addr, data: &[u8]| {
                let mut r = ram_rc.borrow_mut();
                let off = (addr - target.ram_base) as usize;
                r[off..off + data.len()].copy_from_slice(data);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(o2.bytes, b"YZABCD0123456789abcdef".to_vec());
        assert_eq!(wr_of(&ram_rc.borrow(), &target, cb_addr), 8); // WrOff untouched

        // Next read: RdOff now == WrOff == 8 -> empty.
        let o3 = read_rtt_channel_once(
            &target,
            &mut cache,
            &mut cursors,
            0,
            100,
            None,
            &mut |addr, len| {
                let r = ram_rc.borrow();
                let off = (addr - target.ram_base) as usize;
                Ok(r[off..off + len].to_vec())
            },
            &mut |addr, data: &[u8]| {
                let mut r = ram_rc.borrow_mut();
                let off = (addr - target.ram_base) as usize;
                r[off..off + data.len()].copy_from_slice(data);
                Ok(())
            },
        )
        .unwrap();
        assert!(o3.bytes.is_empty());
    }

    fn wr_of(ram: &[u8], target: &TargetInfo, cb_addr: u32) -> u32 {
        let base = (cb_addr - target.ram_base) as usize + 36;
        u32::from_le_bytes([ram[base], ram[base + 1], ram[base + 2], ram[base + 3]])
    }

    #[test]
    fn down_ring_write_wrap_and_cursor_commit_order() {
        let target = TargetInfo::gd32f303ve();
        // Down[0] at CB + 48, WrOff at desc + 12 = CB + 60, RdOff at CB + 64.
        let cb_addr = 0x2000_E000u32;
        let buf_addr = 0x2000_1000u32;
        let mut ram = vec![0u8; target.ram_size as usize];
        let base = (cb_addr - target.ram_base) as usize;
        ram[base..base + 10].copy_from_slice(b"SEGGER RTT");
        ram[base + 16..base + 20].copy_from_slice(&1u32.to_le_bytes());
        ram[base + 20..base + 24].copy_from_slice(&1u32.to_le_bytes());
        // Up[0]
        ram[base + 28..base + 32].copy_from_slice(&0x2000_4000u32.to_le_bytes());
        ram[base + 32..base + 36].copy_from_slice(&256u32.to_le_bytes());
        // Down[0]: size=16, wr=12, rd=4 -> used=8, free=16-8-1=7
        ram[base + 52..base + 56].copy_from_slice(&buf_addr.to_le_bytes());
        ram[base + 56..base + 60].copy_from_slice(&16u32.to_le_bytes());
        ram[base + 60..base + 64].copy_from_slice(&12u32.to_le_bytes());
        ram[base + 64..base + 68].copy_from_slice(&4u32.to_le_bytes());

        let ram_cell = RefCell::new(ram);
        let writes = RefCell::new(Vec::<(u32, Vec<u8>)>::new());
        let mut cache = None;

        // Write 5 bytes: 12..16 (4 bytes) then 0..1 (1 byte), new wr = 1.
        let out = write_rtt_down_once(
            &target,
            &mut cache,
            0,
            b"abcde",
            None,
            &mut |addr, len| {
                let r = ram_cell.borrow();
                let o = (addr - target.ram_base) as usize;
                Ok(r[o..o + len].to_vec())
            },
            &mut |addr, data: &[u8]| {
                writes.borrow_mut().push((addr, data.to_vec()));
                let mut r = ram_cell.borrow_mut();
                let o = (addr - target.ram_base) as usize;
                r[o..o + data.len()].copy_from_slice(data);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(out.down_wr_off_before, 12);
        assert_eq!(out.down_wr_off_after, 1);
        assert_eq!(out.down_free_before, 7);
        assert_eq!(out.down_free_after, 2);
        {
            let w = writes.borrow();
            assert_eq!(w.len(), 3, "2 data segments + 1 WrOff commit");
            assert_eq!(w[0], (buf_addr + 12, b"abcd".to_vec()));
            assert_eq!(w[1], (buf_addr, b"e".to_vec()));
            assert_eq!(w[2], (cb_addr + 60, 1u32.to_le_bytes().to_vec()));
        }

        // Now free is only 2 (wr=1, rd=4 -> used=13, free=2). Writing 3 must fail RTT_DOWN_FULL with zero writes.
        writes.borrow_mut().clear();
        let err = write_rtt_down_once(
            &target,
            &mut cache,
            0,
            b"XYZ",
            Some(cb_addr),
            &mut |addr, len| {
                let r = ram_cell.borrow();
                let o = (addr - target.ram_base) as usize;
                Ok(r[o..o + len].to_vec())
            },
            &mut |addr, data: &[u8]| {
                writes.borrow_mut().push((addr, data.to_vec()));
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(err.code, codes::RTT_DOWN_FULL);
        assert_eq!(err.category, ErrorCategory::Target);
        assert_eq!(err.exit_code().as_i32(), 2);
        assert!(err.retryable);
        assert_eq!(
            err.details.get("free_bytes").and_then(|v| v.as_u64()),
            Some(2)
        );
        assert_eq!(
            err.details.get("buffer_size").and_then(|v| v.as_u64()),
            Some(16)
        );
        assert_eq!(
            err.details.get("requested_bytes").and_then(|v| v.as_u64()),
            Some(3)
        );
        assert!(
            writes.borrow().is_empty(),
            "full ring must write zero bytes"
        );

        // Invalid descriptors (out of RAM, size out of 16..=65536) rejected before writes.
        {
            let mut r = ram_cell.borrow_mut();
            r[base + 52..base + 56].copy_from_slice(&0x4000_0000u32.to_le_bytes());
        }
        let err_bad = write_rtt_down_once(
            &target,
            &mut cache,
            0,
            b"A",
            Some(cb_addr),
            &mut |addr, len| {
                let r = ram_cell.borrow();
                let o = (addr - target.ram_base) as usize;
                Ok(r[o..o + len].to_vec())
            },
            &mut |addr, data: &[u8]| {
                writes.borrow_mut().push((addr, data.to_vec()));
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(err_bad.exit_code().as_i32(), 2);
        assert!(writes.borrow().is_empty());

        // Channel >= MaxNumDownBuffers rejected.
        let err_ch =
            locate_down_channel(&target, &mut cache, 1, Some(cb_addr), &mut |addr, len| {
                let r = ram_cell.borrow();
                let o = (addr - target.ram_base) as usize;
                Ok(r[o..o + len].to_vec())
            })
            .unwrap_err();
        assert_eq!(err_ch.exit_code().as_i32(), 2);
    }
}
