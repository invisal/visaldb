//! Tables, rows and indexes, stored as keys and values in the B-tree.

pub(crate) mod catalog;
mod check;
mod decimal;
mod key;
mod row;
pub mod rows;
mod table;
mod timestamp;
mod value;

pub use catalog::{
    NewForeignKey, View, add_column, add_foreign_key, create_index, create_table, create_view,
    drop_index, drop_table, drop_tables, drop_view, find_table, find_view, list_tables, list_views,
};
pub use check::check_integrity;
pub use decimal::Decimal;
pub(crate) use decimal::{DecimalSum, MAX_DIGITS, Rounding};
pub(crate) use key::encode_equal;
pub use key::{decode_key, encode_key, prefix_range};
pub use row::{Row, decode_row, encode_row};
pub(crate) use table::remove_spaces;
pub use table::{Column, DefaultValue, ForeignKey, Index, Numbering, OnDelete, Size, Table, Type};
pub use timestamp::Timestamp;
pub(crate) use value::cut_text;
pub use value::{Value, show_real};
