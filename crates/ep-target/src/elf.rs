//! ELF/DWARF symbol, source-location, variable, CFI unwind and firmware
//! consistency layer.
//!
//! This crate depends only on `ep-core` and pure parser crates (`object`,
//! `gimli`, `sha2`); all target memory access goes through injected closures so
//! no hardware access happens here.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ep_core::{codes, CoreRegisters, ErrorInfo};
use gimli::{Reader as _, RunTimeEndian, UnwindSection};
use object::{Object, ObjectSection, ObjectSegment, ObjectSymbol};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Maximum ELF file size accepted by the loader (128 MiB).
pub const MAX_ELF_BYTES: u64 = 128 * 1024 * 1024;
/// Default variable expansion depth.
pub const DEFAULT_VAR_DEPTH: u8 = 3;
/// Maximum variable expansion depth.
pub const MAX_VAR_DEPTH: u8 = 5;
/// Maximum stack frames produced by CFI unwinding.
pub const MAX_STACK_FRAMES: usize = 32;
/// Maximum array elements previewed when formatting a variable.
pub const MAX_ARRAY_PREVIEW: usize = 16;
/// Flash comparison chunk size (1 KiB).
pub const FLASH_COMPARE_CHUNK: usize = 1024;

type Reader = gimli::EndianArcSlice<RunTimeEndian>;

/// Kind of a symbol resolved from an ELF image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    Function,
    Variable,
    Label,
    Unknown,
}

/// A symbol resolved through ELF symtab/DWARF.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Symbol {
    pub name: String,
    pub address: u32,
    pub size: u64,
    pub kind: SymbolKind,
}

/// Inline call frame entry from DWARF `DW_TAG_inlined_subroutine`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlineFrame {
    pub function: Option<String>,
    pub file: String,
    pub basename: String,
    pub line: u32,
    pub column: Option<u32>,
}

/// Mapping from a code address to a source location.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceLocation {
    pub file: String,
    pub line: u32,
    pub column: Option<u32>,
    #[serde(default)]
    pub basename: String,
    #[serde(default)]
    pub function: Option<String>,
    #[serde(default)]
    pub inline_frames: Vec<InlineFrame>,
}

/// Result of resolving an instruction address to symbol + source location.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressResolution {
    pub address: u32,
    pub function: Option<String>,
    pub symbol: Option<Symbol>,
    pub symbol_offset: u32,
    pub location: Option<SourceLocation>,
    pub line_info_available: bool,
    pub warnings: Vec<String>,
}

/// Identity of an ELF image used for freshness checks against the flashed binary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElfImageInfo {
    pub path: PathBuf,
    pub build_id: Option<String>,
    pub sha256: Option<String>,
    pub generated_at: Option<String>,
}

/// A flash-resident loadable segment extracted from the ELF image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElfFlashSegment {
    pub address: u32,
    pub data: Vec<u8>,
}

/// First mismatch found while comparing ELF loadable bytes with target flash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirstMismatch {
    pub address: u32,
    pub expected_hex: String,
    pub actual_hex: String,
}

/// Result of comparing ELF PT_LOAD segments with target flash contents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElfMatchReport {
    pub elf_matches_target: bool,
    pub compared_bytes: u64,
    pub mismatches_count: u64,
    pub first_mismatch: Option<FirstMismatch>,
    pub warnings: Vec<String>,
}

/// Query port over a loaded ELF/DWARF image.
pub trait ElfSymbolSource: Send + Sync {
    fn image_info(&self) -> &ElfImageInfo;

    /// Resolve a symbol by name (function or variable).
    fn find_symbol(&self, name: &str) -> Result<Option<Symbol>, ErrorInfo>;

    /// Resolve an instruction address to a source file/line.
    fn address_to_location(&self, address: u32) -> Result<Option<SourceLocation>, ErrorInfo>;
}

/// Loader port for ELF images.
pub trait ElfLoader: Send + Sync {
    fn load(&self, path: &Path) -> Result<Box<dyn ElfSymbolSource>, ErrorInfo>;

    /// Freshness check between an ELF file and the firmware hash captured for a session.
    fn matches_flashed_image(
        &self,
        path: &Path,
        session_id: &ep_core::SessionId,
        flashed_sha256: &str,
    ) -> Result<bool, ErrorInfo>;
}

/// Default loader backed by `object` + `gimli`.
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultElfLoader;

impl ElfLoader for DefaultElfLoader {
    fn load(&self, path: &Path) -> Result<Box<dyn ElfSymbolSource>, ErrorInfo> {
        Ok(Box::new(load_elf_file(path)?))
    }

    fn matches_flashed_image(
        &self,
        path: &Path,
        _session_id: &ep_core::SessionId,
        flashed_sha256: &str,
    ) -> Result<bool, ErrorInfo> {
        let loaded = load_elf_file(path)?;
        Ok(loaded
            .info
            .sha256
            .as_deref()
            .is_some_and(|sha| sha.eq_ignore_ascii_case(flashed_sha256)))
    }
}

fn sanitize_debug_frame(data: &[u8]) -> Vec<u8> {
    // ARMCC (Keil MDK / ARM Compiler 5 & 6 bare-metal) emits a non-standard
    // `armcc+` CIE augmentation string with no augmentation payload. gimli
    // rejects any augmentation that does not start with `z`. Rewrite such CIEs
    // in place: turn the augmentation into an empty string and shift the
    // remaining CIE body left, padding the record tail with DW_CFA_nop (0x00).
    // Record lengths and offsets stay identical so FDE CIE pointers remain valid.
    let mut out = data.to_vec();
    let mut pos = 0usize;
    while pos + 4 <= out.len() {
        let len = u32::from_le_bytes([out[pos], out[pos + 1], out[pos + 2], out[pos + 3]]) as usize;
        if len == 0 {
            break;
        }
        let Some(end) = pos.checked_add(4).and_then(|p| p.checked_add(len)) else {
            break;
        };
        if end > out.len() {
            break;
        }
        // CIE records have id 0xffff_ffff; FDE records reference a CIE offset.
        if len >= 8 && out[pos + 4..pos + 8] == [0xFF, 0xFF, 0xFF, 0xFF] {
            let mut p = pos + 8;
            if p < end {
                p += 1; // CIE version byte
                let start = p;
                while p < end && out[p] != 0 {
                    p += 1;
                }
                if p < end {
                    let aug_len = p - start;
                    let supported = aug_len == 0 || out[start] == b'z';
                    if !supported {
                        let after = p + 1;
                        let rest = end - after;
                        out.copy_within(after..end, start + 1);
                        out[start] = 0;
                        for byte in &mut out[start + 1 + rest..end] {
                            *byte = 0;
                        }
                    }
                }
            }
        }
        pos = end;
    }
    out
}

struct DwarfData {
    dwarf: gimli::Dwarf<Reader>,
    bases: gimli::BaseAddresses,
    debug_frame: gimli::DebugFrame<Reader>,
    eh_frame: Option<gimli::EhFrame<Reader>>,
    has_debug_line: bool,
    has_debug_info: bool,
}

/// Loaded ELF image with symbols, DWARF data, flash segments and SHA-256.
pub struct LoadedElf {
    info: ElfImageInfo,
    symbols: Vec<Symbol>,
    elf_flags: u32,
    pt_load_segments: Vec<(u32, u32, u32)>,
    /// Map lowercase/name -> index into `symbols` (prefers global defs).
    symbol_by_name: HashMap<String, usize>,
    /// Indices sorted by address for nearest-symbol lookup.
    symbols_by_address: Vec<usize>,
    dwarf: Option<DwarfData>,
    flash_segments: Vec<ElfFlashSegment>,
}

impl std::fmt::Debug for LoadedElf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedElf")
            .field("path", &self.info.path)
            .field("symbols", &self.symbols.len())
            .field("flash_segments", &self.flash_segments.len())
            .finish()
    }
}

impl ElfSymbolSource for LoadedElf {
    fn image_info(&self) -> &ElfImageInfo {
        &self.info
    }

    fn find_symbol(&self, name: &str) -> Result<Option<Symbol>, ErrorInfo> {
        Ok(self.find_symbol(name).cloned())
    }

    fn address_to_location(&self, address: u32) -> Result<Option<SourceLocation>, ErrorInfo> {
        Ok(self.resolve_address(address).location)
    }
}

/// Validate path, size and extension, then load an ELF/AXF/OUT file.
/// Extract loadable Flash byte ranges from an ELF file.
///
/// For ARM embedded ELF images where `p_paddr` differs from `p_vaddr` (e.g.
/// flash-to-RAM data copy sections), `p_paddr` is preferred when non-zero.
/// Returns `(file_name_or_path, ranges)` where each range is `(start, byte_len)`
/// of bytes that will actually be programmed into Flash. Returns an empty vec
/// when ELF has no loadable PT_LOAD data segments.
pub fn elf_flash_load_ranges(file_path: &str, data: &[u8]) -> Result<Vec<(u32, usize)>, ErrorInfo> {
    use object::read::elf::ProgramHeader as _;
    let file = object::File::parse(data).map_err(|err| {
        ErrorInfo::invalid_firmware(
            format!("ELF 固件解析失败（`{file_path}`）：{err}"),
            "确认 --file 指向完整未损坏的 ELF/AXF 文件，或改用 .bin / .hex",
        )
    })?;
    let mut ranges = Vec::new();
    match &file {
        object::File::Elf32(f) => {
            let endian = f.endianness();
            for seg in f.segments() {
                let ph = seg.elf_program_header();
                if ph.p_type(endian) != object::elf::PT_LOAD {
                    continue;
                }
                let bytes = seg.data().map_err(|err| {
                    ErrorInfo::invalid_firmware(
                        format!("读取 ELF 段数据失败（`{file_path}`）：{err}"),
                        "重新编译固件生成完整 ELF 文件",
                    )
                })?;
                let filesz = u64::from(ph.p_filesz(endian));
                if bytes.is_empty() || filesz == 0 {
                    continue;
                }
                let paddr = u64::from(ph.p_paddr(endian));
                let vaddr = u64::from(ph.p_vaddr(endian));
                let raw_addr = if paddr != 0 { paddr } else { vaddr };
                let addr = u32::try_from(raw_addr).map_err(|_| {
                    ErrorInfo::flash_range_invalid(
                        0xFFFF_FFFF,
                        bytes.len() as u64,
                        "ELF PT_LOAD 地址超出 32 位范围",
                    )
                })?;
                ranges.push((addr, bytes.len()));
            }
        }
        object::File::Elf64(f) => {
            let endian = f.endianness();
            for seg in f.segments() {
                let ph = seg.elf_program_header();
                if ph.p_type(endian) != object::elf::PT_LOAD {
                    continue;
                }
                let bytes = seg.data().map_err(|err| {
                    ErrorInfo::invalid_firmware(
                        format!("读取 ELF 段数据失败（`{file_path}`）：{err}"),
                        "重新编译固件生成完整 ELF 文件",
                    )
                })?;
                let filesz: u64 = ph.p_filesz(endian);
                if bytes.is_empty() || filesz == 0 {
                    continue;
                }
                let paddr: u64 = ph.p_paddr(endian);
                let vaddr: u64 = ph.p_vaddr(endian);
                let raw_addr = if paddr != 0 { paddr } else { vaddr };
                let addr = u32::try_from(raw_addr).map_err(|_| {
                    ErrorInfo::flash_range_invalid(
                        0xFFFF_FFFF,
                        bytes.len() as u64,
                        "ELF PT_LOAD 地址超出 32 位范围",
                    )
                })?;
                ranges.push((addr, bytes.len()));
            }
        }
        _ => {
            for segment in file.segments() {
                let bytes = segment.data().unwrap_or(&[]);
                if !bytes.is_empty() {
                    if let Ok(addr) = u32::try_from(segment.address()) {
                        ranges.push((addr, bytes.len()));
                    }
                }
            }
        }
    }
    Ok(ranges)
}

pub fn load_elf_file(path: &Path) -> Result<LoadedElf, ErrorInfo> {
    let canonical = fs::canonicalize(path).map_err(|err| {
        ErrorInfo::invalid_firmware(
            format!("无法访问固件文件 `{}`：{err}", path.display()),
            "检查 --elf 路径是否为存在的普通文件（支持 .elf / .axf / .out）",
        )
    })?;
    let metadata = fs::metadata(&canonical).map_err(|err| {
        ErrorInfo::invalid_firmware(
            format!("无法读取固件文件元数据 `{}`：{err}", canonical.display()),
            "检查文件权限与 --elf 路径",
        )
    })?;
    if !metadata.is_file() {
        return Err(ErrorInfo::invalid_firmware(
            format!("`{}` 不是普通文件", canonical.display()),
            "传入 .elf / .axf / .out 固件文件路径",
        ));
    }
    if metadata.len() > MAX_ELF_BYTES {
        return Err(ErrorInfo::invalid_firmware(
            format!(
                "固件文件过大：`{}` 为 {} 字节（上限 {} 字节 / 128MB）",
                canonical.display(),
                metadata.len(),
                MAX_ELF_BYTES
            ),
            "传入合理的 ELF/AXF 文件；不要在调试会话中加载原始磁盘镜像",
        ));
    }
    let ext_ok = canonical
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            let lower = ext.to_ascii_lowercase();
            matches!(lower.as_str(), "elf" | "axf" | "out")
        });
    if !ext_ok {
        return Err(ErrorInfo::invalid_firmware(
            format!(
                "不支持的固件扩展名：`{}`（仅允许 .elf / .axf / .out）",
                canonical.display()
            ),
            "使用 --elf 指定 Keil .axf、GCC .elf 或 .out 文件",
        ));
    }
    let bytes = fs::read(&canonical).map_err(|err| {
        ErrorInfo::invalid_firmware(
            format!("读取固件文件 `{}` 失败：{err}", canonical.display()),
            "检查文件权限与磁盘状态",
        )
    })?;
    parse_elf_bytes(bytes, canonical)
}

/// Parse ELF bytes (used by tests for truncation/corruption robustness).
pub fn parse_elf_bytes(bytes: Vec<u8>, path: PathBuf) -> Result<LoadedElf, ErrorInfo> {
    let file = object::File::parse(&*bytes).map_err(|err| {
        ErrorInfo::invalid_firmware(
            format!("ELF 解析失败（`{}`）：{err}", path.display()),
            "确认文件是未损坏的 ARM ELF/AXF；可尝试重新编译生成",
        )
    })?;
    if file.format() != object::BinaryFormat::Elf {
        return Err(ErrorInfo::invalid_firmware(
            format!("`{}` 不是 ELF 格式文件", path.display()),
            "使用 --elf 指定 .elf / .axf / .out 文件",
        ));
    }

    let sha256 = {
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        format!("{:x}", hasher.finalize())
    };
    let build_id = file.build_id().ok().flatten().map(|bytes| {
        let mut out = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{byte:02x}");
        }
        out
    });

    let info = ElfImageInfo {
        path,
        build_id,
        sha256: Some(sha256),
        generated_at: None,
    };

    // Collect symbols from .symtab and .dynsym.
    let mut symbols = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for sym in file.symbols().chain(file.dynamic_symbols()) {
        let Ok(name) = sym.name() else { continue };
        let name = name.trim();
        if name.is_empty() || name.starts_with('$') {
            continue;
        }
        let address = match u32::try_from(sym.address()) {
            Ok(addr) => addr,
            Err(_) => continue,
        };
        let kind = match sym.kind() {
            object::SymbolKind::Text => SymbolKind::Function,
            object::SymbolKind::Data => SymbolKind::Variable,
            object::SymbolKind::Label => SymbolKind::Label,
            _ => {
                if sym.is_definition() {
                    SymbolKind::Unknown
                } else {
                    continue;
                }
            }
        };
        if !sym.is_definition() && address == 0 {
            continue;
        }
        if !seen.insert((name.to_owned(), address, kind as u8)) {
            continue;
        }
        symbols.push(Symbol {
            name: name.to_owned(),
            address,
            size: sym.size(),
            kind,
        });
    }

    let mut symbol_by_name: HashMap<String, usize> = HashMap::new();
    for (idx, sym) in symbols.iter().enumerate() {
        // Prefer functions/variables over unknown/label symbols with the same name.
        let replace = match symbol_by_name.get(&sym.name) {
            None => true,
            Some(&existing) => {
                let old = &symbols[existing];
                kind_priority(sym.kind) > kind_priority(old.kind)
            }
        };
        if replace {
            symbol_by_name.insert(sym.name.clone(), idx);
        }
    }
    let mut symbols_by_address: Vec<usize> = (0..symbols.len()).collect();
    symbols_by_address.sort_by_key(|&idx| (symbols[idx].address, idx));

    // Flash-resident loadable segments.
    let mut flash_segments = Vec::new();
    for segment in file.segments() {
        let Ok(address) = u32::try_from(segment.address()) else {
            continue;
        };
        let Ok(data) = segment.data() else {
            continue;
        };
        if data.is_empty() {
            continue;
        }
        flash_segments.push(ElfFlashSegment {
            address,
            data: data.to_vec(),
        });
    }

    // Load DWARF sections.
    let endian = if file.is_little_endian() {
        RunTimeEndian::Little
    } else {
        RunTimeEndian::Big
    };
    let text_address = file
        .section_by_name(".text")
        .map(|s| s.address())
        .or_else(|| {
            file.sections()
                .find(|s| s.kind() == object::SectionKind::Text)
                .map(|s| s.address())
        })
        .unwrap_or(0);

    let has_debug_line = file
        .section_by_name(".debug_line")
        .is_some_and(|s| s.size() > 0);
    let has_debug_info = file
        .section_by_name(".debug_info")
        .is_some_and(|s| s.size() > 0);
    let has_debug_frame = file
        .section_by_name(".debug_frame")
        .is_some_and(|s| s.size() > 0);
    let eh_frame_section = file.section_by_name(".eh_frame").and_then(|s| {
        let addr = s.address();
        s.data().ok().map(|data| (addr, data.to_vec()))
    });

    let load_section = |id: gimli::SectionId| -> Result<Reader, gimli::Error> {
        let data = file
            .section_by_name(id.name())
            .and_then(|section| section.data().ok())
            .unwrap_or(&[]);
        Ok(gimli::EndianArcSlice::new(Arc::from(data), endian))
    };
    let dwarf = gimli::Dwarf::load(&load_section).map_err(|err| {
        ErrorInfo::dwarf_parse_error(
            format!("DWARF 节解析失败（`{}`）：{err}", info.path.display()),
            "使用 -g 重新编译固件，或确认 ELF 未损坏",
        )
    })?;

    let debug_frame_data = file
        .section_by_name(".debug_frame")
        .and_then(|s| s.data().ok())
        .unwrap_or(&[]);
    let debug_frame_data = sanitize_debug_frame(debug_frame_data);
    let mut debug_frame = gimli::DebugFrame::from(gimli::EndianArcSlice::new(
        Arc::from(debug_frame_data),
        endian,
    ));
    // CIE versions < 4 read addresses using the section's address size, which
    // otherwise defaults to the host word size (8 on 64-bit hosts).
    let elf_address_size: u8 = if file.is_64() { 8 } else { 4 };
    debug_frame.set_address_size(elf_address_size);
    let mut bases = gimli::BaseAddresses::default().set_text(text_address);
    let eh_frame = if let Some((addr, data)) = eh_frame_section {
        bases = bases.set_eh_frame(addr);
        let mut eh = gimli::EhFrame::from(gimli::EndianArcSlice::new(Arc::from(data), endian));
        eh.set_address_size(elf_address_size);
        Some(eh)
    } else {
        None
    };

    let dwarf_data = if has_debug_info || has_debug_line || has_debug_frame || eh_frame.is_some() {
        Some(DwarfData {
            dwarf,
            bases,
            debug_frame,
            eh_frame,
            has_debug_line,
            has_debug_info,
        })
    } else {
        None
    };

    let elf_flags = match &file {
        object::File::Elf32(f) => {
            use object::read::elf::FileHeader as _;
            f.elf_header().e_flags(f.endianness())
        }
        object::File::Elf64(f) => {
            use object::read::elf::FileHeader as _;
            f.elf_header().e_flags(f.endianness())
        }
        _ => 0,
    };

    let mut pt_load_segments: Vec<(u32, u32, u32)> = Vec::new();
    if let object::File::Elf32(f) = &file {
        use object::read::elf::ProgramHeader as _;
        let endian = f.endianness();
        for seg in f.segments() {
            let ph = seg.elf_program_header();
            if ph.p_type(endian) == object::elf::PT_LOAD {
                let addr = ph.p_vaddr(endian);
                let memsz = ph.p_memsz(endian);
                if memsz > 0 {
                    pt_load_segments.push((addr, memsz, ph.p_flags(endian)));
                }
            }
        }
    }

    Ok(LoadedElf {
        info,
        symbols,
        elf_flags,
        pt_load_segments,
        symbol_by_name,
        symbols_by_address,
        dwarf: dwarf_data,
        flash_segments,
    })
}

fn kind_priority(kind: SymbolKind) -> u8 {
    match kind {
        SymbolKind::Function => 3,
        SymbolKind::Variable => 3,
        SymbolKind::Label => 1,
        SymbolKind::Unknown => 0,
    }
}

impl LoadedElf {
    pub fn image_info(&self) -> &ElfImageInfo {
        &self.info
    }

    pub fn symbols(&self) -> &[Symbol] {
        &self.symbols
    }

    pub fn flash_segments(&self) -> &[ElfFlashSegment] {
        &self.flash_segments
    }

    pub fn has_debug_line(&self) -> bool {
        self.dwarf.as_ref().is_some_and(|d| d.has_debug_line)
    }

    /// True when `address` (Thumb bit ignored) falls inside a loadable segment
    /// or within a known `Function` symbol from `.symtab`/`.dynsym`.
    pub fn contains_code_address(&self, address: u32) -> bool {
        let pc = address & !1;
        for seg in &self.flash_segments {
            let start = u64::from(seg.address) & !1;
            let end = start + seg.data.len() as u64;
            if u64::from(pc) >= start && u64::from(pc) < end {
                return true;
            }
        }
        self.symbols.iter().any(|sym| {
            if sym.kind != SymbolKind::Function {
                return false;
            }
            let base = u64::from(sym.address & !1);
            let size = sym.size.max(2);
            u64::from(pc) >= base && u64::from(pc) < base + size
        })
    }

    /// Look up a symbol by exact name.
    pub fn find_symbol(&self, name: &str) -> Option<&Symbol> {
        if let Some(&idx) = self.symbol_by_name.get(name) {
            return self.symbols.get(idx);
        }
        // Allow querying with or without a leading underscore.
        if let Some(stripped) = name.strip_prefix('_') {
            if let Some(&idx) = self.symbol_by_name.get(stripped) {
                return self.symbols.get(idx);
            }
        }
        None
    }

    /// Resolve DWARF byte offsets for the first matching struct/typedef in `candidate_names`.
    pub fn struct_layout(&self, candidate_names: &[&str]) -> Option<DwarfStructLayout> {
        let dw = self.dwarf.as_ref().filter(|d| d.has_debug_info)?;
        resolve_dwarf_struct_layout(&dw.dwarf, candidate_names)
    }

    /// Resolve nested member offset path (e.g. `xListEnd.pxNext`) from DWARF types.
    pub fn struct_member_offset(&self, candidate_names: &[&str], member_path: &str) -> Option<u32> {
        let dw = self.dwarf.as_ref().filter(|d| d.has_debug_info)?;
        resolve_dwarf_member_path_offset(&dw.dwarf, candidate_names, member_path)
    }

    /// Resolve enum constant value (e.g. `RT_Object_Info_Thread`) from DWARF enumerators.
    pub fn enum_variant_value(&self, enum_name: &str, variant_name: &str) -> Option<i64> {
        let dw = self.dwarf.as_ref().filter(|d| d.has_debug_info)?;
        resolve_dwarf_enum_variant(&dw.dwarf, enum_name, variant_name)
    }

    /// Resolve a struct member's type shape (DW_TAG of unqualified type + inline array byte length).
    pub fn struct_member_type_shape(
        &self,
        candidate_names: &[&str],
        member_path: &str,
    ) -> Option<(gimli::DwTag, Option<u32>)> {
        let dw = self.dwarf.as_ref().filter(|d| d.has_debug_info)?;
        resolve_dwarf_member_type_shape(&dw.dwarf, candidate_names, member_path)
    }

    /// ELF `e_flags` value from the ELF header (0 if unavailable).
    pub fn elf_flags(&self) -> u32 {
        self.elf_flags
    }

    /// Return raw `PT_LOAD` program header segments (`(addr, mem_size, flags)`).
    /// Used for core-dump segment planning (RAM vs Flash `PT_LOAD` selection).
    pub fn pt_load_segments(&self) -> Vec<(u32, u32, u32)> {
        self.pt_load_segments.clone()
    }

    /// Find the nearest preceding symbol (optionally restricted to functions).
    pub fn nearest_symbol(&self, address: u32, functions_only: bool) -> Option<(&Symbol, u32)> {
        // Thumb function symbols in ARM ELF carry bit0=1 in st_value; instruction
        // addresses are always even, so normalize before comparing.
        let sym_address = |sym: &Symbol| -> u32 {
            if sym.kind == SymbolKind::Function {
                sym.address & !1
            } else {
                sym.address
            }
        };
        let mut best: Option<&Symbol> = None;
        // First check exact-size containment for functions.
        for &idx in &self.symbols_by_address {
            let sym = &self.symbols[idx];
            if functions_only && sym.kind != SymbolKind::Function {
                continue;
            }
            let base = sym_address(sym);
            if base <= address {
                if sym.size > 0 && address < base.saturating_add(sym.size as u32) {
                    if best.is_none_or(|b| base >= sym_address(b)) {
                        best = Some(sym);
                    }
                } else if best.is_none_or(|b| base >= sym_address(b)) {
                    best = Some(sym);
                }
            } else {
                break;
            }
        }
        best.map(|sym| (sym, address.saturating_sub(sym_address(sym))))
    }

    /// Resolve a code address to function, symbol and source location.
    pub fn resolve_address(&self, address: u32) -> AddressResolution {
        let pc = address & !1;
        let mut warnings = Vec::new();
        let nearest = self.nearest_symbol(pc, false);
        let symbol = nearest.as_ref().map(|(s, _)| (*s).clone());
        let symbol_offset = nearest.as_ref().map_or(0, |(_, off)| *off);

        let mut dwarf_function: Option<String> = None;
        let mut location: Option<SourceLocation> = None;
        let mut line_info_available = false;

        if let Some(dw) = &self.dwarf {
            if dw.has_debug_info {
                if let Some((func, loc)) = self.dwarf_lookup_pc(dw, pc) {
                    dwarf_function = func;
                    location = loc;
                    line_info_available = location.is_some();
                }
            }
            if location.is_none() {
                line_info_available = false;
                if !dw.has_debug_line {
                    warnings.push(
                        "DWARF_LINE_INFO_MISSING: ELF 不包含 .debug_line（常见于 release 工程），已回退到符号表最近符号+偏移".to_owned(),
                    );
                } else {
                    warnings.push(format!(
                        "DWARF_LINE_INFO_MISSING: .debug_line 中没有地址 0x{pc:08X} 的源码行记录，已回退到符号表"
                    ));
                }
            }
        } else {
            warnings.push(
                "DWARF_LINE_INFO_MISSING: ELF 不包含 DWARF 调试信息，已回退到符号表最近符号+偏移"
                    .to_owned(),
            );
        }

        let function = dwarf_function
            .or_else(|| {
                nearest.as_ref().and_then(|(sym, _)| {
                    (sym.kind == SymbolKind::Function).then(|| sym.name.clone())
                })
            })
            .or_else(|| nearest.as_ref().map(|(sym, _)| sym.name.clone()));

        if let Some(loc) = &mut location {
            if loc.function.is_none() {
                loc.function = function.clone();
            }
        }

        AddressResolution {
            address: pc,
            function,
            symbol,
            symbol_offset,
            location,
            line_info_available,
            warnings,
        }
    }

    fn dwarf_lookup_pc(
        &self,
        dw: &DwarfData,
        pc: u32,
    ) -> Option<(Option<String>, Option<SourceLocation>)> {
        let pc64 = u64::from(pc);
        let mut units = dw.dwarf.units();
        let mut function_name: Option<String> = None;
        let mut best_location: Option<(SourceLocation, usize)> = None;

        loop {
            let Ok(Some(header)) = units.next() else {
                break;
            };
            let Ok(unit) = dw.dwarf.unit(header) else {
                continue;
            };
            let in_unit = unit_contains_pc(&dw.dwarf, &unit, pc64);
            if !in_unit && dw.has_debug_line {
                // Still check line table rows only for matching units when ranges are available.
                if unit_has_ranges(&dw.dwarf, &unit) {
                    continue;
                }
            }

            // Find subprogram containing PC.
            if let Some(name) = find_subprogram_name(&dw.dwarf, &unit, pc64) {
                if function_name.is_none() {
                    function_name = Some(name);
                }
            }

            if dw.has_debug_line {
                if let Some(loc) = line_row_for_pc(&dw.dwarf, &unit, pc64) {
                    let inline_frames = collect_inline_frames(&dw.dwarf, &unit, pc64);
                    let mut loc = loc;
                    loc.inline_frames = inline_frames;
                    let score = if in_unit { 2 } else { 1 };
                    if best_location.as_ref().is_none_or(|(_, s)| score > *s) {
                        best_location = Some((loc, score));
                    }
                }
            }
        }

        let location = best_location.map(|(loc, _)| loc);
        if function_name.is_none() {
            if let Some(loc) = &location {
                function_name = loc.function.clone();
            }
        }
        if function_name.is_some() || location.is_some() {
            Some((function_name, location))
        } else {
            None
        }
    }

    /// List local variable / parameter names visible in the function containing
    /// `pc` (used by `state` to summarize stack-top frame locals).
    pub fn list_local_variables(&self, pc: u32) -> Vec<String> {
        let Some(dw) = &self.dwarf else {
            return Vec::new();
        };
        if !dw.has_debug_info {
            return Vec::new();
        }
        let pc64 = u64::from(pc & !1);
        let mut out: Vec<String> = Vec::new();
        let mut units = dw.dwarf.units();
        while let Ok(Some(header)) = units.next() {
            let Ok(unit) = dw.dwarf.unit(header) else {
                continue;
            };
            let mut cursor = unit.entries();
            let mut depth: i32 = 0;
            let mut subprogram_depth: Option<i32> = None;
            while let Ok(Some((delta, entry))) = cursor.next_dfs() {
                depth = (depth + delta as i32).max(0);
                if let Some(sd) = subprogram_depth {
                    if depth <= sd {
                        subprogram_depth = None;
                    }
                }
                if entry.tag() == gimli::DW_TAG_subprogram {
                    if die_ranges_contain(&dw.dwarf, &unit, entry, pc64) {
                        subprogram_depth = Some(depth);
                    }
                    continue;
                }
                if subprogram_depth.is_none() {
                    continue;
                }
                if entry.tag() == gimli::DW_TAG_variable
                    || entry.tag() == gimli::DW_TAG_formal_parameter
                {
                    if let Some(name) = die_name(&dw.dwarf, &unit, entry) {
                        if !name.is_empty() && !name.starts_with('.') && !out.contains(&name) {
                            out.push(name);
                        }
                    }
                }
            }
        }
        out.truncate(32);
        out
    }

    /// Compare ELF PT_LOAD flash segments against target flash memory.
    pub fn compare_flash(
        &self,
        flash_base: u32,
        flash_size: u32,
        read_memory: &mut dyn FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
    ) -> Result<ElfMatchReport, ErrorInfo> {
        let flash_end = u64::from(flash_base) + u64::from(flash_size);
        let mut compared_bytes: u64 = 0;
        let mut mismatches_count: u64 = 0;
        let mut first_mismatch: Option<FirstMismatch> = None;
        let mut warnings = Vec::new();

        for segment in &self.flash_segments {
            let seg_start = u64::from(segment.address);
            let seg_end = seg_start + segment.data.len() as u64;
            let start = seg_start.max(u64::from(flash_base));
            let end = seg_end.min(flash_end);
            if start >= end {
                continue;
            }
            let mut cursor = start;
            while cursor < end {
                let chunk_len = ((end - cursor) as usize).min(FLASH_COMPARE_CHUNK);
                let addr = cursor as u32;
                let expected = &segment.data
                    [(cursor - seg_start) as usize..(cursor - seg_start) as usize + chunk_len];
                let actual = read_memory(addr, chunk_len)?;
                if actual.len() < chunk_len {
                    return Err(ErrorInfo::invalid_firmware(
                        format!(
                            "目标 Flash 读取返回长度不足：期望 {chunk_len} 字节，实际 {} 字节 @0x{addr:08X}",
                            actual.len()
                        ),
                        "检查后端内存读取实现与目标连接",
                    ));
                }
                compared_bytes += chunk_len as u64;
                for (i, (exp, act)) in expected.iter().zip(actual.iter()).enumerate() {
                    if exp != act {
                        mismatches_count += 1;
                        if first_mismatch.is_none() {
                            let mismatch_addr = addr + i as u32;
                            let window = (chunk_len - i).min(8);
                            first_mismatch = Some(FirstMismatch {
                                address: mismatch_addr,
                                expected_hex: hex_encode(&expected[i..i + window]),
                                actual_hex: hex_encode(&actual[i..i + window]),
                            });
                        }
                    }
                }
                cursor += chunk_len as u64;
            }
        }

        if compared_bytes == 0 {
            warnings.push("ELF 中没有落在目标 Flash 区间的 PT_LOAD 段，无法比对".to_owned());
        }
        Ok(ElfMatchReport {
            elf_matches_target: compared_bytes > 0 && mismatches_count == 0,
            compared_bytes,
            mismatches_count,
            first_mismatch,
            warnings,
        })
    }

    // ---------------------------------------------------------------------
    // CFI unwinding
    // ---------------------------------------------------------------------

    /// Unwind a call stack starting from current core registers.
    pub fn unwind_core(
        &self,
        regs: &CoreRegisters,
        read_memory: &mut dyn FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
    ) -> StackTrace {
        let mut r = [None; 16];
        r[0] = Some(regs.r0);
        r[1] = Some(regs.r1);
        r[2] = Some(regs.r2);
        r[3] = Some(regs.r3);
        r[4] = Some(regs.r4);
        r[5] = Some(regs.r5);
        r[6] = Some(regs.r6);
        r[7] = Some(regs.r7);
        r[8] = Some(regs.r8);
        r[9] = Some(regs.r9);
        r[10] = Some(regs.r10);
        r[11] = Some(regs.r11);
        r[12] = Some(regs.r12);
        r[13] = Some(regs.sp);
        r[14] = Some(regs.lr);
        r[15] = Some(regs.pc & !1);
        self.unwind_from_registers(&r, read_memory)
    }

    /// Unwind a call stack from a custom register snapshot (e.g. fault context).
    pub fn unwind_from_registers(
        &self,
        start_regs: &[Option<u32>; 16],
        read_memory: &mut dyn FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
    ) -> StackTrace {
        let mut frames: Vec<StackFrame> = Vec::new();
        let mut warnings: Vec<String> = Vec::new();
        let mut truncated = false;
        let mut regs = *start_regs;
        let mut cfi_stopped_unexpectedly = false;

        loop {
            if frames.len() >= MAX_STACK_FRAMES {
                truncated = true;
                break;
            }
            let Some(pc) = regs[15] else { break };
            let pc = pc & !1;
            if pc == 0 || pc == 0xFFFF_FFFE {
                break;
            }
            let resolution = self.resolve_address(pc);
            for warning in &resolution.warnings {
                if !warnings.contains(warning) {
                    warnings.push(warning.clone());
                }
            }

            let next = self.cfi_step(pc, &regs, read_memory);
            let (ret_addr, next_regs) = match next {
                Some((ret, next_regs)) => (ret, Some(next_regs)),
                None => (None, None),
            };

            frames.push(StackFrame {
                index: frames.len(),
                pc,
                function: resolution.function.clone(),
                location: resolution.location.clone(),
                sp: regs[13],
                lr: ret_addr.or(regs[14]),
                method: "cfi".to_owned(),
                confidence: "high".to_owned(),
                warnings: resolution.warnings.clone(),
            });

            let Some(mut next_regs) = next_regs else {
                if frames.len() == 1 {
                    cfi_stopped_unexpectedly = true;
                } else {
                    // Normal termination when CFI has no more caller frame.
                    break;
                }
                break;
            };
            let Some(ret) = ret_addr else { break };
            if ret == 0 || ret == 0xFFFF_FFFF {
                break;
            }
            next_regs[15] = Some(ret & !1);
            next_regs[14] = Some(ret);
            regs = next_regs;

            if frames.len() >= MAX_STACK_FRAMES {
                truncated = true;
                break;
            }
        }

        // Optional frame-pointer heuristic fallback if CFI failed or stopped early.
        let fp_start = if cfi_stopped_unexpectedly || frames.is_empty() {
            start_regs[7].or(start_regs[11])
        } else {
            None
        };
        if let Some(mut fp) = fp_start {
            if frames.len() < MAX_STACK_FRAMES {
                let before = frames.len();
                if let Some(heuristic_frames) =
                    self.fp_heuristic_frames(fp, read_memory, frames.len(), MAX_STACK_FRAMES)
                {
                    fp = heuristic_frames.last().map_or(fp, |f| f.sp.unwrap_or(fp));
                    let _ = fp;
                    frames.extend(heuristic_frames);
                }
                if frames.len() > before {
                    warnings.push(
                        "FP_HEURISTIC_UNWIND: CFI 不可用，使用帧指针启发式回退；启发式栈帧置信度低，仅作参考".to_owned(),
                    );
                }
                if frames.len() >= MAX_STACK_FRAMES {
                    truncated = true;
                }
            }
        }

        if cfi_stopped_unexpectedly && frames.len() == 1 && frames[0].method == "cfi" {
            warnings.push(
                "CFI_UNWIND_STOPPED: .debug_frame/.eh_frame 无法为当前帧计算调用者（可能缺少 CFI 或栈不可读）"
                    .to_owned(),
            );
        }

        let has_cfi = frames.iter().any(|f| f.method == "cfi");
        let has_fp = frames.iter().any(|f| f.method == "fp_heuristic");
        let method = if has_cfi && has_fp {
            "mixed".to_owned()
        } else if has_fp {
            "fp_heuristic".to_owned()
        } else {
            "cfi".to_owned()
        };
        let confidence = if has_fp {
            "low".to_owned()
        } else if frames.len() > 1 {
            "high".to_owned()
        } else {
            "medium".to_owned()
        };

        StackTrace {
            frames,
            truncated,
            method,
            confidence,
            warnings,
        }
    }

    fn fp_heuristic_frames(
        &self,
        mut fp: u32,
        read_memory: &mut dyn FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
        start_index: usize,
        max_frames: usize,
    ) -> Option<Vec<StackFrame>> {
        let mut out = Vec::new();
        let mut index = start_index;
        while index < max_frames && out.len() < max_frames.saturating_sub(start_index) {
            if fp == 0 || fp % 4 != 0 {
                break;
            }
            let Ok(bytes) = read_memory(fp, 8) else {
                break;
            };
            if bytes.len() < 8 {
                break;
            }
            let next_fp = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            let saved_lr = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
            if saved_lr == 0 || saved_lr == 0xFFFF_FFFF {
                break;
            }
            let pc = saved_lr & !1;
            if pc == 0 || self.nearest_symbol(pc, false).is_none() {
                break;
            }
            let resolution = self.resolve_address(pc);
            out.push(StackFrame {
                index,
                pc,
                function: resolution.function,
                location: resolution.location,
                sp: Some(fp.wrapping_add(8)),
                lr: Some(saved_lr),
                method: "fp_heuristic".to_owned(),
                confidence: "low".to_owned(),
                warnings: vec!["FP_HEURISTIC_UNWIND: 帧指针启发式推导".to_owned()],
            });
            index += 1;
            if next_fp <= fp || next_fp.wrapping_sub(fp) > 0x1000 {
                break;
            }
            fp = next_fp;
        }
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }

    /// Compute the CFA for `pc` using CFI rules (used by variable `DW_OP_fbreg`).
    pub fn cfa_for_pc(
        &self,
        pc: u32,
        regs: &[Option<u32>; 16],
        read_memory: &mut dyn FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
    ) -> Option<u32> {
        let pc = pc & !1;
        if let Some(cfa) = self.eval_cfi_cfa(pc, regs, read_memory) {
            return Some(cfa);
        }
        regs[13]
    }

    fn cfi_step(
        &self,
        pc: u32,
        regs: &[Option<u32>; 16],
        read_memory: &mut dyn FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
    ) -> Option<(Option<u32>, [Option<u32>; 16])> {
        let pc64 = u64::from(pc);
        let rules = self.cfi_row_rules(pc64)?;
        let cfa = eval_cfa_rule(&rules.cfa, regs, read_memory)?;
        let ret_rule = &rules.register_rules[14];
        let ret_addr = match ret_rule {
            gimli::RegisterRule::SameValue => regs[14],
            _ => eval_register_rule(ret_rule, cfa, regs, read_memory),
        }?;
        let mut next = [None; 16];
        for reg_idx in 0..16 {
            if reg_idx == 14 {
                next[reg_idx] = Some(ret_addr);
                continue;
            }
            if reg_idx == 15 {
                continue;
            }
            let rule = &rules.register_rules[reg_idx];
            next[reg_idx] =
                eval_register_rule(rule, cfa, regs, read_memory).or_else(|| regs[reg_idx]);
        }
        next[13] = Some(cfa);
        next[14] = Some(ret_addr);
        Some((Some(ret_addr), next))
    }

    fn eval_cfi_cfa(
        &self,
        pc: u32,
        regs: &[Option<u32>; 16],
        read_memory: &mut dyn FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
    ) -> Option<u32> {
        let rules = self.cfi_row_rules(u64::from(pc))?;
        eval_cfa_rule(&rules.cfa, regs, read_memory)
    }

    fn cfi_row_rules(&self, pc: u64) -> Option<CfiRowRules> {
        let dw = self.dwarf.as_ref()?;
        {
            let mut ctx = gimli::UnwindContext::new();
            if let Ok(row) = dw.debug_frame.unwind_info_for_address(
                &dw.bases,
                &mut ctx,
                pc,
                gimli::DebugFrame::cie_from_offset,
            ) {
                return Some(CfiRowRules {
                    cfa: row.cfa().clone(),
                    register_rules: std::array::from_fn(|i| {
                        row.register(gimli::Register(i as u16)).clone()
                    }),
                });
            }
        }
        let eh = dw.eh_frame.as_ref()?;
        let mut ctx2 = gimli::UnwindContext::new();
        let row = eh
            .unwind_info_for_address(&dw.bases, &mut ctx2, pc, gimli::EhFrame::cie_from_offset)
            .ok()?;
        Some(CfiRowRules {
            cfa: row.cfa().clone(),
            register_rules: std::array::from_fn(|i| {
                row.register(gimli::Register(i as u16)).clone()
            }),
        })
    }

    // ---------------------------------------------------------------------
    // DWARF variable reading
    // ---------------------------------------------------------------------

    /// Read and format a variable by name from DWARF debug info.
    pub fn read_variable(
        &self,
        name: &str,
        ctx: &mut VariableReadContext<'_>,
    ) -> Result<VarValue, ErrorInfo> {
        let depth = ctx.depth.min(MAX_VAR_DEPTH);
        let Some(dw) = &self.dwarf else {
            return self.read_variable_from_symtab(name, ctx);
        };
        if !dw.has_debug_info {
            return self.read_variable_from_symtab(name, ctx);
        }

        let pc64 = u64::from(ctx.pc & !1);
        let found = find_variable_die(&dw.dwarf, pc64, name);
        let Some(found) = found else {
            return self.read_variable_from_symtab(name, ctx);
        };

        let mut units = dw.dwarf.units();
        let mut unit = None;
        let mut idx = 0usize;
        while let Ok(Some(header)) = units.next() {
            if idx == found.unit_idx {
                unit = dw.dwarf.unit(header).ok();
                break;
            }
            idx += 1;
        }
        let Some(unit) = unit else {
            return self.read_variable_from_symtab(name, ctx);
        };
        let die = unit.entry(found.die_offset).map_err(|err| {
            ErrorInfo::dwarf_parse_error(
                format!("读取变量 `{name}` 的 DWARF DIE 失败：{err}"),
                "重新编译固件或检查 ELF 完整性",
            )
        })?;

        // Determine CFA once for frame-base evaluation.
        let mut regs = [None; 16];
        if let Some(core) = ctx.registers {
            regs[0] = Some(core.r0);
            regs[1] = Some(core.r1);
            regs[2] = Some(core.r2);
            regs[3] = Some(core.r3);
            regs[4] = Some(core.r4);
            regs[5] = Some(core.r5);
            regs[6] = Some(core.r6);
            regs[7] = Some(core.r7);
            regs[8] = Some(core.r8);
            regs[9] = Some(core.r9);
            regs[10] = Some(core.r10);
            regs[11] = Some(core.r11);
            regs[12] = Some(core.r12);
            regs[13] = Some(core.sp);
            regs[14] = Some(core.lr);
            regs[15] = Some(core.pc & !1);
        } else {
            regs[13] = Some(ctx.sp);
            regs[7] = Some(ctx.frame_pointer);
            regs[15] = Some(ctx.pc & !1);
        }
        let cfa = ctx.cfa.or_else(|| {
            self.eval_cfi_cfa(ctx.pc & !1, &regs, ctx.read_memory)
                .or(Some(ctx.sp))
        });

        let type_ref = resolve_attr_type(&dw.dwarf, &unit, &die)?;

        let location_attr = die.attr_value(gimli::DW_AT_location).map_err(|err| {
            ErrorInfo::dwarf_parse_error(
                format!("读取 DW_AT_location 失败：{err}"),
                "检查 ELF DWARF",
            )
        })?;

        // Handle inlined abstract origin location if missing.
        let location_attr = match location_attr {
            Some(attr) => Some(attr),
            None => abstract_attr_value(&dw.dwarf, &unit, &die, gimli::DW_AT_location)?,
        };

        let Some(location_attr) = location_attr else {
            return Ok(VarValue::optimized_out(
                name,
                type_ref.as_ref().map(|r| r.type_name.clone()),
            ));
        };

        let frame_base = if let Some(sub_offset) = found.subprogram_offset {
            eval_frame_base(&dw.dwarf, &unit, sub_offset, &regs, cfa, ctx.read_memory)
        } else {
            cfa.or(Some(ctx.sp))
        };

        let pieces = match eval_location_attr(
            &dw.dwarf,
            &unit,
            location_attr,
            pc64,
            &regs,
            cfa,
            frame_base,
            ctx.read_memory,
        ) {
            Ok(Some(pieces)) => pieces,
            Ok(None) => {
                return Ok(VarValue::optimized_out(
                    name,
                    type_ref.as_ref().map(|r| r.type_name.clone()),
                ));
            }
            Err(err_msg) => {
                return Ok(VarValue {
                    name: name.to_owned(),
                    type_name: type_ref
                        .as_ref()
                        .map_or_else(|| "<unknown>".to_owned(), |r| r.type_name.clone()),
                    kind: "unknown".to_owned(),
                    raw_hex: None,
                    value: None,
                    signed: None,
                    unsigned: None,
                    bits: None,
                    pointer_target: None,
                    fields: Vec::new(),
                    length: None,
                    truncated: false,
                    enum_name: None,
                    optimized_out: false,
                    read_error: Some(err_msg),
                    address: None,
                });
            }
        };

        if pieces.is_empty()
            || pieces
                .iter()
                .all(|p| matches!(p.location, gimli::Location::Empty))
        {
            return Ok(VarValue::optimized_out(
                name,
                type_ref.as_ref().map(|r| r.type_name.clone()),
            ));
        }

        let first_piece = &pieces[0];
        match &first_piece.location {
            gimli::Location::Empty => Ok(VarValue::optimized_out(
                name,
                type_ref.as_ref().map(|r| r.type_name.clone()),
            )),
            gimli::Location::Address { address } => {
                let addr = u32::try_from(*address).map_err(|_| {
                    ErrorInfo::invalid_firmware(
                        format!("变量 `{name}` 地址超出 32 位范围：0x{address:X}"),
                        "检查 ELF 地址空间",
                    )
                })?;
                if let Some(type_ref) = &type_ref {
                    read_typed_value(
                        &dw.dwarf,
                        &unit,
                        &type_ref.offset_ref,
                        name,
                        addr,
                        depth,
                        ctx.read_memory,
                    )
                } else {
                    Ok(read_unknown_value(name, addr, 4, ctx.read_memory))
                }
            }
            gimli::Location::Register { register } => {
                let reg_num = register.0 as usize;
                let val = regs.get(reg_num).and_then(|v| *v).unwrap_or(0);
                let bytes = val.to_le_bytes();
                if let Some(type_ref) = &type_ref {
                    let size = resolve_type_byte_size(&dw.dwarf, &unit, &type_ref.offset_ref)
                        .unwrap_or(4)
                        .clamp(1, 4);
                    format_from_bytes(
                        &dw.dwarf,
                        &unit,
                        &type_ref.offset_ref,
                        name,
                        &bytes[..size],
                        None,
                        depth,
                        ctx.read_memory,
                    )
                } else {
                    Ok(VarValue {
                        name: name.to_owned(),
                        type_name: "<register>".to_owned(),
                        kind: "uint".to_owned(),
                        raw_hex: Some(format!("0x{val:08X}")),
                        value: Some(format!("{val}")),
                        signed: None,
                        unsigned: Some(u64::from(val)),
                        bits: Some(32),
                        pointer_target: None,
                        fields: Vec::new(),
                        length: None,
                        truncated: false,
                        enum_name: None,
                        optimized_out: false,
                        read_error: None,
                        address: None,
                    })
                }
            }
            gimli::Location::Value { value } => {
                let val = gimli_value_to_u64(*value);
                let bytes = val.to_le_bytes();
                if let Some(type_ref) = &type_ref {
                    format_from_bytes(
                        &dw.dwarf,
                        &unit,
                        &type_ref.offset_ref,
                        name,
                        &bytes,
                        None,
                        depth,
                        ctx.read_memory,
                    )
                } else {
                    Ok(VarValue {
                        name: name.to_owned(),
                        type_name: "<value>".to_owned(),
                        kind: "uint".to_owned(),
                        raw_hex: Some(format!("0x{val:08X}")),
                        value: Some(format!("{val}")),
                        signed: None,
                        unsigned: Some(val),
                        bits: Some(32),
                        pointer_target: None,
                        fields: Vec::new(),
                        length: None,
                        truncated: false,
                        enum_name: None,
                        optimized_out: false,
                        read_error: None,
                        address: None,
                    })
                }
            }
            gimli::Location::Bytes { value } => {
                let bytes = value.to_slice().map(|s| s.to_vec()).unwrap_or_default();
                if let Some(type_ref) = &type_ref {
                    format_from_bytes(
                        &dw.dwarf,
                        &unit,
                        &type_ref.offset_ref,
                        name,
                        &bytes,
                        None,
                        depth,
                        ctx.read_memory,
                    )
                } else {
                    Ok(VarValue {
                        name: name.to_owned(),
                        type_name: "<bytes>".to_owned(),
                        kind: "bytes".to_owned(),
                        raw_hex: Some(hex_encode(&bytes)),
                        value: None,
                        signed: None,
                        unsigned: None,
                        bits: Some((bytes.len() * 8) as u32),
                        pointer_target: None,
                        fields: Vec::new(),
                        length: None,
                        truncated: false,
                        enum_name: None,
                        optimized_out: false,
                        read_error: None,
                        address: None,
                    })
                }
            }
            _ => Ok(VarValue {
                name: name.to_owned(),
                type_name: type_ref
                    .as_ref()
                    .map_or_else(|| "<unknown>".to_owned(), |r| r.type_name.clone()),
                kind: "unknown".to_owned(),
                raw_hex: None,
                value: None,
                signed: None,
                unsigned: None,
                bits: None,
                pointer_target: None,
                fields: Vec::new(),
                length: None,
                truncated: false,
                enum_name: None,
                optimized_out: false,
                read_error: Some("不支持的 DWARF location 形态（多 piece/隐式值）".to_owned()),
                address: None,
            }),
        }
    }

    fn read_variable_from_symtab(
        &self,
        name: &str,
        ctx: &mut VariableReadContext<'_>,
    ) -> Result<VarValue, ErrorInfo> {
        let Some(sym) = self.find_symbol(name) else {
            return Err(ErrorInfo::symbol_not_found(name));
        };
        let size = if sym.size > 0 {
            sym.size.min(256) as usize
        } else {
            4
        };
        Ok(read_unknown_value(name, sym.address, size, ctx.read_memory))
    }

    /// Resolve the fixed RAM address, byte size and scalar kind of a global
    /// variable or dot-separated struct field path (e.g. `g_boot_config.timeout_ms`)
    /// for live memory sampling without reading target memory.
    pub fn resolve_sample_target(&self, query: &str) -> Result<SampleTargetSpec, ErrorInfo> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Err(ErrorInfo::invalid_argument("采样变量名不能为空"));
        }
        let mut parts = trimmed.split('.');
        let root_name = parts.next().unwrap_or_default();
        let field_segments: Vec<&str> = parts.collect();

        if let Some(dw) = &self.dwarf {
            if dw.has_debug_info {
                if let Some(found) = find_global_variable_die(&dw.dwarf, root_name) {
                    let mut units = dw.dwarf.units();
                    let mut idx = 0usize;
                    let mut unit_opt = None;
                    while let Ok(Some(h)) = units.next() {
                        if idx == found.unit_idx {
                            unit_opt = dw.dwarf.unit(h).ok();
                            break;
                        }
                        idx += 1;
                    }
                    if let Some(unit) = unit_opt {
                        if let Ok(die) = unit.entry(found.die_offset) {
                            let mut addr_opt: Option<u32> = None;
                            if let Ok(Some(gimli::AttributeValue::Exprloc(expr))) =
                                die.attr_value(gimli::DW_AT_location)
                            {
                                let mut noop_read =
                                    |_a: u32, _l: usize| -> Result<Vec<u8>, ErrorInfo> {
                                        Err(ErrorInfo::internal("layout-only"))
                                    };
                                addr_opt = eval_expr_single_u64(
                                    expr.0,
                                    unit.encoding(),
                                    &[None; 16],
                                    None,
                                    None,
                                    &mut noop_read,
                                )
                                .and_then(|v| u32::try_from(v).ok());
                            }
                            if addr_opt.is_none() {
                                if let Some(sym) = self.find_symbol(root_name) {
                                    addr_opt = Some(sym.address);
                                }
                            }
                            if let Some(base_addr) = addr_opt {
                                if let Some(type_ref) = resolve_attr_type(&dw.dwarf, &unit, &die)? {
                                    return resolve_sample_type_path(
                                        &dw.dwarf,
                                        &unit,
                                        &type_ref.offset_ref,
                                        base_addr,
                                        root_name,
                                        &field_segments,
                                        query,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        if !field_segments.is_empty() {
            return Err(ErrorInfo::new(
                codes::SYMBOL_NOT_FOUND,
                ep_core::ErrorCategory::Target,
                format!("无法解析结构体字段路径 `{query}`：DWARF 类型信息缺失或字段不存在"),
            )
            .next_action("确认 --elf 为带 `-g` 编译且未 strip 的固件，并核对字段名"));
        }
        let Some(sym) = self.find_symbol(root_name) else {
            return Err(ErrorInfo::symbol_not_found(root_name));
        };
        let size = if sym.size > 0 { sym.size as usize } else { 4 };
        Ok(SampleTargetSpec {
            query: query.to_owned(),
            field_path: None,
            name: root_name.to_owned(),
            address: sym.address,
            byte_size: size,
            type_kind: SampleTypeKind::Other,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SampleTargetSpec {
    pub query: String,
    pub field_path: Option<String>,
    pub name: String,
    pub address: u32,
    pub byte_size: usize,
    pub type_kind: SampleTypeKind,
}

/// Runtime-resolved DWARF struct member byte offsets (no hardcoded field offsets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DwarfStructLayout {
    pub struct_name: String,
    pub byte_size: u32,
    pub members: std::collections::BTreeMap<String, u32>,
}

impl DwarfStructLayout {
    pub fn member_offset(&self, field: &str) -> Option<u32> {
        self.members.get(field).copied()
    }
}

/// Resolve a member's byte offset (supporting dotted nested paths like `xListEnd.pxNext`).
pub fn resolve_dwarf_struct_layout(
    dwarf: &gimli::Dwarf<Reader>,
    candidate_names: &[&str],
) -> Option<DwarfStructLayout> {
    let mut units = dwarf.units();
    let mut fallback: Option<DwarfStructLayout> = None;
    while let Ok(Some(header)) = units.next() {
        let Ok(unit) = dwarf.unit(header) else {
            continue;
        };
        let mut entries = unit.entries();
        let mut depth: i32 = 0;
        while let Ok(Some((delta, entry))) = entries.next_dfs() {
            depth = (depth + delta as i32).max(0);
            if entry.tag() != gimli::DW_TAG_typedef && entry.tag() != gimli::DW_TAG_structure_type {
                continue;
            }
            let Some(name) = die_name(dwarf, &unit, entry) else {
                continue;
            };
            if !candidate_names.contains(&name.as_str()) {
                continue;
            }
            let Some(struct_off) = unwrap_to_struct_offset(dwarf, &unit, entry.offset()) else {
                continue;
            };
            let Ok(struct_die) = unit.entry(struct_off) else {
                continue;
            };
            let byte_size = attr_u64(&struct_die, gimli::DW_AT_byte_size).unwrap_or(0) as u32;
            let members = collect_direct_members(dwarf, &unit, struct_off);
            if members.is_empty() {
                continue;
            }
            let layout = DwarfStructLayout {
                struct_name: name,
                byte_size,
                members,
            };
            if byte_size > 0 {
                return Some(layout);
            }
            if fallback.is_none() {
                fallback = Some(layout);
            }
        }
    }
    fallback
}

/// Compute the byte offset of `member_path` (e.g. `xListEnd` or `xListEnd.pxNext`)
/// inside a struct layout by walking DWARF member types.
pub fn resolve_dwarf_member_path_offset(
    dwarf: &gimli::Dwarf<Reader>,
    candidate_names: &[&str],
    member_path: &str,
) -> Option<u32> {
    let mut units = dwarf.units();
    while let Ok(Some(header)) = units.next() {
        let Ok(unit) = dwarf.unit(header) else {
            continue;
        };
        let mut entries = unit.entries();
        let mut depth: i32 = 0;
        while let Ok(Some((delta, entry))) = entries.next_dfs() {
            depth = (depth + delta as i32).max(0);
            if entry.tag() != gimli::DW_TAG_typedef && entry.tag() != gimli::DW_TAG_structure_type {
                continue;
            }
            let Some(name) = die_name(dwarf, &unit, entry) else {
                continue;
            };
            if !candidate_names.contains(&name.as_str()) {
                continue;
            }
            let Some(struct_off) = unwrap_to_struct_offset(dwarf, &unit, entry.offset()) else {
                continue;
            };
            if let Some(off) = member_path_offset_from_struct(dwarf, &unit, struct_off, member_path)
            {
                return Some(off);
            }
        }
    }
    None
}

fn unwrap_to_struct_offset(
    dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    start: gimli::UnitOffset<usize>,
) -> Option<gimli::UnitOffset<usize>> {
    let mut cur_off = start;
    let mut cur_unit = dwarf.unit(unit.header.clone()).ok()?;
    for _ in 0..32 {
        let die = cur_unit.entry(cur_off).ok()?;
        if die.tag() == gimli::DW_TAG_structure_type {
            return Some(cur_off);
        }
        if matches!(
            die.tag(),
            gimli::DW_TAG_typedef
                | gimli::DW_TAG_const_type
                | gimli::DW_TAG_volatile_type
                | gimli::DW_TAG_restrict_type
                | gimli::DW_TAG_atomic_type
        ) {
            let attr = die.attr_value(gimli::DW_AT_type).ok().flatten()?;
            let (next_unit, next_off) = resolve_die_ref(dwarf, &cur_unit, attr)?;
            cur_unit = next_unit;
            cur_off = next_off;
            continue;
        }
        return None;
    }
    None
}

fn unwrap_qualifiers(
    dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    type_ref: &TypeRefRaw,
) -> Option<(gimli::Unit<Reader>, gimli::UnitOffset<usize>)> {
    let (mut cur_unit, mut cur_off) = get_type_die(dwarf, unit, type_ref)?;
    for _ in 0..32 {
        let die = cur_unit.entry(cur_off).ok()?;
        if matches!(
            die.tag(),
            gimli::DW_TAG_typedef
                | gimli::DW_TAG_const_type
                | gimli::DW_TAG_volatile_type
                | gimli::DW_TAG_restrict_type
                | gimli::DW_TAG_atomic_type
        ) {
            let attr = die.attr_value(gimli::DW_AT_type).ok().flatten()?;
            let next = resolve_die_ref(dwarf, &cur_unit, attr)?;
            cur_unit = next.0;
            cur_off = next.1;
            continue;
        }
        return Some((cur_unit, cur_off));
    }
    None
}

fn member_loc_offset(
    die: &gimli::DebuggingInformationEntry<'_, '_, Reader>,
    unit: &gimli::Unit<Reader>,
) -> Option<u32> {
    match die
        .attr_value(gimli::DW_AT_data_member_location)
        .ok()
        .flatten()?
    {
        gimli::AttributeValue::Exprloc(expr) => {
            let mut noop_read = |_a: u32, _l: usize| -> Result<Vec<u8>, ErrorInfo> {
                Err(ErrorInfo::internal("layout-only"))
            };
            eval_expr_single_u64(
                expr.0,
                unit.encoding(),
                &[None; 16],
                None,
                None,
                &mut noop_read,
            )
            .and_then(|v| u32::try_from(v).ok())
        }
        other => attr_value_u64(other).and_then(|v| u32::try_from(v).ok()),
    }
}

fn collect_direct_members(
    dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    struct_off: gimli::UnitOffset<usize>,
) -> std::collections::BTreeMap<String, u32> {
    let mut out = std::collections::BTreeMap::new();
    let mut entries = unit.entries();
    let mut depth: i32 = 0;
    let mut inside = false;
    let mut target_depth: i32 = 0;
    while let Ok(Some((delta, e))) = entries.next_dfs() {
        depth = (depth + delta as i32).max(0);
        if !inside {
            if e.offset() == struct_off {
                inside = true;
                target_depth = depth;
            }
            continue;
        }
        if depth <= target_depth {
            break;
        }
        if depth == target_depth + 1 && e.tag() == gimli::DW_TAG_member {
            if let Some(mname) = die_name(dwarf, unit, e) {
                let moff = member_loc_offset(e, unit).unwrap_or(0);
                out.insert(mname, moff);
            }
        }
    }
    out
}

type AnonMemberTypeRef = (u32, (gimli::Unit<Reader>, gimli::UnitOffset<usize>));

fn member_path_offset_from_struct(
    dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    struct_off: gimli::UnitOffset<usize>,
    member_path: &str,
) -> Option<u32> {
    member_path_offset_inner(dwarf, unit, struct_off, member_path, 0)
}

fn member_path_offset_inner(
    dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    struct_off: gimli::UnitOffset<usize>,
    member_path: &str,
    depth_guard: u32,
) -> Option<u32> {
    if depth_guard > 16 {
        return None;
    }
    let mut segs = member_path.split('.');
    let first = segs.next()?;
    let rest: Vec<&str> = segs.collect();
    let mut entries = unit.entries();
    let mut depth: i32 = 0;
    let mut inside = false;
    let mut target_depth: i32 = 0;
    let mut anon_candidates: Vec<AnonMemberTypeRef> = Vec::new();
    while let Ok(Some((delta, e))) = entries.next_dfs() {
        depth = (depth + delta as i32).max(0);
        if !inside {
            if e.offset() == struct_off {
                inside = true;
                target_depth = depth;
            }
            continue;
        }
        if depth <= target_depth {
            break;
        }
        if depth == target_depth + 1 && e.tag() == gimli::DW_TAG_member {
            let mname = die_name(dwarf, unit, e);
            if mname.as_deref() == Some(first) {
                let moff = member_loc_offset(e, unit).unwrap_or(0);
                if rest.is_empty() {
                    return Some(moff);
                }
                let attr = e.attr_value(gimli::DW_AT_type).ok().flatten()?;
                let tref = attr_to_type_ref(attr, unit)?;
                let (tu, toff) = unwrap_qualifiers(dwarf, unit, &tref)?;
                let sub =
                    member_path_offset_inner(dwarf, &tu, toff, &rest.join("."), depth_guard + 1)?;
                return Some(moff.saturating_add(sub));
            }
            // Transparently descend into anonymous struct/union members (e.g. Zephyr
            // `struct { int8_t prio; uint8_t sched_locked; }` inside `_thread_base`).
            if mname.is_none() {
                let moff = member_loc_offset(e, unit).unwrap_or(0);
                if let Some(attr) = e.attr_value(gimli::DW_AT_type).ok().flatten() {
                    if let Some(tref) = attr_to_type_ref(attr, unit) {
                        if let Some(resolved) = unwrap_qualifiers(dwarf, unit, &tref) {
                            anon_candidates.push((moff, resolved));
                        }
                    }
                }
            }
        }
    }
    for (moff, (tu, toff)) in anon_candidates {
        if let Some(sub) = member_path_offset_inner(dwarf, &tu, toff, member_path, depth_guard + 1)
        {
            return Some(moff.saturating_add(sub));
        }
    }
    None
}

fn resolve_dwarf_enum_variant(
    dwarf: &gimli::Dwarf<Reader>,
    enum_name: &str,
    variant_name: &str,
) -> Option<i64> {
    let mut units = dwarf.units();
    while let Ok(Some(header)) = units.next() {
        let Ok(unit) = dwarf.unit(header) else {
            continue;
        };
        let mut entries = unit.entries();
        let mut depth: i32 = 0;
        let mut inside_target = false;
        let mut target_depth: i32 = 0;
        while let Ok(Some((delta, e))) = entries.next_dfs() {
            depth = (depth + delta as i32).max(0);
            if inside_target {
                if depth <= target_depth {
                    inside_target = false;
                } else if depth == target_depth + 1
                    && e.tag() == gimli::DW_TAG_enumerator
                    && die_name(dwarf, &unit, e).as_deref() == Some(variant_name)
                {
                    if let Ok(Some(val)) = e.attr_value(gimli::DW_AT_const_value) {
                        if let Some(v) = attr_value_i64(val) {
                            return Some(v);
                        }
                    }
                }
            }
            if e.tag() == gimli::DW_TAG_enumeration_type
                && die_name(dwarf, &unit, e).as_deref() == Some(enum_name)
            {
                inside_target = true;
                target_depth = depth;
            }
        }
    }
    None
}

fn attr_value_i64(attr: gimli::AttributeValue<Reader>) -> Option<i64> {
    match attr {
        gimli::AttributeValue::Udata(v) => i64::try_from(v).ok(),
        gimli::AttributeValue::Sdata(v) => Some(v),
        gimli::AttributeValue::Data1(v) => Some(i64::from(v)),
        gimli::AttributeValue::Data2(v) => Some(i64::from(v)),
        gimli::AttributeValue::Data4(v) => Some(i64::from(v)),
        gimli::AttributeValue::Data8(v) => i64::try_from(v).ok(),
        _ => None,
    }
}

fn resolve_dwarf_member_type_shape(
    dwarf: &gimli::Dwarf<Reader>,
    candidate_names: &[&str],
    member_path: &str,
) -> Option<(gimli::DwTag, Option<u32>)> {
    let mut units = dwarf.units();
    while let Ok(Some(header)) = units.next() {
        let Ok(unit) = dwarf.unit(header) else {
            continue;
        };
        let mut entries = unit.entries();
        while let Ok(Some((_, e))) = entries.next_dfs() {
            if e.tag() != gimli::DW_TAG_typedef && e.tag() != gimli::DW_TAG_structure_type {
                continue;
            }
            let Some(name) = die_name(dwarf, &unit, e) else {
                continue;
            };
            if !candidate_names.contains(&name.as_str()) {
                continue;
            }
            let Some(so) = unwrap_to_struct_offset(dwarf, &unit, e.offset()) else {
                continue;
            };
            if let Some(shape) = member_type_shape_from_struct(dwarf, &unit, so, member_path) {
                return Some(shape);
            }
        }
    }
    None
}

fn member_type_shape_from_struct(
    dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    struct_off: gimli::UnitOffset<usize>,
    member_path: &str,
) -> Option<(gimli::DwTag, Option<u32>)> {
    let mut segs = member_path.split('.');
    let first = segs.next()?;
    let rest: Vec<&str> = segs.collect();
    let mut entries = unit.entries();
    let mut depth: i32 = 0;
    let mut inside = false;
    let mut target_depth: i32 = 0;
    while let Ok(Some((delta, e))) = entries.next_dfs() {
        depth = (depth + delta as i32).max(0);
        if !inside {
            if e.offset() == struct_off {
                inside = true;
                target_depth = depth;
            }
            continue;
        }
        if depth <= target_depth {
            break;
        }
        if depth == target_depth + 1
            && e.tag() == gimli::DW_TAG_member
            && die_name(dwarf, unit, e).as_deref() == Some(first)
        {
            if rest.is_empty() {
                let attr = e.attr_value(gimli::DW_AT_type).ok().flatten()?;
                let tref = attr_to_type_ref(attr, unit)?;
                let (tu, toff) = unwrap_qualifiers(dwarf, unit, &tref)?;
                let tdie = tu.entry(toff).ok()?;
                let tag = tdie.tag();
                let mut arr_len = None;
                if tag == gimli::DW_TAG_array_type {
                    let mut es = tu.entries();
                    let mut d: i32 = 0;
                    let mut inside_arr = false;
                    let mut arr_depth = 0;
                    while let Ok(Some((delta, child))) = es.next_dfs() {
                        d = (d + delta as i32).max(0);
                        if !inside_arr {
                            if child.offset() == toff {
                                inside_arr = true;
                                arr_depth = d;
                            }
                            continue;
                        }
                        if d <= arr_depth {
                            break;
                        }
                        if d == arr_depth + 1 && child.tag() == gimli::DW_TAG_subrange_type {
                            arr_len = attr_u64(child, gimli::DW_AT_upper_bound)
                                .and_then(|ub| ub.checked_add(1))
                                .or_else(|| attr_u64(child, gimli::DW_AT_count))
                                .and_then(|n| u32::try_from(n).ok());
                            break;
                        }
                    }
                }
                return Some((tag, arr_len));
            }
            let attr = e.attr_value(gimli::DW_AT_type).ok().flatten()?;
            let tref = attr_to_type_ref(attr, unit)?;
            let (tu, toff) = unwrap_qualifiers(dwarf, unit, &tref)?;
            return member_type_shape_from_struct(dwarf, &tu, toff, &rest.join("."));
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SampleTypeKind {
    IntSigned,
    IntUnsigned,
    Float,
    Bool,
    Other,
}

impl SampleTypeKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::IntSigned => "int_signed",
            Self::IntUnsigned => "int_unsigned",
            Self::Float => "float",
            Self::Bool => "bool",
            Self::Other => "other",
        }
    }
}

/// Decode a scalar sample's raw little-endian bytes into integer/float text.
pub fn decode_sample_scalar(kind: SampleTypeKind, bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() || bytes.len() > 8 {
        return None;
    }
    let mut raw = [0u8; 8];
    for (i, b) in bytes.iter().enumerate() {
        raw[i] = *b;
    }
    let unsigned = u64::from_le_bytes(raw);
    match kind {
        SampleTypeKind::IntSigned => {
            Some(sign_extend(unsigned, (bytes.len() * 8) as u32).to_string())
        }
        SampleTypeKind::IntUnsigned => Some(unsigned.to_string()),
        SampleTypeKind::Bool => Some(if unsigned != 0 { "1" } else { "0" }.to_owned()),
        SampleTypeKind::Float => match bytes.len() {
            4 => Some(f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]).to_string()),
            8 => Some(f64::from_le_bytes(raw).to_string()),
            _ => None,
        },
        SampleTypeKind::Other => None,
    }
}

fn find_global_variable_die(dwarf: &gimli::Dwarf<Reader>, name: &str) -> Option<FoundVariable> {
    let mut units = dwarf.units();
    let mut unit_idx = 0usize;
    while let Ok(Some(header)) = units.next() {
        let Ok(unit) = dwarf.unit(header) else {
            unit_idx += 1;
            continue;
        };
        let mut entries = unit.entries();
        let mut depth: i32 = 0;
        while let Ok(Some((delta, entry))) = entries.next_dfs() {
            depth = (depth + delta as i32).max(0);
            if depth == 1
                && entry.tag() == gimli::DW_TAG_variable
                && die_name(dwarf, &unit, entry).as_deref() == Some(name)
            {
                return Some(FoundVariable {
                    unit_idx,
                    die_offset: entry.offset(),
                    subprogram_offset: None,
                });
            }
        }
        unit_idx += 1;
    }
    None
}

fn resolve_sample_type_path(
    dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    type_ref: &TypeRefRaw,
    base_addr: u32,
    root_name: &str,
    segments: &[&str],
    query: &str,
) -> Result<SampleTargetSpec, ErrorInfo> {
    let mut cur_ref = type_ref.clone();
    let mut offset_acc: u32 = 0;

    for seg in segments {
        // Unwrap typedef/const/volatile to reach aggregate DIE.
        let mut hops = 0;
        loop {
            hops += 1;
            if hops > 32 {
                return Err(ErrorInfo::dwarf_parse_error(
                    format!("类型限定符嵌套过深（解析 `{query}` 时）"),
                    "检查 DWARF",
                ));
            }
            let (tu, toff) = get_type_die(dwarf, unit, &cur_ref).ok_or_else(|| {
                ErrorInfo::dwarf_parse_error(format!("找不到 `{query}` 的类型 DIE"), "检查 DWARF")
            })?;
            let td = tu.entry(toff).map_err(|err| {
                ErrorInfo::dwarf_parse_error(format!("读取类型 DIE 失败：{err}"), "检查 DWARF")
            })?;
            if matches!(
                td.tag(),
                gimli::DW_TAG_typedef
                    | gimli::DW_TAG_const_type
                    | gimli::DW_TAG_volatile_type
                    | gimli::DW_TAG_restrict_type
                    | gimli::DW_TAG_atomic_type
            ) {
                let attr = td
                    .attr_value(gimli::DW_AT_type)
                    .ok()
                    .flatten()
                    .and_then(|a| attr_to_type_ref(a, &tu));
                match attr {
                    Some(next) => {
                        cur_ref = next;
                        continue;
                    }
                    None => {
                        return Err(ErrorInfo::invalid_firmware(
                            format!("typedef `{query}` 缺少底层类型"),
                            "检查 DWARF",
                        ));
                    }
                }
            }

            if td.tag() != gimli::DW_TAG_structure_type && td.tag() != gimli::DW_TAG_union_type {
                return Err(ErrorInfo::new(
                    codes::INVALID_ARGUMENT,
                    ep_core::ErrorCategory::Usage,
                    format!(
                        "变量 `{root_name}` 不是结构体，无法访问字段 `{seg}`（查询 `{query}`）"
                    ),
                )
                .next_action("去掉点号字段后缀，只采样标量变量或结构体的标量字段"));
            }

            let mut member_ref: Option<TypeRefRaw> = None;
            let mut member_off: u32 = 0;
            // DFS sibling scan for direct members of this struct/union DIE:
            let mut entries = tu.entries();
            let mut depth: i32 = 0;
            let mut inside_target = false;
            let mut target_depth: i32 = 0;
            while let Ok(Some((delta, e))) = entries.next_dfs() {
                depth = (depth + delta as i32).max(0);
                if e.offset() == toff {
                    inside_target = true;
                    target_depth = depth;
                    continue;
                }
                if inside_target {
                    if depth <= target_depth {
                        break;
                    }
                    if depth == target_depth + 1
                        && e.tag() == gimli::DW_TAG_member
                        && die_name(dwarf, &tu, e).as_deref() == Some(*seg)
                    {
                        if let Some(attr) = e.attr_value(gimli::DW_AT_type).ok().flatten() {
                            member_ref = attr_to_type_ref(attr, &tu);
                        }
                        member_off = match e
                            .attr_value(gimli::DW_AT_data_member_location)
                            .ok()
                            .flatten()
                        {
                            Some(gimli::AttributeValue::Exprloc(expr)) => {
                                let mut noop_read =
                                    |_a: u32, _l: usize| -> Result<Vec<u8>, ErrorInfo> {
                                        Err(ErrorInfo::internal("layout-only"))
                                    };
                                eval_expr_single_u64(
                                    expr.0,
                                    tu.encoding(),
                                    &[None; 16],
                                    None,
                                    None,
                                    &mut noop_read,
                                )
                                .unwrap_or(0) as u32
                            }
                            Some(other) => attr_value_u64(other).unwrap_or(0) as u32,
                            None => 0,
                        };
                        break;
                    }
                }
            }
            let Some(next_type) = member_ref else {
                return Err(ErrorInfo::new(
                    codes::SYMBOL_NOT_FOUND,
                    ep_core::ErrorCategory::Target,
                    format!("结构体中找不到字段 `{seg}`（完整路径 `{query}`）"),
                )
                .next_action("核对结构体字段名；不要猜测字段偏移"));
            };
            offset_acc = offset_acc.wrapping_add(member_off);
            cur_ref = next_type;
            break;
        }
    }

    // Final type: unwrap typedef/qualifiers and classify scalar kind.
    let byte_size = resolve_type_byte_size(dwarf, unit, &cur_ref)
        .unwrap_or(4)
        .max(1);
    let mut hops = 0;
    let kind = loop {
        hops += 1;
        if hops > 32 {
            break SampleTypeKind::Other;
        }
        let Some((tu, toff)) = get_type_die(dwarf, unit, &cur_ref) else {
            break SampleTypeKind::Other;
        };
        let Ok(td) = tu.entry(toff) else {
            break SampleTypeKind::Other;
        };
        match td.tag() {
            gimli::DW_TAG_typedef
            | gimli::DW_TAG_const_type
            | gimli::DW_TAG_volatile_type
            | gimli::DW_TAG_restrict_type
            | gimli::DW_TAG_atomic_type => {
                let next = td
                    .attr_value(gimli::DW_AT_type)
                    .ok()
                    .flatten()
                    .and_then(|a| attr_to_type_ref(a, &tu));
                match next {
                    Some(n) => cur_ref = n,
                    None => break SampleTypeKind::Other,
                }
            }
            gimli::DW_TAG_enumeration_type => break SampleTypeKind::IntSigned,
            gimli::DW_TAG_base_type => {
                let enc = td
                    .attr_value(gimli::DW_AT_encoding)
                    .ok()
                    .flatten()
                    .and_then(|a| match a {
                        gimli::AttributeValue::Encoding(e) => Some(e),
                        _ => None,
                    })
                    .unwrap_or(gimli::DW_ATE_unsigned);
                if enc == gimli::DW_ATE_boolean {
                    break SampleTypeKind::Bool;
                } else if enc == gimli::DW_ATE_float {
                    break SampleTypeKind::Float;
                } else if matches!(enc, gimli::DW_ATE_signed | gimli::DW_ATE_signed_char) {
                    break SampleTypeKind::IntSigned;
                } else {
                    break SampleTypeKind::IntUnsigned;
                }
            }
            _ => break SampleTypeKind::Other,
        }
    };

    let field_path = if segments.is_empty() {
        None
    } else {
        Some(format!("{}.{}", root_name, segments.join(".")))
    };
    Ok(SampleTargetSpec {
        query: query.to_owned(),
        field_path,
        name: query.to_owned(),
        address: base_addr.wrapping_add(offset_acc),
        byte_size,
        type_kind: kind,
    })
}

fn read_unknown_value(
    name: &str,
    address: u32,
    size: usize,
    read_memory: &mut dyn FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
) -> VarValue {
    match read_memory(address, size) {
        Ok(bytes) => VarValue {
            name: name.to_owned(),
            type_name: "<unknown>".to_owned(),
            kind: "bytes".to_owned(),
            raw_hex: Some(hex_encode(&bytes)),
            value: None,
            signed: None,
            unsigned: None,
            bits: Some((bytes.len() * 8) as u32),
            pointer_target: None,
            fields: Vec::new(),
            length: None,
            truncated: false,
            enum_name: None,
            optimized_out: false,
            read_error: None,
            address: Some(address),
        },
        Err(err) => VarValue {
            name: name.to_owned(),
            type_name: "<unknown>".to_owned(),
            kind: "unknown".to_owned(),
            raw_hex: None,
            value: None,
            signed: None,
            unsigned: None,
            bits: None,
            pointer_target: None,
            fields: Vec::new(),
            length: None,
            truncated: false,
            enum_name: None,
            optimized_out: false,
            read_error: Some(err.message),
            address: Some(address),
        },
    }
}

// -------------------------------------------------------------------------
// Public data types for variables / stack traces
// -------------------------------------------------------------------------

/// Context required to evaluate a DWARF variable location and read memory.
pub struct VariableReadContext<'a> {
    pub pc: u32,
    pub sp: u32,
    pub frame_pointer: u32,
    pub registers: Option<&'a CoreRegisters>,
    pub cfa: Option<u32>,
    pub depth: u8,
    pub read_memory: &'a mut dyn FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
}

/// Formatted value of a DWARF variable (recursive for structs/arrays/pointers).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VarValue {
    pub name: String,
    pub type_name: String,
    pub kind: String,
    pub raw_hex: Option<String>,
    pub value: Option<String>,
    pub signed: Option<i64>,
    pub unsigned: Option<u64>,
    pub bits: Option<u32>,
    pub pointer_target: Option<Box<VarValue>>,
    pub fields: Vec<VarValue>,
    pub length: Option<usize>,
    pub truncated: bool,
    pub enum_name: Option<String>,
    pub optimized_out: bool,
    pub read_error: Option<String>,
    pub address: Option<u32>,
}

impl VarValue {
    fn optimized_out(name: &str, type_name: Option<String>) -> Self {
        Self {
            name: name.to_owned(),
            type_name: type_name.unwrap_or_else(|| "<optimized_out>".to_owned()),
            kind: "optimized_out".to_owned(),
            raw_hex: None,
            value: None,
            signed: None,
            unsigned: None,
            bits: None,
            pointer_target: None,
            fields: Vec::new(),
            length: None,
            truncated: false,
            enum_name: None,
            optimized_out: true,
            read_error: None,
            address: None,
        }
    }
}

/// One unwound stack frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackFrame {
    pub index: usize,
    pub pc: u32,
    pub function: Option<String>,
    pub location: Option<SourceLocation>,
    pub sp: Option<u32>,
    pub lr: Option<u32>,
    pub method: String,
    pub confidence: String,
    pub warnings: Vec<String>,
}

/// Result of stack unwinding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackTrace {
    pub frames: Vec<StackFrame>,
    pub truncated: bool,
    pub method: String,
    pub confidence: String,
    pub warnings: Vec<String>,
}

// -------------------------------------------------------------------------
// Internal DWARF helpers
// -------------------------------------------------------------------------

#[derive(Clone)]
struct CfiRowRules {
    cfa: gimli::CfaRule<usize>,
    register_rules: [gimli::RegisterRule<usize>; 16],
}

fn reg_val(regs: &[Option<u32>; 16], reg: gimli::Register) -> Option<u64> {
    regs.get(reg.0 as usize).and_then(|v| v.map(u64::from))
}

fn eval_cfa_rule(
    rule: &gimli::CfaRule<usize>,
    regs: &[Option<u32>; 16],
    _read_memory: &mut dyn FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
) -> Option<u32> {
    match rule {
        gimli::CfaRule::RegisterAndOffset { register, offset } => {
            let base = reg_val(regs, *register)?;
            let value = (base as i64).checked_add(*offset)?;
            u32::try_from(value).ok()
        }
        // CFI expression rules (DW_CFA_def_cfa_expression) are uncommon on
        // ARMv7-M and require section context; report unsupported (no panic).
        _ => None,
    }
}

fn eval_register_rule(
    rule: &gimli::RegisterRule<usize>,
    cfa: u32,
    regs: &[Option<u32>; 16],
    read_memory: &mut dyn FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
) -> Option<u32> {
    match rule {
        gimli::RegisterRule::Undefined => None,
        gimli::RegisterRule::SameValue => None,
        gimli::RegisterRule::Offset(offset) => {
            let addr = (i64::from(cfa)).checked_add(*offset)?;
            read_u32_at(u32::try_from(addr).ok()?, read_memory).ok()
        }
        gimli::RegisterRule::ValOffset(offset) => {
            let val = i64::from(cfa).checked_add(*offset)?;
            u32::try_from(val).ok()
        }
        gimli::RegisterRule::Register(reg) => regs.get(reg.0 as usize).and_then(|v| *v),
        // Expression register rules are unsupported in the simplified CFI
        // evaluator; fall back to the frame-pointer heuristic instead.
        _ => None,
    }
}

fn read_u32_at(
    address: u32,
    read_memory: &mut dyn FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
) -> Result<u32, ErrorInfo> {
    let bytes = read_memory(address, 4)?;
    if bytes.len() < 4 {
        return Err(ErrorInfo::internal(format!(
            "内存读取返回长度不足：0x{address:08X} 需要 4 字节"
        )));
    }
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn eval_expr_single_u64(
    bytecode: Reader,
    encoding: gimli::Encoding,
    regs: &[Option<u32>; 16],
    cfa: Option<u32>,
    frame_base: Option<u32>,
    read_memory: &mut dyn FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
) -> Option<u64> {
    let pieces = eval_expr_pieces(bytecode, encoding, regs, cfa, frame_base, read_memory).ok()?;
    let first = pieces.first()?;
    match &first.location {
        gimli::Location::Address { address } => Some(*address),
        gimli::Location::Value { value } => Some(gimli_value_to_u64(*value)),
        gimli::Location::Register { register } => reg_val(regs, *register),
        gimli::Location::Bytes { value } => {
            let slice = value.to_slice().ok()?;
            let mut bytes = [0u8; 8];
            for (i, b) in slice.iter().take(8).enumerate() {
                bytes[i] = *b;
            }
            Some(u64::from_le_bytes(bytes))
        }
        _ => None,
    }
}

fn eval_expr_pieces(
    bytecode: Reader,
    encoding: gimli::Encoding,
    regs: &[Option<u32>; 16],
    cfa: Option<u32>,
    frame_base: Option<u32>,
    read_memory: &mut dyn FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
) -> Result<Vec<gimli::Piece<Reader>>, String> {
    let mut eval = gimli::Evaluation::new(bytecode, encoding);
    let mut result = eval
        .evaluate()
        .map_err(|e| format!("DWARF 表达式求值失败：{e}"))?;
    for _ in 0..64 {
        match result {
            gimli::EvaluationResult::Complete => return Ok(eval.result()),
            gimli::EvaluationResult::RequiresRegister { register, .. } => {
                let val = reg_val(regs, register).unwrap_or(0);
                result = eval
                    .resume_with_register(gimli::Value::Generic(val))
                    .map_err(|e| format!("DWARF RequiresRegister 失败：{e}"))?;
            }
            gimli::EvaluationResult::RequiresMemory { address, size, .. } => {
                let addr = u32::try_from(address)
                    .map_err(|_| format!("DWARF 表达式访问地址越界：0x{address:X}"))?;
                let len = usize::from(size).clamp(1, 8);
                let bytes = read_memory(addr, len)
                    .map_err(|err| format!("DWARF 表达式读内存失败：{}", err.message))?;
                let mut buf = [0u8; 8];
                for (i, b) in bytes.iter().take(8).enumerate() {
                    buf[i] = *b;
                }
                let val = u64::from_le_bytes(buf);
                result = eval
                    .resume_with_memory(gimli::Value::Generic(val))
                    .map_err(|e| format!("DWARF RequiresMemory 失败：{e}"))?;
            }
            gimli::EvaluationResult::RequiresFrameBase => {
                let fb =
                    frame_base.ok_or_else(|| "DWARF 表达式需要 frame_base，但不可得".to_owned())?;
                result = eval
                    .resume_with_frame_base(u64::from(fb))
                    .map_err(|e| format!("DWARF RequiresFrameBase 失败：{e}"))?;
            }
            gimli::EvaluationResult::RequiresCallFrameCfa => {
                let c = cfa.ok_or_else(|| "DWARF 表达式需要 CFA，但不可得".to_owned())?;
                result = eval
                    .resume_with_call_frame_cfa(u64::from(c))
                    .map_err(|e| format!("DWARF RequiresCallFrameCfa 失败：{e}"))?;
            }
            gimli::EvaluationResult::RequiresRelocatedAddress(address) => {
                result = eval
                    .resume_with_relocated_address(address)
                    .map_err(|e| format!("DWARF RequiresRelocatedAddress 失败：{e}"))?;
            }
            gimli::EvaluationResult::RequiresBaseType(_) => {
                result = eval
                    .resume_with_base_type(gimli::ValueType::Generic)
                    .map_err(|e| format!("DWARF RequiresBaseType 失败：{e}"))?;
            }
            gimli::EvaluationResult::RequiresTls(_) => {
                return Err("不支持 TLS DWARF 变量位置".to_owned());
            }
            gimli::EvaluationResult::RequiresAtLocation(_) => {
                return Err("不支持 DW_OP_call 间接位置表达式".to_owned());
            }
            gimli::EvaluationResult::RequiresEntryValue(_) => {
                return Err("不支持 DW_OP_entry_value 位置表达式".to_owned());
            }
            gimli::EvaluationResult::RequiresParameterRef(_) => {
                return Err("不支持 DW_OP_GNU_parameter_ref 位置表达式".to_owned());
            }
            gimli::EvaluationResult::RequiresIndexedAddress { .. } => {
                return Err("不支持 .debug_addr 间接地址表达式".to_owned());
            }
        }
    }
    Err("DWARF 表达式求值超过迭代上限".to_owned())
}

#[allow(clippy::too_many_arguments)]
fn eval_location_attr(
    dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    attr: gimli::AttributeValue<Reader>,
    pc: u64,
    regs: &[Option<u32>; 16],
    cfa: Option<u32>,
    frame_base: Option<u32>,
    read_memory: &mut dyn FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
) -> Result<Option<Vec<gimli::Piece<Reader>>>, String> {
    match attr {
        gimli::AttributeValue::Exprloc(expr) => {
            let pieces =
                eval_expr_pieces(expr.0, unit.encoding(), regs, cfa, frame_base, read_memory)?;
            Ok(Some(pieces))
        }
        other => {
            let loc_iter = dwarf
                .attr_locations(unit, other)
                .map_err(|e| format!("解析 DWARF location list 失败：{e}"))?;
            if let Some(mut iter) = loc_iter {
                while let Some(entry) = iter
                    .next()
                    .map_err(|e| format!("读取 location list 条目失败：{e}"))?
                {
                    if entry.range.begin <= pc && pc < entry.range.end {
                        let pieces = eval_expr_pieces(
                            entry.data.0,
                            unit.encoding(),
                            regs,
                            cfa,
                            frame_base,
                            read_memory,
                        )?;
                        return Ok(Some(pieces));
                    }
                }
                Ok(None)
            } else {
                Err("DW_AT_location 形式既不是 Exprloc 也不是 location list".to_owned())
            }
        }
    }
}

fn eval_frame_base(
    dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    subprogram_offset: gimli::UnitOffset<usize>,
    regs: &[Option<u32>; 16],
    cfa: Option<u32>,
    read_memory: &mut dyn FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
) -> Option<u32> {
    let sub = unit.entry(subprogram_offset).ok()?;
    let attr = sub.attr_value(gimli::DW_AT_frame_base).ok()??;
    let pieces = eval_location_attr(
        dwarf,
        unit,
        attr,
        u64::from(regs[15]? & !1),
        regs,
        cfa,
        None,
        read_memory,
    )
    .ok()??;
    let first = pieces.first()?;
    let value = match &first.location {
        gimli::Location::Address { address } => u32::try_from(*address).ok()?,
        gimli::Location::Register { register } => regs.get(register.0 as usize).and_then(|v| *v)?,
        gimli::Location::Value { value } => u32::try_from(gimli_value_to_u64(*value)).ok()?,
        _ => return None,
    };
    Some(value)
}

fn gimli_value_to_u64(value: gimli::Value) -> u64 {
    match value {
        gimli::Value::Generic(v) => v,
        gimli::Value::I8(v) => v as u64,
        gimli::Value::U8(v) => u64::from(v),
        gimli::Value::I16(v) => v as u64,
        gimli::Value::U16(v) => u64::from(v),
        gimli::Value::I32(v) => v as u64,
        gimli::Value::U32(v) => u64::from(v),
        gimli::Value::I64(v) => v as u64,
        gimli::Value::U64(v) => v,
        gimli::Value::F32(v) => u64::from(v.to_bits()),
        gimli::Value::F64(v) => v.to_bits(),
    }
}

fn unit_has_ranges(dwarf: &gimli::Dwarf<Reader>, unit: &gimli::Unit<Reader>) -> bool {
    let Ok(mut ranges) = dwarf.unit_ranges(unit) else {
        return false;
    };
    matches!(ranges.next(), Ok(Some(_)))
}

fn unit_contains_pc(dwarf: &gimli::Dwarf<Reader>, unit: &gimli::Unit<Reader>, pc: u64) -> bool {
    let Ok(mut ranges) = dwarf.unit_ranges(unit) else {
        return false;
    };
    while let Ok(Some(range)) = ranges.next() {
        if pc >= range.begin && pc < range.end {
            return true;
        }
    }
    false
}

fn die_ranges_contain(
    dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    die: &gimli::DebuggingInformationEntry<'_, '_, Reader>,
    pc: u64,
) -> bool {
    if let Ok(mut ranges) = dwarf.die_ranges(unit, die) {
        while let Ok(Some(range)) = ranges.next() {
            if pc >= range.begin && pc < range.end {
                return true;
            }
        }
    }
    false
}

fn die_name(
    dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    die: &gimli::DebuggingInformationEntry<'_, '_, Reader>,
) -> Option<String> {
    for attr_name in [gimli::DW_AT_linkage_name, gimli::DW_AT_name] {
        if let Ok(Some(attr)) = die.attr_value(attr_name) {
            if let Ok(s) = dwarf.attr_string(unit, attr) {
                if let Ok(text) = s.to_string_lossy() {
                    let text = text.trim().to_owned();
                    if !text.is_empty() {
                        return Some(text);
                    }
                }
            }
        }
    }
    // Follow abstract_origin / specification.
    for ref_attr in [gimli::DW_AT_abstract_origin, gimli::DW_AT_specification] {
        if let Ok(Some(attr)) = die.attr_value(ref_attr) {
            if let Some((target_unit, target_offset)) = resolve_die_ref(dwarf, unit, attr) {
                if let Ok(target_die) = target_unit.entry(target_offset) {
                    if let Some(name) = die_name(dwarf, &target_unit, &target_die) {
                        return Some(name);
                    }
                }
            }
        }
    }
    None
}

fn abstract_attr_value(
    dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    die: &gimli::DebuggingInformationEntry<'_, '_, Reader>,
    attr_name: gimli::DwAt,
) -> Result<Option<gimli::AttributeValue<Reader>>, ErrorInfo> {
    for ref_attr in [gimli::DW_AT_abstract_origin, gimli::DW_AT_specification] {
        if let Ok(Some(attr)) = die.attr_value(ref_attr) {
            if let Some((target_unit, target_offset)) = resolve_die_ref(dwarf, unit, attr) {
                if let Ok(target_die) = target_unit.entry(target_offset) {
                    if let Ok(Some(value)) = target_die.attr_value(attr_name) {
                        return Ok(Some(value));
                    }
                }
            }
        }
    }
    Ok(None)
}

fn resolve_die_ref(
    dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    attr: gimli::AttributeValue<Reader>,
) -> Option<(gimli::Unit<Reader>, gimli::UnitOffset<usize>)> {
    match attr {
        gimli::AttributeValue::UnitRef(offset) => {
            Some((dwarf.unit(unit.header.clone()).ok()?, offset))
        }
        gimli::AttributeValue::DebugInfoRef(offset) => {
            let mut units = dwarf.units();
            while let Ok(Some(header)) = units.next() {
                let start = header.offset().as_debug_info_offset()?.0;
                let len = header.length_including_self();
                if offset.0 >= start && offset.0 < start + len {
                    let die_offset = gimli::UnitOffset(offset.0 - start);
                    let unit = dwarf.unit(header).ok()?;
                    return Some((unit, die_offset));
                }
            }
            None
        }
        _ => None,
    }
}

fn find_subprogram_name(
    dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    pc: u64,
) -> Option<String> {
    let mut entries = unit.entries();
    let mut best: Option<(String, u64)> = None;
    while let Ok(Some((_, entry))) = entries.next_dfs() {
        if entry.tag() != gimli::DW_TAG_subprogram {
            continue;
        }
        if !die_ranges_contain(dwarf, unit, entry, pc) {
            continue;
        }
        if let Some(name) = die_name(dwarf, unit, entry) {
            // Prefer the innermost subprogram (smallest range) when nested.
            let size = entry
                .attr_value(gimli::DW_AT_high_pc)
                .ok()
                .flatten()
                .and_then(|v| match v {
                    gimli::AttributeValue::Udata(size) => Some(size),
                    gimli::AttributeValue::Addr(end) => entry
                        .attr_value(gimli::DW_AT_low_pc)
                        .ok()
                        .flatten()
                        .and_then(|lo| match lo {
                            gimli::AttributeValue::Addr(start) => end.checked_sub(start),
                            _ => None,
                        }),
                    _ => None,
                })
                .unwrap_or(u64::MAX);
            if best.as_ref().is_none_or(|(_, bsize)| size <= *bsize) {
                best = Some((name, size));
            }
        }
    }
    best.map(|(name, _)| name)
}

fn collect_inline_frames(
    dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    pc: u64,
) -> Vec<InlineFrame> {
    let mut raw: Vec<(u64, InlineFrame)> = Vec::new();
    let mut entries = unit.entries();
    while let Ok(Some((_, entry))) = entries.next_dfs() {
        if entry.tag() != gimli::DW_TAG_inlined_subroutine {
            continue;
        }
        if !die_ranges_contain(dwarf, unit, entry, pc) {
            continue;
        }
        let function = die_name(dwarf, unit, entry);
        let call_file = attr_u64(entry, gimli::DW_AT_call_file).unwrap_or(0);
        let call_line = attr_u64(entry, gimli::DW_AT_call_line).unwrap_or(0) as u32;
        let call_col = attr_u64(entry, gimli::DW_AT_call_column).map(|c| c as u32);
        let (file, basename) = resolve_file_index(dwarf, unit, call_file);
        let range_size = entry_range_size(dwarf, unit, entry);
        raw.push((
            range_size,
            InlineFrame {
                function,
                file,
                basename,
                line: call_line,
                column: call_col,
            },
        ));
    }
    raw.sort_by_key(|(size, _)| *size);
    raw.into_iter().map(|(_, frame)| frame).collect()
}

fn entry_range_size(
    dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    entry: &gimli::DebuggingInformationEntry<Reader>,
) -> u64 {
    if let Ok(mut ranges) = dwarf.die_ranges(unit, entry) {
        if let Ok(Some(range)) = ranges.next() {
            return range.end.saturating_sub(range.begin);
        }
    }
    u64::MAX
}

fn attr_u64(entry: &gimli::DebuggingInformationEntry<Reader>, name: gimli::DwAt) -> Option<u64> {
    let attr = entry.attr_value(name).ok()??;
    attr_value_u64(attr)
}

fn attr_value_u64(attr: gimli::AttributeValue<Reader>) -> Option<u64> {
    match attr {
        gimli::AttributeValue::Udata(v) => Some(v),
        gimli::AttributeValue::Sdata(v) => u64::try_from(v).ok(),
        gimli::AttributeValue::Data1(v) => Some(u64::from(v)),
        gimli::AttributeValue::Data2(v) => Some(u64::from(v)),
        gimli::AttributeValue::Data4(v) => Some(u64::from(v)),
        gimli::AttributeValue::Data8(v) => Some(v),
        gimli::AttributeValue::Addr(v) => Some(v),
        _ => None,
    }
}

fn attr_value_to_string(
    dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    attr: gimli::AttributeValue<Reader>,
) -> Option<String> {
    let reader = dwarf.attr_string(unit, attr).ok()?;
    let text = reader.to_string_lossy().ok()?;
    Some(text.into_owned())
}

fn resolve_file_index(
    dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    index: u64,
) -> (String, String) {
    let Some(program) = &unit.line_program else {
        return (format!("file#{index}"), format!("file#{index}"));
    };
    let header = program.header();
    let Some(file) = header.file(index) else {
        return (format!("file#{index}"), format!("file#{index}"));
    };
    let file_name = attr_value_to_string(dwarf, unit, file.path_name()).unwrap_or_default();
    let dir_name = file
        .directory(header)
        .and_then(|d| attr_value_to_string(dwarf, unit, d))
        .unwrap_or_default();
    let joined = join_source_path(&dir_name, &file_name);
    normalize_source_path(&joined)
}

fn join_source_path(dir: &str, file: &str) -> String {
    let file_trim = file.trim();
    let dir_trim = dir.trim();
    if file_trim.is_empty() {
        return dir_trim.to_owned();
    }
    let is_abs = file_trim.starts_with('/')
        || file_trim.starts_with('\\')
        || file_trim.as_bytes().get(1) == Some(&b':');
    if is_abs || dir_trim.is_empty() || dir_trim == "." {
        file_trim.to_owned()
    } else {
        let sep = if dir_trim.ends_with('/') || dir_trim.ends_with('\\') {
            ""
        } else {
            "/"
        };
        format!("{dir_trim}{sep}{file_trim}")
    }
}

fn normalize_source_path(path: &str) -> (String, String) {
    let display = path.trim().replace('\\', "/");
    let display = display.strip_prefix("./").unwrap_or(&display).to_owned();
    let basename = display
        .rsplit('/')
        .next()
        .unwrap_or(display.as_str())
        .to_owned();
    (display, basename)
}

fn line_row_for_pc(
    dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    pc: u64,
) -> Option<SourceLocation> {
    let program = unit.line_program.as_ref()?;
    let header = program.header();
    let mut rows = program.clone().rows();
    let mut best: Option<(u64, u32, u64, Option<u32>)> = None;
    while let Ok(Some((_, row))) = rows.next_row() {
        if row.end_sequence() {
            if let Some((b_addr, ..)) = &best {
                if pc < row.address() && *b_addr <= pc {
                    break;
                }
            }
            best = None;
            continue;
        }
        if row.address() <= pc {
            if let Some(line) = row.line() {
                let column = match row.column() {
                    gimli::ColumnType::Column(col) => u32::try_from(col.get()).ok(),
                    gimli::ColumnType::LeftEdge => None,
                };
                best = Some((row.address(), line.get() as u32, row.file_index(), column));
            }
        } else if best.is_some() {
            break;
        }
    }
    let (_, line, file_index, column) = best?;
    if line == 0 {
        return None;
    }
    let file = header.file(file_index)?;
    let file_name = attr_value_to_string(dwarf, unit, file.path_name()).unwrap_or_default();
    let dir_name = file
        .directory(header)
        .and_then(|d| attr_value_to_string(dwarf, unit, d))
        .unwrap_or_default();
    let joined = join_source_path(&dir_name, &file_name);
    let (display, basename) = normalize_source_path(&joined);
    Some(SourceLocation {
        file: display,
        line,
        column,
        basename,
        function: None,
        inline_frames: Vec::new(),
    })
}

// -------------------------------------------------------------------------
// Variable DIE search & type formatting
// -------------------------------------------------------------------------

struct FoundVariable {
    unit_idx: usize,
    die_offset: gimli::UnitOffset<usize>,
    subprogram_offset: Option<gimli::UnitOffset<usize>>,
}

#[derive(Clone)]
struct TypeRefRaw {
    unit_ref: Option<gimli::UnitOffset<usize>>,
    debug_info_ref: Option<gimli::DebugInfoOffset<usize>>,
}

struct ResolvedTypeRef {
    offset_ref: TypeRefRaw,
    type_name: String,
}

fn find_variable_die(dwarf: &gimli::Dwarf<Reader>, pc: u64, name: &str) -> Option<FoundVariable> {
    let mut units = dwarf.units();
    let mut unit_idx = 0usize;
    let mut best: Option<(u8, FoundVariable)> = None;
    while let Ok(Some(header)) = units.next() {
        let Ok(unit) = dwarf.unit(header) else {
            continue;
        };
        let mut entries = unit.entries();
        let mut depth: i32 = 0;
        let mut subprogram: Option<(i32, gimli::UnitOffset<usize>, bool)> = None;
        while let Ok(Some((delta_depth, entry))) = entries.next_dfs() {
            depth = (depth + delta_depth as i32).max(0);
            if let Some((sp_depth, _, _)) = &subprogram {
                if depth <= *sp_depth {
                    subprogram = None;
                }
            }
            if entry.tag() == gimli::DW_TAG_subprogram {
                let contains = die_ranges_contain(dwarf, &unit, entry, pc);
                subprogram = Some((depth, entry.offset(), contains));
                continue;
            }
            if entry.tag() != gimli::DW_TAG_variable
                && entry.tag() != gimli::DW_TAG_formal_parameter
            {
                continue;
            }
            let Some(var_name) = die_name(dwarf, &unit, entry) else {
                continue;
            };
            if var_name != name {
                continue;
            }
            let (score, sp_offset) = match &subprogram {
                Some((_, offset, contains)) => {
                    if *contains {
                        (100u8, Some(*offset))
                    } else {
                        // Local variable of a different function: ignore.
                        continue;
                    }
                }
                None => (50u8, None),
            };
            let candidate = FoundVariable {
                unit_idx,
                die_offset: entry.offset(),
                subprogram_offset: sp_offset,
            };
            if best.as_ref().is_none_or(|(s, _)| score > *s) {
                best = Some((score, candidate));
            }
        }
        unit_idx += 1;
    }
    best.map(|(_, found)| found)
}

fn resolve_attr_type(
    dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    die: &gimli::DebuggingInformationEntry<'_, '_, Reader>,
) -> Result<Option<ResolvedTypeRef>, ErrorInfo> {
    let Some(attr) = die.attr_value(gimli::DW_AT_type).map_err(|err| {
        ErrorInfo::dwarf_parse_error(format!("读取 DW_AT_type 失败：{err}"), "检查 ELF DWARF")
    })?
    else {
        return Ok(None);
    };
    let offset_ref = match attr {
        gimli::AttributeValue::UnitRef(offset) => TypeRefRaw {
            unit_ref: Some(offset),
            debug_info_ref: None,
        },
        gimli::AttributeValue::DebugInfoRef(offset) => TypeRefRaw {
            unit_ref: None,
            debug_info_ref: Some(offset),
        },
        _ => return Ok(None),
    };
    let Some((tunit, toff)) = get_type_die(dwarf, unit, &offset_ref) else {
        return Ok(None);
    };
    let Ok(tdie) = tunit.entry(toff) else {
        return Ok(None);
    };
    let type_name = describe_type_name(dwarf, &tunit, &tdie);
    Ok(Some(ResolvedTypeRef {
        offset_ref,
        type_name,
    }))
}

fn get_type_die(
    dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    type_ref: &TypeRefRaw,
) -> Option<(gimli::Unit<Reader>, gimli::UnitOffset<usize>)> {
    if let Some(offset) = type_ref.unit_ref {
        return Some((dwarf.unit(unit.header.clone()).ok()?, offset));
    }
    if let Some(offset) = type_ref.debug_info_ref {
        let mut units = dwarf.units();
        while let Ok(Some(header)) = units.next() {
            let start = header.offset().as_debug_info_offset()?.0;
            let len = header.length_including_self();
            if offset.0 >= start && offset.0 < start + len {
                let die_offset = gimli::UnitOffset(offset.0 - start);
                let unit = dwarf.unit(header).ok()?;
                return Some((unit, die_offset));
            }
        }
    }
    None
}

fn describe_type_name(
    dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    die: &gimli::DebuggingInformationEntry<'_, '_, Reader>,
) -> String {
    match die.tag() {
        gimli::DW_TAG_pointer_type => {
            if let Ok(Some(attr)) = die.attr_value(gimli::DW_AT_type) {
                if let Some((tu, toff)) = resolve_die_ref(dwarf, unit, attr) {
                    if let Ok(td) = tu.entry(toff) {
                        let inner = describe_type_name(dwarf, &tu, &td);
                        return format!("{inner}*");
                    }
                }
            }
            "void*".to_owned()
        }
        gimli::DW_TAG_array_type => {
            let inner = match die
                .attr_value(gimli::DW_AT_type)
                .ok()
                .flatten()
                .and_then(|attr| resolve_die_ref(dwarf, unit, attr))
            {
                Some((tu, toff)) => match tu.entry(toff) {
                    Ok(td) => describe_type_name(dwarf, &tu, &td),
                    Err(_) => "void".to_owned(),
                },
                None => "void".to_owned(),
            };
            format!("{inner}[]")
        }
        gimli::DW_TAG_typedef
        | gimli::DW_TAG_const_type
        | gimli::DW_TAG_volatile_type
        | gimli::DW_TAG_restrict_type
        | gimli::DW_TAG_atomic_type => {
            let qualifier = match die.tag() {
                gimli::DW_TAG_const_type => " const",
                gimli::DW_TAG_volatile_type => " volatile",
                _ => "",
            };
            if die.tag() == gimli::DW_TAG_typedef {
                if let Some(name) = die_name(dwarf, unit, die) {
                    return name;
                }
            }
            if let Ok(Some(attr)) = die.attr_value(gimli::DW_AT_type) {
                if let Some((tu, toff)) = resolve_die_ref(dwarf, unit, attr) {
                    if let Ok(td) = tu.entry(toff) {
                        let inner = describe_type_name(dwarf, &tu, &td);
                        return format!("{inner}{qualifier}");
                    }
                }
            }
            die_name(dwarf, unit, die).unwrap_or_else(|| "typedef".to_owned())
        }
        gimli::DW_TAG_structure_type => die_name(dwarf, unit, die)
            .map(|n| format!("struct {n}"))
            .unwrap_or_else(|| "struct <anonymous>".to_owned()),
        gimli::DW_TAG_union_type => die_name(dwarf, unit, die)
            .map(|n| format!("union {n}"))
            .unwrap_or_else(|| "union <anonymous>".to_owned()),
        gimli::DW_TAG_enumeration_type => die_name(dwarf, unit, die)
            .map(|n| format!("enum {n}"))
            .unwrap_or_else(|| "enum".to_owned()),
        _ => die_name(dwarf, unit, die).unwrap_or_else(|| "<unknown>".to_owned()),
    }
}

fn resolve_type_byte_size(
    dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    type_ref: &TypeRefRaw,
) -> Option<usize> {
    let (tunit, toff) = get_type_die(dwarf, unit, type_ref)?;
    let tdie = tunit.entry(toff).ok()?;
    type_byte_size(dwarf, &tunit, &tdie)
}

fn type_byte_size(
    dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    die: &gimli::DebuggingInformationEntry<'_, '_, Reader>,
) -> Option<usize> {
    if let Some(size) = attr_u64(die, gimli::DW_AT_byte_size) {
        return Some(size as usize);
    }
    match die.tag() {
        gimli::DW_TAG_pointer_type => Some(4),
        gimli::DW_TAG_typedef
        | gimli::DW_TAG_const_type
        | gimli::DW_TAG_volatile_type
        | gimli::DW_TAG_restrict_type
        | gimli::DW_TAG_atomic_type => {
            let attr = die.attr_value(gimli::DW_AT_type).ok().flatten()?;
            let (tu, toff) = resolve_die_ref(dwarf, unit, attr)?;
            let td = tu.entry(toff).ok()?;
            type_byte_size(dwarf, &tu, &td)
        }
        gimli::DW_TAG_array_type => {
            let elem_attr = die.attr_value(gimli::DW_AT_type).ok().flatten()?;
            let (eu, eoff) = resolve_die_ref(dwarf, unit, elem_attr)?;
            let ed = eu.entry(eoff).ok()?;
            let elem_size = type_byte_size(dwarf, &eu, &ed)?;
            let count = array_length(dwarf, unit, die)?;
            Some(elem_size.saturating_mul(count))
        }
        gimli::DW_TAG_enumeration_type => {
            let attr = die.attr_value(gimli::DW_AT_type).ok().flatten()?;
            let (tu, toff) = resolve_die_ref(dwarf, unit, attr)?;
            let td = tu.entry(toff).ok()?;
            type_byte_size(dwarf, &tu, &td).or(Some(4))
        }
        _ => Some(4),
    }
}

fn array_length(
    _dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    die: &gimli::DebuggingInformationEntry<'_, '_, Reader>,
) -> Option<usize> {
    let mut total: usize = 1;
    let mut found = false;
    let mut cursor = unit.entries();
    let mut depth: i32 = 0;
    let mut target_depth: Option<i32> = None;
    while let Ok(Some((delta, child))) = cursor.next_dfs() {
        depth = (depth + delta as i32).max(0);
        if child.offset() == die.offset() {
            target_depth = Some(depth);
            continue;
        }
        if let Some(td) = target_depth {
            if depth <= td {
                break;
            }
            if child.tag() == gimli::DW_TAG_subrange_type {
                found = true;
                let count = attr_u64(child, gimli::DW_AT_count)
                    .or_else(|| attr_u64(child, gimli::DW_AT_upper_bound).map(|u| u + 1))
                    .unwrap_or(1) as usize;
                total = total.saturating_mul(count);
            }
        }
    }
    if found {
        Some(total)
    } else {
        Some(0)
    }
}

fn read_typed_value(
    dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    type_ref: &TypeRefRaw,
    name: &str,
    address: u32,
    depth: u8,
    read_memory: &mut dyn FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
) -> Result<VarValue, ErrorInfo> {
    let Some((tunit, toff)) = get_type_die(dwarf, unit, type_ref) else {
        return Ok(read_unknown_value(name, address, 4, read_memory));
    };
    let Ok(tdie) = tunit.entry(toff) else {
        return Ok(read_unknown_value(name, address, 4, read_memory));
    };
    let type_name = describe_type_name(dwarf, &tunit, &tdie);
    let byte_size = type_byte_size(dwarf, &tunit, &tdie)
        .unwrap_or(4)
        .clamp(1, 256);
    let bytes = match read_memory(address, byte_size) {
        Ok(bytes) => bytes,
        Err(err) => {
            return Ok(VarValue {
                name: name.to_owned(),
                type_name,
                kind: "unknown".to_owned(),
                raw_hex: None,
                value: None,
                signed: None,
                unsigned: None,
                bits: None,
                pointer_target: None,
                fields: Vec::new(),
                length: None,
                truncated: false,
                enum_name: None,
                optimized_out: false,
                read_error: Some(err.message),
                address: Some(address),
            });
        }
    };
    format_from_bytes(
        dwarf,
        &tunit,
        type_ref,
        name,
        &bytes,
        Some(address),
        depth,
        read_memory,
    )
}

#[allow(clippy::too_many_arguments)]
fn format_from_bytes(
    dwarf: &gimli::Dwarf<Reader>,
    unit: &gimli::Unit<Reader>,
    type_ref: &TypeRefRaw,
    name: &str,
    bytes: &[u8],
    address: Option<u32>,
    depth: u8,
    read_memory: &mut dyn FnMut(u32, usize) -> Result<Vec<u8>, ErrorInfo>,
) -> Result<VarValue, ErrorInfo> {
    let Some((tunit, toff)) = get_type_die(dwarf, unit, type_ref) else {
        return Ok(VarValue {
            name: name.to_owned(),
            type_name: "<unknown>".to_owned(),
            kind: "bytes".to_owned(),
            raw_hex: Some(hex_encode(bytes)),
            value: None,
            signed: None,
            unsigned: None,
            bits: Some((bytes.len() * 8) as u32),
            pointer_target: None,
            fields: Vec::new(),
            length: None,
            truncated: false,
            enum_name: None,
            optimized_out: false,
            read_error: None,
            address,
        });
    };
    let Ok(tdie) = tunit.entry(toff) else {
        return Ok(unknown_from_bytes(
            name,
            "<unknown>".to_owned(),
            bytes,
            address,
        ));
    };
    let type_name = describe_type_name(dwarf, &tunit, &tdie);

    match tdie.tag() {
        gimli::DW_TAG_typedef
        | gimli::DW_TAG_const_type
        | gimli::DW_TAG_volatile_type
        | gimli::DW_TAG_restrict_type
        | gimli::DW_TAG_atomic_type => {
            let Some(inner_attr) = tdie.attr_value(gimli::DW_AT_type).ok().flatten() else {
                return Ok(unknown_from_bytes(name, type_name, bytes, address));
            };
            let Some(inner_ref) = attr_to_type_ref(inner_attr, &tunit) else {
                return Ok(unknown_from_bytes(name, type_name, bytes, address));
            };
            let mut value = format_from_bytes(
                dwarf,
                &tunit,
                &inner_ref,
                name,
                bytes,
                address,
                depth,
                read_memory,
            )?;
            if value.type_name == "<unknown>"
                || value.type_name.is_empty()
                || tdie.tag() == gimli::DW_TAG_typedef
            {
                value.type_name = type_name;
            }
            Ok(value)
        }
        gimli::DW_TAG_base_type => {
            let encoding = match tdie.attr_value(gimli::DW_AT_encoding).ok().flatten() {
                Some(gimli::AttributeValue::Encoding(enc)) => enc,
                _ => gimli::DW_ATE_unsigned,
            };
            let bits = (bytes.len() * 8) as u32;
            let mut raw = [0u8; 8];
            for (i, b) in bytes.iter().take(8).enumerate() {
                raw[i] = *b;
            }
            let unsigned = u64::from_le_bytes(raw);
            if encoding == gimli::DW_ATE_boolean {
                let truth = bytes.iter().any(|b| *b != 0);
                return Ok(VarValue {
                    name: name.to_owned(),
                    type_name,
                    kind: "bool".to_owned(),
                    raw_hex: Some(hex_encode(bytes)),
                    value: Some(if truth { "true" } else { "false" }.to_owned()),
                    signed: None,
                    unsigned: Some(u64::from(truth)),
                    bits: Some(bits),
                    pointer_target: None,
                    fields: Vec::new(),
                    length: None,
                    truncated: false,
                    enum_name: None,
                    optimized_out: false,
                    read_error: None,
                    address,
                });
            }
            if encoding == gimli::DW_ATE_float {
                let (val, kind) = if bytes.len() == 4 {
                    let v = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                    (format!("{v}"), "float")
                } else if bytes.len() == 8 {
                    let mut b = [0u8; 8];
                    b.copy_from_slice(&bytes[..8]);
                    (format!("{}", f64::from_le_bytes(b)), "double")
                } else {
                    (hex_encode(bytes), "float")
                };
                return Ok(VarValue {
                    name: name.to_owned(),
                    type_name,
                    kind: kind.to_owned(),
                    raw_hex: Some(hex_encode(bytes)),
                    value: Some(val),
                    signed: None,
                    unsigned: None,
                    bits: Some(bits),
                    pointer_target: None,
                    fields: Vec::new(),
                    length: None,
                    truncated: false,
                    enum_name: None,
                    optimized_out: false,
                    read_error: None,
                    address,
                });
            }
            let signed_enc = matches!(encoding, gimli::DW_ATE_signed | gimli::DW_ATE_signed_char);
            if signed_enc {
                let signed = sign_extend(unsigned, bits);
                return Ok(VarValue {
                    name: name.to_owned(),
                    type_name,
                    kind: "int".to_owned(),
                    raw_hex: Some(format!("0x{unsigned:X}")),
                    value: Some(signed.to_string()),
                    signed: Some(signed),
                    unsigned: Some(unsigned),
                    bits: Some(bits),
                    pointer_target: None,
                    fields: Vec::new(),
                    length: None,
                    truncated: false,
                    enum_name: None,
                    optimized_out: false,
                    read_error: None,
                    address,
                });
            }
            Ok(VarValue {
                name: name.to_owned(),
                type_name,
                kind: "uint".to_owned(),
                raw_hex: Some(format!("0x{unsigned:X}")),
                value: Some(unsigned.to_string()),
                signed: None,
                unsigned: Some(unsigned),
                bits: Some(bits),
                pointer_target: None,
                fields: Vec::new(),
                length: None,
                truncated: false,
                enum_name: None,
                optimized_out: false,
                read_error: None,
                address,
            })
        }
        gimli::DW_TAG_pointer_type => {
            let mut raw = [0u8; 8];
            for (i, b) in bytes.iter().take(8).enumerate() {
                raw[i] = *b;
            }
            let ptr = u64::from_le_bytes(raw);
            let mut target_value: Option<Box<VarValue>> = None;
            if depth > 0 && ptr != 0 {
                if let Some(inner_attr) = tdie.attr_value(gimli::DW_AT_type).ok().flatten() {
                    if let Some(inner_ref) = attr_to_type_ref(inner_attr, &tunit) {
                        if let Ok(ptr_u32) = u32::try_from(ptr) {
                            let inner = read_typed_value(
                                dwarf,
                                &tunit,
                                &inner_ref,
                                "*",
                                ptr_u32,
                                depth - 1,
                                read_memory,
                            )?;
                            target_value = Some(Box::new(inner));
                        }
                    }
                }
            }
            Ok(VarValue {
                name: name.to_owned(),
                type_name,
                kind: "pointer".to_owned(),
                raw_hex: Some(format!("0x{ptr:08X}")),
                value: Some(format!("0x{ptr:08X}")),
                signed: None,
                unsigned: Some(ptr),
                bits: Some(32),
                pointer_target: target_value,
                fields: Vec::new(),
                length: None,
                truncated: depth == 0,
                enum_name: None,
                optimized_out: false,
                read_error: None,
                address,
            })
        }
        gimli::DW_TAG_structure_type | gimli::DW_TAG_union_type => {
            let mut fields = Vec::new();
            let truncated = depth == 0;
            if depth > 0 {
                // Collect member DIEs belonging to this struct.
                let mut cursor = tunit.entries();
                let mut current_depth: i32 = 0;
                let mut struct_depth: Option<i32> = None;
                while let Ok(Some((delta, entry))) = cursor.next_dfs() {
                    current_depth = (current_depth + delta as i32).max(0);
                    if entry.offset() == tdie.offset() {
                        struct_depth = Some(current_depth);
                        continue;
                    }
                    let Some(sd) = struct_depth else { continue };
                    if current_depth <= sd {
                        break;
                    }
                    if entry.tag() != gimli::DW_TAG_member {
                        continue;
                    }
                    let field_name =
                        die_name(dwarf, &tunit, entry).unwrap_or_else(|| "<anon>".to_owned());
                    let Some(member_type_attr) = entry.attr_value(gimli::DW_AT_type).ok().flatten()
                    else {
                        continue;
                    };
                    let Some(member_type_ref) = attr_to_type_ref(member_type_attr, &tunit) else {
                        continue;
                    };
                    let member_offset = match entry
                        .attr_value(gimli::DW_AT_data_member_location)
                        .ok()
                        .flatten()
                    {
                        Some(gimli::AttributeValue::Exprloc(expr)) => eval_expr_single_u64(
                            expr.0,
                            tunit.encoding(),
                            &[None; 16],
                            None,
                            None,
                            read_memory,
                        )
                        .unwrap_or(0)
                            as usize,
                        Some(attr) => attr_value_u64(attr).unwrap_or(0) as usize,
                        None => 0,
                    };
                    let member_size = resolve_type_byte_size(dwarf, &tunit, &member_type_ref)
                        .unwrap_or(4)
                        .max(1);
                    let end = member_offset.saturating_add(member_size);
                    if end > bytes.len() {
                        fields.push(VarValue {
                            name: field_name,
                            type_name: "<unknown>".to_owned(),
                            kind: "unknown".to_owned(),
                            raw_hex: None,
                            value: None,
                            signed: None,
                            unsigned: None,
                            bits: None,
                            pointer_target: None,
                            fields: Vec::new(),
                            length: None,
                            truncated: false,
                            enum_name: None,
                            optimized_out: false,
                            read_error: Some(format!(
                                "字段偏移 {member_offset}..{end} 超出结构体大小 {}",
                                bytes.len()
                            )),
                            address: None,
                        });
                        continue;
                    }
                    let field_bytes = &bytes[member_offset..end];
                    let field_addr = address.and_then(|a| a.checked_add(member_offset as u32));
                    let mut field_val = format_from_bytes(
                        dwarf,
                        &tunit,
                        &member_type_ref,
                        &field_name,
                        field_bytes,
                        field_addr,
                        depth - 1,
                        read_memory,
                    )?;
                    field_val.name = field_name;
                    fields.push(field_val);
                }
            }
            Ok(VarValue {
                name: name.to_owned(),
                type_name,
                kind: "struct".to_owned(),
                raw_hex: Some(hex_encode(bytes)),
                value: None,
                signed: None,
                unsigned: None,
                bits: Some((bytes.len() * 8) as u32),
                pointer_target: None,
                fields,
                length: None,
                truncated,
                enum_name: None,
                optimized_out: false,
                read_error: None,
                address,
            })
        }
        gimli::DW_TAG_array_type => {
            let elem_attr = tdie.attr_value(gimli::DW_AT_type).ok().flatten();
            let elem_ref = elem_attr.and_then(|a| attr_to_type_ref(a, &tunit));
            let total_len = array_length(dwarf, &tunit, &tdie).unwrap_or(0);
            let elem_size = elem_ref
                .as_ref()
                .and_then(|r| resolve_type_byte_size(dwarf, &tunit, r))
                .unwrap_or(1)
                .max(1);
            let mut elements = Vec::new();
            let mut truncated = depth == 0 || total_len > MAX_ARRAY_PREVIEW;
            if depth > 0 {
                for idx in 0..total_len.min(MAX_ARRAY_PREVIEW) {
                    let start = idx * elem_size;
                    let end = start + elem_size;
                    if end > bytes.len() {
                        break;
                    }
                    let elem_addr = address.and_then(|a| a.checked_add(start as u32));
                    let elem_val = if let Some(elem_ref) = &elem_ref {
                        format_from_bytes(
                            dwarf,
                            &tunit,
                            elem_ref,
                            &format!("[{idx}]"),
                            &bytes[start..end],
                            elem_addr,
                            depth - 1,
                            read_memory,
                        )?
                    } else {
                        unknown_from_bytes(
                            &format!("[{idx}]"),
                            "<unknown>".to_owned(),
                            &bytes[start..end],
                            elem_addr,
                        )
                    };
                    elements.push(elem_val);
                }
            }
            if total_len <= MAX_ARRAY_PREVIEW && depth > 0 {
                truncated = false;
            }
            Ok(VarValue {
                name: name.to_owned(),
                type_name,
                kind: "array".to_owned(),
                raw_hex: None,
                value: Some(format!("[{total_len}]")),
                signed: None,
                unsigned: None,
                bits: Some((bytes.len() * 8) as u32),
                pointer_target: None,
                fields: elements,
                length: Some(total_len),
                truncated,
                enum_name: None,
                optimized_out: false,
                read_error: None,
                address,
            })
        }
        gimli::DW_TAG_enumeration_type => {
            let underlying = tdie
                .attr_value(gimli::DW_AT_type)
                .ok()
                .flatten()
                .and_then(|a| attr_to_type_ref(a, &tunit));
            let mut base = if let Some(underlying) = &underlying {
                format_from_bytes(
                    dwarf,
                    &tunit,
                    underlying,
                    name,
                    bytes,
                    address,
                    depth,
                    read_memory,
                )?
            } else {
                let mut raw = [0u8; 8];
                for (i, b) in bytes.iter().take(8).enumerate() {
                    raw[i] = *b;
                }
                let v = u64::from_le_bytes(raw);
                VarValue {
                    name: name.to_owned(),
                    type_name: type_name.clone(),
                    kind: "uint".to_owned(),
                    raw_hex: Some(format!("0x{v:X}")),
                    value: Some(v.to_string()),
                    signed: None,
                    unsigned: Some(v),
                    bits: Some((bytes.len() * 8) as u32),
                    pointer_target: None,
                    fields: Vec::new(),
                    length: None,
                    truncated: false,
                    enum_name: None,
                    optimized_out: false,
                    read_error: None,
                    address,
                }
            };
            let enum_val = base.unsigned.or_else(|| base.signed.map(|s| s as u64));
            let mut enum_name = None;
            if let Some(ev) = enum_val {
                // Find enumerator children.
                let mut cursor = tunit.entries();
                let mut current_depth: i32 = 0;
                let mut enum_depth: Option<i32> = None;
                while let Ok(Some((delta, entry))) = cursor.next_dfs() {
                    current_depth = (current_depth + delta as i32).max(0);
                    if entry.offset() == tdie.offset() {
                        enum_depth = Some(current_depth);
                        continue;
                    }
                    let Some(ed) = enum_depth else { continue };
                    if current_depth <= ed {
                        break;
                    }
                    if entry.tag() != gimli::DW_TAG_enumerator {
                        continue;
                    }
                    let Some(const_val) = entry.attr_value(gimli::DW_AT_const_value).ok().flatten()
                    else {
                        continue;
                    };
                    let raw_const = attr_value_u64(const_val).unwrap_or(u64::MAX);
                    let matches = raw_const == ev
                        || (base.signed.is_some() && (raw_const as i64) == (ev as i64));
                    if matches {
                        enum_name = die_name(dwarf, &tunit, entry);
                        break;
                    }
                }
            }
            base.name = name.to_owned();
            base.type_name = type_name;
            base.kind = "enum".to_owned();
            base.enum_name = enum_name;
            base.address = address;
            Ok(base)
        }
        _ => Ok(unknown_from_bytes(name, type_name, bytes, address)),
    }
}

fn attr_to_type_ref(
    attr: gimli::AttributeValue<Reader>,
    _unit: &gimli::Unit<Reader>,
) -> Option<TypeRefRaw> {
    match attr {
        gimli::AttributeValue::UnitRef(offset) => Some(TypeRefRaw {
            unit_ref: Some(offset),
            debug_info_ref: None,
        }),
        gimli::AttributeValue::DebugInfoRef(offset) => Some(TypeRefRaw {
            unit_ref: None,
            debug_info_ref: Some(offset),
        }),
        _ => None,
    }
}

fn unknown_from_bytes(
    name: &str,
    type_name: String,
    bytes: &[u8],
    address: Option<u32>,
) -> VarValue {
    VarValue {
        name: name.to_owned(),
        type_name,
        kind: "bytes".to_owned(),
        raw_hex: Some(hex_encode(bytes)),
        value: None,
        signed: None,
        unsigned: None,
        bits: Some((bytes.len() * 8) as u32),
        pointer_target: None,
        fields: Vec::new(),
        length: None,
        truncated: false,
        enum_name: None,
        optimized_out: false,
        read_error: None,
        address,
    }
}

fn sign_extend(value: u64, bits: u32) -> i64 {
    if bits == 0 || bits >= 64 {
        value as i64
    } else {
        let shift = 64 - bits;
        ((value << shift) as i64) >> shift
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

// -------------------------------------------------------------------------
// Optional MAP file parser (supplementary symbol fallback)
// -------------------------------------------------------------------------

/// Minimal parser for linker MAP files (Keil armlink / GNU ld style).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapFile {
    pub symbols: Vec<Symbol>,
}

/// Parse a MAP file text into a list of symbols.
pub fn parse_map_file(text: &str) -> MapFile {
    let mut symbols = Vec::new();
    for line in text.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.len() < 2 {
            continue;
        }
        // Keil: `helper_compute  0x080001f1  0x00000022  Code  Gb  main.o(i.helper_compute)`
        // GNU:  `0x080001f1  0x00000022  Code  RO  3  .text.helper_compute  main.o`
        let mut address: Option<u32> = None;
        let mut size: u64 = 0;
        let mut name: Option<String> = None;
        let mut kind = SymbolKind::Unknown;
        for (i, tok) in tokens.iter().enumerate() {
            if let Some(hex) = tok.strip_prefix("0x").or_else(|| tok.strip_prefix("0X")) {
                if let Ok(val) = u32::from_str_radix(hex, 16) {
                    if address.is_none() {
                        address = Some(val);
                        if let Some(next) = tokens.get(i + 1) {
                            if let Some(hex2) =
                                next.strip_prefix("0x").or_else(|| next.strip_prefix("0X"))
                            {
                                if let Ok(sz) = u64::from_str_radix(hex2, 16) {
                                    size = sz;
                                }
                            }
                        }
                    }
                    continue;
                }
            }
            if *tok == "Code" || *tok == "Thumb" || *tok == "ARM" {
                kind = SymbolKind::Function;
            } else if (*tok == "Data" || *tok == "RW" || *tok == "ZI")
                && kind == SymbolKind::Unknown
            {
                kind = SymbolKind::Variable;
            }
            if name.is_none()
                && !tok.chars().all(|c| c.is_ascii_digit())
                && !tok.starts_with('.')
                && !matches!(
                    *tok,
                    "Code" | "Data" | "Thumb" | "ARM" | "RO" | "RW" | "ZI" | "Gb" | "Lc" | "De"
                )
                && tok
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_alphabetic() || c == '_')
            {
                name = Some((*tok).to_owned());
            }
        }
        if let (Some(address), Some(name)) = (address, name) {
            if address != 0 {
                symbols.push(Symbol {
                    name,
                    address,
                    size,
                    kind,
                });
            }
        }
    }
    MapFile { symbols }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_path_extracts_basename() {
        let (display, base) = normalize_source_path(r"D:\proj\src\main.c");
        assert_eq!(display, "D:/proj/src/main.c");
        assert_eq!(base, "main.c");
    }

    #[test]
    fn sign_extend_handles_small_widths() {
        assert_eq!(sign_extend(0xFF, 8), -1);
        assert_eq!(sign_extend(0x7F, 8), 127);
        assert_eq!(sign_extend(0xFFFF_FFFF, 32), -1);
    }

    #[test]
    fn map_file_parser_extracts_symbols() {
        let text = "\
    helper_compute  0x080001f1  0x00000022  Code  Gb  main.o(i.helper_compute)
    g_boot_config   0x20000010  0x0000000c  Data  Gb  main.o(.data)
    0x08000215   0x0000009e   Code   RO  5  .text.main   main.o
";
        let map = parse_map_file(text);
        assert!(map
            .symbols
            .iter()
            .any(|s| s.name == "helper_compute" && s.address == 0x0800_01f1));
        assert!(map
            .symbols
            .iter()
            .any(|s| s.name == "g_boot_config" && s.kind == SymbolKind::Variable));
    }

    #[test]
    fn enum_variant_and_type_shape_resolve_rtos_dwarf_metadata() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let rt_elf = load_elf_file(&dir.join("rtthread_fixture.axf")).unwrap();

        assert_eq!(
            rt_elf.enum_variant_value("rt_object_class_type", "RT_Object_Class_Thread"),
            Some(1)
        );
        assert_eq!(
            rt_elf.enum_variant_value("rt_object_class_type", "RT_Object_Class_Mutex"),
            Some(3)
        );
        assert_eq!(
            rt_elf.enum_variant_value("rt_object_class_type", "No_Such_Variant"),
            None
        );
        assert_eq!(rt_elf.enum_variant_value("No_Such_Enum", "X"), None);

        let name_shape = rt_elf.struct_member_type_shape(&["rt_object"], "name");
        assert_eq!(name_shape, Some((gimli::DW_TAG_array_type, Some(32))));
        assert_eq!(rt_elf.struct_member_type_shape(&[], "name"), None);
        assert_eq!(
            rt_elf.struct_member_type_shape(&["rt_object"], "missing"),
            None
        );

        let zp_elf = load_elf_file(&dir.join("zephyr_fixture.axf")).unwrap();
        let prio_via_path =
            zp_elf.struct_member_offset(&["struct k_thread", "k_thread"], "base.prio");
        assert!(prio_via_path.is_some());
        let long_missing = vec!["missing"; 24].join(".");
        assert!(zp_elf
            .struct_member_offset(&["struct k_thread"], &long_missing)
            .is_none());
        let long_existing_root = format!("base.{}", vec!["prio"; 24].join("."));
        assert_eq!(
            zp_elf.struct_member_offset(&["struct k_thread", "k_thread"], &long_existing_root),
            None
        );
    }
}
