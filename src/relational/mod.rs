//! Tables, rows and indexes, stored as keys and values in the B-tree.

mod key;
mod row;
mod value;

pub use key::{decode_key, encode_key, prefix_range};
pub use row::{Row, encode_row};
pub use value::Value;
