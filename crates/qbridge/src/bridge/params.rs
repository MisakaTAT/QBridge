//! 桥接层共享的宽松 JSON 参数解析器（零拷贝借用 `&Value`）。

use crate::error::ActionError;
use serde_json::{Map, Value};

/// 解析有符号 64 位整数（接受 JSON 整数或无首尾空白的十进制字符串）。
pub(crate) fn int(value: &Value, label: &str) -> Result<i64, ActionError> {
    match value {
        Value::Number(number) => number
            .as_i64()
            .ok_or_else(|| ActionError::BadParam(format!("{label} must be an integer"))),
        Value::String(text) => text
            .parse()
            .map_err(|error| ActionError::BadParam(format!("{label} must be an integer: {error}"))),
        _ => Err(ActionError::BadParam(format!("{label} must be an integer"))),
    }
}

/// 从参数对象中读取必填有符号整数。
pub(crate) fn required_int(params: &Map<String, Value>, key: &str) -> Result<i64, ActionError> {
    let Some(value) = params.get(key) else {
        return Err(ActionError::BadParam(format!("{key} is required")));
    };
    if value.is_null() {
        return Err(ActionError::BadParam(format!("{key} is required")));
    }
    int(value, key)
}

/// 解析非负 64 位整数（接受 JSON 无符号整数或十进制字符串）。
pub(crate) fn uint(value: &Value, label: &str) -> Result<u64, ActionError> {
    match value {
        Value::Number(number) => number
            .as_u64()
            .ok_or_else(|| ActionError::BadParam(format!("{label} must be a positive integer"))),
        Value::String(text) => text.parse().map_err(|error| {
            ActionError::BadParam(format!("{label} must be a positive integer: {error}"))
        }),
        _ => Err(ActionError::BadParam(format!(
            "{label} must be a positive integer"
        ))),
    }
}

/// 解析可选无符号 32 位整数（缺省或 `null` 返回 `Ok(None)`）。
pub(crate) fn optional_u32(
    params: &Map<String, Value>,
    key: &str,
) -> Result<Option<u32>, ActionError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let parsed = uint(value, key)?;
            u32::try_from(parsed)
                .map(Some)
                .map_err(|_| ActionError::BadParam(format!("{key} must be a positive integer")))
        }
    }
}

/// 解析可选宽松布尔值：接受 `bool`、`0`/`1`、`"true"`/`"false"`/`"1"`/`"0"`；缺省或 `null` 返回 `None`。
pub(crate) fn optional_bool(
    params: &Map<String, Value>,
    key: &str,
) -> Result<Option<bool>, ActionError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(Value::Number(number)) => match number.as_u64() {
            Some(0) => Ok(Some(false)),
            Some(1) => Ok(Some(true)),
            _ => Err(ActionError::BadParam(format!("{key} must be a boolean"))),
        },
        Some(Value::String(value)) if value == "true" || value == "1" => Ok(Some(true)),
        Some(Value::String(value)) if value == "false" || value == "0" => Ok(Some(false)),
        Some(_) => Err(ActionError::BadParam(format!("{key} must be a boolean"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_lenient_integers_and_booleans_consistently() {
        let mut map = Map::new();
        map.insert("a".into(), json!("42"));
        map.insert("b".into(), json!(7));
        map.insert("pad".into(), json!(" 42 "));
        assert_eq!(required_int(&map, "a").unwrap(), 42);
        assert_eq!(required_int(&map, "b").unwrap(), 7);
        assert!(required_int(&map, "pad").is_err());
        assert!(required_int(&map, "missing").is_err());
        assert_eq!(optional_u32(&map, "a").unwrap(), Some(42));
        assert_eq!(optional_u32(&map, "missing").unwrap(), None);

        for (raw, expected) in [
            (json!(true), Some(true)),
            (json!(false), Some(false)),
            (json!(1), Some(true)),
            (json!(0), Some(false)),
            (json!("true"), Some(true)),
            (json!("false"), Some(false)),
            (json!("1"), Some(true)),
            (json!("0"), Some(false)),
            (Value::Null, None),
        ] {
            let mut m = Map::new();
            m.insert("flag".into(), raw);
            assert_eq!(optional_bool(&m, "flag").unwrap(), expected);
        }
        let mut bad = Map::new();
        bad.insert("flag".into(), json!(2));
        assert!(optional_bool(&bad, "flag").is_err());
    }
}
