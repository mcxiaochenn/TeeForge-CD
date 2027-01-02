use std::fmt::{self, Display, Formatter};

/// 统一错误类型。
///
/// `stage` / `code` / `hint` / `raw` 只在需要结构化输出时填充；
/// 文本模式下 `Display` 的行为保持不变，因此既有调用点无需改动。
/// Structured fields are optional so existing `Display`-only call sites keep working.
#[derive(Debug)]
pub struct TfError {
    message: String,
    stage: Option<&'static str>,
    code: Option<String>,
    hint: Option<String>,
    raw: Option<serde_json::Value>,
}

impl TfError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            stage: None,
            code: None,
            hint: None,
            raw: None,
        }
    }

    pub(crate) fn context(mut self, context: impl Display) -> Self {
        self.message = format!("{context}: {}", self.message);
        self
    }

    /// 带阶段与错误码的错误；`code` 保持原始值（如 TA 状态码 `-18`）。
    pub(crate) fn staged(
        stage: &'static str,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            message: message.into(),
            stage: Some(stage),
            code: Some(code.into()),
            hint: None,
            raw: None,
        }
    }

    /// 从跨进程回执还原结构化错误。
    ///
    /// `stage` 在 JSON 里是字符串，只能映射回已知阶段；未知阶段按无阶段处理，
    /// 避免为了传递一个标签而泄漏内存或放宽类型。
    /// Restores a structured error from a worker reply; unknown stages degrade to `None`.
    #[cfg(any(not(target_os = "android"), target_arch = "aarch64"))]
    pub(crate) fn from_parts(
        stage: Option<&str>,
        code: Option<String>,
        message: impl Into<String>,
        hint: Option<String>,
        raw: Option<serde_json::Value>,
    ) -> Self {
        Self {
            message: message.into(),
            stage: stage.and_then(known_stage),
            code,
            hint,
            raw,
        }
    }

    /// 附加 i18n 提示键，供 WebUI 直接查表。
    pub(crate) fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// 附加原始诊断数据（状态码、长度、hex 片段等）。
    pub(crate) fn with_raw(mut self, raw: serde_json::Value) -> Self {
        self.raw = Some(raw);
        self
    }

    pub(crate) fn stage(&self) -> Option<&'static str> {
        self.stage
    }

    pub(crate) fn code(&self) -> Option<&str> {
        self.code.as_deref()
    }

    pub(crate) fn hint(&self) -> Option<&str> {
        self.hint.as_deref()
    }

    pub(crate) fn raw(&self) -> Option<&serde_json::Value> {
        self.raw.as_ref()
    }

    pub(crate) fn message(&self) -> &str {
        &self.message
    }
}

impl Display for TfError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TfError {}

impl From<std::io::Error> for TfError {
    fn from(value: std::io::Error) -> Self {
        Self::new(value.to_string())
    }
}

pub type Result<T> = std::result::Result<T, TfError>;

/// 已知错误阶段。只用于把回执里的字符串映射回 `&'static str`。
#[cfg(any(not(target_os = "android"), target_arch = "aarch64"))]
const STAGES: [&str; 8] = [
    "prerequisite",
    "transport",
    "frame",
    "ta",
    "server",
    "keybox",
    "target",
    "cli",
];

#[cfg(any(not(target_os = "android"), target_arch = "aarch64"))]
fn known_stage(value: &str) -> Option<&'static str> {
    STAGES.iter().copied().find(|stage| *stage == value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::path::{Path, PathBuf};

    fn collect_files(dir: &Path, exts: &[&str], out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_files(&path, exts, out);
            } else if path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| exts.contains(&e))
            {
                out.push(path);
            }
        }
    }

    fn placeholders(text: &str) -> BTreeSet<String> {
        let mut set = BTreeSet::new();
        let mut rest = text;
        while let Some(start) = rest.find('{') {
            rest = &rest[start + 1..];
            if let Some(end) = rest.find('}') {
                let name = &rest[..end];
                if !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    set.insert(name.to_owned());
                }
                rest = &rest[end + 1..];
            } else {
                break;
            }
        }
        set
    }

    #[test]
    fn from_parts_maps_known_stages_and_drops_unknown_stages() {
        let known = TfError::from_parts(
            Some("ta"),
            Some("-18".into()),
            "msg",
            Some("rkp.ta.status".into()),
            Some(json!({"k": 1})),
        );
        assert_eq!(known.stage(), Some("ta"));
        assert_eq!(known.code(), Some("-18"));
        assert_eq!(known.hint(), Some("rkp.ta.status"));
        assert!(known.raw().is_some());

        let unknown = TfError::from_parts(Some("bogus"), None, "msg", None, None);
        assert_eq!(unknown.stage(), None);
    }

    #[test]
    fn rust_hints_and_three_locale_i18n_dictionaries_stay_aligned_with_zero_dead_keys() {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");
        let i18n_dir = workspace.join("webroot/public/i18n");
        let mut dicts: BTreeMap<&str, BTreeMap<String, String>> = BTreeMap::new();
        for lang in ["zh", "en", "ja"] {
            let text = fs::read_to_string(i18n_dir.join(format!("{lang}.json")))
                .unwrap_or_else(|e| panic!("read {lang}.json: {e}"));
            let value: Value =
                serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {lang}.json: {e}"));
            let map = value
                .as_object()
                .expect("i18n root must be object")
                .iter()
                .map(|(k, v)| (k.clone(), v.as_str().expect("i18n value string").to_owned()))
                .collect::<BTreeMap<_, _>>();
            dicts.insert(lang, map);
        }

        // 1. 三语键集合与占位符完全一致。
        let zh_keys: BTreeSet<&String> = dicts["zh"].keys().collect();
        for lang in ["en", "ja"] {
            let keys: BTreeSet<&String> = dicts[lang].keys().collect();
            assert_eq!(zh_keys, keys, "key mismatch between zh and {lang}");
            for (k, zh_val) in &dicts["zh"] {
                assert_eq!(
                    placeholders(zh_val),
                    placeholders(&dicts[lang][k]),
                    "placeholder mismatch for key {k} in {lang}"
                );
            }
        }

        // 2. 所有 Rust 静态 with_hint 键必须存在于三语字典。
        let mut rust_files = Vec::new();
        collect_files(
            &workspace.join("crates/teeforge/src"),
            &["rs"],
            &mut rust_files,
        );
        let mut rust_corpus = String::new();
        let needle = ".with_hint(\"";
        for file in &rust_files {
            if file.file_name().and_then(|n| n.to_str()) == Some("error.rs") {
                continue;
            }
            let content = fs::read_to_string(file).unwrap();
            let mut scan = content.as_str();
            while let Some(pos) = scan.find(needle) {
                scan = &scan[pos + needle.len()..];
                if let Some(end) = scan.find('"') {
                    let hint_key = &scan[..end];
                    assert!(
                        dicts["zh"].contains_key(hint_key),
                        "Rust with_hint({hint_key:?}) missing from i18n dictionaries ({})",
                        file.display()
                    );
                }
            }
            rust_corpus.push_str(&content);
        }

        // 3. 检查零死键：每个字典键必须在 webroot/src 或 Rust hint / 动态表（rkp.code.* / rkp.blocker.*）中被引用。
        let mut web_files = Vec::new();
        collect_files(
            &workspace.join("webroot/src"),
            &["ts", "vue"],
            &mut web_files,
        );
        let mut web_corpus = String::new();
        for file in &web_files {
            web_corpus.push_str(&fs::read_to_string(file).unwrap());
        }
        let mut dead_keys = Vec::new();
        for key in dicts["zh"].keys() {
            let is_dynamic_rkp = key.starts_with("rkp.code.") || key.starts_with("rkp.blocker.");
            let referenced_web = web_corpus.contains(&format!("'{key}'"))
                || web_corpus.contains(&format!("\"{key}\""));
            let referenced_rust = rust_corpus.contains(&format!("\"{key}\""));
            if !is_dynamic_rkp && !referenced_web && !referenced_rust {
                dead_keys.push(key.as_str());
            }
        }
        assert!(
            dead_keys.is_empty(),
            "Found unused i18n keys: {dead_keys:?}"
        );
    }
}
