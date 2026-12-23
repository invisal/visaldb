//! The names of error codes, such as `unique_violation`.

use crate::{Error, Result};

/// Those of PostgreSQL that a function can have a use for.
const CODES: [(&str, &str); 48] = [
    ("warning", "01000"),
    ("no_data", "02000"),
    ("feature_not_supported", "0A000"),
    ("triggered_action_exception", "09000"),
    ("cardinality_violation", "21000"),
    ("data_exception", "22000"),
    ("string_data_right_truncation", "22001"),
    ("null_value_not_allowed", "22004"),
    ("numeric_value_out_of_range", "22003"),
    ("invalid_datetime_format", "22007"),
    ("datetime_field_overflow", "22008"),
    ("division_by_zero", "22012"),
    ("invalid_parameter_value", "22023"),
    ("invalid_text_representation", "22P02"),
    ("integrity_constraint_violation", "23000"),
    ("restrict_violation", "23001"),
    ("not_null_violation", "23502"),
    ("foreign_key_violation", "23503"),
    ("unique_violation", "23505"),
    ("check_violation", "23514"),
    ("exclusion_violation", "23P01"),
    ("invalid_transaction_state", "25000"),
    ("read_only_sql_transaction", "25006"),
    ("triggered_data_change_violation", "27000"),
    ("invalid_authorization_specification", "28000"),
    ("sql_routine_exception", "2F000"),
    ("external_routine_exception", "38000"),
    ("transaction_rollback", "40000"),
    ("serialization_failure", "40001"),
    ("deadlock_detected", "40P01"),
    ("syntax_error_or_access_rule_violation", "42000"),
    ("insufficient_privilege", "42501"),
    ("syntax_error", "42601"),
    ("undefined_object", "42704"),
    ("duplicate_object", "42710"),
    ("datatype_mismatch", "42804"),
    ("undefined_function", "42883"),
    ("undefined_table", "42P01"),
    ("undefined_column", "42703"),
    ("with_check_option_violation", "44000"),
    ("insufficient_resources", "53000"),
    ("program_limit_exceeded", "54000"),
    ("object_not_in_prerequisite_state", "55000"),
    ("object_in_use", "55006"),
    ("lock_not_available", "55P03"),
    ("raise_exception", "P0001"),
    ("no_data_found", "P0002"),
    ("too_many_rows", "P0003"),
];

/// Returns the code for a name, or the code itself.
pub fn find(text: &str) -> Result<String> {
    if is_code(text) {
        return Ok(text.to_owned());
    }
    match CODES.iter().find(|(name, _)| *name == text) {
        Some((_, code)) => Ok((*code).to_owned()),
        None => Err(Error::Unsupported(format!("the error code {text:?}"))),
    }
}

pub fn is_code(text: &str) -> bool {
    let is_valid = |byte: u8| byte.is_ascii_digit() || byte.is_ascii_uppercase();
    text.len() == 5 && text.bytes().all(is_valid) && text != "00000"
}
