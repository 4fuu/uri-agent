//! Compatibility re-export of `uat_core` for dependents of the `uat` CLI package.
//!
//! This package carries the CLI's MITNC-1.0 license (`LICENSE`). Consumers who
//! want the permissively licensed library should depend on the `uat-core`
//! package (MIT OR Apache-2.0) and import `uat_core` directly.

pub use uat_core::*;

mod uat_docs;

pub mod builtins {
    pub use crate::uat_docs::docs_output;
    pub use uat_core::builtins::*;
}
