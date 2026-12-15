//! sys/registry 路径拆分、子树删除、版本判定与 .reg 导出。

use windows::Win32::System::Registry::{
    HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_CONFIG, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE,
    HKEY_USERS, RegDeleteTreeW,
};
use windows::core::HSTRING;

use super::error::{err_from_hr, is_not_found, win32_ok};
use super::key::RegKey;
use super::value::RegValue;
use crate::utils::vx_error::{Result, VxApoError};

/// 拆分路径为根键 + 子键。
pub fn split_key(path: &str) -> Result<(HKEY, &str)> {
    let (root_str, rest) = match path.split_once('\\') {
        Some((r, rest)) => (r.to_uppercase(), rest),
        None => (path.to_uppercase(), ""),
    };
    let root = match root_str.as_str() {
        "HKLM" | "HKEY_LOCAL_MACHINE" => HKEY_LOCAL_MACHINE,
        "HKCU" | "HKEY_CURRENT_USER" => HKEY_CURRENT_USER,
        "HKCR" | "HKEY_CLASSES_ROOT" => HKEY_CLASSES_ROOT,
        "HKU" | "HKEY_USERS" => HKEY_USERS,
        "HKCC" | "HKEY_CURRENT_CONFIG" => HKEY_CURRENT_CONFIG,
        _ => return Err(err_from_hr(windows::core::HRESULT(0x8007_001Bu32 as i32))),
    };
    Ok((root, rest))
}

/// 递归删除子树（幂等，只用路径即可）。
pub fn delete_tree(root: HKEY, sub_key: &str) -> Result<()> {
    let sub_key = HSTRING::from(sub_key);
    // SAFETY: root 为调用方保证有效的 HKEY，sub_key 为存活 HSTRING 且是相对 root 的
    // 完整子键路径；键不存在时按幂等成功处理。
    let err = unsafe { RegDeleteTreeW(root, &sub_key) };
    if err.0 == 0 || is_not_found(err) {
        Ok(())
    } else {
        win32_ok(err)
    }
}

/// 读取 `HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion` 检查 Windows 版本。
pub fn is_windows_version_at_least(major: u32, minor: u32, build: u32) -> Result<bool> {
    let key = RegKey::open(
        HKEY_LOCAL_MACHINE,
        r"SOFTWARE\Microsoft\Windows NT\CurrentVersion",
    )?;
    let cur_major = key
        .read_dword_value("CurrentMajorVersionNumber")
        .unwrap_or(0);
    let cur_minor = key
        .read_dword_value("CurrentMinorVersionNumber")
        .unwrap_or(0);
    let cur_build = key
        .read_sz_value("CurrentBuildNumber")
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(0);
    let cur = (cur_major, cur_minor, cur_build);
    let target = (major, minor, build);
    Ok(cur >= target)
}

/// 递归导出注册表键为 `.reg` 文件（UTF-16LE with BOM），用于安装前备份。
pub fn save_to_file(root: HKEY, sub_key: &str, path: &str) -> Result<()> {
    let key = RegKey::open(root, sub_key)?;
    let mut content = String::new();
    content.push_str("Windows Registry Editor Version 5.00\r\n\r\n");
    dump_key_recursive(&key, "", sub_key, root_display_name(root), &mut content)?;
    let mut bytes = vec![0xFF, 0xFE]; // UTF-16LE BOM
    let mut utf16: Vec<u8> = content
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    bytes.append(&mut utf16);
    std::fs::write(path, bytes).map_err(|e| {
        let code = e.raw_os_error().unwrap_or(5) as u32 & 0xFFFF;
        err_from_hr(windows::core::HRESULT((0x8007_0000u32 | code) as i32))
    })?;
    Ok(())
}

/// 递归导出键及子键（`save_to_file` 内部）。
fn dump_key_recursive(
    key: &RegKey,
    display_path: &str,
    sub_key: &str,
    root_display: &str,
    content: &mut String,
) -> Result<()> {
    let full_display = if display_path.is_empty() {
        sub_key.to_string()
    } else {
        format!("{}\\{}", display_path, sub_key)
    };

    content.push_str(&format!("[{}\\{}]\r\n", root_display, full_display));

    // 枚举本键所有值。
    let value_names = key.enum_values()?;
    for name in &value_names {
        match key.read_value(name) {
            Ok(value) => {
                let display_name = if name.is_empty() { "@" } else { name };
                match value {
                    RegValue::Sz(s) => {
                        content.push_str(&format!("\"{}\"={}\r\n", display_name, format_reg_sz(&s)))
                    }
                    RegValue::Dword(d) => {
                        content.push_str(&format!("\"{}\"=dword:{:08x}\r\n", display_name, d))
                    }
                    RegValue::Qword(q) => {
                        // .reg 的 QWORD 类型为 hex(b)：8 字节完整小端序。
                        let bytes = q.to_le_bytes();
                        let hex: Vec<String> = bytes.iter().map(|x| format!("{:02x}", x)).collect();
                        content.push_str(&format!(
                            "\"{}\"=hex(b):{}\r\n",
                            display_name,
                            hex.join(",")
                        ));
                    }
                    RegValue::Binary(b) => {
                        let hex: Vec<String> = b.iter().map(|x| format!("{:02x}", x)).collect();
                        content.push_str(&format!(
                            "\"{}\"=hex:{}\r\n",
                            display_name,
                            hex.join(",")
                        ));
                    }
                    RegValue::MultiSz(v) => {
                        // .reg 的 REG_MULTI_SZ 为 hex(7)：每项 UTF-16LE hex + 00,00
                        // 终止，列表末尾再补 00,00 双终止（写转义文本的 .reg 无效）。
                        let mut hex: Vec<String> = Vec::new();
                        for item in v {
                            for u in item.encode_utf16() {
                                hex.push(format!("{:02x}", (u & 0xFF) as u8));
                                hex.push(format!("{:02x}", (u >> 8) as u8));
                            }
                            hex.push("00".to_string());
                            hex.push("00".to_string());
                        }
                        hex.push("00".to_string());
                        hex.push("00".to_string());
                        content.push_str(&format!(
                            "\"{}\"=hex(7):{}\r\n",
                            display_name,
                            hex.join(",")
                        ));
                    }
                }
            }
            Err(e) => {
                return Err(VxApoError::Registry(format!(
                    "save_to_file: 读取值 {name} 失败：{e}"
                )));
            }
        }
    }
    content.push('\n');

    // 递归子键。
    let sub_keys = key.enum_sub_keys()?;
    for child in &sub_keys {
        let child_key = key.open_sub_key(child)?;
        dump_key_recursive(&child_key, &full_display, child, root_display, content)?;
    }

    Ok(())
}

/// `.reg` 的 REG_SZ 值文本：无控制字符时写引号转义文本，含控制字符时写 `hex(1)`。
///
/// `.reg` 引号文本无法表达换行/制表符，`hex(1)` 写 UTF-16LE 字节（含结尾 NUL），
/// regedit 导入时还原为 REG_SZ。
pub(super) fn format_reg_sz(s: &str) -> String {
    if s.chars().any(|c| c.is_control()) {
        let mut hex: Vec<String> = Vec::new();
        for u in s.encode_utf16().chain(std::iter::once(0)) {
            hex.push(format!("{:02x}", (u & 0xFF) as u8));
            hex.push(format!("{:02x}", (u >> 8) as u8));
        }
        format!("hex(1):{}", hex.join(","))
    } else {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

/// 根键 → `.reg` 文件头部名称（按实际根键写出）。
fn root_display_name(root: HKEY) -> &'static str {
    if root.0 == HKEY_LOCAL_MACHINE.0 {
        "HKEY_LOCAL_MACHINE"
    } else if root.0 == HKEY_CURRENT_USER.0 {
        "HKEY_CURRENT_USER"
    } else if root.0 == HKEY_CLASSES_ROOT.0 {
        "HKEY_CLASSES_ROOT"
    } else if root.0 == HKEY_USERS.0 {
        "HKEY_USERS"
    } else if root.0 == HKEY_CURRENT_CONFIG.0 {
        "HKEY_CURRENT_CONFIG"
    } else {
        "HKEY_LOCAL_MACHINE"
    }
}
