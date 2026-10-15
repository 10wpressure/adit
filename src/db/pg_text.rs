//! Postgres values as text, read from the binary form the server sent.
//!
//! sqlx asks for every result column in binary, and decodes only the Rust
//! types it was asked for. Trying a fixed list of those left `int2`,
//! `real`, `oid`, `bytea`, `interval`, `inet`, `time`, `money` and every
//! array with a NULL in it with nothing to show — including the catalog
//! columns, which are `int2` and `oid` throughout. Asking for text instead
//! means the simple-query protocol, which runs several statements from one
//! string, and one of them can be the `COMMIT` that ends the read-only
//! transaction.
//!
//! So each type's binary layout is read here, by OID, and written the way
//! the server's own `::text` writes it. The deliberate differences:
//! `bytea` is `0x…` as on MySQL, an array is JSON as on `ClickHouse`, `money`
//! has no currency sign (the server's comes from its locale), and the
//! `reg*` types are their OID.
//!
//! A type not known here gives `None`, and the caller says so rather than
//! inventing a value.

use std::fmt::Write;

/// A scalar of a built-in type, by OID. `None` for a type this does not
/// know, or bytes that are not that type's layout.
pub fn scalar(oid: u32, b: &[u8]) -> Option<String> {
    Some(match oid {
        16 => (b.first()? != &0).to_string(),
        17 => hex(b),
        18 => char_text(*b.first()?),
        // text, name, unknown, varchar, bpchar, xml, citext's send is text's
        19 | 25 | 705 | 1042 | 1043 | 142 => String::from_utf8(b.to_vec()).ok()?,
        // json is text and jsonb leads with a version byte; both are
        // compacted through serde, as they always were here, so the same
        // document reads the same from either
        114 => compact_json(b)?,
        3802 => compact_json(b.strip_prefix(&[1])?)?,
        4072 => String::from_utf8(b.strip_prefix(&[1])?.to_vec()).ok()?,
        20 => i64::from_be_bytes(b.try_into().ok()?).to_string(),
        21 => i16::from_be_bytes(b.try_into().ok()?).to_string(),
        23 => i32::from_be_bytes(b.try_into().ok()?).to_string(),
        // oid, xid, cid and the reg* aliases of oid
        26 | 28 | 29 | 24 | 2202..=2206 | 3734 | 3769 | 4089 | 4096 | 4191 => {
            u32::from_be_bytes(b.try_into().ok()?).to_string()
        }
        5069 => u64::from_be_bytes(b.try_into().ok()?).to_string(),
        700 => float4(f32::from_be_bytes(b.try_into().ok()?)),
        701 => float8(f64::from_be_bytes(b.try_into().ok()?)),
        790 => money(i64::from_be_bytes(b.try_into().ok()?)),
        1700 => numeric(b)?,
        1082 => date(i32::from_be_bytes(b.try_into().ok()?)),
        1083 => time(i64::from_be_bytes(b.try_into().ok()?)),
        1266 => timetz(b)?,
        1114 => timestamp(i64::from_be_bytes(b.try_into().ok()?))?,
        1184 => timestamptz(i64::from_be_bytes(b.try_into().ok()?))?,
        1186 => interval(b)?,
        869 | 650 => inet(b, oid == 650)?,
        829 | 774 => mac(b)?,
        1560 | 1562 => bits(b)?,
        2950 => uuid::Uuid::from_slice(b).ok()?.to_string(),
        3220 => {
            let v = u64::from_be_bytes(b.try_into().ok()?);
            format!("{:X}/{:X}", v >> 32, v & 0xFFFF_FFFF)
        }
        600 => {
            let x = f64::from_be_bytes(b.get(..8)?.try_into().ok()?);
            let y = f64::from_be_bytes(b.get(8..16)?.try_into().ok()?);
            format!("({},{})", float8(x), float8(y))
        }
        _ => return None,
    })
}

/// Whether an array element of this type is a JSON number or bool rather
/// than a string — the same split `ClickHouse` makes: 64-bit integers and
/// decimals stay strings, since a JSON number does not survive them.
pub fn json_bare(oid: u32, text: &str) -> bool {
    match oid {
        16 | 21 | 23 => true,
        700 | 701 => text.parse::<f64>().is_ok_and(f64::is_finite),
        _ => false,
    }
}

fn compact_json(b: &[u8]) -> Option<String> {
    serde_json::from_slice::<serde_json::Value>(b)
        .ok()
        .map(|v| v.to_string())
}

fn hex(b: &[u8]) -> String {
    super::hex(b)
}

/// `"char"` is one byte; the server writes a high byte as an octal escape.
fn char_text(c: u8) -> String {
    if c.is_ascii() {
        (c as char).to_string()
    } else {
        format!("\\{c:03o}")
    }
}

/// The shortest text that reads back as the same float, in the server's
/// spelling: exponent form below 1e-4 or from 10^digits up, `NaN`,
/// `Infinity`. Going through `f64` would write `real` 1.1 as
/// 1.100000023841858.
fn float4(v: f32) -> String {
    float_text(v.is_nan(), v.is_infinite(), v < 0.0, &format!("{v:e}"), 6)
}

fn float8(v: f64) -> String {
    float_text(v.is_nan(), v.is_infinite(), v < 0.0, &format!("{v:e}"), 15)
}

fn float_text(nan: bool, inf: bool, neg: bool, sci: &str, digits: i32) -> String {
    if nan {
        return "NaN".into();
    }
    if inf {
        return if neg { "-Infinity" } else { "Infinity" }.into();
    }
    // Rust's `{:e}` is already the shortest round-trip digits: `-1.5e-7`
    let (mantissa, exp) = sci.split_once('e').unwrap_or((sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let (sign, mantissa) = match mantissa.strip_prefix('-') {
        Some(m) => ("-", m),
        None => ("", mantissa),
    };
    let ds: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    if exp < -4 || exp >= digits {
        let (first, rest) = ds.split_at(1);
        let frac = if rest.is_empty() {
            String::new()
        } else {
            format!(".{rest}")
        };
        let esign = if exp < 0 { '-' } else { '+' };
        return format!("{sign}{first}{frac}e{esign}{:02}", exp.abs());
    }
    let n = i32::try_from(ds.len()).unwrap_or(i32::MAX);
    let out = if exp < 0 {
        format!(
            "0.{}{ds}",
            "0".repeat(usize::try_from(-exp - 1).unwrap_or(0))
        )
    } else if exp + 1 >= n {
        format!(
            "{ds}{}",
            "0".repeat(usize::try_from(exp + 1 - n).unwrap_or(0))
        )
    } else {
        let (int, frac) = ds.split_at(usize::try_from(exp + 1).unwrap_or(0));
        format!("{int}.{frac}")
    };
    format!("{sign}{out}")
}

/// Cents, as a plain decimal: the server's own text adds its locale's
/// currency sign and grouping, which belong to the server, not the value.
fn money(cents: i64) -> String {
    let sign = if cents < 0 { "-" } else { "" };
    let c = cents.unsigned_abs();
    format!("{sign}{}.{:02}", c / 100, c % 100)
}

/// Base-10000 digits with a weight and a display scale. Read by hand
/// rather than through `Decimal`, which stops at 28 digits and has no NaN
/// or infinity, all of which a `numeric` column can hold.
pub fn numeric(b: &[u8]) -> Option<String> {
    let word =
        |i: usize| -> Option<u16> { Some(u16::from_be_bytes(b.get(i..i + 2)?.try_into().ok()?)) };
    let ndigits = usize::from(word(0)?);
    let weight = i32::from(word(2)?.cast_signed());
    let sign = word(4)?;
    let dscale = usize::from(word(6)?);
    match sign {
        0xC000 => return Some("NaN".into()),
        0xD000 => return Some("Infinity".into()),
        0xF000 => return Some("-Infinity".into()),
        _ => {}
    }
    let digits: Vec<u16> = (0..ndigits)
        .map(|i| word(8 + 2 * i))
        .collect::<Option<_>>()?;
    let at = |i: i32| -> u16 {
        usize::try_from(i)
            .ok()
            .and_then(|i| digits.get(i).copied())
            .unwrap_or(0)
    };

    let mut out = String::new();
    if sign == 0x4000 {
        out.push('-');
    }
    if weight < 0 {
        out.push('0');
    } else {
        let _ = write!(out, "{}", at(0));
        for i in 1..=weight {
            let _ = write!(out, "{:04}", at(i));
        }
    }
    if dscale > 0 {
        let mut frac = String::new();
        let mut i = weight + 1;
        while frac.len() < dscale {
            let _ = write!(frac, "{:04}", at(i));
            i += 1;
        }
        frac.truncate(dscale);
        out.push('.');
        out.push_str(&frac);
    }
    Some(out)
}

/// The calendar date `days` after 2000-01-01, worked out here rather than
/// through chrono, whose years end at 262143: Postgres's run to 5874897
/// and back to 4713 BC, which it writes with a ` BC` suffix and no year 0.
fn date(days: i32) -> String {
    match days {
        i32::MAX => return "infinity".into(),
        i32::MIN => return "-infinity".into(),
        _ => {}
    }
    // Hinnant's civil_from_days, which counts from 1970-01-01: 10957 days
    // before the Postgres epoch, and 719468 after 0000-03-01
    let z = i64::from(days) + 10_957 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    if year > 0 {
        format!("{year:04}-{month:02}-{day:02}")
    } else {
        format!("{:04}-{month:02}-{day:02} BC", 1 - year)
    }
}

/// `HH:MM:SS` and the fraction without trailing zeros. Hours are not
/// wrapped: an interval's can run past 24.
fn clock(micros: u64) -> String {
    let (secs, frac) = (micros / 1_000_000, micros % 1_000_000);
    let mut out = format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60);
    if frac > 0 {
        let f = format!("{frac:06}");
        out.push('.');
        out.push_str(f.trim_end_matches('0'));
    }
    out
}

fn time(micros: i64) -> String {
    clock(micros.unsigned_abs())
}

/// The zone is sent as seconds *west* of UTC, so +03 arrives as -10800.
fn timetz(b: &[u8]) -> Option<String> {
    let micros = i64::from_be_bytes(b.get(..8)?.try_into().ok()?);
    let west = i32::from_be_bytes(b.get(8..12)?.try_into().ok()?);
    Some(format!("{}{}", time(micros), offset(-west)))
}

/// `+03`, `+05:30`, `-00:00:30`: as short as the offset allows.
fn offset(east: i32) -> String {
    let sign = if east < 0 { '-' } else { '+' };
    let s = east.unsigned_abs();
    let (h, m, sec) = (s / 3600, s / 60 % 60, s % 60);
    match (m, sec) {
        (0, 0) => format!("{sign}{h:02}"),
        (_, 0) => format!("{sign}{h:02}:{m:02}"),
        _ => format!("{sign}{h:02}:{m:02}:{sec:02}"),
    }
}

fn naive(micros: i64) -> Option<chrono::NaiveDateTime> {
    let epoch = chrono::NaiveDate::from_ymd_opt(2000, 1, 1)?.and_hms_opt(0, 0, 0)?;
    epoch.checked_add_signed(chrono::TimeDelta::microseconds(micros))
}

/// As the scalar path has always written it: chrono's `Display`.
fn timestamp(micros: i64) -> Option<String> {
    match micros {
        i64::MAX => Some("infinity".into()),
        i64::MIN => Some("-infinity".into()),
        m => Some(naive(m)?.to_string()),
    }
}

/// RFC 3339 in UTC, as the scalar path has always written it.
fn timestamptz(micros: i64) -> Option<String> {
    match micros {
        i64::MAX => Some("infinity".into()),
        i64::MIN => Some("-infinity".into()),
        m => Some(naive(m)?.and_utc().to_rfc3339()),
    }
}

/// The server's default `postgres` interval style, field for field: a
/// field after a negative one says `+` when it is positive, a zero field
/// is left out, and an all-zero interval is `00:00:00`.
pub fn interval(b: &[u8]) -> Option<String> {
    let micros = i64::from_be_bytes(b.get(..8)?.try_into().ok()?);
    let days = i32::from_be_bytes(b.get(8..12)?.try_into().ok()?);
    let months = i32::from_be_bytes(b.get(12..16)?.try_into().ok()?);

    let mut out = String::new();
    let mut is_zero = true;
    let mut is_before = false;
    for (value, unit) in [(months / 12, "year"), (months % 12, "mon"), (days, "day")] {
        if value == 0 {
            continue;
        }
        let _ = write!(
            out,
            "{}{}{value} {unit}{}",
            if is_zero { "" } else { " " },
            if is_before && value > 0 { "+" } else { "" },
            if value == 1 { "" } else { "s" }
        );
        is_before = value < 0;
        is_zero = false;
    }
    if is_zero || micros != 0 {
        let _ = write!(
            out,
            "{}{}{}",
            if is_zero { "" } else { " " },
            if micros < 0 {
                "-"
            } else if is_before {
                "+"
            } else {
                ""
            },
            clock(micros.unsigned_abs())
        );
    }
    Some(out)
}

/// family, bits, is-cidr, length, address. `inet` leaves the prefix off a
/// single host; `cidr` always writes it.
fn inet(b: &[u8], cidr: bool) -> Option<String> {
    let (&family, rest) = b.split_first()?;
    let bits = *rest.first()?;
    let addr = rest.get(3..)?;
    let (text, full) = match family {
        2 => (
            std::net::Ipv4Addr::from(<[u8; 4]>::try_from(addr).ok()?).to_string(),
            32,
        ),
        3 => (
            std::net::Ipv6Addr::from(<[u8; 16]>::try_from(addr).ok()?).to_string(),
            128,
        ),
        _ => return None,
    };
    Some(if cidr || bits != full {
        format!("{text}/{bits}")
    } else {
        text
    })
}

fn mac(b: &[u8]) -> Option<String> {
    if b.len() != 6 && b.len() != 8 {
        return None;
    }
    Some(
        b.iter()
            .map(|x| format!("{x:02x}"))
            .collect::<Vec<_>>()
            .join(":"),
    )
}

fn bits(b: &[u8]) -> Option<String> {
    let n = usize::try_from(i32::from_be_bytes(b.get(..4)?.try_into().ok()?)).ok()?;
    let data = b.get(4..)?;
    (0..n)
        .map(|i| {
            let byte = data.get(i / 8)?;
            Some(if byte & (0x80 >> (i % 8)) == 0 {
                '0'
            } else {
                '1'
            })
        })
        .collect()
}

/// An array's elements, nested by dimension, each rendered by `element`
/// (`None` for NULL). The header's element OID is not used: an enum or a
/// domain element is known by the column's type, not by it.
pub fn array(
    b: &[u8],
    element: &dyn Fn(&[u8]) -> Option<String>,
    bare: &dyn Fn(&str) -> bool,
) -> Option<String> {
    let int =
        |i: usize| -> Option<i32> { Some(i32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?)) };
    let ndim = usize::try_from(int(0)?).ok()?;
    if ndim == 0 {
        return Some("[]".into());
    }
    let dims: Vec<usize> = (0..ndim)
        .map(|d| usize::try_from(int(12 + 8 * d)?).ok())
        .collect::<Option<_>>()?;
    let mut at = 12 + 8 * ndim;
    let mut out = String::new();
    nest(b, &dims, &mut at, &mut out, element, bare)?;
    Some(out)
}

fn nest(
    b: &[u8],
    dims: &[usize],
    at: &mut usize,
    out: &mut String,
    element: &dyn Fn(&[u8]) -> Option<String>,
    bare: &dyn Fn(&str) -> bool,
) -> Option<()> {
    let (&n, inner) = dims.split_first()?;
    out.push('[');
    for i in 0..n {
        if i > 0 {
            out.push(',');
        }
        if !inner.is_empty() {
            nest(b, inner, at, out, element, bare)?;
            continue;
        }
        let len = i32::from_be_bytes(b.get(*at..*at + 4)?.try_into().ok()?);
        *at += 4;
        if len < 0 {
            out.push_str("null");
            continue;
        }
        let len = usize::try_from(len).ok()?;
        let text = element(b.get(*at..*at + len)?)?;
        *at += len;
        if bare(&text) {
            out.push_str(&text);
        } else {
            out.push_str(&serde_json::to_string(&text).ok()?);
        }
    }
    out.push(']');
    Some(())
}

/// A range's bounds in the server's spelling: `[1,5)`, `(,3]`, `empty`. A
/// bound is quoted when it holds a character the range syntax uses.
pub fn range(b: &[u8], element: &dyn Fn(&[u8]) -> Option<String>) -> Option<String> {
    let (&flags, mut rest) = b.split_first()?;
    if flags & 0x01 != 0 {
        return Some("empty".into());
    }
    let mut bound = |infinite: bool| -> Option<String> {
        if infinite {
            return Some(String::new());
        }
        let len = usize::try_from(i32::from_be_bytes(rest.get(..4)?.try_into().ok()?)).ok()?;
        let text = element(rest.get(4..4 + len)?)?;
        rest = rest.get(4 + len..)?;
        Some(quote_bound(&text))
    };
    let lower = bound(flags & 0x08 != 0)?;
    let upper = bound(flags & 0x10 != 0)?;
    Some(format!(
        "{}{lower},{upper}{}",
        if flags & 0x02 != 0 { '[' } else { '(' },
        if flags & 0x04 != 0 { ']' } else { ')' }
    ))
}

fn quote_bound(s: &str) -> String {
    let special =
        |c: char| matches!(c, '"' | '\\' | '(' | ')' | '[' | ']' | ',') || c.is_whitespace();
    if !s.is_empty() && !s.contains(special) {
        return s.into();
    }
    let mut out = String::from('"');
    for c in s.chars() {
        if c == '"' || c == '\\' {
            out.push(c);
        }
        out.push(c);
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interval_of(micros: i64, days: i32, months: i32) -> String {
        let mut b = micros.to_be_bytes().to_vec();
        b.extend(days.to_be_bytes());
        b.extend(months.to_be_bytes());
        interval(&b).unwrap()
    }

    /// Against what `SELECT '…'::interval` prints with the default style.
    #[test]
    fn an_interval_reads_as_the_server_writes_it() {
        assert_eq!(interval_of(0, 0, 0), "00:00:00");
        assert_eq!(
            interval_of(14_706_500_000, 3, 14),
            "1 year 2 mons 3 days 04:05:06.5"
        );
        assert_eq!(interval_of(0, -1, 0), "-1 days");
        assert_eq!(interval_of(7_200_000_000, -1, 0), "-1 days +02:00:00");
        assert_eq!(interval_of(-7_200_000_000, 1, 0), "1 day -02:00:00");
        assert_eq!(interval_of(0, 0, -14), "-1 years -2 mons");
        assert_eq!(interval_of(90_000_000_000, 0, 0), "25:00:00");
    }

    /// Against the server's own text, including past chrono's range and
    /// before year 1, which has no year 0.
    #[test]
    fn a_date_reads_across_the_whole_range() {
        assert_eq!(date(0), "2000-01-01");
        assert_eq!(date(9497), "2026-01-01");
        assert_eq!(date(-1), "1999-12-31");
        assert_eq!(date(59), "2000-02-29");
        assert_eq!(date(108_842_265), "300000-01-01");
        assert_eq!(date(-730_119), "0001-01-01");
        assert_eq!(date(-730_120), "0001-12-31 BC");
        assert_eq!(date(-2_451_507), "4713-01-01 BC");
        assert_eq!(date(i32::MAX), "infinity");
    }

    #[test]
    fn floats_are_shortest_and_spelled_as_the_server_does() {
        assert_eq!(float4(1.1), "1.1");
        assert_eq!(float4(1.5), "1.5");
        assert_eq!(float4(1e20), "1e+20");
        assert_eq!(float4(123_456.0), "123456");
        assert_eq!(float4(1_234_567.0), "1.234567e+06");
        assert_eq!(float8(0.0001), "0.0001");
        assert_eq!(float8(0.00001), "1e-05");
        assert_eq!(float8(-2.5), "-2.5");
        assert_eq!(float8(f64::NAN), "NaN");
        assert_eq!(float8(f64::NEG_INFINITY), "-Infinity");
        assert_eq!(float8(1e15), "1e+15");
        assert_eq!(float8(123_456_789_012_345.0), "123456789012345");
    }

    fn numeric_of(weight: i16, sign: u16, dscale: u16, digits: &[u16]) -> String {
        let mut b = u16::try_from(digits.len()).unwrap().to_be_bytes().to_vec();
        b.extend(weight.to_be_bytes());
        b.extend(sign.to_be_bytes());
        b.extend(dscale.to_be_bytes());
        for d in digits {
            b.extend(d.to_be_bytes());
        }
        numeric(&b).unwrap()
    }

    #[test]
    fn a_numeric_keeps_its_scale_and_its_size() {
        assert_eq!(numeric_of(0, 0, 2, &[1, 5000]), "1.50");
        assert_eq!(numeric_of(0, 0, 0, &[]), "0");
        assert_eq!(numeric_of(-1, 0x4000, 4, &[5]), "-0.0005");
        assert_eq!(numeric_of(-2, 0, 6, &[1200]), "0.000012");
        assert_eq!(numeric_of(1, 0, 0, &[12, 3]), "120003");
        // 40 digits: past what Decimal holds
        assert_eq!(
            numeric_of(
                9,
                0,
                0,
                &[1234, 5678, 9012, 3456, 7890, 1234, 5678, 9012, 3456, 7890]
            ),
            "1234567890123456789012345678901234567890"
        );
        assert_eq!(numeric_of(0, 0xC000, 0, &[]), "NaN");
    }

    #[test]
    fn a_time_zone_is_sent_west_and_written_east() {
        let mut b = 45_296_000_000_i64.to_be_bytes().to_vec();
        b.extend((-10_800_i32).to_be_bytes());
        assert_eq!(timetz(&b).unwrap(), "12:34:56+03");
        let mut b = 0_i64.to_be_bytes().to_vec();
        b.extend(19_800_i32.to_be_bytes());
        assert_eq!(timetz(&b).unwrap(), "00:00:00-05:30");
    }

    #[test]
    fn inet_leaves_off_a_host_prefix_and_cidr_does_not() {
        assert_eq!(
            inet(&[2, 32, 0, 4, 10, 0, 0, 1], false).unwrap(),
            "10.0.0.1"
        );
        assert_eq!(
            inet(&[2, 8, 0, 4, 10, 0, 0, 1], false).unwrap(),
            "10.0.0.1/8"
        );
        assert_eq!(
            inet(&[2, 32, 1, 4, 1, 2, 3, 4], true).unwrap(),
            "1.2.3.4/32"
        );
    }

    fn array_of(dims: &[i32], elems: &[Option<i32>]) -> Vec<u8> {
        let mut b = i32::try_from(dims.len()).unwrap().to_be_bytes().to_vec();
        b.extend(i32::from(elems.iter().any(Option::is_none)).to_be_bytes());
        b.extend(23_u32.to_be_bytes());
        for d in dims {
            b.extend(d.to_be_bytes());
            b.extend(1_i32.to_be_bytes());
        }
        for e in elems {
            match e {
                Some(v) => {
                    b.extend(4_i32.to_be_bytes());
                    b.extend(v.to_be_bytes());
                }
                None => b.extend((-1_i32).to_be_bytes()),
            }
        }
        b
    }

    #[test]
    fn an_array_is_json_with_its_nulls_and_its_dimensions() {
        let el = |b: &[u8]| scalar(23, b);
        let bare = |t: &str| json_bare(23, t);
        assert_eq!(array(&array_of(&[], &[]), &el, &bare).unwrap(), "[]");
        assert_eq!(
            array(&array_of(&[3], &[Some(1), None, Some(-3)]), &el, &bare).unwrap(),
            "[1,null,-3]"
        );
        assert_eq!(
            array(
                &array_of(&[2, 2], &[Some(1), Some(2), Some(3), Some(4)]),
                &el,
                &bare
            )
            .unwrap(),
            "[[1,2],[3,4]]"
        );
        let text = |b: &[u8]| scalar(25, b);
        let never = |_: &str| false;
        let mut b = 1_i32.to_be_bytes().to_vec();
        b.extend(0_i32.to_be_bytes());
        b.extend(25_u32.to_be_bytes());
        b.extend(1_i32.to_be_bytes());
        b.extend(1_i32.to_be_bytes());
        b.extend(3_i32.to_be_bytes());
        b.extend(b"x\"y");
        assert_eq!(array(&b, &text, &never).unwrap(), r#"["x\"y"]"#);
    }

    #[test]
    fn a_range_writes_its_bounds_and_quotes_what_needs_it() {
        let el = |b: &[u8]| scalar(23, b);
        let mut b = vec![0x02];
        for v in [1_i32, 5] {
            b.extend(4_i32.to_be_bytes());
            b.extend(v.to_be_bytes());
        }
        assert_eq!(range(&b, &el).unwrap(), "[1,5)");
        assert_eq!(range(&[0x01], &el).unwrap(), "empty");
        let mut b = vec![0x08 | 0x04];
        b.extend(4_i32.to_be_bytes());
        b.extend(3_i32.to_be_bytes());
        assert_eq!(range(&b, &el).unwrap(), "(,3]");
        assert_eq!(
            quote_bound("2026-01-01 00:00:00"),
            "\"2026-01-01 00:00:00\""
        );
    }
}
