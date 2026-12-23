//! EmbedPilot target semantics crate.
//!
//! M0 only fixes module boundaries and data contracts for M1/M2 work:
//! - [`elf`]: ELF/DWARF symbols, source locations and image freshness
//! - [`svd`]: CMSIS-SVD device/peripheral/register/field descriptors
//! - [`pack`]: CMSIS-Pack discovery and device/flash-algorithm lookup
//! - [`fault`]: Cortex-M HardFault decoding and ranked hypotheses
//!
//! No parser or fake implementation is provided in M0 by design.

pub mod elf;
pub mod fault;
pub mod pack;
pub mod svd;

pub use elf::{ElfImageInfo, ElfLoader, ElfSymbolSource, SourceLocation, Symbol, SymbolKind};
pub use fault::{FaultDecoder, FaultHypothesis, FaultReport};
pub use pack::{CmsisPackDevice, CmsisPackId, CmsisPackIndex, FlashAlgorithmRef};
pub use svd::{SvdCatalog, SvdDevice, SvdField, SvdPeripheral, SvdRegister};
