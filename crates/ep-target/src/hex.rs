//! Minimal strict Intel HEX parser for pre-flash address-range validation.
//!
//! Extracts `(start_address, byte_length)` contiguous spans of data records
//! (type `00`) without materializing sparse gaps, validating record structure
//! and checksums before any backend flash/erase call runs.

/// Parse Intel HEX bytes and return contiguous `(address, length)` spans.
pub fn intel_hex_data_ranges(text: &str) -> Result<Vec<(u32, usize)>, String> {
    let mut spans: Vec<(u32, usize)> = Vec::new();
    let mut base: u32 = 0;
    let mut saw_eof = false;

    for (line_idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if saw_eof {
            return Err(format!(
                "Intel HEX 第 {} 行在 EOF 记录后仍有数据",
                line_idx + 1
            ));
        }
        let hex = line
            .strip_prefix(':')
            .ok_or_else(|| format!("Intel HEX 第 {} 行缺少 ':' 起始符", line_idx + 1))?;
        if hex.len() < 10 || hex.len() % 2 != 0 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(format!("Intel HEX 第 {} 行十六进制长度非法", line_idx + 1));
        }
        let mut bytes = Vec::with_capacity(hex.len() / 2);
        for pair in hex.as_bytes().chunks(2) {
            let s = std::str::from_utf8(pair).map_err(|e| e.to_string())?;
            bytes.push(u8::from_str_radix(s, 16).map_err(|e| e.to_string())?);
        }
        let sum: u8 = bytes.iter().fold(0u8, |acc, b| acc.wrapping_add(*b));
        if sum != 0 {
            return Err(format!("Intel HEX 第 {} 行校验和错误", line_idx + 1));
        }
        let count = usize::from(bytes[0]);
        if bytes.len() != count + 5 {
            return Err(format!(
                "Intel HEX 第 {} 行字节数声明 {} 与实际不符",
                line_idx + 1,
                count
            ));
        }
        let offset = u16::from_be_bytes([bytes[1], bytes[2]]) as u32;
        let record_type = bytes[3];
        match record_type {
            0x00 => {
                let start = base
                    .checked_add(offset)
                    .ok_or_else(|| format!("Intel HEX 第 {} 行数据地址溢出", line_idx + 1))?;
                if count > 0 {
                    let end = start
                        .checked_add(count as u32)
                        .ok_or_else(|| format!("Intel HEX 第 {} 行数据区间溢出", line_idx + 1))?;
                    if let Some(last) = spans.last_mut() {
                        if last.0 + last.1 as u32 == start {
                            last.1 += count;
                            continue;
                        }
                    }
                    let _ = end;
                    spans.push((start, count));
                }
            }
            0x01 => {
                saw_eof = true;
            }
            0x02 => {
                if count != 2 {
                    return Err(format!(
                        "Intel HEX 第 {} 行扩展段地址记录长度非 2",
                        line_idx + 1
                    ));
                }
                base = u32::from(u16::from_be_bytes([bytes[4], bytes[5]])) << 4;
            }
            0x04 => {
                if count != 2 {
                    return Err(format!(
                        "Intel HEX 第 {} 行扩展线性地址记录长度非 2",
                        line_idx + 1
                    ));
                }
                base = u32::from(u16::from_be_bytes([bytes[4], bytes[5]])) << 16;
            }
            0x03 | 0x05 => {}
            other => {
                return Err(format!(
                    "Intel HEX 第 {} 行包含不支持记录类型 0x{other:02X}",
                    line_idx + 1
                ));
            }
        }
    }

    if !saw_eof {
        return Err("Intel HEX 缺少 EOF (type 01) 结束记录".to_owned());
    }
    spans.sort_by_key(|s| s.0);
    Ok(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_extended_linear_address_spans() {
        let hex = ":020000040800F2\n:04000000DEADBEEFC4\n:020010000102EB\n:00000001FF\n";
        let spans = intel_hex_data_ranges(hex).unwrap();
        assert_eq!(spans, vec![(0x0800_0000, 4), (0x0800_0010, 2)]);
    }

    #[test]
    fn rejects_bad_checksum_and_non_flash_address_is_still_reported() {
        assert!(intel_hex_data_ranges(":04000000DEADBEEF53\n:00000001FF\n").is_err());
        let hex = ":020000042000DA\n:04000000AABBCCDDEE\n:00000001FF\n";
        let spans = intel_hex_data_ranges(hex).unwrap();
        assert_eq!(spans, vec![(0x2000_0000, 4)]);
    }
}
