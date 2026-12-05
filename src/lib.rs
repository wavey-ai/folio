//! Convert nested documents into flat leaf rows with explicit tree links.

#[cfg(any(all(target_arch = "wasm32", feature = "wasm"), test))]
mod compact;
mod graph;
mod hash;
#[cfg(not(target_arch = "wasm32"))]
pub mod lake;
mod mapper;
mod redactor;
mod replacer;
mod search;
mod sql;

#[cfg(feature = "xml")]
mod xml;

#[cfg(all(target_arch = "wasm32", feature = "wasm"))]
mod wasm;

pub use graph::Graph;
pub use hash::{h64, norm_value_hash, normalize_value, record_rid_from_hex, value_hash};
#[cfg(not(target_arch = "wasm32"))]
pub use lake::DirectLakeWriter;
#[cfg(all(not(target_arch = "wasm32"), feature = "parquet"))]
pub use lake::parquet_out::ParquetLakeWriter;
pub use mapper::{ColumnOverride, Config, DataType, Leaf, LeafRef, Mapper, Substitution};
pub use redactor::redact;
pub use replacer::Replacer;
pub use search::{SearchResult, TrigramIndex};
pub use sql::{
    InsertSqlWriter, LakeConfig, SqlLayout, SqlWriter, TypedLeavesWriter, leaves_to_insert_sql,
    leaves_to_sql,
};

#[cfg(feature = "xml")]
pub use xml::xml_to_json;
