//! sys/registry 注册表键句柄与读写枚举操作。

use windows::Win32::System::Registry::{
    HKEY, REG_BINARY, REG_DWORD, REG_MULTI_SZ, REG_OPEN_CREATE_OPTIONS, REG_QWORD, REG_SZ,
    REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegEnumKeyExW,
    RegEnumValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::core::{HSTRING, PCWSTR};

use super::error::{
    SAM_ALL, SAM_READ, SAM_SET_VALUE, err_from_hr, is_not_found, win32_err, win32_ok,
};
use super::value::{RegValue, parse_multi_sz, read_raw_value, utf16_bytes_to_string};
use crate::utils::vx_error::Result;

/// 注册表键句柄（RAII）。
#[derive(Debug)]
pub struct RegKey {
    pub(super) handle: HKEY,
}

// SAFETY: HKEY 为值语义句柄（内部无借用状态），Windows 注册表句柄跨线程
// 传递/使用合法；RAII Drop 只在句柄最后持有者释放时 RegCloseKey。
unsafe impl Send for RegKey {}
// SAFETY: Windows 注册表句柄本身可跨线程使用；本类型的 &self 方法只把 handle 传给
// Reg* 读写 API，不暴露无同步的可变状态，句柄释放只发生在 Drop（独占 &mut self）。
unsafe impl Sync for RegKey {}

impl Drop for RegKey {
    fn drop(&mut self) {
        // SAFETY: handle 由 open/create 成功返回并只在本结构持有；Drop 每个实例只跑一次，
        // RegCloseKey 的失败（句柄已无效）无害，故忽略返回值。
        unsafe {
            let _ = RegCloseKey(self.handle);
        }
    }
}

impl RegKey {
    /// 以 KEY_READ 打开子键。
    pub fn open(root: HKEY, sub_key: &str) -> Result<Self> {
        let sub_key = HSTRING::from(sub_key);
        let mut handle = HKEY::default();
        // SAFETY: root 为预定义 HKEY 或本进程持有的有效句柄；sub_key 是存活至调用结束的
        // NUL 结尾 HSTRING；&mut handle 仅为出参，成功后由 RegKey 接管其所有权。
        let err = unsafe { RegOpenKeyExW(root, &sub_key, None, SAM_READ, &mut handle) };
        win32_ok(err)?;
        Ok(Self { handle })
    }

    /// 打开子键；键不存在（错误码 2/3）返回 `Ok(None)`，其余错误返回 `Err`。
    ///
    /// 保留「不存在」与「访问失败」的区分：调用方据此决定新建键还是上报权限错误。
    pub fn open_if_exists(root: HKEY, sub_key: &str) -> Result<Option<Self>> {
        let sub_key = HSTRING::from(sub_key);
        let mut handle = HKEY::default();
        // SAFETY: root 为预定义 HKEY 或本进程持有的有效句柄；sub_key 是存活至调用结束的
        // NUL 结尾 HSTRING；&mut handle 仅为出参，成功后由 RegKey 接管其所有权。
        let err = unsafe { RegOpenKeyExW(root, &sub_key, None, SAM_READ, &mut handle) };
        if err.0 == 0 {
            Ok(Some(Self { handle }))
        } else if is_not_found(err) {
            Ok(None)
        } else {
            Err(win32_err(err))
        }
    }

    /// 创建或打开子键（KEY_ALL_ACCESS）。
    ///
    /// **MMDevices 注意**：Windows 对 `MMDevices\...\Properties` 键的 ACL 仅授予
    /// Administrators `SetValue,ReadKey`（无 CreateSubKey），此场景请求 KEY_ALL_ACCESS
    /// 会因含 KEY_CREATE_SUB_KEY 位而拒绝访问（0x80070005）。已存在的键请用
    /// [`Self::open_for_write`]（仅 KEY_SET_VALUE|KEY_QUERY_VALUE），新建键才用 create。
    pub fn create(root: HKEY, sub_key: &str) -> Result<Self> {
        let sub_key = HSTRING::from(sub_key);
        let mut handle = HKEY::default();
        let opts = REG_OPEN_CREATE_OPTIONS(0); // REG_OPTION_NON_VOLATILE

        // SAFETY: root/sub_key 有效且存活，SAM_ALL 由常量给出，handle 为出参；
        // 仅在返回成功（win32_ok 校验）时被 RegKey 接管。
        let err = unsafe {
            RegCreateKeyExW(
                root,
                &sub_key,
                None,
                PCWSTR::null(),
                opts,
                SAM_ALL,
                None,
                &mut handle,
                None,
            )
        };
        win32_ok(err)?;
        Ok(Self { handle })
    }

    /// 以 KEY_SET_VALUE|KEY_QUERY_VALUE 打开已存在子键（写值/删值用）。
    ///
    /// MMDevices 端点键 ACL 只给 Administrators SetValue/ReadKey，请求含 CreateSubKey
    /// 的 KEY_ALL_ACCESS 会被拒。只请求写值所需的最小权限即可成功。
    pub fn open_for_write(root: HKEY, sub_key: &str) -> Result<Self> {
        let sub_key = HSTRING::from(sub_key);
        let mut handle = HKEY::default();
        // SAFETY: root 有效、sub_key 为存活 HSTRING、handle 为出参；
        // 仅申请 KEY_SET_VALUE|KEY_QUERY_VALUE，不触发 ACL 超权限问题。
        let err = unsafe { RegOpenKeyExW(root, &sub_key, None, SAM_SET_VALUE, &mut handle) };
        win32_ok(err)?;
        Ok(Self { handle })
    }

    /// 打开子键（委托 open）。
    pub fn open_sub_key(&self, sub_key: &str) -> Result<Self> {
        Self::open(self.handle, sub_key)
    }

    /// 返回底层句柄。
    pub fn handle(&self) -> HKEY {
        self.handle
    }

    /// 自动识别类型读取。
    pub fn read_value(&self, name: &str) -> Result<RegValue> {
        let name = HSTRING::from(name);
        let (value_type, buf) = read_raw_value(|buf, size, value_type| {
            // SAFETY: self.handle 有效（RegKey 不变量）；name 为存活 HSTRING；
            // buf 按上一次查询返回的 size 分配，API 只写入 buf 的前 size 字节。
            unsafe {
                RegQueryValueExW(
                    self.handle,
                    &name,
                    None,
                    Some(value_type),
                    buf.map(|b| b.as_mut_ptr()),
                    Some(size),
                )
            }
        })?;

        let value = match value_type {
            t if t == REG_SZ || t == REG_VALUE_TYPE(0x0002 /* REG_EXPAND_SZ */) => {
                RegValue::Sz(utf16_bytes_to_string(&buf))
            }
            t if t == REG_DWORD => {
                if buf.len() >= 4 {
                    RegValue::Dword(u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]))
                } else {
                    // 数据损坏不可静默（审查 #6）：截断为 0 会掩盖注册表问题。
                    return Err(err_from_hr(windows::core::HRESULT(0x8007_000Du32 as i32)));
                }
            }
            t if t == REG_QWORD => {
                if buf.len() >= 8 {
                    RegValue::Qword(u64::from_le_bytes([
                        buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7],
                    ]))
                } else {
                    return Err(err_from_hr(windows::core::HRESULT(0x8007_000Du32 as i32)));
                }
            }
            t if t == REG_BINARY => RegValue::Binary(buf),
            t if t == REG_MULTI_SZ => RegValue::MultiSz(parse_multi_sz(&buf)),
            _ => RegValue::Binary(buf),
        };
        Ok(value)
    }

    /// 读取 REG_SZ。
    pub fn read_sz_value(&self, name: &str) -> Result<String> {
        match self.read_value(name)? {
            RegValue::Sz(s) => Ok(s),
            _ => Err(err_from_hr(windows::core::HRESULT(0x8000_000Du32 as i32))),
        }
    }

    /// read_sz_value 的 Option 包装。
    pub fn read_sz(&self, name: &str) -> Option<String> {
        self.read_sz_value(name).ok()
    }

    /// 读取 REG_DWORD。
    pub fn read_dword_value(&self, name: &str) -> Result<u32> {
        match self.read_value(name)? {
            RegValue::Dword(d) => Ok(d),
            _ => Err(err_from_hr(windows::core::HRESULT(0x8000_000Du32 as i32))),
        }
    }

    /// 读取 REG_BINARY。
    pub fn read_binary_value(&self, name: &str) -> Result<Vec<u8>> {
        match self.read_value(name)? {
            RegValue::Binary(b) => Ok(b),
            _ => Err(err_from_hr(windows::core::HRESULT(0x8000_000Du32 as i32))),
        }
    }

    /// 读取 REG_MULTI_SZ。
    pub fn read_multi_value(&self, name: &str) -> Result<Vec<String>> {
        match self.read_value(name)? {
            RegValue::MultiSz(v) => Ok(v),
            _ => Err(err_from_hr(windows::core::HRESULT(0x8000_000Du32 as i32))),
        }
    }

    /// 检查值是否存在。
    ///
    /// - `Ok(true)`：值存在；
    /// - `Ok(false)`：值不存在（ERROR_FILE_NOT_FOUND / ERROR_PATH_NOT_FOUND）；
    /// - `Err`：访问失败等其它错误（审查 #6：不得把 ERROR_ACCESS_DENIED 当不存在）。
    pub fn value_exists(&self, name: &str) -> Result<bool> {
        let name = HSTRING::from(name);
        // SAFETY: 只做存在性探测，句柄与 name 有效，所有输出参数为 None，
        // 不涉及任何缓冲区读写。
        let err = unsafe { RegQueryValueExW(self.handle, &name, None, None, None, None) };
        if err.0 == 0 {
            Ok(true)
        } else if is_not_found(err) {
            Ok(false)
        } else {
            win32_ok(err)?;
            unreachable!()
        }
    }

    /// 检查当前键下指定子键是否存在。
    ///
    /// - `Ok(true)`：子键存在；
    /// - `Ok(false)`：子键不存在（错误码 2/3）；
    /// - `Err`：访问失败等其它错误。
    pub fn key_exists_child(&self, sub_key: &str) -> Result<bool> {
        Ok(Self::open_if_exists(self.handle, sub_key)?.is_some())
    }

    /// 枚举所有子键名称。
    ///
    /// **设备枚举的底层能力源**（供 `install/device/info::enumerate_devices` 遍历 MMDevices 子键）。
    pub fn enum_sub_keys(&self) -> Result<Vec<String>> {
        use windows::core::PWSTR;

        let mut names = Vec::new();
        let mut index = 0u32;
        loop {
            let mut buf = vec![0u16; 512];
            loop {
                let mut len = buf.len() as u32;
                // SAFETY: buf 为 512 个 u16 的独立栈外缓冲，len 以其容量初始化（API 输入
                // 上限、输出实际长度）；self.handle 有效，index 由循环递增。
                let err = unsafe {
                    RegEnumKeyExW(
                        self.handle,
                        index,
                        Some(PWSTR(buf.as_mut_ptr())),
                        &mut len,
                        None,
                        None,
                        None,
                        None,
                    )
                };
                if err.0 == 0 {
                    names.push(String::from_utf16_lossy(&buf[..len as usize]));
                    index += 1;
                    break;
                } else if is_not_found(err) || err.0 == 259
                /* ERROR_NO_MORE_ITEMS */
                {
                    return Ok(names);
                } else if err.0 == 234
                /* ERROR_MORE_DATA */
                {
                    // 超长名扩容重试（上限 32767，审查 #6）。
                    let new_len = (buf.len() * 2).max(len as usize).min(32767);
                    if new_len <= buf.len() {
                        win32_ok(err)?;
                    }
                    buf.resize(new_len, 0);
                    continue;
                } else {
                    win32_ok(err)?;
                }
            }
        }
    }

    /// 枚举所有值名称（含默认值 `""`）。
    pub fn enum_values(&self) -> Result<Vec<String>> {
        use windows::core::PWSTR;

        let mut names = Vec::new();
        let mut index = 0u32;
        loop {
            let mut buf = vec![0u16; 512];
            loop {
                let mut len = buf.len() as u32;
                // SAFETY: buf 容量足够且以 len 传入，句柄有效；
                // API 只写 buf 与其长度，不越界。
                let err = unsafe {
                    RegEnumValueW(
                        self.handle,
                        index,
                        Some(PWSTR(buf.as_mut_ptr())),
                        &mut len,
                        None,
                        None,
                        None,
                        None,
                    )
                };
                if err.0 == 0 {
                    names.push(String::from_utf16_lossy(&buf[..len as usize]));
                    index += 1;
                    break;
                } else if is_not_found(err) || err.0 == 259
                /* ERROR_NO_MORE_ITEMS */
                {
                    return Ok(names);
                } else if err.0 == 234
                /* ERROR_MORE_DATA */
                {
                    let new_len = (buf.len() * 2).max(len as usize).min(32767);
                    if new_len <= buf.len() {
                        win32_ok(err)?;
                    }
                    buf.resize(new_len, 0);
                    continue;
                } else {
                    win32_ok(err)?;
                }
            }
        }
    }

    /// 读取 GUID，支持 REG_BINARY（16 字节 LE）和 REG_SZ。
    pub fn get_guid_string(&self, name: &str) -> Result<String> {
        let value = self.read_value(name)?;
        match value {
            RegValue::Binary(b) if b.len() >= 16 => {
                let guid = windows::core::GUID {
                    data1: u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
                    data2: u16::from_le_bytes([b[4], b[5]]),
                    data3: u16::from_le_bytes([b[6], b[7]]),
                    data4: [b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]],
                };
                Ok(crate::sys::com::prelude::guid_to_string(&guid))
            }
            RegValue::Sz(s) => Ok(s),
            _ => Err(err_from_hr(windows::core::HRESULT(0x8000_000Du32 as i32))),
        }
    }

    /// 写入 REG_SZ。
    pub fn write_sz(&self, name: &str, value: &str) -> Result<()> {
        let name = HSTRING::from(name);
        let mut bytes: Vec<u8> = value.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        bytes.extend_from_slice(&[0, 0]); // null terminator

        // SAFETY: bytes 为 UTF-16LE + 单个 NUL 终止的 REG_SZ 布局，长度以字节数传入；
        // &bytes 在调用期间存活，self.handle 具备 KEY_SET_VALUE。
        let err = unsafe { RegSetValueExW(self.handle, &name, None, REG_SZ, Some(&bytes)) };
        win32_ok(err)
    }

    /// 写入 REG_DWORD。
    pub fn write_dword(&self, name: &str, value: u32) -> Result<()> {
        let name = HSTRING::from(name);
        let data = value.to_le_bytes();
        // SAFETY: data 是 4 字节 LE 布局、与 REG_DWORD 类型一致；切片在调用期间存活，
        // self.handle 具备 KEY_SET_VALUE。
        let err = unsafe { RegSetValueExW(self.handle, &name, None, REG_DWORD, Some(&data)) };
        win32_ok(err)
    }

    /// 写入 REG_QWORD。
    ///
    /// 读侧 `read_value` 已支持 QWORD，写侧补齐后可 round-trip（.reg 导出/备份需要）。
    pub fn write_qword(&self, name: &str, value: u64) -> Result<()> {
        let name = HSTRING::from(name);
        let data = value.to_le_bytes();
        // SAFETY: data 是 8 字节 LE 布局、与 REG_QWORD 类型一致；其余同 write_dword。
        let err = unsafe { RegSetValueExW(self.handle, &name, None, REG_QWORD, Some(&data)) };
        win32_ok(err)
    }

    /// 写入 REG_BINARY。
    pub fn write_binary(&self, name: &str, data: &[u8]) -> Result<()> {
        let name = HSTRING::from(name);
        // SAFETY: data 为调用方提供的字节切片，长度按字节数传递；切片与 name 在调用
        // 期间存活，self.handle 具备 KEY_SET_VALUE。
        let err = unsafe { RegSetValueExW(self.handle, &name, None, REG_BINARY, Some(data)) };
        win32_ok(err)
    }

    /// 按 [`RegValue`] 的类型写回值（`.reg` 备份恢复、事务回滚用）。
    ///
    /// `RegValue::Sz` 统一写 REG_SZ；读取时 REG_EXPAND_SZ 会归一为 `Sz`，写回后类型为 REG_SZ。
    pub fn write_value(&self, name: &str, value: &RegValue) -> Result<()> {
        match value {
            RegValue::Sz(s) => self.write_sz(name, s),
            RegValue::Dword(d) => self.write_dword(name, *d),
            RegValue::Qword(q) => self.write_qword(name, *q),
            RegValue::Binary(b) => self.write_binary(name, b),
            RegValue::MultiSz(v) => self.write_multi_value(name, v),
        }
    }

    /// 写入 REG_MULTI_SZ（多字符串，双 null 结束）。
    ///
    /// APO 处理模式注册（EAPO DeviceAPOInfo.cpp 74-77/603-638）：
    /// `{d3993a3f-...},{PID}` 槽位的 ProcessingModes 值是 REG_MULTI_SZ，
    /// 值 = 处理模式 GUID（如 AUDIO_SIGNALPROCESSINGMODE_DEFAULT）。Windows
    /// 音频引擎按此值判定「该槽位 APO 参与哪个处理模式」，缺了它父槽位 APO 不被加载。
    pub fn write_multi_value(&self, name: &str, values: &[String]) -> Result<()> {
        let name = HSTRING::from(name);
        // REG_MULTI_SZ 布局：各字符串 UTF-16LE + \0，最后双 \0 结束。
        let mut bytes: Vec<u8> = Vec::new();
        for v in values {
            for u in v.encode_utf16() {
                bytes.extend_from_slice(&u.to_le_bytes());
            }
            bytes.extend_from_slice(&[0, 0]); // 每项 null 终止
        }
        bytes.extend_from_slice(&[0, 0]); // 列表结束（双 null）

        // SAFETY: bytes 为 REG_MULTI_SZ 布局（每项 NUL 终止 + 双 NUL 结尾），长度以字节
        // 数传入；切片在调用期间存活，self.handle 具备 KEY_SET_VALUE。
        let err = unsafe { RegSetValueExW(self.handle, &name, None, REG_MULTI_SZ, Some(&bytes)) };
        win32_ok(err)
    }

    /// 删除值（幂等）。
    pub fn delete_value(&self, name: &str) -> Result<()> {
        let name = HSTRING::from(name);
        // SAFETY: name 为存活 HSTRING，self.handle 由本结构持有；值不存在时返回
        // ERROR_FILE_NOT_FOUND，由调用方按幂等成功处理。
        let err = unsafe { RegDeleteValueW(self.handle, &name) };
        if err.0 == 0 || is_not_found(err) {
            Ok(())
        } else {
            win32_ok(err)
        }
    }

    /// 递归删除当前键下的直接/间接子键（幂等）。
    ///
    /// `relative_child` 是**相对当前句柄的子键路径**（如 `"Child"`），不是完整
    /// 注册表路径。`RegDeleteTreeW` 的 name 相对句柄解析，传完整路径会静默
    /// 空操作（语义修正，审查 #7 根因）。删除整棵绝对路径子树请用
    /// [`delete_tree`]。
    pub fn delete_sub_key(&self, relative_child: &str) -> Result<()> {
        let relative_child = HSTRING::from(relative_child);
        // SAFETY: relative_child 是相对 self.handle 的子键路径且为存活 HSTRING；
        // RegDeleteTreeW 递归删除该子树，键不存在时按幂等成功处理。
        let err = unsafe { RegDeleteTreeW(self.handle, &relative_child) };
        if err.0 == 0 || is_not_found(err) {
            Ok(())
        } else {
            win32_ok(err)
        }
    }
}
