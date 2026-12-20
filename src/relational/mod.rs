//! Tables, rows and indexes, stored as keys and values in the B-tree.

pub(crate) mod catalog;
mod key;
mod row;
pub mod rows;
mod table;
mod value;

pub use catalog::{create_index, create_table, drop_index, drop_table, find_table, list_tables};
pub(crate) use key::encode_value;
pub use key::{decode_key, encode_key, prefix_range};
pub use row::{Row, decode_row, encode_row};
pub use table::{Column, Index, Table, Type};
pub use value::Value;
