//! Row-decoding helpers for optional columns that keep decode errors visible.

use sqlx::Row;

/// Decodes the column at `index`, returning `None` on error while logging the cause.
///
/// Use this instead of `row.try_get(index).ok()` so a missing column or type
/// mismatch is observable in logs rather than silently discarded.
pub(crate) fn optional_at<'r, R, T>(row: &'r R, index: usize) -> Option<T>
where
    R: Row,
    usize: sqlx::ColumnIndex<R>,
    T: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
{
    row.try_get(index)
        .inspect_err(|error| {
            tracing::debug!(column = index, error = %error, "optional column could not be decoded");
        })
        .ok()
}

/// Decodes the named column, returning `None` on error while logging the cause.
///
/// Use this instead of `row.try_get(column).ok()` so a missing column or type
/// mismatch is observable in logs rather than silently discarded.
pub(crate) fn optional<'c, 'r, R, T>(row: &'r R, column: &'c str) -> Option<T>
where
    R: Row,
    &'c str: sqlx::ColumnIndex<R>,
    T: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
{
    row.try_get(column)
        .inspect_err(|error| {
            tracing::debug!(column, error = %error, "optional column could not be decoded");
        })
        .ok()
}
