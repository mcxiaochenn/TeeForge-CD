//! 设备端 RKP 签发 [Device-backed RKP issuance]
//!
//! 来源与许可 [Origin and license]
//! 本模块移植并适配自 Duck-ToolBox 的 Device RKP Issuer：
//! Ported and adapted from Duck-ToolBox's Device RKP Issuer:
//!   https://github.com/eltavine/Duck-ToolBox
//!   参考修订 Revision: fb6b1e427f2773ac6139d2eba27068fbdfd089de
//!   Copyright (c) 2026 Eltavine, MIT License（见 module/licenses/duck-toolbox.txt）
//!
//! 相对上游的裁剪 [Deviations from upstream]
//! - 仅保留 V2（`CSR_V2` / 0x3122）设备路径，不包含 V1 AIDL、原生 V1 与离线工作台。
//!   V2 only; the V1 AIDL bridge, native V1 and the offline workbench are not included.
//! - HTTP 改用设备上的 `curl` / `wget`，不引入 reqwest 与异步运行时。
//!   HTTP uses the device's `curl` / `wget`; no reqwest and no async runtime.
//! - 本地只校验 CSR 结构与 challenge/keysToSign 绑定；DICE/COSE 密码学校验由 Google
//!   RKP 服务端完成，非法 CSR 不会签发证书。
//!   Only structure and binding are checked locally; Google performs the
//!   cryptographic validation and never signs an invalid CSR.
//! - 非 arm64 Android 目标裁剪 `p256`/`ciborium` 及签发实现，仅保留只读诊断与产物管理。
//!   Non-arm64 Android targets omit `p256`/`ciborium` and issuance code, keeping diagnosis & artifact ops.
//!
//! 职责边界 [Boundary]
//! 本模块只负责"产出产物"（写入 `RKP/`），不负责安装到 Tricky Store 等后端；
//! 安装由 `keybox` 模块按 `--source rkp` 完成。两者解耦，互不回退。
//! This module only produces artifacts; installation lives in `keybox`.

use crate::config::Config;
use crate::error::{Result, TfError};
use crate::lock;
use crate::logging::{self, Level};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use x509_cert::Certificate;
use x509_cert::der::Decode;

#[cfg(any(not(target_os = "android"), target_arch = "aarch64"))]
mod elf;
#[cfg(any(not(target_os = "android"), target_arch = "aarch64"))]
mod explain;
#[cfg(any(not(target_os = "android"), target_arch = "aarch64"))]
mod keybox;
#[cfg(any(not(target_os = "android"), target_arch = "aarch64"))]
mod protocol;
#[cfg(any(not(target_os = "android"), target_arch = "aarch64"))]
mod server;
mod soc;
#[cfg(any(not(target_os = "android"), target_arch = "aarch64"))]
mod ta;
#[cfg(any(not(target_os = "android"), target_arch = "aarch64"))]
mod worker;

const VENDOR_LIBRARY: &str = "/vendor/lib64/libkeymasterdeviceutils.so";
const SMCINVOKE: &str = "/dev/smcinvoke";
/// 服务端证书链的拼接上限 [Upper bound for the concatenated server chain].
#[cfg(any(not(target_os = "android"), target_arch = "aarch64"))]
pub(crate) const MAX_CHAIN_BYTES: usize = 0x4000;

/// 支持的 TA 变体名列表（与 `ta::PROBES` 顺序一致，供全 ABI CLI 参数校验）。
/// Supported TA variant names (mirrors `ta::PROBES` for cross-ABI CLI validation).
pub(crate) const VARIANT_NAMES: &[&str] = &[
    "baseline",
    "zero-buffer",
    "capacity-header",
    "small-buffer",
    "level-0",
    "length-prefix",
    "object-0x80",
    "object-0x100",
];

pub(crate) fn is_known_variant(name: &str) -> bool {
    name.eq_ignore_ascii_case("auto")
        || VARIANT_NAMES
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(name.trim()))
}

/// 落盘后的产物路径与元数据快照。
pub(crate) struct SavedArtifacts {
    pub(crate) keybox: PathBuf,
    pub(crate) chain: PathBuf,
    pub(crate) meta: PathBuf,
    pub(crate) meta_value: Value,
}

pub(crate) struct Diagnosis {
    pub(crate) arm64_android: bool,
    pub(crate) library_present: bool,
    pub(crate) device_present: bool,
    pub(crate) fingerprint: String,
    pub(crate) manufacturer: String,
    pub(crate) soc_model: String,
    pub(crate) detection: soc::Detection,
    pub(crate) blockers: Vec<(&'static str, String)>,
}

/// 证书有效期摘要（Unix 秒时间戳与是否过期）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CertValidity {
    not_before: u64,
    not_after: u64,
    expired: bool,
}

impl CertValidity {
    fn from_bounds(not_before: u64, not_after: u64, current: u64) -> Self {
        Self {
            not_before,
            not_after,
            expired: not_after > 0 && current > not_after,
        }
    }

    fn to_json(self) -> Value {
        json!({
            "not_before": self.not_before,
            "not_after": self.not_after,
            "expired": self.expired,
        })
    }
}

/// 从 `cert-chain.pem` 解析叶子生效时间与全链最早过期时间（兼容旧版未落盘有效期的产物）。
/// Parse leaf `not_before` and chain earliest `not_after` from `cert-chain.pem` (supports legacy artifacts).
fn read_chain_validity(path: &Path) -> Option<(u64, u64)> {
    let text = fs::read_to_string(path).ok()?;
    let begin = "-----BEGIN CERTIFICATE-----";
    let end = "-----END CERTIFICATE-----";
    let mut rest = text.as_str();
    let mut leaf_not_before = None;
    let mut min_not_after = None::<u64>;
    while let Some(start) = rest.find(begin) {
        let after_begin = &rest[start + begin.len()..];
        let stop = after_begin.find(end)?;
        let body: String = after_begin[..stop]
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        let der = STANDARD.decode(body).ok()?;
        let cert = Certificate::from_der(&der).ok()?;
        let nb = cert
            .tbs_certificate
            .validity
            .not_before
            .to_unix_duration()
            .as_secs();
        let na = cert
            .tbs_certificate
            .validity
            .not_after
            .to_unix_duration()
            .as_secs();
        if leaf_not_before.is_none() {
            leaf_not_before = Some(nb);
        }
        min_not_after = Some(min_not_after.map_or(na, |cur| cur.min(na)));
        rest = &after_begin[stop + end.len()..];
    }
    Some((leaf_not_before?, min_not_after?))
}

fn artifact_validity(config: &Config, meta: &Value) -> Option<CertValidity> {
    let from_meta = meta
        .get("not_before")
        .and_then(Value::as_u64)
        .zip(meta.get("not_after").and_then(Value::as_u64));
    let (not_before, not_after) =
        from_meta.or_else(|| read_chain_validity(&config.rkp_dir.join("cert-chain.pem")))?;
    Some(CertValidity::from_bounds(not_before, not_after, now()))
}

fn enriched_meta(config: &Config) -> (Value, Option<CertValidity>) {
    let mut meta = read_meta(config);
    let validity = artifact_validity(config, &meta);
    if let (Some(obj), Some(v)) = (meta.as_object_mut(), validity) {
        obj.entry("not_before".to_owned())
            .or_insert_with(|| json!(v.not_before));
        obj.entry("not_after".to_owned())
            .or_insert_with(|| json!(v.not_after));
        obj.insert("expired".to_owned(), json!(v.expired));
    }
    (meta, validity)
}

#[cfg(any(not(target_os = "android"), target_arch = "aarch64"))]
mod full {
    use super::*;
    use p256::SecretKey;
    use sha2::{Digest, Sha256};
    use std::io::Read;
    use std::time::{Duration, Instant};

    const STALE_TMP_AGE: Duration = Duration::from_secs(3600);

    /// 一次签发的结果，足以落盘与展示。
    pub(super) struct Issued {
        pub(super) keybox_xml: String,
        pub(super) chain_pem: String,
        pub(super) device_id: String,
        pub(super) certificates: usize,
        pub(super) not_before: u64,
        pub(super) not_after: u64,
        pub(super) fingerprint: String,
        pub(super) duration_ms: u128,
        /// 命中的响应帧布局，写入 `meta.json` 便于回溯固件差异。
        pub(super) frame_layout: &'static str,
        /// 实际使用的 TA 调用变体名称。
        pub(super) ta_variant: &'static str,
    }

    fn sign_with_fallback(
        config: &Config,
        tmp: &Path,
        request: &[u8],
    ) -> Result<(ta::RawFrame, &'static str)> {
        if let Some(configured) = config.rkp_ta_variant.as_deref() {
            let (index, label, _) = ta::find_variant(configured).ok_or_else(|| {
                TfError::staged(
                    "cli",
                    "rkp_variant",
                    format!("未知 RKP TA 变体 [Unknown RKP TA variant]: {configured}"),
                )
            })?;
            logging::log(
                Level::Info,
                format!("使用指定 TA 变体 [Using configured TA variant]: {label}"),
            );
            let frame = worker::sign_with_variant(tmp, request, Some(index))?;
            return Ok((frame, label));
        }

        match worker::sign_with_variant(tmp, request, Some(0)) {
            Ok(frame) => Ok((frame, "baseline")),
            Err(error) if error.stage() == Some("frame") && error.code() == Some("abi") => {
                logging::log(
                    Level::Warn,
                    "baseline 变体未收到 TA 响应数据，自动回退尝试 zero-buffer 变体 [TA wrote nothing for baseline; retrying with zero-buffer]",
                );
                let frame = worker::sign_with_variant(tmp, request, Some(1))?;
                Ok((frame, "zero-buffer"))
            }
            Err(error) => Err(error),
        }
    }

    /// 执行一次完整签发：前置检查 → 生成密钥 → 取 challenge → 调 TA → 取证书 → 生成 XML。
    pub(super) fn issue(config: &Config) -> Result<Issued> {
        let started = Instant::now();
        let diagnosis = diagnose();
        if let Some((id, detail)) = diagnosis.blockers.first() {
            return Err(blocker_error(id, detail));
        }
        logging::log(
            Level::Info,
            format!(
                "设备端 RKP 签发 [Device RKP issuance]: {}",
                if diagnosis.manufacturer.is_empty() {
                    "Qualcomm"
                } else {
                    &diagnosis.manufacturer
                }
            ),
        );

        let key = generate_key()?;
        let tmp = work_dir(config);
        cleanup_stale_tmp_dirs(&tmp);
        let challenge = server::fetch_challenge(&config.rkp_server, &diagnosis.fingerprint, &tmp)?;
        logging::log(
            Level::Debug,
            format!("RKP challenge: {} 字节 [bytes]", challenge.len()),
        );

        let cose_key = protocol::cose_key(&key.public_key())?;
        let request = protocol::build_request(&challenge, &cose_key)?;
        let (frame, ta_variant) = sign_with_fallback(config, &tmp, &request)?;
        // 帧只在这里解一次。worker 返回原始缓冲区，布局由业务结构判定。
        // The frame is decoded exactly once here; the worker returns raw bytes.
        let (layout, csr) = protocol::decode_frame(&frame.bytes, protocol::unwrap_csr)?;
        logging::log(
            Level::Debug,
            format!(
                "TA 帧布局 [frame layout]: {} (variant={ta_variant})",
                layout.label()
            ),
        );
        let info = protocol::validate_csr(&csr, &challenge, &cose_key)?;
        logging::log(
            Level::Debug,
            format!(
                "CSR 校验通过 [CSR verified]: DICE={} version={}",
                info.dice_entries, info.version
            ),
        );

        let chain = server::sign_certificates(&config.rkp_server, &csr, &challenge, &tmp)?;
        let built = keybox::build_full(&key, &chain)?;
        let current = now();
        if current > 1_700_000_000 && built.not_after > 0 && built.not_after < current {
            logging::log(
                Level::Warn,
                format!(
                    "签发的 RKP 证书已过期（not_after={}）[Issued RKP certificate appears expired]",
                    logging::format_date(built.not_after)
                ),
            );
        }
        Ok(Issued {
            keybox_xml: built.xml,
            chain_pem: built.chain_pem,
            device_id: built.device_id,
            certificates: built.certificates,
            not_before: built.not_before,
            not_after: built.not_after,
            fingerprint: diagnosis.fingerprint,
            duration_ms: started.elapsed().as_millis(),
            frame_layout: layout.label(),
            ta_variant,
        })
    }

    pub(super) fn probe(config: &Config) -> Result<Value> {
        let diagnosis = diagnose();
        if let Some((id, detail)) = diagnosis.blockers.first() {
            return Err(blocker_error(id, detail));
        }
        let key = generate_key()?;
        let tmp = work_dir(config);
        cleanup_stale_tmp_dirs(&tmp);
        let challenge = server::fetch_challenge(&config.rkp_server, &diagnosis.fingerprint, &tmp)?;
        let cose_key = protocol::cose_key(&key.public_key())?;
        let request = protocol::build_request(&challenge, &cose_key)?;
        logging::log(
            Level::Info,
            format!(
                "开始探测 TA 响应，共 {} 个变体 [probing TA response with {} variants]",
                ta::PROBES.len(),
                ta::PROBES.len()
            ),
        );
        let variants = worker::probe_all(&tmp, &request)?;
        // 单次读取并解析厂商库符号表，避免重复读取整个 .so。
        // Read and parse the vendor library once instead of scanning it twice.
        let library_symbols =
            elf::function_symbols_any(VENDOR_LIBRARY, &["KeymasterUtils", "send_cmd"])
                .unwrap_or_else(|error| {
                    logging::log(
                        Level::Warn,
                        format!("读取库符号失败 [symbols unavailable]: {error}"),
                    );
                    Vec::new()
                });
        Ok(json!({
            "soc": diagnosis.soc_model,
            "fingerprint": diagnosis.fingerprint,
            "challenge_bytes": challenge.len(),
            "request_bytes": request.len(),
            "library_symbols": library_symbols,
            "variants": variants,
        }))
    }

    pub(super) fn issue_and_save(config: &Config) -> Result<SavedArtifacts> {
        issue_and_save_with(config, issue)
    }

    pub(super) fn issue_and_save_with(
        config: &Config,
        produce: impl FnOnce(&Config) -> Result<Issued>,
    ) -> Result<SavedArtifacts> {
        // 联网与 TA 签发均在锁外执行；仅产物落盘时加锁，避免弱网长时间占锁阻塞其他写操作。
        // Perform network and TA issuance outside the lock; hold the lock only while committing artifacts.
        let issued = produce(config)?;
        let _guard = lock::acquire(&config.lock_path(), lock::DEFAULT_TIMEOUT)?;
        save(config, &issued)
    }

    pub(super) fn save(config: &Config, issued: &Issued) -> Result<SavedArtifacts> {
        create_private_dir(&config.rkp_dir)?;
        let keybox = config.rkp_dir.join("keybox.xml");
        let chain = config.rkp_dir.join("cert-chain.pem");
        let meta = config.rkp_dir.join("meta.json");

        let created_at = now();
        let meta_value = json!({
            "version": 1,
            "created_at": created_at,
            "not_before": issued.not_before,
            "not_after": issued.not_after,
            "expired": issued.not_after > 0 && created_at > issued.not_after,
            "fingerprint": issued.fingerprint,
            "device_id": issued.device_id,
            "certificates": issued.certificates,
            "protocol": "csr_v2",
            "frame_layout": issued.frame_layout,
            "ta_variant": issued.ta_variant,
            "duration_ms": issued.duration_ms,
            "ta_status": 0,
            "tool_version": crate::VERSION,
            "sha256": hex_sha256(issued.keybox_xml.as_bytes()),
        });
        let meta_text = format!(
            "{}\n",
            serde_json::to_string_pretty(&meta_value).unwrap_or_default()
        );

        // 三个文件都是私钥材料，统一 0600 + 原子替换；任一步失败回滚本轮已写文件，避免产物与元数据失配。
        // All three files hold private material: 0600 + atomic replace with rollback on partial failure.
        let files = [
            (&keybox, issued.keybox_xml.as_bytes()),
            (&chain, issued.chain_pem.as_bytes()),
            (&meta, meta_text.as_bytes()),
        ];
        let mut snapshots: Vec<(&PathBuf, Option<Vec<u8>>)> = Vec::with_capacity(files.len());
        for (path, _) in &files {
            let existing = match fs::read(path) {
                Ok(bytes) => Some(bytes),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => {
                    return Err(TfError::staged(
                        "keybox",
                        "save_failed",
                        format!(
                            "读取现有 RKP 产物失败 [cannot read existing RKP artifact]: {error}"
                        ),
                    )
                    .with_raw(json!({ "path": path.display().to_string() })));
                }
            };
            snapshots.push((path, existing));
        }
        for (index, (path, bytes)) in files.iter().enumerate() {
            if let Err(error) = crate::atomic_file::write_private(path, bytes) {
                for (prev_path, prev_bytes) in snapshots[..index].iter().rev() {
                    match prev_bytes {
                        Some(old) => {
                            let _ = crate::atomic_file::write_private(prev_path, old);
                        }
                        None => {
                            let _ = fs::remove_file(prev_path);
                        }
                    }
                }
                return Err(TfError::staged(
                    "keybox",
                    "save_failed",
                    format!("写入 RKP 产物失败 [cannot write RKP artifact]: {error}"),
                )
                .with_raw(json!({ "path": path.display().to_string() })));
            }
        }
        let expiry = if issued.not_after > 0 {
            format!(
                "，有效期至 {} [valid until {}]",
                logging::format_date(issued.not_after),
                logging::format_date(issued.not_after)
            )
        } else {
            String::new()
        };
        logging::log(
            Level::Info,
            format!(
                "RKP 产物已写入 [RKP artifacts written]: {}（{} 张证书{expiry}）",
                keybox.display(),
                issued.certificates
            ),
        );
        Ok(SavedArtifacts {
            keybox,
            chain,
            meta,
            meta_value,
        })
    }

    pub(super) fn execute_worker(directory: &Path, variant: Option<usize>) -> Result<()> {
        worker::execute(directory, variant)
    }

    pub(super) fn execute_probe(directory: &Path, variant: usize) -> Result<()> {
        worker::execute_probe(directory, variant)
    }

    fn generate_key() -> Result<SecretKey> {
        let mut file = fs::File::open("/dev/urandom").map_err(|error| {
            TfError::staged(
                "keybox",
                "keygen_failed",
                format!("无法读取 /dev/urandom [urandom]: {error}"),
            )
        })?;
        for _ in 0..8 {
            let mut bytes = [0u8; 32];
            file.read_exact(&mut bytes).map_err(|error| {
                TfError::staged(
                    "keybox",
                    "keygen_failed",
                    format!("读取 /dev/urandom 失败 [urandom read]: {error}"),
                )
            })?;
            if let Ok(key) = SecretKey::from_slice(&bytes) {
                return Ok(key);
            }
        }
        Err(TfError::staged(
            "keybox",
            "keygen_failed",
            "无法生成有效 P-256 私钥 [key generation failed]",
        ))
    }

    fn work_dir(config: &Config) -> PathBuf {
        config.keybox_dir.join("tmp")
    }

    /// 清理超过 1 小时未回收的孤儿 `rkp-*` 临时目录（防止父进程被 SIGKILL/OOM 强杀后残留）。
    /// Clean up orphan `rkp-*` temp dirs older than 1 hour left behind by SIGKILL/OOM.
    pub(super) fn cleanup_stale_tmp_dirs(root: &Path) {
        let Ok(entries) = fs::read_dir(root) else {
            return;
        };
        let now_time = SystemTime::now();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(text) = name.to_str() else {
                continue;
            };
            if !text.starts_with("rkp-") {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_dir() {
                continue;
            }
            let stale = meta
                .modified()
                .ok()
                .and_then(|modified| now_time.duration_since(modified).ok())
                .is_some_and(|age| age >= STALE_TMP_AGE);
            if stale {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }

    pub(super) fn hex_sha256(bytes: &[u8]) -> String {
        crate::hex_encode(&Sha256::digest(bytes))
    }

    /// 创建 0700 目录并返回唯一的运行子目录。
    pub(crate) fn unique_dir(root: &Path) -> Result<PathBuf> {
        create_private_dir(root)?;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or(0);
        for attempt in 0..16 {
            let candidate = root.join(format!("rkp-{}-{nanos}-{attempt}", std::process::id()));
            match fs::create_dir(&candidate) {
                Ok(()) => {
                    restrict_directory(&candidate);
                    return Ok(candidate);
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(TfError::staged(
                        "ta",
                        "temp_dir",
                        format!("无法创建 RKP 临时目录 [cannot create RKP temp dir]: {error}"),
                    ));
                }
            }
        }
        Err(TfError::staged(
            "ta",
            "temp_dir",
            "无法创建唯一 RKP 临时目录 [cannot allocate a unique RKP temp dir]",
        ))
    }

    pub(crate) fn create_private_dir(path: &Path) -> Result<()> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(path)?;
        restrict_directory(path);
        Ok(())
    }

    fn restrict_directory(_path: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(_path, fs::Permissions::from_mode(0o700));
        }
    }

    pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
        crate::atomic_file::write_private(path, bytes)
    }
}

#[cfg(any(not(target_os = "android"), target_arch = "aarch64"))]
pub(super) use full::{unique_dir, write_private};

#[cfg(any(not(target_os = "android"), target_arch = "aarch64"))]
pub(crate) fn issue_and_save(config: &Config) -> Result<SavedArtifacts> {
    full::issue_and_save(config)
}

#[cfg(any(not(target_os = "android"), target_arch = "aarch64"))]
pub(crate) fn probe(config: &Config) -> Result<Value> {
    full::probe(config)
}

#[cfg(any(not(target_os = "android"), target_arch = "aarch64"))]
pub(crate) fn execute_worker(directory: &Path, variant: Option<usize>) -> Result<()> {
    full::execute_worker(directory, variant)
}

#[cfg(any(not(target_os = "android"), target_arch = "aarch64"))]
pub(crate) fn execute_probe(directory: &Path, variant: usize) -> Result<()> {
    full::execute_probe(directory, variant)
}

#[cfg(all(target_os = "android", not(target_arch = "aarch64")))]
pub(crate) fn issue_and_save(_config: &Config) -> Result<SavedArtifacts> {
    Err(blocker_error(
        "arch",
        "设备端 RKP 仅支持 Android arm64 [requires Android arm64]",
    ))
}

#[cfg(all(target_os = "android", not(target_arch = "aarch64")))]
pub(crate) fn probe(_config: &Config) -> Result<Value> {
    Err(blocker_error(
        "arch",
        "设备端 RKP 仅支持 Android arm64 [requires Android arm64]",
    ))
}

#[cfg(all(target_os = "android", not(target_arch = "aarch64")))]
pub(crate) fn execute_worker(_directory: &Path, _variant: Option<usize>) -> Result<()> {
    Err(blocker_error(
        "arch",
        "设备端 RKP 仅支持 Android arm64 [requires Android arm64]",
    ))
}

#[cfg(all(target_os = "android", not(target_arch = "aarch64")))]
pub(crate) fn execute_probe(_directory: &Path, _variant: usize) -> Result<()> {
    Err(blocker_error(
        "arch",
        "设备端 RKP 仅支持 Android arm64 [requires Android arm64]",
    ))
}

fn smcinvoke_present() -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        fs::metadata(SMCINVOKE).is_ok_and(|meta| meta.file_type().is_char_device())
    }
    #[cfg(not(unix))]
    {
        Path::new(SMCINVOKE).exists()
    }
}

/// 只读探测：不联网、不调用 TA。复用单次全量 `getprop` 快照。
pub(crate) fn diagnose() -> Diagnosis {
    let props = crate::info::properties();
    diagnose_with_props(&props)
}

/// 复用调用方已采集的 `getprop` 快照，避免重复 fork。
pub(crate) fn diagnose_with_props(props: &BTreeMap<String, String>) -> Diagnosis {
    let prop = |name: &str| props.get(name).cloned().unwrap_or_default();
    let arm64_android = device_path_supported();
    let library_present = Path::new(VENDOR_LIBRARY).is_file();
    let device_present = smcinvoke_present();
    let fingerprint = prop("ro.build.fingerprint");
    let detection = soc::detect_with_props(props);
    let mut blockers = Vec::new();
    if !arm64_android {
        blockers.push((
            "arch",
            "设备端 RKP 仅支持 Android arm64 [requires Android arm64]".to_owned(),
        ));
    }
    if !library_present {
        blockers.push((
            "library",
            format!("缺少 {VENDOR_LIBRARY} [vendor library missing]"),
        ));
    }
    if !device_present {
        blockers.push((
            "smcinvoke",
            "缺少 /dev/smcinvoke [smcinvoke missing]".to_owned(),
        ));
    }
    if detection.state != soc::State::Qualcomm {
        blockers.push((
            "soc",
            format!(
                "需要高通 SoC [Qualcomm SoC required]: {}",
                detection.summary()
            ),
        ));
    }
    if fingerprint.is_empty() {
        blockers.push((
            "fingerprint",
            "ro.build.fingerprint 为空 [fingerprint is empty]".to_owned(),
        ));
    }
    Diagnosis {
        arm64_android,
        library_present,
        device_present,
        manufacturer: prop("ro.soc.manufacturer"),
        soc_model: prop("ro.soc.model"),
        fingerprint,
        detection,
        blockers,
    }
}

fn blocker_error(id: &'static str, detail: &str) -> TfError {
    TfError::staged(
        "prerequisite",
        id,
        format!("前置条件不满足 [prerequisite]: {detail}"),
    )
    .with_hint(format!("rkp.blocker.{id}"))
    .with_raw(json!({ "blocker": id }))
}

/// `--rkp-status` 的结构化输出。
pub(crate) fn status_value(config: &Config) -> Value {
    let diagnosis = diagnose();
    let blockers = diagnosis
        .blockers
        .iter()
        .map(|(id, detail)| json!({ "id": id, "detail": detail }))
        .collect::<Vec<_>>();
    let (artifact_meta, validity) = enriched_meta(config);
    json!({
        "supported": blockers.is_empty(),
        "platform": {
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "arm64_android": diagnosis.arm64_android,
        },
        "root": {
            "method": config.root_method,
            "version": config.root_version,
        },
        "soc": {
            "state": diagnosis.detection.state.label(),
            "manufacturer": diagnosis.manufacturer,
            "model": diagnosis.soc_model,
            "evidence": diagnosis.detection.evidence,
        },
        "library": { "path": VENDOR_LIBRARY, "present": diagnosis.library_present },
        "device": { "path": SMCINVOKE, "present": diagnosis.device_present },
        "fingerprint": diagnosis.fingerprint,
        "server": config.rkp_server,
        "ta_variant": config.rkp_ta_variant.as_deref().unwrap_or("auto"),
        "blockers": blockers,
        "artifacts": {
            "exists": config.rkp_dir.join("keybox.xml").is_file(),
            "dir": config.rkp_dir.display().to_string(),
            "meta": artifact_meta,
            "validity": validity.map_or(Value::Null, CertValidity::to_json),
        },
    })
}

/// 产物列表：`exists` 与 `bootstrap` / `status_value` 统一以 `keybox.xml` 存在为准，避免空目录误判。
pub(crate) fn artifacts_value(config: &Config) -> Value {
    let entry = |name: &str| {
        let path = config.rkp_dir.join(name);
        match fs::metadata(&path) {
            Ok(metadata) => json!({
                "path": path.display().to_string(),
                "size": metadata.len(),
                "mtime": metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map(|value| value.as_secs()),
            }),
            Err(_) => Value::Null,
        }
    };
    let (meta, validity) = enriched_meta(config);
    json!({
        "exists": config.rkp_dir.join("keybox.xml").is_file(),
        "dir": config.rkp_dir.display().to_string(),
        "keybox": entry("keybox.xml"),
        "chain": entry("cert-chain.pem"),
        "meta_file": entry("meta.json"),
        "meta": meta,
        "validity": validity.map_or(Value::Null, CertValidity::to_json),
    })
}

/// 删除整个 `RKP/` 目录。目录原本不存在按成功处理。
pub(crate) fn delete_artifacts(config: &Config) -> Result<Value> {
    let _guard = lock::acquire(&config.lock_path(), lock::DEFAULT_TIMEOUT)?;
    let freed = directory_size(&config.rkp_dir);
    match fs::remove_dir_all(&config.rkp_dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(TfError::staged(
                "keybox",
                "delete_failed",
                format!("无法删除 RKP 目录 [cannot delete RKP dir]: {error}"),
            )
            .with_raw(json!({ "dir": config.rkp_dir.display().to_string() })));
        }
    }
    logging::log(
        Level::Info,
        format!("RKP 产物已删除 [RKP artifacts removed]: {freed} 字节 [bytes]"),
    );
    Ok(json!({
        "deleted": true,
        "dir": config.rkp_dir.display().to_string(),
        "freed_bytes": freed,
    }))
}

/// `--rkp-status` 的文本输出（单次 `diagnose()` 同时返回行文本与可用状态，避免重复 fork）。
pub(crate) fn status_report(config: &Config) -> (Vec<String>, bool) {
    let diagnosis = diagnose();
    let available = diagnosis.blockers.is_empty();
    let mut lines = Vec::new();
    lines.push(format!("服务 Server: {}", config.rkp_server));
    lines.push(format!(
        "TA 变体 Variant: {}",
        config.rkp_ta_variant.as_deref().unwrap_or("auto")
    ));
    lines.push(format!(
        "平台 Platform: {}/{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    lines.push(format!(
        "SoC: {} {}",
        diagnosis.detection.state.label(),
        if diagnosis.detection.evidence.is_empty() {
            "(无证据 no evidence)".to_owned()
        } else {
            format!("[{}]", diagnosis.detection.evidence.join(", "))
        }
    ));
    lines.push(format!(
        "厂商库 Vendor library: {} ({})",
        VENDOR_LIBRARY,
        if diagnosis.library_present {
            "存在 present"
        } else {
            "缺失 missing"
        }
    ));
    lines.push(format!(
        "SMCInvoke: {} ({})",
        SMCINVOKE,
        if diagnosis.device_present {
            "存在 present"
        } else {
            "缺失 missing"
        }
    ));
    lines.push(format!(
        "Fingerprint: {}",
        if diagnosis.fingerprint.is_empty() {
            "(缺失 missing)"
        } else {
            &diagnosis.fingerprint
        }
    ));
    match diagnosis.blockers.first() {
        Some((_, detail)) => lines.push(format!("结论 Result: 不可用 [unavailable]: {detail}")),
        None => lines.push("结论 Result: 可用 [available]".to_owned()),
    }
    let artifacts = config.rkp_dir.join("keybox.xml");
    let (_, validity) = enriched_meta(config);
    let validity_note = match validity {
        Some(v) => format!(
            ", 有效期至 {} ({})",
            logging::format_date(v.not_after),
            if v.expired {
                "已过期 expired"
            } else {
                "有效 valid"
            }
        ),
        None => String::new(),
    };
    lines.push(format!(
        "产物 Artifacts: {} ({}{validity_note})",
        config.rkp_dir.display(),
        if artifacts.is_file() {
            "已生成 present"
        } else {
            "未生成 absent"
        }
    ));
    (lines, available)
}

/// 厂商调用路径只在 arm64 Android 编译；其余 ABI 无法进行设备端签发。
/// The vendor path only exists on arm64 Android.
pub(crate) fn device_path_supported() -> bool {
    cfg!(all(target_os = "android", target_arch = "aarch64"))
}

fn read_meta(config: &Config) -> Value {
    fs::read_to_string(config.rkp_dir.join("meta.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or(Value::Null)
}

fn directory_size(directory: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(directory) else {
        return 0;
    };
    entries
        .flatten()
        .filter_map(|entry| entry.metadata().ok())
        .map(|metadata| metadata.len())
        .sum()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variant_names_match_ta_probes_exactly() {
        let probe_labels: Vec<&str> = ta::PROBES.iter().map(|(label, _)| *label).collect();
        assert_eq!(VARIANT_NAMES, probe_labels.as_slice());
        assert!(is_known_variant("auto"));
        assert!(is_known_variant("zero-buffer"));
        assert!(!is_known_variant("nonexistent"));
    }

    #[test]
    fn unique_directories_do_not_collide() {
        let root = std::env::temp_dir().join(format!("teeforge-rkp-unique-{}", std::process::id()));
        let first = unique_dir(&root).unwrap();
        let second = unique_dir(&root).unwrap();
        assert_ne!(first, second);
        assert!(first.is_dir() && second.is_dir());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn artifacts_are_written_owner_only_with_validity_and_removed() {
        let base = std::env::temp_dir().join(format!("teeforge-rkp-store-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("RKP");
        let config = Config {
            rkp_dir: root.clone(),
            keybox_dir: base.join("keybox"),
            ..Config::default()
        };
        // 空目录不应被 artifacts_value 误判为 exists=true。
        fs::create_dir_all(&root).unwrap();
        assert_eq!(artifacts_value(&config)["exists"], json!(false));

        let issued = full::Issued {
            keybox_xml: "<AndroidAttestation/>".into(),
            chain_pem: "-----BEGIN CERTIFICATE-----\n".into(),
            device_id: "1A2B".into(),
            certificates: 2,
            not_before: 1_767_225_600,
            not_after: 2_082_758_400,
            fingerprint: "brand/device".into(),
            duration_ms: 12,
            frame_layout: "status+len",
            ta_variant: "baseline",
        };
        let saved = full::save(&config, &issued).unwrap();
        assert!(saved.keybox.is_file() && saved.chain.is_file() && saved.meta.is_file());
        assert_eq!(saved.meta_value["not_after"], json!(2_082_758_400));
        assert_eq!(saved.meta_value["ta_variant"], json!("baseline"));

        let value = artifacts_value(&config);
        assert_eq!(value["exists"], json!(true));
        assert_eq!(value["meta"]["certificates"], json!(2));
        assert_eq!(value["meta"]["device_id"], json!("1A2B"));
        assert_eq!(value["validity"]["not_after"], json!(2_082_758_400));
        assert_eq!(value["validity"]["expired"], json!(false));

        let removed = delete_artifacts(&config).unwrap();
        assert_eq!(removed["deleted"], json!(true));
        assert!(!root.exists());
        // 目录不存在时删除仍然成功（幂等）。
        assert!(delete_artifacts(&config).is_ok());
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn rkp_issuance_runs_outside_lock_and_commits_under_lock() {
        let base =
            std::env::temp_dir().join(format!("teeforge-rkp-lock-outside-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let config = Config {
            rkp_dir: base.join("RKP"),
            keybox_dir: base.join("keybox"),
            ..Config::default()
        };
        let lock_path = config.lock_path();
        let mut lock_free_during_issue = false;
        let saved = full::issue_and_save_with(&config, |_| {
            let concurrent = lock::acquire(&lock_path, std::time::Duration::from_millis(100));
            lock_free_during_issue = concurrent.is_ok();
            drop(concurrent);
            Ok(full::Issued {
                keybox_xml: "<AndroidAttestation/>".into(),
                chain_pem: "-----BEGIN CERTIFICATE-----\n".into(),
                device_id: "1A2B".into(),
                certificates: 2,
                not_before: 1_767_225_600,
                not_after: 2_082_758_400,
                fingerprint: "brand/device".into(),
                duration_ms: 12,
                frame_layout: "status+len",
                ta_variant: "baseline",
            })
        })
        .expect("issue and save succeeds");
        assert!(lock_free_during_issue);
        assert!(saved.keybox.is_file());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn sha256_helper_is_lowercase_hex() {
        let digest = full::hex_sha256(b"abc");
        assert_eq!(digest.len(), 64);
        assert!(
            digest
                .chars()
                .all(|character| character.is_ascii_hexdigit())
        );
        assert!(
            digest
                .chars()
                .all(|character| !character.is_ascii_uppercase())
        );
    }
}
