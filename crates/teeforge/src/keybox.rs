use crate::atomic_file;
use crate::backend::{self, BackendStatus, WritePolicy};
use crate::config::{Config, KeyboxSource};
use crate::error::{Result, TfError};
use crate::lock;
use crate::logging::{self, Level};
use crate::process;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const MAX_DOWNLOAD: usize = 2 * 1024 * 1024;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(20);
/// 单次 URL 下载跨工具回退的总时间上限，避免断网/黑洞环境级联超时。
/// Total per-URL budget across tool fallbacks to prevent cascading blackhole timeouts.
const TOTAL_DOWNLOAD_BUDGET: Duration = Duration::from_secs(25);

#[derive(Debug)]
enum DownloadError {
    /// 服务端明确返回 HTTP 404（当月槽位尚未发布）：不换工具，仅回退上月。
    NotFound(TfError),
    /// 本地不存在该下载工具或工具本身不兼容（缺库/不支持参数/缺少 HTTPS 能力）：尝试下一个工具。
    ToolUnavailable(TfError),
    /// 网络不可达 / 超时 / 非 404 HTTP 错误：快速失败，不换工具也不跨月级联重试。
    Transport(TfError),
}

impl DownloadError {
    fn into_error(self) -> TfError {
        match self {
            Self::NotFound(e) | Self::ToolUnavailable(e) | Self::Transport(e) => e,
        }
    }

    #[cfg(test)]
    fn as_error(&self) -> &TfError {
        match self {
            Self::NotFound(e) | Self::ToolUnavailable(e) | Self::Transport(e) => e,
        }
    }
}

fn without_ascii_whitespace(data: &[u8]) -> Cow<'_, [u8]> {
    if data.iter().any(u8::is_ascii_whitespace) {
        Cow::Owned(
            data.iter()
                .copied()
                .filter(|byte| !byte.is_ascii_whitespace())
                .collect(),
        )
    } else {
        Cow::Borrowed(data)
    }
}

fn decode_text(encoded: &str, label: &str) -> Result<String> {
    let bytes = STANDARD
        .decode(encoded)
        .map_err(|_| TfError::new(format!("{label} base64 解码失败 [decode failed]")))?;
    String::from_utf8(bytes).map_err(|_| TfError::new(format!("{label} 不是 UTF-8 [is not UTF-8]")))
}

fn decode_transport_base64(data: &[u8], error: impl Into<String>) -> Result<Vec<u8>> {
    let normalized = without_ascii_whitespace(data);
    STANDARD
        .decode(normalized.as_ref())
        .map_err(|_| TfError::new(error))
}

fn endpoints() -> Result<(String, String)> {
    let cdn = decode_text(
        &[
            "aHR0cHM6Ly90",
            "ZWVmb3JnZS5t",
            "Y3hpYW9jaGVu",
            "LnRvcC9maWxl",
            "cy9rZXlib3gv",
        ]
        .concat(),
        "CDN URL",
    )?;
    let public_key = decode_text(
        &[
            "c3NoLWVkMjU1MTkg",
            "QUFBQUMzTnphQzFs",
            "WkRJMU5URTVBQUFB",
            "SUU5K1J3NVhadklV",
            "bW1Wc3pKR0FZRHIwV0krRWp6cHFnSCtVZ0NwL05pZlM=",
        ]
        .concat(),
        "Public key",
    )?;
    Ok((cdn, public_key))
}

/// 零 fork 计算当前年月 `YYYY-MM`（本地时区，失败回落 UTC）。
/// Zero-fork `YYYY-MM` computation from system clock.
fn current_month() -> Result<String> {
    let month = logging::format_year_month(logging::now());
    validate_month(&month)
}

fn validate_month(value: &str) -> Result<String> {
    let bytes = value.as_bytes();
    let month = value.get(5..).and_then(|part| part.parse::<u8>().ok());
    if bytes.len() == 7
        && bytes[4] == b'-'
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[5..].iter().all(u8::is_ascii_digit)
        && month.is_some_and(|month| (1..=12).contains(&month))
    {
        return Ok(value.to_owned());
    }
    Err(TfError::new(format!(
        "系统月份格式无效 [Invalid system month format]: {value}"
    )))
}

/// 远程槽位按月轮换；设备本地月份可能早于发布方（UTC + CI 延迟），
/// 因此仅在收到 HTTP 404 时允许回退到最近已发布的月份。
/// Remote slots rotate monthly; fall back to earlier months only on HTTP 404.
const REMOTE_MONTH_CANDIDATES: u8 = 3;

fn candidate_months(current: &str) -> Result<Vec<String>> {
    let month = validate_month(current)?;
    let mut year: i32 = month[..4]
        .parse()
        .map_err(|_| TfError::new("系统年份无效 [Invalid system year]"))?;
    let mut number: i32 = month[5..]
        .parse()
        .map_err(|_| TfError::new("系统月份无效 [Invalid system month]"))?;
    let mut months = Vec::with_capacity(REMOTE_MONTH_CANDIDATES as usize);
    for _ in 0..REMOTE_MONTH_CANDIDATES {
        months.push(format!("{year:04}-{number:02}"));
        number -= 1;
        if number == 0 {
            number = 12;
            year -= 1;
        }
    }
    Ok(months)
}

fn slot_filename(month: &str, slot: u8) -> Result<String> {
    validate_month(month)?;
    if !(1..=3).contains(&slot) {
        return Err(TfError::new("远程槽位无效 [Invalid remote slot]"));
    }
    let input = if slot == 1 {
        month.to_owned()
    } else {
        format!("{month}_slot_{slot}")
    };
    let digest = Sha256::digest(input.as_bytes());
    Ok(crate::hex_encode(&digest[..6]))
}

pub(crate) fn read_limited(mut reader: impl Read) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    reader
        .by_ref()
        .take((MAX_DOWNLOAD + 1) as u64)
        .read_to_end(&mut data)?;
    if data.is_empty() {
        return Err(TfError::new("下载结果为空 [Downloaded response is empty]"));
    }
    if data.len() > MAX_DOWNLOAD {
        return Err(TfError::new(
            "下载结果超过 2 MiB 限制 [Downloaded response exceeds the 2 MiB limit]",
        ));
    }
    Ok(data)
}

fn stderr_indicates_404(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("404 not found")
        || lower.contains("error 404")
        || lower.contains("http/1.0 404")
        || lower.contains("http/1.1 404")
        || lower.contains("http/2 404")
        || lower.contains("returned error: 404")
}

fn stderr_indicates_tool_unavailable(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    [
        "cannot link executable",
        "cannot locate symbol",
        "library not found",
        "unknown option",
        "unrecognized option",
        "invalid option",
        "illegal option",
        "not implemented",
        "protocol \"https\" not supported",
        "https not supported",
        "ssl_client",
        "no ssl",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn try_download_curl(url: &str, timeout: Duration) -> std::result::Result<Vec<u8>, DownloadError> {
    let mut command = Command::new("curl");
    let max_size = MAX_DOWNLOAD.to_string();
    let max_time_secs = timeout
        .as_secs()
        .saturating_sub(1)
        .clamp(1, DOWNLOAD_TIMEOUT.as_secs());
    let connect_timeout_secs = max_time_secs.min(10);
    let max_time = max_time_secs.to_string();
    let connect_timeout = connect_timeout_secs.to_string();
    command
        .args([
            "-sSL",
            "--connect-timeout",
            &connect_timeout,
            "--max-time",
            &max_time,
            "--max-filesize",
            &max_size,
            "-w",
            "\n%{http_code}",
        ])
        .arg(url);
    let output = process::run_bounded(
        command,
        "curl",
        timeout,
        MAX_DOWNLOAD + 16,
        "下载 Keybox [Download keybox]",
    )
    .map_err(|error| {
        if error.to_string().contains("无法启动 curl") {
            DownloadError::ToolUnavailable(error)
        } else {
            DownloadError::Transport(error)
        }
    })?;
    if !output.status.success() {
        let code = output.status.code().unwrap_or(128);
        let stderr = process::stderr_summary_bounded(&output.stderr, 200);
        let detail = if stderr.is_empty() {
            String::new()
        } else {
            format!(": {stderr}")
        };
        let err = TfError::new(format!(
            "curl 退出码 {code} [curl exit code {code}]{detail}"
        ));
        // 仅在工具本身缺失、缺库、不支持协议/选项或缺少 CA 路径时回退下一工具；
        // 网络/DNS/连接超时（如 exit 6/7/28）直接按 Transport 快速失败。
        if matches!(code, 1 | 2 | 77 | 126 | 127) || stderr_indicates_tool_unavailable(&stderr) {
            return Err(DownloadError::ToolUnavailable(err));
        }
        return Err(DownloadError::Transport(err));
    }
    // 解析末尾 `\n<http_code>` 行，精确区分 404 与其他 HTTP 状态。
    // Parse trailing `\n<http_code>` line to separate HTTP 404 from transport failures.
    let split = output
        .stdout
        .iter()
        .rposition(|&b| b == b'\n')
        .ok_or_else(|| {
            DownloadError::Transport(TfError::new(
                "curl 输出缺少状态码 [curl output missing HTTP status]",
            ))
        })?;
    let body = &output.stdout[..split];
    let status_text = String::from_utf8_lossy(&output.stdout[split + 1..]);
    let status = status_text.trim().parse::<u16>().map_err(|_| {
        DownloadError::Transport(TfError::new(format!(
            "curl 返回无效 HTTP 状态码 [invalid HTTP status]: {}",
            status_text.trim()
        )))
    })?;
    if status == 404 {
        return Err(DownloadError::NotFound(TfError::staged(
            "transport",
            "http_404",
            "远程槽位尚未发布 (HTTP 404) [Remote slot not found (HTTP 404)]",
        )));
    }
    if !(200..300).contains(&status) {
        return Err(DownloadError::Transport(TfError::staged(
            "transport",
            format!("http_{status}"),
            format!("远程服务器返回 HTTP {status} [Remote server returned HTTP {status}]"),
        )));
    }
    if body.is_empty() {
        return Err(DownloadError::Transport(TfError::new(
            "下载结果为空 [Downloaded response is empty]",
        )));
    }
    if body.len() > MAX_DOWNLOAD {
        return Err(DownloadError::Transport(TfError::new(
            "下载结果超过 2 MiB 限制 [Downloaded response exceeds the 2 MiB limit]",
        )));
    }
    Ok(body.to_vec())
}

fn try_download_bounded(
    program: &Path,
    args: &[&str],
    url: &str,
    timeout: Duration,
    limit: usize,
) -> std::result::Result<Vec<u8>, DownloadError> {
    let mut command = Command::new(program);
    command.args(args).arg(url);
    let label = program.to_string_lossy();
    let output = process::run_bounded(
        command,
        &label,
        timeout,
        limit,
        "下载 Keybox [Download keybox]",
    )
    .map_err(|error| {
        if error.to_string().contains("无法启动") {
            DownloadError::ToolUnavailable(error)
        } else {
            DownloadError::Transport(error)
        }
    })?;
    if !output.status.success() {
        let code = output.status.code().unwrap_or(128);
        let stderr = process::stderr_summary_bounded(&output.stderr, 200);
        if stderr_indicates_404(&stderr) {
            return Err(DownloadError::NotFound(TfError::staged(
                "transport",
                "http_404",
                "远程槽位尚未发布 (HTTP 404) [Remote slot not found (HTTP 404)]",
            )));
        }
        let detail = if stderr.is_empty() {
            String::new()
        } else {
            format!(": {stderr}")
        };
        let err = TfError::new(format!(
            "下载工具退出码 {code} [Downloader exit code {code}]{detail}"
        ));
        if matches!(code, 126 | 127) || stderr_indicates_tool_unavailable(&stderr) {
            return Err(DownloadError::ToolUnavailable(err));
        }
        return Err(DownloadError::Transport(err));
    }
    if output.stdout.is_empty() {
        return Err(DownloadError::Transport(TfError::new(
            "下载结果为空 [Downloaded response is empty]",
        )));
    }
    Ok(output.stdout)
}

enum ToolKind {
    Curl,
    Wget,
    BusyboxWget(PathBuf),
}

fn download(url: &str) -> std::result::Result<Vec<u8>, DownloadError> {
    // 优先 curl 以拿到精确 HTTP 状态码；随后仅在工具不可用时回退 wget 与管理器内置 busybox wget。
    // Prefer curl for exact HTTP status detection; fall back to wget/busybox only when the tool itself is unavailable.
    let mut tools: Vec<(ToolKind, &str)> = vec![(ToolKind::Curl, "curl"), (ToolKind::Wget, "wget")];
    for (busybox, label) in process::manager_busybox_paths() {
        tools.push((ToolKind::BusyboxWget(busybox), label));
    }
    download_with_budget(tools, TOTAL_DOWNLOAD_BUDGET, |kind, step_timeout| {
        let secs = step_timeout
            .as_secs()
            .saturating_sub(1)
            .clamp(1, DOWNLOAD_TIMEOUT.as_secs())
            .to_string();
        match kind {
            ToolKind::Curl => try_download_curl(url, step_timeout),
            ToolKind::Wget => try_download_bounded(
                Path::new("wget"),
                &["-nv", "-T", &secs, "-O", "-"],
                url,
                step_timeout,
                MAX_DOWNLOAD,
            ),
            ToolKind::BusyboxWget(busybox) => try_download_bounded(
                busybox,
                &["wget", "-q", "-T", &secs, "-O", "-"],
                url,
                step_timeout,
                MAX_DOWNLOAD,
            ),
        }
    })
}

fn download_with_budget<T>(
    tools: Vec<(T, &str)>,
    budget: Duration,
    mut attempt: impl FnMut(&T, Duration) -> std::result::Result<Vec<u8>, DownloadError>,
) -> std::result::Result<Vec<u8>, DownloadError> {
    let deadline = Instant::now() + budget;
    let mut errors = Vec::new();
    for (tool, label) in tools {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            errors.push(format!(
                "超过下载总时限（{}s）[download budget exceeded]",
                budget.as_secs()
            ));
            return Err(DownloadError::Transport(TfError::new(format!(
                "下载超时中止 [Download aborted by budget]: {}",
                errors.join("; ")
            ))));
        }
        let step_timeout = DOWNLOAD_TIMEOUT.min(remaining);
        match attempt(&tool, step_timeout) {
            Ok(data) => {
                logging::log(Level::Debug, format!("下载工具 [Download tool]: {label}"));
                return Ok(data);
            }
            // HTTP 404 表示该 URL 资源本身不存在，无需换其他工具重复请求同一 URL。
            // HTTP 404 means the resource is absent; stop immediately without trying other tools.
            Err(error @ DownloadError::NotFound(_)) => return Err(error),
            // 网络/超时/非 404 HTTP 错误立即快速失败，避免在断网黑洞下逐工具串行重复超时。
            // Fail fast on network/timeout/non-404 errors instead of cascading timeouts across tools.
            Err(DownloadError::Transport(error)) => {
                return Err(DownloadError::Transport(TfError::new(format!(
                    "{label}: {error}"
                ))));
            }
            Err(DownloadError::ToolUnavailable(error)) => {
                logging::log(
                    Level::Debug,
                    format!("跳过不可用工具 [skip unavailable tool] {label}: {error}"),
                );
                errors.push(format!("{label}: {error}"));
            }
        }
    }
    Err(DownloadError::ToolUnavailable(TfError::new(format!(
        "所有下载工具均不可用 [All download tools unavailable]: {}",
        errors.join("; ")
    ))))
}

fn decode_hex(data: &[u8]) -> Result<Vec<u8>> {
    let data = without_ascii_whitespace(data);
    if data.is_empty() || data.len() % 2 != 0 {
        return Err(TfError::new("hex 长度无效 [Invalid hex length]"));
    }
    fn nibble(value: u8) -> Option<u8> {
        match value {
            b'0'..=b'9' => Some(value - b'0'),
            b'a'..=b'f' => Some(value - b'a' + 10),
            b'A'..=b'F' => Some(value - b'A' + 10),
            _ => None,
        }
    }
    data.chunks_exact(2)
        .map(|pair| {
            let high = nibble(pair[0])
                .ok_or_else(|| TfError::new("非法 hex 字符 [Invalid hex character]"))?;
            let low = nibble(pair[1])
                .ok_or_else(|| TfError::new("非法 hex 字符 [Invalid hex character]"))?;
            Ok((high << 4) | low)
        })
        .collect()
}

fn decrypt(encrypted: &[u8], public_key: &str) -> Result<Vec<u8>> {
    let mut current = decode_transport_base64(
        encrypted,
        "首次 base64 解码失败 [First base64 decode failed]",
    )?;
    let key = Sha256::digest(public_key.as_bytes());
    for (index, byte) in current.iter_mut().enumerate() {
        *byte ^= key[index % key.len()];
    }
    for round in 1..=10 {
        current = decode_transport_base64(
            &current,
            format!("base64 第 {round} 层无效 [Invalid base64 at layer {round}]"),
        )?;
    }
    current = decode_hex(&current)?;
    for byte in &mut current {
        *byte = match *byte {
            b'a'..=b'm' | b'A'..=b'M' => *byte + 13,
            b'n'..=b'z' | b'N'..=b'Z' => *byte - 13,
            _ => *byte,
        };
    }
    crate::keybox_format::validate(&current)?;
    Ok(current)
}

struct SavedFile {
    bytes: Option<Vec<u8>>,
    metadata: Option<atomic_file::PreservedMetadata>,
}

impl SavedFile {
    fn read(path: &Path) -> Result<Self> {
        match fs::read(path) {
            Ok(bytes) => Ok(Self {
                bytes: Some(bytes),
                metadata: Some(atomic_file::PreservedMetadata::read(path)?),
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self {
                bytes: None,
                metadata: None,
            }),
            Err(error) => Err(error.into()),
        }
    }

    fn restore(&self, path: &Path) -> Result<()> {
        match (&self.bytes, &self.metadata) {
            (Some(bytes), Some(metadata)) => atomic_file::write_preserved(path, bytes, metadata),
            _ => match fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error.into()),
            },
        }
    }
}

struct KeyboxUpdate {
    path: PathBuf,
    data: Vec<u8>,
    original: SavedFile,
    backup: Option<(PathBuf, SavedFile)>,
    private: bool,
}

fn selection_bytes(path: &Path, config: &Config) -> Result<Vec<u8>> {
    let slot = config.keybox_remote_slot.to_string();
    crate::config::render_updated_keys(
        path,
        &[
            ("keybox_source", config.keybox_source.label()),
            ("keybox_remote_slot", &slot),
        ],
    )
}

fn install_keyboxes_with(
    paths: &[PathBuf],
    decoded: &[u8],
    force: bool,
    selection: Option<(&Path, &Config)>,
    mut write: impl FnMut(&Path, &[u8], bool, bool) -> Result<()>,
) -> Result<Vec<(PathBuf, bool)>> {
    let mut updates = Vec::new();
    let mut targets = Vec::new();
    for path in paths {
        let original = SavedFile::read(path)?;
        let changed = force || original.bytes.as_deref() != Some(decoded);
        targets.push((path.clone(), changed));
        if changed {
            let backup = if original.bytes.is_some() {
                let path = PathBuf::from(format!("{}.bak", path.display()));
                let saved = SavedFile::read(&path)?;
                Some((path, saved))
            } else {
                None
            };
            updates.push(KeyboxUpdate {
                path: path.clone(),
                data: decoded.to_vec(),
                original,
                backup,
                private: true,
            });
        }
    }
    if let Some((path, config)) = selection {
        if paths.iter().any(|target| target == path) {
            return Err(TfError::new(
                "配置路径不能与 Keybox 目标相同 [Config overlaps keybox target]",
            ));
        }
        let original = SavedFile::read(path)?;
        let data = selection_bytes(path, config)?;
        if original.bytes.as_deref() != Some(data.as_slice()) {
            updates.push(KeyboxUpdate {
                path: path.into(),
                data,
                original,
                backup: None,
                private: false,
            });
        }
    }
    for (index, update) in updates.iter().enumerate() {
        let result = write(
            &update.path,
            &update.data,
            update.private,
            update.backup.is_some(),
        )
        .and_then(|()| {
            let actual = fs::read(&update.path)?;
            if actual != update.data {
                return Err(TfError::staged(
                    "keybox",
                    "readback",
                    "写入回读不一致 [Written file verification failed]",
                ));
            }
            Ok(())
        });
        if let Err(error) = result {
            let mut rollback_errors = Vec::new();
            // 包含本次失败的写入，因为文件可能已替换但回读失败。
            // Include the failing write: replacement may have succeeded before readback.
            for previous in updates[..=index].iter().rev() {
                if let Err(e) = previous.original.restore(&previous.path) {
                    rollback_errors.push(e.to_string());
                }
                if let Some((path, saved)) = &previous.backup {
                    if let Err(e) = saved.restore(path) {
                        rollback_errors.push(e.to_string());
                    }
                }
            }
            if !rollback_errors.is_empty() {
                return Err(TfError::new(format!(
                    "Keybox 回滚失败 [Rollback failed]: {error}; {}",
                    rollback_errors.join("; ")
                )));
            }
            return Err(error);
        }
    }
    Ok(targets)
}

fn install_keyboxes_options(
    paths: &[PathBuf],
    decoded: &[u8],
    force: bool,
    selection: Option<(&Path, &Config)>,
) -> Result<Vec<(PathBuf, bool)>> {
    install_keyboxes_with(
        paths,
        decoded,
        force,
        selection,
        |path, bytes, private, backup| match (private, backup) {
            (true, true) => atomic_file::write_private_with_backup(path, bytes),
            (true, false) => {
                atomic_file::write_with_policy(path, bytes, WritePolicy::Private0600, None)
            }
            (false, _) => atomic_file::write_with_policy(path, bytes, WritePolicy::Standard, None),
        },
    )
}

#[cfg(test)]
fn install_keyboxes(paths: &[PathBuf], decoded: &[u8]) -> Result<Vec<(PathBuf, bool)>> {
    install_keyboxes_options(paths, decoded, false, None)
}

#[cfg(test)]
fn install_keybox(local: &Path, destination: &Path, decoded: &[u8]) -> Result<()> {
    install_keyboxes(&[local.to_path_buf(), destination.to_path_buf()], decoded).map(|_| ())
}

/// 单个 Keybox 写入目标明细（显式区分模块本地缓存与实际后端，保持 JSON 向后兼容）。
/// Individual keybox destination report distinguishing local cache from real backends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct KeyboxTargetReport {
    pub(crate) path: PathBuf,
    pub(crate) changed: bool,
    /// `"cache"` | `"backend"`
    pub(crate) role: &'static str,
    pub(crate) backend: Option<&'static str>,
    pub(crate) display_name: Option<&'static str>,
}

/// 安装结果：来源与每个目标的写入状态，供日志与 JSON 输出使用。
pub(crate) struct InstallReport {
    pub(crate) source: KeyboxSource,
    pub(crate) remote_slot: Option<u8>,
    pub(crate) targets: Vec<KeyboxTargetReport>,
}

pub(crate) fn fetch(config: &Config, force: bool, save: Option<&Path>) -> Result<InstallReport> {
    fetch_with(config, force, save, remote_keybox)
}

fn fetch_with(
    config: &Config,
    force: bool,
    save: Option<&Path>,
    fetch_remote: impl FnOnce(u8, bool) -> Result<Vec<u8>>,
) -> Result<InstallReport> {
    let source_desc = match config.keybox_source {
        KeyboxSource::Remote => format!(
            "远程池槽位 {} [remote slot {}]",
            config.keybox_remote_slot, config.keybox_remote_slot
        ),
        KeyboxSource::Rkp => "本机 RKP 产物 [local RKP artifacts]".to_owned(),
    };
    logging::log(
        Level::Info,
        format!("开始同步 Keybox（来源：{source_desc}）[Starting keybox sync]..."),
    );
    // 远程下载与解密在锁外执行，避免弱网长时间占锁导致并发目标/配置更新 lock_timeout；
    // 本机 RKP 读取与落盘均在锁内串行化，避免与 RKP 签发/删除并发互踩。
    // Download & decrypt outside the lock so slow networks never stall concurrent local writes;
    // hold the lock around local RKP read and all disk commits.
    let (decoded, _guard) = match config.keybox_source {
        KeyboxSource::Remote => {
            let decoded = fetch_remote(config.keybox_remote_slot, force)?;
            let guard = lock::acquire(&config.lock_path(), lock::DEFAULT_TIMEOUT)?;
            (decoded, guard)
        }
        KeyboxSource::Rkp => {
            let guard = lock::acquire(&config.lock_path(), lock::DEFAULT_TIMEOUT)?;
            let decoded = rkp_keybox(config)?;
            (decoded, guard)
        }
    };
    // `decrypt` 与 `rkp_keybox` 均已完成完整格式校验，这里跳过重复校验。
    // Both `decrypt` and `rkp_keybox` already validated the payload; skip redundant re-validation.
    let targets = install_validated(config, &decoded, force, save)?;

    let backend_summary = targets
        .iter()
        .filter(|target| target.role == "backend")
        .map(|target| {
            let name = target.display_name.or(target.backend).unwrap_or("backend");
            let state = if target.changed {
                "已更新 [updated]"
            } else {
                "已是最新 [unchanged]"
            };
            format!("{name}: {state}")
        })
        .collect::<Vec<_>>()
        .join("；");
    logging::log(
        Level::Info,
        format!("Keybox 同步完成（{source_desc}）[Keybox synced]: {backend_summary}"),
    );
    Ok(InstallReport {
        source: config.keybox_source,
        remote_slot: (config.keybox_source == KeyboxSource::Remote)
            .then_some(config.keybox_remote_slot),
        targets,
    })
}

/// 读取本机 RKP 产物；不联网、不回退。
fn rkp_keybox(config: &Config) -> Result<Vec<u8>> {
    let path = config.rkp_dir.join("keybox.xml");
    let bytes = match fs::read(&path) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(TfError::staged(
                "keybox",
                "rkp_missing",
                "本机 RKP 产物不存在，请先在 RKP 页面签发 [RKP artifacts missing]",
            )
            .with_hint("keybox.error.rkp_missing")
            .with_raw(serde_json::json!({ "path": path.display().to_string() })));
        }
        Err(error) => {
            return Err(TfError::staged(
                "keybox",
                "rkp_unreadable",
                format!("无法读取 RKP 产物 [cannot read RKP artifacts]: {error}"),
            )
            .with_raw(serde_json::json!({ "path": path.display().to_string() })));
        }
    };
    crate::keybox_format::validate(&bytes).map_err(|_| {
        TfError::staged(
            "keybox",
            "rkp_invalid",
            "RKP 产物格式无效 [Invalid RKP artifact]",
        )
        .with_hint("keybox.error.rkp_invalid")
    })?;
    Ok(bytes)
}

fn remote_keybox(slot: u8, force: bool) -> Result<Vec<u8>> {
    let (cdn, public_key) = endpoints()?;
    let current = current_month()?;
    remote_keybox_from(&current, slot, force, |month, slot, force| {
        let filename = slot_filename(month, slot).map_err(DownloadError::Transport)?;
        let mut url = format!("{cdn}{filename}");
        if force {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|_| {
                    DownloadError::Transport(TfError::new("系统时间无效 [Invalid system time]"))
                })?
                .as_nanos();
            url.push_str(&format!("?refresh={nonce}"));
        }
        let encrypted = download(&url)?;
        decrypt(&encrypted, &public_key).map_err(DownloadError::Transport)
    })
}

/// 依次尝试当前月及前两个月：仅在 HTTP 404（当月未发布）时回退上月，
/// 网络/传输错误直接中止，避免断网时跨月与多下载器级联阻塞。
/// Fall back across months only on HTTP 404; fail fast on transport errors to avoid cascading timeouts.
fn remote_keybox_from(
    current: &str,
    slot: u8,
    force: bool,
    mut fetch: impl FnMut(&str, u8, bool) -> std::result::Result<Vec<u8>, DownloadError>,
) -> Result<Vec<u8>> {
    let mut errors = Vec::new();
    for month in candidate_months(current)? {
        match fetch(&month, slot, force) {
            Ok(data) => {
                if month != current {
                    logging::log(
                        Level::Warn,
                        format!(
                            "当前月份槽位尚未发布，回退到 {month} [Current month slot not published; falling back to {month}]"
                        ),
                    );
                }
                return Ok(data);
            }
            Err(DownloadError::NotFound(error)) => {
                errors.push(format!("{month}: {error}"));
            }
            Err(other) => {
                let error = other.into_error();
                if errors.is_empty() {
                    return Err(TfError::new(format!(
                        "远程 Keybox 获取失败 [Remote keybox fetch failed] ({month}): {error}"
                    )));
                }
                errors.push(format!("{month}: {error}"));
                break;
            }
        }
    }
    Err(TfError::new(format!(
        "远程 Keybox 获取失败 [Remote keybox fetch failed]: {}",
        errors.join("; ")
    )))
}

#[cfg(test)]
fn install(
    config: &Config,
    decoded: &[u8],
    force: bool,
    save: Option<&Path>,
) -> Result<Vec<KeyboxTargetReport>> {
    crate::keybox_format::validate(decoded)?;
    install_validated(config, decoded, force, save)
}

fn install_validated(
    config: &Config,
    decoded: &[u8],
    force: bool,
    save: Option<&Path>,
) -> Result<Vec<KeyboxTargetReport>> {
    let mut planned: Vec<(
        PathBuf,
        &'static str,
        Option<&'static str>,
        Option<&'static str>,
    )> = Vec::new();
    for &adapter in backend::all() {
        let descriptor = adapter.descriptor();
        let Some(status) = adapter.probe_keybox(config) else {
            continue;
        };
        match status {
            BackendStatus::Ready { path, .. } => {
                if !planned.iter().any(|(existing, ..)| existing == &path) {
                    planned.push((
                        path,
                        "backend",
                        Some(descriptor.slug),
                        Some(descriptor.display_name),
                    ));
                }
            }
            BackendStatus::Broken { path, reason } => {
                return Err(TfError::new(format!(
                    "{} Keybox 目标异常，中止安装 [{} keybox target broken]: {}: {reason}",
                    descriptor.display_name,
                    descriptor.display_name,
                    path.display()
                )));
            }
            BackendStatus::NotInstalled
            | BackendStatus::Disabled { .. }
            | BackendStatus::Uninitialized { .. } => {}
        }
    }
    if planned.is_empty() {
        return Err(TfError::new(
            "未发现兼容目标目录，保留现有 Keybox [No compatible target directory found; existing Keybox preserved]",
        ));
    }
    fs::create_dir_all(&config.keybox_dir)?;
    let local = config.keybox_dir.join("keybox.xml");
    if !planned.iter().any(|(existing, ..)| existing == &local) {
        planned.insert(0, (local, "cache", None, None));
    }
    let paths: Vec<PathBuf> = planned.iter().map(|(path, ..)| path.clone()).collect();
    let written =
        install_keyboxes_options(&paths, decoded, force, save.map(|path| (path, config)))?;
    Ok(planned
        .into_iter()
        .zip(written)
        .map(
            |((path, role, backend, display_name), (_, changed))| KeyboxTargetReport {
                path,
                changed,
                role,
                backend,
                display_name,
            },
        )
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &[u8] = include_bytes!("../../../tests/fixtures/keybox-valid.xml");

    #[test]
    fn slots_are_distinct_and_slot_one_is_backward_compatible() {
        let month = "2026-10";
        let legacy = format!("{:x}", Sha256::digest(month.as_bytes()));
        assert_eq!(slot_filename(month, 1).unwrap(), &legacy[..12]);
        let names = (1..=3)
            .map(|slot| slot_filename(month, slot).unwrap())
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(names.len(), 3);
        assert!(slot_filename(month, 0).is_err());
        assert!(slot_filename("2026-13", 1).is_err());
    }

    #[test]
    fn candidate_months_walk_back_across_year_boundary() {
        assert_eq!(
            candidate_months("2026-11").unwrap(),
            ["2026-11", "2026-10", "2026-09"]
        );
        assert_eq!(
            candidate_months("2026-01").unwrap(),
            ["2026-01", "2025-12", "2025-11"]
        );
        assert!(candidate_months("2026-13").is_err());
        assert!(candidate_months("26-01").is_err());
    }

    #[test]
    fn remote_fetch_falls_back_to_the_last_published_month_on_404() {
        let requested = std::cell::RefCell::new(Vec::new());
        let data = remote_keybox_from("2026-11", 2, false, |month, slot, _| {
            requested.borrow_mut().push((month.to_owned(), slot));
            if month == "2026-11" {
                Err(DownloadError::NotFound(TfError::new("404")))
            } else {
                Ok(b"payload".to_vec())
            }
        })
        .expect("previous month still published");
        assert_eq!(data, b"payload");
        assert_eq!(
            requested.borrow().as_slice(),
            [("2026-11".to_owned(), 2u8), ("2026-10".to_owned(), 2u8)]
        );
    }

    #[test]
    fn remote_fetch_stops_immediately_on_transport_error_without_cascading_months() {
        let requested = std::cell::RefCell::new(Vec::new());
        let err = remote_keybox_from("2026-11", 1, false, |month, _, _| {
            requested.borrow_mut().push(month.to_owned());
            Err(DownloadError::Transport(TfError::new(
                "network unreachable",
            )))
        })
        .expect_err("transport error must not cascade across months");
        assert_eq!(requested.borrow().as_slice(), ["2026-11"]);
        assert!(err.to_string().contains("network unreachable"));
    }

    #[test]
    fn remote_fetch_reports_every_attempted_month_on_all_404() {
        let error = remote_keybox_from("2026-02", 1, false, |month, _, _| {
            Err(DownloadError::NotFound(TfError::new(format!(
                "missing {month}"
            ))))
        })
        .expect_err("no published month available");
        let message = error.to_string();
        for month in ["2026-02", "2026-01", "2025-12"] {
            assert!(message.contains(month), "{message}");
        }
    }

    #[test]
    fn downloader_stops_on_404_and_transport_error_without_trying_remaining_tools() {
        let tools = vec![("first", "first"), ("second", "second")];
        let mut attempts = 0;
        let err = download_with_budget(tools, Duration::from_secs(5), |_, _| {
            attempts += 1;
            Err(DownloadError::NotFound(TfError::new("404")))
        })
        .expect_err("404 must short-circuit tool fallback");
        assert_eq!(attempts, 1);
        assert!(matches!(err, DownloadError::NotFound(_)));

        let tools = vec![("first", "first"), ("second", "second")];
        let mut transport_attempts = 0;
        let err = download_with_budget(tools, Duration::from_secs(5), |_, _| {
            transport_attempts += 1;
            Err(DownloadError::Transport(TfError::new("timed out")))
        })
        .expect_err("transport error must fail fast without cascading tools");
        assert_eq!(transport_attempts, 1);
        assert!(matches!(err, DownloadError::Transport(_)));
    }

    #[test]
    fn detects_404_from_wget_and_busybox_stderr() {
        assert!(stderr_indicates_404(
            "wget: server returned error: HTTP/1.1 404 Not Found"
        ));
        assert!(stderr_indicates_404(
            "2026-11-01 00:00:00 ERROR 404: Not Found."
        ));
        assert!(!stderr_indicates_404("wget: bad address 'example.invalid'"));
    }

    fn directory(label: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("teeforge-keybox-{label}-{}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn force_rewrites_identical_bytes_and_saves_selection_only_at_end() {
        let dir = directory("force-selection");
        let path = dir.join("keybox.xml");
        let config_path = dir.join("config.conf");
        fs::write(&path, VALID).unwrap();
        fs::write(&config_path, "# keep\ndebug=1\nkeybox_remote_slot = 1\n").unwrap();
        let config = Config {
            keybox_remote_slot: 3,
            ..Config::default()
        };
        let normal =
            install_keyboxes_options(std::slice::from_ref(&path), VALID, false, None).unwrap();
        assert_eq!(normal, vec![(path.clone(), false)]);
        assert!(!path.with_extension("xml.bak").exists());
        let forced = install_keyboxes_options(
            std::slice::from_ref(&path),
            VALID,
            true,
            Some((&config_path, &config)),
        )
        .unwrap();
        assert_eq!(forced, vec![(path.clone(), true)]);
        assert_eq!(fs::read(path.with_extension("xml.bak")).unwrap(), VALID);
        assert_eq!(fs::read(&path).unwrap(), VALID);
        let saved = fs::read_to_string(&config_path).unwrap();
        assert!(saved.contains("# keep\ndebug=1"));
        assert_eq!(saved.matches("keybox_remote_slot").count(), 1);
        assert_eq!(Config::load(&config_path).keybox_remote_slot, 3);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn readback_or_config_failure_restores_targets_backups_and_selection() {
        for corrupt in [false, true] {
            let dir = directory(if corrupt {
                "bad-readback"
            } else {
                "bad-config"
            });
            let first = dir.join("first.xml");
            let second = dir.join("second.xml");
            let backup = first.with_extension("xml.bak");
            let config_path = dir.join("config.conf");
            fs::write(&first, b"old-first").unwrap();
            fs::write(&backup, b"older-backup").unwrap();
            fs::write(&config_path, b"debug=1\nkeybox_remote_slot=1\n").unwrap();
            let config = Config {
                keybox_remote_slot: 2,
                ..Config::default()
            };
            let result = install_keyboxes_with(
                &[first.clone(), second.clone()],
                VALID,
                true,
                Some((&config_path, &config)),
                |path, data, private, needs_backup| {
                    if needs_backup {
                        atomic_file::write_private_with_backup(path, data)?;
                    } else if private {
                        atomic_file::write_private(path, data)?;
                    } else {
                        assert_eq!(fs::read(&first).unwrap(), VALID);
                        assert_eq!(fs::read(&second).unwrap(), VALID);
                        return Err(TfError::new("injected config failure"));
                    }
                    if corrupt && path == second {
                        fs::write(path, b"corrupt")?;
                    }
                    Ok(())
                },
            );
            assert!(result.is_err());
            assert_eq!(fs::read(&first).unwrap(), b"old-first");
            assert_eq!(fs::read(&backup).unwrap(), b"older-backup");
            assert!(!second.exists());
            assert_eq!(
                fs::read(&config_path).unwrap(),
                b"debug=1\nkeybox_remote_slot=1\n"
            );
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn invalid_install_preserves_existing_files_and_config() {
        let dir = directory("invalid-install");
        let target = dir.join("backend");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("keybox.xml"), b"old").unwrap();
        let config_path = dir.join("config.conf");
        let config = Config {
            target_txt: target.join("target.txt"),
            keybox_dir: dir.join("local"),
            teesim_config: dir.join("missing"),
            ..Config::default()
        };
        assert!(
            install(
                &config,
                b"<AndroidAttestation>broken",
                true,
                Some(&config_path)
            )
            .is_err()
        );
        assert_eq!(fs::read(target.join("keybox.xml")).unwrap(), b"old");
        assert!(!config_path.exists());
        assert!(!config.keybox_dir.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ci_python_to_module_decode_install_and_readback() {
        use std::io::Write;
        use std::process::Stdio;
        let script =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.github/scripts/keybox_sync.py");
        let dir = directory("ci-roundtrip");
        let target = dir.join("backend");
        fs::create_dir(&target).unwrap();
        for slot in 1..=3 {
            let xml = String::from_utf8(VALID.to_vec())
                .unwrap()
                .replace("synthetic-test", &format!("synthetic-slot-{slot}"));
            let rotated: Vec<u8> = xml
                .bytes()
                .map(|b| match b {
                    b'a'..=b'm' | b'A'..=b'M' => b + 13,
                    b'n'..=b'z' | b'N'..=b'Z' => b - 13,
                    _ => b,
                })
                .collect();
            let mut raw = rotated
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
                .into_bytes();
            for _ in 0..10 {
                raw = STANDARD.encode(raw).into_bytes();
            }
            // 使用真正的 CI 包装函数，避免测试复制一份相同实现。
            // Exercise the actual CI wrapper rather than duplicating it in the test.
            let mut child = Command::new(if cfg!(windows) { "python" } else { "python3" })
                .args(["-c", "import runpy,sys; m=runpy.run_path(sys.argv[1]); sys.stdout.buffer.write(m['wrap'](sys.stdin.buffer.read(), b'synthetic-key'))"])
                .arg(&script).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
            child.stdin.take().unwrap().write_all(&raw).unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success(), "CI wrapper failed");
            let decoded = decrypt(&output.stdout, "synthetic-key").unwrap();
            assert!(decoded == xml.as_bytes(), "decoded bytes differ");
            let config = Config {
                target_txt: target.join("target.txt"),
                keybox_dir: dir.join("local"),
                teesim_config: dir.join("missing"),
                keybox_remote_slot: slot,
                ..Config::default()
            };
            let config_path = dir.join("config.conf");
            let report = install(&config, &decoded, false, Some(&config_path)).unwrap();
            assert_eq!(report.len(), 2);
            assert_eq!(report[0].role, "cache");
            assert_eq!(report[0].backend, None);
            assert_eq!(report[1].role, "backend");
            assert_eq!(report[1].backend, Some("tricky"));
            for item in report {
                assert!(item.changed);
                assert!(fs::read(item.path).unwrap() == xml.as_bytes());
            }
            assert_eq!(Config::load(&config_path).keybox_remote_slot, slot);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn strict_hex_rejects_partial_and_invalid_input() {
        assert!(decode_hex(b"abc").is_err());
        assert!(decode_hex(b"00xz").is_err());
        assert!(decode_hex(b" \t\r\n").is_err());
        assert_eq!(decode_hex(b"4142").expect("valid hex"), b"AB");
    }

    #[test]
    fn hex_decoder_accepts_ascii_transport_whitespace() {
        assert_eq!(decode_hex(b" \t41\r\n42\n").expect("wrapped hex"), b"AB");
    }

    #[test]
    fn month_format_is_strict() {
        assert_eq!(validate_month("2026-09").expect("valid month"), "2026-09");
        assert!(validate_month("2026-13").is_err());
        assert!(validate_month("26-09").is_err());
    }

    #[test]
    fn download_limit_rejects_oversized_input() {
        let data = vec![b'x'; MAX_DOWNLOAD + 1];
        assert!(read_limited(data.as_slice()).is_err());
    }

    #[test]
    fn downloader_falls_back_on_unavailable_tool_and_respects_total_budget() {
        let tools = vec![("first", "first"), ("second", "second")];
        let mut attempts = 0;
        let result = download_with_budget(tools, Duration::from_secs(5), |name, _| {
            attempts += 1;
            if *name == "first" {
                Err(DownloadError::ToolUnavailable(TfError::new("missing")))
            } else {
                Ok(b"payload".to_vec())
            }
        })
        .expect("second downloader succeeds");
        assert_eq!(attempts, 2);
        assert_eq!(result, b"payload");

        let tools = vec![("first", "first"), ("second", "second")];
        let mut budget_attempts = 0;
        let err = download_with_budget(tools, Duration::from_millis(30), |_, _| {
            budget_attempts += 1;
            std::thread::sleep(Duration::from_millis(40));
            Err(DownloadError::ToolUnavailable(TfError::new("slow tool")))
        })
        .expect_err("expired budget must stop before next tool");
        assert_eq!(budget_attempts, 1);
        assert!(matches!(err, DownloadError::Transport(_)));
    }

    #[cfg(unix)]
    #[test]
    fn remote_fetch_downloads_outside_lock_and_acquires_lock_only_for_install() {
        let dir = directory("lock-outside-download");
        let target = dir.join("backend");
        fs::create_dir_all(&target).unwrap();
        let config = Config {
            target_txt: target.join("target.txt"),
            keybox_dir: dir.join("keybox"),
            teesim_config: dir.join("missing"),
            keybox_source: KeyboxSource::Remote,
            ..Config::default()
        };
        let lock_path = config.lock_path();
        let mut lock_was_free_during_download = false;

        let report = fetch_with(&config, false, None, |_, _| {
            // 模拟并发进程在下载期间获取跨进程锁：锁必须空闲。
            let concurrent = lock::acquire(&lock_path, Duration::from_millis(100));
            lock_was_free_during_download = concurrent.is_ok();
            drop(concurrent);
            Ok(VALID.to_vec())
        })
        .expect("remote fetch and install succeeds");

        assert!(lock_was_free_during_download);
        assert_eq!(report.targets.len(), 2);
        assert_eq!(fs::read(target.join("keybox.xml")).unwrap(), VALID);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn base64_decoder_rejects_invalid_characters() {
        assert!(STANDARD.decode(b"%%%=").is_err());
        assert!(decode_transport_base64(b" %%%=\r\n", "invalid").is_err());
        assert!(decode_transport_base64(b"AA=A", "invalid padding").is_err());
        assert!(decode_transport_base64(b"A", "truncated").is_err());
        assert!(
            decrypt(
                include_bytes!("../../../tests/fixtures/invalid-download.txt"),
                "test-key"
            )
            .is_err()
        );
    }

    #[test]
    fn decrypts_a_valid_contract_fixture() {
        let public_key = "ssh-ed25519 test-key";
        let xml = include_bytes!("../../../tests/fixtures/keybox-valid.xml");
        let mut encoded = xml
            .iter()
            .map(|byte| match *byte {
                b'a'..=b'm' | b'A'..=b'M' => *byte + 13,
                b'n'..=b'z' | b'N'..=b'Z' => *byte - 13,
                _ => *byte,
            })
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
            .into_bytes();
        for _ in 0..10 {
            encoded = STANDARD.encode(encoded).into_bytes();
        }
        let key = Sha256::digest(public_key.as_bytes());
        for (index, byte) in encoded.iter_mut().enumerate() {
            *byte ^= key[index % key.len()];
        }
        let encrypted = format!(" \t{}\r\n", STANDARD.encode(encoded));
        assert_eq!(
            decrypt(encrypted.as_bytes(), public_key).expect("valid fixture"),
            xml
        );
    }

    #[test]
    fn decrypts_base64_with_transport_whitespace() {
        fn wrap(data: String) -> Vec<u8> {
            let mut wrapped = Vec::new();
            for (index, chunk) in data.as_bytes().chunks(48).enumerate() {
                if index > 0 {
                    wrapped.extend_from_slice(if index % 2 == 0 { b"\n" } else { b"\r\n" });
                }
                wrapped.extend_from_slice(chunk);
            }
            wrapped
        }

        let public_key = "ssh-ed25519 test-key";
        let xml = include_bytes!("../../../tests/fixtures/keybox-valid.xml");
        let mut encoded = xml
            .iter()
            .map(|byte| match *byte {
                b'a'..=b'm' | b'A'..=b'M' => *byte + 13,
                b'n'..=b'z' | b'N'..=b'Z' => *byte - 13,
                _ => *byte,
            })
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
            .into_bytes();
        for _ in 0..10 {
            encoded = wrap(STANDARD.encode(encoded));
        }
        let key = Sha256::digest(public_key.as_bytes());
        for (index, byte) in encoded.iter_mut().enumerate() {
            *byte ^= key[index % key.len()];
        }
        let encrypted = STANDARD.encode(encoded);

        assert_eq!(
            decrypt(encrypted.as_bytes(), public_key).expect("wrapped base64 fixture"),
            xml
        );
    }

    #[test]
    fn failed_second_write_restores_local_keybox() {
        let directory =
            std::env::temp_dir().join(format!("teeforge-keybox-{}", std::process::id()));
        fs::create_dir_all(&directory).expect("create keybox fixture");
        let local = directory.join("keybox.xml");
        fs::write(&local, b"old").expect("write old keybox");
        let invalid_destination = directory.join("missing").join("keybox.xml");
        fs::create_dir_all(&invalid_destination).expect("block destination parent with a file");
        assert!(install_keybox(&local, &invalid_destination, b"new").is_err());
        assert_eq!(fs::read(&local).expect("read rolled back keybox"), b"old");
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn unchanged_keybox_is_not_rewritten() {
        let directory =
            std::env::temp_dir().join(format!("teeforge-keybox-unchanged-{}", std::process::id()));
        fs::create_dir_all(&directory).expect("create keybox fixture");
        let path = directory.join("keybox.xml");
        fs::write(&path, b"same").expect("write keybox");
        install_keyboxes(std::slice::from_ref(&path), b"same").expect("skip unchanged keybox");
        assert!(!path.with_extension("xml.bak").exists());
        assert_eq!(fs::read(&path).expect("read keybox"), b"same");
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn rkp_source_without_artifacts_fails_without_network() {
        let directory =
            std::env::temp_dir().join(format!("teeforge-keybox-rkp-{}", std::process::id()));
        let config = Config {
            keybox_source: KeyboxSource::Rkp,
            rkp_dir: directory.clone(),
            ..Config::default()
        };
        let error = rkp_keybox(&config).expect_err("missing artifacts must fail");
        assert_eq!(error.stage(), Some("keybox"));
        assert_eq!(error.code(), Some("rkp_missing"));

        std::fs::create_dir_all(&directory).expect("create fixture");
        std::fs::write(directory.join("keybox.xml"), b"<html/>").expect("write bad artifact");
        let error = rkp_keybox(&config).expect_err("invalid artifact must fail");
        assert_eq!(error.code(), Some("rkp_invalid"));
        let _ = fs::remove_dir_all(directory);
    }

    #[cfg(unix)]
    #[test]
    fn keybox_is_written_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let directory =
            std::env::temp_dir().join(format!("teeforge-keybox-mode-{}", std::process::id()));
        fs::create_dir_all(&directory).expect("create keybox fixture");
        let path = directory.join("keybox.xml");
        install_keyboxes(std::slice::from_ref(&path), b"<AndroidAttestation/>")
            .expect("write keybox");
        let mode = fs::metadata(&path)
            .expect("keybox metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let _ = fs::remove_dir_all(directory);
    }

    #[cfg(unix)]
    #[test]
    fn try_download_preserves_size_limit_error_and_times_out() {
        let oversized = try_download_bounded(
            Path::new("sh"),
            &["-c", "printf '0123456789abcdef0123456789abcdef'"],
            "ignored",
            Duration::from_secs(2),
            16,
        )
        .expect_err("oversized download must fail")
        .as_error()
        .to_string();
        assert!(oversized.contains("输出超过限制"), "{oversized}");
        assert!(!oversized.contains("退出码 128"), "{oversized}");

        let timed_out = try_download_bounded(
            Path::new("sh"),
            &["-c", "sleep 2"],
            "ignored",
            Duration::from_millis(80),
            1024,
        )
        .expect_err("hung download must time out")
        .as_error()
        .to_string();
        assert!(timed_out.contains("执行超时"), "{timed_out}");
    }
}
