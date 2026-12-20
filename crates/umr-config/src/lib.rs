//! JSONC configuration loading, saving and validation for UMR.

pub mod jsonc;
pub mod registry_io;
pub mod schema;

pub use jsonc::{
    extract_comments, parse_jsonc, stringify_jsonc, stringify_jsonc_with_comments, JsoncComments,
    PathSegment,
};
pub use registry_io::{
    load_registry, save_registry, serialize_registry, validate_registry_text,
    validate_registry_text_errors,
};
pub use schema::{generate_schema_value, validate_schema};
