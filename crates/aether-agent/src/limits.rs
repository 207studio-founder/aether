use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LimitU64(pub Option<u64>);

impl std::str::FromStr for LimitU64 {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_optional_u64_limit(s).map(Self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LimitU32(pub Option<u32>);

impl std::str::FromStr for LimitU32 {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_optional_u32_limit(s).map(Self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LimitUsize(pub Option<usize>);

impl std::str::FromStr for LimitUsize {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_optional_usize_limit(s).map(Self)
    }
}

pub fn parse_optional_u64_limit(raw: &str) -> Result<Option<u64>, String> {
    let norm = raw.trim().to_ascii_lowercase();
    if norm.is_empty() {
        return Err("limit value cannot be empty".into());
    }
    match norm.as_str() {
        "0" | "unlimited" | "none" | "inf" | "infinity" => Ok(None),
        _ => {
            if norm.starts_with('-') {
                return Err(format!(
                    "invalid limit '{raw}': expected positive integer, 0, or \"unlimited\""
                ));
            }
            let val = norm.parse::<u64>().map_err(|_| {
                format!("invalid limit '{raw}': expected positive integer, 0, or \"unlimited\"")
            })?;
            Ok(if val == 0 { None } else { Some(val) })
        }
    }
}

pub fn parse_optional_u32_limit(raw: &str) -> Result<Option<u32>, String> {
    match parse_optional_u64_limit(raw)? {
        None => Ok(None),
        Some(v) => u32::try_from(v)
            .map(Some)
            .map_err(|_| format!("invalid limit '{raw}': value exceeds u32::MAX")),
    }
}

pub fn parse_optional_usize_limit(raw: &str) -> Result<Option<usize>, String> {
    match parse_optional_u64_limit(raw)? {
        None => Ok(None),
        Some(v) => usize::try_from(v)
            .map(Some)
            .map_err(|_| format!("invalid limit '{raw}': value exceeds usize::MAX")),
    }
}

pub fn parse_json_u64_limit(
    raw: Option<&Value>,
    field: &str,
    default: Option<u64>,
) -> Result<Option<u64>, String> {
    let Some(val) = raw else {
        return Ok(default);
    };
    match val {
        Value::Null => Ok(None),
        Value::Number(n) => {
            let Some(v) = n.as_u64() else {
                return Err(format!(
                    "invalid {field}: expected non-negative integer, null, or \"unlimited\""
                ));
            };
            Ok(if v == 0 { None } else { Some(v) })
        }
        Value::String(s) => parse_optional_u64_limit(s).map_err(|e| format!("{field}: {e}")),
        _ => Err(format!(
            "invalid {field}: expected non-negative integer, null, or \"unlimited\""
        )),
    }
}

pub fn parse_json_u32_limit(
    raw: Option<&Value>,
    field: &str,
    default: Option<u32>,
) -> Result<Option<u32>, String> {
    match parse_json_u64_limit(raw, field, default.map(u64::from))? {
        None => Ok(None),
        Some(v) => u32::try_from(v)
            .map(Some)
            .map_err(|_| format!("invalid {field}: value exceeds u32::MAX")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cli_limit_parsers_accept_unlimited_and_positive_and_reject_invalid() {
        assert_eq!(parse_optional_u64_limit("0").unwrap(), None);
        assert_eq!(parse_optional_u64_limit("unlimited").unwrap(), None);
        assert_eq!(parse_optional_u64_limit("NONE").unwrap(), None);
        assert_eq!(parse_optional_u64_limit("inf").unwrap(), None);
        assert_eq!(parse_optional_u64_limit("24").unwrap(), Some(24));
        assert_eq!(parse_optional_u32_limit("250000").unwrap(), Some(250_000));
        assert_eq!(parse_optional_usize_limit("0").unwrap(), None);

        assert!(parse_optional_u64_limit("").is_err());
        assert!(parse_optional_u64_limit("-1").is_err());
        assert!(parse_optional_u64_limit("bogus").is_err());
        assert!(parse_optional_u32_limit("4294967296").is_err());
    }

    #[test]
    fn json_limit_parsers_handle_absent_null_unlimited_bounds_and_errors() {
        assert_eq!(parse_json_u64_limit(None, "max_turns", None).unwrap(), None);
        assert_eq!(
            parse_json_u64_limit(None, "max_turns", Some(24)).unwrap(),
            Some(24)
        );
        assert_eq!(
            parse_json_u64_limit(Some(&json!(null)), "max_turns", Some(24)).unwrap(),
            None
        );
        assert_eq!(
            parse_json_u64_limit(Some(&json!(0)), "max_turns", Some(24)).unwrap(),
            None
        );
        assert_eq!(
            parse_json_u64_limit(Some(&json!("unlimited")), "max_turns", Some(24)).unwrap(),
            None
        );
        assert_eq!(
            parse_json_u32_limit(Some(&json!(250_000)), "max_tokens", None).unwrap(),
            Some(250_000)
        );

        assert!(parse_json_u32_limit(Some(&json!(-1)), "max_tokens", None).is_err());
        assert!(parse_json_u32_limit(Some(&json!(1.5)), "max_tokens", None).is_err());
        assert!(parse_json_u64_limit(Some(&json!(true)), "shell_timeout_s", None).is_err());
        assert!(parse_json_u64_limit(Some(&json!("bad")), "max_turns", None).is_err());
    }
}
