//! CMSIS-SVD device descriptor parsing, `derivedFrom` flattening, decoding
//! and address lookup.
//!
//! Real vendor SVD files (for example GigaDevice `GD32F30x_HD.svd`) may start
//! with a UTF-8 BOM and/or leading whitespace before `<?xml ...?>`. The parser
//! strips both before handing the text to a strict XML parser.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use ep_core::ErrorInfo;
use roxmltree::{Document, Node};
use serde::{Deserialize, Serialize};

/// Decoded CMSIS-SVD device description.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SvdDevice {
    pub name: String,
    pub description: Option<String>,
    pub peripherals: Vec<SvdPeripheral>,
}

/// Memory address block declared for a peripheral.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SvdAddressBlock {
    pub offset: u32,
    pub size: u32,
    pub usage: Option<String>,
}

/// A peripheral entry with a base address and flattened register list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SvdPeripheral {
    pub name: String,
    pub description: Option<String>,
    pub base_address: u32,
    #[serde(default)]
    pub address_block: Option<SvdAddressBlock>,
    pub registers: Vec<SvdRegister>,
}

/// A memory-mapped register within a peripheral.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SvdRegister {
    pub name: String,
    pub description: Option<String>,
    pub address_offset: u32,
    pub size_bits: u8,
    #[serde(default)]
    pub access: Option<String>,
    #[serde(default)]
    pub reset_value: Option<u32>,
    pub fields: Vec<SvdField>,
}

/// A bit field within a register.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SvdField {
    pub name: String,
    pub bit_offset: u8,
    pub bit_width: u8,
    #[serde(default)]
    pub access: Option<String>,
    pub description: Option<String>,
    #[serde(default)]
    pub enumerated_values: Vec<SvdEnumValue>,
}

/// Enumerated value name for a field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SvdEnumValue {
    pub name: String,
    pub value: u32,
    #[serde(default)]
    pub description: Option<String>,
}

/// Decoded field value inside a register.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecodedField {
    pub name: String,
    pub bit_offset: u8,
    pub bit_width: u8,
    pub value: u32,
    pub raw_hex: String,
    pub enum_name: Option<String>,
    pub description: Option<String>,
}

/// Result of decoding a raw register value against an SVD register definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecodedRegister {
    pub register: String,
    pub raw_value: u32,
    pub raw_hex: String,
    pub fields: Vec<DecodedField>,
}

/// Peripheral summary used by `svd list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeripheralSummary {
    pub name: String,
    pub description: Option<String>,
    pub base_address: u32,
    pub register_count: usize,
}

/// Address lookup result used by `diagnose` to map BFAR/MMFAR to peripherals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressLookup {
    pub peripheral: String,
    pub base_address: u32,
    pub peripheral_offset: u32,
    pub register: Option<String>,
    pub register_address: Option<u32>,
    pub register_offset: Option<u32>,
}

/// Port for loading SVD files and looking up peripheral/register descriptors.
pub trait SvdCatalog: Send + Sync {
    fn load(&self, path: &Path) -> Result<SvdDevice, ErrorInfo>;
    fn find_peripheral<'a>(
        &self,
        device: &'a SvdDevice,
        name: &str,
    ) -> Result<Option<&'a SvdPeripheral>, ErrorInfo>;
    fn find_register<'a>(
        &self,
        peripheral: &'a SvdPeripheral,
        name: &str,
    ) -> Result<Option<&'a SvdRegister>, ErrorInfo>;
}

/// Default XML-backed CMSIS-SVD catalog implementation.
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultSvdCatalog;

impl SvdCatalog for DefaultSvdCatalog {
    fn load(&self, path: &Path) -> Result<SvdDevice, ErrorInfo> {
        load_svd_file(path)
    }

    fn find_peripheral<'a>(
        &self,
        device: &'a SvdDevice,
        name: &str,
    ) -> Result<Option<&'a SvdPeripheral>, ErrorInfo> {
        Ok(find_peripheral(device, name))
    }

    fn find_register<'a>(
        &self,
        peripheral: &'a SvdPeripheral,
        name: &str,
    ) -> Result<Option<&'a SvdRegister>, ErrorInfo> {
        Ok(find_register(peripheral, name))
    }
}

/// Load and parse an SVD file from disk.
pub fn load_svd_file(path: &Path) -> Result<SvdDevice, ErrorInfo> {
    let bytes = fs::read(path).map_err(|err| {
        ErrorInfo::svd_not_found(
            format!("无法读取 SVD 文件 `{}`：{err}", path.display()),
            "检查 --svd 路径，或设置环境变量 EMBEDPILOT_SVD / EMBEDPILOT_CMSIS_PACK_DIR",
        )
    })?;
    parse_svd_bytes(&bytes)
}

/// Parse SVD XML bytes (strips UTF-8 BOM and leading whitespace first).
pub fn parse_svd_bytes(bytes: &[u8]) -> Result<SvdDevice, ErrorInfo> {
    let text = decode_xml_text(bytes)?;
    parse_svd_str(&text)
}

/// Parse SVD XML text.
pub fn parse_svd_str(text: &str) -> Result<SvdDevice, ErrorInfo> {
    let cleaned = strip_bom_and_leading_ws(text);
    let doc = Document::parse(cleaned)
        .map_err(|err| ErrorInfo::svd_parse_error(format!("SVD XML 解析失败：{err}")))?;
    let root = doc.root_element();
    if root.tag_name().name() != "device" {
        return Err(ErrorInfo::svd_parse_error(format!(
            "SVD 根元素应为 <device>，实际为 <{}>",
            root.tag_name().name()
        )));
    }

    let name = child_text(root, "name").unwrap_or_else(|| "unknown".to_owned());
    let description = child_text(root, "description");
    let default_size_bits = child_text(root, "size")
        .and_then(|text| parse_u32_literal(&text).ok())
        .and_then(|value| u8::try_from(value).ok())
        .filter(|value| *value > 0 && *value <= 64)
        .unwrap_or(32);
    let default_access = child_text(root, "access");
    let default_reset =
        child_text(root, "resetValue").and_then(|text| parse_u32_literal(&text).ok());

    let peripherals_node = root
        .children()
        .find(|node| node.is_element() && node.tag_name().name() == "peripherals")
        .ok_or_else(|| ErrorInfo::svd_parse_error("SVD 缺少 <peripherals> 节点"))?;

    let mut raw_peripherals = Vec::new();
    for node in peripherals_node
        .children()
        .filter(|node| node.is_element() && node.tag_name().name() == "peripheral")
    {
        raw_peripherals.push(parse_raw_peripheral(
            node,
            default_size_bits,
            default_access.as_deref(),
            default_reset,
        )?);
    }

    let peripherals = resolve_peripherals(&raw_peripherals)?;
    Ok(SvdDevice {
        name,
        description,
        peripherals,
    })
}

fn decode_xml_text(bytes: &[u8]) -> Result<String, ErrorInfo> {
    let text = std::str::from_utf8(bytes)
        .map_err(|err| ErrorInfo::svd_parse_error(format!("SVD 文件不是合法 UTF-8 文本：{err}")))?;
    Ok(text.to_owned())
}

fn strip_bom_and_leading_ws(text: &str) -> &str {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    text.trim_start_matches(|ch: char| ch.is_whitespace())
}

fn child_text(node: Node<'_, '_>, tag: &str) -> Option<String> {
    node.children()
        .find(|child| child.is_element() && child.tag_name().name() == tag)
        .and_then(|child| child.text())
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

fn attr_derived_from(node: Node<'_, '_>) -> Option<String> {
    node.attributes()
        .find(|attr| attr.name() == "derivedFrom")
        .map(|attr| attr.value().trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn parse_u32_literal(input: &str) -> Result<u32, String> {
    let cleaned: String = input.trim().chars().filter(|ch| *ch != '_').collect();
    if cleaned.is_empty() {
        return Err("empty numeric literal".to_owned());
    }
    if let Some(hex) = cleaned
        .strip_prefix("0x")
        .or_else(|| cleaned.strip_prefix("0X"))
    {
        return u32::from_str_radix(hex, 16)
            .map_err(|err| format!("invalid hex literal `{input}`: {err}"));
    }
    if let Some(bin) = cleaned
        .strip_prefix('#')
        .or_else(|| cleaned.strip_prefix("0b"))
        .or_else(|| cleaned.strip_prefix("0B"))
    {
        return u32::from_str_radix(bin, 2)
            .map_err(|err| format!("invalid binary literal `{input}`: {err}"));
    }
    if cleaned.starts_with('-') {
        return Err(format!("negative value `{input}` is not allowed"));
    }
    cleaned
        .parse::<u32>()
        .map_err(|err| format!("invalid decimal literal `{input}`: {err}"))
}

#[derive(Debug, Clone)]
struct RawPeripheral {
    name: String,
    derived_from: Option<String>,
    description: Option<String>,
    base_address: Option<u32>,
    address_block: Option<SvdAddressBlock>,
    registers: Vec<RawRegister>,
}

#[derive(Debug, Clone)]
struct RawRegister {
    name: String,
    derived_from: Option<String>,
    description: Option<String>,
    address_offset: Option<u32>,
    size_bits: Option<u8>,
    access: Option<String>,
    reset_value: Option<u32>,
    fields: Vec<RawField>,
}

#[derive(Debug, Clone)]
struct RawField {
    name: String,
    derived_from: Option<String>,
    description: Option<String>,
    bit_offset: Option<u8>,
    bit_width: Option<u8>,
    access: Option<String>,
    enumerated_values: Option<Vec<SvdEnumValue>>,
}

fn parse_raw_peripheral(
    node: Node<'_, '_>,
    default_size_bits: u8,
    default_access: Option<&str>,
    default_reset: Option<u32>,
) -> Result<RawPeripheral, ErrorInfo> {
    let name = child_text(node, "name")
        .ok_or_else(|| ErrorInfo::svd_parse_error("SVD <peripheral> 缺少 <name>"))?;
    let derived_from = attr_derived_from(node);
    let description = child_text(node, "description");
    let base_address = match child_text(node, "baseAddress") {
        Some(text) => Some(parse_u32_literal(&text).map_err(|err| {
            ErrorInfo::svd_parse_error(format!("外设 `{name}` baseAddress 无效：{err}"))
        })?),
        None => None,
    };
    let address_block = parse_address_block(node, &name)?;

    let mut registers = Vec::new();
    if let Some(registers_node) = node
        .children()
        .find(|child| child.is_element() && child.tag_name().name() == "registers")
    {
        for reg_node in registers_node
            .children()
            .filter(|child| child.is_element() && child.tag_name().name() == "register")
        {
            registers.push(parse_raw_register(
                reg_node,
                default_size_bits,
                default_access,
                default_reset,
            )?);
        }
    }

    Ok(RawPeripheral {
        name,
        derived_from,
        description,
        base_address,
        address_block,
        registers,
    })
}

fn parse_address_block(
    node: Node<'_, '_>,
    periph_name: &str,
) -> Result<Option<SvdAddressBlock>, ErrorInfo> {
    let Some(block) = node
        .children()
        .find(|child| child.is_element() && child.tag_name().name() == "addressBlock")
    else {
        return Ok(None);
    };
    let offset = match child_text(block, "offset") {
        Some(text) => parse_u32_literal(&text).map_err(|err| {
            ErrorInfo::svd_parse_error(format!(
                "外设 `{periph_name}` addressBlock.offset 无效：{err}"
            ))
        })?,
        None => 0,
    };
    let size = match child_text(block, "size") {
        Some(text) => parse_u32_literal(&text).map_err(|err| {
            ErrorInfo::svd_parse_error(format!(
                "外设 `{periph_name}` addressBlock.size 无效：{err}"
            ))
        })?,
        None => 0,
    };
    let usage = child_text(block, "usage");
    Ok(Some(SvdAddressBlock {
        offset,
        size,
        usage,
    }))
}

fn parse_raw_register(
    node: Node<'_, '_>,
    _default_size_bits: u8,
    _default_access: Option<&str>,
    _default_reset: Option<u32>,
) -> Result<RawRegister, ErrorInfo> {
    let name = child_text(node, "name")
        .ok_or_else(|| ErrorInfo::svd_parse_error("SVD <register> 缺少 <name>"))?;
    let derived_from = attr_derived_from(node);
    let description = child_text(node, "description");
    let address_offset = match child_text(node, "addressOffset") {
        Some(text) => Some(parse_u32_literal(&text).map_err(|err| {
            ErrorInfo::svd_parse_error(format!("寄存器 `{name}` addressOffset 无效：{err}"))
        })?),
        None => None,
    };
    let size_bits = match child_text(node, "size") {
        Some(text) => {
            let value = parse_u32_literal(&text).map_err(|err| {
                ErrorInfo::svd_parse_error(format!("寄存器 `{name}` size 无效：{err}"))
            })?;
            if value == 0 || value > 64 {
                return Err(ErrorInfo::svd_parse_error(format!(
                    "寄存器 `{name}` size 超出范围：{value}"
                )));
            }
            Some(value as u8)
        }
        None => None,
    };
    let access = child_text(node, "access");
    let reset_value = match child_text(node, "resetValue") {
        Some(text) => Some(parse_u32_literal(&text).map_err(|err| {
            ErrorInfo::svd_parse_error(format!("寄存器 `{name}` resetValue 无效：{err}"))
        })?),
        None => None,
    };

    let mut fields = Vec::new();
    if let Some(fields_node) = node
        .children()
        .find(|child| child.is_element() && child.tag_name().name() == "fields")
    {
        for field_node in fields_node
            .children()
            .filter(|child| child.is_element() && child.tag_name().name() == "field")
        {
            fields.push(parse_raw_field(field_node, &name)?);
        }
    }

    Ok(RawRegister {
        name,
        derived_from,
        description,
        address_offset,
        size_bits,
        access,
        reset_value,
        fields,
    })
}

fn parse_raw_field(node: Node<'_, '_>, reg_name: &str) -> Result<RawField, ErrorInfo> {
    let name = child_text(node, "name").ok_or_else(|| {
        ErrorInfo::svd_parse_error(format!("寄存器 `{reg_name}` 的 <field> 缺少 <name>"))
    })?;
    let derived_from = attr_derived_from(node);
    let description = child_text(node, "description");
    let access = child_text(node, "access");

    let (bit_offset, bit_width) = if let (Some(offset_text), Some(width_text)) =
        (child_text(node, "bitOffset"), child_text(node, "bitWidth"))
    {
        let offset = parse_u32_literal(&offset_text).map_err(|err| {
            ErrorInfo::svd_parse_error(format!("字段 `{reg_name}.{name}` bitOffset 无效：{err}"))
        })?;
        let width = parse_u32_literal(&width_text).map_err(|err| {
            ErrorInfo::svd_parse_error(format!("字段 `{reg_name}.{name}` bitWidth 无效：{err}"))
        })?;
        (Some(offset), Some(width))
    } else if let (Some(lsb_text), Some(msb_text)) =
        (child_text(node, "lsb"), child_text(node, "msb"))
    {
        let lsb = parse_u32_literal(&lsb_text).map_err(|err| {
            ErrorInfo::svd_parse_error(format!("字段 `{reg_name}.{name}` lsb 无效：{err}"))
        })?;
        let msb = parse_u32_literal(&msb_text).map_err(|err| {
            ErrorInfo::svd_parse_error(format!("字段 `{reg_name}.{name}` msb 无效：{err}"))
        })?;
        if msb < lsb {
            return Err(ErrorInfo::svd_parse_error(format!(
                "字段 `{reg_name}.{name}` msb({msb}) < lsb({lsb})"
            )));
        }
        (Some(lsb), Some(msb - lsb + 1))
    } else if let Some(range_text) = child_text(node, "bitRange") {
        let trimmed = range_text
            .trim()
            .trim_start_matches('[')
            .trim_end_matches(']');
        let (msb_text, lsb_text) = trimmed.split_once(':').ok_or_else(|| {
            ErrorInfo::svd_parse_error(format!(
                "字段 `{reg_name}.{name}` bitRange 格式无效：`{range_text}`"
            ))
        })?;
        let msb = parse_u32_literal(msb_text).map_err(|err| {
            ErrorInfo::svd_parse_error(format!("字段 `{reg_name}.{name}` bitRange 无效：{err}"))
        })?;
        let lsb = parse_u32_literal(lsb_text).map_err(|err| {
            ErrorInfo::svd_parse_error(format!("字段 `{reg_name}.{name}` bitRange 无效：{err}"))
        })?;
        if msb < lsb {
            return Err(ErrorInfo::svd_parse_error(format!(
                "字段 `{reg_name}.{name}` bitRange msb({msb}) < lsb({lsb})"
            )));
        }
        (Some(lsb), Some(msb - lsb + 1))
    } else {
        (None, None)
    };

    let mut enumerated_values = None;
    if let Some(ev_node) = node
        .children()
        .find(|child| child.is_element() && child.tag_name().name() == "enumeratedValues")
    {
        let mut values = Vec::new();
        for value_node in ev_node
            .children()
            .filter(|child| child.is_element() && child.tag_name().name() == "enumeratedValue")
        {
            let Some(value_name) = child_text(value_node, "name") else {
                continue;
            };
            let Some(value_text) = child_text(value_node, "value") else {
                continue;
            };
            let value = parse_u32_literal(&value_text).map_err(|err| {
                ErrorInfo::svd_parse_error(format!(
                    "枚举值 `{reg_name}.{name}.{value_name}` 无效：{err}"
                ))
            })?;
            let desc = child_text(value_node, "description");
            values.push(SvdEnumValue {
                name: value_name,
                value,
                description: desc,
            });
        }
        enumerated_values = Some(values);
    }

    Ok(RawField {
        name,
        derived_from,
        description,
        bit_offset: bit_offset.and_then(|v| u8::try_from(v).ok()),
        bit_width: bit_width.and_then(|v| u8::try_from(v).ok()),
        access,
        enumerated_values,
    })
}

fn resolve_name_ref(map: &HashMap<String, usize>, reference: &str) -> Option<usize> {
    if let Some(&idx) = map.get(reference) {
        return Some(idx);
    }
    // Handle optional namespace prefix in derivedFrom references.
    if let Some((_, suffix)) = reference.split_once(':') {
        if let Some(&idx) = map.get(suffix) {
            return Some(idx);
        }
    }
    map.get(&reference.to_ascii_lowercase()).copied()
}

fn resolve_peripherals(raw: &[RawPeripheral]) -> Result<Vec<SvdPeripheral>, ErrorInfo> {
    let mut index: HashMap<String, usize> = HashMap::new();
    for (idx, periph) in raw.iter().enumerate() {
        index.insert(periph.name.clone(), idx);
        index.insert(periph.name.to_ascii_lowercase(), idx);
    }
    let mut resolved: Vec<Option<SvdPeripheral>> = vec![None; raw.len()];
    let mut visiting = HashSet::new();
    for idx in 0..raw.len() {
        resolve_peripheral_idx(idx, raw, &index, &mut resolved, &mut visiting)?;
    }
    Ok(resolved.into_iter().flatten().collect())
}

fn resolve_peripheral_idx(
    idx: usize,
    raw: &[RawPeripheral],
    index: &HashMap<String, usize>,
    resolved: &mut [Option<SvdPeripheral>],
    visiting: &mut HashSet<usize>,
) -> Result<SvdPeripheral, ErrorInfo> {
    if let Some(done) = &resolved[idx] {
        return Ok(done.clone());
    }
    if !visiting.insert(idx) {
        return Err(ErrorInfo::svd_parse_error(format!(
            "SVD 外设 derivedFrom 存在循环引用：`{}`",
            raw[idx].name
        )));
    }
    let cur = &raw[idx];
    let base = if let Some(reference) = &cur.derived_from {
        let base_idx = resolve_name_ref(index, reference).ok_or_else(|| {
            ErrorInfo::svd_parse_error(format!(
                "外设 `{}` derivedFrom 引用了不存在的基外设 `{reference}`",
                cur.name
            ))
        })?;
        Some(resolve_peripheral_idx(
            base_idx, raw, index, resolved, visiting,
        )?)
    } else {
        None
    };
    visiting.remove(&idx);

    let base_address = cur
        .base_address
        .or_else(|| base.as_ref().map(|b| b.base_address))
        .ok_or_else(|| {
            ErrorInfo::svd_parse_error(format!("外设 `{}` 缺少 <baseAddress>", cur.name))
        })?;
    let description = cur
        .description
        .clone()
        .or_else(|| base.as_ref().and_then(|b| b.description.clone()));
    let address_block = cur
        .address_block
        .clone()
        .or_else(|| base.as_ref().and_then(|b| b.address_block.clone()));

    // Inherit registers from base peripheral, then merge/override own registers.
    let mut registers: Vec<SvdRegister> = base
        .as_ref()
        .map(|b| b.registers.clone())
        .unwrap_or_default();
    let own_registers = resolve_register_list(&cur.registers, &registers, &cur.name)?;
    for reg in own_registers {
        if let Some(existing) = registers.iter_mut().find(|r| r.name == reg.name) {
            *existing = reg;
        } else {
            registers.push(reg);
        }
    }

    let periph = SvdPeripheral {
        name: cur.name.clone(),
        description,
        base_address,
        address_block,
        registers,
    };
    resolved[idx] = Some(periph.clone());
    Ok(periph)
}

fn resolve_register_list(
    raw_registers: &[RawRegister],
    inherited: &[SvdRegister],
    periph_name: &str,
) -> Result<Vec<SvdRegister>, ErrorInfo> {
    let mut index: HashMap<String, usize> = HashMap::new();
    for (i, reg) in raw_registers.iter().enumerate() {
        index.insert(reg.name.clone(), i);
        index.insert(reg.name.to_ascii_lowercase(), i);
    }
    let mut resolved: Vec<Option<SvdRegister>> = vec![None; raw_registers.len()];
    let mut visiting = HashSet::new();
    for idx in 0..raw_registers.len() {
        resolve_register_idx(
            idx,
            raw_registers,
            inherited,
            periph_name,
            &index,
            &mut resolved,
            &mut visiting,
        )?;
    }
    Ok(resolved.into_iter().flatten().collect())
}

#[allow(clippy::too_many_arguments)]
fn resolve_register_idx(
    idx: usize,
    raw: &[RawRegister],
    inherited: &[SvdRegister],
    periph_name: &str,
    index: &HashMap<String, usize>,
    resolved: &mut [Option<SvdRegister>],
    visiting: &mut HashSet<usize>,
) -> Result<SvdRegister, ErrorInfo> {
    if let Some(done) = &resolved[idx] {
        return Ok(done.clone());
    }
    if !visiting.insert(idx) {
        return Err(ErrorInfo::svd_parse_error(format!(
            "SVD 寄存器 derivedFrom 存在循环引用：`{}`",
            raw[idx].name
        )));
    }
    let cur = &raw[idx];
    let base = if let Some(reference) = &cur.derived_from {
        if let Some(reg_part) = reference
            .split_once('.')
            .map(|(_, reg)| reg)
            .filter(|_| reference.contains('.'))
        {
            Some(
                inherited
                    .iter()
                    .find(|r| r.name.eq_ignore_ascii_case(reg_part))
                    .cloned()
                    .ok_or_else(|| {
                        ErrorInfo::svd_parse_error(format!(
                            "寄存器 `{}.{}` derivedFrom 引用了不存在的基寄存器 `{reference}`",
                            periph_name, cur.name
                        ))
                    })?,
            )
        } else if let Some(base_idx) = resolve_name_ref(index, reference) {
            Some(resolve_register_idx(
                base_idx,
                raw,
                inherited,
                periph_name,
                index,
                resolved,
                visiting,
            )?)
        } else if let Some(found) = inherited
            .iter()
            .find(|r| r.name.eq_ignore_ascii_case(reference))
        {
            Some(found.clone())
        } else {
            return Err(ErrorInfo::svd_parse_error(format!(
                "寄存器 `{}.{}` derivedFrom 引用了不存在的基寄存器 `{reference}`",
                periph_name, cur.name
            )));
        }
    } else {
        None
    };
    visiting.remove(&idx);

    let address_offset = cur
        .address_offset
        .or_else(|| base.as_ref().map(|b| b.address_offset))
        .ok_or_else(|| {
            ErrorInfo::svd_parse_error(format!(
                "寄存器 `{}.{}` 缺少 <addressOffset>",
                periph_name, cur.name
            ))
        })?;
    let size_bits = cur
        .size_bits
        .or_else(|| base.as_ref().map(|b| b.size_bits))
        .unwrap_or(32);
    let description = cur
        .description
        .clone()
        .or_else(|| base.as_ref().and_then(|b| b.description.clone()));
    let access = cur
        .access
        .clone()
        .or_else(|| base.as_ref().and_then(|b| b.access.clone()));
    let reset_value = cur
        .reset_value
        .or_else(|| base.as_ref().and_then(|b| b.reset_value));

    let inherited_fields = base.as_ref().map(|b| b.fields.clone()).unwrap_or_default();
    let mut fields = inherited_fields.clone();
    let own_fields = resolve_field_list(&cur.fields, &inherited_fields, &cur.name)?;
    for field in own_fields {
        if let Some(existing) = fields.iter_mut().find(|f| f.name == field.name) {
            *existing = field;
        } else {
            fields.push(field);
        }
    }

    let reg = SvdRegister {
        name: cur.name.clone(),
        description,
        address_offset,
        size_bits,
        access,
        reset_value,
        fields,
    };
    resolved[idx] = Some(reg.clone());
    Ok(reg)
}

fn resolve_field_list(
    raw_fields: &[RawField],
    inherited: &[SvdField],
    reg_name: &str,
) -> Result<Vec<SvdField>, ErrorInfo> {
    let mut index: HashMap<String, usize> = HashMap::new();
    for (i, field) in raw_fields.iter().enumerate() {
        index.insert(field.name.clone(), i);
        index.insert(field.name.to_ascii_lowercase(), i);
    }
    let mut resolved: Vec<Option<SvdField>> = vec![None; raw_fields.len()];
    let mut visiting = HashSet::new();
    for idx in 0..raw_fields.len() {
        resolve_field_idx(
            idx,
            raw_fields,
            inherited,
            reg_name,
            &index,
            &mut resolved,
            &mut visiting,
        )?;
    }
    Ok(resolved.into_iter().flatten().collect())
}

fn resolve_field_idx(
    idx: usize,
    raw: &[RawField],
    inherited: &[SvdField],
    reg_name: &str,
    index: &HashMap<String, usize>,
    resolved: &mut [Option<SvdField>],
    visiting: &mut HashSet<usize>,
) -> Result<SvdField, ErrorInfo> {
    if let Some(done) = &resolved[idx] {
        return Ok(done.clone());
    }
    if !visiting.insert(idx) {
        return Err(ErrorInfo::svd_parse_error(format!(
            "SVD 字段 derivedFrom 存在循环引用：`{reg_name}.{}`",
            raw[idx].name
        )));
    }
    let cur = &raw[idx];
    let base = if let Some(reference) = &cur.derived_from {
        if let Some(field_part) = reference.split_once('.').map(|(_, f)| f) {
            Some(
                inherited
                    .iter()
                    .find(|f| f.name.eq_ignore_ascii_case(field_part))
                    .cloned()
                    .ok_or_else(|| {
                        ErrorInfo::svd_parse_error(format!(
                            "字段 `{reg_name}.{}` derivedFrom 引用了不存在的基字段 `{reference}`",
                            cur.name
                        ))
                    })?,
            )
        } else if let Some(base_idx) = resolve_name_ref(index, reference) {
            Some(resolve_field_idx(
                base_idx, raw, inherited, reg_name, index, resolved, visiting,
            )?)
        } else if let Some(found) = inherited
            .iter()
            .find(|f| f.name.eq_ignore_ascii_case(reference))
        {
            Some(found.clone())
        } else {
            return Err(ErrorInfo::svd_parse_error(format!(
                "字段 `{reg_name}.{}` derivedFrom 引用了不存在的基字段 `{reference}`",
                cur.name
            )));
        }
    } else {
        None
    };
    visiting.remove(&idx);

    let bit_offset = cur
        .bit_offset
        .or_else(|| base.as_ref().map(|b| b.bit_offset))
        .ok_or_else(|| {
            ErrorInfo::svd_parse_error(format!(
                "字段 `{reg_name}.{}` 缺少位偏移（bitOffset/lsb/bitRange）",
                cur.name
            ))
        })?;
    let bit_width = cur
        .bit_width
        .or_else(|| base.as_ref().map(|b| b.bit_width))
        .ok_or_else(|| {
            ErrorInfo::svd_parse_error(format!(
                "字段 `{reg_name}.{}` 缺少位宽（bitWidth/msb/bitRange）",
                cur.name
            ))
        })?;
    if bit_width == 0 || u16::from(bit_offset) + u16::from(bit_width) > 64 {
        return Err(ErrorInfo::svd_parse_error(format!(
            "字段 `{reg_name}.{}` 位范围非法：offset={bit_offset}, width={bit_width}",
            cur.name
        )));
    }
    let description = cur
        .description
        .clone()
        .or_else(|| base.as_ref().and_then(|b| b.description.clone()));
    let access = cur
        .access
        .clone()
        .or_else(|| base.as_ref().and_then(|b| b.access.clone()));
    let enumerated_values = cur
        .enumerated_values
        .clone()
        .or_else(|| base.as_ref().map(|b| b.enumerated_values.clone()))
        .unwrap_or_default();

    let field = SvdField {
        name: cur.name.clone(),
        bit_offset,
        bit_width,
        access,
        description,
        enumerated_values,
    };
    resolved[idx] = Some(field.clone());
    Ok(field)
}

/// Find a peripheral by exact name, falling back to case-insensitive match.
pub fn find_peripheral<'a>(device: &'a SvdDevice, name: &str) -> Option<&'a SvdPeripheral> {
    device
        .peripherals
        .iter()
        .find(|p| p.name == name)
        .or_else(|| {
            device
                .peripherals
                .iter()
                .find(|p| p.name.eq_ignore_ascii_case(name))
        })
}

/// Find a register by exact name, falling back to case-insensitive match.
pub fn find_register<'a>(peripheral: &'a SvdPeripheral, name: &str) -> Option<&'a SvdRegister> {
    peripheral
        .registers
        .iter()
        .find(|r| r.name == name)
        .or_else(|| {
            peripheral
                .registers
                .iter()
                .find(|r| r.name.eq_ignore_ascii_case(name))
        })
}

/// List peripherals, optionally filtered by case-insensitive substring of
/// name or description.
pub fn list_peripherals(device: &SvdDevice, filter: Option<&str>) -> Vec<PeripheralSummary> {
    let needle = filter.map(|f| f.trim().to_ascii_lowercase());
    device
        .peripherals
        .iter()
        .filter(|periph| match &needle {
            Some(needle) if !needle.is_empty() => {
                periph.name.to_ascii_lowercase().contains(needle)
                    || periph
                        .description
                        .as_deref()
                        .is_some_and(|d| d.to_ascii_lowercase().contains(needle))
            }
            _ => true,
        })
        .map(|periph| PeripheralSummary {
            name: periph.name.clone(),
            description: periph.description.clone(),
            base_address: periph.base_address,
            register_count: periph.registers.len(),
        })
        .collect()
}

/// Decode a raw 32-bit register value against its SVD field descriptors.
pub fn decode_register(register: &SvdRegister, raw: u32) -> DecodedRegister {
    let mut fields = Vec::with_capacity(register.fields.len());
    for field in &register.fields {
        let width = field.bit_width;
        let offset = field.bit_offset;
        let value = if width == 0 || offset >= 32 {
            0
        } else if width >= 32 {
            raw
        } else {
            let mask = (1u32 << width) - 1;
            (raw >> offset) & mask
        };
        let enum_name = field
            .enumerated_values
            .iter()
            .find(|ev| ev.value == value)
            .map(|ev| ev.name.clone());
        fields.push(DecodedField {
            name: field.name.clone(),
            bit_offset: offset,
            bit_width: width,
            value,
            raw_hex: format!("0x{value:X}"),
            enum_name,
            description: field.description.clone(),
        });
    }
    fields.sort_by_key(|f| f.bit_offset);
    DecodedRegister {
        register: register.name.clone(),
        raw_value: raw,
        raw_hex: format!("0x{raw:08X}"),
        fields,
    }
}

fn peripheral_range(peripheral: &SvdPeripheral) -> (u32, u32) {
    if let Some(block) = &peripheral.address_block {
        if block.size > 0 {
            let start = peripheral.base_address.wrapping_add(block.offset);
            let end = start.saturating_add(block.size);
            return (start, end);
        }
    }
    let max_end = peripheral
        .registers
        .iter()
        .map(|r| {
            r.address_offset
                .saturating_add(u32::from(r.size_bits.max(8)) / 8)
        })
        .max()
        .unwrap_or(0);
    let size = max_end.max(0x100);
    (
        peripheral.base_address,
        peripheral.base_address.saturating_add(size),
    )
}

/// Map an absolute memory address to a peripheral (and register when it hits one).
pub fn lookup_address(device: &SvdDevice, address: u32) -> Option<AddressLookup> {
    let mut best: Option<(AddressLookup, u32)> = None;
    for periph in &device.peripherals {
        let (start, end) = peripheral_range(periph);
        if address < start || address >= end {
            continue;
        }
        let offset_from_periph = address.wrapping_sub(periph.base_address);
        let mut matched_reg: Option<&SvdRegister> = None;
        for reg in &periph.registers {
            let bytes = (u32::from(reg.size_bits.max(8)) / 8).max(1);
            if address >= periph.base_address.wrapping_add(reg.address_offset)
                && address
                    < periph
                        .base_address
                        .wrapping_add(reg.address_offset)
                        .saturating_add(bytes)
            {
                matched_reg = Some(reg);
                break;
            }
        }
        let candidate = AddressLookup {
            peripheral: periph.name.clone(),
            base_address: periph.base_address,
            peripheral_offset: offset_from_periph,
            register: matched_reg.map(|reg| reg.name.clone()),
            register_address: matched_reg
                .map(|reg| periph.base_address.wrapping_add(reg.address_offset)),
            register_offset: matched_reg.map(|reg| reg.address_offset),
        };
        let size = end.saturating_sub(start);
        let better = match &best {
            None => true,
            Some((existing, existing_size)) => {
                let cand_exact = candidate.register.is_some();
                let best_exact = existing.register.is_some();
                if cand_exact != best_exact {
                    cand_exact
                } else {
                    size < *existing_size
                }
            }
        };
        if better {
            best = Some((candidate, size));
        }
    }
    best.map(|(hit, _)| hit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_u32_literal_supports_hex_decimal_and_hash_binary() {
        assert_eq!(parse_u32_literal("0x20").unwrap(), 32);
        assert_eq!(parse_u32_literal("42").unwrap(), 42);
        assert_eq!(parse_u32_literal("#1010").unwrap(), 10);
        assert_eq!(parse_u32_literal("0b1111").unwrap(), 15);
        assert!(parse_u32_literal("-1").is_err());
        assert!(parse_u32_literal("xyz").is_err());
    }

    #[test]
    fn strips_bom_and_leading_spaces() {
        let raw =
            "\u{feff}   \n\t<?xml version=\"1.0\"?><device><name>X</name><peripherals/></device>";
        let dev = parse_svd_str(raw).unwrap();
        assert_eq!(dev.name, "X");
        assert!(dev.peripherals.is_empty());
    }

    #[test]
    fn derived_from_chains_and_lsb_msb_and_enums() {
        let xml = r#"
        <device>
          <name>TestDev</name>
          <peripherals>
            <peripheral>
              <name>GPIOA</name>
              <baseAddress>0x40010800</baseAddress>
              <addressBlock><offset>0</offset><size>0x400</size><usage>registers</usage></addressBlock>
              <registers>
                <register>
                  <name>CTL0</name>
                  <addressOffset>0x0</addressOffset>
                  <size>0x20</size>
                  <resetValue>0x0</resetValue>
                  <fields>
                    <field>
                      <name>MODE</name>
                      <lsb>0</lsb><msb>1</msb>
                      <enumeratedValues>
                        <enumeratedValue><name>INPUT</name><value>0x0</value></enumeratedValue>
                        <enumeratedValue><name>OUTPUT</name><value>#1</value></enumeratedValue>
                        <enumeratedValue><name>ALT</name><value>2</value></enumeratedValue>
                      </enumeratedValues>
                    </field>
                    <field>
                      <name>BASE</name>
                      <bitOffset>4</bitOffset><bitWidth>2</bitWidth>
                    </field>
                    <field derivedFrom="BASE">
                      <name>COPY</name>
                    </field>
                  </fields>
                </register>
                <register derivedFrom="CTL0">
                  <name>CTL1</name>
                  <addressOffset>0x4</addressOffset>
                </register>
              </registers>
            </peripheral>
            <peripheral derivedFrom="GPIOA">
              <name>GPIOB</name>
              <baseAddress>0x40010C00</baseAddress>
            </peripheral>
          </peripherals>
        </device>"#;
        let dev = parse_svd_str(xml).unwrap();
        let gpiob = find_peripheral(&dev, "GPIOB").unwrap();
        assert_eq!(gpiob.base_address, 0x4001_0C00);
        assert_eq!(gpiob.registers.len(), 2);
        let ctl1 = find_register(gpiob, "CTL1").unwrap();
        assert_eq!(ctl1.address_offset, 0x4);
        let mode = ctl1.fields.iter().find(|f| f.name == "MODE").unwrap();
        assert_eq!(mode.bit_offset, 0);
        assert_eq!(mode.bit_width, 2);
        let copy = ctl1.fields.iter().find(|f| f.name == "COPY").unwrap();
        assert_eq!(copy.bit_offset, 4);
        assert_eq!(copy.bit_width, 2);

        let decoded = decode_register(ctl1, 0x0000_0011);
        let mode_dec = decoded.fields.iter().find(|f| f.name == "MODE").unwrap();
        assert_eq!(mode_dec.value, 1);
        assert_eq!(mode_dec.enum_name.as_deref(), Some("OUTPUT"));
        let copy_dec = decoded.fields.iter().find(|f| f.name == "COPY").unwrap();
        assert_eq!(copy_dec.value, 1);

        let hit = lookup_address(&dev, 0x4001_0C04).unwrap();
        assert_eq!(hit.peripheral, "GPIOB");
        assert_eq!(hit.register.as_deref(), Some("CTL1"));
    }

    #[test]
    fn corrupted_svd_returns_structured_error_without_panic() {
        let err = parse_svd_bytes(b"  <device><name>Broken").unwrap_err();
        assert_eq!(err.code, ep_core::codes::SVD_PARSE_ERROR);
        assert_eq!(err.category, ep_core::ErrorCategory::Target);
    }
}
