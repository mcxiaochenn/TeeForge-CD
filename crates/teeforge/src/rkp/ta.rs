//! 高通 KeymasterUtils 厂商 ABI 适配 [Qualcomm KeymasterUtils vendor ABI]
//!
//! 移植自 Duck-ToolBox 的 `duck-rkp-device::keymint`（MIT）。
//! Ported from Duck-ToolBox `duck-rkp-device::keymint` (MIT).
//!
//! 对象布局与符号随固件变化，存在性检查不能证明 ABI 兼容；调用一律在隔离子进程
//! 中进行，崩溃与厂商输出不会污染主进程。
//! Layout and symbols vary by firmware; calls always run in an isolated child.
//!
//! 本层只负责调用，**不解释响应**：返回原始缓冲区，帧布局由 `protocol::decode_frame`
//! 结合业务结构判定。早期实现在这里剥帧、上层又剥一次，导致 CBOR 被当成帧头解析。
//! This layer does not interpret the reply; framing is resolved exactly once upstream.
//!
//! 探测模式 [`PROBES`] 用于区分「固件不认命令」「缓冲区约定不同」「参数顺序相反」：
//! 每个变体在独立子进程里执行，崩溃只会丢失该组结果。
//! Probe variants run one per child process, so a crash only loses that variant.

use crate::error::{Result, TfError};
use crate::rkp::protocol::BUFFER_SIZE;

/// 原始响应缓冲区与 `send_cmd` 返回码。
///
/// 保留整块缓冲区（而不是解析后的 payload），是为了让上层能在不同帧布局之间尝试，
/// 并在全部失败时把首字节 hex 透出给诊断界面。
/// The whole buffer is kept so the caller can try several layouts and report raw bytes.
#[derive(Debug, Clone)]
pub(crate) struct RawFrame {
    pub(crate) bytes: Vec<u8>,
    pub(crate) status: i32,
}

/// 响应缓冲区的初始化方式。
///
/// 部分固件会把 out 缓冲区的前几个字节当作「容量」或状态字段读取，预置哨兵反而会
/// 让它走空响应分支，因此探测时需要区分这三种做法。
/// Some firmware reads the first bytes of the out buffer as capacity or status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BufferInit {
    /// 前 4 字节写 `i32::MIN`，用于识别「完全未写入」。
    Sentinel,
    /// 全 0。
    Zero,
    /// 前 4 字节写缓冲区容量。
    Capacity,
}

/// 请求帧的封装方式。
///
/// 主机侧只验证协议与帧构造，厂商调用路径仅在 arm64 Android 编译，
/// 因此非该目标下 `LengthLe` 可能是未使用变体。
#[cfg_attr(
    not(all(target_os = "android", target_arch = "aarch64")),
    allow(dead_code)
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestFrame {
    /// `[u32 LE cmd][cbor]`，当前实现。
    Plain,
    /// `[u32 LE cmd][u32 BE len][cbor]`
    LengthBe,
    /// `[u32 LE cmd][u32 LE len][cbor]`
    ///
    /// 保留为候选：大端约定更常见，但小端实现存在，需要时加一行变体即可。
    /// Kept as a candidate; only big-endian is currently probed.
    #[allow(dead_code)]
    LengthLe,
}

/// 一次调用的全部可变参数。
#[cfg_attr(
    not(all(target_os = "android", target_arch = "aarch64")),
    allow(dead_code)
)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct CallOptions {
    pub(crate) level: i32,
    pub(crate) buffer: BufferInit,
    pub(crate) buffer_len: usize,
    pub(crate) frame: RequestFrame,
    /// 传给厂商构造函数的对象存储大小。
    ///
    /// 上游按 0x40 分配，但那只是「观察到的客户端」的值；固件升级后对象可能变大，
    /// 构造写越界会破坏堆上相邻数据，表现为后续调用静默失败。
    /// Upstream allocates 0x40 from one observed client; newer firmware may need more.
    pub(crate) object_size: usize,
}

impl Default for CallOptions {
    fn default() -> Self {
        Self {
            level: 1,
            buffer: BufferInit::Sentinel,
            buffer_len: BUFFER_SIZE,
            frame: RequestFrame::Plain,
            object_size: 0x40,
        }
    }
}

/// 一次调用的原始观察，包含请求缓冲区被改写的情况。
pub(crate) struct CallResult {
    pub(crate) status: i32,
    pub(crate) response: Vec<u8>,
    pub(crate) request_before: Vec<u8>,
    pub(crate) request_after: Vec<u8>,
}

/// 探测变体表：标签 + 参数。
///
/// 顺序固定，`--rkp-probe` 的输出按这个顺序排列，便于与现场日志对照。
pub(crate) const PROBES: [(&str, CallOptions); 8] = [
    (
        "baseline",
        CallOptions {
            level: 1,
            buffer: BufferInit::Sentinel,
            buffer_len: BUFFER_SIZE,
            frame: RequestFrame::Plain,
            object_size: 0x40,
        },
    ),
    (
        "zero-buffer",
        CallOptions {
            level: 1,
            buffer: BufferInit::Zero,
            buffer_len: BUFFER_SIZE,
            frame: RequestFrame::Plain,
            object_size: 0x40,
        },
    ),
    (
        "capacity-header",
        CallOptions {
            level: 1,
            buffer: BufferInit::Capacity,
            buffer_len: BUFFER_SIZE,
            frame: RequestFrame::Plain,
            object_size: 0x40,
        },
    ),
    (
        "small-buffer",
        CallOptions {
            level: 1,
            buffer: BufferInit::Zero,
            buffer_len: 0x2000,
            frame: RequestFrame::Plain,
            object_size: 0x40,
        },
    ),
    (
        "level-0",
        CallOptions {
            level: 0,
            buffer: BufferInit::Zero,
            buffer_len: BUFFER_SIZE,
            frame: RequestFrame::Plain,
            object_size: 0x40,
        },
    ),
    (
        "length-prefix",
        CallOptions {
            level: 1,
            buffer: BufferInit::Zero,
            buffer_len: BUFFER_SIZE,
            frame: RequestFrame::LengthBe,
            object_size: 0x40,
        },
    ),
    (
        "object-0x80",
        CallOptions {
            level: 1,
            buffer: BufferInit::Zero,
            buffer_len: BUFFER_SIZE,
            frame: RequestFrame::Plain,
            object_size: 0x80,
        },
    ),
    (
        "object-0x100",
        CallOptions {
            level: 1,
            buffer: BufferInit::Zero,
            buffer_len: BUFFER_SIZE,
            frame: RequestFrame::Plain,
            object_size: 0x100,
        },
    ),
];

/// 按名称查找探测变体索引与参数，供 `--rkp-issue` 配置或自动回退复用。
pub(crate) fn find_variant(name: &str) -> Option<(usize, &'static str, CallOptions)> {
    PROBES
        .iter()
        .enumerate()
        .find(|(_, (label, _))| label.eq_ignore_ascii_case(name.trim()))
        .map(|(index, (label, options))| (index, *label, *options))
}

/// 按变体把命令头与 payload 重新封装成实际发送的字节。
#[cfg_attr(
    not(all(target_os = "android", target_arch = "aarch64")),
    allow(dead_code)
)]
pub(crate) fn frame_request(request: &[u8], frame: RequestFrame) -> Result<Vec<u8>> {
    let Some((command, payload)) = request.split_at_checked(4) else {
        return Ok(request.to_vec());
    };
    let length = u32::try_from(payload.len()).map_err(|_| {
        TfError::staged(
            "frame",
            "request_too_large",
            "请求负载超过 u32 长度上限 [request payload exceeds u32]",
        )
    })?;
    match frame {
        RequestFrame::Plain => Ok(request.to_vec()),
        RequestFrame::LengthBe => {
            let mut out = command.to_vec();
            out.extend_from_slice(&length.to_be_bytes());
            out.extend_from_slice(payload);
            Ok(out)
        }
        RequestFrame::LengthLe => {
            let mut out = command.to_vec();
            out.extend_from_slice(&length.to_le_bytes());
            out.extend_from_slice(payload);
            Ok(out)
        }
    }
}

/// 缓冲区中最后一个非零字节之后的长度；`0` 表示完全没被写入。
pub(crate) fn written_len(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .rposition(|byte| *byte != 0)
        .map(|index| index + 1)
        .unwrap_or(0)
}

/// 请求前后是否被厂商代码改写；改写说明 out 参数可能落在了请求缓冲区上。
pub(crate) fn request_changed(before: &[u8], after: &[u8]) -> bool {
    before != after
}

#[cfg(all(target_os = "android", target_arch = "aarch64"))]
mod imp {
    use crate::error::{Result, TfError};
    use crate::rkp::protocol::BUFFER_SIZE;
    use crate::rkp::ta::{BufferInit, CallOptions, CallResult, RawFrame, frame_request};
    use std::ffi::c_void;

    use libloading::Library;

    const LIBRARY_PATH: &str = "/vendor/lib64/libkeymasterdeviceutils.so";
    /// 观察窗口：足够覆盖 CBOR 头部与帧头。
    const OBSERVE_BYTES: usize = 96;

    type Constructor = unsafe extern "C" fn(*mut c_void, i32);
    type Destructor = unsafe extern "C" fn(*mut c_void);
    type SendCommand = unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *mut c_void, u32) -> i32;

    /// 对象存储的尾部余量。
    ///
    /// 探测「对象比预期大」时，若按较小尺寸分配，构造函数写越界会破坏相邻堆数据，
    /// 反而改变被测行为。预留余量后越界落在自己的存储内，结果才有意义。
    /// Slack keeps an oversized constructor from corrupting unrelated heap data.
    const OBJECT_SLACK: usize = 0x100;

    struct Session {
        /// `u128` 保证 16 字节对齐，与厂商类的要求一致。
        /// `u128` gives the 16-byte alignment the vendor class expects.
        object: Vec<u128>,
        destructor: Destructor,
        send: SendCommand,
        /// 必须留在 Session 中直至 `Drop::drop` 结束；Rust 保证先运行 `Drop::drop` 再析构字段，
        /// 因此 `destructor` 与 `send` 原始函数指针在调用期间始终指向已加载库。
        /// Must stay in `Session` until `Drop::drop` completes; Rust drops fields after `Drop::drop`,
        /// keeping `destructor`/`send` function pointers valid for the lifetime of `Session`.
        _library: Library,
    }

    fn fail(message: impl Into<String>) -> TfError {
        TfError::staged(
            "ta",
            "abi",
            format!(
                "厂商 KeymasterUtils [vendor KeymasterUtils]: {}",
                message.into()
            ),
        )
    }

    impl Session {
        fn open(level: i32, object_size: usize) -> Result<Self> {
            // SAFETY: 仅本适配层解析固定厂商 ABI，且只在 arm64 Android 的隔离子进程中调用。
            // SAFETY: only this adapter resolves the fixed vendor ABI, in an isolated child.
            let library: Library = unsafe {
                libloading::os::unix::Library::open(
                    Some(LIBRARY_PATH),
                    libc::RTLD_NOW | libc::RTLD_LOCAL,
                )
            }
            .map_err(|error| fail(format!("加载 {LIBRARY_PATH} 失败 [load failed]: {error}")))?
            .into();
            let constructor = *unsafe {
                library.get::<Constructor>(
                    b"_ZN14keymasterutils14KeymasterUtilsC1E26keymaster_security_level_t\0",
                )
            }
            .map_err(|_| fail("缺少构造函数符号 [constructor symbol missing]"))?;
            let destructor =
                *unsafe { library.get::<Destructor>(b"_ZN14keymasterutils14KeymasterUtilsD1Ev\0") }
                    .map_err(|_| fail("缺少析构函数符号 [destructor symbol missing]"))?;
            let send = *unsafe {
                library
                    .get::<SendCommand>(b"_ZN14keymasterutils14KeymasterUtils8send_cmdEPvjS1_j\0")
            }
            .map_err(|_| fail("缺少 send_cmd 符号 [send_cmd symbol missing]"))?;
            let words = (object_size.max(0x10) + OBJECT_SLACK).div_ceil(16);
            let mut object = vec![0u128; words];
            // SAFETY: 对齐的可写存储地址在 Drop 前保持稳定；容量含余量。
            // SAFETY: stable aligned storage with slack for oversized objects.
            unsafe { constructor(object.as_mut_ptr().cast(), level) };
            Ok(Self {
                object,
                destructor,
                send,
                _library: library,
            })
        }

        fn call(&mut self, request: &[u8], options: CallOptions) -> Result<CallResult> {
            let mut request = frame_request(request, options.frame)?;
            let capacity = options.buffer_len.clamp(16, BUFFER_SIZE);
            let mut response = vec![0u8; capacity];
            match options.buffer {
                BufferInit::Sentinel => {
                    response[..4].copy_from_slice(&i32::MIN.to_le_bytes());
                }
                BufferInit::Zero => {}
                BufferInit::Capacity => {
                    let cap_u32 = u32::try_from(capacity)
                        .map_err(|_| fail("响应缓冲区长度超出 u32 [buffer exceeds u32]"))?;
                    response[..4].copy_from_slice(&cap_u32.to_le_bytes());
                }
            }
            let req_len = u32::try_from(request.len())
                .map_err(|_| fail("请求长度超出 u32 [request exceeds u32]"))?;
            let resp_len = u32::try_from(response.len())
                .map_err(|_| fail("响应缓冲区长度超出 u32 [response exceeds u32]"))?;
            let before = request[..request.len().min(OBSERVE_BYTES)].to_vec();
            // SAFETY: 实例存活，两块可写缓冲区在同步调用期间有效且长度匹配。
            // SAFETY: live instance, disjoint buffers valid for the synchronous call.
            let status = unsafe {
                (self.send)(
                    self.object.as_mut_ptr().cast(),
                    request.as_mut_ptr().cast(),
                    req_len,
                    response.as_mut_ptr().cast(),
                    resp_len,
                )
            };
            let after = request[..request.len().min(OBSERVE_BYTES)].to_vec();
            Ok(CallResult {
                status,
                response,
                request_before: before,
                request_after: after,
            })
        }

        fn request_with(&mut self, request: &[u8], options: CallOptions) -> Result<RawFrame> {
            let result = self.call(request, options)?;
            if result.status != 0 {
                return Err(crate::rkp::explain::status_error(result.status));
            }
            // 按对应缓冲区初始化模式检测厂商是否完全未写入。
            // Detect untouched response buffers according to the selected initialization mode.
            let unwritten = match options.buffer {
                BufferInit::Sentinel => result.response.starts_with(&i32::MIN.to_le_bytes()),
                BufferInit::Zero => super::written_len(&result.response) == 0,
                BufferInit::Capacity => {
                    let cap = u32::try_from(result.response.len())
                        .unwrap_or(u32::MAX)
                        .to_le_bytes();
                    super::written_len(&result.response) <= 4 && result.response.starts_with(&cap)
                }
            };
            if unwritten {
                return Err(TfError::staged(
                    "frame",
                    "abi",
                    "TA 未写入响应缓冲区 [TA never wrote a response]",
                )
                .with_hint("rkp.frame.abi")
                .with_raw(serde_json::json!({
                    "buffer": result.response.len(),
                    "request_changed": super::request_changed(&result.request_before, &result.request_after),
                    "head_hex": crate::rkp::protocol::head_hex(&result.response),
                })));
            }
            Ok(RawFrame {
                bytes: result.response,
                status: result.status,
            })
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            // SAFETY: 析构只执行一次，且对象与库在调用期间均存活。
            // SAFETY: the destructor runs once while both the object and library are live.
            unsafe { (self.destructor)(self.object.as_mut_ptr().cast()) };
        }
    }

    pub(super) fn request_with(bytes: &[u8], options: CallOptions) -> Result<RawFrame> {
        Session::open(options.level, options.object_size)?.request_with(bytes, options)
    }

    pub(super) fn probe(bytes: &[u8], options: CallOptions) -> Result<CallResult> {
        Session::open(options.level, options.object_size)?.call(bytes, options)
    }
}

#[cfg(not(all(target_os = "android", target_arch = "aarch64")))]
mod imp {
    use crate::error::{Result, TfError};
    use crate::rkp::ta::{CallOptions, CallResult, RawFrame};

    pub(super) fn request_with(_bytes: &[u8], _options: CallOptions) -> Result<RawFrame> {
        Err(TfError::staged(
            "prerequisite",
            "arch",
            "设备端 RKP 只能由 Android arm64 触发 [device RKP requires Android arm64]",
        ))
    }

    pub(super) fn probe(_bytes: &[u8], _options: CallOptions) -> Result<CallResult> {
        Err(TfError::staged(
            "prerequisite",
            "arch",
            "设备端 RKP 只能由 Android arm64 触发 [device RKP requires Android arm64]",
        ))
    }
}

pub(crate) fn request_with(bytes: &[u8], options: CallOptions) -> Result<RawFrame> {
    imp::request_with(bytes, options)
}

/// 用指定参数执行一次调用，不做状态判定。
pub(crate) fn probe(bytes: &[u8], options: CallOptions) -> Result<CallResult> {
    imp::probe(bytes, options)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_frame_keeps_bytes() {
        let request = [0x22, 0x31, 0x00, 0x00, 0xa1, 0x01];
        assert_eq!(
            frame_request(&request, RequestFrame::Plain).unwrap(),
            request.to_vec()
        );
    }

    #[test]
    fn length_prefix_is_inserted_after_command() {
        let request = [0x22, 0x31, 0x00, 0x00, 0xa1, 0x01];
        let framed = frame_request(&request, RequestFrame::LengthBe).unwrap();
        assert_eq!(framed.len(), 10);
        assert_eq!(&framed[..4], &[0x22, 0x31, 0x00, 0x00]);
        assert_eq!(&framed[4..8], &[0, 0, 0, 2]);
        assert_eq!(&framed[8..], &[0xa1, 0x01]);
    }

    #[test]
    fn length_le_prefix_is_four_bytes_after_command() {
        let request = [0x22, 0x31, 0x00, 0x00, 0xa1, 0x01];
        let framed = frame_request(&request, RequestFrame::LengthLe).unwrap();
        assert_eq!(framed.len(), 10);
        assert_eq!(&framed[..4], &[0x22, 0x31, 0x00, 0x00]);
        assert_eq!(&framed[4..8], &[2, 0, 0, 0]);
        assert_eq!(&framed[8..], &[0xa1, 0x01]);
    }

    #[test]
    fn written_len_ignores_leading_zeros() {
        assert_eq!(written_len(&[0, 0, 0, 0]), 0);
        assert_eq!(written_len(&[0, 0, 7, 0]), 3);
    }

    #[test]
    fn request_change_is_detected() {
        assert!(request_changed(&[1, 2], &[1, 3]));
        assert!(!request_changed(&[1, 2], &[1, 2]));
    }

    #[test]
    fn probe_variants_have_unique_labels() {
        let mut labels = PROBES.iter().map(|(label, _)| *label).collect::<Vec<_>>();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), PROBES.len());
    }
}
