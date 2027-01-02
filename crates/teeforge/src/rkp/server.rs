//! Google RKP 服务客户端 [Google RKP server client]
//!
//! 移植自 Duck-ToolBox 的 `duck-rkp::http`（MIT），但改用设备已有的
//! `curl` / `wget` 子进程，保持本项目不引入异步运行时。
//! Ported from `duck-rkp::http` (MIT), but re-implemented on top of the
//! device's existing `curl` / `wget` so this project keeps its synchronous model.

use crate::error::{Result, TfError};
use crate::logging::{self, Level};
use crate::process;
use crate::rkp::protocol::{decode, encode};
use crate::rkp::{unique_dir, write_private};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ciborium::value::Value;
use serde_json::json;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const MAX_RESPONSE: usize = 1024 * 1024;
const MAX_CHALLENGE_LEN: usize = 64;
const HTTP_TIMEOUT_SECS: u64 = 30;
const MAX_ERROR_BODY_BYTES: usize = 512;
const RETRY_DELAYS_MS: &[u64] = &[500, 1500];

fn server_fail(code: impl Into<String>, message: impl Into<String>) -> TfError {
    TfError::staged(
        "server",
        code,
        format!("RKP 服务 [RKP server]: {}", message.into()),
    )
}

fn transport_fail(code: impl Into<String>, message: impl Into<String>) -> TfError {
    TfError::staged(
        "transport",
        code,
        format!("RKP 传输 [RKP transport]: {}", message.into()),
    )
}

/// 取 challenge（`fetchEekChain` 的响应里带 anti-replay challenge）。
pub(crate) fn fetch_challenge(server: &str, fingerprint: &str, tmp_root: &Path) -> Result<Vec<u8>> {
    let url = method_url(server, "fetchEekChain")?;
    let body = encode(&Value::Map(vec![
        (
            Value::Text("fingerprint".into()),
            Value::Text(fingerprint.to_owned()),
        ),
        (Value::Text("id".into()), Value::Integer(42u64.into())),
    ]))?;
    let response = post(&url, &body, tmp_root)?;
    parse_challenge(&response)
}

/// 提交 CSR，返回拼接后的 leaf→root DER 链。
pub(crate) fn sign_certificates(
    server: &str,
    csr: &[u8],
    challenge: &[u8],
    tmp_root: &Path,
) -> Result<Vec<u8>> {
    let endpoint = method_url(server, "signCertificates")?;
    let url = format!("{endpoint}?challenge={}", URL_SAFE_NO_PAD.encode(challenge));
    let response = post(&url, csr, tmp_root)?;
    parse_certificates(&response)
}

/// 严格校验明文 HTTP 仅允许本机回环地址，防止 `http://localhost.evil.com` 或 `http://localhost@evil.com` 绕过。
/// Strictly allow plaintext HTTP only for loopback hosts, preventing prefix or userinfo spoofing.
fn is_loopback_http(base: &str) -> bool {
    for prefix in ["http://127.0.0.1", "http://localhost", "http://[::1]"] {
        let Some(rest) = base.strip_prefix(prefix) else {
            continue;
        };
        if rest.is_empty() || rest.starts_with('/') {
            return true;
        }
        if let Some(after_colon) = rest.strip_prefix(':') {
            let port = after_colon.split('/').next().unwrap_or("");
            if !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()) {
                return true;
            }
        }
    }
    false
}

fn method_url(server: &str, method: &str) -> Result<String> {
    let base = server.trim().trim_end_matches('/');
    if base.is_empty() || base.contains(['?', '#']) || base.contains(char::is_whitespace) {
        return Err(server_fail(
            "invalid_endpoint",
            "服务地址无效 [invalid endpoint]",
        ));
    }
    let https = base.starts_with("https://");
    if !https && !is_loopback_http(base) {
        return Err(server_fail(
            "insecure_endpoint",
            "服务地址必须是 https [endpoint must use https]",
        ));
    }
    Ok(format!("{base}:{method}"))
}

fn post(url: &str, body: &[u8], tmp_root: &Path) -> Result<Vec<u8>> {
    let directory = unique_dir(tmp_root)?;
    let result = (|| {
        let request = directory.join("request.bin");
        let response = directory.join("response.bin");
        write_private(&request, body)?;
        post_with_retry(
            || post_with_tools(url, &request, &response),
            std::thread::sleep,
        )
    })();
    let _ = fs::remove_dir_all(&directory);
    result
}

fn is_retryable(error: &TfError) -> bool {
    matches!(
        (error.stage(), error.code()),
        (
            Some("server"),
            Some("http_429" | "http_500" | "http_502" | "http_503" | "http_504")
        ) | (
            Some("transport"),
            Some("all_transports_failed" | "exec_failed" | "exit_nonzero")
        )
    )
}

fn post_with_retry(
    mut attempt: impl FnMut() -> Result<Vec<u8>>,
    mut sleep: impl FnMut(Duration),
) -> Result<Vec<u8>> {
    let mut last_error = match attempt() {
        Ok(bytes) => return Ok(bytes),
        Err(error) => error,
    };
    for (index, delay_ms) in RETRY_DELAYS_MS.iter().enumerate() {
        if !is_retryable(&last_error) {
            return Err(last_error);
        }
        logging::log(
            Level::Warn,
            format!(
                "RKP 请求遇到瞬态错误，{}ms 后重试（{}/{}）[Transient RKP error; retrying in {}ms]: {last_error}",
                delay_ms,
                index + 1,
                RETRY_DELAYS_MS.len(),
                delay_ms
            ),
        );
        sleep(Duration::from_millis(*delay_ms));
        match attempt() {
            Ok(bytes) => return Ok(bytes),
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

fn post_with_tools(url: &str, request: &Path, response: &Path) -> Result<Vec<u8>> {
    let mut attempts: Vec<(&str, Command)> = vec![
        ("curl", curl_command(url, request, response)),
        (
            "wget",
            wget_command(Path::new("wget"), false, url, request, response),
        ),
    ];
    for (busybox, label) in process::manager_busybox_paths() {
        attempts.push((label, wget_command(&busybox, true, url, request, response)));
    }
    attempts.push((
        "busybox wget",
        wget_command(Path::new("busybox"), true, url, request, response),
    ));

    let mut errors = Vec::new();
    for (label, command) in attempts {
        let _ = fs::remove_file(response);
        match run_post(command, label, response) {
            Ok(bytes) => {
                logging::log(
                    Level::Debug,
                    format!("RKP 传输工具 [RKP transport]: {label}"),
                );
                return Ok(bytes);
            }
            // 服务端已明确返回 HTTP 错误（如 444 未注册 / 4xx / 5xx）时直接透传，不掩盖为传输失败。
            // Propagate explicit server HTTP errors immediately instead of masking them as transport fallback errors.
            Err(error) if error.stage() == Some("server") => return Err(error),
            Err(error) => errors.push(format!("{label}: {error}")),
        }
    }
    Err(transport_fail(
        "all_transports_failed",
        format!(
            "所有传输工具均失败 [all transports failed]: {}",
            errors.join("; ")
        ),
    ))
}

fn curl_command(url: &str, request: &Path, response: &Path) -> Command {
    let mut command = Command::new("curl");
    let max_size = MAX_RESPONSE.to_string();
    command.args([
        "-sS",
        "--max-time",
        &HTTP_TIMEOUT_SECS.to_string(),
        "--connect-timeout",
        "10",
        "--max-filesize",
        &max_size,
        "--request",
        "POST",
        "--header",
        "Content-Type: application/cbor",
        "--header",
        "Accept: application/cbor",
        "--data-binary",
    ]);
    command
        .arg(format!("@{}", request.display()))
        .arg("--output")
        .arg(response)
        .arg("--write-out")
        .arg("%{http_code}")
        .arg(url);
    command
}

fn wget_command(
    program: &Path,
    is_busybox: bool,
    url: &str,
    request: &Path,
    response: &Path,
) -> Command {
    let mut command = Command::new(program);
    if is_busybox {
        command.arg("wget");
        command.args(["-q", "--timeout=30", "-O"]);
    } else {
        // GNU wget 在 -q 下会隐藏 HTTP 状态行；使用 -nv 以便解析 444/4xx/5xx。
        // GNU wget hides HTTP status under -q; use -nv so 444/4xx/5xx can be detected.
        command.args(["-nv", "--timeout=30", "-O"]);
    }
    command
        .arg(response)
        .arg("--header=Content-Type: application/cbor")
        .arg("--header=Accept: application/cbor")
        .arg("--post-file")
        .arg(request)
        .arg(url);
    command
}

fn read_error_body(path: &Path) -> Option<String> {
    use std::io::Read;
    let file = fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_ERROR_BODY_BYTES as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.is_empty() {
        return None;
    }
    match std::str::from_utf8(&bytes) {
        Ok(text) => {
            let clean = text.split_whitespace().collect::<Vec<_>>().join(" ");
            (!clean.is_empty()).then_some(clean)
        }
        Err(_) => Some(format!(
            "hex:{}",
            crate::hex_encode(&bytes[..bytes.len().min(64)])
        )),
    }
}

/// 从 wget / busybox wget stderr 中提取 HTTP 状态码（如 444、503），避免将服务端拒绝误报成传输失败。
/// Extract HTTP status code from wget/busybox stderr so server rejections (e.g., 444) are never masked.
fn parse_wget_http_status(stderr: &str) -> Option<u16> {
    for line in stderr.lines() {
        for marker in ["HTTP/1.1 ", "HTTP/1.0 ", "HTTP/2 ", "ERROR "] {
            if let Some(rest) = line.split(marker).nth(1) {
                let digits = rest
                    .bytes()
                    .take_while(u8::is_ascii_digit)
                    .collect::<Vec<_>>();
                if digits.len() == 3
                    && let Ok(code) = std::str::from_utf8(&digits).unwrap_or("").parse::<u16>()
                    && (400..600).contains(&code)
                {
                    return Some(code);
                }
            }
        }
    }
    None
}

fn http_status_error(status: u16, response: &Path) -> TfError {
    let body = read_error_body(response);
    let mut raw = json!({ "http_status": status });
    if let Some(excerpt) = &body {
        raw["body"] = json!(excerpt);
    }
    if status == 444 {
        return server_fail(
            "not_registered",
            "设备未在 Google RKP 注册 [device not registered]",
        )
        .with_raw(raw);
    }
    let detail = match &body {
        Some(excerpt) if !excerpt.starts_with("hex:") => format!("HTTP {status}: {excerpt}"),
        _ => format!("HTTP {status}"),
    };
    server_fail(format!("http_{status}"), detail).with_raw(raw)
}

fn run_post(command: Command, label: &str, response: &Path) -> Result<Vec<u8>> {
    let program = command.get_program().to_string_lossy().into_owned();
    let output = process::run_bounded(
        command,
        label,
        Duration::from_secs(HTTP_TIMEOUT_SECS + 10),
        32,
        "RKP 请求 [RKP request]",
    )
    .map_err(|error| transport_fail("exec_failed", error.to_string()))?;
    if !output.status.success() {
        let stderr_text = String::from_utf8_lossy(&output.stderr);
        if label != "curl"
            && let Some(status) = parse_wget_http_status(&stderr_text)
        {
            return Err(http_status_error(status, response));
        }
        let code = output.status.code().unwrap_or(128);
        let summary = process::stderr_summary_bounded(&output.stderr, 200);
        let detail = if summary.is_empty() {
            String::new()
        } else {
            format!(": {summary}")
        };
        return Err(transport_fail(
            "exit_nonzero",
            format!("{program} 退出码 {code} [exit code {code}]{detail}"),
        ));
    }
    if label == "curl" {
        let text = String::from_utf8_lossy(&output.stdout);
        let status = text.trim().parse::<u16>().map_err(|_| {
            transport_fail(
                "http_status_invalid",
                format!(
                    "curl 返回无效 HTTP 状态码 [invalid HTTP status]: {}",
                    text.trim()
                ),
            )
        })?;
        if !(200..300).contains(&status) {
            return Err(http_status_error(status, response));
        }
    }
    read_response(response)
}

fn read_response(path: &Path) -> Result<Vec<u8>> {
    use std::io::Read;
    let file = fs::File::open(path)
        .map_err(|_| server_fail("response_missing", "响应文件不存在 [response missing]"))?;
    let mut bytes = Vec::new();
    file.take((MAX_RESPONSE + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            server_fail(
                "response_unreadable",
                format!("读取响应失败 [read response]: {error}"),
            )
        })?;
    if bytes.is_empty() {
        return Err(server_fail("response_empty", "响应为空 [empty response]"));
    }
    if bytes.len() > MAX_RESPONSE {
        return Err(server_fail(
            "response_too_large",
            "响应超过 1 MiB [response exceeds 1 MiB]",
        ));
    }
    Ok(bytes)
}

fn parse_challenge(body: &[u8]) -> Result<Vec<u8>> {
    let value =
        decode(body).map_err(|error| server_fail("challenge_invalid", error.to_string()))?;
    let items = match &value {
        Value::Array(items) => items,
        _ => {
            return Err(server_fail(
                "challenge_invalid",
                "challenge 响应不是数组 [response is not an array]",
            ));
        }
    };
    let challenge = items
        .get(1)
        .and_then(|value| match value {
            Value::Bytes(bytes) => Some(bytes.as_slice()),
            _ => None,
        })
        .ok_or_else(|| {
            server_fail(
                "challenge_invalid",
                "challenge 响应缺少 challenge [missing challenge]",
            )
        })?;
    if challenge.is_empty() || challenge.len() > MAX_CHALLENGE_LEN {
        return Err(server_fail(
            "challenge_invalid",
            "challenge 长度无效 [invalid challenge length]",
        ));
    }
    Ok(challenge.to_vec())
}

fn parse_certificates(body: &[u8]) -> Result<Vec<u8>> {
    let value =
        decode(body).map_err(|error| server_fail("certificates_invalid", error.to_string()))?;
    let top = match &value {
        Value::Array(items) if !items.is_empty() => items.as_slice(),
        _ => {
            return Err(server_fail(
                "certificates_invalid",
                "签发响应为空 [empty issuance response]",
            ));
        }
    };
    let inner = match &top[0] {
        Value::Array(items) => items.as_slice(),
        _ => top,
    };
    if inner.len() < 2 {
        return Err(server_fail(
            "certificates_invalid",
            "签发响应缺少证书链 [missing certificate chains]",
        ));
    }
    let shared = match &inner[0] {
        Value::Bytes(bytes) => bytes,
        _ => {
            return Err(server_fail(
                "certificates_invalid",
                "共享证书链不是字节串 [shared chain is not bytes]",
            ));
        }
    };
    let unique = match &inner[1] {
        Value::Array(items) => items,
        _ => {
            return Err(server_fail(
                "certificates_invalid",
                "唯一证书链列表无效 [invalid unique chain list]",
            ));
        }
    };
    if unique.len() != 1 {
        return Err(server_fail(
            "certificates_invalid",
            format!(
                "预期一条证书链，实际 {} [expected one chain, got {}]",
                unique.len(),
                unique.len()
            ),
        ));
    }
    let unique = match &unique[0] {
        Value::Bytes(bytes) => bytes,
        _ => {
            return Err(server_fail(
                "certificates_invalid",
                "唯一证书链不是字节串 [unique chain is not bytes]",
            ));
        }
    };
    let mut chain = shared.clone();
    chain.extend_from_slice(unique);
    if chain.is_empty() || chain.len() > crate::rkp::MAX_CHAIN_BYTES {
        return Err(server_fail(
            "certificates_invalid",
            "证书链长度为 1..16384 字节 [chain length out of range]",
        ));
    }
    Ok(chain)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_value(value: Value) -> Vec<u8> {
        encode(&value).unwrap()
    }

    #[test]
    fn endpoint_requires_https_or_strict_loopback() {
        assert!(method_url("https://example.test/v1", "fetchEekChain").is_ok());
        assert!(method_url("http://127.0.0.1:8080/v1", "fetchEekChain").is_ok());
        assert!(method_url("http://127.0.0.1/v1", "fetchEekChain").is_ok());
        assert!(method_url("http://localhost", "fetchEekChain").is_ok());
        assert!(method_url("http://localhost:9000/v1", "fetchEekChain").is_ok());
        assert!(method_url("http://[::1]:8080/v1", "fetchEekChain").is_ok());

        for bad in [
            "http://example.test/v1",
            "https://example.test/v1?x=1",
            "http://localhost.attacker.tld/v1",
            "http://127.0.0.1.attacker.tld/v1",
            "http://localhost@attacker.tld/v1",
            "http://localhost:pass@attacker.tld/v1",
            "http://127.0.0.1:abc/v1",
        ] {
            let err = method_url(bad, "fetchEekChain").expect_err(bad);
            assert_eq!(err.stage(), Some("server"), "{bad}");
        }
    }

    #[test]
    fn challenge_and_certificate_errors_carry_server_stage() {
        let bad_challenge = encode_value(Value::Array(vec![
            Value::Array(vec![]),
            Value::Bytes(vec![1; 65]),
        ]));
        assert_eq!(
            parse_challenge(&bad_challenge).unwrap_err().stage(),
            Some("server")
        );

        let bad_certs = encode_value(Value::Array(vec![]));
        assert_eq!(
            parse_certificates(&bad_certs).unwrap_err().stage(),
            Some("server")
        );
    }

    #[test]
    fn challenge_is_read_from_second_item() {
        let body = encode_value(Value::Array(vec![
            Value::Array(vec![]),
            Value::Bytes(b"nonce".to_vec()),
        ]));
        assert_eq!(parse_challenge(&body).unwrap(), b"nonce");
    }

    #[test]
    fn challenge_length_is_bounded() {
        let body = encode_value(Value::Array(vec![
            Value::Array(vec![]),
            Value::Bytes(vec![1; 65]),
        ]));
        assert!(parse_challenge(&body).is_err());
    }

    #[test]
    fn certificate_chains_are_concatenated() {
        let body = encode_value(Value::Array(vec![Value::Array(vec![
            Value::Bytes(vec![1, 2]),
            Value::Array(vec![Value::Bytes(vec![3, 4])]),
        ])]));
        assert_eq!(parse_certificates(&body).unwrap(), vec![1, 2, 3, 4]);
    }

    #[test]
    fn multiple_unique_chains_are_rejected() {
        let body = encode_value(Value::Array(vec![Value::Array(vec![
            Value::Bytes(vec![1]),
            Value::Array(vec![Value::Bytes(vec![2]), Value::Bytes(vec![3])]),
        ])]));
        assert!(parse_certificates(&body).is_err());
    }

    #[test]
    fn retry_retries_transient_503_and_skips_444() {
        let mut attempts = 0;
        let ok = post_with_retry(
            || {
                attempts += 1;
                if attempts < 2 {
                    Err(server_fail("http_503", "HTTP 503"))
                } else {
                    Ok(vec![1, 2, 3])
                }
            },
            |_| {},
        )
        .expect("second attempt should succeed");
        assert_eq!(attempts, 2);
        assert_eq!(ok, vec![1, 2, 3]);

        let mut permanent_attempts = 0;
        let err = post_with_retry(
            || {
                permanent_attempts += 1;
                Err(server_fail("not_registered", "HTTP 444"))
            },
            |_| {},
        )
        .expect_err("444 must not retry");
        assert_eq!(permanent_attempts, 1);
        assert_eq!(err.code(), Some("not_registered"));
    }

    #[test]
    fn parses_wget_http_444_and_preserves_error_body() {
        assert_eq!(
            parse_wget_http_status("wget: server returned error: HTTP/1.1 444 No Response"),
            Some(444)
        );
        assert_eq!(
            parse_wget_http_status("2026-11-01 00:00:00 ERROR 503: Service Unavailable."),
            Some(503)
        );
        assert_eq!(parse_wget_http_status("wget: bad address"), None);

        let dir = std::env::temp_dir().join(format!("teeforge-rkp-errbody-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let resp = dir.join("response.bin");
        fs::write(&resp, b"Invalid CSR signature").unwrap();
        let err = http_status_error(400, &resp);
        assert_eq!(err.stage(), Some("server"));
        assert_eq!(err.code(), Some("http_400"));
        assert!(err.message().contains("Invalid CSR signature"));
        assert_eq!(
            err.raw()
                .and_then(|v| v.get("body"))
                .and_then(|v| v.as_str()),
            Some("Invalid CSR signature")
        );
        let _ = fs::remove_dir_all(dir);
    }
}
