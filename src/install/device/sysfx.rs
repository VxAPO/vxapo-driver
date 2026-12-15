//! install/device/sysfx 模块根：Windows CAPX “设备默认效果”接管
//!
//! 背景（实证）：
//! - 通用 USB 音频设备（wdma_usb.inf）会在设备接口注册表
//!   `HKLM\SYSTEM\CurrentControlSet\Control\DeviceClasses\...\Device Parameters\MSFX\N`
//!   下写入“Microsoft Audio Home Theater Effects”（CAPX 系统效果模板）。
//! - 该模板包含两个微软 APO：StreamEffectClsid（`,5`）与 ModeEffectClsid（`,6`），
//!   并带 `{B13412EE-...}` 设置上下文。
//! - 只修改端点 `FxProperties` 时，Windows 重启/重新枚举端点后可能从该模板
//!   重新灌入微软 APO，导致“设备默认效果”开启时微软 APO 与 VxAPO 同时工作。
//!
//! 本模块负责：
//! 1. 按端点设备实例 + 节点类型定位对应的 `MSFX\N` 模板；
//! 2. 将微软 StreamEffectClsid 指向 VxAPO PreMix，并清除 ModeEffectClsid
//!    （避免 VxAPO PostMix 与微软 MFX/EFX 重复处理）；
//! 3. 在 VxAPO 安装信息区保存原始值，卸载时恢复微软默认效果。

mod heal;
mod plan;
mod types;

pub use heal::*;
pub(super) use plan::plan_takeover_for_key;
pub use plan::*;
pub use types::*;

#[cfg(test)]
mod tests;
