//! Consolidated integration test binary.
//!
//! Keeping all integration suites in one crate lets Cargo compile and link a
//! single integration test executable instead of seven separate binaries.

mod cli;
mod federation;
mod golden;
#[cfg(all(feature = "serve", feature = "http"))]
mod http_federation;
#[cfg(all(feature = "serve", feature = "http"))]
mod http_insert;
#[cfg(all(feature = "serve", feature = "http"))]
mod http_keys;
#[cfg(all(feature = "serve", feature = "http"))]
mod https_federation;
mod openclaw_live;
