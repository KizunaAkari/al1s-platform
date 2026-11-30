mod canonical;
mod compiler;
mod validation;

pub use canonical::{canonical_json, manifest_hash};
pub use compiler::{BlobReference, CompileError, CompiledScript, ScriptVersion, compile};
pub use validation::{Validation, ValidationIssue, validate_script_document};

#[cfg(test)]
#[path = "../../../../../automation-tests/rust/maa_compiler.rs"]
mod parity;
