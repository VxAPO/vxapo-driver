//! object/apo/child.rs — 子 APO 管理
//!
//! 子 APO COM 生命周期管理：
//! - `CoCreateInstance` 创建子 APO 实例
//! - `QueryInterface` 获取三个接口（类型化接口引用，windows-rs cast）
//! - 延迟、重置、帧数计算、锁定/解锁委托给子 APO
//! - `Drop` 自动释放所有 COM 接口引用
//!
//! 子 APO 由 `init.rs` 在 `Initialize` 时创建（失败降级为无子 APO），
//! 存储在 `ApoObject.child_apo` 中，供 process.rs（RT）和 config.rs（配置）委托调用。
//!
//! 实现要点：
//! - **类型化接口持有**（windows-rs `IAudioProcessingObject` 等）：windows-rs 0.62.2
//!   为三个接口提供 safe 调用方法，避开裸 vtable 手动索引
//! - **子 APO GUID 来源**：端点 GUID 对应 `HKLM\SOFTWARE\VxAPO\Child APOs\{deviceGuid}\{PreMixChild}`
//!   （独立安装信息区，路径隔离；`install/device/slots` 提供读取）
//! - **格式协商参数（执行端建议采纳）**：`is_input/output_format_supported` 输入参数
//!   `Option<&IAudioMediaType>`（p_opposite 可 None=无对端；p_requested 由父转发非空），
//!   可空借用语义用安全引用表达，与 windows-rs `#[interface]` 可空接口参数风格一致；
//!   输出 `pp_supported: *mut *mut` 为 COM 输出必须保留裸指针（方法仍 unsafe）
//! - **委托失败降级**：Initialize/LockForProcess/UnlockForProcess 失败不阻塞父
//! - **重置防御**：Unlock 失败后下次 Lock 前 child.reset()/重建

use crate::sys::com::apo_interfaces::{
    IAudioProcessingObject, IAudioProcessingObjectConfiguration, IAudioProcessingObjectRT,
};
use crate::sys::com::apo_types::{
    APO_CONNECTION_DESCRIPTOR, APO_CONNECTION_PROPERTY, REFERENCE_TIME,
};
use crate::sys::com::prelude::{
    CLSCTX_ALL, CoCreateInstance, E_POINTER, GUID, HRESULT, IUnknown, Interface, S_OK,
};

// ══════════════════════════════════════════════════════════════════════════════
// ChildApo
// ══════════════════════════════════════════════════════════════════════════════

/// 子 APO COM 对象持有者。
///
/// 持有类型化的 COM 接口引用，通过 windows-rs 生成的调用方法委托（非手动 vtable 索引）。
/// Drop 时自动释放三个 COM 接口引用。
///
/// # COM 生命周期
///
/// - `create()`：`CoCreateInstance` → `IUnknown`（ref=1）→ cast×3（ref=4）→ drop `IUnknown`（ref=3）
/// - `Drop`：三个接口引用各自 Release（ref=0 → 对象销毁）
pub struct ChildApo {
    /// `IAudioProcessingObject` 接口（Reset/GetLatency/格式协商/Initialize 等）。
    iapo: IAudioProcessingObject,
    /// `IAudioProcessingObjectRT` 接口（APOProcess/CalcInputFrames/CalcOutputFrames）。
    iapo_rt: IAudioProcessingObjectRT,
    /// `IAudioProcessingObjectConfiguration` 接口（LockForProcess/UnlockForProcess）。
    iapo_cfg: IAudioProcessingObjectConfiguration,
}

// SAFETY: 接口引用在 ChildApo 生命周期内有效（cast 已 AddRef，Drop 自动 Release）。
// ApoObject 含 ChildApo 且 unsafe impl Send/Sync：COM 接口引用跨线程合法
// （Windows 音频引擎保证 APO 方法的线程亲和）。
unsafe impl Send for ChildApo {}
// SAFETY: 与 Send 同理。本类型只持有 COM 接口引用与不可变配置，&self 方法都转发到
// 子 APO 自身的 COM 调用（由 COM 引用计数与引擎的方法亲和性保证线程安全）。
unsafe impl Sync for ChildApo {}

impl ChildApo {
    /// 创建子 APO 实例。
    ///
    /// `CoCreateInstance` → `IUnknown` → cast（自动 QI + AddRef）三个接口 → drop `IUnknown`。
    ///
    /// # Safety
    ///
    /// - COM 必须已初始化（`CoInitializeEx`，由宿主进程负责）
    /// - `clsid` 必须指向有效的 APO CLSID
    pub unsafe fn create(clsid: &GUID) -> Result<Self, HRESULT> {
        // Step 1: CoCreateInstance → IUnknown（ref=1）。
        // SAFETY: rclsid 非空 + CLSCTX_INPROC_SERVER；函数返回 Result<IUnknown>。
        let unknown: IUnknown =
            unsafe { CoCreateInstance(clsid, None, CLSCTX_ALL) }.map_err(HRESULT::from)?;

        // Step 2: cast 三个接口（每次 cast 内部 QI + AddRef，ref 递增；cast 为 safe 方法）。
        // SAFETY: unknown 有效；目标接口为该 APO 真实实现的接口。
        let iapo: IAudioProcessingObject = unknown.cast().map_err(HRESULT::from)?;
        let iapo_rt: IAudioProcessingObjectRT = unknown.cast().map_err(HRESULT::from)?;
        let iapo_cfg: IAudioProcessingObjectConfiguration =
            unknown.cast().map_err(HRESULT::from)?;

        // Step 3: drop 原始 IUnknown（三个 cast 引用保持对象存活）。
        drop(unknown);

        Ok(Self {
            iapo,
            iapo_rt,
            iapo_cfg,
        })
    }

    // ── IAudioProcessingObject 委托 ──────────────────────────────────────────

    /// 获取子 APO 延迟（`GetLatency`，windows-rs 调用方法）。
    ///
    /// 失败返回 0（延迟未知按无延迟处理，保持父流程继续）。
    pub fn get_latency(&self) -> REFERENCE_TIME {
        // windows-rs: GetLatency() -> Result<i64>（i64 = REFERENCE_TIME）。
        // SAFETY: self.iapo 是本结构持有的有效 COM 接口引用（引用计数保证调用期存活），
        // 无参数、无出参，仅转调子 APO。
        unsafe { self.iapo.GetLatency() }.unwrap_or(0)
    }

    /// 重置子 APO（`Reset`）。
    ///
    /// 供 Unlock 失败后的重置防御使用，当前代码路径尚未调用。
    #[expect(dead_code, reason = "Unlock 失败后的重置防御入口，保留供后续接入")]
    pub fn reset(&self) -> HRESULT {
        // windows-rs: Reset() -> Result<()>。
        // SAFETY: self.iapo 是有效的 COM 接口引用，Reset 无参数无出参。
        unsafe { self.iapo.Reset() }
            .map(|_| S_OK)
            .unwrap_or_else(|e| e.into())
    }

    // ── IAudioProcessingObjectRT 委托 ────────────────────────────────────────

    /// 子 APO 实时处理（`APOProcess`，每帧调用一次）。
    ///
    /// childRT->APOProcess **先跑**（作用于输入缓冲）→ 父 VxAPO 双链处理其输出；
    /// 无 child 时跳过（纯 VxAPO 处理）。
    ///
    /// # Safety
    ///
    /// `pp_inputs` / `pp_outputs` 指向引擎分配的有效 APO_CONNECTION_PROPERTY 指针数组。
    pub unsafe fn apo_process(
        &self,
        num_input: u32,
        pp_inputs: *const *const APO_CONNECTION_PROPERTY,
        num_output: u32,
        pp_outputs: *mut *mut APO_CONNECTION_PROPERTY,
    ) {
        // SAFETY: self.iapo_rt 有效；num_input/num_output 与 pp_inputs/pp_outputs 由
        // 父 APO 的 Process 按引擎契约原样转发（指针数组长度与帧数一致）。
        unsafe {
            self.iapo_rt
                .APOProcess(num_input, pp_inputs, num_output, pp_outputs)
        }
    }

    // ── IAudioProcessingObjectConfiguration 委托 ─────────────────────────────

    /// 锁定子 APO（`LockForProcess`）。
    ///
    /// 失败**不阻塞父**锁定（降级立场；结果仅 Trace 不 return）。
    ///
    /// # Safety
    ///
    /// `pp_inputs` / `pp_outputs` 必须指向有效描述符指针数组，且描述符中的
    /// `pFormat`（`IAudioMediaType*`）和缓冲在调用期间保持有效。
    pub unsafe fn lock_for_process(
        &self,
        num_input: u32,
        pp_inputs: *mut *mut APO_CONNECTION_DESCRIPTOR,
        num_output: u32,
        pp_outputs: *mut *mut APO_CONNECTION_DESCRIPTOR,
    ) -> HRESULT {
        // windows-rs: LockForProcess(ppinputs: &[*const APO_CONNECTION_DESCRIPTOR], ...)。
        if num_input == 0 || pp_inputs.is_null() || num_output == 0 || pp_outputs.is_null() {
            return E_POINTER;
        }
        // SAFETY: 上方已检查指针非空且数量非零；引擎保证 pp_inputs 指向 num_input 个
        // 有效的 *const APO_CONNECTION_DESCRIPTOR；切片只在本次调用内使用。
        let inputs = unsafe {
            std::slice::from_raw_parts(
                pp_inputs as *const *const APO_CONNECTION_DESCRIPTOR,
                num_input as usize,
            )
        };
        // SAFETY: 同输入侧。非空/非零已检查，指针数组长度与 num_output 一致。
        let outputs = unsafe {
            std::slice::from_raw_parts(
                pp_outputs as *const *const APO_CONNECTION_DESCRIPTOR,
                num_output as usize,
            )
        };
        // SAFETY: self.iapo_cfg 有效；inputs/outputs 为上述切片，调用期间存活。
        unsafe { self.iapo_cfg.LockForProcess(inputs, outputs) }
            .map(|_| S_OK)
            .unwrap_or_else(|e| e.into())
    }

    /// 解锁子 APO（`UnlockForProcess`）。
    ///
    /// 失败**不阻塞父**解锁（UnlockForProcess 无重试语义，
    /// 子 APO 可能已部分解锁，父继续自身流程 + 日志；child 标记需重置，下次 Lock 前 reset）。
    pub fn unlock_for_process(&self) -> HRESULT {
        // SAFETY: self.iapo_cfg 有效；UnlockForProcess 无参数无出参。
        unsafe { self.iapo_cfg.UnlockForProcess() }
            .map(|_| S_OK)
            .unwrap_or_else(|e| e.into())
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// 测试说明
// ══════════════════════════════════════════════════════════════════════════════

// ChildApo 类型化接口方案下**无法安全构造 null 接口做防御性测试**：
// windows-rs 接口 Drop 会对接口引用调用 IUnknown::Release。null 引用（裸指针时代的
// release_raw 有判空，类型化方案无）会解引用 vtable → STATUS_STACK_BUFFER_OVERRUN 崩溃。
// 故删除全部「null 接口防御性检查」测试（原 7 个），避免测试进程 abort。
//
// ChildApo::create / 委托链测试需真实 COM + 已注册 APO，跳过单元测试，
// 留 CLI 端到端验证（与 听感验证同理）。
// 正确的纯逻辑测试见 install/device/slots.rs（childApo GUID 解析 + 全量判定）。
