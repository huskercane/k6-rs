//! Numbers as Go's `strconv.ParseFloat` reads them, for thresholds.
//!
//! Rust's parser differs where it matters: it turns a number that is too large into
//! infinity, which as an upper limit always passes. It also lacks hexadecimal numbers
//! and underscores between digits.

/// `None` for anything that Go rejects, including a number that is out of range.
pub(crate) fn parse(text: &str) -> Option<f64> {
    let (negative, unsigned) = match text.as_bytes().first()? {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    let hex = unsigned
        .strip_prefix("0x")
        .or_else(|| unsigned.strip_prefix("0X"));
    let digits = without_underscores(hex.unwrap_or(unsigned), hex.is_some())?;
    let value = if hex.is_some() {
        parse_hex(&digits)?
    } else {
        // Rust would accept a second sign.
        if digits.starts_with(['+', '-']) {
            return None;
        }
        digits.parse::<f64>().ok()?
    };
    let is_word = !digits.contains(|c: char| c.is_ascii_digit());
    if value.is_infinite() && !is_word || value.is_nan() && text != unsigned {
        return None;
    }
    Some(if negative { -value } else { value })
}

/// An underscore must separate two digits, or the prefix `0x` from a digit.
fn without_underscores(text: &str, hex: bool) -> Option<String> {
    let bytes = text.as_bytes();
    let is_digit = |byte: &u8| byte.is_ascii_digit() || hex && byte.is_ascii_hexdigit();
    for (i, _) in text.match_indices('_') {
        let after_digit = if i == 0 { hex } else { is_digit(&bytes[i - 1]) };
        if !after_digit || !bytes.get(i + 1).is_some_and(is_digit) {
            return None;
        }
    }
    Some(text.replace('_', ""))
}

/// Parse `1.8p-1`, the part after `0x`. The exponent, a power of two, is mandatory.
fn parse_hex(text: &str) -> Option<f64> {
    let (mantissa, exponent) = text.split_once(['p', 'P'])?;
    let (sign, digits) = match exponent.as_bytes().first()? {
        b'-' => (-1, &exponent[1..]),
        b'+' => (1, &exponent[1..]),
        _ => (1, exponent),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // Far out of range already, and leaves room for the adjustments below.
    let limit = i64::from(i32::MAX);
    let mut exponent = sign * digits.parse::<i64>().map_or(limit, |e| e.min(limit));

    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if whole.is_empty() && fraction.is_empty() {
        return None;
    }
    exponent -= 4 * fraction.len() as i64;
    let mut value = 0u64;
    for c in whole.chars().chain(fraction.chars()) {
        let digit = u64::from(c.to_digit(16)?);
        if value >> 59 == 0 {
            value = value << 4 | digit;
        } else {
            // More digits than an f64 holds. They only matter for rounding.
            value |= u64::from(digit != 0);
            exponent += 4;
        }
    }
    if value == 0 {
        return Some(0.0);
    }
    // In two steps, because 2^exponent alone may be out of range.
    let exponent = exponent.clamp(-5000, 5000) as i32;
    let half = exponent / 2;
    Some(value as f64 * 2f64.powi(half) * 2f64.powi(exponent - half))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Measured with the thresholds of k6 v2.4.0.
    #[test]
    fn reads_the_numbers_that_go_does() {
        for (text, value) in [
            ("5", 5.0),
            ("010", 10.0),
            ("-1", -1.0),
            ("+.5", 0.5),
            ("5.", 5.0),
            ("1e+3", 1000.0),
            ("1E3", 1000.0),
            ("1e-999", 0.0),
            ("1_000", 1000.0),
            ("1e1_0", 1e10),
            ("0x1p2", 4.0),
            ("0X1P+2", 4.0),
            ("-0x1.8p1", -3.0),
            ("0x.8p1", 1.0),
            ("0x_1p2", 4.0),
            ("0x1_0p0", 16.0),
            ("0x0p9999", 0.0),
            ("0x1p-1074", f64::from_bits(1)),
            ("0x1.fffffffffffffp1023", f64::MAX),
            ("0x10000000000000000000p-76", 1.0),
            ("0x1.0p-9223372036854775807", 0.0),
            ("0x0.0p-9223372036854775807", 0.0),
            ("0x1.0p-99999999999999999999", 0.0),
            ("inf", f64::INFINITY),
            ("-Infinity", f64::NEG_INFINITY),
        ] {
            assert_eq!(parse(text), Some(value), "{text}");
        }
        assert!(parse("NaN").unwrap().is_nan());
    }

    #[test]
    fn rejects_what_go_does() {
        for text in [
            "",
            "-",
            ".",
            "++5",
            "+-5",
            "1e",
            "1e+",
            "1f",
            "5s",
            "1 000",
            "1,000",
            "_1",
            "1_",
            "1__0",
            "1_e3",
            "1_.5",
            "1._5",
            "i_nf",
            "+nan",
            "0x",
            "0x10",
            "0x1p",
            "0xp1",
            "0x1.2.3p1",
            "0x+1p1",
            "0b1",
            "0o7",
            "1e999",
            "-1e999",
            "0x1p9999",
            "0x1p99999999999999999999",
            "0x100000000000000000000000p9223372036854775807",
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
    }
}
