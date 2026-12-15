//! install/audiodg Windows 音频服务启停与等待。

use crate::utils::vx_error::{Result, VxApoError};
use windows::Win32::System::Services::SC_HANDLE;
use windows::core::PWSTR;

/// 停止 Windows 音频服务（只停不启，uninstall 前置用）。
///
/// 写/删端点 `FxProperties` 值只需要句柄具备 `KEY_SET_VALUE`（`RegKey::open_for_write`
/// 即是），与 audiodg 是否持有点端无关，在活动音频流上删除槽位值同样成功；
/// ACCESS_DENIED 的成因是句柄权限不足（`SAM_ALL` 含未授予的 CreateSubKey 位、
/// 或只读句柄打开），不是音频栈加锁。
///
/// 停服真正有用的是**让变更生效**：引擎会缓存端点的 APO 链，只改注册表不会立刻
/// 重载（新起的流仍加载旧 APO），需要端点/服务重建后才生效。
/// 与 `restart_audio_service` 共用停服逻辑，但**不开起**（uninstall 删槽位后由
/// CLI 层调 `restart_audio_service` 恢复）。
pub fn stop_audio_service() -> Result<()> {
    use windows::Win32::System::Services::{
        CloseServiceHandle, ControlService, OpenSCManagerW, OpenServiceW, QueryServiceStatus,
        SC_HANDLE, SC_MANAGER_ALL_ACCESS, SERVICE_ALL_ACCESS, SERVICE_CONTROL_STOP,
        SERVICE_RUNNING, SERVICE_STATUS, SERVICE_STOPPED,
    };
    use windows::core::{HSTRING, PCWSTR};

    // SAFETY: 本函数在非 RT 控制线程调用（install/CLI），无实时约束。
    let scm = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS) }
        .map_err(|e| VxApoError::internal(format!("OpenSCManagerW failed: {e}")))?;

    struct ScmGuard(SC_HANDLE);
    impl Drop for ScmGuard {
        fn drop(&mut self) {
            // SAFETY: 句柄由 OpenSCManagerW 成功返回并交由本 guard 独占持有，
            // Drop 每个实例只执行一次。
            let _ = unsafe { CloseServiceHandle(self.0) };
        }
    }
    let _scm_guard = ScmGuard(scm);

    let service_name = HSTRING::from("AudioSrv");
    // SAFETY: scm 由 OpenSCManagerW 成功返回且由 _scm_guard 持有至函数结束；
    // 服务名 HSTRING 在调用期间存活；失败经 map_err 转 Err，不会使用无效句柄。
    let svc = unsafe { OpenServiceW(scm, &service_name, SERVICE_ALL_ACCESS) }
        .map_err(|e| VxApoError::internal(format!("OpenServiceW(AudioSrv) failed: {e}")))?;

    struct SvcGuard(SC_HANDLE);
    impl Drop for SvcGuard {
        fn drop(&mut self) {
            // SAFETY: svc 由 OpenServiceW 成功返回并交由本 guard 独占持有，只关闭一次。
            let _ = unsafe { CloseServiceHandle(self.0) };
        }
    }
    let _svc_guard = SvcGuard(svc);

    // SAFETY: SERVICE_STATUS 是 POD，全零位模式合法（仅作初值，随后被 SCM 覆写）。
    let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    // SAFETY: svc 有效（上方 OpenServiceW + guard 持有）；status 为本地可写 POD。
    unsafe { QueryServiceStatus(svc, &mut status) }
        .map_err(|e| VxApoError::internal(format!("QueryServiceStatus(AudioSrv) failed: {e}")))?;

    if status.dwCurrentState == SERVICE_RUNNING {
        // SAFETY: svc 是有效句柄，status 为本地可写结构，SERVICE_CONTROL_STOP 是合法控制码。
        unsafe { ControlService(svc, SERVICE_CONTROL_STOP, &mut status) }.map_err(|e| {
            VxApoError::internal(format!("ControlService(AudioSrv STOP) failed: {e}"))
        })?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while status.dwCurrentState != SERVICE_STOPPED {
            if std::time::Instant::now() > deadline {
                return Err(VxApoError::internal("AudioSrv stop timed out (30s)"));
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
            // SAFETY: 轮询中 svc 仍由 guard 持有；status 为本地可写 POD。
            unsafe { QueryServiceStatus(svc, &mut status) }.map_err(|e| {
                VxApoError::internal(format!("QueryServiceStatus(AudioSrv) failed: {e}"))
            })?;
        }
    }
    log::info!("AudioSrv stopped");
    Ok(())
}

/// 确保 AudioSrv 处于运行状态（幂等：已运行直接返回）。
///
/// 与 `restart_audio_service` 的区别：不强制 stop→start，只保证服务在跑。
/// 安装/卸载收尾在端点设备重启后调用，避免“pnputil 重启端点成功但服务仍停”
/// 导致音频服务未被重新启用。
pub fn ensure_audio_service_running() -> Result<()> {
    use windows::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_HANDLE,
        SC_MANAGER_ALL_ACCESS, SERVICE_ALL_ACCESS, SERVICE_RUNNING, SERVICE_STATUS, StartServiceW,
    };
    use windows::core::{HSTRING, PCWSTR};

    // SAFETY: 非 RT 控制线程调用（install/CLI）。
    let scm = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS) }
        .map_err(|e| VxApoError::internal(format!("OpenSCManagerW failed: {e}")))?;
    struct ScmGuard(SC_HANDLE);
    impl Drop for ScmGuard {
        fn drop(&mut self) {
            // SAFETY: 句柄由 OpenSCManagerW 成功返回并交由本 guard 独占持有。
            let _ = unsafe { CloseServiceHandle(self.0) };
        }
    }
    let _scm_guard = ScmGuard(scm);

    // SAFETY: scm 有效且由 _scm_guard 持有；服务名 HSTRING 临时对象存活至调用结束。
    let svc = unsafe { OpenServiceW(scm, &HSTRING::from("AudioSrv"), SERVICE_ALL_ACCESS) }
        .map_err(|e| VxApoError::internal(format!("OpenServiceW(AudioSrv) failed: {e}")))?;
    struct SvcGuard(SC_HANDLE);
    impl Drop for SvcGuard {
        fn drop(&mut self) {
            // SAFETY: svc 由 OpenServiceW 成功返回并交由本 guard 独占持有。
            let _ = unsafe { CloseServiceHandle(self.0) };
        }
    }
    let _svc_guard = SvcGuard(svc);

    // SAFETY: SERVICE_STATUS 为 POD，全零位模式合法（初值，随即被 SCM 覆写）。
    let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    // SAFETY: svc 有效（上方 OpenServiceW）；status 为本地可写 POD。
    unsafe { QueryServiceStatus(svc, &mut status) }
        .map_err(|e| VxApoError::internal(format!("QueryServiceStatus(AudioSrv) failed: {e}")))?;
    if status.dwCurrentState == SERVICE_RUNNING {
        return Ok(());
    }

    // SAFETY: svc 有效；None 表示空参数数组，StartServiceW 允许该形式。
    unsafe { StartServiceW(svc, None) }
        .map_err(|e| VxApoError::internal(format!("StartServiceW(AudioSrv) failed: {e}")))?;
    log::info!("AudioSrv started (ensure running)");
    Ok(())
}

/// 等待 `audiodg.exe` 全部退出（**事件驱动**，不盲等固定时长）。
///
/// 用途：停服/`taskkill` 之后确认模块映像已释放，audiodg 不退出时
/// `vxapo_driver.dll` 仍被占用，紧随其后的重装/换 DLL 会覆盖失败。
/// **注意**：槽位值的写/删跳过这步（只需 `KEY_SET_VALUE` 句柄，活动流上删值
/// 同样成功）；这里只解决文件/模块占用。
///
/// 实现：Toolhelp 快照取 `audiodg.exe` 的 PID → `OpenProcess(SYNCHRONIZE)` →
/// `WaitForSingleObject`（内核事件等待，进程一退出立即返回），预算耗尽即收手。
/// 最多两轮扫描：覆盖"等待期间才收尾"和"停服瞬间又被拉起"的实例。
///
/// 返回 `true` = 已无 audiodg 进程；`false` = 超时仍有残留（调用方 best-effort 继续）。
pub fn wait_for_audiodg_exit(timeout_ms: u32) -> bool {
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
    for _ in 0..2 {
        let pids = audiodg_pids();
        if pids.is_empty() {
            return true;
        }
        for pid in pids {
            // SAFETY: pid 来自 Toolhelp 快照；仅申请 SYNCHRONIZE（等待退出信号）。
            let Ok(handle) = (unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }) else {
                continue;
            };
            let remaining = deadline.saturating_duration_since(Instant::now());
            let wait_ms = remaining.as_millis().min(u32::MAX as u128) as u32;
            // SAFETY: handle 由 OpenProcess 返回且有效；超时上限受 deadline 约束。
            let waited = unsafe { WaitForSingleObject(handle, wait_ms) };
            // SAFETY: 句柄由本函数独占，等待结束后关闭。
            let _ = unsafe { CloseHandle(handle) };
            if waited != WAIT_OBJECT_0 {
                // 超时/异常：结束空转，按当前快照判定。
                return audiodg_pids().is_empty();
            }
        }
    }
    audiodg_pids().is_empty()
}

/// 枚举 `audiodg.exe` 的 PID（Toolhelp 进程快照，只读）。
pub(super) fn audiodg_pids() -> Vec<u32> {
    use windows::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };

    let mut pids = Vec::new();
    // SAFETY: 无参快照；失败返回无效句柄，直接返回空列表。
    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return pids;
    };
    if snapshot == INVALID_HANDLE_VALUE {
        return pids;
    }

    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: entry 已按约定填写 dwSize；句柄有效；后续 Next 同理。
    let mut ok = unsafe { Process32FirstW(snapshot, &mut entry) }.is_ok();
    while ok {
        let name = String::from_utf16_lossy(
            &entry.szExeFile[..entry
                .szExeFile
                .iter()
                .position(|c| *c == 0)
                .unwrap_or(entry.szExeFile.len())],
        );
        if name.eq_ignore_ascii_case("audiodg.exe") {
            pids.push(entry.th32ProcessID);
        }
        // SAFETY: entry 的 dwSize 已按 API 约定设为结构大小（首次调用前设置）；
        // snapshot 由本函数创建并独占，循环内复用同一个 entry。
        ok = unsafe { Process32NextW(snapshot, &mut entry) }.is_ok();
    }
    // SAFETY: 快照句柄由本函数独占。
    let _ = unsafe { CloseHandle(snapshot) };
    pids
}

/// 停止 AudioSrv 及其活动依赖服务（EAPO ServiceHelper::restartService 对齐）。
///
/// 顺序：先枚举 AudioSrv 的活动依赖服务（如 AudioEndpointBuilder）逐个停止并
/// 轮询到 STOPPED，再停止 AudioSrv 并轮询：SCM 不允许在依赖服务运行时停止
/// 父服务（ERROR_DEPENDENT_SERVICES_RUNNING），必须先停依赖。
pub fn stop_audio_service_with_dependents(stop_timeout_secs: u32) -> Result<()> {
    use windows::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, SC_HANDLE, SC_MANAGER_ALL_ACCESS,
        SERVICE_ENUMERATE_DEPENDENTS, SERVICE_QUERY_STATUS, SERVICE_STOP,
    };
    use windows::core::{HSTRING, PCWSTR};

    // SAFETY: 非 RT 控制线程调用（install/CLI）。
    let scm = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS) }
        .map_err(|e| VxApoError::internal(format!("OpenSCManagerW failed: {e}")))?;
    struct ScmGuard(SC_HANDLE);
    impl Drop for ScmGuard {
        fn drop(&mut self) {
            // SAFETY: 句柄由 OpenSCManagerW 成功返回并交由本 guard 独占持有。
            let _ = unsafe { CloseServiceHandle(self.0) };
        }
    }
    let _scm_guard = ScmGuard(scm);

    // SAFETY: scm 有效且由 _scm_guard 持有；服务名 HSTRING 临时对象存活至调用结束。
    let svc = unsafe {
        OpenServiceW(
            scm,
            &HSTRING::from("AudioSrv"),
            SERVICE_STOP | SERVICE_QUERY_STATUS | SERVICE_ENUMERATE_DEPENDENTS,
        )
    }
    .map_err(|e| VxApoError::internal(format!("OpenServiceW(AudioSrv) failed: {e}")))?;
    struct SvcGuard(SC_HANDLE);
    impl Drop for SvcGuard {
        fn drop(&mut self) {
            // SAFETY: svc 由 OpenServiceW 成功返回并交由本 guard 独占持有。
            let _ = unsafe { CloseServiceHandle(self.0) };
        }
    }
    let _svc_guard = SvcGuard(svc);

    for dep in active_dependents(svc)? {
        // SAFETY: scm 有效；dep 是 active_dependents 枚举出的服务名，其临时 HSTRING
        // 存活至本次调用结束；失败经 if let Ok 跳过该依赖。
        if let Ok(dep_svc) = unsafe {
            OpenServiceW(
                scm,
                &HSTRING::from(&dep),
                SERVICE_STOP | SERVICE_QUERY_STATUS,
            )
        } {
            let result = stop_service_and_wait(dep_svc, &dep, stop_timeout_secs);
            // SAFETY: dep_svc 由上方 OpenServiceW 成功返回（if let Ok 分支），此处释放一次。
            let _ = unsafe { CloseServiceHandle(dep_svc) };
            result?;
        }
    }
    stop_service_and_wait(svc, "AudioSrv", stop_timeout_secs)
}

/// 启动 AudioSrv 及其活动依赖服务，并轮询到 RUNNING。
///
/// 顺序与 `stop_audio_service_with_dependents` 相反：先启动 AudioSrv 并轮询到
/// RUNNING，再枚举依赖服务逐个启动（启动失败按 5s 间隔重试一次，EAPO 同款）。
pub fn start_audio_service_with_dependents(start_timeout_secs: u32) -> Result<()> {
    use windows::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, SC_HANDLE, SC_MANAGER_ALL_ACCESS,
        SERVICE_ENUMERATE_DEPENDENTS, SERVICE_QUERY_STATUS, SERVICE_START,
    };
    use windows::core::{HSTRING, PCWSTR};

    // SAFETY: 非 RT 控制线程调用（install/CLI）。
    let scm = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS) }
        .map_err(|e| VxApoError::internal(format!("OpenSCManagerW failed: {e}")))?;
    struct ScmGuard(SC_HANDLE);
    impl Drop for ScmGuard {
        fn drop(&mut self) {
            // SAFETY: 句柄由 OpenSCManagerW 成功返回并交由本 guard 独占持有。
            let _ = unsafe { CloseServiceHandle(self.0) };
        }
    }
    let _scm_guard = ScmGuard(scm);

    // SAFETY: scm 有效且由 _scm_guard 持有；服务名 HSTRING 临时对象存活至调用结束。
    let svc = unsafe {
        OpenServiceW(
            scm,
            &HSTRING::from("AudioSrv"),
            SERVICE_START | SERVICE_QUERY_STATUS | SERVICE_ENUMERATE_DEPENDENTS,
        )
    }
    .map_err(|e| VxApoError::internal(format!("OpenServiceW(AudioSrv) failed: {e}")))?;
    struct SvcGuard(SC_HANDLE);
    impl Drop for SvcGuard {
        fn drop(&mut self) {
            // SAFETY: svc 由 OpenServiceW 成功返回并交由本 guard 独占持有。
            let _ = unsafe { CloseServiceHandle(self.0) };
        }
    }
    let _svc_guard = SvcGuard(svc);

    start_service_and_wait(svc, "AudioSrv", start_timeout_secs)?;
    for dep in active_dependents(svc)? {
        // SAFETY: scm 有效；dep 为枚举出的依赖服务名（临时 HSTRING 存活至调用结束）。
        if let Ok(dep_svc) = unsafe {
            OpenServiceW(
                scm,
                &HSTRING::from(&dep),
                SERVICE_START | SERVICE_QUERY_STATUS,
            )
        } {
            let result = start_service_and_wait(dep_svc, &dep, start_timeout_secs);
            // SAFETY: dep_svc 由上方 OpenServiceW 成功返回，此处释放一次。
            let _ = unsafe { CloseServiceHandle(dep_svc) };
            result?;
        }
    }
    Ok(())
}

/// 依赖服务感知的整服重启（`--verify` 与 uninstall 收尾复用）。
pub fn restart_audio_service_wait(stop_timeout_secs: u32, start_timeout_secs: u32) -> Result<()> {
    stop_audio_service_with_dependents(stop_timeout_secs)?;
    start_audio_service_with_dependents(start_timeout_secs)
}

/// 枚举指定服务的活动依赖服务（短名列表）。
pub(super) fn active_dependents(svc: SC_HANDLE) -> Result<Vec<String>> {
    use windows::Win32::System::Services::{
        ENUM_SERVICE_STATUSW, EnumDependentServicesW, SERVICE_ACTIVE,
    };

    let mut needed = 0u32;
    let mut returned = 0u32;
    // SAFETY: svc 有效；lpServices=None 且 cbBufSize=0 表示“只查询所需缓冲大小”，
    // 该调用不写入任何缓冲区，只回填 needed/returned。
    let _ =
        unsafe { EnumDependentServicesW(svc, SERVICE_ACTIVE, None, 0, &mut needed, &mut returned) };
    if needed == 0 {
        return Ok(Vec::new());
    }
    // 用**类型化数组**承载结果：ENUM_SERVICE_STATUSW 是 repr(C) POD，Vec<T> 的分配
    // 天然满足它的对齐要求（Vec<u8> 需按对齐要求转型）。
    // 元素数按 (needed + 32) 向上取整，保留原有 32 字节余量。
    let elem_size = std::mem::size_of::<ENUM_SERVICE_STATUSW>();
    let elem_count = (needed as usize + 32).div_ceil(elem_size);
    let mut buf = vec![ENUM_SERVICE_STATUSW::default(); elem_count];
    // SAFETY: buf 是 ENUM_SERVICE_STATUSW 的连续数组（自然对齐、已初始化）；
    // cbBufSize 必须传**字节长度**（= 元素数 × 元素大小），API 只会写入该数组；
    // svc 有效；结果数量不超过 needed/returned。
    unsafe {
        EnumDependentServicesW(
            svc,
            SERVICE_ACTIVE,
            Some(buf.as_mut_ptr()),
            (buf.len() * elem_size) as u32,
            &mut needed,
            &mut returned,
        )
    }
    .map_err(|e| VxApoError::internal(format!("EnumDependentServicesW failed: {e}")))?;

    let mut names = Vec::with_capacity(returned as usize);
    // 安全索引：buf 已由 API 填充 returned 个条目（take 保证不读未写入的尾部）。
    for entry in buf.iter().take(returned as usize) {
        names.push(string_from_wide(entry.lpServiceName));
    }
    Ok(names)
}

/// 停止单个服务并轮询到 STOPPED（超时返回 Err）。
fn stop_service_and_wait(svc: SC_HANDLE, name: &str, timeout_secs: u32) -> Result<()> {
    use windows::Win32::System::Services::{
        ControlService, QueryServiceStatus, SERVICE_CONTROL_STOP, SERVICE_RUNNING, SERVICE_STATUS,
        SERVICE_STOPPED,
    };

    // SAFETY: SERVICE_STATUS 为 POD，全零位模式合法（初值，随即被 SCM 覆写）。
    let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    // SAFETY: svc 由调用方保证有效（本函数只做服务控制）；status 为本地可写 POD。
    unsafe { QueryServiceStatus(svc, &mut status) }
        .map_err(|e| VxApoError::internal(format!("QueryServiceStatus({name}) failed: {e}")))?;
    if status.dwCurrentState != SERVICE_RUNNING {
        return Ok(());
    }
    // SAFETY: svc 有效；SERVICE_CONTROL_STOP 为合法控制码；status 可写。
    unsafe { ControlService(svc, SERVICE_CONTROL_STOP, &mut status) }
        .map_err(|e| VxApoError::internal(format!("ControlService({name} STOP) failed: {e}")))?;

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs as u64);
    while status.dwCurrentState != SERVICE_STOPPED {
        if std::time::Instant::now() > deadline {
            return Err(VxApoError::internal(format!(
                "{name} stop timed out ({timeout_secs}s)"
            )));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        // SAFETY: 轮询期间 svc 仍有效；status 为本地可写 POD。
        unsafe { QueryServiceStatus(svc, &mut status) }
            .map_err(|e| VxApoError::internal(format!("QueryServiceStatus({name}) failed: {e}")))?;
    }
    Ok(())
}

/// 启动单个服务并轮询到 RUNNING（5s 无进展重试一次，EAPO 同款）。
fn start_service_and_wait(svc: SC_HANDLE, name: &str, timeout_secs: u32) -> Result<()> {
    use windows::Win32::System::Services::{
        QueryServiceStatus, SERVICE_RUNNING, SERVICE_STATUS, StartServiceW,
    };

    // SAFETY: SERVICE_STATUS 为 POD，全零位模式合法（初值，随即被 SCM 覆写）。
    let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    // SAFETY: svc 由调用方保证有效；status 为本地可写 POD。
    unsafe { QueryServiceStatus(svc, &mut status) }
        .map_err(|e| VxApoError::internal(format!("QueryServiceStatus({name}) failed: {e}")))?;
    if status.dwCurrentState == SERVICE_RUNNING {
        return Ok(());
    }

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs as u64);
    let mut next_retry = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        // StartServiceW 对"已启动/启动中"可能返回 ERROR_SERVICE_ALREADY_RUNNING，
        // 忽略错误，继续轮询状态。
        // SAFETY: svc 有效；None 表示无额外参数数组。
        let _ = unsafe { StartServiceW(svc, None) };
        // SAFETY: svc 是有效句柄，status 为本地可写 POD 结构。
        unsafe { QueryServiceStatus(svc, &mut status) }
            .map_err(|e| VxApoError::internal(format!("QueryServiceStatus({name}) failed: {e}")))?;
        if status.dwCurrentState == SERVICE_RUNNING {
            return Ok(());
        }
        let now = std::time::Instant::now();
        if now > deadline {
            return Err(VxApoError::internal(format!(
                "{name} start timed out ({timeout_secs}s)"
            )));
        }
        if now > next_retry {
            // SAFETY: svc 是有效句柄；已启动或启动中会返回错误，忽略即可。
            let _ = unsafe { StartServiceW(svc, None) };
            next_retry = now + std::time::Duration::from_secs(5);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// 宽字符指针转 String（ENUM_SERVICE_STATUSW.lpServiceName 为 PWSTR）。
fn string_from_wide(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    // SAFETY: p.0 是服务 API 返回的 NUL 结尾宽字符串（调用方已检查非空）；
    // 循环只逐字读取直到终止符，不越过终止符读取。
    unsafe {
        while *p.0.add(len) != 0 {
            len += 1;
        }
    }
    // SAFETY: len 为上面的扫描结果（不含终止符），p.0 至少有 len+1 个有效的 u16；
    // 切片只在本函数内使用，不逃逸。
    let slice = unsafe { std::slice::from_raw_parts(p.0, len) };
    String::from_utf16_lossy(slice)
}
