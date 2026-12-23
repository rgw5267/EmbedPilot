//! CMSIS-SVD descriptor types and catalog boundary (implementation lands in M2).

use std::path::Path;

use ep_core::ErrorInfo;
use serde::{Deserialize, Serialize};

/// Decoded CMSIS-SVD device description.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SvdDevice {
    pub name: String,
    pub description: Option<String>,
    pub peripherals: Vec<SvdPeripheral>,
}

/// A peripheral entry with a base address and register list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SvdPeripheral {
    pub name: String,
    pub description: Option<String>,
    pub base_address: u32,
    pub registers: Vec<SvdRegister>,
}

/// A memory-mapped register within a peripheral.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SvdRegister {
    pub name: String,
    pub description: Option<String>,
    pub address_offset: u32,
    pub size_bits: u8,
    pub fields: Vec<SvdField>,
}

/// A bit field within a register.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SvdField {
    pub name: String,
    pub bit_offset: u8,
    pub bit_width: u8,
    pub access: Option<String>,
    pub description: Option<String>,
}

/// Port for loading SVD files and looking up peripheral/register descriptors.
/// M2 provides a parser-backed implementation (`svd-parser`).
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
