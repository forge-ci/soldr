//! Native compiler discovery and Cargo workspace preparation.

use soldr_core::core;
use soldr_fetch::fetch;
use soldr_platform as platform;

pub mod cargo_metadata_canonical;
pub mod cargo_metadata_soldr;
pub mod global_upgrade;
pub mod msvc_host;
pub mod native_cc;
pub mod shim_hygiene;
pub mod tools;
