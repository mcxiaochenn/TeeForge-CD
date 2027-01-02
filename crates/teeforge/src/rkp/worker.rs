//! TA 调用的隔离子进程 [Isolated TA worker process]
//!
//! 移植自 Duck-ToolBox 的 `duck-rkp-device::worker`（MIT）。
//! Ported from Duck-ToolBox `duck-rkp-device::worker` (MIT).
//!
//! 厂商库可能崩溃或挂起，无法在主进程内安全中断；由父进程写入请求，子进程调用 TA
//! 并回写 JSON 回执，父进程超时后 kill 并回收。
//! Vendor calls cannot be interrupted in-process; a child owns the call and the
//! parent kills and reaps it on timeout.

use crate::error::{Result, TfError};
use crate::process;
use crate::rkp::protocol;
use crate::rkp::ta::RawFrame;
use crate::rkp::{unique_dir, write_private};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(30);
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// 0xa000 字节的 base64 约 54 KB，回执还带诊断字段，留足余量。
/// A 0xa000-byte frame is ~54 KB in base64; leave room for diagnostics.
const MAX_REPLY_BYTES: usize = 96 * 1024;
/// Bionic 在 main 之前读取该值；保留默认命名空间以继续解析系统依赖。
/// Bionic reads this before main; the default namespace keeps system dependency links.
const VENDOR_LIBRARY_PATH: &str =
    "/system/lib64:/vendor/lib64:/odm/lib64:/vendor/lib64/hw:/odm/lib64/hw";

fn worker_fail(code: &'static str, message: impl Into<String>) -> TfError {
    TfError::staged("ta", code, message)
}

pub(crate) fn sign_with_variant(
    tmp_root: &Path,
    request: &[u8],
    variant: Option<usize>,
) -> Result<RawFrame> {
    let directory = unique_dir(tmp_root)?;
    let result = (|| {
        write_private(&directory.join("request.bin"), request)?;
        let executable = env::current_exe().map_err(|error| {
            worker_fail(
                "worker_failed",
                format!("无法定位当前可执行文件 [current_exe]: {error}"),
            )
        })?;
        let mut command = Command::new(&executable);
        command.arg("--rkp-ta-worker").arg(&directory);
        if let Some(index) = variant {
            command.arg(index.to_string());
        }
        command.env("LD_LIBRARY_PATH", VENDOR_LIBRARY_PATH);
        let output = process::run_bounded(
            command,
            "teeforge RKP worker",
            TIMEOUT,
            4096,
            "设备端 RKP 调用 [device RKP call]",
        )
        .map_err(|error| worker_fail("worker_failed", error.to_string()))?;
        if !output.status.success() {
            let code = output.status.code().unwrap_or(128);
            let detail = stderr_detail(&output.stderr);
            return Err(worker_fail(
                "worker_crashed",
                format!(
                    "RKP worker 退出码 {code}，厂商 ABI 可能不兼容 [worker exit {code}; vendor ABI may be incompatible]{detail}"
                ),
            )
            .with_raw(json!({ "exit_code": code })));
        }
        let reply = read_bounded(&directory.join("reply.json"), MAX_REPLY_BYTES)?;
        parse_reply(&reply)
    })();
    let _ = fs::remove_dir_all(&directory);
    result
}

/// 子进程入口：读取请求、调用 TA、写回执。
///
/// 回执必须保留结构化错误：早期用 `to_string()` 传字符串，父进程无法还原
/// `stage/code/hint/raw`，诊断信息（hex、长度）全部丢失。
/// Structured errors must survive the process boundary.
pub(crate) fn execute(directory: &Path, variant: Option<usize>) -> Result<()> {
    let result = (|| {
        let request = read_bounded(&directory.join("request.bin"), protocol::MAX_REQUEST_SIZE)?;
        protocol::ta_payload(&request)?;
        let options = match variant {
            Some(index) => crate::rkp::ta::PROBES
                .get(index)
                .map(|(_, opts)| *opts)
                .ok_or_else(|| {
                    worker_fail(
                        "unknown_variant",
                        "未知 TA 变体序号 [unknown TA variant index]",
                    )
                })?,
            None => crate::rkp::ta::CallOptions::default(),
        };
        crate::rkp::ta::request_with(&request, options)
    })();
    let reply = match result {
        Ok(frame) => json!({
            "ok": true,
            "status": frame.status,
            "head_hex": protocol::head_hex(&frame.bytes),
            "frame": STANDARD.encode(&frame.bytes),
        }),
        Err(error) => json!({ "ok": false, "error": crate::json::error_value(&error) }),
    };
    let encoded = serde_json::to_vec(&reply).map_err(|error| {
        worker_fail(
            "reply_encode",
            format!("编码 worker 回执失败 [encode reply]: {error}"),
        )
    })?;
    write_private(&directory.join("reply.json"), &encoded)
}

/// 逐个变体在独立子进程中探测。
///
/// 每个变体都会重新 dlopen 厂商库并构造对象：这样某一组触发崩溃时只丢失该组，
/// 而不是整轮探测；构造参数（security_level）不同也无法复用同一个对象。
/// Each variant gets its own child so a crash loses only that variant.
pub(crate) fn probe_all(tmp_root: &Path, request: &[u8]) -> Result<Vec<Value>> {
    let executable = env::current_exe().map_err(|error| {
        worker_fail(
            "worker_failed",
            format!("无法定位当前可执行文件 [current_exe]: {error}"),
        )
    })?;
    let mut results = Vec::new();
    for (index, (label, _)) in crate::rkp::ta::PROBES.iter().enumerate() {
        let directory = unique_dir(tmp_root)?;
        let outcome = (|| -> Result<Value> {
            write_private(&directory.join("request.bin"), request)?;
            let mut command = Command::new(&executable);
            command
                .arg("--rkp-ta-probe")
                .arg(&directory)
                .arg(index.to_string())
                .env("LD_LIBRARY_PATH", VENDOR_LIBRARY_PATH);
            let output = process::run_bounded(
                command,
                "teeforge RKP probe",
                PROBE_TIMEOUT,
                4096,
                "设备端 RKP 探测 [device RKP probe]",
            )
            .map_err(|error| worker_fail("probe_failed", error.to_string()))?;
            if !output.status.success() {
                return Ok(json!({
                    "variant": label,
                    "ok": false,
                    "crashed": true,
                    "exit": output.status.code(),
                    "stderr": stderr_detail(&output.stderr),
                }));
            }
            let reply = read_bounded(&directory.join("probe.json"), MAX_REPLY_BYTES)?;
            let mut value: Value = serde_json::from_slice(&reply).map_err(|error| {
                worker_fail(
                    "reply_invalid",
                    format!("解析探测回执失败 [decode probe]: {error}"),
                )
            })?;
            if value.is_object() {
                value["variant"] = json!(label);
            }
            Ok(value)
        })();
        let _ = fs::remove_dir_all(&directory);
        results.push(match outcome {
            Ok(value) => value,
            Err(error) => json!({ "variant": label, "ok": false, "error": error.to_string() }),
        });
    }
    Ok(results)
}

/// 子进程入口：按变体执行一次调用并写探测回执。
pub(crate) fn execute_probe(directory: &Path, index: usize) -> Result<()> {
    let result = (|| {
        let request = read_bounded(&directory.join("request.bin"), protocol::MAX_REQUEST_SIZE)?;
        protocol::ta_payload(&request)?;
        let (label, options) = crate::rkp::ta::PROBES.get(index).ok_or_else(|| {
            worker_fail("unknown_variant", "未知探测变体 [unknown probe variant]")
        })?;
        let call = crate::rkp::ta::probe(&request, *options)?;
        Ok(json!({
            "ok": true,
            "variant": label,
            "level": options.level,
            "buffer_len": options.buffer_len,
            "status": call.status,
            "written": crate::rkp::ta::written_len(&call.response),
            "response_head": protocol::head_hex(&call.response),
            "request_changed": crate::rkp::ta::request_changed(&call.request_before, &call.request_after),
            "request_before": protocol::head_hex(&call.request_before),
            "request_after": protocol::head_hex(&call.request_after),
        }))
    })();
    let reply = match result {
        Ok(value) => value,
        Err(error) => json!({ "ok": false, "error": crate::json::error_value(&error) }),
    };
    let encoded = serde_json::to_vec(&reply).map_err(|error| {
        worker_fail(
            "reply_encode",
            format!("编码探测回执失败 [encode probe]: {error}"),
        )
    })?;
    write_private(&directory.join("probe.json"), &encoded)
}

fn parse_reply(bytes: &[u8]) -> Result<RawFrame> {
    let value: Value = serde_json::from_slice(bytes).map_err(|error| {
        worker_fail(
            "reply_invalid",
            format!("解析 worker 回执失败 [decode reply]: {error}"),
        )
    })?;
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(restore_error(value.get("error")));
    }
    let frame = value
        .get("frame")
        .and_then(Value::as_str)
        .ok_or_else(|| worker_fail("reply_invalid", "worker 回执缺少 frame [missing frame]"))?;
    let decoded = STANDARD.decode(frame).map_err(|_| {
        worker_fail(
            "reply_invalid",
            "worker 回执 frame 解码失败 [frame decode failed]",
        )
    })?;
    if decoded.len() > protocol::BUFFER_SIZE {
        return Err(worker_fail(
            "reply_invalid",
            "worker 回执超过 TA 缓冲区 [reply exceeds TA buffer]",
        ));
    }
    let status = value.get("status").and_then(Value::as_i64).unwrap_or(0) as i32;
    Ok(RawFrame {
        bytes: decoded,
        status,
    })
}

/// 还原子进程错误；兼容旧版纯字符串回执。
fn restore_error(value: Option<&Value>) -> TfError {
    let Some(value) = value else {
        return worker_fail("reply_invalid", "worker 回执缺少错误信息 [missing error]");
    };
    if let Some(text) = value.as_str() {
        return worker_fail("worker_error", text);
    }
    let text = |key: &str| value.get(key).and_then(Value::as_str);
    TfError::from_parts(
        text("stage").or(Some("ta")),
        text("code").map(str::to_owned),
        text("message").unwrap_or("未知错误 [unknown error]"),
        text("hint").map(str::to_owned),
        value.get("raw").cloned(),
    )
}

fn read_bounded(path: &Path, limit: usize) -> Result<Vec<u8>> {
    use std::io::Read;
    let file = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)
                .map_err(|error| {
                    if error.raw_os_error() == Some(libc::ELOOP) {
                        worker_fail(
                            "reply_unreadable",
                            format!("{} 不能是符号链接 [must not be a symlink]", path.display()),
                        )
                    } else {
                        worker_fail(
                            "reply_unreadable",
                            format!("打开 {} 失败 [open failed]: {error}", path.display()),
                        )
                    }
                })?
        }
        #[cfg(not(unix))]
        {
            let metadata = fs::symlink_metadata(path).map_err(|error| {
                worker_fail(
                    "reply_unreadable",
                    format!("读取 {} 失败 [read failed]: {error}", path.display()),
                )
            })?;
            if !metadata.is_file() {
                return Err(worker_fail(
                    "reply_unreadable",
                    format!("{} 不是普通文件 [not a regular file]", path.display()),
                ));
            }
            fs::File::open(path).map_err(|error| {
                worker_fail(
                    "reply_unreadable",
                    format!("打开 {} 失败 [open failed]: {error}", path.display()),
                )
            })?
        }
    };
    let metadata = file.metadata().map_err(|error| {
        worker_fail(
            "reply_unreadable",
            format!("读取 {} 元数据失败 [stat failed]: {error}", path.display()),
        )
    })?;
    if !metadata.is_file() {
        return Err(worker_fail(
            "reply_unreadable",
            format!("{} 不是普通文件 [not a regular file]", path.display()),
        ));
    }
    let mut bytes = Vec::new();
    file.take((limit + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            worker_fail(
                "reply_unreadable",
                format!("读取 {} 失败 [read failed]: {error}", path.display()),
            )
        })?;
    if bytes.len() > limit {
        return Err(worker_fail(
            "reply_invalid",
            format!("{} 超出 {} 字节限制 [exceeds limit]", path.display(), limit),
        ));
    }
    Ok(bytes)
}

fn stderr_detail(stderr: &[u8]) -> String {
    let summary = process::stderr_summary_bounded(stderr, 200);
    if summary.is_empty() {
        String::new()
    } else {
        format!(": {summary}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_without_frame_is_rejected() {
        assert!(parse_reply(br#"{"ok":true}"#).is_err());
    }

    #[test]
    fn legacy_string_error_is_accepted() {
        let error =
            parse_reply(r#"{"ok":false,"error":"TA 返回状态 -18"}"#.as_bytes()).unwrap_err();
        assert!(error.to_string().contains("-18"));
    }

    #[test]
    fn structured_error_keeps_stage_and_raw() {
        let reply = br#"{"ok":false,"error":{"stage":"frame","code":"unparsed","message":"x","hint":"rkp.frame.unparsed","raw":{"head_hex":"00"}}}"#;
        let error = parse_reply(reply).unwrap_err();
        assert_eq!(error.stage(), Some("frame"));
        assert_eq!(error.code(), Some("unparsed"));
        assert_eq!(error.hint(), Some("rkp.frame.unparsed"));
        assert!(error.raw().is_some());
    }

    #[test]
    fn frame_is_decoded() {
        let frame = parse_reply(br#"{"ok":true,"status":0,"frame":"YWJj"}"#).unwrap();
        assert_eq!(frame.bytes, b"abc");
        assert_eq!(frame.status, 0);
    }

    #[test]
    fn non_regular_reply_files_are_rejected() {
        let directory =
            std::env::temp_dir().join(format!("teeforge-rkp-worker-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        assert!(read_bounded(&directory, 16).is_err());
        let _ = fs::remove_dir_all(directory);
    }
}
