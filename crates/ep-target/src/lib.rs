//! EmbedPilot target semantics crate.
//!
//! Pure target-side analysis with no hardware access:
//! - [`elf`]: ELF/DWARF symbols, source locations, variables, CFI unwind and flash comparison
//! - [`svd`]: CMSIS-SVD device/peripheral/register/field descriptors, `derivedFrom` flattening and decoding
//! - [`pack`]: CMSIS-Pack `.pdsc` parsing and exact-part SVD resolution
//! - [`fault`]: Cortex-M HardFault bit decoding, exception frame extraction and ranked hypotheses

pub mod elf;
pub mod fault;
pub mod hex;
pub mod pack;
pub mod rtos;
pub mod svd;

pub use elf::{
    decode_sample_scalar, elf_flash_load_ranges, load_elf_file, parse_elf_bytes, parse_map_file,
    AddressResolution, DefaultElfLoader, DwarfStructLayout, ElfFlashSegment, ElfImageInfo,
    ElfLoader, ElfMatchReport, ElfSymbolSource, FirstMismatch, InlineFrame, LoadedElf, MapFile,
    SampleTargetSpec, SampleTypeKind, SourceLocation, StackFrame, StackTrace, Symbol, SymbolKind,
    VarValue, VariableReadContext, DEFAULT_VAR_DEPTH, MAX_ARRAY_PREVIEW, MAX_STACK_FRAMES,
    MAX_VAR_DEPTH,
};
pub use fault::{
    diagnose_fault, is_exc_return, DecodedFaultRegisters, DefaultFaultDecoder, ExceptionFrameInfo,
    ExceptionInfo, FaultBit, FaultDecoder, FaultDiagnosis, FaultDiagnosisInput, FaultHypothesis,
    FaultLocation, FaultReport, NextAction, ScsSnapshot,
};
pub use hex::intel_hex_data_ranges;
pub use pack::{
    resolve_svd_path, CmsisPackDevice, CmsisPackId, CmsisPackIndex, DirectoryPackIndex,
    FlashAlgorithmRef, PdscIndex, PdscMemory,
};
pub use rtos::{
    correlate_fault_task, snapshot_rtos, FreeRtosProvider, RtThreadProvider, RtosFaultCorrelation,
    RtosFaultTask, RtosFilter, RtosKind, RtosProvider, RtosReport, RtosTask, Rtx5Provider,
    ThreadXProvider, ZephyrProvider,
};
pub use svd::{
    decode_register, find_peripheral, find_register, list_peripherals, load_svd_file,
    lookup_address, parse_svd_bytes, parse_svd_str, AddressLookup, DecodedField, DecodedRegister,
    DefaultSvdCatalog, PeripheralSummary, SvdAddressBlock, SvdCatalog, SvdDevice, SvdEnumValue,
    SvdField, SvdPeripheral, SvdRegister,
};
