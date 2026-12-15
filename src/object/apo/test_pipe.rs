//! object/apo/test_pipe.rs — 安装验证管道客户端（`install --verify` 专用）
//!
//! `Initialize` 时读取 `HKLM\SOFTWARE\VxAPO\DeviceTestPipeName`，存在则连接
//! `\\.\pipe\<name>` 发送一行 JSON 阶段消息：
//! `{"deviceGuid":"{...}","stage":"premix|postmix","phase":"initialize|child_apo"}`。
//!
//! 所有失败静默（不阻塞/不影响正常 Initialize）；无管道名时零开销返回。

use std::sync::Mutex;
use std::time::Duration;

use windows::Win32::Foundation::{CloseHandle, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    WriteFile,
};
use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;
use windows::core::HSTRING;

use crate::sys::reg_paths::{DEVICE_TEST_PIPE_VALUE, VXAPO_REG_ROOT};
use crate::sys::registry::RegKey;

/// 初始打开失败后再次尝试的次数上限。
const RETRY_ATTEMPTS: u32 = 2;
/// 每次重试前的等待时长；总等待 = RETRY_ATTEMPTS × RETRY_DELAY = 50ms。
const RETRY_DELAY: Duration = Duration::from_millis(25);

/// 判定打开管道失败的错误码是否属于可重试的瞬时错误。
///
/// 231 ERROR_PIPE_BUSY（服务端实例忙碌）、121 ERROR_SEM_TIMEOUT、
/// 233 ERROR_PIPE_NOT_CONNECTED（服务端连接间隙）属于瞬时状态；访问被拒（5）
/// 与路径不存在（2）属于确定性失败，直接放弃。
fn should_retry(err: i32) -> bool {
    matches!(err, 121 | 231 | 233)
}

/// 带重试上限的管道打开流程：先调用一次 `open`，失败且错误码可重试时按固定
/// 间隔调用 `sleep` 后再次尝试，最多重试 `RETRY_ATTEMPTS` 次。
///
/// 打开与等待动作经闭包注入，使重试次数与总等待时长可被单元测试直接观测。
fn open_with_retry<F, S>(mut open: F, mut sleep: S) -> (HANDLE, i32)
where
    F: FnMut() -> (HANDLE, i32),
    S: FnMut(Duration),
{
    let (mut handle, mut last_err) = open();
    for _ in 0..RETRY_ATTEMPTS {
        if handle != INVALID_HANDLE_VALUE || !should_retry(last_err) {
            break;
        }
        sleep(RETRY_DELAY);
        let (h, e) = open();
        handle = h;
        last_err = e;
    }
    (handle, last_err)
}

/// 上报阶段消息（best-effort，失败静默）。
pub(crate) fn notify(device_guid: &str, stage: &str, phase: &str) {
    let Some(pipe_name) = read_pipe_name() else {
        return;
    };
    // 残留的 DeviceTestPipeName（CLI 被强杀/看门狗 abort 后未清理）会让每次
    // Initialize 都尝试连接一个不存在的管道。短重试用于吸收服务端多实例
    // 连接间隙的 ERROR_PIPE_BUSY（231）与建图竞态；**整轮重试全部失败后**
    // 才把该管道名记为失效，本进程生命周期内直接跳过，audiodg 重启即重置。
    if dead_pipe_seen(&pipe_name) {
        return;
    }
    let path = format!(r"\\.\pipe\{pipe_name}");
    let payload = format!(
        "{{\"deviceGuid\":\"{device_guid}\",\"stage\":\"{stage}\",\"phase\":\"{phase}\"}}\n"
    );

    // 服务重启后 audiodg 首次连接可能恰逢服务端 ConnectNamedPipe 尚未就绪，
    // 或撞上单实例服务端两次 ConnectNamedPipe 之间的空窗（ERROR_PIPE_BUSY）。
    // 仅对瞬时错误做固定间隔的有限重试（总等待 50ms），其余失败直接放弃。
    let (handle, last_err) = open_with_retry(|| open_pipe(&path), std::thread::sleep);
    if handle == INVALID_HANDLE_VALUE {
        mark_pipe_dead(&pipe_name);
        // 限速：同管道名只记一次（后续调用被 dead 缓存短路，跳过写盘）。
        crate::object::apo::config::diag_append(&format!(
            "TESTPIPE connect-fail stage={stage} phase={phase} err={last_err} pipe={pipe_name}"
        ));
        return;
    }

    let mut written = 0u32;
    // SAFETY: handle 有效（CreateFileW 成功）；payload 为有效字节切片。
    unsafe {
        let ok = WriteFile(handle, Some(payload.as_bytes()), Some(&mut written), None);
        let _ = CloseHandle(handle);
        crate::object::apo::config::diag_append(&format!(
            "TESTPIPE stage={stage} phase={phase} written={written} ok={}",
            ok.is_ok()
        ));
    }
}

/// 打开管道写端。返回 `(句柄, 最近一次错误码)`；失败时句柄为 INVALID_HANDLE_VALUE。
fn open_pipe(path: &str) -> (HANDLE, i32) {
    // SAFETY: path 为有效管道路径字符串；其余参数为标准打开语义。
    let r = unsafe {
        CreateFileW(
            &HSTRING::from(path),
            GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    };
    match r {
        Ok(h) => (h, 0),
        Err(_) => (
            INVALID_HANDLE_VALUE,
            std::io::Error::last_os_error().raw_os_error().unwrap_or(0),
        ),
    }
}

/// 读取验证管道名（值不存在 / 为空 → None）。
fn read_pipe_name() -> Option<String> {
    let key = RegKey::open(HKEY_LOCAL_MACHINE, VXAPO_REG_ROOT).ok()?;
    key.read_sz_value(DEVICE_TEST_PIPE_VALUE)
        .ok()
        .filter(|s| !s.is_empty())
}

/// 已确认失效的管道名（本进程缓存；audiodg 重启即清空）。
static DEAD_PIPES: Mutex<Option<std::collections::HashSet<String>>> = Mutex::new(None);

fn dead_pipe_seen(name: &str) -> bool {
    let guard = DEAD_PIPES.lock().unwrap_or_else(|e| e.into_inner());
    guard.as_ref().is_some_and(|s| s.contains(name))
}

fn mark_pipe_dead(name: &str) {
    let mut guard = DEAD_PIPES.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .get_or_insert_with(std::collections::HashSet::new)
        .insert(name.to_string());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 无管道名时 notify 必须零副作用直接返回（不 panic、不连接）。
    #[test]
    fn notify_without_pipe_name_is_noop() {
        notify(
            "{00000000-0000-0000-0000-000000000000}",
            "premix",
            "initialize",
        );
        notify(
            "{00000000-0000-0000-0000-000000000000}",
            "postmix",
            "child_apo",
        );
    }

    #[test]
    fn should_retry_only_transient_errors() {
        for code in [121, 231, 233] {
            assert!(should_retry(code), "error {code} should be transient");
        }
        for code in [0, 2, 5, 123] {
            assert!(!should_retry(code), "error {code} should be permanent");
        }
    }

    #[test]
    fn non_transient_open_failure_skips_retry_and_sleep() {
        let mut opens = 0u32;
        let mut sleeps = 0u32;
        let (handle, err) = open_with_retry(
            || {
                opens += 1;
                (INVALID_HANDLE_VALUE, 5)
            },
            |_| sleeps += 1,
        );
        assert_eq!(handle, INVALID_HANDLE_VALUE);
        assert_eq!(err, 5);
        assert_eq!(opens, 1);
        assert_eq!(sleeps, 0);
    }

    #[test]
    fn transient_failures_retry_bounded_within_budget() {
        let mut opens = 0u32;
        let mut sleeps: Vec<Duration> = Vec::new();
        let (handle, err) = open_with_retry(
            || {
                opens += 1;
                (INVALID_HANDLE_VALUE, 231)
            },
            |d| sleeps.push(d),
        );
        assert_eq!(handle, INVALID_HANDLE_VALUE);
        assert_eq!(err, 231);
        assert_eq!(opens, RETRY_ATTEMPTS + 1);
        assert_eq!(sleeps.len() as u32, RETRY_ATTEMPTS);
        let total: Duration = sleeps.iter().sum();
        assert!(
            total <= Duration::from_millis(100),
            "total retry sleep {total:?} exceeds 100ms budget"
        );
        assert!(sleeps.iter().all(|d| *d == RETRY_DELAY));
    }

    #[test]
    fn transient_failure_then_success_stops_retrying() {
        let mut opens = 0u32;
        let mut sleeps = 0u32;
        let ok = HANDLE(std::ptr::dangling_mut::<core::ffi::c_void>());
        let (handle, err) = open_with_retry(
            || {
                opens += 1;
                if opens == 1 {
                    (INVALID_HANDLE_VALUE, 233)
                } else {
                    (ok, 0)
                }
            },
            |_| sleeps += 1,
        );
        assert_eq!(handle, ok);
        assert_eq!(err, 0);
        assert_eq!(opens, 2);
        assert_eq!(sleeps, 1);
    }
}
