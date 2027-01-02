//! Tricky Store / TEESimulator-RS 后端适配 [Tricky Store / TEESimulator-RS adapter]
//!
//! 两者共享同一数据目录与 `target.txt` / `keybox.xml` 契约，共用一个写入适配器，
//! 避免同一文件发生竞争写入。

use crate::backend::{
    BackendAdapter, BackendCapabilities, BackendDescriptor, BackendId, BackendStatus, BackupPolicy,
    WritePolicy, probe_regular_file,
};
use crate::config::Config;
use crate::error::{Result, TfError};
use crate::target::{PackageRecord, valid_package_name};
use std::collections::HashSet;

const TARGET_BEGIN: &str = "# BEGIN TeeForge-CD managed targets";
const TARGET_END: &str = "# END TeeForge-CD managed targets";

pub(crate) struct TrickyAdapter;

pub(crate) static ADAPTER: TrickyAdapter = TrickyAdapter;

static DESCRIPTOR: BackendDescriptor = BackendDescriptor {
    id: BackendId::TrickyStore,
    slug: "tricky",
    display_name: "Tricky Store / TEESimulator-RS",
    scope_file_label: "target.txt",
    capabilities: BackendCapabilities {
        target_scope: true,
        keybox: true,
    },
    scope_write_policy: WritePolicy::Standard,
    scope_backup_policy: BackupPolicy::DotBak,
    allow_create_scope_file: true,
};

impl BackendAdapter for TrickyAdapter {
    fn descriptor(&self) -> &'static BackendDescriptor {
        &DESCRIPTOR
    }

    fn probe_scope(&self, config: &Config) -> BackendStatus {
        let Some(parent) = config.target_txt.parent() else {
            return BackendStatus::NotInstalled;
        };
        if !parent.is_dir() {
            return BackendStatus::NotInstalled;
        }
        probe_regular_file(
            &config.target_txt,
            true,
            "target.txt 必须是普通文件，不能是符号链接或目录 [target.txt must be a regular file]",
        )
    }

    fn render_scope(&self, current: &str, packages: &[PackageRecord]) -> Result<String> {
        render_target_file(current, packages)
    }

    fn probe_keybox(&self, config: &Config) -> Option<BackendStatus> {
        let Some(parent) = config.target_txt.parent() else {
            return Some(BackendStatus::NotInstalled);
        };
        if !parent.is_dir() {
            return Some(BackendStatus::NotInstalled);
        }
        Some(probe_regular_file(
            &parent.join("keybox.xml"),
            true,
            "keybox.xml 必须是普通文件，不能是符号链接或目录 [keybox.xml must be a regular file]",
        ))
    }
}

fn package_line_name(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('[') {
        return None;
    }
    let name = trimmed
        .strip_suffix('!')
        .or_else(|| trimmed.strip_suffix('?'));
    let name = name.unwrap_or(trimmed).trim();
    valid_package_name(name).then_some(name)
}

pub(crate) fn render_target_file(text: &str, packages: &[PackageRecord]) -> Result<String> {
    let lines = text.lines().map(str::to_owned).collect::<Vec<_>>();
    let begin = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| (line.trim() == TARGET_BEGIN).then_some(index))
        .collect::<Vec<_>>();
    let end = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| (line.trim() == TARGET_END).then_some(index))
        .collect::<Vec<_>>();
    if begin.len() > 1 || end.len() > 1 || begin.len() != end.len() {
        return Err(TfError::new(
            "target.txt 管理区块标记不完整或重复 [target.txt managed markers are incomplete or duplicated]",
        ));
    }
    if let (Some(begin), Some(end)) = (begin.first(), end.first())
        && begin >= end
    {
        return Err(TfError::new(
            "target.txt 管理区块顺序无效 [target.txt managed marker order is invalid]",
        ));
    }

    let (outside, legacy_generated) = if let (Some(begin), Some(end)) = (begin.first(), end.first())
    {
        let before = &lines[..*begin];
        let mut after = &lines[*end + 1..];
        // 区块后的第一个空行是本工具生成的分隔符；只移除 TARGET_END 之后的首个空行，不误删头部用户空行。
        // Remove only our separator blank line immediately after TARGET_END, preserving leading user lines.
        if after.first().is_some_and(String::is_empty) {
            after = &after[1..];
        }
        let mut outside = Vec::with_capacity(before.len() + after.len());
        outside.extend(before.iter().cloned());
        outside.extend(after.iter().cloned());
        (outside, false)
    } else {
        let legacy_generated = lines.iter().all(|line| {
            let trimmed = line.trim();
            trimmed.is_empty() || package_line_name(trimmed) == Some(trimmed)
        });
        if legacy_generated {
            (Vec::new(), true)
        } else {
            (lines, false)
        }
    };

    // 受管区块之外的合法条目归用户所有；自动生成时不得重复或改变其模式。
    // Valid entries outside the managed block belong to the user and keep their modes.
    let user_packages = if legacy_generated {
        HashSet::new()
    } else {
        outside
            .iter()
            .filter_map(|line| package_line_name(line))
            .map(str::to_owned)
            .collect::<HashSet<_>>()
    };
    let managed = packages
        .iter()
        .filter(|package| !user_packages.contains(&package.name))
        .map(|package| package.name.as_str())
        .collect::<Vec<_>>();

    let mut rendered = Vec::with_capacity(managed.len() + outside.len() + 2);
    rendered.push(TARGET_BEGIN.to_owned());
    rendered.extend(managed.into_iter().map(str::to_owned));
    rendered.push(TARGET_END.to_owned());
    if !outside.is_empty() {
        rendered.push(String::new());
        rendered.extend(outside);
    }
    Ok(format!("{}\n", rendered.join("\n")))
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
    fn migrates_legacy_bare_target_file_to_managed_block() {
        let rendered = render_target_file("com.old\n", &packages(&["com.new"])).unwrap();
        assert_eq!(
            rendered,
            "# BEGIN TeeForge-CD managed targets\ncom.new\n# END TeeForge-CD managed targets\n"
        );
    }

    #[test]
    fn preserves_custom_target_content_and_modes() {
        let current = "# user config\ncom.keep!\n[custom.xml]\ncom.custom?\n";
        let rendered = render_target_file(current, &packages(&["com.keep", "com.new"])).unwrap();
        assert!(rendered.starts_with("# BEGIN TeeForge-CD managed targets\ncom.new\n"));
        assert!(rendered.contains("# user config\ncom.keep!\n[custom.xml]\ncom.custom?\n"));
        assert!(!rendered.contains("\ncom.keep\n"));
    }

    #[test]
    fn managed_block_rebuilds_and_removes_uninstalled_packages() {
        let current = "# BEGIN TeeForge-CD managed targets\ncom.old\n# END TeeForge-CD managed targets\n\ncom.user?\n";
        let rendered = render_target_file(current, &packages(&["com.new"])).unwrap();
        assert!(rendered.contains("com.new"));
        assert!(!rendered.contains("com.old"));
        assert!(rendered.contains("com.user?"));
    }

    #[test]
    fn rejects_ambiguous_target_markers() {
        assert!(
            render_target_file(
                "# BEGIN TeeForge-CD managed targets\ncom.a\n",
                &packages(&["com.a"])
            )
            .is_err()
        );
        assert!(
            render_target_file(
                "# END TeeForge-CD managed targets\n# BEGIN TeeForge-CD managed targets\n",
                &packages(&["com.a"])
            )
            .is_err()
        );
        assert!(
            render_target_file(
                "# BEGIN TeeForge-CD managed targets\n# END TeeForge-CD managed targets\n# BEGIN TeeForge-CD managed targets\n# END TeeForge-CD managed targets\n",
                &packages(&["com.a"])
            )
            .is_err()
        );
    }

    #[test]
    fn render_target_file_preserves_leading_user_lines_and_strips_separator_after_end() {
        let current = "\n# header comment\n# BEGIN TeeForge-CD managed targets\ncom.old\n# END TeeForge-CD managed targets\n\ncom.user?\n";
        let rendered = render_target_file(current, &packages(&["com.new"])).unwrap();
        assert_eq!(
            rendered,
            "# BEGIN TeeForge-CD managed targets\ncom.new\n# END TeeForge-CD managed targets\n\n\n# header comment\ncom.user?\n"
        );
        // 再次渲染必须幂等。
        assert_eq!(
            render_target_file(&rendered, &packages(&["com.new"])).unwrap(),
            rendered
        );
    }
}
