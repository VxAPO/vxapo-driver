use super::error::{ERROR_MORE_DATA, READ_VALUE_ATTEMPTS};
use super::export::{delete_tree, format_reg_sz, save_to_file, split_key};
use super::key::RegKey;
use super::value::{RegValue, read_raw_value};
use windows::Win32::Foundation::WIN32_ERROR;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RegOpenKeyExW,
};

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
    use windows::Win32::System::Registry::{REG_SAM_FLAGS, RegGetKeySecurity, RegSetKeySecurity};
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
        let _ =
            windows::Win32::Foundation::LocalFree(Some(windows::Win32::Foundation::HLOCAL(sd.0)));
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
