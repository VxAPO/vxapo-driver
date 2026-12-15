use super::endpoint::{ENDPOINT_FLOW_CAPTURE, ENDPOINT_FLOW_RENDER, endpoint_instance_id};
use super::service::{active_dependents, audiodg_pids, wait_for_audiodg_exit};
use super::state::{VALUE_NAME, ensure_can_load_at, is_disabled_at};
use crate::sys::registry::RegKey;
use windows::Win32::System::Registry::{HKEY, HKEY_CURRENT_USER};

const TEST_PREFIX: &str = r"SOFTWARE\VxAPO_Test_Audiodg";

/// 每个测试使用独立子键，避免并行测试互相干扰。
fn test_path(name: &str) -> String {
    format!("{}\\{}", TEST_PREFIX, name)
}

fn cleanup(path: &str) {
    if let Ok(key) = RegKey::open(HKEY_CURRENT_USER, path) {
        let _ = key.delete_value(VALUE_NAME);
    }
}

#[test]
fn missing_key_means_not_disabled() {
    let result = is_disabled_at(
        HKEY_CURRENT_USER,
        r"SOFTWARE\VxAPO_Test_Nonexistent_Audiodg",
    );
    assert!(!result.unwrap());
}

#[test]
fn write_1_then_disabled() {
    let path = test_path("write_1");
    cleanup(&path);
    let key = RegKey::create(HKEY_CURRENT_USER, &path).unwrap();
    key.write_dword(VALUE_NAME, 1).unwrap();
    assert!(is_disabled_at(HKEY_CURRENT_USER, &path).unwrap());
    cleanup(&path);
}

#[test]
fn write_0_means_not_disabled() {
    let path = test_path("write_0");
    cleanup(&path);
    let key = RegKey::create(HKEY_CURRENT_USER, &path).unwrap();
    key.write_dword(VALUE_NAME, 0).unwrap();
    assert!(!is_disabled_at(HKEY_CURRENT_USER, &path).unwrap());
    cleanup(&path);
}

#[test]
fn delete_restores_default() {
    let path = test_path("delete_restore");
    cleanup(&path);
    let key = RegKey::create(HKEY_CURRENT_USER, &path).unwrap();
    key.write_dword(VALUE_NAME, 1).unwrap();
    assert!(is_disabled_at(HKEY_CURRENT_USER, &path).unwrap());

    // 模拟 delete_value（通过 key）
    key.delete_value(VALUE_NAME).unwrap();
    assert!(!is_disabled_at(HKEY_CURRENT_USER, &path).unwrap());
    cleanup(&path);
}

/// `wait_for_audiodg_exit(0)` 必须立即返回（预算耗尽即收手，不阻塞）。
#[test]
fn wait_for_audiodg_exit_is_bounded() {
    let start = std::time::Instant::now();
    let _ = wait_for_audiodg_exit(0);
    assert!(
        start.elapsed() < std::time::Duration::from_secs(2),
        "超时预算为 0 时不应阻塞"
    );
}

/// Toolhelp 枚举不 panic，且不会返回异常多的实例。
#[test]
fn audiodg_pids_enumeration_is_sane() {
    let pids = audiodg_pids();
    assert!(pids.len() < 64, "audiodg 实例数异常：{}", pids.len());
}

/// 真机验证：`active_dependents` 的**填充 + 读取**路径成立
/// （类型化缓冲 `Vec<ENUM_SERVICE_STATUSW>` + 以字节长度传 cbBufSize）。
///
/// 说明：AudioSrv 的依赖只有 `AarSvc`（已停止），按 `SERVICE_ACTIVE` 过滤后本就为 0；
/// 音频侧真正的依赖关系是反方向（Audiosrv ← AudioEndpointBuilder 的 DependOnService）。
/// 因此这里改用本机实测有多个活跃依赖的服务（Dhcp 4 个 / Dnscache 5 个），
/// 只要其中一个返回非空即证明多条目填充与读取路径正确。
/// 依赖本机 SCM 访问权限，默认忽略；显式运行：`cargo test -- --ignored`。
#[test]
#[ignore = "需要本机 SCM 访问权限"]
fn active_dependents_enumerates_active_dependents() {
    use windows::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, SC_MANAGER_CONNECT,
        SERVICE_ENUMERATE_DEPENDENTS, SERVICE_QUERY_STATUS,
    };
    use windows::core::{HSTRING, PCWSTR};

    // SAFETY: 打开本机 SCM（只申请 CONNECT）；失败直接 panic 视为环境不满足。
    let scm = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }
        .expect("OpenSCManagerW");

    let mut non_empty: Vec<(String, Vec<String>)> = Vec::new();
    for name in ["Dhcp", "Dnscache", "EventSystem", "AudioSrv"] {
        // SAFETY: scm 有效；服务名 HSTRING 临时对象存活至调用结束；
        // 枚举依赖需要 SERVICE_ENUMERATE_DEPENDENTS。
        let svc = unsafe {
            OpenServiceW(
                scm,
                &HSTRING::from(name),
                SERVICE_ENUMERATE_DEPENDENTS | SERVICE_QUERY_STATUS,
            )
        }
        .unwrap_or_else(|e| panic!("OpenServiceW({name}) failed: {e}"));

        let names = active_dependents(svc).unwrap_or_else(|e| panic!("{name}: {e}"));
        // SAFETY: svc 由上面的 OpenServiceW 成功返回，此处释放一次。
        let _ = unsafe { CloseServiceHandle(svc) };
        if !names.is_empty() {
            non_empty.push((name.to_string(), names));
        }
    }
    // SAFETY: scm 由 OpenSCManagerW 成功返回，此处释放一次。
    let _ = unsafe { CloseServiceHandle(scm) };

    assert!(
        !non_empty.is_empty(),
        "本机应至少有一个服务返回活跃依赖（否则无法覆盖填充路径）"
    );
    println!("active_dependents 实测：{non_empty:?}");
}

#[test]
fn is_disabled_at_returns_err_for_wrong_value_type() {
    // 值类型不是 REG_DWORD 属于数据异常，必须返回 Err 而非当作未禁用。
    let path = test_path("wrong_type");
    let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, &path);
    let key = RegKey::create(HKEY_CURRENT_USER, &path).unwrap();
    key.write_sz(VALUE_NAME, "1").unwrap();
    drop(key);
    let result = is_disabled_at(HKEY_CURRENT_USER, &path);
    let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, &path);
    assert!(result.is_err(), "类型错误应返回 Err：{result:?}");
}

#[test]
fn is_disabled_at_returns_err_for_denied_key() {
    use windows::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    use windows::Win32::Security::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
    use windows::Win32::System::Registry::{REG_SAM_FLAGS, RegGetKeySecurity, RegSetKeySecurity};
    use windows::core::PCWSTR;

    // WRITE_DAC | READ_CONTROL（windows 绑定未导出该常量）。
    const KEY_WRITE_DAC: REG_SAM_FLAGS = REG_SAM_FLAGS(0x0004_0000 | 0x0002_0000);
    let path = test_path("denied");
    let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, &path);
    let key = RegKey::create(HKEY_CURRENT_USER, &path).unwrap();
    key.write_dword(VALUE_NAME, 1).unwrap();
    drop(key);

    // 打开写 DACL 句柄并备份原 DACL，测试结束恢复。
    let hstring = windows::core::HSTRING::from(&path);
    let mut handle = HKEY::default();
    // SAFETY: HKCU 有效、path 存活，handle 为出参；仅申请写 DACL 权限。
    let open_err = unsafe {
        windows::Win32::System::Registry::RegOpenKeyExW(
            HKEY_CURRENT_USER,
            &hstring,
            None,
            KEY_WRITE_DAC,
            &mut handle,
        )
    };
    assert_eq!(open_err.0, 0, "打开写 DACL 失败：{open_err:?}");
    let mut needed = 0u32;
    // SAFETY: 首次查询只取所需大小，不写缓冲区。
    let first = unsafe { RegGetKeySecurity(handle, DACL_SECURITY_INFORMATION, None, &mut needed) };
    assert_eq!(first.0, 122, "首次查询应返回 ERROR_INSUFFICIENT_BUFFER");
    let mut original = vec![0u64; (needed as usize).div_ceil(8)];
    // SAFETY: original 按 API 返回的大小分配且 8 字节对齐。
    let second = unsafe {
        RegGetKeySecurity(
            handle,
            DACL_SECURITY_INFORMATION,
            Some(PSECURITY_DESCRIPTOR(original.as_mut_ptr() as *mut _)),
            &mut needed,
        )
    };
    assert_eq!(second.0, 0, "读取原 DACL 失败：{second:?}");

    let mut sd = PSECURITY_DESCRIPTOR::default();
    let sddl = windows::core::HSTRING::from("D:P(A;;KA;;;SY)(A;;KA;;;BA)");
    // SAFETY: SDDL 文本为 NUL 结尾 HSTRING；sd 由 API 分配，下方 LocalFree 释放。
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            1,
            &mut sd,
            None,
        )
    }
    .expect("SDDL 解析");
    // SAFETY: sd 为有效安全描述符；handle 有效。
    let set = unsafe { RegSetKeySecurity(handle, DACL_SECURITY_INFORMATION, sd) };
    assert_eq!(set.0, 0, "设置 DACL 失败：{set:?}");
    let result = is_disabled_at(HKEY_CURRENT_USER, &path);
    // SAFETY: original 为原 DACL 副本，长度与格式由 API 给出。
    let restore = unsafe {
        RegSetKeySecurity(
            handle,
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
    // SAFETY: handle 由上方 RegOpenKeyExW 成功返回，此处关闭一次。
    unsafe {
        let _ = windows::Win32::System::Registry::RegCloseKey(handle);
    }
    let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, &path);
    assert!(result.is_err(), "权限被拒应返回 Err：{result:?}");
}

#[test]
fn ensure_can_load_never_writes_registry() {
    use std::sync::atomic::AtomicBool;

    // 未禁用：不写注册表，返回 Ok；重复调用不重复告警。
    let path = test_path("ensure_not_disabled");
    let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, &path);
    let warned = AtomicBool::new(false);
    assert!(
        ensure_can_load_at(HKEY_CURRENT_USER, &path, &warned).is_ok(),
        "未禁用时不阻断锁定"
    );
    assert!(
        RegKey::open(HKEY_CURRENT_USER, &path).is_err(),
        "ensure_can_load 只读：不得创建或写入键"
    );
    assert!(warned.load(std::sync::atomic::Ordering::Relaxed));

    // 键不存在同样返回 Ok 且不创建键。
    let missing = test_path("ensure_missing");
    let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, &missing);
    assert!(ensure_can_load_at(HKEY_CURRENT_USER, &missing, &warned).is_ok());
    assert!(RegKey::open(HKEY_CURRENT_USER, &missing).is_err());
}

#[test]
fn endpoint_instance_id_uses_standard_flow_prefixes() {
    // 采集端点与播放端点的实例 ID 前缀与 CLI verify/trigger 及端点历史一致。
    assert_eq!(ENDPOINT_FLOW_RENDER, "0.0.0.00000000");
    assert_eq!(ENDPOINT_FLOW_CAPTURE, "0.0.1.00000000");
    let guid = "{07BE3684-52E4-41E7-AEFC-FF8C42BCC1DD}";
    assert_eq!(
        endpoint_instance_id(guid, false),
        r"SWD\MMDEVAPI\{0.0.0.00000000}.{07BE3684-52E4-41E7-AEFC-FF8C42BCC1DD}"
    );
    assert_eq!(
        endpoint_instance_id(guid, true),
        r"SWD\MMDEVAPI\{0.0.1.00000000}.{07BE3684-52E4-41E7-AEFC-FF8C42BCC1DD}"
    );
}
