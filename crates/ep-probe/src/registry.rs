//! Backend registry: the single registration entry point for probe factories.
//!
//! M1 registers `ProbeRsBackendFactory` and `OpenOcdBackendFactory` here without
//! touching daemon or CLI business logic.

use std::collections::HashMap;

use ep_core::{BackendKind, ErrorInfo};

use crate::backend::{BackendFactory, ProbeBackend, ProbeDescriptor, ProbeSelector};
use crate::fake::FakeBackendFactory;
use crate::jlink::JLinkGdbServerFactory;
use crate::openocd::OpenOcdFactory;
use crate::probers::ProbeRsBackendFactory;

/// Registry of probe backend factories keyed by [`BackendKind`].
pub struct BackendRegistry {
    factories: HashMap<BackendKind, Box<dyn BackendFactory>>,
}

impl BackendRegistry {
    pub fn new() -> Self {
        Self {
            factories: HashMap::new(),
        }
    }

    pub fn register(&mut self, factory: Box<dyn BackendFactory>) {
        self.factories.insert(factory.backend_kind(), factory);
    }

    pub fn get(&self, kind: BackendKind) -> Option<&dyn BackendFactory> {
        self.factories.get(&kind).map(|boxed| boxed.as_ref())
    }

    pub fn describe(&self, kind: BackendKind) -> Option<ProbeDescriptor> {
        self.get(kind).map(|factory| factory.describe_probe())
    }

    /// Open a backend session. Unregistered kinds return a structured
    /// `BACKEND_UNIMPLEMENTED` error (exit code 2) instead of panicking.
    pub fn open(
        &self,
        kind: BackendKind,
        selector: &ProbeSelector,
    ) -> Result<Box<dyn ProbeBackend>, ErrorInfo> {
        match self.get(kind) {
            Some(factory) => factory.open(selector),
            None => Err(ErrorInfo::backend_unimplemented(kind.as_str())),
        }
    }

    pub fn registered_kinds(&self) -> Vec<BackendKind> {
        let mut kinds: Vec<BackendKind> = self.factories.keys().copied().collect();
        kinds.sort_by_key(|kind| kind.as_str());
        kinds
    }
}

impl Default for BackendRegistry {
    /// Default M1 registry: fake simulator, probe-rs (CMSIS-DAP), J-Link GDB
    /// Server (official driver) and OpenOCD fallback.
    fn default() -> Self {
        let mut registry = Self::new();
        registry.register(Box::new(FakeBackendFactory::new()));
        registry.register(Box::new(ProbeRsBackendFactory::new()));
        registry.register(Box::new(JLinkGdbServerFactory::new()));
        registry.register(Box::new(OpenOcdFactory::new()));
        registry
    }
}
