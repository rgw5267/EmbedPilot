//! Hard address/length bounds validation applied in the daemon before any
//! backend write, flash-program, or erase call is made. Never clamps.

use ep_core::{ErrorInfo, TargetInfo};
use ep_probe::FirmwareFormat;
use ep_target::{elf_flash_load_ranges, intel_hex_data_ranges};

/// Maximum single `write-mem` payload size (64 KiB).
pub const MAX_WRITE_MEM_BYTES: usize = 64 * 1024;

/// Controlled peripheral register window (`0x40000000..0x40100000`, 1 MiB APB/AHB).
/// SCS (`0xE000_EDxx`) and arbitrary bus addresses are intentionally excluded.
pub const PERIPH_WRITE_BASE: u32 = 0x4000_0000;
pub const PERIPH_WRITE_SIZE: u32 = 0x0010_0000;

/// Human-readable writable windows description for `write-mem` errors and help.
pub fn write_mem_windows_desc(target: &TargetInfo) -> String {
    format!(
        "允许写入区间：SRAM 0x{:08X}..0x{:08X}（L2，需 --confirm）或受控外设寄存器窗口 0x{:08X}..0x{:08X}（L2，需 --confirm）；单次最多 {} 字节（64KiB），禁止写 Flash/SCS/跨段/越界地址",
        target.ram_base,
        target.ram_end(),
        PERIPH_WRITE_BASE,
        u64::from(PERIPH_WRITE_BASE) + u64::from(PERIPH_WRITE_SIZE),
        MAX_WRITE_MEM_BYTES
    )
}

/// Validate a `write-mem` payload size and target range before touching backend.
pub fn validate_write_memory(
    target: &TargetInfo,
    address: u32,
    length: usize,
) -> Result<(), ErrorInfo> {
    if length == 0 {
        return Err(
            ErrorInfo::invalid_argument("write-mem 写入数据不能为空（length 必须 > 0）")
                .next_action("提供非空十六进制 --data，例如 deadbeef"),
        );
    }
    if length > MAX_WRITE_MEM_BYTES {
        return Err(ErrorInfo::invalid_argument(format!(
            "write-mem 单次写入长度 {length} 字节超过 64KiB（{} 字节）硬上限",
            MAX_WRITE_MEM_BYTES
        ))
        .next_action("将大块写入拆分为多次 <=64KiB 的写入，或改用 flash 烧录固件"));
    }
    let end = u64::from(address)
        .checked_add(length as u64)
        .ok_or_else(|| ErrorInfo::memory_out_of_range(address, length, "地址+长度溢出 u64"))?;
    if end > u64::from(u32::MAX) + 1 {
        return Err(ErrorInfo::memory_out_of_range(
            address,
            length,
            "地址+长度溢出 32 位地址空间",
        ));
    }
    if target.contains_ram(address, length) {
        return Ok(());
    }
    let periph_start = u64::from(PERIPH_WRITE_BASE);
    let periph_end = periph_start + u64::from(PERIPH_WRITE_SIZE);
    if u64::from(address) >= periph_start && end <= periph_end {
        return Ok(());
    }
    Err(ErrorInfo::memory_out_of_range(
        address,
        length,
        &format!(
            "write-mem 仅允许写目标 SRAM 或显式受控外设窗口（Flash/SCS/任意总线地址拒绝写入）。{}",
            write_mem_windows_desc(target)
        ),
    ))
}

/// Validate read bounds (non-zero length, non-overflow); backend still checks
/// its own mapped peripheral/SCS windows.
pub fn validate_read_memory(
    target: &TargetInfo,
    address: u32,
    length: usize,
) -> Result<(), ErrorInfo> {
    if length == 0 {
        return Err(ErrorInfo::invalid_argument("read-mem --length 必须大于 0"));
    }
    let _ = address
        .checked_add(u32::try_from(length.saturating_sub(1)).map_err(|_| {
            ErrorInfo::memory_out_of_range(address, length, "读取长度超出 32 位地址空间")
        })?)
        .ok_or_else(|| ErrorInfo::memory_out_of_range(address, length, "地址+长度溢出"))?;
    let _ = target;
    Ok(())
}

/// Validate `flash` image file bytes and target address spans before invoking
/// any backend flash program (including `JLink.exe` or probe-rs download).
pub fn validate_flash_image(
    target: &TargetInfo,
    file_path: &str,
    data: &[u8],
    default_address: u32,
    format: FirmwareFormat,
) -> Result<u64, ErrorInfo> {
    if data.is_empty() {
        return Err(ErrorInfo::invalid_argument(format!(
            "固件文件 `{file_path}` 为空，拒绝烧录"
        )));
    }
    let ranges: Vec<(u32, usize)> = match format {
        FirmwareFormat::Bin => {
            let len = u32::try_from(data.len()).map_err(|_| {
                ErrorInfo::flash_range_invalid(
                    default_address,
                    data.len() as u64,
                    "bin 文件超过 4GiB",
                )
            })?;
            let end = u64::from(default_address) + u64::from(len);
            if end > target.flash_end() || !target.contains_flash(default_address, data.len()) {
                return Err(ErrorInfo::flash_range_invalid(
                    default_address,
                    u64::from(len),
                    format!(
                        "bin 写入区间 0x{default_address:08X}..0x{end:08X} 不在目标 Flash 0x{:08X}..0x{:08X} 内",
                        target.flash_base,
                        target.flash_end()
                    ),
                ));
            }
            vec![(default_address, data.len())]
        }
        FirmwareFormat::Hex => {
            let text = std::str::from_utf8(data).map_err(|err| {
                ErrorInfo::invalid_firmware(
                    format!("HEX 文件不是合法文本：`{err}`"),
                    "传入合法的 Intel HEX (.hex) 文件",
                )
            })?;
            let spans = intel_hex_data_ranges(text).map_err(|err| {
                ErrorInfo::invalid_firmware(
                    format!("Intel HEX 解析失败：`{err}`"),
                    "检查 .hex 文件完整性或重新编译生成",
                )
            })?;
            if spans.is_empty() {
                return Err(ErrorInfo::invalid_argument(format!(
                    "HEX 文件 `{file_path}` 不包含任何数据记录"
                )));
            }
            for (addr, len) in &spans {
                if !target.contains_flash(*addr, *len) {
                    return Err(ErrorInfo::flash_range_invalid(
                        *addr,
                        *len as u64,
                        format!(
                            "HEX 数据段 0x{addr:08X}（{} 字节）超出目标 Flash 0x{:08X}..0x{:08X}",
                            *len,
                            target.flash_base,
                            target.flash_end()
                        ),
                    ));
                }
            }
            spans
        }
        FirmwareFormat::Elf => {
            let mut spans = elf_flash_load_ranges(file_path, data)?;
            if spans.is_empty() {
                return Err(ErrorInfo::invalid_firmware(
                    format!("ELF 文件 `{file_path}` 没有非空 PT_LOAD 加载段"),
                    "使用包含 Flash 固件段的 .elf/.axf 文件",
                ));
            }
            for (addr, len) in &mut spans {
                // Do not let bare ELF with high vaddr==paddr outside flash slip through:
                if !target.contains_flash(*addr, *len) {
                    return Err(ErrorInfo::flash_range_invalid(
                        *addr,
                        *len as u64,
                        format!(
                            "ELF PT_LOAD 段 0x{addr:08X}（{} 字节）超出目标 Flash 0x{:08X}..0x{:08X}",
                            *len,
                            target.flash_base,
                            target.flash_end()
                        ),
                    ));
                }
            }
            spans
        }
    };
    Ok(ranges.iter().map(|(_, len)| *len as u64).sum())
}

/// Validate `erase --address --length` bounds before touching backend.
pub fn validate_flash_erase_range(
    target: &TargetInfo,
    address: u32,
    length: u32,
) -> Result<(), ErrorInfo> {
    if length == 0 {
        return Err(ErrorInfo::invalid_argument("erase 长度必须大于 0")
            .next_action("指定 --length > 0，或使用 --all --confirm-flash --confirm-chip-erase"));
    }
    if u64::from(length) > u64::from(target.flash_size)
        || !target.contains_flash(address, length as usize)
    {
        let end = u64::from(address) + u64::from(length);
        return Err(ErrorInfo::flash_range_invalid(
            address,
            u64::from(length),
            format!(
                "擦除区间 0x{address:08X}..0x{end:08X} 超出目标 Flash 0x{:08X}..0x{:08X}（总容量 {} 字节）",
                target.flash_base,
                target.flash_end(),
                target.flash_size
            ),
        ));
    }
    Ok(())
}
