//! install/audiodg 保护模式开关的注册表读写。

use crate::sys::registry::RegKey;
use crate::utils::vx_error::Result;
use windows::Win32::System::Registry::{HKEY, HKEY_LOCAL_MACHINE};

/// 注册表路径：HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Audio。
pub(super) const AUDIO_KEY_PATH: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Audio";

/// 值名：DisableProtectedAudioDG。
pub(super) const VALUE_NAME: &str = "DisableProtectedAudioDG";

/// 设置 DisableProtectedAudioDG = 1（禁用保护，允许第三方加载）。
///
/// 需要管理员权限（写入 HKLM）。
pub(crate) fn disable() -> Result<()> {
    let key = RegKey::create(HKEY_LOCAL_MACHINE, AUDIO_KEY_PATH)?;
    key.write_dword(VALUE_NAME, 1)?;
    Ok(())
}

/// 检查第三方 APO 是否可加载（只读，不写注册表）。
///
/// 由 object/apo/process/lock.rs 的 LockForProcess 调用。audiodg 以 LocalService 运行，
/// 无 HKLM 写权限；`DisableProtectedAudioDG` 由管理员安装流程写入。运行期读到
/// 未启用或读取失败时只记录告警与诊断日志，不阻断锁定。
pub(crate) fn ensure_can_load() {
    use std::sync::atomic::AtomicBool;
    static WARNED: AtomicBool = AtomicBool::new(false);
    let _ = ensure_can_load_at(HKEY_LOCAL_MACHINE, AUDIO_KEY_PATH, &WARNED);
}

/// `ensure_can_load` 的可注入路径实现（测试用 HKCU 键）。
pub(super) fn ensure_can_load_at(
    root: HKEY,
    path: &str,
    warned: &std::sync::atomic::AtomicBool,
) -> Result<()> {
    use std::sync::atomic::Ordering;
    let disabled = match is_disabled_at(root, path) {
        Ok(v) => v,
        Err(e) => {
            if !warned.swap(true, Ordering::Relaxed) {
                log::warn!("LockForProcess: 读取 DisableProtectedAudioDG 失败：{e}");
                crate::object::apo::config::diag_append(&format!(
                    "ensure_can_load read-fail err={e}"
                ));
            }
            return Ok(());
        }
    };
    if !disabled && !warned.swap(true, Ordering::Relaxed) {
        log::warn!(
            "LockForProcess: DisableProtectedAudioDG 未启用，第三方 APO 可能被保护模式阻止加载（由管理员安装流程写入）"
        );
        crate::object::apo::config::diag_append("ensure_can_load not-disabled");
    }
    Ok(())
}

/// 使用显式路径查询（`is_disabled` 与测试注入 HKCU 路径共用）。
pub(super) fn is_disabled_at(root: HKEY, path: &str) -> Result<bool> {
    let key = match RegKey::open_if_exists(root, path) {
        Ok(Some(k)) => k,
        Ok(None) => return Ok(false),
        Err(e) => return Err(e),
    };
    match key.read_dword_value(VALUE_NAME) {
        Ok(v) => Ok(v == 1),
        Err(e) => {
            if crate::sys::registry::is_not_found_error(&e) {
                Ok(false)
            } else {
                Err(e)
            }
        }
    }
}
