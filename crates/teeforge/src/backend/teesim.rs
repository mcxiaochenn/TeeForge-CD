//! TEESimulator 后端适配 [TEESimulator adapter]
//!
//! 维护 `config.json` 中带 `_teeforgeManaged: true` 标记的 `teeforge` profile，
//! 避让其他 profile 已声明的包名和 UID，不修改其他 profile。

use crate::backend::{
    BackendAdapter, BackendCapabilities, BackendDescriptor, BackendId, BackendStatus, BackupPolicy,
    WritePolicy, probe_regular_file,
};
use crate::config::Config;
use crate::error::{Result, TfError};
use crate::target::{PackageRecord, valid_package_name};
use serde_json::Value;
use std::collections::HashSet;

const TEESIM_PROFILE: &str = "teeforge";
const TEESIM_MARKER: &str = "_teeforgeManaged";

pub(crate) struct TeeSimAdapter;

pub(crate) static ADAPTER: TeeSimAdapter = TeeSimAdapter;

static DESCRIPTOR: BackendDescriptor = BackendDescriptor {
    id: BackendId::TeeSim,
    slug: "teesim",
    display_name: "TEESimulator",
    scope_file_label: "config.json",
    capabilities: BackendCapabilities {
        target_scope: true,
        keybox: true,
    },
    scope_write_policy: WritePolicy::Standard,
    scope_backup_policy: BackupPolicy::DotBak,
    allow_create_scope_file: false,
};

impl BackendAdapter for TeeSimAdapter {
    fn descriptor(&self) -> &'static BackendDescriptor {
        &DESCRIPTOR
    }

    fn probe_scope(&self, config: &Config) -> BackendStatus {
        probe_regular_file(
            &config.teesim_config,
            false,
            "TEESimulator config.json 必须是普通文件，不能是符号链接或目录 [config.json must be a regular file]",
        )
    }

    fn render_scope(&self, current: &str, packages: &[PackageRecord]) -> Result<String> {
        render_teesim_config(current, packages)
    }

    fn probe_keybox(&self, config: &Config) -> Option<BackendStatus> {
        match self.probe_scope(config) {
            BackendStatus::Ready { path, .. } => {
                let Some(parent) = path.parent() else {
                    return Some(BackendStatus::NotInstalled);
                };
                Some(probe_regular_file(
                    &parent.join("keybox.xml"),
                    true,
                    "TEESimulator keybox.xml 必须是普通文件，不能是符号链接或目录 [keybox.xml must be a regular file]",
                ))
            }
            BackendStatus::Broken { path, reason } => Some(BackendStatus::Broken { path, reason }),
            _ => Some(BackendStatus::NotInstalled),
        }
    }
}

enum ProfileEntry<'a> {
    Package(&'a str, u32),
    Uid(u32),
}

fn profile_entry(entry: &str) -> Result<ProfileEntry<'_>> {
    if let Some(uid) = entry.strip_prefix("uid:") {
        let uid = uid.parse::<u32>().map_err(|_| {
            TfError::new(format!(
                "TEESimulator apps 含无效 UID [TEESimulator apps contains invalid UID]: {entry}"
            ))
        })?;
        return Ok(ProfileEntry::Uid(uid));
    }
    let (package, user) = match entry.rsplit_once('@') {
        Some((package, user)) if user.bytes().all(|byte| byte.is_ascii_digit()) => {
            (package, Some(user.parse::<u32>().map_err(|_| {
                TfError::new(format!(
                    "TEESimulator apps 含无效用户 [TEESimulator apps contains invalid user]: {entry}"
                ))
            })?))
        }
        _ => (entry, None),
    };
    if !valid_package_name(package) {
        return Err(TfError::new(format!(
            "TEESimulator apps 含无效包名 [TEESimulator apps contains invalid package]: {entry}"
        )));
    }
    Ok(ProfileEntry::Package(package, user.unwrap_or(0)))
}

pub(crate) fn render_teesim_config(text: &str, packages: &[PackageRecord]) -> Result<String> {
    let mut root: Value = serde_json::from_str(text).map_err(|error| {
        TfError::new(format!(
            "TEESimulator config.json 无效 [invalid config.json]: {error}"
        ))
    })?;
    let root_object = root.as_object_mut().ok_or_else(|| {
        TfError::new("TEESimulator config.json 根节点不是对象 [config.json root is not an object]")
    })?;
    if root_object.get("version").and_then(Value::as_u64) != Some(1) {
        return Err(TfError::new(
            "TEESimulator config.json 版本不是 1 [config.json version is not 1]",
        ));
    }
    let profiles = root_object
        .get_mut("profiles")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| {
            TfError::new(
                "TEESimulator config.json 缺少 profiles 对象 [config.json lacks profiles object]",
            )
        })?;
    if profiles.is_empty() {
        return Err(TfError::new(
            "TEESimulator config.json 没有 profile [config.json has no profiles]",
        ));
    }

    // 其他 profile 对主用户包名和 UID 的声明优先，避免同一应用被重复分配。
    // Claims from other profiles take priority for primary-user package names and UIDs.
    let mut claimed_packages = HashSet::new();
    let mut claimed_uids = HashSet::new();
    for (id, profile) in profiles.iter() {
        if id == TEESIM_PROFILE {
            continue;
        }
        let profile = profile.as_object().ok_or_else(|| {
            TfError::new(format!(
                "TEESimulator profile 不是对象 [profile is not an object]: {id}"
            ))
        })?;
        let Some(apps) = profile.get("apps") else {
            continue;
        };
        let apps = apps.as_array().ok_or_else(|| {
            TfError::new(format!(
                "TEESimulator profile.apps 不是数组 [profile.apps is not an array]: {id}"
            ))
        })?;
        for entry in apps {
            let entry = entry.as_str().ok_or_else(|| {
                TfError::new(format!(
                    "TEESimulator profile.apps 含非字符串 [profile.apps contains non-string]: {id}"
                ))
            })?;
            match profile_entry(entry)? {
                ProfileEntry::Package(package, 0) => {
                    claimed_packages.insert(package.to_owned());
                }
                ProfileEntry::Package(_, _) => {}
                ProfileEntry::Uid(uid) => {
                    claimed_uids.insert(uid);
                }
            }
        }
    }

    let selected = if let Some(profile) = profiles.get_mut(TEESIM_PROFILE) {
        let profile = profile.as_object_mut().ok_or_else(|| {
            TfError::new(
                "TEESimulator teeforge profile 不是对象 [teeforge profile is not an object]",
            )
        })?;
        if profile.get(TEESIM_MARKER) != Some(&Value::Bool(true)) {
            return Err(TfError::new(
                "TEESimulator teeforge profile 缺少管理标记 [teeforge profile lacks management marker]",
            ));
        }
        if !profile.get("apps").is_some_and(Value::is_array) {
            return Err(TfError::new(
                "TEESimulator teeforge.apps 不是数组 [teeforge.apps is not an array]",
            ));
        }
        profile
    } else {
        let template = profiles.get("default").and_then(Value::as_object).ok_or_else(|| {
            TfError::new(
                "TEESimulator 首次创建需要合法 default profile [first setup requires a valid default profile]",
            )
        })?;
        profiles.insert(TEESIM_PROFILE.to_owned(), Value::Object(template.clone()));
        profiles
            .get_mut(TEESIM_PROFILE)
            .and_then(Value::as_object_mut)
            .ok_or_else(|| {
                TfError::new(
                    "无法创建 TEESimulator teeforge profile [unable to create teeforge profile]",
                )
            })?
    };
    selected.insert(TEESIM_MARKER.to_owned(), Value::Bool(true));
    let apps = packages
        .iter()
        .filter(|package| {
            !claimed_packages.contains(&package.name)
                && !package.uids.iter().any(|uid| claimed_uids.contains(uid))
        })
        .map(|package| Value::String(package.name.clone()))
        .collect::<Vec<_>>();
    selected.insert("apps".to_owned(), Value::Array(apps));

    serde_json::to_string_pretty(&root)
        .map(|json| format!("{json}\n"))
        .map_err(|error| {
            TfError::new(format!(
                "TEESimulator config.json 序列化失败 [failed to serialize config.json]: {error}"
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packages(names: &[&str]) -> Vec<PackageRecord> {
        names
            .iter()
            .map(|name| PackageRecord {
                name: (*name).into(),
                uids: Vec::new(),
            })
            .collect()
    }

    #[test]
    fn creates_and_updates_teeforge_profile_without_touching_others() {
        let input = r#"{
  "version": 1,
  "unknown": {"keep": true},
  "profiles": {
    "default": {"keybox": "keybox.xml", "mode": "patch", "apps": ["com.default"]},
    "other": {"keybox": "other.xml", "apps": ["com.claimed", "uid:10124"]}
  }
}"#;
        let rendered = render_teesim_config(
            input,
            &[
                PackageRecord {
                    name: "com.claimed".into(),
                    uids: vec![10124],
                },
                PackageRecord {
                    name: "com.new".into(),
                    uids: vec![10125],
                },
            ],
        )
        .unwrap();
        let value: Value = serde_json::from_str(&rendered).unwrap();
        let profiles = value["profiles"].as_object().unwrap();
        assert_eq!(profiles["other"]["apps"][0], "com.claimed");
        assert_eq!(profiles["teeforge"]["apps"], serde_json::json!(["com.new"]));
        assert_eq!(profiles["teeforge"]["mode"], "patch");
        assert_eq!(value["unknown"]["keep"], true);
        assert_eq!(profiles["teeforge"][TEESIM_MARKER], true);
    }

    #[test]
    fn rejects_unmarked_teeforge_profile_and_invalid_apps() {
        let unmarked = r#"{"version":1,"profiles":{"default":{"apps":[]},"teeforge":{"apps":[]}}}"#;
        assert!(render_teesim_config(unmarked, &packages(&["com.a"])).is_err());
        let invalid = r#"{"version":1,"profiles":{"default":{"apps":"bad"}}}"#;
        assert!(render_teesim_config(invalid, &packages(&["com.a"])).is_err());
        let invalid_managed = r#"{"version":1,"profiles":{"default":{"apps":[]},"teeforge":{"_teeforgeManaged":true,"apps":"bad"}}}"#;
        assert!(render_teesim_config(invalid_managed, &packages(&["com.a"])).is_err());
    }

    #[test]
    fn claims_only_primary_user_packages_and_matching_uids() {
        let input = r#"{
  "version": 1,
  "profiles": {
    "default": {"apps": ["com.primary@0", "com.work@10", "uid:10101"]}
  }
}"#;
        let rendered = render_teesim_config(
            input,
            &[
                PackageRecord {
                    name: "com.primary".into(),
                    uids: vec![10001],
                },
                PackageRecord {
                    name: "com.work".into(),
                    uids: vec![10002],
                },
                PackageRecord {
                    name: "com.uid".into(),
                    uids: vec![10101, 10103],
                },
                PackageRecord {
                    name: "com.free".into(),
                    uids: vec![10102],
                },
            ],
        )
        .unwrap();
        let value: Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(
            value["profiles"]["teeforge"]["apps"],
            serde_json::json!(["com.work", "com.free"])
        );
    }
}
