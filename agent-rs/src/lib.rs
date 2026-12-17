//! BlockNexus Rust Agent — library + binary crate.
//!
//! M1 exposes the transport/crypto/protocol pieces as a library so protocol
//! conformance and integration tests can exercise the same code as the binary.

pub mod agent;
pub mod config;
pub mod crypto;
pub mod http;
pub mod instance;
pub mod java;
pub mod protocol;
pub mod system;
pub mod transport;
