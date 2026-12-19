//! Tables, rows and indexes, stored as keys and values in the B-tree.

mod row;
mod value;

pub use row::{Row, encode_row};
pub use value::Value;
