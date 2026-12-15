//! sys/registry 值类型与原始字节编码。

use windows::Win32::Foundation::WIN32_ERROR;
use windows::Win32::System::Registry::REG_VALUE_TYPE;

use super::error::{ERROR_MORE_DATA, READ_VALUE_ATTEMPTS, win32_err, win32_ok};
use crate::utils::vx_error::Result;

/// 读取原始值字节与类型；`ERROR_MORE_DATA`（234）时按 API 回填的 size 扩容重试。
///
/// `query` 封装一次 `RegQueryValueExW`：缓冲区为 `None` 时只查询类型与大小，
/// 为 `Some` 时读取数据；返回 0 表示成功，其余为 Win32 错误码。
pub(super) fn read_raw_value<F>(mut query: F) -> Result<(REG_VALUE_TYPE, Vec<u8>)>
where
    F: FnMut(Option<&mut [u8]>, &mut u32, &mut REG_VALUE_TYPE) -> WIN32_ERROR,
{
    let mut value_type = REG_VALUE_TYPE(0);
    let mut size = 0u32;
    win32_ok(query(None, &mut size, &mut value_type))?;
    for _ in 0..READ_VALUE_ATTEMPTS {
        let mut buf = vec![0u8; size as usize];
        let mut read_size = size;
        let err = query(Some(&mut buf), &mut read_size, &mut value_type);
        if err.0 == ERROR_MORE_DATA {
            size = read_size;
            continue;
        }
        win32_ok(err)?;
        buf.truncate(read_size as usize);
        return Ok((value_type, buf));
    }
    Err(win32_err(WIN32_ERROR(ERROR_MORE_DATA)))
}

/// 注册表值类型化表示。
#[derive(Debug, Clone, PartialEq)]
pub enum RegValue {
    Sz(String),
    Dword(u32),
    Qword(u64),
    Binary(Vec<u8>),
    MultiSz(Vec<String>),
}

/// UTF-16LE 字节流 → String（遇 null 停止）。
pub(super) fn utf16_bytes_to_string(buf: &[u8]) -> String {
    let mut units = Vec::with_capacity(buf.len() / 2);
    for chunk in buf.as_chunks::<2>().0 {
        let u = u16::from_le_bytes([chunk[0], chunk[1]]);
        if u == 0 {
            break;
        }
        units.push(u);
    }
    String::from_utf16_lossy(&units)
}

/// UTF-16LE 字节流 → Vec<String>（双 null 结束）。
pub(super) fn parse_multi_sz(buf: &[u8]) -> Vec<String> {
    let mut result = Vec::new();
    let mut current = Vec::new();
    for chunk in buf.as_chunks::<2>().0 {
        let u = u16::from_le_bytes([chunk[0], chunk[1]]);
        if u == 0 {
            if current.is_empty() {
                break;
            }
            result.push(String::from_utf16_lossy(&current));
            current.clear();
        } else {
            current.push(u);
        }
    }
    result
}
