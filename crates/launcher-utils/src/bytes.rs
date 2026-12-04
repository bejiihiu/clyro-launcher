//! Human-readable byte sizes and a matching parser.
//!
//! Formatting is delegated to `humansize` (binary units, `KiB`/`MiB`). The
//! parser exists because progress and cache settings eventually come back as
//! user text like `512 MiB`, and rejecting `512MiB` would be rude.

use humansize::{BINARY, format_size};

use crate::error::{Result, UtilsError};

/// Format a byte count with binary units (`0 B`, `1 KiB`, `1.5 MiB`).
pub fn format_bytes(bytes: u64) -> String {
    format_size(bytes, BINARY)
}

/// Parse a human byte size (`1024`, `1.5 MiB`, `10MB`, `2 GiB`).
///
/// `KB`/`MB`/... are decimal (powers of 1000), `KiB`/`MiB`/... are binary
/// (powers of 1024). A bare number means bytes. Fractions are rounded to the
/// nearest byte; overflow and junk are rejected.
pub fn parse_bytes(input: &str) -> Result<u64> {
    let text = input.trim();
    if text.is_empty() {
        return Err(UtilsError::OutOfRange("empty byte size".to_owned()));
    }

    let number_end = text
        .find(|character: char| {
            !(character.is_ascii_digit() || character == '.' || character == ',')
        })
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(number_end);
    if number.is_empty() {
        return Err(UtilsError::OutOfRange(format!(
            "`{input}` does not start with a number"
        )));
    }

    let value: f64 = number
        .replace(',', ".")
        .parse()
        .map_err(|_| UtilsError::OutOfRange(format!("invalid number in `{input}`")))?;

    let unit = unit.trim().to_ascii_lowercase().replace(' ', "");
    let multiplier = match unit.as_str() {
        "" | "b" | "byte" | "bytes" => 1.0,
        "k" | "kb" | "kilobyte" | "kilobytes" => 1_000.0,
        "m" | "mb" | "megabyte" | "megabytes" => 1_000_000.0,
        "g" | "gb" | "gigabyte" | "gigabytes" => 1_000_000_000.0,
        "t" | "tb" | "terabyte" | "terabytes" => 1_000_000_000_000.0,
        "kib" | "kibibyte" | "kibibytes" => 1024.0,
        "mib" | "mebibyte" | "mebibytes" => 1024.0 * 1024.0,
        "gib" | "gibibyte" | "gibibytes" => 1024.0 * 1024.0 * 1024.0,
        "tib" | "tebibyte" | "tebibytes" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        other => {
            return Err(UtilsError::OutOfRange(format!(
                "unknown byte unit `{other}`"
            )));
        }
    };

    let bytes = value * multiplier;
    if !bytes.is_finite() || bytes < 0.0 || bytes >= u64::MAX as f64 {
        return Err(UtilsError::OutOfRange(format!(
            "`{input}` does not fit in a u64"
        )));
    }
    Ok(bytes.round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_binary_units() {
        assert!(format_bytes(0).contains('0'));
        assert!(format_bytes(1024).contains("KiB"));
        assert!(format_bytes(1536).contains("KiB"));
        assert!(format_bytes(1024 * 1024).contains("MiB"));
    }

    #[test]
    fn parses_bare_and_suffixed_sizes() {
        assert_eq!(parse_bytes("1024").unwrap(), 1024);
        assert_eq!(parse_bytes("1 KiB").unwrap(), 1024);
        assert_eq!(parse_bytes("1kib").unwrap(), 1024);
        assert_eq!(parse_bytes("1.5 MiB").unwrap(), 1_572_864);
        assert_eq!(parse_bytes("10MB").unwrap(), 10_000_000);
        assert_eq!(parse_bytes("2 GiB").unwrap(), 2 * 1024 * 1024 * 1024);
        assert_eq!(parse_bytes(" 1,5 KiB ").unwrap(), 1536);
        assert_eq!(parse_bytes("0").unwrap(), 0);
    }

    #[test]
    fn rejects_junk_and_overflow() {
        assert!(parse_bytes("").is_err());
        assert!(parse_bytes("abc").is_err());
        assert!(parse_bytes("-1 KiB").is_err());
        assert!(parse_bytes("1 XB").is_err());
        assert!(parse_bytes("99999999999999999999 TiB").is_err());
    }
}
