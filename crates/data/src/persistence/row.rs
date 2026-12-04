//! Generic database row representation and typed column extraction.

use crate::persistence::backend::DbValue;
use crate::persistence::error::PersistenceError;
use std::fmt::Debug;

/// Conversion trait from a generic [`DbValue`] into a typed application value.
pub trait FromDbValue: Sized {
    /// Attempts to convert a database value reference into this type.
    fn from_db_value(val: &DbValue) -> Result<Self, PersistenceError>;
}

// Why: Emit `PersistenceError::DecodeError` (never `QueryFailed`) inside every
// `FromDbValue` impl so `DbRow::{get, get_by_index, get_opt}` preserve the decode
// error taxonomy and attach the queried column name/index instead of misclassifying
// value/type mismatches as query execution failures.
fn decode_error(message: impl Into<String>) -> PersistenceError {
    PersistenceError::DecodeError {
        column: "<decode>".into(),
        message: message.into(),
    }
}

impl FromDbValue for String {
    fn from_db_value(val: &DbValue) -> Result<Self, PersistenceError> {
        match val {
            DbValue::Text(s) => Ok(s.clone()),
            DbValue::Int(i) => Ok(i.to_string()),
            DbValue::Float(f) => Ok(f.to_string()),
            DbValue::Bool(b) => Ok(b.to_string()),
            DbValue::Bytes(b) => String::from_utf8(b.clone())
                .map_err(|e| decode_error(format!("invalid utf-8 string: {e}"))),
            DbValue::Null => Err(decode_error(
                "cannot convert NULL database value to non-nullable String",
            )),
        }
    }
}

impl FromDbValue for i64 {
    fn from_db_value(val: &DbValue) -> Result<Self, PersistenceError> {
        match val {
            DbValue::Int(i) => Ok(*i),
            DbValue::Text(s) => s
                .parse::<i64>()
                .map_err(|e| decode_error(format!("failed to parse '{s}' as i64: {e}"))),
            DbValue::Float(f) => {
                // Why: `f64 as i64` silently saturates `NaN` to `0` and
                // `Inf`/out-of-range floats to `i64::MIN`/`i64::MAX`. Reject
                // non-finite and out-of-range floats explicitly, matching `u64`.
                // Note: `i64::MAX as f64` rounds up to `2^63` (`9223372036854775808.0`),
                // so the strict upper bound is `*f >= 9223372036854775808.0`.
                if !f.is_finite() || *f < (i64::MIN as f64) || *f >= 9_223_372_036_854_775_808.0 {
                    return Err(decode_error(format!(
                        "float value {f} out of range for i64"
                    )));
                }
                Ok(*f as i64)
            }
            DbValue::Bool(b) => Ok(if *b { 1 } else { 0 }),
            DbValue::Null => Err(decode_error(
                "cannot convert NULL database value to non-nullable i64",
            )),
            DbValue::Bytes(_) => Err(decode_error("cannot convert bytes to i64")),
        }
    }
}

impl FromDbValue for i32 {
    fn from_db_value(val: &DbValue) -> Result<Self, PersistenceError> {
        let n = i64::from_db_value(val)?;
        i32::try_from(n).map_err(|e| PersistenceError::DecodeError {
            column: "<numeric>".into(),
            message: format!("integer value {n} out of range for i32: {e}"),
        })
    }
}

impl FromDbValue for i16 {
    fn from_db_value(val: &DbValue) -> Result<Self, PersistenceError> {
        let n = i64::from_db_value(val)?;
        i16::try_from(n).map_err(|e| PersistenceError::DecodeError {
            column: "<numeric>".into(),
            message: format!("integer value {n} out of range for i16: {e}"),
        })
    }
}

impl FromDbValue for i8 {
    fn from_db_value(val: &DbValue) -> Result<Self, PersistenceError> {
        let n = i64::from_db_value(val)?;
        i8::try_from(n).map_err(|e| PersistenceError::DecodeError {
            column: "<numeric>".into(),
            message: format!("integer value {n} out of range for i8: {e}"),
        })
    }
}

impl FromDbValue for u64 {
    fn from_db_value(val: &DbValue) -> Result<Self, PersistenceError> {
        match val {
            DbValue::Int(i) => u64::try_from(*i).map_err(|e| PersistenceError::DecodeError {
                column: "<numeric>".into(),
                message: format!("negative integer value {i} cannot be converted to u64: {e}"),
            }),
            DbValue::Text(s) => s.parse::<u64>().map_err(|e| PersistenceError::DecodeError {
                column: "<numeric>".into(),
                message: format!("failed to parse '{s}' as u64: {e}"),
            }),
            DbValue::Float(f) => {
                // Why: `u64::MAX as f64` rounds up to `2^64` (`18_446_744_073_709_551_616.0`),
                // so `*f > u64::MAX as f64` allows `2^64` to silently saturate to `u64::MAX`.
                // Reject non-finite values, negatives, and `*f >= 2^64` explicitly (`RC-23`).
                if !f.is_finite() || *f < 0.0 || *f >= 18_446_744_073_709_551_616.0 {
                    return Err(PersistenceError::DecodeError {
                        column: "<numeric>".into(),
                        message: format!("float value {f} out of range for u64"),
                    });
                }
                Ok(*f as u64)
            }
            DbValue::Bool(b) => Ok(if *b { 1 } else { 0 }),
            DbValue::Null => Err(decode_error(
                "cannot convert NULL database value to non-nullable u64",
            )),
            DbValue::Bytes(_) => Err(decode_error("cannot convert bytes to u64")),
        }
    }
}

impl FromDbValue for u32 {
    fn from_db_value(val: &DbValue) -> Result<Self, PersistenceError> {
        let n = u64::from_db_value(val)?;
        u32::try_from(n).map_err(|e| PersistenceError::DecodeError {
            column: "<numeric>".into(),
            message: format!("value {n} out of range for u32: {e}"),
        })
    }
}

impl FromDbValue for u16 {
    fn from_db_value(val: &DbValue) -> Result<Self, PersistenceError> {
        let n = u64::from_db_value(val)?;
        u16::try_from(n).map_err(|e| PersistenceError::DecodeError {
            column: "<numeric>".into(),
            message: format!("value {n} out of range for u16: {e}"),
        })
    }
}

impl FromDbValue for u8 {
    fn from_db_value(val: &DbValue) -> Result<Self, PersistenceError> {
        let n = u64::from_db_value(val)?;
        u8::try_from(n).map_err(|e| PersistenceError::DecodeError {
            column: "<numeric>".into(),
            message: format!("value {n} out of range for u8: {e}"),
        })
    }
}

impl FromDbValue for usize {
    fn from_db_value(val: &DbValue) -> Result<Self, PersistenceError> {
        let n = u64::from_db_value(val)?;
        usize::try_from(n).map_err(|e| PersistenceError::DecodeError {
            column: "<numeric>".into(),
            message: format!("value {n} out of range for usize: {e}"),
        })
    }
}

impl FromDbValue for isize {
    fn from_db_value(val: &DbValue) -> Result<Self, PersistenceError> {
        let n = i64::from_db_value(val)?;
        isize::try_from(n).map_err(|e| PersistenceError::DecodeError {
            column: "<numeric>".into(),
            message: format!("value {n} out of range for isize: {e}"),
        })
    }
}

impl FromDbValue for f64 {
    fn from_db_value(val: &DbValue) -> Result<Self, PersistenceError> {
        match val {
            DbValue::Float(f) => Ok(*f),
            DbValue::Int(i) => Ok(*i as f64),
            DbValue::Text(s) => s
                .parse::<f64>()
                .map_err(|e| decode_error(format!("failed to parse '{s}' as f64: {e}"))),
            DbValue::Null => Err(decode_error(
                "cannot convert NULL database value to non-nullable f64",
            )),
            _ => Err(decode_error("cannot convert database value to f64")),
        }
    }
}

impl FromDbValue for f32 {
    fn from_db_value(val: &DbValue) -> Result<Self, PersistenceError> {
        let f = f64::from_db_value(val)?;
        if f.is_finite() && (f < f32::MIN as f64 || f > f32::MAX as f64) {
            return Err(PersistenceError::DecodeError {
                column: "<numeric>".into(),
                message: format!("float value {f} out of range for f32"),
            });
        }
        Ok(f as f32)
    }
}

impl FromDbValue for bool {
    fn from_db_value(val: &DbValue) -> Result<Self, PersistenceError> {
        match val {
            DbValue::Bool(b) => Ok(*b),
            DbValue::Int(i) => Ok(*i != 0),
            DbValue::Text(s) => match s.to_lowercase().as_str() {
                "true" | "t" | "1" | "yes" => Ok(true),
                "false" | "f" | "0" | "no" => Ok(false),
                _ => Err(decode_error(format!("cannot parse '{s}' as boolean"))),
            },
            DbValue::Null => Err(decode_error(
                "cannot convert NULL database value to non-nullable bool",
            )),
            _ => Err(decode_error("cannot convert database value to bool")),
        }
    }
}

impl FromDbValue for Vec<u8> {
    fn from_db_value(val: &DbValue) -> Result<Self, PersistenceError> {
        match val {
            DbValue::Bytes(b) => Ok(b.clone()),
            DbValue::Text(s) => Ok(s.as_bytes().to_vec()),
            DbValue::Null => Err(decode_error(
                "cannot convert NULL database value to non-nullable Vec<u8>",
            )),
            _ => Err(decode_error("cannot convert database value to bytes")),
        }
    }
}

impl<T: FromDbValue> FromDbValue for Option<T> {
    fn from_db_value(val: &DbValue) -> Result<Self, PersistenceError> {
        match val {
            DbValue::Null => Ok(None),
            other => T::from_db_value(other).map(Some),
        }
    }
}

/// A generic database row containing ordered column names and corresponding [`DbValue`] entries.
///
/// ```
/// use rume_data::persistence::{DbRow, DbValue};
///
/// let row = DbRow::new(vec!["id".into()], vec![DbValue::Int(7)]);
/// let id: i64 = row.get("id").expect("id column");
/// assert_eq!(id, 7);
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct DbRow {
    columns: Vec<String>,
    values: Vec<DbValue>,
}

impl DbRow {
    /// Creates a new row from column names and values.
    pub fn new(columns: Vec<String>, values: Vec<DbValue>) -> Self {
        Self { columns, values }
    }

    /// Returns the number of columns in this row.
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Returns whether this row contains zero columns.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Returns the column names in index order.
    pub fn column_names(&self) -> &[String] {
        &self.columns
    }

    /// Retrieves a reference to the raw [`DbValue`] by column name (case-insensitive).
    pub fn get_value(&self, column: &str) -> Result<&DbValue, PersistenceError> {
        let idx = self
            .columns
            .iter()
            .position(|c| c.eq_ignore_ascii_case(column))
            .ok_or_else(|| PersistenceError::ColumnNotFound(column.to_string()))?;
        Ok(&self.values[idx])
    }

    /// Retrieves a reference to the raw [`DbValue`] by zero-based index.
    pub fn get_value_by_index(&self, index: usize) -> Result<&DbValue, PersistenceError> {
        self.values.get(index).ok_or_else(|| {
            PersistenceError::QueryFailed(format!(
                "column index {index} out of bounds (row has {} columns)",
                self.values.len()
            ))
        })
    }

    /// Extracts and converts a column value into type `T`.
    pub fn get<T: FromDbValue>(&self, column: &str) -> Result<T, PersistenceError> {
        let val = self.get_value(column)?;
        T::from_db_value(val).map_err(|e| match e {
            PersistenceError::DecodeError { message, .. } => PersistenceError::DecodeError {
                column: column.to_string(),
                message,
            },
            other => other,
        })
    }

    /// Extracts and converts a column value by zero-based index.
    pub fn get_by_index<T: FromDbValue>(&self, index: usize) -> Result<T, PersistenceError> {
        let col_name = self
            .columns
            .get(index)
            .cloned()
            .unwrap_or_else(|| index.to_string());
        let val = self.get_value_by_index(index)?;
        T::from_db_value(val).map_err(|e| match e {
            PersistenceError::DecodeError { message, .. } => PersistenceError::DecodeError {
                column: col_name,
                message,
            },
            other => other,
        })
    }

    /// Extracts an optional column value.
    ///
    /// Returns `Ok(None)` if the column exists in the row and has a SQL NULL value.
    /// Returns `Err(PersistenceError::ColumnNotFound)` if the column does not exist in the row schema.
    pub fn get_opt<T: FromDbValue>(&self, column: &str) -> Result<Option<T>, PersistenceError> {
        match self.get_value(column)? {
            DbValue::Null => Ok(None),
            other => T::from_db_value(other).map(Some).map_err(|e| match e {
                PersistenceError::DecodeError { message, .. } => PersistenceError::DecodeError {
                    column: column.to_string(),
                    message,
                },
                other => other,
            }),
        }
    }
}

/// Trait implemented by application models that can be decoded from a generic [`DbRow`].
pub trait FromRow: Sized {
    /// Decodes an instance of `Self` from a database row.
    fn from_row(row: &DbRow) -> Result<Self, PersistenceError>;
}

impl FromRow for DbRow {
    fn from_row(row: &DbRow) -> Result<Self, PersistenceError> {
        Ok(row.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_column_not_found_in_get_and_get_opt() {
        let row = DbRow::new(
            vec!["id".into(), "name".into(), "description".into()],
            vec![
                DbValue::Int(42),
                DbValue::Text("test".into()),
                DbValue::Null,
            ],
        );

        // Missing column returns ColumnNotFound
        let missing_err = row.get::<String>("non_existent").unwrap_err();
        match missing_err {
            PersistenceError::ColumnNotFound(col) => assert_eq!(col, "non_existent"),
            other => panic!("expected ColumnNotFound, got {other:?}"),
        }

        // Missing column in get_opt also returns ColumnNotFound
        let missing_opt_err = row.get_opt::<String>("non_existent").unwrap_err();
        match missing_opt_err {
            PersistenceError::ColumnNotFound(col) => assert_eq!(col, "non_existent"),
            other => panic!("expected ColumnNotFound, got {other:?}"),
        }

        // Present null column returns Ok(None)
        let null_val: Option<String> = row.get_opt("description").unwrap();
        assert_eq!(null_val, None);

        // Present value returns Ok(Some(val))
        let id_val: Option<i64> = row.get_opt("id").unwrap();
        assert_eq!(id_val, Some(42));
    }

    #[test]
    fn test_lossless_numeric_bounds_checking() {
        // i64::MAX out of range for i32
        let overflow_row = DbRow::new(vec!["big".into()], vec![DbValue::Int(i64::MAX)]);
        let err = overflow_row.get::<i32>("big").unwrap_err();
        match err {
            PersistenceError::DecodeError { column, message } => {
                assert_eq!(column, "big");
                assert!(message.contains("out of range for i32"));
            }
            other => panic!("expected DecodeError, got {other:?}"),
        }

        // Negative i64 cannot be converted to unsigned
        let neg_row = DbRow::new(vec!["neg".into()], vec![DbValue::Int(-5)]);
        let err = neg_row.get::<u32>("neg").unwrap_err();
        match err {
            PersistenceError::DecodeError { column, message } => {
                assert_eq!(column, "neg");
                assert!(message.contains("cannot be converted to u64"));
            }
            other => panic!("expected DecodeError, got {other:?}"),
        }

        // Value exceeding u32 range
        let big_u32_row = DbRow::new(
            vec!["big_u32".into()],
            vec![DbValue::Text(format!("{}", u64::MAX))],
        );
        let err = big_u32_row.get::<u32>("big_u32").unwrap_err();
        match err {
            PersistenceError::DecodeError { column, message } => {
                assert_eq!(column, "big_u32");
                assert!(message.contains("out of range for u32"));
            }
            other => panic!("expected DecodeError, got {other:?}"),
        }

        // Valid conversion succeeds
        let valid_row = DbRow::new(vec!["num".into()], vec![DbValue::Int(120)]);
        let val: u8 = valid_row.get("num").unwrap();
        assert_eq!(val, 120);
    }

    #[test]
    fn from_db_value_errors_emit_decode_error_with_column_name() {
        let row = DbRow::new(
            vec![
                "null_col".into(),
                "bad_utf8".into(),
                "bad_text".into(),
                "raw_bytes".into(),
                "int_col".into(),
            ],
            vec![
                DbValue::Null,
                DbValue::Bytes(vec![0xff, 0xfe]),
                DbValue::Text("not_a_number".into()),
                DbValue::Bytes(vec![1, 2, 3]),
                DbValue::Int(7),
            ],
        );

        fn assert_decode_err<T: Debug>(res: Result<T, PersistenceError>, expected_col: &str) {
            let err = res.expect_err("expected DecodeError");
            assert!(
                matches!(err, PersistenceError::DecodeError { ref column, .. } if column == expected_col),
                "expected DecodeError for column '{expected_col}', got: {err:?}"
            );
        }

        // NULL into non-nullable types via get and get_by_index.
        assert_decode_err(row.get::<String>("null_col"), "null_col");
        assert_decode_err(row.get::<i64>("null_col"), "null_col");
        assert_decode_err(row.get::<u64>("null_col"), "null_col");
        assert_decode_err(row.get::<f64>("null_col"), "null_col");
        assert_decode_err(row.get::<bool>("null_col"), "null_col");
        assert_decode_err(row.get::<Vec<u8>>("null_col"), "null_col");
        assert_decode_err(row.get_by_index::<String>(0), "null_col");
        assert_decode_err(row.get_by_index::<i64>(0), "null_col");

        // Invalid UTF-8 bytes into String via get, get_by_index, and get_opt.
        assert_decode_err(row.get::<String>("bad_utf8"), "bad_utf8");
        assert_decode_err(row.get_by_index::<String>(1), "bad_utf8");
        assert_decode_err(row.get_opt::<String>("bad_utf8"), "bad_utf8");

        // Unparseable text into i64, f64, bool via get, get_by_index, and get_opt.
        assert_decode_err(row.get::<i64>("bad_text"), "bad_text");
        assert_decode_err(row.get_by_index::<i64>(2), "bad_text");
        assert_decode_err(row.get_opt::<i64>("bad_text"), "bad_text");
        assert_decode_err(row.get::<f64>("bad_text"), "bad_text");
        assert_decode_err(row.get_by_index::<f64>(2), "bad_text");
        assert_decode_err(row.get_opt::<f64>("bad_text"), "bad_text");
        assert_decode_err(row.get::<bool>("bad_text"), "bad_text");
        assert_decode_err(row.get_by_index::<bool>(2), "bad_text");
        assert_decode_err(row.get_opt::<bool>("bad_text"), "bad_text");

        // Bytes -> numeric/bool and Int -> Vec<u8> mismatches.
        assert_decode_err(row.get::<i64>("raw_bytes"), "raw_bytes");
        assert_decode_err(row.get::<u64>("raw_bytes"), "raw_bytes");
        assert_decode_err(row.get::<f64>("raw_bytes"), "raw_bytes");
        assert_decode_err(row.get::<bool>("raw_bytes"), "raw_bytes");
        assert_decode_err(row.get::<Vec<u8>>("int_col"), "int_col");
        assert_decode_err(row.get_opt::<Vec<u8>>("int_col"), "int_col");
    }

    #[test]
    fn i64_rejects_non_finite_and_out_of_range_floats() {
        for bad in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            1e30,
            -1e30,
            9_223_372_036_854_775_808.0,
        ] {
            let err = i64::from_db_value(&DbValue::Float(bad));
            assert!(
                matches!(err, Err(PersistenceError::DecodeError { .. })),
                "expected DecodeError for float {bad}, got {err:?}"
            );
        }
        assert_eq!(i64::from_db_value(&DbValue::Float(42.0)).unwrap(), 42);
        assert_eq!(i64::from_db_value(&DbValue::Float(-42.0)).unwrap(), -42);
    }

    #[test]
    fn u64_rejects_non_finite_negative_and_two_pow_64_floats() {
        for bad in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            -1.0,
            1e30,
            18_446_744_073_709_551_616.0, // 2^64 (u64::MAX as f64)
        ] {
            let err = u64::from_db_value(&DbValue::Float(bad));
            assert!(
                matches!(err, Err(PersistenceError::DecodeError { .. })),
                "expected DecodeError for float {bad}, got {err:?}"
            );
        }
        assert_eq!(u64::from_db_value(&DbValue::Float(0.0)).unwrap(), 0);
        assert_eq!(u64::from_db_value(&DbValue::Float(42.0)).unwrap(), 42);
    }
}
