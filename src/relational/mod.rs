//! Tables, rows and indexes, stored as keys and values in the B-tree.

pub(crate) mod catalog;
mod key;
mod row;
pub mod rows;
mod table;
mod value;

pub use catalog::{
    NewForeignKey, add_foreign_key, create_index, create_table, drop_index, drop_table,
    drop_tables, find_table, list_tables,
};
pub(crate) use key::encode_value;
pub use key::{decode_key, encode_key, prefix_range};
pub use row::{Row, decode_row, encode_row};
pub use table::{Column, ForeignKey, Index, Numbering, OnDelete, Table, Type};
pub(crate) use value::cut_text;
pub use value::{Value, show_real};
