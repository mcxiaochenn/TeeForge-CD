// TeeForge-CD 弱隐 BL 独立二进制。
// Standalone weak bootloader hiding for TeeForge-CD.
//
// 设计要点 [Design notes]
// - 只做属性读写，不依赖主程序的 Keybox/RKP/WebUI 依赖，开机早期可独立执行。
// - 基线读取优先 `getprop`：格式固定，不依赖 root 管理器的 resetprop 实现。
// - 先读后写：值已一致就不写，减少 init 监听与 SELinux 审计噪音。
// - 只改已存在的属性，不凭空创建，避免在非对应品牌设备上留下新的属性指纹。
// - 删除前先探测；属性不存在属于正常结果，不是失败。
// - 写完回读校验，并把执行摘要写入状态文件，避免失败无声。

mod config;
mod log;
mod props;
mod resetprop;

use crate::log::{Level, log};
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_CONFIG: &str = "/data/adb/teeforge/config.conf";
const STATE_FILE: &str = "/data/adb/teeforge/hide-state";
const BOOT_TIMEOUT: Duration = Duration::from_secs(30);
/// early 阶段在 post-fs-data 同步阻塞开机，设定严格全局时限兜底；late 阶段放宽至 30s。
/// Enforce a strict global budget in synchronous early boot; allow a wider budget in late stage.
const EARLY_STAGE_BUDGET: Duration = Duration::from_secs(15);
const LATE_STAGE_BUDGET: Duration = Duration::from_secs(30);
const MAX_FAILURE_LINES: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Early,
    Late,
}

impl Stage {
    fn label(self) -> &'static str {
        match self {
            Stage::Early => "early",
            Stage::Late => "late",
        }
    }
}

struct Args {
    config: PathBuf,
    stage: Stage,
    verbose: bool,
    strict: bool,
    dry_run: bool,
    status: bool,
}

fn main() {
    process::exit(run());
}

fn state_file_for(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from(STATE_FILE), |dir| dir.join("hide-state"))
}

fn run() -> i32 {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("{message}");
            eprintln!("使用 --help 查看用法 [Use --help for usage]");
            return 2;
        }
    };
    let state_path = state_file_for(&args.config);

    if args.status {
        match fs::read_to_string(&state_path) {
            Ok(body) => print!("{body}"),
            Err(_) => println!("没有状态记录 [no state recorded]"),
        }
        return 0;
    }

    let config = config::HideConfig::load(&args.config);
    if !config.enabled {
        log(Level::Info, "弱隐 BL 已关闭 [Weak BL hiding disabled]");
        write_state(
            &state_path,
            &format!("stage={} disabled", args.stage.label()),
            &[],
        );
        return 0;
    }

    if args.stage == Stage::Late {
        wait_for_boot();
    }

    let deadline = Instant::now()
        + match args.stage {
            Stage::Early => EARLY_STAGE_BUDGET,
            Stage::Late => LATE_STAGE_BUDGET,
        };

    let dump = match resetprop::dump(Some(deadline)) {
        Ok(dump) => dump,
        Err(error) => {
            log(
                Level::Error,
                format!("无法读取系统属性 [cannot read system properties]: {error}"),
            );
            write_state(
                &state_path,
                &format!("stage={} error=read-properties", args.stage.label()),
                &[error],
            );
            return 1;
        }
    };

    let plan = props::plan(&config, &dump.entries);
    for warning in &plan.warnings {
        log(Level::Warn, warning);
    }

    if args.dry_run {
        for assignment in &plan.assignments {
            println!("{}={}", assignment.name, assignment.value);
        }
        for name in &plan.deletes {
            println!("--delete {name}");
        }
        println!(
            "source={} entries={} missing={} absent={}",
            dump.source,
            dump.entries.len(),
            plan.missing.len(),
            plan.absent_deletes
        );
        return 0;
    }

    let tool = resetprop::find_tool();
    let needs_changes =
        plan.assignments.iter().any(|item| item.needs_write) || !plan.deletes.is_empty();
    if !needs_changes && !resetprop::tool_exists(&tool) {
        let reason = format!(
            "resetprop 不可用 [resetprop unavailable]: {}",
            tool.display()
        );
        log(Level::Error, &reason);
        write_state(
            &state_path,
            &format!("stage={} error=resetprop-unavailable", args.stage.label()),
            &[reason],
        );
        return 1;
    }

    let outcome = plan.execute(&tool, args.verbose, Some(deadline));
    if let Some(reason) = &outcome.tool_unavailable {
        log(
            Level::Error,
            format!("resetprop 不可用 [resetprop unavailable]: {reason}"),
        );
        write_state(
            &state_path,
            &format!("stage={} error=resetprop-unavailable", args.stage.label()),
            std::slice::from_ref(reason),
        );
        return 1;
    }

    let uptime = log::uptime_secs().map_or_else(|| "?".to_string(), |value| format!("{value}s"));
    if let Some(reason) = &outcome.aborted {
        // 触发全局时限或连续超时熔断时跳过回读 dump，避免继续阻塞开机。
        // Skip readback dump after deadline/circuit-breaker abort so boot is not delayed further.
        let summary = format!(
            "stage={} source={} entries={} applied={} skipped={} missing={} failed={} removed={} absent={} aborted=1 up={uptime}",
            args.stage.label(),
            dump.source,
            dump.entries.len(),
            outcome.applied,
            outcome.skipped,
            outcome.missing,
            outcome.failed,
            outcome.removed,
            outcome.absent,
        );
        write_state(&state_path, &summary, std::slice::from_ref(reason));
        log(
            Level::Warn,
            format!(
                "弱隐 BL 提前中止 [Weak BL hiding aborted]: {reason}（阶段 {}：写入 {}、跳过 {}、删除 {}、失败 {}，开机 {uptime}）",
                args.stage.label(),
                outcome.applied,
                outcome.skipped,
                outcome.removed,
                outcome.failed,
            ),
        );
        for failure in outcome.failures.iter().take(MAX_FAILURE_LINES) {
            log(Level::Warn, failure);
        }
        return if args.strict { 1 } else { 0 };
    }

    let mismatches = verify(&plan, Some(deadline));

    // hide-state 保留完整 k=v 供 --status 与机器排查；INFO 日志输出面向用户的简洁人话摘要。
    // Keep full k=v metrics in hide-state for --status; emit human-readable counts in INFO logs.
    let summary = format!(
        "stage={} source={} entries={} applied={} skipped={} missing={} failed={} removed={} absent={} verify_failed={} up={uptime}",
        args.stage.label(),
        dump.source,
        dump.entries.len(),
        outcome.applied,
        outcome.skipped,
        outcome.missing,
        outcome.failed,
        outcome.removed,
        outcome.absent,
        mismatches.len()
    );
    write_state(&state_path, &summary, &mismatches);

    let human_summary = format!(
        "阶段 {}：写入 {}、跳过 {}、删除 {}、失败 {}（开机 {uptime}）[stage={}: applied={}, skipped={}, removed={}, failed={}, up={uptime}]",
        args.stage.label(),
        outcome.applied,
        outcome.skipped,
        outcome.removed,
        outcome.failed,
        args.stage.label(),
        outcome.applied,
        outcome.skipped,
        outcome.removed,
        outcome.failed,
    );
    if args.verbose {
        log(Level::Debug, format!("统计详情 [metrics] {summary}"));
    }

    if !mismatches.is_empty() {
        // 写完回读不一致：属性被拒、被覆盖，或工具其实没有生效。
        // Write-then-read mismatch: rejected, overwritten, or the tool never took effect.
        log(
            Level::Warn,
            format!(
                "弱隐 BL 回读发现 {} 项未生效，{human_summary} [{} readback mismatches]",
                mismatches.len(),
                mismatches.len()
            ),
        );
        for item in mismatches.iter().take(MAX_FAILURE_LINES) {
            log(
                Level::Warn,
                format!("回读不一致 [readback mismatch] {item}"),
            );
        }
        return if args.strict { 1 } else { 0 };
    }

    if outcome.failed == 0 {
        log(
            Level::Info,
            format!("弱隐 BL 完成（{human_summary}）[Weak BL hiding done]"),
        );
        return 0;
    }

    // 单条属性失败是常见且可恢复的（只读属性被拒、厂商节点缺失），不升级为整条命令失败。
    // A single rejected property is common and recoverable; it must not fail the whole run.
    log(
        Level::Warn,
        format!("弱隐 BL 部分完成（{human_summary}）[Weak BL hiding partially applied]"),
    );
    for failure in outcome.failures.iter().take(MAX_FAILURE_LINES) {
        log(Level::Warn, failure);
    }
    if outcome.failures.len() > MAX_FAILURE_LINES {
        log(
            Level::Warn,
            format!(
                "其余 {} 条失败已省略 [{} more failures omitted]",
                outcome.failures.len() - MAX_FAILURE_LINES,
                outcome.failures.len() - MAX_FAILURE_LINES
            ),
        );
    }
    if args.strict { 1 } else { 0 }
}

/// 回读校验：检查本轮写过的属性（含值不符与属性消失）以及应删除的属性是否仍残留。
/// Readback check: verifies written properties (mismatch or vanished) and ensures deleted properties are gone.
fn verify(plan: &props::Plan, deadline: Option<Instant>) -> Vec<String> {
    let Ok(after) = resetprop::dump(deadline) else {
        return vec!["写入后无法回读 [cannot re-read properties after writing]".to_owned()];
    };
    verify_against(plan, &after.entries)
}

fn verify_against(plan: &props::Plan, after: &[(String, String)]) -> Vec<String> {
    let lookup = after
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect::<std::collections::HashMap<_, _>>();
    let mut mismatches = Vec::new();
    for assignment in plan.assignments.iter().filter(|item| item.needs_write) {
        match lookup.get(assignment.name.as_str()) {
            Some(&actual) if actual == assignment.value => {}
            Some(&actual) => mismatches.push(format!(
                "{}: 期望 {} 实际 {} [expected {} got {}]",
                assignment.name, assignment.value, actual, assignment.value, actual
            )),
            None => mismatches.push(format!(
                "{}: 写入后属性消失，期望 {} [property vanished after write; expected {}]",
                assignment.name, assignment.value, assignment.value
            )),
        }
    }
    for name in &plan.deletes {
        if let Some(&actual) = lookup.get(name.as_str()) {
            mismatches.push(format!(
                "{name}: 删除后仍存在（当前值 {actual}）[still present after delete; value {actual}]"
            ));
        }
    }
    mismatches
}

fn write_state(path: &Path, summary: &str, verify_lines: &[String]) {
    let _ = write_state_to(path, summary, verify_lines);
}

/// 同目录临时文件 + fsync + rename 原子写入状态文件，避免半写入或崩溃损坏。
/// Atomically write the state file via same-directory temp file, fsync, and rename.
fn write_state_to(path: &Path, summary: &str, verify_lines: &[String]) -> std::io::Result<()> {
    use std::io::Write;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut body = format!("{summary}\n");
    for line in verify_lines {
        body.push_str("verify: ");
        body.push_str(line);
        body.push('\n');
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "hide-state".to_owned());
    for attempt in 0..32u32 {
        let temp = parent.join(format!(".{name}.tmp.{}.{attempt}", process::id()));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = match options.open(&temp) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        let result = (|| -> std::io::Result<()> {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(fs::Permissions::from_mode(0o600))?;
            }
            file.write_all(body.as_bytes())?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp, path)?;
            #[cfg(unix)]
            if let Ok(dir) = fs::File::open(parent) {
                let _ = dir.sync_all();
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        return result;
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "unable to allocate temp file for hide-state",
    ))
}

fn parse_args(args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut parsed = Args {
        config: PathBuf::from(DEFAULT_CONFIG),
        stage: Stage::Early,
        verbose: false,
        strict: false,
        dry_run: false,
        status: false,
    };
    let args = args.collect::<Vec<_>>();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--config" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| "--config 需要参数 [--config requires a value]".to_owned())?;
                parsed.config = PathBuf::from(value);
            }
            "--stage" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| "--stage 需要参数 [--stage requires a value]".to_owned())?;
                parsed.stage = match value.as_str() {
                    "early" => Stage::Early,
                    "late" => Stage::Late,
                    other => {
                        return Err(format!("未知阶段 [Unknown stage]: {other}（early|late）"));
                    }
                };
            }
            "--verbose" | "-v" => parsed.verbose = true,
            "--strict" => parsed.strict = true,
            "--dry-run" => parsed.dry_run = true,
            "--status" => parsed.status = true,
            "--help" | "-h" => {
                usage();
                process::exit(0);
            }
            other => return Err(format!("未知参数 [Unknown argument]: {other}")),
        }
        index += 1;
    }
    Ok(parsed)
}

fn usage() {
    println!("用法 Usage: teeforge-hide [options]");
    println!("\n选项 Options:");
    println!(
        "  --config PATH       配置文件 [Configuration file] (默认 default: {DEFAULT_CONFIG})"
    );
    println!(
        "  --stage early|late  执行阶段 [Stage]（early 立即执行，late 先等 sys.boot_completed）"
    );
    println!("  --dry-run           只打印计划 [Print the plan only]");
    println!("  --verbose           逐条输出 [Verbose per-property output]");
    println!("  --strict            有属性失败或回读不一致时返回 1 [Exit 1 on failure]");
    println!("  --status            打印上次执行状态 [Print last run state]");
    println!("  --help              显示帮助 [Show this help]");
}

fn wait_for_boot() {
    let started = Instant::now();
    while started.elapsed() < BOOT_TIMEOUT {
        if boot_completed() {
            return;
        }
        thread::sleep(Duration::from_secs(1));
    }
    log(
        Level::Warn,
        format!(
            "等待 sys.boot_completed 超时，继续执行 [boot wait timed out, continuing]: {}s",
            BOOT_TIMEOUT.as_secs()
        ),
    );
}

fn boot_completed() -> bool {
    resetprop::get_single("sys.boot_completed").as_deref() == Some("1")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(values: &[&str]) -> Result<Args, String> {
        parse_args(values.iter().map(|value| (*value).to_owned()))
    }

    #[test]
    fn defaults_are_early_and_non_strict() {
        let args = parse(&[]).expect("defaults");
        assert_eq!(args.stage, Stage::Early);
        assert!(!args.strict);
        assert!(!args.dry_run);
        assert!(!args.status);
        assert_eq!(args.config, PathBuf::from(DEFAULT_CONFIG));
    }

    #[test]
    fn parses_stage_and_flags() {
        let args =
            parse(&["--stage", "late", "--verbose", "--strict", "--dry-run"]).expect("valid");
        assert_eq!(args.stage, Stage::Late);
        assert!(args.verbose && args.strict && args.dry_run);
    }

    #[test]
    fn parses_status() {
        assert!(parse(&["--status"]).expect("status").status);
    }

    #[test]
    fn rejects_unknown_stage_and_missing_values() {
        assert!(parse(&["--stage", "boot"]).is_err());
        assert!(parse(&["--config"]).is_err());
        assert!(parse(&["--nope"]).is_err());
    }

    #[test]
    fn verify_detects_value_mismatch_vanished_property_and_surviving_delete() {
        let plan = props::Plan {
            assignments: vec![
                props::Assignment {
                    name: "ro.boot.flash.locked".into(),
                    value: "1".into(),
                    needs_write: true,
                },
                props::Assignment {
                    name: "ro.boot.verifiedbootstate".into(),
                    value: "green".into(),
                    needs_write: true,
                },
                props::Assignment {
                    name: "ro.secure".into(),
                    value: "1".into(),
                    needs_write: true,
                },
                props::Assignment {
                    name: "ro.debuggable".into(),
                    value: "0".into(),
                    needs_write: false,
                },
            ],
            deletes: vec![
                "ro.build.selinux".into(),
                "ro.boot.verifiedbooterror".into(),
            ],
            missing: Vec::new(),
            absent_deletes: 0,
            warnings: Vec::new(),
        };
        let after = vec![
            // 匹配
            ("ro.boot.flash.locked".into(), "1".into()),
            // 值不一致
            ("ro.boot.verifiedbootstate".into(), "orange".into()),
            // ro.secure 消失（不在 after 中）
            // ro.build.selinux 删除后仍存在
            ("ro.build.selinux".into(), "1".into()),
        ];
        let mismatches = verify_against(&plan, &after);
        assert_eq!(mismatches.len(), 3, "{mismatches:?}");
        assert!(
            mismatches
                .iter()
                .any(|m| m.contains("ro.boot.verifiedbootstate") && m.contains("orange"))
        );
        assert!(
            mismatches
                .iter()
                .any(|m| m.contains("ro.secure") && m.contains("消失"))
        );
        assert!(
            mismatches
                .iter()
                .any(|m| m.contains("ro.build.selinux") && m.contains("删除后仍存在"))
        );
    }

    #[test]
    fn plan_execute_marks_missing_resetprop_as_unavailable() {
        let plan = props::Plan {
            assignments: vec![
                props::Assignment {
                    name: "ro.boot.flash.locked".into(),
                    value: "1".into(),
                    needs_write: true,
                },
                props::Assignment {
                    name: "ro.boot.verifiedbootstate".into(),
                    value: "green".into(),
                    needs_write: true,
                },
            ],
            deletes: vec!["ro.build.selinux".into()],
            missing: Vec::new(),
            absent_deletes: 0,
            warnings: Vec::new(),
        };
        let outcome = plan.execute(Path::new("teeforge-missing-resetprop"), false, None);
        assert!(outcome.tool_unavailable.is_some());
        // 首条就因工具不可用中止，不会重复失败全部条目。
        assert_eq!(outcome.failed, 1);
    }

    #[test]
    fn write_state_is_atomic_and_leaves_no_temp_files() {
        let dir = std::env::temp_dir().join(format!("teeforge-hide-state-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        let state = dir.join("hide-state");
        write_state_to(&state, "stage=early applied=1", &["line1".into()]).unwrap();
        assert_eq!(
            fs::read_to_string(&state).unwrap(),
            "stage=early applied=1\nverify: line1\n"
        );
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
