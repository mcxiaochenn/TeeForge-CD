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
        post_with_tools(url, &request, &response)
    })();
    let _ = fs::remove_dir_all(&directory);
    result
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
        match run_post(command, label, response) {
            Ok(bytes) => {
                logging::log(
                    Level::Info,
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
    command.args([
        "-sS",
        "--max-time",
        &HTTP_TIMEOUT_SECS.to_string(),
        "--connect-timeout",
        "10",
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
    }
    command
        .args(["-q", "--timeout=30", "-O"])
        .arg(response)
        .arg("--header=Content-Type: application/cbor")
        .arg("--header=Accept: application/cbor")
        .arg("--post-file")
        .arg(request)
        .arg(url);
    command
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
        if status == 444 {
            return Err(server_fail(
                "not_registered",
                "设备未在 Google RKP 注册 [device not registered]",
            )
            .with_raw(json!({ "http_status": status })));
        }
        if !(200..300).contains(&status) {
            return Err(
                server_fail(format!("http_{status}"), format!("HTTP {status}"))
                    .with_raw(json!({ "http_status": status })),
            );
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
}
