//! `--json` 输出外壳 [JSON envelope for `--json` mode]
//!
//! 约定 [Contract]
//! - 成功：`{"ok":true,"data":{...}}`
//! - 失败：`{"ok":false,"error":{"stage":..,"code":..,"message":..,"hint":..,"raw":..}}`
//! - JSON 只写 stdout；日志仍走 stderr（`logging` 已固定为 eprintln），互不污染。
//! - 无论成功失败退出码仍保持原有语义，调用方两者都要检查。

use crate::error::TfError;
use serde_json::{Value, json};

/// 打印成功信封。
pub(crate) fn ok(data: Value) {
    println!("{}", json!({ "ok": true, "data": data }));
}

/// 将结构化错误转为 JSON 对象，供 `--json` 信封与 worker 回执共用。
/// Serialize a `TfError` into a JSON object shared by `--json` envelopes and worker replies.
pub(crate) fn error_value(error: &TfError) -> Value {
    let mut payload = json!({
        "message": error.message(),
    });
    if let Some(value) = error.stage() {
        payload["stage"] = json!(value);
    }
    if let Some(value) = error.code() {
        payload["code"] = json!(value);
    }
    if let Some(value) = error.hint() {
        payload["hint"] = json!(value);
    }
    if let Some(value) = error.raw() {
        payload["raw"] = value.clone();
    }
    payload
}

/// 打印失败信封，并返回应使用的退出码。
pub(crate) fn fail(error: &TfError) -> i32 {
    println!("{}", json!({ "ok": false, "error": error_value(error) }));
    1
}

/// 便捷入口：成功打印数据并返回 0，失败打印信封并返回 1。
pub(crate) fn finish(result: crate::error::Result<Value>) -> i32 {
    match result {
        Ok(data) => {
            ok(data);
            0
        }
        Err(error) => fail(&error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_value_preserves_all_structured_fields() {
        let error = TfError::staged("ta", "-18", "rejected")
            .with_hint("rkp.ta.status")
            .with_raw(json!({ "keymint": -18 }));
        let value = error_value(&error);
        assert_eq!(value["stage"], json!("ta"));
        assert_eq!(value["code"], json!("-18"));
        assert_eq!(value["message"], json!("rejected"));
        assert_eq!(value["hint"], json!("rkp.ta.status"));
        assert_eq!(value["raw"]["keymint"], json!(-18));
    }

    #[test]
    fn error_value_omits_absent_optional_fields() {
        let value = error_value(&TfError::new("plain"));
        assert_eq!(value, json!({ "message": "plain" }));
    }
}
