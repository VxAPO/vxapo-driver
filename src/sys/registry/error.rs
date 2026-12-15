//! sys/registry 错误映射与 Win32 常量。

use windows::Win32::Foundation::WIN32_ERROR;
use windows::Win32::System::Registry::REG_SAM_FLAGS;

use crate::utils::vx_error::{Result, VxApoError};

/// Windows 错误码（`WIN32_ERROR`）→ `VxApoError::Registry`。
///
/// 本模块是注册表语义的唯一来源：把 Windows 错误在这里就归类为 `Registry`，
/// 上层调用点省去「windows 错误一律映射 Registry」的隐式转换。
pub(super) fn win32_err(err: WIN32_ERROR) -> VxApoError {
    err_from_hr(windows::core::HRESULT(
        (0x8007_0000u32 | (err.0 & 0xFFFF)) as i32,
    ))
}

/// HRESULT → `VxApoError::Registry`（保留系统错误文本，便于排障）。
pub(super) fn err_from_hr(hr: windows::core::HRESULT) -> VxApoError {
    VxApoError::Registry(windows::core::Error::from_hresult(hr).to_string())
}

/// 判断错误是否为「键/值不存在」（Win32 错误码 2/3）。
///
/// `VxApoError::Registry` 保留系统错误文本，其中含 `(0x80070002)` / `(0x80070003)`。
/// 调用方据此把「不存在」与「访问被拒」区分开。
pub(crate) fn is_not_found_error(err: &VxApoError) -> bool {
    match err {
        VxApoError::Registry(msg) => msg.contains("0x80070002") || msg.contains("0x80070003"),
        _ => false,
    }
}

pub(super) const SAM_READ: REG_SAM_FLAGS = REG_SAM_FLAGS(0x0002_0019); // KEY_READ = STANDARD_RIGHTS_READ | KEY_QUERY_VALUE | KEY_ENUMERATE_SUB_KEYS | KEY_NOTIFY
pub(super) const SAM_ALL: REG_SAM_FLAGS = REG_SAM_FLAGS(0x000F_003F); // KEY_ALL_ACCESS

// KEY_SET_VALUE | KEY_QUERY_VALUE（写值/删值，不含 KEY_CREATE_SUB_KEY）。
// MMDevices 端点 FxProperties 键 ACL 只给 Administrators SetValue,ReadKey，
// 请求 KEY_ALL_ACCESS（含 CreateSubKey 位）会超权限被 RegCreateKeyExW 拒绝（0x80070005）。
pub(super) const SAM_SET_VALUE: REG_SAM_FLAGS = REG_SAM_FLAGS(0x0000_0002 | 0x0000_0001);

/// ERROR_FILE_NOT_FOUND。
pub(super) const ERROR_FILE_NOT_FOUND: u32 = 2;
/// ERROR_PATH_NOT_FOUND。
pub(super) const ERROR_PATH_NOT_FOUND: u32 = 3;
/// ERROR_MORE_DATA：两次查询之间值变大时 `RegQueryValueExW` 返回该码。
pub(super) const ERROR_MORE_DATA: u32 = 234;
/// `read_raw_value` 的最大尝试次数（首次查询大小 + 至多 3 次按 234 扩容重试）。
pub(super) const READ_VALUE_ATTEMPTS: usize = 4;

pub(super) fn win32_ok(err: WIN32_ERROR) -> Result<()> {
    if err.0 == 0 {
        Ok(())
    } else {
        Err(win32_err(err))
    }
}

/// 判断错误码是否为 FILE_NOT_FOUND(2)/PATH_NOT_FOUND(3)。
pub(super) fn is_not_found(err: WIN32_ERROR) -> bool {
    err.0 == ERROR_FILE_NOT_FOUND || err.0 == ERROR_PATH_NOT_FOUND
}
