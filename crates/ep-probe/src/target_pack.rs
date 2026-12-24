//! CMSIS-Pack (`.pack` / `.zip` / 解压目录) 与 `.FLM` -> probe-rs target YAML 自动转换与本地缓存。
//!
//! 选型说明（已评估 `cmsis-pack 0.7.2` 与 `target-gen 0.32.0` 源码）：
//! - 不引入重量级 `target-gen` crate（会拉入 `probe-rs-espressif`、`reqwest 0.13`、`zip 8` 等重依赖）；
//!   `cmsis-pack 0.7.2` 虽有 PDSC 解析，但无条件依赖 `reqwest 0.12`（rustls）+ `tokio` 网络运行时，且本身不含 FLM ELF 解析。
//! - 因此直接用官方 `probe-rs-target = 0.32.0` 结构体 + `yaml_serde` 序列化生成 probe-rs 原生 YAML，
//!   用项目已有的 `roxmltree`（与 `ep-target::pack` 一致，展开 family/subFamily/device/variant 继承）解析 PDSC，
//!   用纯 Rust `object` crate 解析 FLM ELF（PrgCode/PrgData、`Init`/`EraseSector`/`ProgramPage` 符号偏移含 Thumb 位、`FlashDevice` 扇区表）。

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ep_core::{codes, ErrorCategory, ErrorInfo};
use object::{Object, ObjectSection, ObjectSegment, ObjectSymbol, SectionKind};
use probe_rs::config::{Registry, Target};
use probe_rs_target::{
    ApAddress, ArmCoreAccessOptions, Chip, ChipFamily, Core, CoreAccessOptions, CoreType,
    FlashProperties, MemoryAccess, MemoryRegion, NvmRegion, RamRegion, RawFlashAlgorithm,
    SectorDescription, TargetDescriptionSource,
};
use serde::{Deserialize, Serialize};

const FLASH_DEVICE_INFO_SIZE: usize = 160;
const SECTOR_INFO_SIZE: usize = 8;
const SECTOR_END: u32 = 0xFFFF_FFFF;
const MAX_NAME_LEN: usize = 128;
const ALGO_HEADER_RESERVE: u64 = 32;

static STAGING_SEQ: AtomicU64 = AtomicU64::new(0);

/// `pack import` 单项 family 导入结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackImportedFamily {
    pub family: String,
    pub chip_names: Vec<String>,
    pub yaml_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub svd_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub svd_paths: BTreeMap<String, PathBuf>,
    pub flash_algorithms_count: usize,
}

/// `pack import --json` 顶层返回。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackImportReport {
    pub imported: Vec<PackImportedFamily>,
    pub cache_dir: PathBuf,
}

/// `pack list` 中每个已导入缓存项的摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedTargetSummary {
    pub family: String,
    pub chip_names: Vec<String>,
    pub yaml_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub svd_path: Option<PathBuf>,
    pub pack_name: String,
    pub vendor: String,
    pub version: String,
    pub pack_version: String,
    pub flash_algorithms_count: usize,
}

/// `pack list --json` 顶层返回。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackListReport {
    pub cache_dir: PathBuf,
    pub families: Vec<CachedTargetSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheManifest {
    family: String,
    chip_names: Vec<String>,
    yaml_file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    svd_file: Option<String>,
    #[serde(default)]
    svd_files: BTreeMap<String, String>,
    pack_name: String,
    vendor: String,
    version: String,
    flash_algorithms_count: usize,
}

/// 自动缓存命中的 target YAML 信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedTargetHit {
    pub yaml_path: PathBuf,
    pub family: String,
    pub chip_name: String,
}

/// 解析默认或显式缓存根目录：
/// 显式 `--dir` > `EMBEDPILOT_TARGET_CACHE_DIR` > `%LOCALAPPDATA%\EmbedPilot\targets`（非 Windows 用 OS data 目录兜底）。
pub fn resolve_target_cache_root(explicit: Option<&Path>) -> PathBuf {
    if let Some(dir) = explicit {
        return dir.to_path_buf();
    }
    default_target_cache_root()
}

/// 环境默认缓存根目录（供 daemon 与 CLI 共用）。
pub fn default_target_cache_root() -> PathBuf {
    if let Some(env_dir) = std::env::var_os("EMBEDPILOT_TARGET_CACHE_DIR") {
        if !env_dir.is_empty() {
            return PathBuf::from(env_dir);
        }
    }
    if cfg!(windows) {
        if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            return PathBuf::from(local).join("EmbedPilot").join("targets");
        }
        if let Some(appdata) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
            return PathBuf::from(appdata).join("EmbedPilot").join("targets");
        }
    } else {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(xdg).join("embedpilot").join("targets");
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("embedpilot")
                .join("targets");
        }
    }
    std::env::temp_dir().join("embedpilot").join("targets")
}

/// 目录名清洗：仅保留 ASCII 字母数字与 `-_.`，其余替换为 `_`。
pub fn sanitize_cache_component(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(['.', ' ']);
    if trimmed.is_empty() {
        "target".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn pack_error(message: impl Into<String>) -> ErrorInfo {
    ErrorInfo::new(codes::INVALID_FIRMWARE, ErrorCategory::Target, message)
        .next_action("确认输入是有效的 CMSIS-Pack `.pack` 文件或已解压目录（含 `.pdsc` 与 `.FLM`），且 `--target` 型号在 Pack 中存在")
}

fn flm_error(file_label: &str, detail: impl std::fmt::Display) -> ErrorInfo {
    ErrorInfo::new(
        codes::INVALID_FIRMWARE,
        ErrorCategory::Target,
        format!("Flash 算法 `{file_label}` 解析失败：{detail}"),
    )
    .next_action(
        "确认 `.FLM` 是未损坏的标准 ARM CMSIS Flash Loader ELF（含 PrgCode 段与 FlashDevice 符号）",
    )
}

fn read_le_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

/// 按虚拟地址从 ELF PT_LOAD 段读取文件内数据。
fn read_elf_vaddr<'a>(
    elf: &object::File<'a>,
    buffer: &'a [u8],
    vaddr: u64,
    len: usize,
) -> Option<&'a [u8]> {
    if len == 0 {
        return Some(&[]);
    }
    let end = vaddr.checked_add(len as u64)?;
    for seg in elf.segments() {
        let seg_vaddr = seg.address();
        let seg_end = seg_vaddr.saturating_add(seg.size());
        if vaddr >= seg_vaddr && end <= seg_end {
            if let Some((offset, file_size)) = Some(seg.file_range()) {
                if end <= seg_vaddr.saturating_add(file_size) {
                    let start_in_file = usize::try_from(offset + (vaddr - seg_vaddr)).ok()?;
                    let stop = start_in_file.checked_add(len)?;
                    if stop <= buffer.len() {
                        return Some(&buffer[start_in_file..stop]);
                    }
                }
            }
        }
    }
    None
}

/// 从 `.FLM` ELF 字节构造 probe-rs [`RawFlashAlgorithm`]。
pub fn flash_algorithm_from_flm(
    flm_bytes: &[u8],
    name: &str,
    default: bool,
    ram_start: Option<u64>,
) -> Result<RawFlashAlgorithm, ErrorInfo> {
    let elf = object::File::parse(flm_bytes).map_err(|err| flm_error(name, err))?;
    if elf.format() != object::BinaryFormat::Elf {
        return Err(flm_error(name, "不是 ELF 文件"));
    }

    let mut code_section = None;
    let mut data_section = None;
    for section in elf.sections() {
        let Ok(sec_name) = section.name() else {
            continue;
        };
        match (sec_name, section.kind()) {
            ("PrgCode", _) if section.size() > 0 => {
                let data = section
                    .data()
                    .map_err(|err| flm_error(name, format!("读取 PrgCode 失败：{err}")))?
                    .to_vec();
                code_section = Some((section.address(), data));
            }
            ("PrgData", SectionKind::Data) => {
                let data = section
                    .data()
                    .map_err(|err| flm_error(name, format!("读取 PrgData 失败：{err}")))?
                    .to_vec();
                data_section = Some((section.address(), data));
            }
            _ => {}
        }
    }

    let (code_start_vma, code_bytes) = code_section.ok_or_else(|| {
        flm_error(
            name,
            "缺少非空 `PrgCode` 代码段（非标准 CMSIS Flash Loader）",
        )
    })?;
    let (data_start_vma, data_bytes) =
        data_section.unwrap_or((code_start_vma + code_bytes.len() as u64, Vec::new()));

    let mut instructions = Vec::with_capacity(code_bytes.len() + data_bytes.len());
    instructions.extend_from_slice(&code_bytes);
    instructions.extend_from_slice(&data_bytes);

    let mut symbol_map: HashMap<String, u64> = HashMap::new();
    for sym in elf.symbols() {
        if let Ok(sym_name) = sym.name() {
            if !sym_name.is_empty() {
                symbol_map
                    .entry(sym_name.to_owned())
                    .or_insert(sym.address());
            }
        }
    }

    // 与 target-gen 一致：pc_* 存相对于 PrgCode blob 起点的偏移（保留 Thumb 位 1）。
    // 若符号 st_value 是绝对地址（非 PIC 链接），且大于 code_start_vma，则归一化为相对偏移并保留 bit0。
    let pc_offset = |sym_name: &str| -> Option<u64> {
        symbol_map.get(sym_name).map(|raw| {
            let thumb = raw & 1;
            let addr = raw & !1;
            if code_start_vma > 0 && addr >= code_start_vma {
                (addr - code_start_vma) | thumb
            } else {
                *raw
            }
        })
    };

    let pc_init = pc_offset("Init");
    let pc_program_page = pc_offset("ProgramPage")
        .ok_or_else(|| flm_error(name, "缺少必需入口符号 `ProgramPage`"))?;
    let pc_erase_sector = pc_offset("EraseSector")
        .ok_or_else(|| flm_error(name, "缺少必需入口符号 `EraseSector`"))?;
    let pc_uninit = pc_offset("UnInit");
    let pc_erase_all = pc_offset("EraseChip");
    let pc_verify = pc_offset("Verify");
    let pc_blank_check = pc_offset("BlankCheck");
    let pc_read = pc_offset("ReadFlash");

    let flash_dev_addr = symbol_map
        .get("FlashDevice")
        .copied()
        .ok_or_else(|| flm_error(name, "缺少 `FlashDevice` 符号，无法读取 page_size / 扇区表"))?;
    let header = read_elf_vaddr(&elf, flm_bytes, flash_dev_addr, FLASH_DEVICE_INFO_SIZE)
        .ok_or_else(|| flm_error(name, "`FlashDevice` 数据不在可读 PT_LOAD 段内"))?;

    let name_end = header[2..2 + MAX_NAME_LEN]
        .iter()
        .position(|b| *b == 0)
        .unwrap_or(MAX_NAME_LEN);
    let description = String::from_utf8_lossy(&header[2..2 + name_end])
        .trim()
        .to_owned();

    let dev_start = read_le_u32(header, 132);
    let dev_size = read_le_u32(header, 136);
    let page_size = read_le_u32(header, 140);
    if dev_size == 0 || page_size == 0 {
        return Err(flm_error(
            name,
            format!(
                "FlashDevice 容量或页大小非法（size=0x{dev_size:X}, page_size=0x{page_size:X}）"
            ),
        ));
    }
    let erased_byte_value = header[148];
    let program_page_timeout = read_le_u32(header, 152).max(1);
    let erase_sector_timeout = read_le_u32(header, 156).max(1);

    let mut sectors = Vec::new();
    let mut cursor = FLASH_DEVICE_INFO_SIZE;
    loop {
        let Some(rec) = read_elf_vaddr(
            &elf,
            flm_bytes,
            flash_dev_addr + cursor as u64,
            SECTOR_INFO_SIZE,
        ) else {
            break;
        };
        let size = read_le_u32(rec, 0);
        let address = read_le_u32(rec, 4);
        if size == SECTOR_END || address == SECTOR_END || size == 0 {
            break;
        }
        sectors.push(SectorDescription {
            size: u64::from(size),
            address: u64::from(address),
        });
        cursor += SECTOR_INFO_SIZE;
        if sectors.len() > 1024 {
            return Err(flm_error(
                name,
                "扇区表项数异常（>1024），疑似 FLM 结构损坏",
            ));
        }
    }
    if sectors.is_empty() {
        return Err(flm_error(name, "FlashDevice 扇区表为空"));
    }

    let load_address = ram_start.map(|base| base + ALGO_HEADER_RESERVE);

    Ok(RawFlashAlgorithm {
        name: name.to_owned(),
        description,
        default,
        instructions,
        load_address,
        data_load_address: None,
        pc_init,
        pc_uninit,
        pc_program_page,
        pc_erase_sector,
        pc_erase_all,
        pc_verify,
        pc_blank_check,
        pc_read,
        vendor_functions: Default::default(),
        data_section_offset: data_start_vma,
        rtt_location: None,
        rtt_poll_interval: 20,
        flash_properties: FlashProperties {
            address_range: u64::from(dev_start)..u64::from(dev_start) + u64::from(dev_size),
            page_size,
            erased_byte_value,
            program_page_timeout,
            erase_sector_timeout,
            sectors,
        },
        cores: Vec::new(),
        stack_size: None,
        stack_overflow_check: None,
        transfer_encoding: None,
        big_endian: elf.endianness() != object::Endianness::Little,
    })
}

fn parse_u32_literal(raw: &str) -> Result<u64, ErrorInfo> {
    let s = raw.trim().replace('_', "");
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16)
            .map_err(|err| pack_error(format!("PDSC 十六进制数值 `{raw}` 非法：{err}")))
    } else if let Some(bin) = s.strip_prefix("0b").or_else(|| s.strip_prefix("0B")) {
        u64::from_str_radix(bin, 2)
            .map_err(|err| pack_error(format!("PDSC 二进制数值 `{raw}` 非法：{err}")))
    } else {
        s.parse::<u64>()
            .map_err(|err| pack_error(format!("PDSC 十进制数值 `{raw}` 非法：{err}")))
    }
}

fn parse_bool_attr(raw: Option<&str>, default: bool) -> bool {
    match raw.map(str::trim) {
        Some("1") | Some("true") | Some("TRUE") => true,
        Some("0") | Some("false") | Some("FALSE") => false,
        _ => default,
    }
}

#[derive(Debug, Clone, Default)]
struct PdscMem {
    id: String,
    start: u64,
    size: u64,
    read: bool,
    write: bool,
    execute: bool,
    startup: bool,
    default: bool,
    is_rom: bool,
}

#[derive(Debug, Clone)]
struct PdscAlgo {
    file: PathBuf,
    start: u64,
    size: u64,
    ram_start: Option<u64>,
    default: bool,
}

#[derive(Debug, Clone)]
struct ResolvedPdscDevice {
    name: String,
    family: String,
    core_dcore: String,
    pname: String,
    ap_index: u8,
    svd_rel: Option<PathBuf>,
    memories: BTreeMap<String, PdscMem>,
    algorithms: Vec<PdscAlgo>,
}

/// 解析 PDSC 并展开 family / subFamily / device / variant 继承，返回所有具体器件描述。
fn parse_pdsc_resolved_devices(
    pdsc_text: &str,
) -> Result<(String, String, Option<String>, Vec<ResolvedPdscDevice>), ErrorInfo> {
    let cleaned = pdsc_text.trim_start_matches('\u{feff}').trim_start();
    let doc = roxmltree::Document::parse(cleaned)
        .map_err(|err| pack_error(format!("PDSC XML 解析失败：{err}")))?;
    let root = doc.root_element();
    if root.tag_name().name() != "package" {
        return Err(pack_error("PDSC 根元素不是 `<package>`"));
    }
    let child_text = |tag: &str| -> Option<String> {
        root.children()
            .find(|n| n.is_element() && n.tag_name().name() == tag)
            .and_then(|n| n.text())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let pack_name = child_text("name").ok_or_else(|| pack_error("PDSC 缺少 `<name>`"))?;
    let vendor = child_text("vendor").unwrap_or_else(|| "Unknown".to_owned());
    let version = root
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "releases")
        .and_then(|rels| {
            rels.children()
                .find(|n| n.is_element() && n.tag_name().name() == "release")
        })
        .and_then(|r| r.attribute("version"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| pack_error("PDSC 缺少 `<releases><release version=\"...\">` 版本号"))?;

    #[derive(Clone)]
    struct Inherited {
        family: Option<String>,
        vendor: Option<String>,
        dcore: Option<String>,
        pname: String,
        ap_index: u8,
        svd: Option<PathBuf>,
        memories: BTreeMap<String, PdscMem>,
        algorithms: Vec<PdscAlgo>,
    }

    impl Default for Inherited {
        fn default() -> Self {
            Self {
                family: None,
                vendor: None,
                dcore: None,
                pname: "main".to_owned(),
                ap_index: 0,
                svd: None,
                memories: BTreeMap::new(),
                algorithms: Vec::new(),
            }
        }
    }

    fn apply_container_elems(
        node: roxmltree::Node<'_, '_>,
        state: &mut Inherited,
    ) -> Result<(), ErrorInfo> {
        for ch in node.children().filter(|n| n.is_element()) {
            match ch.tag_name().name() {
                "processor" => {
                    if let Some(dc) = ch.attribute("Dcore") {
                        state.dcore = Some(dc.trim().to_owned());
                    }
                    if let Some(pn) = ch.attribute("Pname") {
                        state.pname = pn.trim().to_ascii_lowercase();
                    }
                }
                "debug" => {
                    if let Some(svd) = ch.attribute("svd") {
                        if !svd.trim().is_empty() {
                            state.svd = Some(PathBuf::from(svd.trim().replace('\\', "/")));
                        }
                    }
                    if let Some(ap) = ch.attribute("ap").or_else(|| ch.attribute("__ap")) {
                        if let Ok(v) = parse_u32_literal(ap) {
                            state.ap_index = u8::try_from(v).unwrap_or(0);
                        }
                    }
                }
                "memory" => {
                    let id = ch.attribute("id").unwrap_or("MEM").trim().to_owned();
                    let start = ch
                        .attribute("start")
                        .map(parse_u32_literal)
                        .transpose()?
                        .unwrap_or(0);
                    let size = ch
                        .attribute("size")
                        .map(parse_u32_literal)
                        .transpose()?
                        .unwrap_or(0);
                    let id_upper = id.to_ascii_uppercase();
                    let is_rom = id_upper.contains("ROM") || id_upper.contains("FLASH");
                    let access = ch.attribute("access");
                    let (read, write, execute) = if let Some(acc) = access {
                        (acc.contains('r'), acc.contains('w'), acc.contains('x'))
                    } else {
                        (true, !is_rom, true)
                    };
                    state.memories.insert(
                        id.clone(),
                        PdscMem {
                            id,
                            start,
                            size,
                            read,
                            write,
                            execute,
                            startup: parse_bool_attr(ch.attribute("startup"), false),
                            default: parse_bool_attr(ch.attribute("default"), false),
                            is_rom: is_rom || !write,
                        },
                    );
                }
                "algorithm" => {
                    let Some(name) = ch.attribute("name") else {
                        continue;
                    };
                    if name.trim().is_empty() {
                        continue;
                    }
                    let start = ch
                        .attribute("start")
                        .map(parse_u32_literal)
                        .transpose()?
                        .unwrap_or(0);
                    let size = ch
                        .attribute("size")
                        .map(parse_u32_literal)
                        .transpose()?
                        .unwrap_or(0);
                    let ram_start = ch
                        .attribute("RAMstart")
                        .map(parse_u32_literal)
                        .transpose()?;
                    let default = parse_bool_attr(ch.attribute("default"), false);
                    state.algorithms.push(PdscAlgo {
                        file: PathBuf::from(name.trim().replace('\\', "/")),
                        start,
                        size,
                        ram_start,
                        default,
                    });
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn walk(
        node: roxmltree::Node<'_, '_>,
        parent: &Inherited,
        out: &mut Vec<ResolvedPdscDevice>,
    ) -> Result<(), ErrorInfo> {
        for child in node.children().filter(|n| n.is_element()) {
            match child.tag_name().name() {
                "family" | "subFamily" => {
                    let mut st = parent.clone();
                    if child.tag_name().name() == "family" {
                        if let Some(f) = child.attribute("Dfamily") {
                            st.family = Some(f.trim().to_owned());
                        }
                        if let Some(v) = child.attribute("Dvendor") {
                            st.vendor = Some(v.trim().to_owned());
                        }
                    } else if let Some(sf) = child.attribute("DsubFamily") {
                        // probe-rs target-gen 使用 <family Dfamily="..."> 作为 ChipFamily.name，
                        // 子家族（如 GD32F303）只归入同一 family，不拼接进 ChipFamily.name。
                        let _ = sf;
                    }
                    apply_container_elems(child, &mut st)?;
                    walk(child, &st, out)?;
                }
                "device" => {
                    let mut st = parent.clone();
                    apply_container_elems(child, &mut st)?;
                    if let Some(variants_node) = child
                        .children()
                        .find(|n| n.is_element() && n.tag_name().name() == "variant")
                    {
                        let _ = variants_node;
                    }
                    if let Some(variants_node) = child
                        .children()
                        .find(|n| n.is_element() && n.tag_name().name() == "variant")
                    {
                        let _ = variants_node;
                    }
                    let has_variant = child
                        .children()
                        .any(|n| n.is_element() && n.tag_name().name() == "variant");
                    if has_variant {
                        for variant in child
                            .children()
                            .filter(|n| n.is_element() && n.tag_name().name() == "variant")
                        {
                            let mut vst = st.clone();
                            apply_container_elems(variant, &mut vst)?;
                            if let Some(name) = variant
                                .attribute("Dname")
                                .or_else(|| variant.attribute("Dvariant"))
                            {
                                out.push(finalize_device(name, &vst)?);
                            }
                        }
                    } else if let Some(name) = child.attribute("Dname") {
                        out.push(finalize_device(name, &st)?);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn finalize_device(name: &str, st: &Inherited) -> Result<ResolvedPdscDevice, ErrorInfo> {
        Ok(ResolvedPdscDevice {
            name: name.trim().to_owned(),
            family: st
                .family
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| name.trim().to_owned()),
            core_dcore: st.dcore.clone().unwrap_or_else(|| "Cortex-M4".to_owned()),
            pname: st.pname.clone(),
            ap_index: st.ap_index,
            svd_rel: st.svd.clone(),
            memories: st.memories.clone(),
            algorithms: st.algorithms.clone(),
        })
    }

    let mut devices = Vec::new();
    if let Some(devices_node) = root
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "devices")
    {
        walk(devices_node, &Inherited::default(), &mut devices)?;
    }
    Ok((pack_name, vendor, Some(version), devices))
}

fn core_type_from_dcore(dcore: &str) -> Result<CoreType, ErrorInfo> {
    Ok(match dcore.trim().to_ascii_lowercase().as_str() {
        "cortex-m0" | "cortex-m0+" | "cortex-m1" => CoreType::Armv6m,
        "cortex-m3" => CoreType::Armv7m,
        "cortex-m4" | "cortex-m7" => CoreType::Armv7em,
        "cortex-m23" | "cortex-m33" | "cortex-m35p" | "cortex-m55" | "cortex-m85" => {
            CoreType::Armv8m
        }
        other => {
            return Err(ErrorInfo::new(
                codes::TARGET_NOT_SUPPORTED,
                ErrorCategory::Target,
                format!("暂不支持将处理器核心 `{other}` 转换为 probe-rs target"),
            ))
        }
    })
}

enum PackSource {
    Directory(PathBuf),
    Archive {
        archive: zip::ZipArchive<Cursor<Vec<u8>>>,
        prefix: String,
    },
}

impl PackSource {
    fn open(input: &Path) -> Result<(Self, String), ErrorInfo> {
        if input.is_dir() {
            let root = find_pdsc_root_in_dir(input, 0)?;
            return Ok((Self::Directory(root), String::new()));
        }
        if !input.is_file() {
            return Err(pack_error(format!(
                "CMSIS-Pack 输入路径不存在：{}",
                input.display()
            )));
        }
        let bytes = fs::read(input).map_err(|err| {
            pack_error(format!("无法读取 Pack 文件 `{}`：{err}", input.display()))
        })?;
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|err| {
            pack_error(format!(
                "`.pack` ZIP 解析失败（{}）：{err}",
                input.display()
            ))
        })?;
        let mut pdsc_name = None;
        for i in 0..archive.len() {
            let entry = archive
                .by_index(i)
                .map_err(|err| pack_error(format!("读取 ZIP 条目失败：{err}")))?;
            if entry.is_file()
                && Path::new(entry.name())
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("pdsc"))
            {
                pdsc_name = Some(entry.name().replace('\\', "/"));
                break;
            }
        }
        let pdsc_path =
            pdsc_name.ok_or_else(|| pack_error("`.pack` 压缩包内未找到 `.pdsc` 描述文件"))?;
        let prefix = match pdsc_path.rfind('/') {
            Some(idx) => pdsc_path[..=idx].to_owned(),
            None => String::new(),
        };
        Ok((Self::Archive { archive, prefix }, pdsc_path))
    }

    fn pdsc_text(&mut self, pdsc_entry: &str) -> Result<String, ErrorInfo> {
        match self {
            Self::Directory(root) => {
                let rel = if pdsc_entry.is_empty() {
                    find_pdsc_file_in_root(root)?
                } else {
                    PathBuf::from(pdsc_entry)
                };
                fs::read_to_string(root.join(rel))
                    .map_err(|err| pack_error(format!("读取 PDSC 失败：{err}")))
            }
            Self::Archive { archive, .. } => {
                let mut entry = archive.by_name(pdsc_entry).map_err(|err| {
                    pack_error(format!("Pack 内找不到 PDSC `{pdsc_entry}`：{err}"))
                })?;
                let mut s = String::new();
                entry
                    .read_to_string(&mut s)
                    .map_err(|err| pack_error(format!("读取 PDSC `{pdsc_entry}` 失败：{err}")))?;
                Ok(s)
            }
        }
    }

    fn normalize_rel(&self, rel: &Path) -> String {
        let s = rel.to_string_lossy().replace('\\', "/");
        let s = s.trim_start_matches("./");
        match self {
            Self::Directory(_) => s.to_owned(),
            Self::Archive { prefix, .. } => {
                if s.starts_with(prefix.as_str()) {
                    s.to_owned()
                } else {
                    format!("{prefix}{s}")
                }
            }
        }
    }

    fn read_rel_bytes(&mut self, rel: &Path) -> Result<Vec<u8>, ErrorInfo> {
        let norm = self.normalize_rel(rel);
        if norm.split('/').any(|seg| seg == "..") {
            return Err(pack_error(format!("非法相对路径 `{}`", rel.display())));
        }
        match self {
            Self::Directory(root) => fs::read(
                root.join(norm.replace('/', std::path::MAIN_SEPARATOR_STR)),
            )
            .map_err(|err| pack_error(format!("Pack 内找不到文件 `{}`：{err}", rel.display()))),
            Self::Archive { archive, .. } => {
                let mut entry = archive.by_name(&norm).map_err(|err| {
                    pack_error(format!("Pack 压缩包内找不到文件 `{norm}`：{err}"))
                })?;
                let mut buf = Vec::with_capacity(entry.size().min(64 * 1024 * 1024) as usize);
                entry
                    .read_to_end(&mut buf)
                    .map_err(|err| pack_error(format!("解压文件 `{norm}` 失败：{err}")))?;
                Ok(buf)
            }
        }
    }
}

fn find_pdsc_file_in_root(root: &Path) -> Result<PathBuf, ErrorInfo> {
    let entries = fs::read_dir(root)
        .map_err(|err| pack_error(format!("无法读取目录 `{}`：{err}", root.display())))?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file()
            && p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("pdsc"))
        {
            if let Some(name) = p.file_name() {
                return Ok(PathBuf::from(name));
            }
        }
    }
    Err(pack_error(format!(
        "目录 `{}` 中未找到 `.pdsc` 文件",
        root.display()
    )))
}

fn find_pdsc_root_in_dir(dir: &Path, depth: usize) -> Result<PathBuf, ErrorInfo> {
    if depth > 4 {
        return Err(pack_error(format!(
            "目录嵌套过深未找到 PDSC：{}",
            dir.display()
        )));
    }
    let entries = fs::read_dir(dir)
        .map_err(|err| pack_error(format!("无法读取目录 `{}`：{err}", dir.display())))?;
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("pdsc"))
        {
            return Ok(dir.to_path_buf());
        } else if path.is_dir() {
            subdirs.push(path);
        }
    }
    subdirs.sort();
    for sub in subdirs {
        if let Ok(found) = find_pdsc_root_in_dir(&sub, depth + 1) {
            return Ok(found);
        }
    }
    Err(pack_error(format!(
        "目录 `{}` 中未找到 `.pdsc` 文件",
        dir.display()
    )))
}

fn probe_rs_yaml_string(family: &ChipFamily) -> Result<String, ErrorInfo> {
    let raw = yaml_serde::to_string(family)
        .map_err(|err| pack_error(format!("序列化 `{}` target YAML 失败：{err}", family.name)))?;
    let mut out = String::with_capacity(raw.len());
    for line in raw.lines() {
        if (line.contains("'0x") || line.contains("'0X"))
            && (line.ends_with('\'') || line.contains("':"))
        {
            out.push_str(&line.replace('\'', ""));
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    Ok(out)
}

fn algo_name_from_path(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "flash_algo".to_owned())
}

struct BuiltFamily {
    family: ChipFamily,
    yaml_text: String,
    yaml_file_name: String,
    svd_files: BTreeMap<String, (PathBuf, Vec<u8>)>,
}

fn build_families_from_pack(
    input: &Path,
    target_filter: Option<&str>,
) -> Result<(String, String, String, Vec<BuiltFamily>), ErrorInfo> {
    let (mut source, pdsc_entry) = PackSource::open(input)?;
    let pdsc_text = source.pdsc_text(&pdsc_entry)?;
    let (pack_name, vendor, version_opt, all_devices) = parse_pdsc_resolved_devices(&pdsc_text)?;
    let version = version_opt.unwrap_or_else(|| "0.0.0".to_owned());

    let filter = target_filter
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let selected: Vec<&ResolvedPdscDevice> = all_devices
        .iter()
        .filter(|d| {
            filter
                .as_ref()
                .map(|f| d.name.eq_ignore_ascii_case(f))
                .unwrap_or(true)
        })
        .collect();

    if selected.is_empty() {
        let mut sample: Vec<String> = all_devices.iter().map(|d| d.name.clone()).collect();
        sample.sort();
        sample.truncate(8);
        return Err(ErrorInfo::new(
            codes::TARGET_NOT_SUPPORTED,
            ErrorCategory::Target,
            format!(
                "CMSIS-Pack `{pack_name}` ({version}) 中未找到匹配 `--target {}` 的器件（候选示例：{}）",
                target_filter.unwrap_or(""),
                if sample.is_empty() {
                    "无".to_owned()
                } else {
                    sample.join(", ")
                }
            ),
        )
        .next_action("核对 `--target` 完整型号（例如 `GD32F303VE`，区分 HD/CL/XD 密度）或不指定 `--target` 导入整个 Pack"));
    }

    // 按 family 名聚合（例如 `GD32F30x Series`）
    let mut fam_order: Vec<String> = Vec::new();
    let mut fam_groups: HashMap<String, Vec<&ResolvedPdscDevice>> = HashMap::new();
    for dev in selected {
        if !fam_groups.contains_key(&dev.family) {
            fam_order.push(dev.family.clone());
        }
        fam_groups.entry(dev.family.clone()).or_default().push(dev);
    }

    let mut built = Vec::new();
    for fam_name in fam_order {
        let devs = &fam_groups[&fam_name];
        let mut family = ChipFamily {
            name: fam_name.clone(),
            manufacturer: None,
            chip_detection: Vec::new(),
            generated_from_pack: true,
            pack_file_release: Some(version.clone()),
            variants: Vec::new(),
            flash_algorithms: Vec::new(),
            source: TargetDescriptionSource::External,
        };
        // 让 family 名与 variant 芯片名不冲突，probe-rs 校验要求 family.name != variant.name 吗？不强制，
        // 但 family.name 需稳定可识别。若导入为单芯片筛选，使用完整 family 名并在 variants 中包含该型号。
        let mut svd_files: BTreeMap<String, (PathBuf, Vec<u8>)> = BTreeMap::new();

        for dev in devs {
            let core_type = core_type_from_dcore(&dev.core_dcore)?;
            let core_name = dev.pname.clone();
            let cores = vec![Core {
                name: core_name.clone(),
                core_type,
                core_access_options: CoreAccessOptions::Arm(ArmCoreAccessOptions {
                    ap: ApAddress::V1(dev.ap_index),
                    targetsel: None,
                    debug_base: None,
                    cti_base: None,
                    jtag_tap: None,
                }),
            }];
            let core_names = vec![core_name.clone()];

            let mut chip_algo_names: Vec<String> = Vec::new();
            for algo in &dev.algorithms {
                let algo_name = algo_name_from_path(&algo.file);
                let flm_bytes = source.read_rel_bytes(&algo.file).map_err(|err| {
                    pack_error(format!(
                        "器件 `{}` 引用的 FLM `{}` 读取失败：{}",
                        dev.name,
                        algo.file.display(),
                        err.message
                    ))
                })?;
                let mut flash_algo =
                    flash_algorithm_from_flm(&flm_bytes, &algo_name, algo.default, algo.ram_start)
                        .map_err(|err| {
                            pack_error(format!(
                                "器件 `{}` 的 Flash 算法 `{}` 转换失败：{}",
                                dev.name, algo_name, err.message
                            ))
                        })?;
                if !family.flash_algorithms.iter().any(|a| a.default) {
                    flash_algo.default = true;
                }
                flash_algo.cores = core_names.clone();

                // 计算该器件 Flash 区间（PDSC algorithm start/size 或对应 ROM memory）
                let range = if algo.size > 0 {
                    algo.start..algo.start + algo.size
                } else {
                    dev.memories
                        .values()
                        .find(|m| m.is_rom)
                        .map(|m| m.start..m.start + m.size)
                        .unwrap_or(flash_algo.flash_properties.address_range.clone())
                };

                if !chip_algo_names.contains(&algo_name) {
                    chip_algo_names.push(algo_name.clone());
                }
                if let Some(existing) = family
                    .flash_algorithms
                    .iter_mut()
                    .find(|a| a.name == algo_name)
                {
                    let old_span = existing.flash_properties.address_range.end
                        - existing.flash_properties.address_range.start;
                    let new_span = range.end - range.start;
                    if new_span >= old_span {
                        existing.flash_properties.address_range = range;
                    }
                } else {
                    flash_algo.flash_properties.address_range = range;
                    family.flash_algorithms.push(flash_algo);
                }
            }

            if chip_algo_names.is_empty() {
                return Err(pack_error(format!(
                    "器件 `{}` 在 PDSC 中没有 `<algorithm>` Flash 算法引用",
                    dev.name
                )));
            }

            let mut memory_map = Vec::new();
            for mem in dev.memories.values() {
                if mem.size == 0 {
                    continue;
                }
                let range = mem.start..mem.start.saturating_add(mem.size);
                if mem.is_rom {
                    memory_map.push(MemoryRegion::Nvm(NvmRegion {
                        name: Some(mem.id.clone()),
                        range,
                        cores: core_names.clone(),
                        is_alias: false,
                        access: Some(MemoryAccess {
                            read: mem.read,
                            write: false,
                            execute: mem.execute,
                            boot: mem.startup || mem.default,
                        }),
                    }));
                } else if mem.write {
                    memory_map.push(MemoryRegion::Ram(RamRegion {
                        name: Some(mem.id.clone()),
                        range,
                        cores: core_names.clone(),
                        is_alias: false,
                        access: Some(MemoryAccess {
                            read: true,
                            write: true,
                            execute: mem.execute,
                            boot: false,
                        }),
                    }));
                }
            }
            // 确保 RAM 可执行（probe-rs 下载 Flash 算法到 RAM 执行）
            if !memory_map.iter().any(|m| matches!(m, MemoryRegion::Ram(_))) {
                memory_map.push(MemoryRegion::Ram(RamRegion {
                    name: Some("IRAM1".to_owned()),
                    range: 0x2000_0000..0x2001_0000,
                    cores: core_names.clone(),
                    is_alias: false,
                    access: Some(MemoryAccess {
                        read: true,
                        write: true,
                        execute: true,
                        boot: false,
                    }),
                }));
            }

            if let Some(svd_rel) = &dev.svd_rel {
                if let Ok(svd_bytes) = source.read_rel_bytes(svd_rel) {
                    svd_files.insert(dev.name.clone(), (svd_rel.clone(), svd_bytes));
                }
            }

            family.variants.push(Chip {
                name: dev.name.clone(),
                part: None,
                svd: dev
                    .svd_rel
                    .as_ref()
                    .map(|p| p.to_string_lossy().replace('\\', "/")),
                documentation: HashMap::new(),
                package_variants: Vec::new(),
                cores,
                memory_map,
                flash_algorithms: chip_algo_names,
                rtt_scan_ranges: None,
                jtag: None,
                default_binary_format: None,
            });
        }

        family.variants.sort_by(|a, b| a.name.cmp(&b.name));
        let yaml_text = probe_rs_yaml_string(&family)?;
        let mut reg = Registry::from_builtin_families();
        reg.add_target_family_from_yaml(&yaml_text).map_err(|err| {
            pack_error(format!(
                "生成的 `{fam_name}` target YAML 未通过 probe-rs Registry 校验：{err:?}"
            ))
        })?;
        let yaml_file_name = format!("{}.yaml", sanitize_cache_component(&fam_name));
        built.push(BuiltFamily {
            family,
            yaml_text,
            yaml_file_name,
            svd_files,
        });
    }

    let _ = vendor;
    let _ = vendor;
    Ok((pack_name, vendor, version, built))
}

/// 导入 CMSIS-Pack（`.pack` 或解压目录）到本地缓存目录（原子替换，幂等覆盖同包同版本同 family 目录）。
pub fn import_pack(
    input: &Path,
    target_filter: Option<&str>,
    cache_root: Option<&Path>,
) -> Result<PackImportReport, ErrorInfo> {
    let cache_dir = resolve_target_cache_root(cache_root);
    let (pack_name, vendor, version, families) = build_families_from_pack(input, target_filter)?;

    fs::create_dir_all(&cache_dir).map_err(|err| {
        pack_error(format!(
            "无法创建缓存根目录 `{}`：{err}",
            cache_dir.display()
        ))
    })?;

    let pack_dir_name = format!(
        "{}-{}",
        sanitize_cache_component(&pack_name),
        sanitize_cache_component(&version)
    );
    let pack_root = cache_dir.join(&pack_dir_name);

    let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    let staging_root = cache_dir.join(format!(
        ".staging-{pack_dir_name}-{}-{seq}",
        std::process::id()
    ));
    if staging_root.exists() {
        let _ = fs::remove_dir_all(&staging_root);
    }
    fs::create_dir_all(&staging_root).map_err(|err| {
        pack_error(format!(
            "无法创建临时导入目录 `{}`：{err}",
            staging_root.display()
        ))
    })?;

    // 先在 staging 目录完整生成并校验，再逐个替换正式目录。
    let mut staged_entries: Vec<(PathBuf, PathBuf, CacheManifest, PackImportedFamily)> = Vec::new();
    for bf in &families {
        let clean_target = if let Some(flt) = target_filter.map(str::trim).filter(|s| !s.is_empty())
        {
            format!("-{}", sanitize_cache_component(flt))
        } else {
            String::new()
        };
        let fam_dir_name = format!(
            "{}{}",
            sanitize_cache_component(&bf.family.name),
            clean_target
        );
        let stage_dir = staging_root.join(&fam_dir_name);
        let final_dir = pack_root.join(&fam_dir_name);
        if let Err(err) = fs::create_dir_all(&stage_dir) {
            let _ = fs::remove_dir_all(&staging_root);
            return Err(pack_error(format!("创建临时子目录失败：{err}")));
        }

        let yaml_path = stage_dir.join(&bf.yaml_file_name);
        if let Err(err) = fs::write(&yaml_path, &bf.yaml_text) {
            let _ = fs::remove_dir_all(&staging_root);
            return Err(pack_error(format!("写入临时 target YAML 失败：{err}")));
        }

        let mut svd_rel_in_manifest = BTreeMap::new();
        let mut svd_paths_report = BTreeMap::new();
        let mut first_svd_rel: Option<String> = None;
        for (chip_name, (rel_src, bytes)) in &bf.svd_files {
            let clean_rel = rel_src
                .components()
                .filter(|c| {
                    !matches!(
                        c,
                        std::path::Component::ParentDir
                            | std::path::Component::RootDir
                            | std::path::Component::Prefix(_)
                    )
                })
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            let dest_rel = if clean_rel.is_empty() {
                format!("SVD/{}.svd", chip_name)
            } else {
                clean_rel
            };
            let svd_dest = stage_dir.join(dest_rel.replace('/', std::path::MAIN_SEPARATOR_STR));
            if let Some(parent) = svd_dest.parent() {
                if let Err(err) = fs::create_dir_all(parent) {
                    let _ = fs::remove_dir_all(&staging_root);
                    return Err(pack_error(format!("创建 SVD 缓存目录失败：{err}")));
                }
            }
            if let Err(err) = fs::write(&svd_dest, bytes) {
                let _ = fs::remove_dir_all(&staging_root);
                return Err(pack_error(format!("写入 SVD 缓存文件失败：{err}")));
            }
            let final_svd_path =
                final_dir.join(dest_rel.replace('/', std::path::MAIN_SEPARATOR_STR));
            svd_rel_in_manifest.insert(chip_name.clone(), dest_rel.clone());
            svd_paths_report.insert(chip_name.clone(), final_svd_path);
            if first_svd_rel.is_none() {
                first_svd_rel = Some(dest_rel);
            }
        }

        let manifest = CacheManifest {
            family: bf.family.name.clone(),
            chip_names: bf.family.variants.iter().map(|v| v.name.clone()).collect(),
            yaml_file: bf.yaml_file_name.clone(),
            svd_file: first_svd_rel.clone(),
            svd_files: svd_rel_in_manifest,
            pack_name: pack_name.clone(),
            vendor: vendor.clone(),
            version: version.clone(),
            flash_algorithms_count: bf.family.flash_algorithms.len(),
        };
        let manifest_json = serde_json::to_string_pretty(&manifest)
            .map_err(|err| pack_error(format!("序列化 manifest 失败：{err}")))?;
        if let Err(err) = fs::write(stage_dir.join("manifest.json"), manifest_json) {
            let _ = fs::remove_dir_all(&staging_root);
            return Err(pack_error(format!("写入 manifest.json 失败：{err}")));
        }

        let final_yaml_path = final_dir.join(&bf.yaml_file_name);
        let first_chip_svd = bf
            .family
            .variants
            .first()
            .and_then(|v| svd_paths_report.get(&v.name).cloned());
        let report_entry = PackImportedFamily {
            family: bf.family.name.clone(),
            chip_names: manifest.chip_names.clone(),
            yaml_path: final_yaml_path,
            svd_path: first_chip_svd.or_else(|| first_svd_rel.map(|r| final_dir.join(r))),
            svd_paths: svd_paths_report,
            flash_algorithms_count: bf.family.flash_algorithms.len(),
        };
        staged_entries.push((stage_dir, final_dir, manifest, report_entry));
    }

    // 原子替换到正式缓存位置：若目标目录已存在，先移到备份再 rename，失败则回滚。
    let mut committed: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    for (stage_dir, final_dir, _, _) in &staged_entries {
        if let Some(parent) = final_dir.parent() {
            if let Err(err) = fs::create_dir_all(parent) {
                for (done, backup) in committed.iter().rev() {
                    let _ = fs::remove_dir_all(done);
                    if let Some(b) = backup {
                        let _ = fs::rename(b, done);
                    }
                }
                let _ = fs::remove_dir_all(&staging_root);
                return Err(pack_error(format!("创建正式缓存目录失败：{err}")));
            }
        }
        let backup = if final_dir.exists() {
            let b = cache_dir.join(format!(
                ".backup-{}-{}",
                STAGING_SEQ.fetch_add(1, Ordering::Relaxed),
                std::process::id()
            ));
            if fs::rename(final_dir, &b).is_err() {
                None
            } else {
                Some(b)
            }
        } else {
            None
        };
        if let Err(err) = fs::rename(stage_dir, final_dir) {
            if let Some(b) = &backup {
                let _ = fs::rename(b, final_dir);
            }
            for (done, bpath) in committed.iter().rev() {
                let _ = fs::remove_dir_all(done);
                if let Some(b) = bpath {
                    let _ = fs::rename(b, done);
                }
            }
            let _ = fs::remove_dir_all(&staging_root);
            return Err(pack_error(format!(
                "原子替换缓存目录 `{}` 失败：{err}",
                final_dir.display()
            )));
        }
        committed.push((final_dir.clone(), backup));
    }
    for (_, backup) in &committed {
        if let Some(b) = backup {
            let _ = fs::remove_dir_all(b);
        }
    }
    let _ = fs::remove_dir_all(&staging_root);

    Ok(PackImportReport {
        imported: staged_entries.into_iter().map(|(_, _, _, r)| r).collect(),
        cache_dir,
    })
}

/// 列出缓存根目录下所有已导入 family 摘要。
pub fn list_imported_targets(cache_root: Option<&Path>) -> Result<PackListReport, ErrorInfo> {
    let cache_dir = resolve_target_cache_root(cache_root);
    let mut summaries = Vec::new();
    let Ok(pack_dirs) = fs::read_dir(&cache_dir) else {
        return Ok(PackListReport {
            cache_dir,
            families: summaries,
        });
    };
    let mut pack_paths: Vec<PathBuf> = pack_dirs
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && !is_hidden_staging_name(p))
        .collect();
    pack_paths.sort();

    for pack_path in pack_paths {
        let Ok(fam_dirs) = fs::read_dir(&pack_path) else {
            continue;
        };
        let mut fam_paths: Vec<PathBuf> = fam_dirs
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir() && !is_hidden_staging_name(p))
            .collect();
        fam_paths.sort();
        for fam_dir in fam_paths {
            let manifest_path = fam_dir.join("manifest.json");
            let Ok(text) = fs::read_to_string(&manifest_path) else {
                continue;
            };
            let Ok(manifest) = serde_json::from_str::<CacheManifest>(&text) else {
                continue;
            };
            let yaml_path = fam_dir.join(&manifest.yaml_file);
            if !yaml_path.is_file() {
                continue;
            }
            let svd_path = manifest
                .svd_file
                .as_ref()
                .map(|rel| fam_dir.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR)))
                .filter(|p| p.is_file());
            summaries.push(CachedTargetSummary {
                family: manifest.family,
                chip_names: manifest.chip_names,
                yaml_path,
                svd_path,
                pack_name: manifest.pack_name,
                vendor: manifest.vendor,
                pack_version: manifest.version.clone(),
                version: manifest.version,
                flash_algorithms_count: manifest.flash_algorithms_count,
            });
        }
    }

    Ok(PackListReport {
        cache_dir,
        families: summaries,
    })
}

fn is_hidden_staging_name(p: &Path) -> bool {
    p.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with('.'))
}

fn pattern_matches_part(pattern: &str, part: &str) -> bool {
    // 支持 probe-rs 常见的 `x` 通配（如 `GD32F30xVE` 不作为 part 名，主要处理变体列表）与精确匹配。
    let p: Vec<char> = pattern.to_ascii_lowercase().chars().collect();
    let n: Vec<char> = part.to_ascii_lowercase().chars().collect();
    p.len() == n.len()
        && p.iter()
            .zip(n.iter())
            .all(|(pc, nc)| *pc == *nc || *pc == 'x')
}

/// 检查候选芯片名（variant / package_variant）是否能无歧义匹配短型号 `part`。
///
/// 规则：
/// - `part` 长度至少 6 个字符（如 `N32G451VE` / `GD32F303`），避免过短前缀误配整个系列；
/// - `candidate` 必须以 `part` 为前缀（大小写不敏感），且剩余后缀属于封装/温度/包装尾缀
///   （由字母数字组成，但剩余段长度不超过 4，如 `L7` / `VE` 后的封装尾缀）。
pub(crate) fn chip_name_matches_short_part(candidate: &str, part_trim: &str) -> bool {
    let part_lower = part_trim.to_ascii_lowercase();
    if part_lower.chars().count() < 6 || part_trim.contains('x') || part_trim.contains('X') {
        return false;
    }
    let cand_lower = candidate.to_ascii_lowercase();
    let Some(rest) = cand_lower.strip_prefix(&part_lower) else {
        return false;
    };
    !rest.is_empty() && rest.chars().count() <= 4 && rest.chars().all(|c| c.is_ascii_alphanumeric())
}

/// 在缓存根目录中查找匹配 `part` 的已导入 YAML（优先精确芯片名或变体表匹配，排除手写泛化误配；
/// 第三遍支持 `N32G451VE` -> `N32G451VEL7` 这类无歧义短型号前缀匹配）。
pub fn find_cached_target_yaml(cache_root: &Path, part: &str) -> Option<CachedTargetHit> {
    let list = list_imported_targets(Some(cache_root)).ok()?;
    let part_trim = part.trim();
    if part_trim.is_empty() {
        return None;
    }
    // 第一遍：variant 名精确匹配（大小写不敏感）
    for entry in &list.families {
        if let Some(chip) = entry
            .chip_names
            .iter()
            .find(|c| c.eq_ignore_ascii_case(part_trim))
        {
            return Some(CachedTargetHit {
                yaml_path: entry.yaml_path.clone(),
                family: entry.family.clone(),
                chip_name: chip.clone(),
            });
        }
    }
    // 第二遍：解析 YAML 中的 package_variants 变体表匹配
    for entry in &list.families {
        if let Ok(text) = fs::read_to_string(&entry.yaml_path) {
            if let Ok(fam) = yaml_serde::from_str::<ChipFamily>(&text) {
                for v in &fam.variants {
                    if v.name.eq_ignore_ascii_case(part_trim)
                        || v.package_variants.iter().any(|pv| {
                            pv.eq_ignore_ascii_case(part_trim)
                                || pattern_matches_part(pv, part_trim)
                        })
                    {
                        return Some(CachedTargetHit {
                            yaml_path: entry.yaml_path.clone(),
                            family: entry.family.clone(),
                            chip_name: v.name.clone(),
                        });
                    }
                }
            }
        }
    }

    // 第三遍：无歧义短型号前缀匹配（收集全部候选后按规范化 variant 名去重，只有唯一命中才采用）
    let mut prefix_hits: Vec<(PathBuf, String, String)> = Vec::new();
    for entry in &list.families {
        let mut candidates: Vec<String> = entry.chip_names.clone();
        if let Ok(text) = fs::read_to_string(&entry.yaml_path) {
            if let Ok(fam) = yaml_serde::from_str::<ChipFamily>(&text) {
                for v in &fam.variants {
                    candidates.push(v.name.clone());
                    candidates.extend(v.package_variants.iter().cloned());
                }
            }
        }
        for cand in candidates {
            if chip_name_matches_short_part(&cand, part_trim) {
                // 命中候选后归属到具体的规范 variant 名（优先候选本身是 variant 名）
                let mut variant_name = cand.clone();
                if let Ok(text) = fs::read_to_string(&entry.yaml_path) {
                    if let Ok(fam) = yaml_serde::from_str::<ChipFamily>(&text) {
                        if let Some(owner) = fam.variants.iter().find(|v| {
                            v.name.eq_ignore_ascii_case(&cand)
                                || v.package_variants
                                    .iter()
                                    .any(|pv| pv.eq_ignore_ascii_case(&cand))
                        }) {
                            variant_name = owner.name.clone();
                        }
                    }
                }
                if !prefix_hits.iter().any(|(p, _, vn)| {
                    p == &entry.yaml_path && vn.eq_ignore_ascii_case(&variant_name)
                }) {
                    prefix_hits.push((entry.yaml_path.clone(), entry.family.clone(), variant_name));
                }
            }
        }
    }
    if prefix_hits.len() == 1 {
        let (yaml_path, family, chip_name) = prefix_hits.remove(0);
        return Some(CachedTargetHit {
            yaml_path,
            family,
            chip_name,
        });
    }
    None
}

/// 解析 target 的完整信息（含内置 family 是否有非空 flash_algorithms 检查），供 `probers.rs` 复用。
pub fn builtin_target_has_flash(registry: &Registry, part: &str) -> bool {
    registry
        .get_target_by_name(part)
        .map(|t| !t.flash_algorithms.is_empty())
        .unwrap_or(false)
}

pub fn target_chip_names_from_yaml(yaml_text: &str) -> Vec<String> {
    yaml_serde::from_str::<ChipFamily>(yaml_text)
        .map(|f| f.variants.into_iter().map(|v| v.name).collect())
        .unwrap_or_default()
}

/// 辅助：确认 `Target` 的 `flash_algorithms` 非空（消除未使用 import 警告并供外部调用）。
pub fn target_has_flash_algorithms(target: &Target) -> bool {
    !target.flash_algorithms.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn real_pack_dir() -> PathBuf {
        PathBuf::from(r"D:\Documents\Workspaces\EmPilot\assets\packs\GD32F30x_DFP-2.2.1")
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ep-pack-test-{tag}-{}-{}",
            std::process::id(),
            STAGING_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    fn zip_pack_from_dir(src_dir: &Path, zip_path: &Path) {
        let file = fs::File::create(zip_path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for rel in [
            "GigaDevice.GD32F30x_DFP.pdsc",
            "Flash/GD32F30x_HD.FLM",
            "Flash/GD32F30x_CL.FLM",
            "Flash/GD32F30x_XD.FLM",
            "SVD/GD32F30x_HD.svd",
        ] {
            writer.start_file(rel, options).unwrap();
            let bytes = fs::read(src_dir.join(rel)).unwrap();
            writer.write_all(&bytes).unwrap();
        }
        writer.finish().unwrap();
    }

    #[test]
    fn flm_real_hd_parses_expected_page_size_sectors_and_thumb_offsets() {
        let dir = real_pack_dir();
        if !dir.is_dir() {
            return;
        }
        let flm = fs::read(dir.join("Flash/GD32F30x_HD.FLM")).unwrap();
        let algo = flash_algorithm_from_flm(&flm, "gd32f30x_hd", true, None).unwrap();
        assert_eq!(algo.flash_properties.page_size, 0x400);
        assert_eq!(algo.flash_properties.address_range.start, 0x0800_0000);
        assert_eq!(
            algo.flash_properties.address_range.end - algo.flash_properties.address_range.start,
            0x0008_0000
        );
        assert_eq!(algo.flash_properties.erased_byte_value, 0xFF);
        assert_eq!(algo.flash_properties.program_page_timeout, 100);
        assert_eq!(algo.flash_properties.erase_sector_timeout, 3000);
        assert_eq!(algo.flash_properties.sectors.len(), 1);
        assert_eq!(algo.flash_properties.sectors[0].address, 0);
        assert_eq!(algo.flash_properties.sectors[0].size, 0x800);
        assert_eq!(algo.pc_init, Some(0x1));
        assert_eq!(algo.pc_erase_all, Some(0x43));
        assert_eq!(algo.pc_erase_sector, 0x71);
        assert_eq!(algo.pc_program_page, 0xa1);
        assert_eq!(algo.data_section_offset, 0xfc);
        assert_eq!(algo.instructions.len(), 0x104);
    }

    #[test]
    fn directory_and_zip_pack_import_roundtrip_and_auto_lookup() {
        let src = real_pack_dir();
        if !src.is_dir() {
            return;
        }
        let work = temp_dir("roundtrip");
        let cache = work.join("cache");
        let zip_path = work.join("GigaDevice.GD32F30x_DFP-2.2.1.pack");
        zip_pack_from_dir(&src, &zip_path);

        let r1 = import_pack(&src, Some("GD32F303VE"), Some(&cache)).unwrap();
        assert_eq!(r1.imported.len(), 1);
        let entry = &r1.imported[0];
        assert_eq!(entry.family, "GD32F30x Series");
        assert!(entry.chip_names.contains(&"GD32F303VE".to_owned()));
        assert_eq!(entry.flash_algorithms_count, 1);
        let svd_path = entry.svd_path.as_ref().expect("svd cached");
        assert!(svd_path.is_file(), "svd exists at {}", svd_path.display());

        let yaml_text = fs::read_to_string(&entry.yaml_path).unwrap();
        let mut reg = Registry::from_builtin_families();
        reg.add_target_family_from_yaml(&yaml_text).unwrap();
        let target = reg.get_target_by_name("GD32F303VE").unwrap();
        assert_eq!(target.flash_algorithms.len(), 1);
        assert_eq!(target.flash_algorithms[0].flash_properties.page_size, 0x400);
        assert!(target.flash_algorithms[0].pc_init.is_some());
        assert_ne!(target.flash_algorithms[0].pc_program_page, 0);

        // `.pack` zip 导入（幂等覆盖同版本目录，cache 目录数不增加）
        let r2 = import_pack(&zip_path, Some("GD32F303VE"), Some(&cache)).unwrap();
        assert_eq!(r2.imported[0].yaml_path, entry.yaml_path);
        let pack_entries = fs::read_dir(cache.join("GD32F30x_DFP-2.2.1"))
            .unwrap()
            .count();
        assert_eq!(pack_entries, 1);

        let listed = list_imported_targets(Some(&cache)).unwrap();
        assert_eq!(listed.families.len(), 1);
        assert_eq!(listed.families[0].version, "2.2.1");
        assert_eq!(listed.families[0].pack_name, "GD32F30x_DFP");

        let hit = find_cached_target_yaml(&cache, "gd32f303ve").unwrap();
        assert_eq!(hit.yaml_path, entry.yaml_path);
        assert!(find_cached_target_yaml(&cache, "STM32F407VG").is_none());
        // 短型号前缀匹配：比 GD32F303VE 更短但 >=6 字符的型号片段在无歧义时命中
        assert_eq!(
            find_cached_target_yaml(&cache, "GD32F303").map(|h| h.chip_name),
            Some("GD32F303VE".to_owned())
        );
        assert!(find_cached_target_yaml(&cache, "GD32").is_none());

        // 未匹配 target 返回 TARGET_NOT_SUPPORTED 且不写半成品目录
        let cache2 = work.join("cache2");
        let err = import_pack(&zip_path, Some("GD32F999ZZ"), Some(&cache2)).unwrap_err();
        assert_eq!(err.code, codes::TARGET_NOT_SUPPORTED);
        assert_eq!(fs::read_dir(&cache2).map(|d| d.count()).unwrap_or(0), 0);

        let _ = fs::remove_dir_all(&work);
    }

    fn write_synthetic_cache_family(
        cache: &Path,
        dir_name: &str,
        family_name: &str,
        variant_names: &[&str],
    ) {
        let fam_dir = cache
            .join(format!("SyntheticPack-{dir_name}"))
            .join(family_name.replace(' ', "_"));
        fs::create_dir_all(&fam_dir).unwrap();
        let mut fam = ChipFamily {
            name: family_name.to_owned(),
            manufacturer: None,
            chip_detection: Vec::new(),
            generated_from_pack: false,
            pack_file_release: None,
            variants: Vec::new(),
            flash_algorithms: Vec::new(),
            source: TargetDescriptionSource::External,
        };
        fam.variants = variant_names
            .iter()
            .map(|name| Chip {
                name: (*name).to_owned(),
                part: None,
                svd: None,
                documentation: HashMap::new(),
                package_variants: Vec::new(),
                cores: vec![Core {
                    name: "main".to_owned(),
                    core_type: CoreType::Armv7em,
                    core_access_options: CoreAccessOptions::Arm(ArmCoreAccessOptions::default()),
                }],
                memory_map: Vec::new(),
                flash_algorithms: Vec::new(),
                rtt_scan_ranges: None,
                jtag: None,
                default_binary_format: None,
            })
            .collect();
        let yaml_text = yaml_serde::to_string(&fam).unwrap();
        fs::write(fam_dir.join("target.yaml"), yaml_text).unwrap();
        let manifest = serde_json::json!({
            "family": family_name,
            "chip_names": variant_names,
            "yaml_file": "target.yaml",
            "pack_name": "SyntheticPack",
            "vendor": "Test",
            "version": "1.0.0",
            "flash_algorithms_count": 0
        });
        fs::write(
            fam_dir.join("manifest.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn short_part_prefix_matching_unique_and_ambiguous() {
        let cache = temp_dir("short-prefix");
        write_synthetic_cache_family(&cache, "1", "N32G45x Series", &["N32G451VEL7"]);

        // Exact variant still hits
        let exact = find_cached_target_yaml(&cache, "n32g451vel7").unwrap();
        assert_eq!(exact.chip_name, "N32G451VEL7");
        // Short part N32G451VE uniquely matches N32G451VEL7
        let short = find_cached_target_yaml(&cache, "N32G451VE").unwrap();
        assert_eq!(short.chip_name, "N32G451VEL7");
        assert_eq!(short.family, "N32G45x Series");
        // Too-short fragment (<6 chars) is rejected
        assert!(find_cached_target_yaml(&cache, "N32G45").is_none());

        // Add ambiguous sibling with the same N32G451VE prefix -> must refuse prefix match
        write_synthetic_cache_family(&cache, "2", "OtherPack", &["N32G451VEB6"]);
        assert!(find_cached_target_yaml(&cache, "N32G451VE").is_none());
        // Full exact name still resolves uniquely even with ambiguous prefix
        assert_eq!(
            find_cached_target_yaml(&cache, "N32G451VEL7").map(|h| h.chip_name),
            Some("N32G451VEL7".to_owned())
        );

        let _ = fs::remove_dir_all(&cache);
    }
}
