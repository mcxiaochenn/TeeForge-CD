use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const CANDIDATES: &[&str] = &[
    "/data/adb/ksu/bin/resetprop",
    "/data/adb/ap/bin/resetprop",
    "/data/adb/magisk/resetprop",
];

const DUMP_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const PROP_OP_TIMEOUT: Duration = Duration::from_secs(3);
const SINGLE_GETPROP_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_DUMP_BYTES: usize = 2 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 16 * 1024;

const NO_TRIGGER_UNKNOWN: u8 = 0;
const NO_TRIGGER_SUPPORTED: u8 = 1;
const NO_TRIGGER_UNSUPPORTED: u8 = 2;

/// 记住当前设备上 `resetprop -n` 是否受支持，避免每条属性都先失败一次造成翻倍 fork。
/// Cache whether `resetprop -n` is supported so unsupported builds do not double-fork every property.
static NO_TRIGGER_STATE: AtomicU8 = AtomicU8::new(NO_TRIGGER_UNKNOWN);

/// `resetprop` 执行错误分类：区分工具不可用、超时/全局时限与单条属性操作失败。
/// Classifies `resetprop` errors between tool unavailability, timeout/deadline, and per-property failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecError {
    Unavailable(String),
    Timeout(String),
    Failed(String),
}

impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(msg) | Self::Timeout(msg) | Self::Failed(msg) => f.write_str(msg),
        }
    }
}

pub struct Dump {
    pub entries: Vec<(String, String)>,
    pub source: &'static str,
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// 优先根据当前 Root 管理器环境选定对应 `resetprop`，再按候选表顺序探测，最后回落到 PATH。
/// Prefer the active root manager's `resetprop`, then check known paths, then fall back to PATH.
pub fn find_tool() -> PathBuf {
    for (env_var, path) in [
        ("KSU", "/data/adb/ksu/bin/resetprop"),
        ("APATCH", "/data/adb/ap/bin/resetprop"),
        ("MAGISK_VER_CODE", "/data/adb/magisk/resetprop"),
    ] {
        if std::env::var_os(env_var).is_some() && is_executable_file(Path::new(path)) {
            return PathBuf::from(path);
        }
    }
    for path in CANDIDATES {
        if is_executable_file(Path::new(path)) {
            return PathBuf::from(path);
        }
    }
    PathBuf::from("resetprop")
}

/// 判断给定 `resetprop` 路径是否可执行（直接路径或 `PATH` 中）。
/// Check whether the resolved `resetprop` binary is executable directly or on `PATH`.
pub fn tool_exists(tool: &Path) -> bool {
    if tool.components().count() > 1 {
        return is_executable_file(tool);
    }
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| is_executable_file(&dir.join(tool)))
    })
}

fn read_capped(mut reader: impl Read, limit: usize) -> io::Result<Vec<u8>> {
    let mut data = Vec::with_capacity(limit.min(8192));
    let mut buf = [0_u8; 8192];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let keep = limit.saturating_sub(data.len()).min(n);
        data.extend_from_slice(&buf[..keep]);
    }
    Ok(data)
}

enum TimedError {
    Spawn(io::Error),
    Timeout(Duration),
    DeadlineExceeded,
    Wait(String),
}

/// 带单步超时、全局 deadline 与双管道排空的子进程执行，防止 `post-fs-data` 同步阶段阻塞开机。
/// Bounded-timeout child execution with global deadline and concurrent pipe draining.
fn run_with_timeout(
    mut command: Command,
    timeout: Duration,
    deadline: Option<Instant>,
    stdout_limit: usize,
) -> Result<Output, TimedError> {
    let (effective_timeout, hit_deadline) = match deadline {
        Some(limit) => {
            let remaining = limit.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(TimedError::DeadlineExceeded);
            }
            if remaining <= timeout {
                (remaining, true)
            } else {
                (timeout, false)
            }
        }
        None => (timeout, false),
    };

    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(TimedError::Spawn)?;
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(TimedError::Wait("stdout unavailable".to_owned()));
    };
    let Some(stderr) = child.stderr.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(TimedError::Wait("stderr unavailable".to_owned()));
    };
    let out_handle = thread::spawn(move || read_capped(stdout, stdout_limit));
    let err_handle = thread::spawn(move || read_capped(stderr, MAX_STDERR_BYTES));

    let started = Instant::now();
    let mut interval = Duration::from_millis(10);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < effective_timeout => {
                thread::sleep(interval.min(effective_timeout.saturating_sub(started.elapsed())));
                interval = (interval * 2).min(Duration::from_millis(50));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_handle.join();
                let _ = err_handle.join();
                return Err(if hit_deadline {
                    TimedError::DeadlineExceeded
                } else {
                    TimedError::Timeout(effective_timeout)
                });
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_handle.join();
                let _ = err_handle.join();
                return Err(TimedError::Wait(error.to_string()));
            }
        }
    };
    let stdout = out_handle
        .join()
        .map_err(|_| TimedError::Wait("stdout reader panicked".to_owned()))?
        .map_err(|e| TimedError::Wait(e.to_string()))?;
    let stderr = err_handle
        .join()
        .map_err(|_| TimedError::Wait("stderr reader panicked".to_owned()))?
        .map_err(|e| TimedError::Wait(e.to_string()))?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// 带超时读取单个系统属性（供 `late` 阶段检查 `sys.boot_completed` 使用）。
/// Read a single system property with timeout protection.
pub fn get_single(name: &str) -> Option<String> {
    let mut cmd = Command::new("getprop");
    cmd.arg(name);
    let output = run_with_timeout(cmd, SINGLE_GETPROP_TIMEOUT, None, 4096).ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// 读取属性基线。`getprop` 优先：格式固定、不依赖各 root 管理器的 resetprop 实现。
/// 部分 KernelSU 分支的 resetprop 无参数执行不输出属性列表，只能拿到空 dump。
/// Read the property baseline. `getprop` comes first: its format is stable and it does
/// not depend on the root manager's resetprop build; some KernelSU forks print nothing
/// when resetprop is invoked without arguments.
pub fn dump(deadline: Option<Instant>) -> Result<Dump, String> {
    let mut errors = Vec::new();

    match dump_getprop(deadline) {
        Ok(entries) if !entries.is_empty() => {
            return Ok(Dump {
                entries,
                source: "getprop",
            });
        }
        Ok(_) => errors.push("getprop 输出为空 [getprop returned nothing]".to_owned()),
        Err(error) => {
            if deadline.is_some_and(|limit| Instant::now() >= limit) {
                return Err(error);
            }
            errors.push(error);
        }
    }

    let tool = find_tool();
    match dump_resetprop(&tool, deadline) {
        Ok(entries) if !entries.is_empty() => {
            return Ok(Dump {
                entries,
                source: "resetprop",
            });
        }
        Ok(_) => errors.push(format!(
            "{} 输出为空 [{} returned nothing]",
            tool.display(),
            tool.display()
        )),
        Err(error) => errors.push(error),
    }

    Err(errors.join("; "))
}

fn dump_getprop(deadline: Option<Instant>) -> Result<Vec<(String, String)>, String> {
    let output = run_with_timeout(
        Command::new("getprop"),
        DUMP_TIMEOUT,
        deadline,
        MAX_DUMP_BYTES,
    )
    .map_err(|error| match error {
        TimedError::Spawn(e) => format!("无法执行 getprop: {e}"),
        TimedError::Timeout(d) => format!("getprop 执行超时 [timed out]: {}s", d.as_secs()),
        TimedError::DeadlineExceeded => {
            "getprop 超过阶段全局时限 [stage deadline exceeded]".to_owned()
        }
        TimedError::Wait(e) => format!("等待 getprop 失败: {e}"),
    })?;
    if !output.status.success() {
        return Err(format!(
            "getprop 退出码 {} [exit code {}]",
            output.status.code().unwrap_or(128),
            output.status.code().unwrap_or(128)
        ));
    }
    Ok(parse_getprop(&String::from_utf8_lossy(&output.stdout)))
}

fn dump_resetprop(tool: &Path, deadline: Option<Instant>) -> Result<Vec<(String, String)>, String> {
    let output = run_with_timeout(Command::new(tool), DUMP_TIMEOUT, deadline, MAX_DUMP_BYTES)
        .map_err(|error| match error {
            TimedError::Spawn(e) => format!("无法执行 {}: {e}", tool.display()),
            TimedError::Timeout(d) => {
                format!("{} 执行超时 [timed out]: {}s", tool.display(), d.as_secs())
            }
            TimedError::DeadlineExceeded => {
                format!(
                    "{} 超过阶段全局时限 [stage deadline exceeded]",
                    tool.display()
                )
            }
            TimedError::Wait(e) => format!("等待 {} 失败: {e}", tool.display()),
        })?;
    if !output.status.success() {
        return Err(format!(
            "{} 退出码 {} [exit code {}]",
            tool.display(),
            output.status.code().unwrap_or(128),
            output.status.code().unwrap_or(128)
        ));
    }
    // Magisk / KernelSU / APatch 的无参 resetprop 默认输出 `[k]: [v]`，少数实现输出 `k=v`。
    // Standard resetprop prints `[k]: [v]`; some builds print `k=v`. Support both formats.
    let mut entries = parse_any_dump(&String::from_utf8_lossy(&output.stdout));
    if entries.is_empty() {
        // 少数实现把列表写到 stderr；两边都空才判定为空。
        // A few builds write the list to stderr; treat it as empty only when both are.
        entries = parse_any_dump(&String::from_utf8_lossy(&output.stderr));
    }
    Ok(entries)
}

/// 同时兼容 `[name]: [value]` 与 `name=value` 两种属性转储格式。
/// Parse either bracketed `[name]: [value]` or `name=value` property dumps.
pub fn parse_any_dump(text: &str) -> Vec<(String, String)> {
    let bracketed = parse_getprop(text);
    if !bracketed.is_empty() {
        return bracketed;
    }
    parse_dump(text)
}

/// `getprop` / 标准 `resetprop` 全量输出格式：`[ro.boot.flash.locked]: [0]`（兼容跨行值）。
/// Full `getprop` / standard `resetprop` output `[name]: [value]`, including multiline values.
pub fn parse_getprop(text: &str) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    let mut pending: Option<(String, String)> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        if let Some((name, mut value)) = pending.take() {
            if let Some(last) = line.strip_suffix(']') {
                value.push('\n');
                value.push_str(last);
                entries.push((name, value));
            } else {
                value.push('\n');
                value.push_str(line);
                pending = Some((name, value));
            }
            continue;
        }
        let Some(rest) = line.trim_start().strip_prefix('[') else {
            continue;
        };
        let Some((name, rest)) = rest.split_once("]: [") else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        if let Some(value) = rest.strip_suffix(']') {
            entries.push((name.to_owned(), value.to_owned()));
        } else {
            pending = Some((name.to_owned(), rest.to_owned()));
        }
    }
    entries
}

/// 兼容 `name=value` 形式的属性列表。
/// Compatibility parser for `name=value` dumps.
pub fn parse_dump(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let (name, value) = line.split_once('=')?;
            let name = name.trim();
            (!name.is_empty()).then(|| (name.to_owned(), value.to_owned()))
        })
        .collect()
}

enum RunFailure {
    Unavailable(String),
    Timeout(String),
    Exit {
        message: String,
        unsupported_option: bool,
    },
    Other(String),
}

impl RunFailure {
    fn into_exec_error(self) -> ExecError {
        match self {
            Self::Unavailable(msg) => ExecError::Unavailable(msg),
            Self::Timeout(msg) => ExecError::Timeout(msg),
            Self::Exit { message, .. } | Self::Other(message) => ExecError::Failed(message),
        }
    }

    fn into_message(self) -> String {
        match self {
            Self::Unavailable(msg)
            | Self::Timeout(msg)
            | Self::Exit { message: msg, .. }
            | Self::Other(msg) => msg,
        }
    }
}

/// 仅当命令明确输出用法提示或未知/非法参数错误时，才认定该 `resetprop` 构建不支持 `-n`。
/// Treat `-n` as unsupported only on explicit usage or unknown/invalid option diagnostics.
fn output_indicates_unsupported_option(stderr: &str, stdout: &str) -> bool {
    let combined = format!("{stderr}\n{stdout}").to_ascii_lowercase();
    [
        "usage:",
        "unknown option",
        "unrecognized option",
        "invalid option",
        "illegal option",
        "unsupported option",
        "bad option",
        "unknown flag",
        "unrecognized flag",
        "invalid flag",
        "unexpected argument",
        "unexpected option",
    ]
    .iter()
    .any(|needle| combined.contains(needle))
}

fn cache_no_trigger_unsupported() {
    // 仅从 UNKNOWN 迁到 UNSUPPORTED；已确认支持 -n 后绝不被后续异常覆盖。
    // Transition only from UNKNOWN to UNSUPPORTED so a confirmed `-n` build is never poisoned.
    let _ = NO_TRIGGER_STATE.compare_exchange(
        NO_TRIGGER_UNKNOWN,
        NO_TRIGGER_UNSUPPORTED,
        Ordering::Relaxed,
        Ordering::Relaxed,
    );
}

pub fn set_with_timeouts(
    tool: &Path,
    name: &str,
    value: &str,
    op_timeout: Duration,
    deadline: Option<Instant>,
) -> Result<(), ExecError> {
    let is_persist = name.starts_with("persist.");
    let state = NO_TRIGGER_STATE.load(Ordering::Relaxed);

    if is_persist {
        // 对 persist.* 绝不回退为不带 -n 调用，避免持久化写入磁盘并触发 init `on property:` 触发器。
        // Never fall back to omitting `-n` for `persist.*`: that persists to disk and fires init triggers.
        if state == NO_TRIGGER_UNSUPPORTED {
            return Err(ExecError::Failed(
                "resetprop 不支持 -n，跳过 persist.* 写入以免触发持久化 [resetprop lacks -n; skipping persist.*]".to_owned(),
            ));
        }
        return match run_checked(tool, &["-n", name, value], op_timeout, deadline) {
            Ok(()) => {
                NO_TRIGGER_STATE.store(NO_TRIGGER_SUPPORTED, Ordering::Relaxed);
                Ok(())
            }
            Err(RunFailure::Exit {
                unsupported_option: true,
                ..
            }) => {
                cache_no_trigger_unsupported();
                Err(ExecError::Failed(
                    "resetprop 不支持 -n，跳过 persist.* 写入以免触发持久化 [resetprop lacks -n; skipping persist.*]".to_owned(),
                ))
            }
            Err(error) => Err(error.into_exec_error()),
        };
    }

    if state == NO_TRIGGER_UNSUPPORTED {
        return run_checked(tool, &[name, value], op_timeout, deadline)
            .map_err(RunFailure::into_exec_error);
    }

    match run_checked(tool, &["-n", name, value], op_timeout, deadline) {
        Ok(()) => {
            NO_TRIGGER_STATE.store(NO_TRIGGER_SUPPORTED, Ordering::Relaxed);
            Ok(())
        }
        // 工具无法启动或执行超时时立即返回，不做无意义回退，也不污染 -n 能力缓存。
        // Return immediately on spawn failure or timeout without retrying or poisoning the `-n` cache.
        Err(RunFailure::Unavailable(msg)) => Err(ExecError::Unavailable(msg)),
        Err(RunFailure::Timeout(msg)) => Err(ExecError::Timeout(msg)),
        Err(RunFailure::Other(msg)) => Err(ExecError::Failed(msg)),
        // 单属性 -n 退出非零时尝试不带 -n 回退；但仅在明确 usage/unknown-option 时才缓存整轮不支持 -n，
        // 避免单属性 SELinux 拒绝等偶发错误污染后续属性和 persist.* 策略。
        Err(RunFailure::Exit {
            message: with_flag,
            unsupported_option,
        }) => match run_checked(tool, &[name, value], op_timeout, deadline) {
            Ok(()) => {
                if unsupported_option {
                    cache_no_trigger_unsupported();
                }
                Ok(())
            }
            Err(RunFailure::Unavailable(msg)) => Err(ExecError::Unavailable(msg)),
            Err(RunFailure::Timeout(msg)) => Err(ExecError::Timeout(msg)),
            Err(without_flag) => Err(ExecError::Failed(format!(
                "带 -n: {with_flag}；不带 -n: {}",
                without_flag.into_message()
            ))),
        },
    }
}

pub fn delete_with_timeouts(
    tool: &Path,
    name: &str,
    op_timeout: Duration,
    deadline: Option<Instant>,
) -> Result<(), ExecError> {
    run_checked(tool, &["--delete", name], op_timeout, deadline)
        .map_err(RunFailure::into_exec_error)
}

fn run_checked(
    tool: &Path,
    args: &[&str],
    op_timeout: Duration,
    deadline: Option<Instant>,
) -> Result<(), RunFailure> {
    let mut command = Command::new(tool);
    command.args(args);
    let output =
        run_with_timeout(command, op_timeout, deadline, 4096).map_err(|error| match error {
            TimedError::Spawn(e) => {
                RunFailure::Unavailable(format!("无法执行 {}: {e}", tool.display()))
            }
            TimedError::Timeout(d) => RunFailure::Timeout(format!(
                "{} 执行超时 [timed out]: {}ms",
                tool.display(),
                d.as_millis()
            )),
            TimedError::DeadlineExceeded => RunFailure::Timeout(format!(
                "{} 超过阶段全局时限 [stage deadline exceeded]",
                tool.display()
            )),
            TimedError::Wait(e) => RunFailure::Other(format!("等待 {} 失败: {e}", tool.display())),
        })?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let unsupported_option = output_indicates_unsupported_option(&stderr, &stdout);
    let detail = stderr.split_whitespace().collect::<Vec<_>>().join(" ");
    let detail = if detail.is_empty() {
        String::new()
    } else {
        format!(": {}", detail.chars().take(160).collect::<String>())
    };
    let code = output.status.code().unwrap_or(128);
    Err(RunFailure::Exit {
        message: format!("退出码 {code} [exit code {code}]{detail}"),
        unsupported_option,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static NO_TRIGGER_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn set_default(tool: &Path, name: &str, value: &str) -> Result<(), ExecError> {
        set_with_timeouts(tool, name, value, PROP_OP_TIMEOUT, None)
    }

    #[test]
    fn parses_getprop_brackets_and_multiline_values() {
        let parsed = parse_getprop(
            "[ro.boot.flash.locked]: [0]\n[ro.build.type]: [user]\n[empty]: []\n[ro.multiline]: [line1\nline2]\nmalformed\n",
        );
        assert_eq!(
            parsed,
            vec![
                ("ro.boot.flash.locked".to_owned(), "0".to_owned()),
                ("ro.build.type".to_owned(), "user".to_owned()),
                ("empty".to_owned(), String::new()),
                ("ro.multiline".to_owned(), "line1\nline2".to_owned()),
            ]
        );
    }

    #[test]
    fn parse_any_dump_handles_both_bracketed_resetprop_and_equals_format() {
        let bracketed = parse_any_dump("[ro.boot.flash.locked]: [0]\n[ro.secure]: [1]\n");
        assert_eq!(
            bracketed,
            vec![
                ("ro.boot.flash.locked".to_owned(), "0".to_owned()),
                ("ro.secure".to_owned(), "1".to_owned()),
            ]
        );
        let equals = parse_any_dump("ro.boot.flash.locked=1\nro.build.type=user\n");
        assert_eq!(
            equals,
            vec![
                ("ro.boot.flash.locked".to_owned(), "1".to_owned()),
                ("ro.build.type".to_owned(), "user".to_owned()),
            ]
        );
    }

    #[test]
    fn parses_dump_lines_and_skips_noise() {
        let parsed = parse_dump("ro.boot.flash.locked=1\ninvalid line\n\nro.build.type=user\n");
        assert_eq!(
            parsed,
            vec![
                ("ro.boot.flash.locked".to_owned(), "1".to_owned()),
                ("ro.build.type".to_owned(), "user".to_owned()),
            ]
        );
    }

    #[test]
    fn keeps_empty_values() {
        let parsed = parse_dump("ro.build.selinux=\n");
        assert_eq!(parsed, vec![("ro.build.selinux".to_owned(), String::new())]);
    }

    #[test]
    fn empty_lists_stay_empty() {
        assert!(parse_getprop("").is_empty());
        assert!(parse_dump("").is_empty());
        assert!(parse_any_dump("").is_empty());
    }

    #[test]
    fn missing_tool_reports_unavailable_without_retrying() {
        let _guard = NO_TRIGGER_TEST_LOCK.lock().unwrap();
        NO_TRIGGER_STATE.store(NO_TRIGGER_UNKNOWN, Ordering::Relaxed);
        let missing = Path::new("teeforge-resetprop-does-not-exist");
        assert!(!tool_exists(missing));
        let error = set_default(missing, "a", "b").expect_err("missing tool must fail");
        assert!(matches!(error, ExecError::Unavailable(_)));
        let text = error.to_string();
        assert!(text.contains("无法执行"), "{text}");
        assert!(!text.contains("不带 -n"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn run_with_timeout_reaps_hung_command_and_honors_deadline() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 2"]);
        let result = run_with_timeout(cmd, Duration::from_millis(60), None, 1024);
        assert!(matches!(result, Err(TimedError::Timeout(_))));

        let mut cmd2 = Command::new("sh");
        cmd2.args(["-c", "sleep 2"]);
        let deadline = Instant::now() + Duration::from_millis(50);
        let result = run_with_timeout(cmd2, Duration::from_secs(5), Some(deadline), 1024);
        assert!(matches!(result, Err(TimedError::DeadlineExceeded)));
    }

    #[cfg(unix)]
    #[test]
    fn caches_missing_n_flag_only_on_explicit_unsupported_option() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = NO_TRIGGER_TEST_LOCK.lock().unwrap();
        NO_TRIGGER_STATE.store(NO_TRIGGER_UNKNOWN, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "teeforge-hide-mock-resetprop-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-resetprop");
        let log_file = dir.join("calls.log");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\nif [ \"$1\" = \"-n\" ]; then echo 'resetprop: unknown option -- n' >&2; exit 1; fi\nexit 0\n",
                log_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        // 首次非 persist 属性：-n 明确报 unknown option，回退无 -n 成功并缓存不支持 -n。
        set_default(&script, "ro.boot.flash.locked", "1").unwrap();
        // 第二次非 persist 属性：应直接不带 -n，仅多出 1 次调用。
        set_default(&script, "ro.secure", "1").unwrap();
        // persist.* 属性在不支持 -n 时直接报错，绝不回退写盘。
        let persist_err = set_default(&script, "persist.sys.debuggable", "0").unwrap_err();
        assert!(matches!(persist_err, ExecError::Failed(_)));

        let calls = std::fs::read_to_string(&log_file).unwrap();
        let lines: Vec<&str> = calls.lines().collect();
        assert_eq!(
            lines,
            vec![
                "-n ro.boot.flash.locked 1",
                "ro.boot.flash.locked 1",
                "ro.secure 1"
            ]
        );
        NO_TRIGGER_STATE.store(NO_TRIGGER_UNKNOWN, Ordering::Relaxed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn selinux_or_timeout_failure_never_poisons_no_trigger_cache() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = NO_TRIGGER_TEST_LOCK.lock().unwrap();
        NO_TRIGGER_STATE.store(NO_TRIGGER_UNKNOWN, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "teeforge-hide-selinux-resetprop-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-resetprop");
        let log_file = dir.join("calls.log");
        // 第一条属性模拟单属性 SELinux 拒绝 -n 但无 -n 成功；第二条与 persist.* 均正常支持 -n；
        // ro.hang 在 -n 时超时，不应回退无 -n 也不应污染缓存。
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\nif [ \"$1\" = \"-n\" ] && [ \"$2\" = \"ro.selinux.denied\" ]; then echo 'Permission denied' >&2; exit 1; fi\nif [ \"$1\" = \"-n\" ] && [ \"$2\" = \"ro.hang\" ]; then exec sleep 2; fi\nexit 0\n",
                log_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        set_default(&script, "ro.selinux.denied", "1").unwrap();
        assert_eq!(NO_TRIGGER_STATE.load(Ordering::Relaxed), NO_TRIGGER_UNKNOWN);

        // 超时不回退无 -n，也不污染缓存。
        let timeout_err =
            set_with_timeouts(&script, "ro.hang", "1", Duration::from_millis(60), None)
                .expect_err("hung -n must time out");
        assert!(matches!(timeout_err, ExecError::Timeout(_)));
        assert_eq!(NO_TRIGGER_STATE.load(Ordering::Relaxed), NO_TRIGGER_UNKNOWN);

        // 后续普通属性和 persist.* 仍正常走 -n。
        set_default(&script, "ro.secure", "1").unwrap();
        assert_eq!(
            NO_TRIGGER_STATE.load(Ordering::Relaxed),
            NO_TRIGGER_SUPPORTED
        );
        set_default(&script, "persist.sys.debuggable", "0").unwrap();

        let calls = std::fs::read_to_string(&log_file).unwrap();
        let lines: Vec<&str> = calls.lines().collect();
        assert_eq!(
            lines,
            vec![
                "-n ro.selinux.denied 1",
                "ro.selinux.denied 1",
                "-n ro.hang 1",
                "-n ro.secure 1",
                "-n persist.sys.debuggable 0",
            ]
        );
        NO_TRIGGER_STATE.store(NO_TRIGGER_UNKNOWN, Ordering::Relaxed);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
