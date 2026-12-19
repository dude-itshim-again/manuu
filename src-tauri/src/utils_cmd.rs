use aes_gcm::aead::rand_core::RngCore;
use aes_gcm::aead::OsRng;
use chrono::{DateTime, Local, TimeZone, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UtilityResult {
    pub kind_label: String,
    pub expression: String,
    pub answer: String,
    pub detail: String,
}

/// Tier 0 instant inline utility evaluator (<1 ms, purely in-memory, zero DB/network calls).
pub fn evaluate_inline_utility(input: &str) -> Option<UtilityResult> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }

    let lower = trimmed.to_lowercase();
    for reserved in [
        "open ", "launch ", "reopen ", "go to ", "show ", "kill ", "shell ", ">", "file:",
        "screen:", "clip:", "snip:", "bm:", "?", "ask:", "!",
    ] {
        if lower.starts_with(reserved) {
            return None;
        }
    }

    if let Some(res) = evaluate_dev_helper(trimmed, &lower) {
        return Some(res);
    }

    if let Some(res) = evaluate_unit_conversion(trimmed) {
        return Some(res);
    }

    evaluate_math(trimmed)
}

fn evaluate_dev_helper(trimmed: &str, lower: &str) -> Option<UtilityResult> {
    if lower == "uuid" {
        let uuid = generate_uuid_v4();
        return Some(UtilityResult {
            kind_label: "UUID v4".to_string(),
            expression: "uuid".to_string(),
            answer: uuid,
            detail: "Random RFC 4122 v4 identifier".to_string(),
        });
    }

    if lower == "ts" || lower == "now" {
        let now = Utc::now();
        let local_now = Local::now();
        return Some(UtilityResult {
            kind_label: "Timestamp".to_string(),
            expression: trimmed.to_string(),
            answer: now.timestamp().to_string(),
            detail: format!(
                "{} (UTC {})",
                local_now.format("%Y-%m-%d %H:%M:%S"),
                now.format("%H:%M:%S")
            ),
        });
    }

    if let Some(arg) = lower.strip_prefix("ts ").map(|_| trimmed[3..].trim()) {
        if let Ok(raw_num) = arg.parse::<i64>() {
            let (secs, nanos, unit_note) = if raw_num.abs() >= 1_000_000_000_000 {
                let s = raw_num.div_euclid(1000);
                let ms = raw_num.rem_euclid(1000) as u32;
                (s, ms * 1_000_000, "ms")
            } else {
                (raw_num, 0, "sec")
            };
            if let Some(utc_dt) = DateTime::<Utc>::from_timestamp(secs, nanos) {
                let local_dt = Local.from_utc_datetime(&utc_dt.naive_utc());
                let answer = local_dt.format("%Y-%m-%d %H:%M:%S").to_string();
                return Some(UtilityResult {
                    kind_label: "Timestamp".to_string(),
                    expression: trimmed.to_string(),
                    answer,
                    detail: format!("UTC ({unit_note}): {}", utc_dt.to_rfc3339()),
                });
            }
        }
    }

    if let Some(raw_text) = lower.strip_prefix("b64 ").map(|_| &trimmed[4..]) {
        if !raw_text.is_empty() {
            let encoded = base64_encode(raw_text.as_bytes());
            return Some(UtilityResult {
                kind_label: "Base64 Encode".to_string(),
                expression: trimmed.to_string(),
                answer: encoded,
                detail: format!("{} bytes -> Base64", raw_text.len()),
            });
        }
    }

    if let Some(raw_b64) = lower.strip_prefix("unb64 ").map(|_| trimmed[6..].trim()) {
        if !raw_b64.is_empty() {
            if let Ok(decoded_bytes) = base64_decode(raw_b64) {
                if let Ok(decoded_str) = String::from_utf8(decoded_bytes) {
                    return Some(UtilityResult {
                        kind_label: "Base64 Decode".to_string(),
                        expression: trimmed.to_string(),
                        answer: decoded_str,
                        detail: "Decoded UTF-8 text".to_string(),
                    });
                }
            }
        }
    }

    if let Some(raw_text) = lower.strip_prefix("wc ").map(|_| trimmed[3..].trim()) {
        if !raw_text.is_empty() {
            let words = raw_text.split_whitespace().count();
            let chars = raw_text.chars().count();
            let bytes = raw_text.len();
            return Some(UtilityResult {
                kind_label: "Word Count".to_string(),
                expression: trimmed.to_string(),
                answer: format!("{words} words, {chars} chars"),
                detail: format!("{bytes} UTF-8 bytes"),
            });
        }
    }

    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnitDimension {
    Length,
    Weight,
    Temperature,
    Data,
}

fn parse_unit(raw: &str) -> Option<(UnitDimension, &'static str, f64)> {
    match raw.trim().to_lowercase().as_str() {
        // Length -> base meters
        "mm" | "millimeter" | "millimeters" => Some((UnitDimension::Length, "mm", 0.001)),
        "cm" | "centimeter" | "centimeters" => Some((UnitDimension::Length, "cm", 0.01)),
        "m" | "meter" | "meters" => Some((UnitDimension::Length, "m", 1.0)),
        "km" | "kilometer" | "kilometers" => Some((UnitDimension::Length, "km", 1000.0)),
        "in" | "inch" | "inches" => Some((UnitDimension::Length, "in", 0.0254)),
        "ft" | "foot" | "feet" => Some((UnitDimension::Length, "ft", 0.3048)),
        "yd" | "yard" | "yards" => Some((UnitDimension::Length, "yd", 0.9144)),
        "mi" | "mile" | "miles" => Some((UnitDimension::Length, "mi", 1609.344)),

        // Weight -> base grams
        "mg" | "milligram" | "milligrams" => Some((UnitDimension::Weight, "mg", 0.001)),
        "g" | "gram" | "grams" => Some((UnitDimension::Weight, "g", 1.0)),
        "kg" | "kilogram" | "kilograms" => Some((UnitDimension::Weight, "kg", 1000.0)),
        "lb" | "lbs" | "pound" | "pounds" => Some((UnitDimension::Weight, "lb", 453.59237)),
        "oz" | "ounce" | "ounces" => Some((UnitDimension::Weight, "oz", 28.349523125)),

        // Temperature -> canonical code in factor (0=C, 1=F, 2=K)
        "c" | "celsius" | "degc" => Some((UnitDimension::Temperature, "°C", 0.0)),
        "f" | "fahrenheit" | "degf" => Some((UnitDimension::Temperature, "°F", 1.0)),
        "k" | "kelvin" => Some((UnitDimension::Temperature, "K", 2.0)),

        // Data -> base bytes (binary 1024)
        "b" | "byte" | "bytes" => Some((UnitDimension::Data, "B", 1.0)),
        "kb" | "kib" => Some((UnitDimension::Data, "KB", 1024.0)),
        "mb" | "mib" => Some((UnitDimension::Data, "MB", 1024.0 * 1024.0)),
        "gb" | "gib" => Some((UnitDimension::Data, "GB", 1024.0 * 1024.0 * 1024.0)),
        "tb" | "tib" => Some((UnitDimension::Data, "TB", 1024.0 * 1024.0 * 1024.0 * 1024.0)),

        _ => None,
    }
}

fn evaluate_unit_conversion(trimmed: &str) -> Option<UtilityResult> {
    let lower = trimmed.to_lowercase();
    let (left, right) = if let Some(idx) = lower.find(" to ") {
        (&trimmed[..idx], trimmed[idx + 4..].trim())
    } else if let Some(idx) = lower.find(" in ") {
        (&trimmed[..idx], trimmed[idx + 4..].trim())
    } else {
        return None;
    };

    if right.is_empty() || right.contains(' ') {
        return None;
    }

    let left_trimmed = left.trim();
    let split_idx = left_trimmed
        .char_indices()
        .find(|&(_, ch)| !(ch.is_ascii_digit() || ch == '.' || ch == '-' || ch == '+'))
        .map(|(i, _)| i)?;

    let num_str = left_trimmed[..split_idx].trim();
    let from_unit_str = left_trimmed[split_idx..].trim();
    if num_str.is_empty() || from_unit_str.is_empty() {
        return None;
    }

    let value: f64 = num_str.parse().ok()?;
    let (from_dim, from_label, from_factor) = parse_unit(from_unit_str)?;
    let (to_dim, to_label, to_factor) = parse_unit(right)?;
    if from_dim != to_dim {
        return None;
    }

    let converted = if from_dim == UnitDimension::Temperature {
        let celsius = match from_factor as i32 {
            0 => value,
            1 => (value - 32.0) * (5.0 / 9.0),
            2 => value - 273.15,
            _ => return None,
        };
        match to_factor as i32 {
            0 => celsius,
            1 => celsius * (9.0 / 5.0) + 32.0,
            2 => celsius + 273.15,
            _ => return None,
        }
    } else {
        (value * from_factor) / to_factor
    };

    let formatted = format_number(converted);
    Some(UtilityResult {
        kind_label: "Unit Converter".to_string(),
        expression: trimmed.to_string(),
        answer: format!("{formatted} {to_label}"),
        detail: format!("{} {from_label} = {formatted} {to_label}", format_number(value)),
    })
}

fn evaluate_math(trimmed: &str) -> Option<UtilityResult> {
    let has_math_signal = trimmed.contains('+')
        || trimmed.contains('-')
        || trimmed.contains('*')
        || trimmed.contains('/')
        || trimmed.contains('^')
        || trimmed.contains('%')
        || trimmed.contains('(');
    if !has_math_signal {
        return None;
    }

    // Avoid evaluating file paths, URLs, or normal English sentences with hyphens.
    if trimmed.contains(":\\") || trimmed.contains("://") || trimmed.contains("www.") {
        return None;
    }

    let normalized = preprocess_percent_of(trimmed);
    let val = meval::eval_str(&normalized).ok()?;
    if !val.is_finite() {
        return None;
    }

    let answer = format_number(val);
    Some(UtilityResult {
        kind_label: "Calculator".to_string(),
        expression: trimmed.to_string(),
        answer: answer.clone(),
        detail: format!("{trimmed} = {answer}"),
    })
}

fn preprocess_percent_of(expr: &str) -> String {
    let lower = expr.to_lowercase();
    if let Some(idx) = lower.find("% of ") {
        let lhs = expr[..idx].trim();
        let rhs = expr[idx + 5..].trim();
        if !lhs.is_empty() && !rhs.is_empty() {
            return format!("(({lhs}) / 100.0) * ({rhs})");
        }
    }
    expr.to_string()
}

fn format_number(n: f64) -> String {
    if (n.abs() - n.abs().round()).abs() < 1e-10 && n.abs() < 1e15 {
        return format!("{}", n.round() as i64);
    }
    let rounded = (n * 1_000_000.0).round() / 1_000_000.0;
    let s = format!("{rounded:.6}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" {
        "0".to_string()
    } else {
        s.to_string()
    }
}

pub fn generate_uuid_v4() -> String {
    let mut b = [0u8; 16];
    OsRng.fill_bytes(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13],
        b[14], b[15]
    )
}

pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = *chunk.get(1).unwrap_or(&0) as usize;
        let b2 = *chunk.get(2).unwrap_or(&0) as usize;
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(TABLE[(triple >> 18) & 0x3F] as char);
        out.push(TABLE[(triple >> 12) & 0x3F] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(triple >> 6) & 0x3F] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[triple & 0x3F] as char
        } else {
            '='
        });
    }
    out
}

fn base64_decode(input: &str) -> Result<Vec<u8>, ()> {
    fn val(b: u8) -> Result<u8, ()> {
        match b {
            b'A'..=b'Z' => Ok(b - b'A'),
            b'a'..=b'z' => Ok(b - b'a' + 26),
            b'0'..=b'9' => Ok(b - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(()),
        }
    }

    let bytes = input.trim().as_bytes();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return Err(());
    }

    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for chunk in bytes.chunks_exact(4) {
        let c0 = val(chunk[0])?;
        let c1 = val(chunk[1])?;
        let pad2 = chunk[2] == b'=';
        let pad3 = chunk[3] == b'=';
        let c2 = if pad2 { 0 } else { val(chunk[2])? };
        let c3 = if pad3 { 0 } else { val(chunk[3])? };

        out.push((c0 << 2) | (c1 >> 4));
        if !pad2 {
            out.push((c1 << 4) | (c2 >> 2));
        }
        if !pad3 {
            out.push((c2 << 6) | c3);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_math_conversions_and_dev_helpers() {
        let math = evaluate_inline_utility("(2500 * 1.18) / 2").expect("math");
        assert_eq!(math.kind_label, "Calculator");
        assert_eq!(math.answer, "1475");

        let pow = evaluate_inline_utility("2^16").expect("power");
        assert_eq!(pow.answer, "65536");

        let pct = evaluate_inline_utility("15% of 200").expect("percent");
        assert_eq!(pct.answer, "30");

        let conv = evaluate_inline_utility("120 km to miles").expect("km to miles");
        assert_eq!(conv.kind_label, "Unit Converter");
        assert!(conv.answer.starts_with("74.5645"));

        let temp = evaluate_inline_utility("100 c to f").expect("temp");
        assert_eq!(temp.answer, "212 °F");

        let data = evaluate_inline_utility("2 gb to mb").expect("data");
        assert_eq!(data.answer, "2048 MB");

        let enc = evaluate_inline_utility("b64 hello").expect("b64");
        assert_eq!(enc.answer, "aGVsbG8=");
        let dec = evaluate_inline_utility("unb64 aGVsbG8=").expect("unb64");
        assert_eq!(dec.answer, "hello");

        let id = evaluate_inline_utility("uuid").expect("uuid");
        assert_eq!(id.answer.len(), 36);

        assert!(evaluate_inline_utility("open whatsapp").is_none());
        assert!(evaluate_inline_utility("quarterly invoice").is_none());
    }
}
