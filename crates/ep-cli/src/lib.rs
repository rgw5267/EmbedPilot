//! EmbedPilot CLI (`embedpilot`) library entry point.
//!
//! The CLI is a thin shell over `ep-daemon`: it parses intent-level commands,
//! routes every operation through the daemon facade, renders JSON or human
//! output and maps structured errors to the fixed exit-code contract.

pub mod args;
pub mod run;
pub mod setup;
pub mod skill_install;

pub use run::run_with_args;
