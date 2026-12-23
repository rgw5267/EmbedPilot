//! ELF/DWARF symbol and source-location boundary (implementation lands in M2).
//!
//! M0 only defines the types and ports; there is intentionally no parser or
//! placeholder implementation here. M2 will add `object` + `gimli` adapters behind
//! these traits so daemon logic never depends on parser crate types.

use std::path::{Path, PathBuf};

use ep_core::{ErrorInfo, SessionId};
use serde::{Deserialize, Serialize};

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

/// Mapping from a code address to a source location.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceLocation {
    pub file: String,
    pub line: u32,
    pub column: Option<u32>,
}

/// Identity of an ELF image used for freshness checks against the flashed binary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElfImageInfo {
    pub path: PathBuf,
    pub build_id: Option<String>,
    pub sha256: Option<String>,
    pub generated_at: Option<String>,
}

/// Query port over a loaded ELF/DWARF image.
pub trait ElfSymbolSource: Send + Sync {
    fn image_info(&self) -> &ElfImageInfo;

    /// Resolve a symbol by name (function or variable).
    fn find_symbol(&self, name: &str) -> Result<Option<Symbol>, ErrorInfo>;

    /// Resolve an instruction address to a source file/line.
    fn address_to_location(&self, address: u32) -> Result<Option<SourceLocation>, ErrorInfo>;
}

/// Loader port for ELF images. Implemented in M2 with `object` + `gimli`.
pub trait ElfLoader: Send + Sync {
    fn load(&self, path: &Path) -> Result<Box<dyn ElfSymbolSource>, ErrorInfo>;

    /// Freshness check between an ELF file and the firmware hash captured for a session.
    fn matches_flashed_image(
        &self,
        path: &Path,
        session_id: &SessionId,
        flashed_sha256: &str,
    ) -> Result<bool, ErrorInfo>;
}
