mod atomic_file;
mod backend;
mod cli;
mod config;
mod description;
mod error;
mod info;
mod json;
mod keybox;
mod keybox_format;
mod lock;
mod logging;
mod process;
mod rkp;
mod rootdetect;
mod target;
mod volume;

pub use cli::run;

pub(crate) const VERSION: &str = match option_env!("TEEFORGE_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

/// 预分配小写十六进制编码，避免逐字节格式化产生多次堆分配。
/// Pre-allocated lowercase hex encoding to avoid per-byte heap allocations.
pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}
