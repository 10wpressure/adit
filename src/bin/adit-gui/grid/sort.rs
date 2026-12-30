use adit::db::QueryResult;
use std::cmp::Reverse;

fn numeric(kind: &str) -> bool {
    let upper = kind.to_ascii_uppercase();
    let mut ty = upper.as_str();
    while let Some(inner) = ty
        .strip_prefix("NULLABLE(")
        .or_else(|| ty.strip_prefix("LOWCARDINALITY("))
    {
        ty = inner.strip_suffix(')').unwrap_or(inner);
    }
    let base = ty.split(['(', ' ']).next().unwrap_or_default();
    matches!(
        base,
        "INTEGER"
            | "TINYINT"
            | "SMALLINT"
            | "MEDIUMINT"
            | "BIGINT"
            | "INT"
            | "INT2"
            | "INT4"
            | "REAL"
            | "FLOAT"
            | "FLOAT4"
            | "FLOAT8"
            | "FLOAT32"
            | "FLOAT64"
            | "DOUBLE"
            | "DECIMAL"
            | "DECIMAL32"
            | "DECIMAL64"
            | "DECIMAL128"
            | "DECIMAL256"
            | "NUMERIC"
            | "OID"
    ) || matches!(
        base.strip_prefix('U').unwrap_or(base),
        "INT8" | "INT16" | "INT32" | "INT64" | "INT128" | "INT256"
    )
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
enum Key<'a> {
    MinusInfinity,
    Negative(Reverse<(i64, String)>),
    Zero,
    Positive(i64, String),
    Infinity,
    Text(&'a str),
    Null,
}

// Compare decimal point positions, then significant digits. No rounding through f64.
fn number(value: &str) -> Option<Key<'_>> {
    let negative = value.starts_with('-');
    let unsigned = value.strip_prefix(['-', '+']).unwrap_or(value);
    if unsigned.eq_ignore_ascii_case("inf") || unsigned.eq_ignore_ascii_case("infinity") {
        return Some(if negative {
            Key::MinusInfinity
        } else {
            Key::Infinity
        });
    }
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i64>().ok()?),
        None => (unsigned, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{fraction}");
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let significant = digits.trim_start_matches('0');
    if significant.is_empty() {
        return Some(Key::Zero);
    }
    let position = i64::try_from(significant.len()).ok()? - i64::try_from(fraction.len()).ok()?;
    let power = exponent.checked_add(position)?;
    let digits = significant.trim_end_matches('0').to_owned();
    Some(if negative {
        Key::Negative(Reverse((power, digits)))
    } else {
        Key::Positive(power, digits)
    })
}

pub(super) fn order(data: &QueryResult, col: usize, descending: bool, rows: &mut [usize]) {
    let numeric = numeric(&data.columns[col].1);
    let key = |&row: &usize| {
        if data.is_null(row, col) {
            return Key::Null;
        }
        let value = &data.rows[row][col];
        if numeric && let Some(n) = number(value) {
            return n;
        }
        Key::Text(value)
    };
    if descending {
        rows.sort_by_cached_key(|r| Reverse(key(r)));
    } else {
        rows.sort_by_cached_key(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_keys_preserve_scale_sign_and_exponents() {
        let values = [
            "-Infinity",
            "-11",
            "-2.3",
            "-0.1",
            "0",
            "3e-12",
            "0.01",
            "0.1",
            "1.00000000000000000001",
            "1.00000000000000000002",
            "2",
            "1e2",
            "inf",
        ];
        let keys: Vec<_> = values.into_iter().filter_map(number).collect();
        assert_eq!(keys.len(), values.len());
        assert!(keys.windows(2).all(|w| w[0] < w[1]));
        assert!(number("-0.000") == number("0"));
        assert!(number("012.30") == number("1.23E+1"));
        assert!(number("3…[truncated]").is_none());
        for ty in [
            "Nullable(Decimal(38, 18))",
            "LowCardinality(Nullable(UInt256))",
            "INT8",
            "NUMERIC",
            "BIGINT UNSIGNED",
            "INTEGER",
            "FLOAT8",
        ] {
            assert!(numeric(ty), "{ty}");
        }
        for ty in ["", "TEXT", "VARCHAR(12)", "Array(UInt64)", "INT8[]"] {
            assert!(!numeric(ty), "{ty}");
        }
    }
}
