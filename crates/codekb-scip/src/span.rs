//! Converting a SCIP `Occurrence.range` into a codekb
//! [`SourceSpan`](codekb_schema::SourceSpan).

use codekb_schema::{FileId, SourceSpan};

use crate::error::ScipError;

/// Converts a SCIP `range` -- the deprecated but still most common
/// encoding, `[startLine, startChar, endChar]` (3-element, single-line
/// shorthand) or `[startLine, startChar, endLine, endChar]` (4-element) --
/// into a codekb [`SourceSpan`] (1-based, end-exclusive per its own doc
/// comment).
///
/// SCIP ranges are 0-based with an exclusive end. Adding 1 to every
/// coordinate (start and end alike) preserves the interval: the 0-based
/// half-open interval `[start, end)` covers positions `{start, ..,
/// end - 1}`, which under a uniform `+1` become `{start + 1, ..,
/// end}` -- exactly the 1-based half-open interval `[start + 1, end +
/// 1)`. The 3-element shorthand's end line is inferred to equal the start
/// line, per the SCIP specification.
///
/// # Errors
///
/// Returns [`ScipError::InvalidRange`] if `range` is not exactly 3 or 4
/// elements, or if any element is negative or would overflow `u32` once
/// incremented.
pub fn span_from_range(
    file: FileId,
    path: &str,
    symbol: &str,
    range: &[i32],
) -> Result<SourceSpan, ScipError> {
    let invalid = || ScipError::InvalidRange {
        path: path.to_owned(),
        symbol: symbol.to_owned(),
        range: range.to_vec(),
    };
    match *range {
        [start_line, start_col, end_col] => {
            let start_line = one_based(start_line).ok_or_else(invalid)?;
            let start_col = one_based(start_col).ok_or_else(invalid)?;
            let end_col = one_based(end_col).ok_or_else(invalid)?;
            Ok(SourceSpan {
                file,
                start_line,
                start_col,
                end_line: start_line,
                end_col,
            })
        }
        [start_line, start_col, end_line, end_col] => {
            let start_line = one_based(start_line).ok_or_else(invalid)?;
            let start_col = one_based(start_col).ok_or_else(invalid)?;
            let end_line = one_based(end_line).ok_or_else(invalid)?;
            let end_col = one_based(end_col).ok_or_else(invalid)?;
            Ok(SourceSpan {
                file,
                start_line,
                start_col,
                end_line,
                end_col,
            })
        }
        _ => Err(invalid()),
    }
}

/// Converts one 0-based SCIP coordinate to 1-based, returning `None` on a
/// negative value or on overflow.
fn one_based(value: i32) -> Option<u32> {
    u32::try_from(value).ok()?.checked_add(1)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use super::*;

    #[test]
    fn three_element_range_infers_end_line_from_start_line() {
        let span = span_from_range(FileId(1), "a.rs", "sym", &[4, 2, 9]).unwrap();
        assert_eq!(span.start_line, 5);
        assert_eq!(span.start_col, 3);
        assert_eq!(span.end_line, 5);
        assert_eq!(span.end_col, 10);
    }

    #[test]
    fn four_element_range_keeps_distinct_lines() {
        let span = span_from_range(FileId(1), "a.rs", "sym", &[4, 2, 6, 1]).unwrap();
        assert_eq!(span.start_line, 5);
        assert_eq!(span.start_col, 3);
        assert_eq!(span.end_line, 7);
        assert_eq!(span.end_col, 2);
    }

    #[test]
    fn wrong_length_is_invalid() {
        let err = span_from_range(FileId(1), "a.rs", "sym", &[1, 2]).unwrap_err();
        assert!(matches!(err, ScipError::InvalidRange { .. }));

        let err = span_from_range(FileId(1), "a.rs", "sym", &[1, 2, 3, 4, 5]).unwrap_err();
        assert!(matches!(err, ScipError::InvalidRange { .. }));
    }

    #[test]
    fn negative_coordinate_is_invalid() {
        let err = span_from_range(FileId(1), "a.rs", "sym", &[-1, 0, 1]).unwrap_err();
        assert!(matches!(err, ScipError::InvalidRange { .. }));
    }
}
