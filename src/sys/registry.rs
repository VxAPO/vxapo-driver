//! sys/registry.rs — 注册表模块，按 windows-rs 0.62.2 真实 API

use windows::Win32::Foundation::WIN32_ERROR;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_CONFIG, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE,
    HKEY_USERS, REG_BINARY, REG_DWORD, REG_MULTI_SZ, REG_OPEN_CREATE_OPTIONS, REG_QWORD,
    REG_SAM_FLAGS, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteTreeW,
    RegDeleteValueW, RegEnumKeyExW, RegEnumValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::core::{HSTRING, PCWSTR};

use crate::utils::vx_error::{Result, VxApoError};

/// Windows 错误码（`WIN32_ERROR`）→ `VxApoError::Registry`。
///
/// 本模块是注册表语义的唯一来源：把 Windows 错误在这里就归类为 `Registry`，
/// 上层调用点省去「windows 错误一律映射 Registry」的隐式转换。
fn win32_err(err: WIN32_ERROR) -> VxApoError {
    err_from_hr(windows::core::HRESULT(
        (0x8007_0000u32 | (err.0 & 0xFFFF)) as i32,
    ))
}

/// HRESULT → `VxApoError::Registry`（保留系统错误文本，便于排障）。
fn err_from_hr(hr: windows::core::HRESULT) -> VxApoError {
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

const SAM_READ: REG_SAM_FLAGS = REG_SAM_FLAGS(0x0002_0019); // KEY_READ = STANDARD_RIGHTS_READ | KEY_QUERY_VALUE | KEY_ENUMERATE_SUB_KEYS | KEY_NOTIFY
const SAM_ALL: REG_SAM_FLAGS = REG_SAM_FLAGS(0x000F_003F); // KEY_ALL_ACCESS

// KEY_SET_VALUE | KEY_QUERY_VALUE（写值/删值，不含 KEY_CREATE_SUB_KEY）。
// MMDevices 端点 FxProperties 键 ACL 只给 Administrators SetValue,ReadKey，
// 请求 KEY_ALL_ACCESS（含 CreateSubKey 位）会超权限被 RegCreateKeyExW 拒绝（0x80070005）。
const SAM_SET_VALUE: REG_SAM_FLAGS = REG_SAM_FLAGS(0x0000_0002 | 0x0000_0001);

/// ERROR_FILE_NOT_FOUND。
const ERROR_FILE_NOT_FOUND: u32 = 2;
/// ERROR_PATH_NOT_FOUND。
const ERROR_PATH_NOT_FOUND: u32 = 3;
/// ERROR_MORE_DATA：两次查询之间值变大时 `RegQueryValueExW` 返回该码。
const ERROR_MORE_DATA: u32 = 234;
/// `read_raw_value` 的最大尝试次数（首次查询大小 + 至多 3 次按 234 扩容重试）。
const READ_VALUE_ATTEMPTS: usize = 4;

fn win32_ok(err: WIN32_ERROR) -> Result<()> {
    if err.0 == 0 {
        Ok(())
    } else {
        Err(win32_err(err))
    }
}

/// 读取原始值字节与类型；`ERROR_MORE_DATA`（234）时按 API 回填的 size 扩容重试。
///
/// `query` 封装一次 `RegQueryValueExW`：缓冲区为 `None` 时只查询类型与大小，
/// 为 `Some` 时读取数据；返回 0 表示成功，其余为 Win32 错误码。
fn read_raw_value<F>(mut query: F) -> Result<(REG_VALUE_TYPE, Vec<u8>)>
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

/// 注册表键句柄（RAII）。
#[derive(Debug)]
pub struct RegKey {
    handle: HKEY,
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

/// UTF-16LE 字节流 → String（遇 null 停止）。
fn utf16_bytes_to_string(buf: &[u8]) -> String {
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
fn parse_multi_sz(buf: &[u8]) -> Vec<String> {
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

/// 判断错误码是否为 FILE_NOT_FOUND(2)/PATH_NOT_FOUND(3)。
fn is_not_found(err: WIN32_ERROR) -> bool {
    err.0 == ERROR_FILE_NOT_FOUND || err.0 == ERROR_PATH_NOT_FOUND
}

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
fn format_reg_sz(s: &str) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Registry::HKEY_CURRENT_USER;

    const TEST_ROOT: HKEY = HKEY_CURRENT_USER;
    const TEST_KEY: &str = r"SOFTWARE\VxAPO_Test_Registry";

    #[test]
    fn create_write_read_roundtrip() {
        let _ = delete_tree(TEST_ROOT, TEST_KEY);
        let key = RegKey::create(TEST_ROOT, TEST_KEY).unwrap();

        key.write_sz("TestSz", "hello").unwrap();
        key.write_dword("TestDword", 42).unwrap();
        key.write_binary("TestBin", &[1, 2, 3]).unwrap();

        assert_eq!(key.read_sz("TestSz").unwrap(), "hello");
        assert_eq!(key.read_dword_value("TestDword").unwrap(), 42);
        assert_eq!(key.read_binary_value("TestBin").unwrap(), vec![1, 2, 3]);
        assert!(key.value_exists("TestSz").unwrap());

        key.delete_value("TestSz").unwrap();
        assert!(!key.value_exists("TestSz").unwrap());

        drop(key);
        let _ = delete_tree(TEST_ROOT, TEST_KEY);
    }

    #[test]
    fn split_key_variants() {
        assert_eq!(split_key(r"HKLM\SOFTWARE").unwrap().0, HKEY_LOCAL_MACHINE);
        assert_eq!(split_key(r"HKCU\SOFTWARE").unwrap().0, HKEY_CURRENT_USER);
        assert!(split_key(r"BADROOT\X").is_err());
    }

    #[test]
    fn delete_sub_key_uses_relative_child() {
        const REL_CHILD_KEY: &str = r"SOFTWARE\VxAPO_Test_Registry_RelChild";

        // 回归：delete_sub_key 接受相对当前句柄的子键名；传完整路径会
        // 静默空操作（审查 #7 根因），因此调用方必须先 open 再传相对名。
        let _ = delete_tree(TEST_ROOT, REL_CHILD_KEY);
        let parent = RegKey::create(TEST_ROOT, REL_CHILD_KEY).unwrap();
        let child = RegKey::create(TEST_ROOT, &format!(r"{REL_CHILD_KEY}\Child")).unwrap();
        drop(child);
        assert!(parent.key_exists_child("Child").unwrap());

        parent.delete_sub_key("Child").unwrap();
        assert!(!parent.key_exists_child("Child").unwrap());
        // 父键本身仍在（只删了相对子键）。
        assert!(RegKey::open(TEST_ROOT, REL_CHILD_KEY).is_ok());

        drop(parent);
        let _ = delete_tree(TEST_ROOT, REL_CHILD_KEY);
    }

    #[test]
    fn reg_export_qword_multi_sz_roundtrip() {
        const EXPORT_KEY: &str = r"SOFTWARE\VxAPO_Test_Registry_Export";

        // .reg 导出格式：QWORD 为 8 字节小端 hex(b)，MULTI_SZ 为
        // UTF-16LE hex(7) + 双终止。
        let _ = delete_tree(TEST_ROOT, EXPORT_KEY);
        let key = RegKey::create(TEST_ROOT, EXPORT_KEY).unwrap();
        key.write_dword("Dword", 0x01020304).unwrap();
        key.write_qword("Qword", 0x1122_3344_5566_7788).unwrap();
        key.write_multi_value("Modes", &["{mode-1}".to_string(), "{mode-2}".to_string()])
            .unwrap();
        drop(key);

        let path = std::env::temp_dir().join("vxapo_reg_export_test.reg");
        let path_str = path.display().to_string();
        save_to_file(TEST_ROOT, EXPORT_KEY, &path_str).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        // UTF-16LE with BOM。
        let content = String::from_utf16(
            &bytes[2..]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let _ = std::fs::remove_file(&path);
        let _ = delete_tree(TEST_ROOT, EXPORT_KEY);

        // 根头按实际根键写出。
        assert!(content.contains("[HKEY_CURRENT_USER\\"));
        // QWORD 完整 8 字节小端（0x88 在前：88,77,66,55,44,33,22,11）。
        assert!(content.contains("=hex(b):88,77,66,55,44,33,22,11"));
        // MULTI_SZ 走 hex(7) 且以 00,00,00,00 双终止。
        assert!(content.contains("=hex(7):"));
        assert!(content.contains("00,00,00,00"));
        // 每项 GUID 的 UTF-16LE hex 应出现（'{' = 7b 00）。
        assert!(content.contains("7b,00"));
    }

    #[test]
    fn format_reg_sz_escapes_quotes_and_backslashes() {
        assert_eq!(format_reg_sz(r#"a\"b"#), r#""a\\\"b""#);
        assert_eq!(format_reg_sz("plain"), "\"plain\"");
    }

    #[test]
    fn format_reg_sz_uses_hex1_for_control_chars() {
        // 换行/制表符无法写进 .reg 引号文本，改 hex(1) 写 UTF-16LE + 结尾 NUL。
        let text = format_reg_sz("a\nb\t");
        assert!(text.starts_with("hex(1):"), "text={text}");
        // 'a'=61 00, '\n'=0a 00, 'b'=62 00, '\t'=09 00, 结尾 00 00。
        assert_eq!(text, "hex(1):61,00,0a,00,62,00,09,00,00,00");
    }

    #[test]
    fn export_escapes_control_chars_in_sz() {
        const EXPORT_KEY: &str = r"SOFTWARE\VxAPO_Test_Registry_ExportSz";

        let _ = delete_tree(TEST_ROOT, EXPORT_KEY);
        let key = RegKey::create(TEST_ROOT, EXPORT_KEY).unwrap();
        key.write_sz("Quote", r#"a\"b"#).unwrap();
        key.write_sz("Control", "line1\nline2\t").unwrap();
        drop(key);

        let path = std::env::temp_dir().join("vxapo_reg_export_sz_test.reg");
        save_to_file(TEST_ROOT, EXPORT_KEY, &path.display().to_string()).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let content = String::from_utf16(
            &bytes[2..]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let _ = std::fs::remove_file(&path);
        let _ = delete_tree(TEST_ROOT, EXPORT_KEY);

        assert!(content.contains(r#""Quote"="a\\\"b""#), "content={content}");
        assert!(
            content.contains(r#""Control"=hex(1):6c,00,69,00,6e,00,65,00,31,00,0a,00,6c,00,69,00,6e,00,65,00,32,00,09,00,00,00"#),
            "content={content}"
        );
    }

    #[test]
    fn key_exists_child_missing_returns_false() {
        const PARENT_KEY: &str = r"SOFTWARE\VxAPO_Test_Registry_Exists";

        let _ = delete_tree(TEST_ROOT, PARENT_KEY);
        let parent = RegKey::create(TEST_ROOT, PARENT_KEY).unwrap();
        assert!(!parent.key_exists_child("NoSuchChild").unwrap());
        drop(parent);
        let _ = delete_tree(TEST_ROOT, PARENT_KEY);
    }

    #[test]
    fn open_if_exists_distinguishes_missing_from_denied() {
        use windows::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
        use windows::Win32::Security::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
        use windows::Win32::System::Registry::{
            REG_SAM_FLAGS, RegGetKeySecurity, RegSetKeySecurity,
        };
        use windows::core::PCWSTR;

        const PARENT_KEY: &str = r"SOFTWARE\VxAPO_Test_Registry_OpenIfExists";
        const CHILD: &str = "Child";
        // WRITE_DAC | READ_CONTROL（windows 绑定未导出该常量）。
        const KEY_WRITE_DAC: REG_SAM_FLAGS = REG_SAM_FLAGS(0x0004_0000 | 0x0002_0000);

        let _ = delete_tree(TEST_ROOT, PARENT_KEY);
        let child_path = format!(r"{PARENT_KEY}\{CHILD}");
        // 先建子键，再以只读方式持有父键，随后对子键设拒绝 DACL。
        let child = RegKey::create(TEST_ROOT, &child_path).unwrap();
        drop(child);
        let parent = RegKey::open(TEST_ROOT, PARENT_KEY).unwrap();
        // 不存在 → Ok(None)。
        assert!(
            RegKey::open_if_exists(TEST_ROOT, &format!(r"{PARENT_KEY}\Missing"))
                .unwrap()
                .is_none()
        );

        // 把 Child 的 DACL 改成拒绝 Everyone 读取，验证访问被拒返回 Err。
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let sddl = windows::core::HSTRING::from("D:P(A;;KA;;;SY)(A;;KA;;;BA)");
        // SAFETY: 常量 SDDL 文本以 NUL 结尾的 HSTRING 传入；出参 sd 由 API 分配，
        // 由下方 LocalFree 释放。
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                1,
                &mut sd,
                None,
            )
        }
        .expect("SDDL 解析");
        // 打开 Child 的写 DACL 权限（在设置拒绝 DACL 之前打开）。
        let child_dac = {
            let path = windows::core::HSTRING::from(&child_path);
            let mut handle = HKEY::default();
            // SAFETY: TEST_ROOT 有效、path 存活，handle 为出参；仅申请 KEY_WRITE_DAC。
            let err = unsafe { RegOpenKeyExW(TEST_ROOT, &path, None, KEY_WRITE_DAC, &mut handle) };
            assert_eq!(err.0, 0, "打开 Child 写 DACL 失败：{err:?}");
            RegKey { handle }
        };
        // 备份原 DACL，测试结束恢复，避免留下拒绝访问的测试键。
        let mut needed = 0u32;
        // SAFETY: 首次查询仅取所需大小，不写缓冲区。
        let first = unsafe {
            RegGetKeySecurity(
                child_dac.handle,
                DACL_SECURITY_INFORMATION,
                None,
                &mut needed,
            )
        };
        assert_eq!(
            first.0, 122,
            "首次查询应返回 ERROR_INSUFFICIENT_BUFFER：{first:?}"
        );
        // 安全描述符需要指针对齐，按 u64 分配（长度向上取整）。
        let words = (needed as usize).div_ceil(8);
        let mut original = vec![0u64; words];
        // SAFETY: original 按 API 返回的大小分配。
        let second = unsafe {
            RegGetKeySecurity(
                child_dac.handle,
                DACL_SECURITY_INFORMATION,
                Some(PSECURITY_DESCRIPTOR(original.as_mut_ptr() as *mut _)),
                &mut needed,
            )
        };
        assert_eq!(second.0, 0, "读取原 DACL 失败：{second:?}");
        // SAFETY: sd 为 API 返回的有效安全描述符；child_dac.handle 有效。
        let set = unsafe { RegSetKeySecurity(child_dac.handle, DACL_SECURITY_INFORMATION, sd) };
        assert_eq!(set.0, 0, "设置 DACL 失败：{set:?}");
        let denied = RegKey::open_if_exists(TEST_ROOT, &format!(r"{PARENT_KEY}\{CHILD}"));
        // 恢复原 DACL 后清理。
        // SAFETY: original 为原 DACL 副本，长度与格式由 API 给出。
        let restore = unsafe {
            RegSetKeySecurity(
                child_dac.handle,
                DACL_SECURITY_INFORMATION,
                PSECURITY_DESCRIPTOR(original.as_mut_ptr() as *mut _),
            )
        };
        assert_eq!(restore.0, 0, "恢复 DACL 失败：{restore:?}");
        // SAFETY: sd 由 ConvertStringSecurityDescriptorToSecurityDescriptorW 分配。
        unsafe {
            let _ = windows::Win32::Foundation::LocalFree(Some(
                windows::Win32::Foundation::HLOCAL(sd.0),
            ));
        }
        drop(child_dac);
        drop(parent);
        let _ = delete_tree(TEST_ROOT, PARENT_KEY);

        assert!(
            denied.is_err(),
            "访问被拒时必须返回 Err，不能折叠成 Ok(None)"
        );
        // 错误文本保留系统错误码（0x80070005 访问被拒），不是 2/3 不存在。
        let msg = denied.unwrap_err().to_string();
        assert!(msg.contains("0x80070005"), "msg={msg}");
    }

    #[test]
    fn read_raw_value_retries_on_more_data() {
        // 模拟两次查询之间值变大：第一次读返回 234 并回填更大 size，第二次成功。
        let mut calls = 0usize;
        let mut sizes = vec![4u32, 8u32];
        let mut data = b"abcdefgh".to_vec();
        let result = read_raw_value(|buf, size, _ty| {
            calls += 1;
            if buf.is_none() {
                *size = sizes[0];
                return WIN32_ERROR(0);
            }
            let cap = *size as usize;
            if cap < data.len() {
                *size = data.len() as u32;
                return WIN32_ERROR(ERROR_MORE_DATA);
            }
            let dst = buf.unwrap();
            dst[..data.len()].copy_from_slice(&data);
            *size = data.len() as u32;
            let _ = &mut sizes;
            WIN32_ERROR(0)
        });
        assert!(
            result.is_ok(),
            "234 后应按回填 size 扩容重试成功：{result:?}"
        );
        assert_eq!(result.unwrap().1, data);
        assert_eq!(calls, 3);
        data.clear();
    }

    #[test]
    fn read_raw_value_gives_up_after_attempts() {
        let mut calls = 0usize;
        let result = read_raw_value(|_buf, size, _ty| {
            calls += 1;
            *size = 16;
            if calls == 1 {
                WIN32_ERROR(0)
            } else {
                WIN32_ERROR(ERROR_MORE_DATA)
            }
        });
        assert!(result.is_err(), "持续 234 应在重试上限后返回 Err");
        assert_eq!(calls, 1 + READ_VALUE_ATTEMPTS);
    }

    #[test]
    fn write_value_roundtrips_every_type() {
        const WRITE_KEY: &str = r"SOFTWARE\VxAPO_Test_Registry_WriteValue";

        let _ = delete_tree(TEST_ROOT, WRITE_KEY);
        let key = RegKey::create(TEST_ROOT, WRITE_KEY).unwrap();
        let values = [
            ("Sz", RegValue::Sz("text".to_string())),
            ("Dword", RegValue::Dword(7)),
            ("Qword", RegValue::Qword(9)),
            ("Binary", RegValue::Binary(vec![1, 2, 3])),
            (
                "MultiSz",
                RegValue::MultiSz(vec!["a".to_string(), "b".to_string()]),
            ),
        ];
        for (name, value) in &values {
            key.write_value(name, value).unwrap();
            assert_eq!(&key.read_value(name).unwrap(), value, "name={name}");
        }
        drop(key);
        let _ = delete_tree(TEST_ROOT, WRITE_KEY);
    }
}
