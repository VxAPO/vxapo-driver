//! install/audiodg 模块根：DisableProtectedAudioDG 检查与修复
//!
//! 保护模式阻止第三方 APO 加载。通过注册表
//! `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Audio` 下的
//! `DisableProtectedAudioDG`（REG_DWORD）控制。

mod endpoint;
mod service;
mod state;

pub(crate) use endpoint::restart_endpoint_device;
pub use service::{
    ensure_audio_service_running, restart_audio_service_wait, start_audio_service_with_dependents,
    stop_audio_service, stop_audio_service_with_dependents, wait_for_audiodg_exit,
};
pub(crate) use state::{disable, ensure_can_load};

#[cfg(test)]
mod tests;
