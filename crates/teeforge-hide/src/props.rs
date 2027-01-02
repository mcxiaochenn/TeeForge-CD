use crate::config::HideConfig;
use crate::log::{Level, log};
use crate::resetprop;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

/// 连续属性超时熔断阈值：属性服务挂起时尽快收手，避免串行拖慢开机。
/// Consecutive timeout circuit-breaker threshold to stop early if property service hangs.
pub const MAX_CONSECUTIVE_TIMEOUTS: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    Boot,
    Security,
    Vendor,
    Oem,
    SecureBoot,
    Realme,
    Developer,
    Selinux,
    Virtual,
}

struct Entry {
    name: &'static str,
    value: &'static str,
    category: Category,
}

// 目标值对应「官方锁定 + user 版系统」；每条属性只改已存在项，绝不凭空创建。
// Target values describe a locked user-release system; existing properties only, never created.
const ENTRIES: &[Entry] = &[
    // Bootloader / AVB
    Entry {
        name: "ro.boot.flash.locked",
        value: "1",
        category: Category::Boot,
    },
    Entry {
        name: "ro.boot.verifiedbootstate",
        value: "green",
        category: Category::Boot,
    },
    Entry {
        name: "ro.boot.vbmeta.device_state",
        value: "locked",
        category: Category::Boot,
    },
    Entry {
        name: "ro.boot.veritymode",
        value: "enforcing",
        category: Category::Boot,
    },
    Entry {
        name: "ro.boot.veritymode.managed",
        value: "yes",
        category: Category::Boot,
    },
    Entry {
        name: "ro.boot.warranty_bit",
        value: "0",
        category: Category::Boot,
    },
    Entry {
        name: "ro.warranty_bit",
        value: "0",
        category: Category::Boot,
    },
    Entry {
        name: "ro.boot.vbmeta.hash_alg",
        value: "sha256",
        category: Category::Boot,
    },
    // 真机属性名是 ro.boot.avb_version，如实报告 1.4；不要把版本号降级改写。
    // The real property is ro.boot.avb_version and reports 1.4; never downgrade it.
    Entry {
        name: "ro.boot.vbmeta.invalidate_on_error",
        value: "yes",
        category: Category::Boot,
    },
    // 系统安全 / 调试
    // 不强改 ro.crypto.state：出厂加密设备本就是 encrypted，而 DFE 解密 ROM 强改会破坏锁屏/Keystore。
    // Never force ro.crypto.state: encrypted ROMs already report encrypted, while DFE ROMs break if spoofed.
    Entry {
        name: "ro.secure",
        value: "1",
        category: Category::Security,
    },
    Entry {
        name: "ro.debuggable",
        value: "0",
        category: Category::Security,
    },
    Entry {
        name: "ro.force.debuggable",
        value: "0",
        category: Category::Security,
    },
    Entry {
        name: "ro.adb.secure",
        value: "1",
        category: Category::Security,
    },
    Entry {
        name: "service.adb.root",
        value: "0",
        category: Category::Security,
    },
    // 厂商同步属性（含通用 vendor.boot.* 与 ro.vendor.boot.*）
    Entry {
        name: "ro.vendor.boot.warranty_bit",
        value: "0",
        category: Category::Vendor,
    },
    Entry {
        name: "ro.vendor.warranty_bit",
        value: "0",
        category: Category::Vendor,
    },
    Entry {
        name: "ro.vendor.boot.verifiedbootstate",
        value: "green",
        category: Category::Vendor,
    },
    Entry {
        name: "ro.vendor.boot.vbmeta.device_state",
        value: "locked",
        category: Category::Vendor,
    },
    Entry {
        name: "vendor.boot.flash.locked",
        value: "1",
        category: Category::Vendor,
    },
    Entry {
        name: "vendor.boot.vbmeta.device_state",
        value: "locked",
        category: Category::Vendor,
    },
    Entry {
        name: "vendor.boot.verifiedbootstate",
        value: "green",
        category: Category::Vendor,
    },
    Entry {
        name: "vendor.boot.veritymode",
        value: "enforcing",
        category: Category::Vendor,
    },
    // OEM 解锁 / 熔丝标记（仅在设备原存在该属性时改写）
    // 注意：官方零售锁定机出厂即 ro.oem_unlock_supported=1 + sys.oem_unlock_allowed=0，
    // 强改 ro.oem_unlock_supported=0 反而偏离原厂指纹，因此只收紧 sys.oem_unlock_allowed。
    Entry {
        name: "sys.oem_unlock_allowed",
        value: "0",
        category: Category::Oem,
    },
    Entry {
        name: "ro.is_ever_orange",
        value: "0",
        category: Category::Oem,
    },
    Entry {
        name: "ro.boot.fmp_config",
        value: "1",
        category: Category::Oem,
    },
    Entry {
        name: "ro.boot.dp_fw_check",
        value: "1",
        category: Category::Oem,
    },
    // OnePlus / Oplus
    Entry {
        name: "ro.boot.op.flash.locked",
        value: "1",
        category: Category::Oem,
    },
    Entry {
        name: "ro.boot.oplus.flash.locked",
        value: "1",
        category: Category::Oem,
    },
    // Samsung Knox（仅三星存在这些属性，非三星设备不会创建）
    Entry {
        name: "ro.boot.em.status",
        value: "0x0",
        category: Category::Oem,
    },
    Entry {
        name: "ro.boot.kg.bit",
        value: "00",
        category: Category::Oem,
    },
    Entry {
        name: "ro.security.vaultkeeper.feature",
        value: "1",
        category: Category::Oem,
    },
    // SecureBoot（含小米/HyperOS ro.secureboot.devicelock）
    Entry {
        name: "ro.secureboot.lockstate",
        value: "locked",
        category: Category::SecureBoot,
    },
    Entry {
        name: "ro.secureboot.devicelock",
        value: "locked",
        category: Category::SecureBoot,
    },
    Entry {
        name: "ro.boot.realmebootstate",
        value: "green",
        category: Category::Realme,
    },
    Entry {
        name: "ro.boot.realme.lockstate",
        value: "1",
        category: Category::Realme,
    },
    // 开发者选项残留
    Entry {
        name: "persist.sys.developer_options",
        value: "0",
        category: Category::Developer,
    },
    Entry {
        name: "persist.sys.dev_mode",
        value: "0",
        category: Category::Developer,
    },
    Entry {
        name: "persist.sys.debuggable",
        value: "0",
        category: Category::Developer,
    },
    Entry {
        name: "ro.boot.selinux",
        value: "enforcing",
        category: Category::Selinux,
    },
    Entry {
        name: "ro.hardware.virtual_device",
        value: "0",
        category: Category::Virtual,
    },
];

// 只在确实处于 recovery 时改写，正常开机不得留下 unknown。
// Rewrite only when the device really booted into recovery; normal boots keep their value.
const RECOVERY_PROPS: &[&str] = &[
    "ro.boot.mode",
    "ro.bootmode",
    "ro.boot.bootmode",
    "vendor.boot.mode",
    "vendor.boot.bootmode",
];

// 仅删除瞬态启动错误标记；不删除存在于 build.prop 的 ro.build.selinux，避免在属性 trie 留下删除痕迹。
// Delete transient boot-error props only; never delete ro.build.selinux from build.prop to avoid trie tombstones.
const DELETE_PROPS: &[&str] = &["ro.boot.verifiedbooterror", "ro.boot.verifyerrorpart"];

// 分区构建标记：ro.build.* 之外，各分区还各有一份 ro.<part>.build.*。
// Per-partition build markers: ro.build.* plus ro.<part>.build.* for each partition.
const BUILD_SUFFIXES: &[(&str, &str)] = &[(".build.type", "user"), (".build.tags", "release-keys")];

pub struct Assignment {
    pub name: String,
    pub value: String,
    pub needs_write: bool,
}

#[derive(Default)]
pub struct Plan {
    pub assignments: Vec<Assignment>,
    pub deletes: Vec<String>,
    pub missing: Vec<String>,
    pub absent_deletes: usize,
    pub warnings: Vec<String>,
}

#[derive(Default)]
pub struct Outcome {
    pub applied: usize,
    pub skipped: usize,
    pub missing: usize,
    pub failed: usize,
    pub removed: usize,
    pub absent: usize,
    pub failures: Vec<String>,
    pub tool_unavailable: Option<String>,
    pub aborted: Option<String>,
}

/// 判断 `ro.build.fingerprint` 是否包含非正式发行标识（userdebug/eng/test-keys/dev-keys）。
/// Detect whether `ro.build.fingerprint` indicates a non-release build.
fn fingerprint_is_non_release(fp: &str) -> bool {
    fp.contains(":userdebug/")
        || fp.contains(":eng/")
        || fp.ends_with("/test-keys")
        || fp.ends_with("/dev-keys")
        || fp.contains("/test-keys:")
        || fp.contains("/dev-keys:")
}

pub fn plan(config: &HideConfig, dump: &[(String, String)]) -> Plan {
    let lookup = dump
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect::<HashMap<_, _>>();
    let mut assignments = Vec::new();
    let mut missing = Vec::new();
    let mut seen = HashSet::new();
    let mut warnings = Vec::new();

    for entry in ENTRIES {
        if !config.category(entry.category) {
            continue;
        }
        match lookup.get(entry.name) {
            Some(current) => push(
                &mut assignments,
                &mut seen,
                entry.name,
                entry.value,
                current,
            ),
            None => missing.push(entry.name.to_owned()),
        }
    }

    if config.security {
        let fp_non_release = lookup
            .get("ro.build.fingerprint")
            .is_some_and(|fp| fingerprint_is_non_release(fp));
        if fp_non_release && !config.force_build_markers {
            // 第三方 userdebug/test-keys ROM 若仅改 build.type/tags 而不改 fingerprint，会制造强跨属性矛盾；
            // 且 RKP 依赖真实 fingerprint，因此默认跳过并提示（可通过 blhide_force_build=1 显式开启）。
            warnings.push(
                "ro.build.fingerprint 含 userdebug/eng/test-keys，已跳过 ro.*.build.type/tags 改写以避免跨属性矛盾（可设 blhide_force_build=1 强制开启） [Skipped build.type/tags rewrite to avoid fingerprint mismatch]"
                    .to_owned(),
            );
        } else {
            for (name, current) in dump {
                for (suffix, value) in BUILD_SUFFIXES {
                    if matches_build(name, suffix) {
                        push(&mut assignments, &mut seen, name, value, current);
                        break;
                    }
                }
            }
        }
    }

    if config.recovery {
        for name in RECOVERY_PROPS {
            if let Some(current) = lookup.get(name)
                && *current == "recovery"
            {
                push(&mut assignments, &mut seen, name, "unknown", current);
            }
        }
    }

    let mut deletes = Vec::new();
    let mut absent_deletes = 0;
    if config.delete {
        for name in DELETE_PROPS {
            if lookup.contains_key(name) {
                deletes.push((*name).to_owned());
            } else {
                // 属性本来就不存在：跳过即可，绝不当作失败。
                // The property never existed: skipping is the correct outcome, not a failure.
                absent_deletes += 1;
            }
        }
    }

    Plan {
        assignments,
        deletes,
        missing,
        absent_deletes,
        warnings,
    }
}

fn push(
    assignments: &mut Vec<Assignment>,
    seen: &mut HashSet<String>,
    name: &str,
    value: &str,
    current: &str,
) {
    if !seen.insert(name.to_owned()) {
        return;
    }
    assignments.push(Assignment {
        name: name.to_owned(),
        value: value.to_owned(),
        needs_write: current != value,
    });
}

/// ro.build.type 或 ro.<分区>.build.type；只接受单段分区名，避免误伤。
/// Matches ro.build.type or ro.<partition>.build.type; a single segment only.
fn matches_build(name: &str, suffix: &str) -> bool {
    let Some(rest) = name.strip_prefix("ro.") else {
        return false;
    };
    if rest == &suffix[1..] {
        return true;
    }
    rest.strip_suffix(suffix)
        .is_some_and(|middle| !middle.is_empty() && !middle.contains('.'))
}

impl Plan {
    pub fn execute(&self, tool: &Path, verbose: bool, deadline: Option<Instant>) -> Outcome {
        self.execute_with_limits(
            tool,
            verbose,
            resetprop::PROP_OP_TIMEOUT,
            deadline,
            MAX_CONSECUTIVE_TIMEOUTS,
        )
    }

    fn execute_with_limits(
        &self,
        tool: &Path,
        verbose: bool,
        op_timeout: Duration,
        deadline: Option<Instant>,
        max_consecutive_timeouts: usize,
    ) -> Outcome {
        let mut outcome = Outcome {
            missing: self.missing.len(),
            absent: self.absent_deletes,
            ..Outcome::default()
        };
        let mut consecutive_timeouts = 0usize;

        for assignment in &self.assignments {
            if !assignment.needs_write {
                outcome.skipped += 1;
                if verbose {
                    log(
                        Level::Debug,
                        format!("跳过 [skip] {}={}", assignment.name, assignment.value),
                    );
                }
                continue;
            }
            if deadline.is_some_and(|limit| Instant::now() >= limit) {
                outcome.aborted = Some(
                    "超过阶段全局时限，提前中止剩余属性写入 [stage deadline exceeded; remaining writes aborted]"
                        .to_owned(),
                );
                return outcome;
            }
            match resetprop::set_with_timeouts(
                tool,
                &assignment.name,
                &assignment.value,
                op_timeout,
                deadline,
            ) {
                Ok(()) => {
                    consecutive_timeouts = 0;
                    outcome.applied += 1;
                    if verbose {
                        log(
                            Level::Debug,
                            format!("写入 [set] {}={}", assignment.name, assignment.value),
                        );
                    }
                }
                Err(resetprop::ExecError::Unavailable(error)) => {
                    outcome.failed += 1;
                    outcome
                        .failures
                        .push(format!("{}: {error}", assignment.name));
                    outcome.tool_unavailable = Some(error);
                    return outcome;
                }
                Err(resetprop::ExecError::Timeout(error)) => {
                    outcome.failed += 1;
                    outcome
                        .failures
                        .push(format!("{}: {error}", assignment.name));
                    if deadline.is_some_and(|limit| Instant::now() >= limit) {
                        outcome.aborted = Some(
                            "超过阶段全局时限，提前中止剩余属性写入 [stage deadline exceeded; remaining writes aborted]"
                                .to_owned(),
                        );
                        return outcome;
                    }
                    consecutive_timeouts += 1;
                    if max_consecutive_timeouts > 0
                        && consecutive_timeouts >= max_consecutive_timeouts
                    {
                        outcome.aborted = Some(format!(
                            "连续 {consecutive_timeouts} 次属性操作超时，触发熔断中止 [aborted after {consecutive_timeouts} consecutive timeouts]"
                        ));
                        return outcome;
                    }
                }
                Err(resetprop::ExecError::Failed(error)) => {
                    consecutive_timeouts = 0;
                    outcome.failed += 1;
                    outcome
                        .failures
                        .push(format!("{}: {error}", assignment.name));
                }
            }
        }
        for name in &self.deletes {
            if deadline.is_some_and(|limit| Instant::now() >= limit) {
                outcome.aborted = Some(
                    "超过阶段全局时限，提前中止剩余属性删除 [stage deadline exceeded; remaining deletes aborted]"
                        .to_owned(),
                );
                return outcome;
            }
            match resetprop::delete_with_timeouts(tool, name, op_timeout, deadline) {
                Ok(()) => {
                    consecutive_timeouts = 0;
                    outcome.removed += 1;
                    if verbose {
                        log(Level::Debug, format!("删除 [delete] {name}"));
                    }
                }
                Err(resetprop::ExecError::Unavailable(error)) => {
                    outcome.failed += 1;
                    outcome.failures.push(format!("{name}: {error}"));
                    outcome.tool_unavailable = Some(error);
                    return outcome;
                }
                Err(resetprop::ExecError::Timeout(error)) => {
                    outcome.failed += 1;
                    outcome.failures.push(format!("{name}: {error}"));
                    if deadline.is_some_and(|limit| Instant::now() >= limit) {
                        outcome.aborted = Some(
                            "超过阶段全局时限，提前中止剩余属性删除 [stage deadline exceeded; remaining deletes aborted]"
                                .to_owned(),
                        );
                        return outcome;
                    }
                    consecutive_timeouts += 1;
                    if max_consecutive_timeouts > 0
                        && consecutive_timeouts >= max_consecutive_timeouts
                    {
                        outcome.aborted = Some(format!(
                            "连续 {consecutive_timeouts} 次属性操作超时，触发熔断中止 [aborted after {consecutive_timeouts} consecutive timeouts]"
                        ));
                        return outcome;
                    }
                }
                Err(resetprop::ExecError::Failed(error)) => {
                    consecutive_timeouts = 0;
                    outcome.failed += 1;
                    outcome.failures.push(format!("{name}: {error}"));
                }
            }
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dump(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn assignment<'a>(plan: &'a Plan, name: &str) -> Option<&'a Assignment> {
        plan.assignments
            .iter()
            .find(|assignment| assignment.name == name)
    }

    #[test]
    fn missing_properties_are_never_created() {
        let plan = plan(
            &HideConfig::default(),
            &dump(&[("ro.boot.flash.locked", "0")]),
        );
        assert_eq!(
            assignment(&plan, "ro.boot.flash.locked").map(|item| item.value.as_str()),
            Some("1")
        );
        assert!(assignment(&plan, "ro.boot.verifiedbootstate").is_none());
        assert!(
            plan.missing
                .contains(&"ro.boot.verifiedbootstate".to_owned())
        );
    }

    #[test]
    fn equal_values_are_not_rewritten() {
        let plan = plan(
            &HideConfig::default(),
            &dump(&[
                ("ro.boot.flash.locked", "1"),
                ("ro.boot.verifiedbootstate", "orange"),
            ]),
        );
        assert!(
            !assignment(&plan, "ro.boot.flash.locked")
                .unwrap()
                .needs_write
        );
        assert!(
            assignment(&plan, "ro.boot.verifiedbootstate")
                .unwrap()
                .needs_write
        );
    }

    #[test]
    fn recovery_values_are_only_fixed_in_recovery() {
        let plan = plan(
            &HideConfig::default(),
            &dump(&[("ro.bootmode", "normal"), ("ro.boot.mode", "recovery")]),
        );
        assert!(assignment(&plan, "ro.bootmode").is_none());
        assert_eq!(
            assignment(&plan, "ro.boot.mode").map(|item| item.value.as_str()),
            Some("unknown")
        );
    }

    #[test]
    fn build_markers_cover_ro_build_and_partitions_on_release_fingerprint() {
        let plan = plan(
            &HideConfig::default(),
            &dump(&[
                (
                    "ro.build.fingerprint",
                    "brand/prod/dev:15/AP3A/123:user/release-keys",
                ),
                ("ro.build.type", "userdebug"),
                ("ro.system.build.type", "userdebug"),
                ("ro.vendor.build.tags", "test-keys"),
                ("ro.build.type.extra", "userdebug"),
            ]),
        );
        assert!(plan.warnings.is_empty());
        assert_eq!(
            assignment(&plan, "ro.build.type").map(|item| item.value.as_str()),
            Some("user")
        );
        assert_eq!(
            assignment(&plan, "ro.system.build.type").map(|item| item.value.as_str()),
            Some("user")
        );
        assert_eq!(
            assignment(&plan, "ro.vendor.build.tags").map(|item| item.value.as_str()),
            Some("release-keys")
        );
        assert!(assignment(&plan, "ro.build.type.extra").is_none());
    }

    #[test]
    fn skips_build_markers_when_fingerprint_is_userdebug_unless_forced() {
        let sample = dump(&[
            (
                "ro.build.fingerprint",
                "lineage/dev/dev:15/AP3A/123:userdebug/test-keys",
            ),
            ("ro.build.type", "userdebug"),
            ("ro.build.tags", "test-keys"),
        ]);
        let safe = plan(&HideConfig::default(), &sample);
        assert!(assignment(&safe, "ro.build.type").is_none());
        assert!(assignment(&safe, "ro.build.tags").is_none());
        assert_eq!(safe.warnings.len(), 1);

        let forced = plan(
            &HideConfig {
                force_build_markers: true,
                ..HideConfig::default()
            },
            &sample,
        );
        assert!(forced.warnings.is_empty());
        assert_eq!(
            assignment(&forced, "ro.build.type").map(|item| item.value.as_str()),
            Some("user")
        );
    }

    #[test]
    fn risky_fingerprint_breaking_props_are_not_touched() {
        let sample = dump(&[
            ("ro.oem_unlock_supported", "1"),
            ("ro.crypto.state", "unencrypted"),
            ("ro.build.selinux", "1"),
            ("ro.boot.vbmeta.size", "18496"),
        ]);
        let p = plan(&HideConfig::default(), &sample);
        assert!(assignment(&p, "ro.oem_unlock_supported").is_none());
        assert!(assignment(&p, "ro.crypto.state").is_none());
        assert!(assignment(&p, "ro.boot.vbmeta.size").is_none());
        assert!(!p.deletes.contains(&"ro.build.selinux".to_owned()));
    }

    #[test]
    fn mainstream_oem_props_are_covered_when_present() {
        let sample = dump(&[
            ("ro.secureboot.devicelock", "unlocked"),
            ("ro.boot.oplus.flash.locked", "0"),
            ("ro.vendor.boot.verifiedbootstate", "orange"),
            ("ro.boot.em.status", "0x1"),
        ]);
        let p = plan(&HideConfig::default(), &sample);
        assert_eq!(
            assignment(&p, "ro.secureboot.devicelock").map(|i| i.value.as_str()),
            Some("locked")
        );
        assert_eq!(
            assignment(&p, "ro.boot.oplus.flash.locked").map(|i| i.value.as_str()),
            Some("1")
        );
        assert_eq!(
            assignment(&p, "ro.vendor.boot.verifiedbootstate").map(|i| i.value.as_str()),
            Some("green")
        );
        assert_eq!(
            assignment(&p, "ro.boot.em.status").map(|i| i.value.as_str()),
            Some("0x0")
        );
    }

    #[test]
    fn disabled_categories_drop_their_entries() {
        let config = HideConfig {
            boot: false,
            security: false,
            ..HideConfig::default()
        };
        let plan = plan(
            &config,
            &dump(&[
                ("ro.boot.flash.locked", "0"),
                ("ro.debuggable", "1"),
                ("ro.boot.selinux", "permissive"),
            ]),
        );
        assert!(assignment(&plan, "ro.boot.flash.locked").is_none());
        assert!(assignment(&plan, "ro.debuggable").is_none());
        assert!(assignment(&plan, "ro.boot.selinux").is_some());
        assert!(!plan.missing.contains(&"ro.boot.flash.locked".to_owned()));
        assert!(!plan.missing.contains(&"ro.debuggable".to_owned()));
    }

    #[test]
    fn deletes_only_touch_existing_transient_properties() {
        let plan = plan(
            &HideConfig::default(),
            &dump(&[("ro.boot.verifiedbooterror", "1")]),
        );
        assert_eq!(plan.deletes, vec!["ro.boot.verifiedbooterror".to_owned()]);
        assert_eq!(plan.absent_deletes, 1);
    }

    #[test]
    fn deletion_switch_keeps_properties() {
        let config = HideConfig {
            delete: false,
            ..HideConfig::default()
        };
        let plan = plan(&config, &dump(&[("ro.boot.verifiedbooterror", "1")]));
        assert!(plan.deletes.is_empty());
        assert_eq!(plan.absent_deletes, 0);
    }

    #[test]
    fn build_suffix_matcher_stays_narrow() {
        assert!(matches_build("ro.build.type", ".build.type"));
        assert!(matches_build("ro.system.build.type", ".build.type"));
        assert!(!matches_build("ro.build.type.extra", ".build.type"));
        assert!(!matches_build("vendor.build.type", ".build.type"));
        assert!(!matches_build("ro.system.extra.build.type", ".build.type"));
    }

    #[cfg(unix)]
    #[test]
    fn consecutive_timeouts_trip_circuit_breaker_and_global_deadline_aborts() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("teeforge-hide-breaker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("hang-resetprop");
        let calls_file = dir.join("calls.log");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\nexec sleep 2\n",
                calls_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let plan = Plan {
            assignments: (1..=5)
                .map(|idx| Assignment {
                    name: format!("ro.test.prop{idx}"),
                    value: "1".into(),
                    needs_write: true,
                })
                .collect(),
            deletes: vec!["ro.boot.verifiedbooterror".into()],
            missing: Vec::new(),
            absent_deletes: 0,
            warnings: Vec::new(),
        };

        // 连续 2 次超时触发熔断，不再执行第 3~5 条及删除。
        let outcome = plan.execute_with_limits(
            &script,
            false,
            Duration::from_millis(50),
            None,
            MAX_CONSECUTIVE_TIMEOUTS,
        );
        assert!(
            outcome
                .aborted
                .as_deref()
                .is_some_and(|s| s.contains("熔断"))
        );
        assert_eq!(outcome.failed, 2);
        let recorded = std::fs::read_to_string(&calls_file).unwrap();
        assert_eq!(recorded.lines().count(), 2);

        // 全局 deadline 到期即立刻中止剩余操作。
        let _ = std::fs::remove_file(&calls_file);
        let deadline = Instant::now() + Duration::from_millis(60);
        let deadline_outcome =
            plan.execute_with_limits(&script, false, Duration::from_secs(5), Some(deadline), 10);
        assert!(
            deadline_outcome
                .aborted
                .as_deref()
                .is_some_and(|s| s.contains("全局时限"))
        );
        assert_eq!(deadline_outcome.failed, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
