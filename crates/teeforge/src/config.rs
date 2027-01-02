use crate::atomic_file;
use crate::error::{Result, TfError};
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) const SYS_CONFIG: &str = "/data/adb/teeforge/sys.conf";
pub(crate) const USER_CONFIG: &str = "/data/adb/teeforge/config.conf";
pub(crate) const DEFAULT_RKP_SERVER: &str = "https://remoteprovisioning.googleapis.com/v1";

/// Keybox 来源 [Where the installed keybox comes from].
///
/// 由用户显式选择，不再隐式回退；`Remote` 是升级后的默认值，保持旧行为。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyboxSource {
    /// 远程公共密钥池 [Shared keybox pool from the CDN]
    Remote,
    /// 本机 RKP 产物 [Artifacts produced by this device]
    Rkp,
}

impl KeyboxSource {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "remote" => Some(Self::Remote),
            "rkp" | "device" | "local" => Some(Self::Rkp),
            _ => None,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Remote => "remote",
            Self::Rkp => "rkp",
        }
    }
}

/// 目标作用域模式 [How the target list is produced].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TargetMode {
    /// 每次扫描全部已安装用户应用 [Every installed user app]
    Auto,
    /// 只使用 `target-selection.json` 中的集合 [Only the saved selection]
    Manual,
}

impl TargetMode {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "manual" => Some(Self::Manual),
            _ => None,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Manual => "manual",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Config {
    pub(crate) target_txt: PathBuf,
    pub(crate) teesim_config: PathBuf,
    pub(crate) omk_enabled: bool,
    pub(crate) omk_injector_config: PathBuf,
    pub(crate) keybox_dir: PathBuf,
    pub(crate) rkp_dir: PathBuf,
    pub(crate) keybox_source: KeyboxSource,
    pub(crate) keybox_remote_slot: u8,
    pub(crate) target_mode: TargetMode,
    pub(crate) target_selection: PathBuf,
    pub(crate) rkp_server: String,
    pub(crate) rkp_ta_variant: Option<String>,
    pub(crate) log_dir: PathBuf,
    pub(crate) root_method: String,
    pub(crate) root_version: String,
    pub(crate) debug: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            target_txt: "/data/adb/tricky_store/target.txt".into(),
            teesim_config: "/data/adb/teesim/config.json".into(),
            omk_enabled: false,
            omk_injector_config: "/data/misc/keystore/omk/injector.toml".into(),
            keybox_dir: "/data/adb/teeforge/keybox".into(),
            rkp_dir: "/data/adb/teeforge/RKP".into(),
            keybox_source: KeyboxSource::Remote,
            keybox_remote_slot: 1,
            target_mode: TargetMode::Auto,
            target_selection: "/data/adb/teeforge/target-selection.json".into(),
            rkp_server: DEFAULT_RKP_SERVER.into(),
            rkp_ta_variant: None,
            log_dir: "/data/adb/teeforge/logs".into(),
            root_method: "Unknown".into(),
            root_version: "unknown".into(),
            debug: false,
        }
    }
}

fn parse_bool(value: &str) -> bool {
    value.trim().parse::<i32>().unwrap_or(0) != 0
}

impl Config {
    /// 跨进程写操作锁路径（默认 `/data/adb/teeforge/.lock`）。
    /// Cross-process write lock path (defaults to `/data/adb/teeforge/.lock`).
    pub(crate) fn lock_path(&self) -> PathBuf {
        self.keybox_dir
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map_or_else(|| self.keybox_dir.join(".lock"), |p| p.join(".lock"))
    }

    pub(crate) fn load(user_path: &Path) -> Self {
        let mut config = Self::default();
        // 生产二进制不回退读取当前工作目录的 ./sys.conf 或 ./config.conf，避免 root 进程被 CWD 劫持。
        // Never fall back to CWD ./sys.conf or ./config.conf in production to avoid root CWD hijacking.
        let sys_path = Path::new(SYS_CONFIG);
        if sys_path.is_file() {
            config.apply_file(sys_path);
        }
        if user_path.is_file() {
            config.apply_file(user_path);
        }
        config
    }

    fn apply_file(&mut self, path: &Path) {
        let Ok(data) = fs::read_to_string(path) else {
            return;
        };
        for raw in data.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            self.apply(key.trim(), value.trim());
        }
    }

    fn apply(&mut self, key: &str, value: &str) {
        match key {
            "target_txt" => self.target_txt = value.into(),
            "teesim_config" => self.teesim_config = value.into(),
            "omk_enabled" => self.omk_enabled = parse_bool(value),
            "omk_injector_config" => self.omk_injector_config = value.into(),
            "keybox_dir" => self.keybox_dir = value.into(),
            "rkp_dir" => self.rkp_dir = value.into(),
            "keybox_source" => {
                if let Some(source) = KeyboxSource::parse(value) {
                    self.keybox_source = source;
                }
            }
            "keybox_remote_slot" => {
                if let Ok(slot @ 1..=3) = value.parse::<u8>() {
                    self.keybox_remote_slot = slot;
                }
            }
            // 已废弃或已移除的旧键：保留静默忽略，避免升级后的用户配置报错。
            // Deprecated/removed legacy keys: ignored silently so upgraded user configs stay valid.
            "packages_xml" | "sources_conf" | "rkp_mode" | "update_base" | "update_dir"
            | "update_channel" => {}
            "target_mode" => {
                if let Some(mode) = TargetMode::parse(value) {
                    self.target_mode = mode;
                }
            }
            "target_selection" => self.target_selection = value.into(),
            "rkp_server" => {
                let server = value.trim();
                if !server.is_empty() {
                    self.rkp_server = server.into();
                }
            }
            "rkp_ta_variant" => {
                let trimmed = value.trim();
                if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
                    self.rkp_ta_variant = None;
                } else {
                    self.rkp_ta_variant = Some(trimmed.to_owned());
                }
            }
            "log_dir" => self.log_dir = value.into(),
            "root_method" => self.root_method = value.into(),
            "root_version" => self.root_version = value.into(),
            "debug" => self.debug = parse_bool(value),
            _ => {}
        }
    }
}

/// 读取并更新 `.conf` 文件中的一个或多个键值（返回待写入字节，不直接落盘）。
///
/// - 仅在 `NotFound` 时按空文件处理；其他 I/O 或 UTF-8 读取失败直接返回错误，避免清空原配置。
/// - 按 `key.trim()` 匹配并去重，与 `apply_file` 解析规则一致。
pub(crate) fn render_updated_keys(path: &Path, updates: &[(&str, &str)]) -> Result<Vec<u8>> {
    for (key, value) in updates {
        if key.is_empty()
            || key.trim() != *key
            || key.contains(['=', '\n', '\r'])
            || value.contains(['\n', '\r'])
        {
            return Err(TfError::new(
                "配置键值包含非法字符 [Configuration key/value contains invalid characters]",
            ));
        }
    }
    let current = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(TfError::from(error).context(path.display())),
    };
    let mut seen = vec![false; updates.len()];
    let mut lines = Vec::new();
    for line in current.lines() {
        let trimmed = line.trim_start();
        if !trimmed.starts_with('#')
            && let Some((found, _)) = line.split_once('=')
            && let Some(index) = updates.iter().position(|(key, _)| *key == found.trim())
        {
            if !seen[index] {
                let (key, value) = updates[index];
                lines.push(format!("{key}={value}"));
                seen[index] = true;
            }
            continue;
        }
        lines.push(line.to_owned());
    }
    for ((key, value), replaced) in updates.iter().zip(seen) {
        if !replaced {
            lines.push(format!("{key}={value}"));
        }
    }
    Ok(format!("{}\n", lines.join("\n")).into_bytes())
}

pub(crate) fn update_key(path: &Path, key: &str, value: &str) -> Result<()> {
    let bytes = render_updated_keys(path, &[(key, value)])?;
    atomic_file::write(path, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn later_values_override_defaults() {
        let mut config = Config::default();
        config.apply("debug", "1");
        config.apply("prop_tool", "rs");
        config.apply("target_txt", "/tmp/target");
        assert!(config.debug);
        assert_eq!(config.target_txt, PathBuf::from("/tmp/target"));
        assert_eq!(
            config.teesim_config,
            PathBuf::from("/data/adb/teesim/config.json")
        );
    }

    #[test]
    fn invalid_boolean_is_off() {
        let mut config = Config::default();
        config.apply("debug", "invalid");
        assert!(!config.debug);
    }

    #[test]
    fn omk_defaults_and_user_overrides_ignore_legacy_rs_keys() {
        let mut config = Config::default();
        assert!(!config.omk_enabled);
        let original = config.clone();
        config.apply("prop_tool", "rs");
        config.apply("blhide_compact", "1");
        assert_eq!(config, original);
        config.apply("omk_enabled", "1");
        config.apply("omk_injector_config", "/tmp/omk/injector.toml");
        assert!(config.omk_enabled);
        assert_eq!(
            config.omk_injector_config,
            PathBuf::from("/tmp/omk/injector.toml")
        );
        config.apply("omk_enabled", "0");
        assert!(!config.omk_enabled);
    }

    #[test]
    fn keybox_source_defaults_to_remote_and_accepts_overrides() {
        let mut config = Config::default();
        assert_eq!(config.keybox_source, KeyboxSource::Remote);
        assert_eq!(config.keybox_remote_slot, 1);
        config.apply("keybox_remote_slot", "3");
        assert_eq!(config.keybox_remote_slot, 3);
        for invalid in ["0", "4", "-1", "bad"] {
            config.apply("keybox_remote_slot", invalid);
            assert_eq!(config.keybox_remote_slot, 3);
        }

        config.apply("keybox_source", "rkp");
        assert_eq!(config.keybox_source, KeyboxSource::Rkp);
        assert_eq!(config.keybox_remote_slot, 3);
        config.apply("keybox_source", "remote");
        assert_eq!(config.keybox_source, KeyboxSource::Remote);
        config.apply("keybox_source", "nonsense");
        assert_eq!(
            config.keybox_source,
            KeyboxSource::Remote,
            "unknown values stay safe"
        );
    }

    #[test]
    fn legacy_rkp_mode_is_ignored_without_error() {
        let mut config = Config::default();
        config.apply("rkp_mode", "device");
        assert_eq!(config.keybox_source, KeyboxSource::Remote);
    }

    #[test]
    fn target_mode_and_rkp_settings_are_validated() {
        let mut config = Config::default();
        assert_eq!(config.target_mode, TargetMode::Auto);

        config.apply("target_mode", "manual");
        assert_eq!(config.target_mode, TargetMode::Manual);
        config.apply("target_mode", "bogus");
        assert_eq!(config.target_mode, TargetMode::Manual);

        // 旧自更新键保持静默忽略。
        config.apply("update_channel", "dev");
        config.apply("update_base", "https://example.test/update/");
        config.apply("update_dir", "/tmp/update");

        config.apply("rkp_server", "  ");
        assert_eq!(config.rkp_server, DEFAULT_RKP_SERVER);
    }

    #[test]
    fn update_key_trims_whitespace_deduplicates_and_rejects_read_errors() {
        let dir =
            std::env::temp_dir().join(format!("teeforge-config-update-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.conf");
        fs::write(
            &file,
            "# target_mode=auto\ntarget_mode = auto\ntarget_mode=manual\ndebug=1\n",
        )
        .unwrap();
        update_key(&file, "target_mode", "manual").unwrap();
        let text = fs::read_to_string(&file).unwrap();
        assert_eq!(text, "# target_mode=auto\ntarget_mode=manual\ndebug=1\n");

        // 非 UTF-8 文件不得被静默清空。
        let invalid = dir.join("invalid.conf");
        fs::write(&invalid, [0xff_u8, 0xfe, 0x00]).unwrap();
        assert!(update_key(&invalid, "debug", "1").is_err());
        assert_eq!(fs::read(&invalid).unwrap(), [0xff_u8, 0xfe, 0x00]);

        // 目录路径读取失败也不得被当作空文件处理。
        assert!(update_key(&dir, "debug", "1").is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_does_not_fall_back_to_cwd_files() {
        let missing = std::env::temp_dir().join(format!(
            "teeforge-missing-config-{}.conf",
            std::process::id()
        ));
        let _ = fs::remove_file(&missing);
        let config = Config::load(&missing);
        assert_eq!(config, Config::default());
    }

    #[test]
    fn user_fixture_overrides_system_fixture() {
        let mut config = Config::default();
        for (key, value) in include_str!("../../../tests/fixtures/sys.conf")
            .lines()
            .filter_map(|line| line.split_once('='))
        {
            config.apply(key, value);
        }
        for (key, value) in include_str!("../../../tests/fixtures/config.conf")
            .lines()
            .filter_map(|line| line.split_once('='))
        {
            config.apply(key, value);
        }
        assert_eq!(config.root_method, "KernelSU");
        assert!(config.debug);
    }
}
