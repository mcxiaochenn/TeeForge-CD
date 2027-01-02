use crate::config::{Config, KeyboxSource, SYS_CONFIG, TargetMode, USER_CONFIG};
use crate::description;
use crate::error::{Result, TfError};
use crate::info;
use crate::json;
use crate::keybox;
use crate::logging::{self, Level};
use crate::rkp;
use crate::rootdetect;
use crate::target;
use crate::volume;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Default)]
struct Options {
    generate: bool,
    keybox: bool,
    source: Option<String>,
    remote_slot: Option<u8>,
    force: bool,
    save_selection: bool,
    keybox_validate: Option<PathBuf>,
    rkp_status: bool,
    rkp_issue: bool,
    rkp_variant: Option<String>,
    rkp_artifacts: bool,
    rkp_delete: bool,
    rkp_probe: bool,
    target_list: bool,
    target_apply: Option<PathBuf>,
    target_mode: Option<String>,
    bootstrap: bool,
    json: bool,
    rootdetect: bool,
    no_save: bool,
    update_desc: bool,
    skip_rootdetect: bool,
    volume: Option<u64>,
    verbose: bool,
    help: bool,
    config: Option<PathBuf>,
}

fn parse(args: &[String]) -> Result<Options> {
    let mut options = Options::default();
    let mut index = 1;
    while index < args.len() {
        let need_value = |index: usize, name: &str| -> Result<&String> {
            args.get(index + 1)
                .ok_or_else(|| TfError::new(format!("{name} 需要参数 [{name} requires a value]")))
        };
        match args[index].as_str() {
            "--generate" => options.generate = true,
            "--keybox" => options.keybox = true,
            "--source" => {
                index += 1;
                options.source = Some(need_value(index - 1, "--source")?.clone());
            }
            "--remote-slot" => {
                index += 1;
                options.remote_slot = Some(
                    need_value(index - 1, "--remote-slot")?
                        .parse::<u8>()
                        .ok()
                        .filter(|v| (1..=3).contains(v))
                        .ok_or_else(|| {
                            TfError::new("--remote-slot 只支持 1/2/3 [expects 1/2/3]")
                        })?,
                );
            }
            "--force" => options.force = true,
            "--save-selection" => options.save_selection = true,
            "--keybox-validate" => {
                index += 1;
                options.keybox_validate = Some(need_value(index - 1, "--keybox-validate")?.into());
            }
            "--rkp-status" => options.rkp_status = true,
            "--rkp-issue" => options.rkp_issue = true,
            "--rkp-variant" => {
                index += 1;
                let value = need_value(index - 1, "--rkp-variant")?.clone();
                if !rkp::is_known_variant(&value) {
                    return Err(TfError::staged(
                        "cli",
                        "rkp_variant",
                        format!(
                            "未知 --rkp-variant 值 [Unknown --rkp-variant]: {value}（可选 auto/{}）",
                            rkp::VARIANT_NAMES.join("/")
                        ),
                    ));
                }
                options.rkp_variant = Some(value);
            }
            "--rkp-artifacts" => options.rkp_artifacts = true,
            "--rkp-delete" => options.rkp_delete = true,
            "--rkp-probe" => options.rkp_probe = true,
            "--target-list" => options.target_list = true,
            "--target-apply" => {
                index += 1;
                options.target_apply =
                    Some(PathBuf::from(need_value(index - 1, "--target-apply")?));
            }
            "--target-mode" => {
                index += 1;
                options.target_mode = Some(need_value(index - 1, "--target-mode")?.clone());
            }
            "--bootstrap" => options.bootstrap = true,
            "--json" => options.json = true,
            "--rootdetect" => options.rootdetect = true,
            "--no-save" => options.no_save = true,
            "--update-desc" => options.update_desc = true,
            "--no-rootdetect" => options.skip_rootdetect = true,
            "--verbose" => options.verbose = true,
            "--help" | "-h" => options.help = true,
            "--volume" => {
                let mut timeout = 10;
                if args
                    .get(index + 1)
                    .is_some_and(|value| !value.starts_with('-'))
                {
                    index += 1;
                    timeout = args[index].parse::<u64>().map_err(|_| {
                        TfError::new(
                            "--volume 需要非负秒数 [--volume requires non-negative seconds]",
                        )
                    })?;
                }
                options.volume = Some(timeout);
            }
            "--config" => {
                index += 1;
                let path = need_value(index - 1, "--config")?;
                options.config = Some(path.into());
            }
            unknown => {
                return Err(TfError::new(format!(
                    "未知选项 [Unknown option]: {unknown}"
                )));
            }
        }
        index += 1;
    }
    let modifiers = options.source.is_some()
        || options.remote_slot.is_some()
        || options.force
        || options.save_selection;
    if modifiers && !options.keybox {
        return Err(TfError::new(
            "Keybox 参数必须搭配 --keybox [Keybox arguments require --keybox]",
        ));
    }
    if options.no_save && !options.rootdetect {
        return Err(TfError::new(
            "--no-save 只能搭配 --rootdetect [--no-save requires --rootdetect]",
        ));
    }
    if options.rkp_variant.is_some() && !options.rkp_issue {
        return Err(TfError::new(
            "--rkp-variant 只能搭配 --rkp-issue [--rkp-variant requires --rkp-issue]",
        ));
    }
    let other_action = options.generate
        || options.rootdetect
        || options.update_desc
        || options.rkp_status
        || options.rkp_issue
        || options.rkp_artifacts
        || options.rkp_delete
        || options.rkp_probe
        || options.target_list
        || options.target_apply.is_some()
        || options.target_mode.is_some()
        || options.bootstrap
        || options.volume.is_some();
    if (modifiers && other_action)
        || (options.keybox_validate.is_some() && (other_action || options.keybox))
    {
        return Err(TfError::new(
            "Keybox 操作不能混用其他命令 [Do not combine keybox with another command]",
        ));
    }
    Ok(options)
}

fn effective_config(options: &Options, config: &Config) -> Result<Config> {
    let mut effective = config.clone();
    if options.keybox {
        if let Some(source) = &options.source {
            effective.keybox_source = KeyboxSource::parse(source).ok_or_else(|| {
                TfError::staged("cli", "source", "未知 Keybox 来源 [Unknown keybox source]")
            })?;
        }
        if effective.keybox_source != KeyboxSource::Remote
            && (options.remote_slot.is_some() || options.force)
        {
            return Err(TfError::staged(
                "cli",
                "remote_only",
                "槽位与强制参数只用于远程池 [Slot/force require remote source]",
            ));
        }
        if let Some(slot) = options.remote_slot {
            effective.keybox_remote_slot = slot;
        }
    }
    if let Some(variant) = &options.rkp_variant {
        if variant.eq_ignore_ascii_case("auto") {
            effective.rkp_ta_variant = None;
        } else {
            effective.rkp_ta_variant = Some(variant.clone());
        }
    }
    Ok(effective)
}

fn usage(program: &str) {
    println!("用法 Usage: {program} [options]");
    println!("\n选项 Options:");
    println!("  --generate          更新目标应用配置 [Update target app configuration]");
    println!("  --target-list       列出已安装应用与选择状态 [List apps and selection]");
    println!(
        "  --target-apply FILE 应用手动选择集合（- 表示从 stdin 读取） [Apply selection file or - for stdin]"
    );
    println!("  --target-mode MODE  切换 auto/manual 目标模式 [Switch target mode]");
    println!("  --keybox            同步 keybox [Sync keybox]");
    println!("  --remote-slot N     远程池槽位 1/2/3 [Remote slot]");
    println!("  --force             远程池相同内容也替换 [Rewrite identical remote data]");
    println!("  --save-selection    安装成功后保存来源与槽位 [Save selection after installation]");
    println!("  --keybox-validate F 只读校验 Keybox 格式 [Validate keybox file]");
    println!("  --source SOURCE     keybox 来源 remote/rkp [Keybox source]");
    println!("  --rkp-status        检查设备端 RKP 条件 [Check device RKP prerequisites]");
    println!("  --rkp-issue         设备端 RKP 签发并保存产物 [Issue RKP artifacts]");
    println!(
        "  --rkp-variant NAME  指定 RKP TA 调用变体（auto 或 --rkp-probe 变体名） [TA call variant]"
    );
    println!("  --rkp-artifacts     列出 RKP 产物 [List RKP artifacts]");
    println!("  --rkp-delete        删除 RKP 产物 [Delete RKP artifacts]");
    println!(
        "  --rkp-probe         探测 TA 响应约定（诊断用，消耗一次 challenge） [Probe TA response]"
    );
    println!("  --bootstrap         输出首屏信息 [Emit bootstrap information]");
    println!("  --json              以 JSON 输出 [Emit JSON]");
    println!("  --rootdetect        检测 root 方式并输出 [Detect root method]");
    println!(
        "  --no-save           搭配 --rootdetect 只读输出，不写 sys.conf [Do not write sys.conf]"
    );
    println!("  --update-desc       更新模块描述 [Update module description]");
    println!("  --no-rootdetect     跳过 root 检测 [Skip root detection]");
    println!("  --volume SEC        音量键监听 [Volume key listen]");
    println!("  --verbose           启用调试日志 [Enable debug logging]");
    println!("  --config FILE       使用自定义配置 [Use custom config]");
    println!("  --help              显示帮助 [Show help]");
}

fn banner() {
    println!("TeeForge-CD {}", crate::VERSION);
}

fn record(result: Result<()>, failed: &mut bool) {
    if let Err(error) = result {
        logging::log(Level::Error, error.to_string());
        *failed = true;
    }
}

pub fn run(args: Vec<String>) -> i32 {
    let program = args.first().map_or("teeforge", String::as_str);
    // 内部入口仅认首参数，避免普通参数的路径值碰巧同名时误入 worker 分支。
    // Internal worker entries match argv[1] only so path arguments cannot hijack dispatch.
    if args.get(1).map(String::as_str) == Some("--rkp-ta-worker") {
        let Some(directory) = args.get(2) else {
            eprintln!("--rkp-ta-worker 需要目录路径 [requires a directory]");
            return 2;
        };
        let variant = match args.get(3) {
            Some(raw) => match raw.parse::<usize>() {
                Ok(value) => Some(value),
                Err(_) => {
                    eprintln!("变体序号非法 [invalid variant index]");
                    return 2;
                }
            },
            None => None,
        };
        return match rkp::execute_worker(Path::new(directory), variant) {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("{error}");
                1
            }
        };
    }
    // 内部入口：探测变体同样只做一次厂商调用。
    if args.get(1).map(String::as_str) == Some("--rkp-ta-probe") {
        let (Some(directory), Some(variant)) = (args.get(2), args.get(3)) else {
            eprintln!("--rkp-ta-probe 需要目录与变体序号 [requires a directory and a variant]");
            return 2;
        };
        let Ok(variant) = variant.parse::<usize>() else {
            eprintln!("变体序号非法 [invalid variant index]");
            return 2;
        };
        return match rkp::execute_probe(Path::new(directory), variant) {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("{error}");
                1
            }
        };
    }
    let options = match parse(&args) {
        Ok(options) => options,
        Err(error) => {
            if args.iter().any(|arg| arg == "--json") {
                return json::fail(&error);
            }
            eprintln!("{error}");
            usage(program);
            return 1;
        }
    };
    if options.help {
        usage(program);
        return 0;
    }

    if let Some(path) = &options.keybox_validate {
        let result = fs::File::open(path)
            .map_err(TfError::from)
            .and_then(keybox::read_limited)
            .and_then(|data| crate::keybox_format::validate(&data));
        if options.json {
            return json::finish(result.map(|()| json!({"valid": true})));
        }
        return match result {
            Ok(()) => {
                println!("格式有效 [Format valid]");
                0
            }
            Err(error) => {
                eprintln!("{error}");
                1
            }
        };
    }

    let user_config = options
        .config
        .clone()
        .unwrap_or_else(|| PathBuf::from(USER_CONFIG));
    let config = Config::load(&user_config);
    let config = match effective_config(&options, &config) {
        Ok(config) => config,
        Err(error) => {
            if options.json {
                return json::fail(&error);
            }
            eprintln!("{error}");
            return 1;
        }
    };
    logging::init(&config, options.verbose);

    if options.json {
        return run_json(&options, &config, &user_config);
    }

    if options.rkp_status {
        let (lines, available) = rkp::status_report(&config);
        for line in lines {
            println!("{line}");
        }
        return if available { 0 } else { 1 };
    }

    let no_action = !options.generate
        && !options.keybox
        && !options.rootdetect
        && !options.update_desc
        && !options.rkp_issue
        && !options.rkp_artifacts
        && !options.rkp_delete
        && !options.rkp_probe
        && !options.target_list
        && options.target_apply.is_none()
        && options.target_mode.is_none()
        && !options.bootstrap
        && options.volume.is_none();
    if args.len() == 1 && no_action {
        // 无参数入口只读展示帮助，不写 sys.conf，避免只读探查留下写副作用。
        // Bare invocation prints help read-only without modifying sys.conf.
        banner();
        let root = rootdetect::detect();
        println!("Root: {} (v{})\n", root.method, root.version);
        usage(program);
        return 0;
    }

    let read_only = !options.generate
        && !options.keybox
        && !options.rootdetect
        && !options.update_desc
        && !options.rkp_issue
        && !options.rkp_delete
        && !options.rkp_probe
        && options.target_apply.is_none()
        && options.target_mode.is_none()
        && options.volume.is_none();

    let mut failed = false;
    if !options.skip_rootdetect && !options.rootdetect && !read_only {
        let root = rootdetect::detect();
        logging::log(
            Level::Info,
            format!("Root: {} (v{})", root.method, root.version),
        );
        record(rootdetect::save(Path::new(SYS_CONFIG), &root), &mut failed);
    }
    if options.bootstrap {
        for line in info::bootstrap_lines(&config) {
            println!("{line}");
        }
    }
    if options.generate {
        match target::generate(&config) {
            Ok(outcome) => outcome.log(),
            Err(error) => record(Err(error), &mut failed),
        }
    }
    if options.keybox {
        match keybox::fetch(
            &config,
            options.force,
            options.save_selection.then_some(user_config.as_path()),
        ) {
            Ok(report) => {
                let backend_count = report
                    .targets
                    .iter()
                    .filter(|t| t.role == "backend")
                    .count();
                let written_count = report
                    .targets
                    .iter()
                    .filter(|t| t.role == "backend" && t.changed)
                    .count();
                println!(
                    "来源 Source: {}，已更新 {written_count}/{backend_count} 个后端目标 [updated backends]",
                    report.source.label()
                );
                record(description::update(&config), &mut failed);
            }
            Err(error) => record(Err(error), &mut failed),
        }
    }
    if options.rkp_issue {
        match rkp::issue_and_save(&config) {
            Ok(saved) => {
                println!("已签发 [issued]: {}", saved.keybox.display());
                println!("证书链 [chain]: {}", saved.chain.display());
                record(description::update(&config), &mut failed);
            }
            Err(error) => record(Err(error), &mut failed),
        }
    }
    if options.rkp_artifacts {
        let value = rkp::artifacts_value(&config);
        println!("{value:#}");
    }
    if options.rkp_delete {
        match rkp::delete_artifacts(&config) {
            Ok(value) => println!("{value:#}"),
            Err(error) => record(Err(error), &mut failed),
        }
    }
    if options.rkp_probe {
        match rkp::probe(&config) {
            Ok(value) => println!("{value:#}"),
            Err(error) => record(Err(error), &mut failed),
        }
    }
    if options.target_list {
        match target::list_value(&config) {
            Ok(value) => {
                let count = value["counts"]["installed"].as_u64().unwrap_or(0);
                let selected = value["counts"]["selected"].as_u64().unwrap_or(0);
                println!("已安装 {count} 个应用，当前选中 {selected} 个 [installed/selected]");
                println!("模式 Mode: {}", value["mode"].as_str().unwrap_or("-"));
            }
            Err(error) => record(Err(error), &mut failed),
        }
    }
    if let Some(path) = options.target_apply.clone() {
        match target::read_selection_input(&path)
            .and_then(|names| target::apply_selection(&config, &user_config, names).map(|_| ()))
        {
            Ok(()) => println!("目标作用域已更新 [target scope updated]"),
            Err(error) => record(Err(error), &mut failed),
        }
    }
    if let Some(mode) = options.target_mode.as_deref() {
        let parsed = TargetMode::parse(mode);
        match parsed {
            Some(parsed) => record(
                target::switch_mode(&config, &user_config, parsed).map(|_| ()),
                &mut failed,
            ),
            None => record(
                Err(TfError::new(format!("未知模式 [unknown mode]: {mode}"))),
                &mut failed,
            ),
        }
    }
    if options.rootdetect {
        let root = rootdetect::detect();
        println!("{}\n{}", root.method, root.version);
        if !options.no_save {
            record(rootdetect::save(Path::new(SYS_CONFIG), &root), &mut failed);
        }
    }
    if let Some(timeout) = options.volume {
        match volume::listen(timeout) {
            Ok(value) => {
                println!("{value}");
                if value < 0 {
                    failed = true;
                }
            }
            Err(error) => record(Err(error), &mut failed),
        }
    }
    if options.update_desc {
        record(description::update(&config), &mut failed);
    }
    if failed { 1 } else { 0 }
}

/// JSON 模式：只允许一个命令，保证输出是一个完整的信封。
fn run_json(options: &Options, config: &Config, user_config: &Path) -> i32 {
    let mut commands = Vec::new();
    if options.bootstrap {
        commands.push("bootstrap");
    }
    if options.generate {
        commands.push("generate");
    }
    if options.keybox {
        commands.push("keybox");
    }
    if options.rkp_status {
        commands.push("rkp-status");
    }
    if options.rkp_issue {
        commands.push("rkp-issue");
    }
    if options.rkp_artifacts {
        commands.push("rkp-artifacts");
    }
    if options.rkp_delete {
        commands.push("rkp-delete");
    }
    if options.rkp_probe {
        commands.push("rkp-probe");
    }
    if options.target_list {
        commands.push("target-list");
    }
    if options.target_apply.is_some() {
        commands.push("target-apply");
    }
    if options.target_mode.is_some() {
        commands.push("target-mode");
    }
    let mut non_json_commands = Vec::new();
    if options.rootdetect {
        non_json_commands.push("rootdetect");
    }
    if options.update_desc {
        non_json_commands.push("update-desc");
    }
    if options.volume.is_some() {
        non_json_commands.push("volume");
    }
    if !non_json_commands.is_empty() {
        return json::fail(
            &TfError::staged(
                "cli",
                "json_unsupported",
                format!(
                    "以下命令不支持 --json 输出 [Commands do not support --json]: {}",
                    non_json_commands.join(", ")
                ),
            )
            .with_raw(json!({ "unsupported": non_json_commands })),
        );
    }
    if commands.len() != 1 {
        return json::fail(
            &TfError::staged(
                "cli",
                "command_count",
                "--json 需要且只能搭配一个命令 [--json expects exactly one command]",
            )
            .with_raw(json!({ "commands": commands })),
        );
    }

    if options.bootstrap {
        json::ok(info::bootstrap_value(config));
        return 0;
    }
    if options.generate {
        let value = target::generate(config).map(|outcome| outcome.to_json());
        return json::finish(value);
    }
    if options.keybox {
        let value = keybox::fetch(
            config,
            options.force,
            options.save_selection.then_some(user_config),
        )
        .map(|report| {
            json!({
                "source": report.source.label(),
                "remote_slot": report.remote_slot,
                "targets": report.targets.iter().map(|target| {
                    let mut item = json!({
                        "path": target.path.display().to_string(),
                        "changed": target.changed,
                        "role": target.role,
                    });
                    if let Some(backend) = target.backend {
                        item["backend"] = json!(backend);
                    }
                    if let Some(display_name) = target.display_name {
                        item["display_name"] = json!(display_name);
                    }
                    item
                }).collect::<Vec<_>>(),
            })
        });
        let code = json::finish(value);
        if code == 0 {
            let _ = description::update(config);
        }
        return code;
    }
    if options.rkp_status {
        json::ok(rkp::status_value(config));
        return 0;
    }
    if options.rkp_issue {
        let value = rkp::issue_and_save(config).map(|saved| {
            json!({
                "keybox": saved.keybox.display().to_string(),
                "chain": saved.chain.display().to_string(),
                "meta_file": saved.meta.display().to_string(),
                "meta": saved.meta_value,
            })
        });
        let code = json::finish(value);
        if code == 0 {
            let _ = description::update(config);
        }
        return code;
    }
    if options.rkp_artifacts {
        json::ok(rkp::artifacts_value(config));
        return 0;
    }
    if options.rkp_delete {
        return json::finish(rkp::delete_artifacts(config));
    }
    if options.rkp_probe {
        return json::finish(rkp::probe(config));
    }
    if options.target_list {
        return json::finish(target::list_value(config));
    }
    if let Some(path) = options.target_apply.as_deref() {
        let value = target::read_selection_input(path)
            .and_then(|names| target::apply_selection(config, user_config, names));
        return json::finish(value);
    }
    if let Some(mode) = options.target_mode.as_deref() {
        let Some(parsed) = TargetMode::parse(mode) else {
            return json::fail(&TfError::staged(
                "cli",
                "target_mode",
                format!("未知模式 [unknown mode]: {mode}"),
            ));
        };
        return json::finish(target::switch_mode(config, user_config, parsed));
    }
    json::fail(&TfError::new("未识别的命令 [no command]"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str]) -> Result<Options> {
        parse(
            &std::iter::once("teeforge".to_owned())
                .chain(args.iter().map(|s| (*s).to_owned()))
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn keybox_modifiers_validate_before_side_effects() {
        for args in [
            vec!["--force"],
            vec!["--remote-slot", "2"],
            vec!["--save-selection"],
            vec!["--keybox", "--remote-slot", "4"],
            vec!["--keybox", "--remote-slot", "x"],
            vec!["--keybox", "--force", "--generate"],
            vec!["--keybox-validate", "file", "--keybox"],
            vec!["--no-save"],
            vec!["--rkp-variant", "zero-buffer"],
            vec!["--rkp-issue", "--rkp-variant", "bogus"],
        ] {
            assert!(parse_args(&args).is_err(), "{args:?}");
        }
        let options = parse_args(&[
            "--keybox",
            "--source",
            "remote",
            "--remote-slot",
            "2",
            "--force",
            "--save-selection",
        ])
        .unwrap();
        assert!(options.force && options.save_selection);
        assert_eq!(
            effective_config(&options, &Config::default())
                .unwrap()
                .keybox_remote_slot,
            2
        );
        let rkp = Config {
            keybox_source: KeyboxSource::Rkp,
            ..Config::default()
        };
        let options = parse_args(&["--keybox", "--force"]).unwrap();
        assert!(effective_config(&options, &rkp).is_err());
        let options = parse_args(&["--keybox", "--source", "rkp", "--remote-slot", "1"]).unwrap();
        assert!(effective_config(&options, &Config::default()).is_err());
        let options = parse_args(&["--keybox"]).unwrap();
        assert!(!options.save_selection && !options.force);
    }

    #[test]
    fn rootdetect_no_save_and_rkp_variant_parse_cleanly() {
        let rd = parse_args(&["--rootdetect", "--no-save"]).unwrap();
        assert!(rd.rootdetect && rd.no_save);

        let rkp_opts = parse_args(&["--rkp-issue", "--rkp-variant", "zero-buffer"]).unwrap();
        let eff = effective_config(&rkp_opts, &Config::default()).unwrap();
        assert_eq!(eff.rkp_ta_variant.as_deref(), Some("zero-buffer"));

        let auto_opts = parse_args(&["--rkp-issue", "--rkp-variant", "auto"]).unwrap();
        let eff_auto = effective_config(&auto_opts, &eff).unwrap();
        assert_eq!(eff_auto.rkp_ta_variant, None);
    }

    #[test]
    fn parses_compatible_options() {
        let args = vec![
            "teeforge".into(),
            "--generate".into(),
            "--volume".into(),
            "12".into(),
            "--config".into(),
            "/tmp/config".into(),
        ];
        let options = parse(&args).expect("valid options");
        assert!(options.generate);
        assert_eq!(options.volume, Some(12));
        assert_eq!(options.config, Some(PathBuf::from("/tmp/config")));
    }

    #[test]
    fn parses_structured_commands() {
        let args = vec![
            "teeforge".into(),
            "--json".into(),
            "--keybox".into(),
            "--source".into(),
            "rkp".into(),
        ];
        let options = parse(&args).expect("valid options");
        assert!(options.json);
        assert_eq!(options.source.as_deref(), Some("rkp"));

        let args = vec![
            "teeforge".into(),
            "--target-apply".into(),
            "/tmp/selection.json".into(),
        ];
        let options = parse(&args).expect("valid options");
        assert_eq!(
            options.target_apply,
            Some(PathBuf::from("/tmp/selection.json"))
        );
    }

    #[test]
    fn rejects_unknown_and_removed_self_update_options() {
        assert!(parse(&["teeforge".into(), "--unknown".into()]).is_err());
        assert!(parse(&["teeforge".into(), "--self-update".into(), "check".into()]).is_err());
        assert!(parse(&["teeforge".into(), "--update-channel".into(), "dev".into()]).is_err());
        let stdin_apply = parse(&["teeforge".into(), "--target-apply".into(), "-".into()]).unwrap();
        assert_eq!(stdin_apply.target_apply, Some(PathBuf::from("-")));
    }
}
