//! object/apo/aggregate 模块根：COM 聚合委托外壳
//!
//! Windows 音频引擎**强制用聚合模式（pUnkOuter 非空）创建 APO**（探针实证 punkouter_null=false）。
//! windows-rs 0.62 `#[implement]` 生成的 IUnknown 自包含、**不委托**，引擎聚合创建后
//! 经外层链 QI(IAudioProcessingObject) 走不到 inner → 弃用对象 → 完全无声。
//!
//! 本模块实现 EAPO 聚合语义 + 多接口 offset 布局（EqualizerAPO.cpp / .h）：
//! - EAPO 用 C++ 多重继承：NonDelegatingQI 对 IAPO/RT/Config/ASE 返回**各自不同 this 偏移**
//! - 多接口必须返回各自不同的 this：同一 this 会让引擎 QI(RT) 拿到错位 vtable
//!   （RT.APOProcess 错到 IAPO.GetLatency）→ 引擎判 vtable 无效 → 弃用+零方法
//! - NApo 布局为 **4 个独立 vtable 指针字段**，QI 返回对应字段地址（标准 COM
//!   多接口偏移），stub 方法用 offset 从接口指针还原 NApo 基址
//! - AddRef/Release **自维护**（NonDelegating 语义，EAPO:541-555）
//! - 接口方法：转发到内部 `ApoObject`（复用全部 DSP 逻辑）

use std::sync::atomic::AtomicU32;

mod create;
mod vtable;

pub use create::{create_aggregate, release_aggregate};
pub use vtable::NApo;

/// 聚合实例生命周期计数（诊断）：`create_aggregate` 成功 +1，
/// `na_release` 归零析构 -1。用于验证“audiodg 实例是否泄漏”
/// （实测：设置页卡顿在重启后消失，怀疑实例未释放累积）。
pub(crate) static AGG_CREATED: AtomicU32 = AtomicU32::new(0);
pub(crate) static AGG_DESTROYED: AtomicU32 = AtomicU32::new(0);

#[cfg(test)]
mod tests;
