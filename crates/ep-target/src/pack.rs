//! CMSIS-Pack (`.pdsc`) parsing and target-part to SVD resolution.
//!
//! Exact part matching only: if the requested part is not explicitly declared
//! in a PDSC we never silently fall back to another density SVD (for example
//! `GD32F30x_CL.svd` or `GD32F30x_XD.svd`).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use ep_core::ErrorInfo;
use roxmltree::{Document, Node};
use serde::{Deserialize, Serialize};

/// Identifier of a CMSIS-Pack (for example `GD32F30x_DFP`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CmsisPackId {
    pub vendor: String,
    pub name: String,
    pub version: Option<String>,
}

/// Flash algorithm reference provided by a device description.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlashAlgorithmRef {
    pub name: String,
    pub file: PathBuf,
    pub start: Option<u32>,
    pub size: Option<u32>,
    pub ram_size: u32,
}

/// Memory region declared in a PDSC `<device>` block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PdscMemory {
    pub id: String,
    pub start: u32,
    pub size: u32,
    pub startup: bool,
    pub default: bool,
}

/// Device descriptor resolved from a CMSIS-Pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CmsisPackDevice {
    pub name: String,
    pub family: Option<String>,
    pub processor: Option<String>,
    pub svd_file: Option<PathBuf>,
    pub flash_algorithms: Vec<FlashAlgorithmRef>,
    #[serde(default)]
    pub memories: Vec<PdscMemory>,
}

/// Parsed PDSC document (device lookup is exact, case-insensitive).
#[derive(Debug, Clone)]
pub struct PdscIndex {
    pub path: PathBuf,
    pub vendor: String,
    pub pack_name: String,
    pub version: Option<String>,
    devices: HashMap<String, CmsisPackDevice>,
}

impl PdscIndex {
    /// Parse a `.pdsc` file from disk.
    pub fn parse_file(path: &Path) -> Result<Self, ErrorInfo> {
        let bytes = fs::read(path).map_err(|err| {
            ErrorInfo::svd_not_found(
                format!("无法读取 PDSC 文件 `{}`：{err}", path.display()),
                "检查 EMBEDPILOT_CMSIS_PACK_DIR 或 --svd 参数",
            )
        })?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|err| ErrorInfo::svd_parse_error(format!("PDSC 文件不是合法 UTF-8：{err}")))?;
        Self::parse_str(path, text)
    }

    /// Parse PDSC XML text.
    pub fn parse_str(path: &Path, text: &str) -> Result<Self, ErrorInfo> {
        let cleaned = strip_bom_and_leading_ws(text);
        let doc = Document::parse(cleaned)
            .map_err(|err| ErrorInfo::svd_parse_error(format!("PDSC XML 解析失败：{err}")))?;
        let root = doc.root_element();
        let vendor = child_text(root, "vendor").unwrap_or_default();
        let pack_name = child_text(root, "name").unwrap_or_default();
        let version = root
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "releases")
            .and_then(|rel| {
                rel.children()
                    .find(|n| n.is_element() && n.tag_name().name() == "release")
            })
            .and_then(|r| r.attribute("version"))
            .map(str::to_owned);

        let mut devices = HashMap::new();
        if let Some(devices_node) = root
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "devices")
        {
            collect_devices(devices_node, None, None, &mut devices)?;
        }

        Ok(Self {
            path: path.to_path_buf(),
            vendor,
            pack_name,
            version,
            devices,
        })
    }

    /// Exact (case-insensitive) part lookup.
    pub fn find_device(&self, part: &str) -> Option<&CmsisPackDevice> {
        self.devices.get(&part.trim().to_ascii_lowercase())
    }

    /// All device names declared in this PDSC.
    pub fn device_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.devices.values().map(|d| d.name.clone()).collect();
        names.sort();
        names
    }

    /// Resolve the SVD path for an exact part. Returns `SVD_NOT_FOUND` when the
    /// part is missing or has no `<debug svd="..."/>` declaration.
    pub fn resolve_svd_for_part(&self, part: &str) -> Result<PathBuf, ErrorInfo> {
        let Some(device) = self.find_device(part) else {
            let mut candidates = self.device_names();
            candidates.truncate(8);
            return Err(ErrorInfo::svd_not_found(
                format!(
                    "PDSC `{}` 中未找到精确匹配的器件 `{part}`（不会自动混用其他密度 SVD；候选示例：{}）",
                    self.path.display(),
                    if candidates.is_empty() {
                        "无".to_owned()
                    } else {
                        candidates.join(", ")
                    }
                ),
                "用 --svd 显式指定匹配的 SVD 文件，或设置环境变量 EMBEDPILOT_SVD",
            ));
        };
        let Some(rel) = &device.svd_file else {
            return Err(ErrorInfo::svd_not_found(
                format!("器件 `{part}` 在 PDSC 中没有 <debug svd=\"...\"/> 声明"),
                "用 --svd 显式指定 SVD 文件，或设置环境变量 EMBEDPILOT_SVD",
            ));
        };
        let base_dir = self.path.parent().unwrap_or_else(|| Path::new("."));
        let svd_path = if rel.is_absolute() {
            rel.clone()
        } else {
            base_dir.join(rel)
        };
        if !svd_path.is_file() {
            return Err(ErrorInfo::svd_not_found(
                format!(
                    "器件 `{part}` 映射的 SVD 文件不存在：`{}`",
                    svd_path.display()
                ),
                "检查 CMSIS-Pack 是否完整解压，或用 --svd 显式指定 SVD 文件",
            ));
        }
        Ok(svd_path)
    }
}

/// Implement the M0 [`CmsisPackIndex`] port on top of parsed PDSC files.
pub trait CmsisPackIndex: Send + Sync {
    fn discover(&self, search_paths: &[PathBuf]) -> Result<Vec<CmsisPackId>, ErrorInfo>;
    fn find_device(&self, part: &str) -> Result<Option<CmsisPackDevice>, ErrorInfo>;
    fn resolve_file(&self, pack: &CmsisPackId, relative_path: &Path) -> Result<PathBuf, ErrorInfo>;
}

fn collect_devices(
    node: Node<'_, '_>,
    inherited_family: Option<String>,
    inherited_processor: Option<String>,
    out: &mut HashMap<String, CmsisPackDevice>,
) -> Result<(), ErrorInfo> {
    for child in node.children().filter(Node::is_element) {
        match child.tag_name().name() {
            "device" => {
                let Some(dname) = child.attribute("Dname").map(str::trim) else {
                    continue;
                };
                if dname.is_empty() {
                    continue;
                }
                let family = child
                    .attribute("Dfamily")
                    .map(str::to_owned)
                    .or_else(|| inherited_family.clone());
                let processor = child
                    .children()
                    .find(|n| n.is_element() && n.tag_name().name() == "processor")
                    .and_then(|p| p.attribute("Dcore"))
                    .map(str::to_owned)
                    .or_else(|| inherited_processor.clone());
                let mut svd_file = None;
                let mut flash_algorithms = Vec::new();
                let mut memories = Vec::new();

                for element in child.children().filter(Node::is_element) {
                    match element.tag_name().name() {
                        "debug" => {
                            if let Some(svd) = element.attribute("svd").map(str::trim) {
                                if !svd.is_empty() {
                                    svd_file = Some(PathBuf::from(svd));
                                }
                            }
                        }
                        "memory" => {
                            let id = element.attribute("id").unwrap_or("").trim().to_owned();
                            let start = parse_attr_u32(element, "start", dname)?;
                            let size = parse_attr_u32(element, "size", dname)?;
                            let startup = element.attribute("startup") == Some("1");
                            let default = element.attribute("default") == Some("1");
                            memories.push(PdscMemory {
                                id,
                                start,
                                size,
                                startup,
                                default,
                            });
                        }
                        "algorithm" => {
                            let name = element.attribute("name").unwrap_or("").trim().to_owned();
                            if name.is_empty() {
                                continue;
                            }
                            let start = element
                                .attribute("start")
                                .and_then(|v| parse_u32_literal(v).ok());
                            let size = element
                                .attribute("size")
                                .and_then(|v| parse_u32_literal(v).ok());
                            flash_algorithms.push(FlashAlgorithmRef {
                                name: name.clone(),
                                file: PathBuf::from(name),
                                start,
                                size,
                                ram_size: 0,
                            });
                        }
                        _ => {}
                    }
                }

                let descriptor = CmsisPackDevice {
                    name: dname.to_owned(),
                    family,
                    processor,
                    svd_file,
                    flash_algorithms,
                    memories,
                };
                out.insert(dname.to_ascii_lowercase(), descriptor);
            }
            "family" | "subFamily" => {
                let family = child
                    .attribute("Dfamily")
                    .or_else(|| child.attribute("DsubFamily"))
                    .map(str::to_owned)
                    .or_else(|| inherited_family.clone());
                let processor = child
                    .children()
                    .find(|n| n.is_element() && n.tag_name().name() == "processor")
                    .and_then(|p| p.attribute("Dcore"))
                    .map(str::to_owned)
                    .or_else(|| inherited_processor.clone());
                collect_devices(child, family, processor, out)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn parse_attr_u32(node: Node<'_, '_>, attr: &str, context: &str) -> Result<u32, ErrorInfo> {
    let raw = node.attribute(attr).ok_or_else(|| {
        ErrorInfo::svd_parse_error(format!("PDSC 器件 `{context}` 的 <memory> 缺少 `{attr}`"))
    })?;
    parse_u32_literal(raw).map_err(|err| {
        ErrorInfo::svd_parse_error(format!(
            "PDSC 器件 `{context}` 的 <memory {attr}> 无效：{err}"
        ))
    })
}

fn child_text(node: Node<'_, '_>, tag: &str) -> Option<String> {
    node.children()
        .find(|child| child.is_element() && child.tag_name().name() == tag)
        .and_then(|child| child.text())
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

fn strip_bom_and_leading_ws(text: &str) -> &str {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    text.trim_start_matches(|ch: char| ch.is_whitespace())
}

fn parse_u32_literal(input: &str) -> Result<u32, String> {
    let cleaned: String = input.trim().chars().filter(|ch| *ch != '_').collect();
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
    cleaned
        .parse::<u32>()
        .map_err(|err| format!("invalid decimal literal `{input}`: {err}"))
}

fn collect_pdsc_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 4 || out.len() >= 64 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();
    for path in paths {
        if path.is_file() {
            if path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("pdsc"))
            {
                out.push(path);
                if out.len() >= 64 {
                    return;
                }
            }
        } else if path.is_dir() {
            collect_pdsc_files(&path, depth + 1, out);
        }
    }
}

fn pack_dirs_from_env() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(raw) = std::env::var("EMBEDPILOT_CMSIS_PACK_DIR") {
        for part in std::env::split_paths(&raw) {
            if !part.as_os_str().is_empty() {
                dirs.push(part);
            }
        }
    }
    dirs
}

/// Resolve an SVD file path from explicit `--svd`, `EMBEDPILOT_SVD`, or a
/// CMSIS-Pack PDSC matched by exact target part.
///
/// Returns `SVD_NOT_FOUND` (exit 2) with actionable guidance when no exact
/// match is available; never falls back to a different density SVD.
pub fn resolve_svd_path(
    explicit_svd: Option<&Path>,
    target_part: Option<&str>,
) -> Result<PathBuf, ErrorInfo> {
    if let Some(path) = explicit_svd {
        if path.is_file() {
            return Ok(path.to_path_buf());
        }
        return Err(ErrorInfo::svd_not_found(
            format!("指定的 SVD 文件不存在：`{}`", path.display()),
            "检查 --svd 路径，或设置环境变量 EMBEDPILOT_SVD",
        ));
    }
    if let Ok(env_svd) = std::env::var("EMBEDPILOT_SVD") {
        let trimmed = env_svd.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            if path.is_file() {
                return Ok(path);
            }
            return Err(ErrorInfo::svd_not_found(
                format!(
                    "环境变量 EMBEDPILOT_SVD 指向的文件不存在：`{}`",
                    path.display()
                ),
                "修正 EMBEDPILOT_SVD，或用 --svd 显式指定 SVD 文件",
            ));
        }
    }

    let dirs = pack_dirs_from_env();
    if dirs.is_empty() {
        return Err(ErrorInfo::svd_not_found(
            "未指定 SVD 文件，且未设置 EMBEDPILOT_CMSIS_PACK_DIR / EMBEDPILOT_SVD",
            "用 --svd <FILE> 指定 SVD 文件，或设置环境变量 EMBEDPILOT_SVD / EMBEDPILOT_CMSIS_PACK_DIR",
        ));
    }

    let part = target_part.unwrap_or("GD32F303VE");
    let mut pdsc_files = Vec::new();
    for dir in &dirs {
        if dir.is_file()
            && dir
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("pdsc"))
        {
            pdsc_files.push(dir.clone());
        } else if dir.is_dir() {
            collect_pdsc_files(dir, 0, &mut pdsc_files);
        }
    }

    let mut last_error = None;
    for pdsc_path in &pdsc_files {
        match PdscIndex::parse_file(pdsc_path) {
            Ok(index) => {
                if index.find_device(part).is_some() {
                    return index.resolve_svd_for_part(part);
                }
                last_error = Some(ErrorInfo::svd_not_found(
                    format!(
                        "在 PDSC `{}` 中未找到精确匹配的器件 `{part}`（不会自动混用其他密度 SVD）",
                        pdsc_path.display()
                    ),
                    "用 --svd <FILE> 显式指定 SVD 文件，或设置环境变量 EMBEDPILOT_SVD",
                ));
            }
            Err(err) => {
                last_error = Some(err);
            }
        }
    }

    Err(last_error.unwrap_or_else(|| {
        ErrorInfo::svd_not_found(
            format!(
                "在 EMBEDPILOT_CMSIS_PACK_DIR 中未找到可匹配 `{part}` 的 PDSC/SVD",
            ),
            "用 --svd <FILE> 指定 SVD 文件，或设置环境变量 EMBEDPILOT_SVD / EMBEDPILOT_CMSIS_PACK_DIR",
        )
    }))
}

/// Simple directory-backed pack index used by [`CmsisPackIndex`] consumers.
#[derive(Debug, Default)]
pub struct DirectoryPackIndex {
    search_paths: Vec<PathBuf>,
}

impl CmsisPackIndex for DirectoryPackIndex {
    fn discover(&self, search_paths: &[PathBuf]) -> Result<Vec<CmsisPackId>, ErrorInfo> {
        let mut files = Vec::new();
        for dir in search_paths {
            if dir.is_dir() {
                collect_pdsc_files(dir, 0, &mut files);
            }
        }
        let mut packs = Vec::new();
        for file in files {
            if let Ok(index) = PdscIndex::parse_file(&file) {
                packs.push(CmsisPackId {
                    vendor: index.vendor,
                    name: index.pack_name,
                    version: index.version,
                });
            }
        }
        Ok(packs)
    }

    fn find_device(&self, part: &str) -> Result<Option<CmsisPackDevice>, ErrorInfo> {
        let mut files = Vec::new();
        for dir in &self.search_paths {
            if dir.is_dir() {
                collect_pdsc_files(dir, 0, &mut files);
            }
        }
        for file in files {
            if let Ok(index) = PdscIndex::parse_file(&file) {
                if let Some(device) = index.find_device(part) {
                    return Ok(Some(device.clone()));
                }
            }
        }
        Ok(None)
    }

    fn resolve_file(
        &self,
        _pack: &CmsisPackId,
        relative_path: &Path,
    ) -> Result<PathBuf, ErrorInfo> {
        for dir in &self.search_paths {
            let candidate = dir.join(relative_path);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
        Err(ErrorInfo::svd_not_found(
            format!(
                "在已配置 Pack 目录中找不到文件 `{}`",
                relative_path.display()
            ),
            "检查 EMBEDPILOT_CMSIS_PACK_DIR",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdsc_exact_part_lookup_does_not_fallback_to_other_density() {
        let pdsc = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/GigaDevice.GD32F30x_DFP.pdsc");
        let index = PdscIndex::parse_file(&pdsc).unwrap();
        let dev = index.find_device("gd32f303ve").unwrap();
        assert_eq!(dev.name, "GD32F303VE");
        assert_eq!(
            dev.svd_file.as_deref(),
            Some(Path::new("SVD/GD32F30x_HD.svd"))
        );
        assert_eq!(dev.memories.len(), 2);
        let flash = dev.memories.iter().find(|m| m.id == "IROM1").unwrap();
        assert_eq!(flash.start, 0x0800_0000);
        assert_eq!(flash.size, 0x0008_0000);

        let err = index.resolve_svd_for_part("GD32F303ZZ").unwrap_err();
        assert_eq!(err.code, ep_core::codes::SVD_NOT_FOUND);
        assert_eq!(err.exit_code().as_i32(), 2);
    }
}
