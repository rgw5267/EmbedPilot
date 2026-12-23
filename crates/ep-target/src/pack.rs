//! CMSIS-Pack index boundary (implementation lands in M1/M2).
//!
//! Probe registry and target registry are intentionally separate: adding a probe
//! never requires adding a target file and vice versa.

use std::path::{Path, PathBuf};

use ep_core::ErrorInfo;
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
    pub ram_size: u32,
}

/// Device descriptor resolved from a CMSIS-Pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CmsisPackDevice {
    pub name: String,
    pub family: Option<String>,
    pub processor: Option<String>,
    pub svd_file: Option<PathBuf>,
    pub flash_algorithms: Vec<FlashAlgorithmRef>,
}

/// Port for discovering installed packs and resolving a device by part name.
/// M1 implements FlashAlgorithm loading for `GD32F30x_DFP`; M2 adds SVD lookup.
pub trait CmsisPackIndex: Send + Sync {
    fn discover(&self, search_paths: &[PathBuf]) -> Result<Vec<CmsisPackId>, ErrorInfo>;
    fn find_device(&self, part: &str) -> Result<Option<CmsisPackDevice>, ErrorInfo>;
    fn resolve_file(&self, pack: &CmsisPackId, relative_path: &Path) -> Result<PathBuf, ErrorInfo>;
}
