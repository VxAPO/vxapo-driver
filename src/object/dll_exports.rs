//! object/dll_exports.rs — 四个 COM DLL 导出函数 + DllMain
//!
//! 导出函数：
//! - `DllRegisterServer`：注册 COM 类与 APO
//! - `DllUnregisterServer`：注销 COM 类与 APO
//! - `DllGetClassObject`：根据 CLSID 路由到对应 ClassFactory
//! - `DllCanUnloadNow`：检查 `INST_COUNT == 0 && LOCK_COUNT == 0`，判定可否卸载
//! - `DllMain`：DLL 入口，仅保存模块句柄到全局 `static`，始终返回 `TRUE`
//!
//! 全部函数标记 `#[unsafe(no_mangle)] pub extern "system"`。
//!
//! DllMain 约束：
//! 禁止在 `DLL_PROCESS_ATTACH` 中执行以下操作：
//! - 初始化 COM（`CoInitializeEx`）
//! - 创建线程（`std::thread::spawn`）
//! - 触发全局 `static` 的复杂初始化（`once_cell::Lazy::force(）` 等)
//! - 使用 `#[ctor]` 宏标注的初始化函数
//! - 调用任何 `windows-rs` 的 COM 初始化宏
//!
//! 所有 COM 初始化与 APO 对象构造延迟到 `DllGetClassObject` 或
//! `CreateInstance` 被首次调用时执行。
//!
//! 注册表写入委托 `sys/registry.rs`；设备绑定（MMDevices/FxProperties 槽位）由
//! `install/selector/operation.rs` 负责，本模块不触碰。

use std::ffi::c_void;
use std::sync::atomic::AtomicPtr;

use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::Registry::HKEY_CLASSES_ROOT;
use windows::core::BOOL;

use crate::object::factory;
use crate::object::ref_count as inst_count;
use crate::sys::com::prelude::*;

use crate::object::vx_reg_props;

// ══════════════════════════════════════════════════════════════════════════════
// 全局状态
// ══════════════════════════════════════════════════════════════════════════════

/// DLL 模块句柄（DllMain 中保存）。
/// 用于 `GetModuleFileNameW` 获取 DLL 路径，供注册/注销使用。
static MODULE_HANDLE: AtomicPtr<std::ffi::c_void> = AtomicPtr::new(std::ptr::null_mut());

// ══════════════════════════════════════════════════════════════════════════════
// DllMain
//
// 极简实现：仅保存模块句柄，始终返回 TRUE。
//
// 禁止在 DllMain（DLL_PROCESS_ATTACH）中：
// - 初始化 COM（CoInitializeEx）
// - 创建线程（std::thread::spawn）
// - 触发全局 static 的复杂初始化（once_cell::Lazy::force、lazy_static 首次访问）
// - 使用 #[ctor] 宏标注的初始化函数
// - 调用任何 windows-rs 的 COM 初始化宏
//
// 所有 COM 初始化和 APO 对象构造必须延迟到 DllGetClassObject 或
// CreateInstance 被调用时进行（Windows Loader Lock 铁律）。
// ══════════════════════════════════════════════════════════════════════════════

/// DLL 入口点。
///
/// # Safety
///
/// 由 Windows 加载器在进程/线程 attach/detach 时调用。
/// 在 Loader Lock 持有期间执行，必须保持极简。
#[unsafe(no_mangle)]
#[allow(non_snake_case)]
pub unsafe extern "system" fn DllMain(
    h_module: HMODULE,
    ul_reason_for_call: u32,
    _lp_reserved: *mut c_void,
) -> BOOL {
    const DLL_PROCESS_ATTACH: u32 = 1;
    const DLL_PROCESS_DETACH: u32 = 0;
    const DLL_THREAD_ATTACH: u32 = 2;
    const DLL_THREAD_DETACH: u32 = 3;

    match ul_reason_for_call {
        DLL_PROCESS_ATTACH => {
            // 仅保存模块句柄，不做任何其他操作。
            // MODULE_HANDLE 是 AtomicPtr，store 只执行原子写入，无复杂初始化。
            MODULE_HANDLE.store(h_module.0, std::sync::atomic::Ordering::SeqCst);
        }
        DLL_PROCESS_DETACH => {
            // 清理：当前保持空实现。
            // 未来 telemetry/ 的日志刷新在此处执行。
        }
        DLL_THREAD_ATTACH | DLL_THREAD_DETACH => {
            // 忽略：APO 不关心线程创建/销毁。
        }
        _ => {}
    }

    BOOL::from(true)
}

// ══════════════════════════════════════════════════════════════════════════════
// DllGetClassObject
//
// 只接受 PreMix / PostMix 两个 CLSID，其余返回 CLASS_E_CLASSNOTAVAILABLE。
// 使用 `#[implement]` 自动管理 COM 生命周期，省去 `Box` 泄漏。
// ══════════════════════════════════════════════════════════════════════════════

/// 创建指定 CLSID 的 ClassFactory。
///
/// COM 运行时（`CoCreateInstance` 内部）调用此函数获取工厂。
/// 使用 `#[implement]` COM 智能指针，自动管理引用计数。
#[unsafe(no_mangle)]
#[allow(non_snake_case)]
pub unsafe extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    // ── 参数校验 ──────────────────────────────────────────
    // SAFETY: COM 运行时保证传入有效指针或 null。

    if rclsid.is_null() || riid.is_null() || ppv.is_null() {
        return E_POINTER;
    }

    // 预置 null，调用方可以据此判断失败
    // SAFETY: DllGetClassObject 的 COM 契约保证 ppv 非空且可写（上方已做 null 检查）；
    // 失败前写入 null 是 COM 惯例。
    unsafe {
        *ppv = std::ptr::null_mut();
    }

    // 惰性安装 telemetry（首次 DllGetClassObject，Loader Lock 之外）。
    // P2：此前 log 宏与 panic hook 全项目未接线，实际为 no-op。
    let logger = crate::telemetry::logger::Logger::install();
    crate::telemetry::panic::install_panic_hook(logger);

    // SAFETY: 由调用方（COM 运行时）保证 rclsid 有效。
    let clsid = unsafe { *rclsid };

    // ── CLSID 路由 ────────────────────────────────

    // 创建工厂（#[implement] COM 智能指针，ref_count 初始 = 1）
    let factory: IClassFactory = match factory::create_factory(&clsid) {
        Some(f) => f,
        None => return CLASS_E_CLASSNOTAVAILABLE,
    };

    // ── QueryInterface 获取请求的接口 ──────────────────────
    // windows-interface 0.59.3 跨模块方法不可见，使用原始 vtable 调用 QI
    // （升级 windows-rs 后可改为 factory.query(&riid, ppv)，见 CHANGELOG）。
    // SAFETY: factory 是 `#[implement]` 生成的 COM 智能指针，其内存布局首字段即接口
    // 指针；transmute_copy 只复制出该指针（factory 仍在本作用域内负责释放）。
    let raw_ptr: *mut c_void = unsafe { std::mem::transmute_copy(&factory) };
    // SAFETY: raw_ptr 指向有效的 COM 对象；COM 布局保证首字段为 vtable 指针。
    let vtbl = unsafe { *(raw_ptr as *const *const usize) };
    type QIFn = unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;
    // vtable[0] = QueryInterface
    // SAFETY: COM 契约规定 vtable 第 0 项即 QueryInterface，其签名与 QIFn 一致。
    let qi: QIFn = unsafe { std::mem::transmute(*vtbl.add(0)) };

    // SAFETY: raw_ptr 有效；riid 与 ppv 由 DllGetClassObject 契约保证有效
    // （函数入口已检查非空），调用方按 COM 规则接收引用。
    let hr = unsafe { qi(raw_ptr, &*riid, ppv) };

    // 释放工厂的临时引用（drop 触发 Release）
    drop(factory);
    // QI 成功时 ref_count 2 → 1，客户端持有 *ppv
    // QI 失败时 ref_count 1 → 0，对象自动释放

    if hr.is_err() {
        // SAFETY: ppv 由调用方保证可写；QI 失败按 COM 惯例把出参置 null。
        unsafe { *ppv = std::ptr::null_mut() };
    }

    hr
}

// ══════════════════════════════════════════════════════════════════════════════
// DllCanUnloadNow
//
// INST_COUNT（活跃实例）和 LOCK_COUNT（客户端锁定）均零才返回 S_OK。
// ══════════════════════════════════════════════════════════════════════════════

/// 检查 DLL 是否可以安全卸载。
///
/// COM 运行时定期调用此函数。INST_COUNT 与 LOCK_COUNT 均为零时可以卸载。
#[unsafe(no_mangle)]
#[allow(non_snake_case)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    if inst_count::is_zero() && factory::lock_is_zero() {
        S_OK
    } else {
        S_FALSE
    }
}

// ── AudioEngine APO 注册键常量（对齐 EAPO 注册树， reg query 实证）──
const AE_FLAGS: u32 = 0x0000_000D; // FRAMESPERSECOND_MUST_MATCH | BITSPERSAMPLE_MUST_MATCH | INPLACE
/// AudioEngine APO 注册键 `MaxInstances`：与 `REG_PROPS_*.u32MaxInstances` 一致。
pub(crate) const AE_MAX_INSTANCES: u32 = 0xFFFF_FFFF;
const AE_NUM_INTERFACES: u32 = 1;
const AE_VERSION_MAJOR: u32 = 1;
const AE_VERSION_MINOR: u32 = 0;
const AE_CONNECTION_MIN: u32 = 1;
const AE_CONNECTION_MAX: u32 = 1;
const AE_INTERFACE0: &str = "{FD7F2B29-24D0-4B5C-B177-592C39F9CA10}"; // IAudioProcessingObject::IID

// ══════════════════════════════════════════════════════════════════════════════
// DllRegisterServer
//
// 职责边界（澄清）：regsvr32 无设备参数，只做全局 COM 类注册
// （不触碰 MMDevices / FxProperties，设备绑定属 install_endpoint）。
// 注册顺序：PostMix → PreMix。任一步失败 → 逆序回滚已注册条目 → SELFREG_E_CLASS。
// ══════════════════════════════════════════════════════════════════════════════

/// 注册 COM 类（全局 COM 类注册，使 DLL 可被 CoCreateInstance 实例化）。
///
/// 由 `regsvr32 vxapo.dll` 调用。幂等：键已存在时覆盖写入。
/// 注册顺序：PostMix → PreMix；失败逆序回滚 → `SELFREG_E_CLASS`。
#[unsafe(no_mangle)]
#[allow(non_snake_case)]
pub extern "system" fn DllRegisterServer() -> HRESULT {
    // 获取 DLL 路径 — 需要 HMODULE（DllMain 中保存）。
    let dll_path = match get_dll_path() {
        Some(p) => p,
        None => return SELFREG_E_CLASS,
    };

    register_apo_with_path(&dll_path)
}

/// 以显式 DLL 路径注册 APO COM 类（CLI 宿主进程调用）。
///
/// 新开发者拿到 CLI + driver 二进制后直接 `install`，其机器上**没有注册表绑定**
/// （未跑过 regsvr32），CLI 必须在写槽位前自动注册，否则 verify（CoCreateInstance）
/// 报 0x80040154。本函数接收显式路径（DLL 定位由调用方决定，exe 同级约定），
/// 不依赖 `MODULE_HANDLE`（该静态仅 DLL 被加载进进程时有值；CLI 静态链接 rlib 无 DLL DllMain）。
pub fn register_apo_with_path(dll_path: &str) -> HRESULT {
    // 注册顺序：PostMix → PreMix
    let entries = vx_reg_props::registration_order();

    for (i, entry) in entries.iter().enumerate() {
        if register_com_class(entry, dll_path).is_err() {
            // 注册失败，按逆序回滚已注册的条目
            for j in (0..i).rev() {
                let _ = unregister_com_class(&entries[j]);
            }
            return SELFREG_E_CLASS;
        }
    }

    S_OK
}

// ══════════════════════════════════════════════════════════════════════════════
// DllUnregisterServer
//
// 先删 InprocServer32 子键再删 CLSID 父键。
// 注销顺序：PreMix → PostMix（与注册相反）。
// ══════════════════════════════════════════════════════════════════════════════

/// 注销 COM 类。
///
/// 由 `regsvr32 /u vxapo.dll` 调用。
/// 注销顺序：PreMix → PostMix（与注册相反）。
/// 尽力清理，即使某条目注销失败也继续。
#[unsafe(no_mangle)]
#[allow(non_snake_case)]
pub extern "system" fn DllUnregisterServer() -> HRESULT {
    // 注销顺序：PreMix → PostMix（与注册相反）
    let entries = vx_reg_props::unregistration_order();
    for entry in &entries {
        // 尽力清理，即使某条目注销失败也继续
        let _ = unregister_com_class(entry);
    }
    S_OK
}

// ══════════════════════════════════════════════════════════════════════════════
// 内部辅助
// ══════════════════════════════════════════════════════════════════════════════

/// 获取当前 DLL 的文件路径。
///
/// 使用 `GetModuleFileNameW` + `MODULE_HANDLE`。
fn get_dll_path() -> Option<String> {
    let ptr = MODULE_HANDLE.load(std::sync::atomic::Ordering::SeqCst);
    if ptr.is_null() {
        return None;
    }
    let h_module = HMODULE(ptr);

    let mut buf = vec![0u16; 1024];
    // SAFETY: h_module 由 DllMain 保存，buf 容量足够。
    let len = unsafe {
        windows::Win32::System::LibraryLoader::GetModuleFileNameW(Some(h_module), &mut buf)
    };
    if len == 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}

/// 注册单个 CLSID 的 COM 类。
///
/// 写入 `HKCR\CLSID\{GUID}`（(Default）=友好名)与 `InprocServer32`
/// （(Default）=DLL 路径 + ThreadingModel="Both")，经 `sys/registry`。
/// 失败由 `DllRegisterServer` 统一回滚（错误为注册表错误的文本描述）。
///
/// **CLSID 父键(Default) 友好名（对齐 EAPO）**：EAPO 的 CLSID 注册树
/// 在父键有(Default)="EqualizerAPO Pre-Mix Class"；VxAPO 之前只写 InprocServer32
/// 缺父键默认值。音频引擎按 CLSID 父键辨识 APO，故补写 `entry.friendly_name`。
fn register_com_class(
    entry: &vx_reg_props::ClsidEntry,
    dll_path: &str,
) -> crate::utils::vx_error::Result<()> {
    // CLSID 父键(Default) = 友好名（EAPO 对齐）。
    let clsid_key =
        crate::sys::registry::RegKey::create(HKEY_CLASSES_ROOT, &entry.clsid_key_path())?;
    clsid_key.write_sz("", &entry.friendly_name)?;
    drop(clsid_key);

    // InprocServer32 键（KEY_ALL_ACCESS；键已存在时覆盖写入 → 幂等）
    let inproc_path = entry.inproc_server_path();
    let key = crate::sys::registry::RegKey::create(HKEY_CLASSES_ROOT, &inproc_path)?;

    // 写(Default) = DLL 路径
    key.write_sz("", dll_path)?;

    // 写 ThreadingModel = "Both"
    key.write_sz("ThreadingModel", "Both")?;

    // ---- AudioEngine APO 注册键 ----
    // Windows 引擎读端点槽位 CLSID 后，从
    // `HKCR\AudioEngine\AudioProcessingObjects\{CLSID}` 取 APO 属性（Flags/接口数等）。
    // 缺失该键 → 引擎静默跳过（DLL 不加载、无事件日志），必须补齐。
    // 结构对齐 EAPO 注册树（EqualizerAPO.cpp CRegAPOProperties）。
    let ae_path = entry.audio_engine_path();
    let ae_key = crate::sys::registry::RegKey::create(HKEY_CLASSES_ROOT, &ae_path)?;
    ae_key.write_sz("FriendlyName", &entry.friendly_name)?;
    ae_key.write_sz("Copyright", "VxAPO Project")?;
    ae_key.write_dword("Flags", AE_FLAGS)?;
    ae_key.write_dword("NumAPOInterfaces", AE_NUM_INTERFACES)?;
    ae_key.write_sz("APOInterface0", AE_INTERFACE0)?;
    ae_key.write_dword("MaxInstances", AE_MAX_INSTANCES)?;
    // 完整 11 字段对齐 EAPO：字段不全 → 引擎只 LoadLibrary 不实例化 APO → 无声。
    // Major/Minor + Min/Max In/Out 6 字段。
    ae_key.write_dword("MajorVersion", AE_VERSION_MAJOR)?;
    ae_key.write_dword("MinorVersion", AE_VERSION_MINOR)?;
    ae_key.write_dword("MinInputConnections", AE_CONNECTION_MIN)?;
    ae_key.write_dword("MaxInputConnections", AE_CONNECTION_MAX)?;
    ae_key.write_dword("MinOutputConnections", AE_CONNECTION_MIN)?;
    ae_key.write_dword("MaxOutputConnections", AE_CONNECTION_MAX)?;
    drop(ae_key);

    Ok(())
}

/// 注销单个 CLSID 的 COM 类。
///
/// 先删 `InprocServer32` 子键，再删 `CLSID\{GUID}` 父键；键不存在视为成功（幂等）。
fn unregister_com_class(entry: &vx_reg_props::ClsidEntry) -> crate::utils::vx_error::Result<()> {
    // 删除 InprocServer32 子键（幂等）
    crate::sys::registry::delete_tree(HKEY_CLASSES_ROOT, &entry.inproc_server_path())?;
    // 删除 AudioEngine APO 注册键（与注册对称；键不存在视为成功）
    crate::sys::registry::delete_tree(HKEY_CLASSES_ROOT, &entry.audio_engine_path())?;
    // 删除 CLSID 父键（幂等）
    crate::sys::registry::delete_tree(HKEY_CLASSES_ROOT, &entry.clsid_key_path())?;
    Ok(())
}

// ══════════════════════════════════════════════════════════════════════════════
// 测试
// ══════════════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::vx_reg_props::{CLSID_VXAPO_POST_MIX, CLSID_VXAPO_PRE_MIX};
    use crate::sys::com::prelude::{GUID, IUnknown, Interface};

    /// 本模块测试读写**进程级**全局计数（`inst_count` / `factory` 锁计数），
    /// 且各自先 `reset_for_test()` 再断言精确值。锁必须与 `object/factory.rs` 的
    /// 测试模块**共用同一把**，否则跨模块并行时仍会互相清零（见
    /// `object/ref_count.rs::GLOBAL_STATE_LOCK` 的说明）。
    use crate::object::ref_count::serial_lock;

    /// 释放 COM 接口指针（通过 vtable 调用 Release）。
    ///
    /// `#[implement]` COM 智能指针在 windows-interface 0.59.3 下方法不可见，
    /// 故走原始 vtable（可见后改用 `.release()`，见 CHANGELOG）。
    ///
    /// # Safety
    ///
    /// `ptr` 必须是有效的 COM 接口指针，或 null。
    unsafe fn release_com_ptr(ptr: *mut c_void) {
        if ptr.is_null() {
            return;
        }
        // SAFETY: ptr 非空（上方已判空）；COM 布局保证接口指针首字段为 vtable。
        let vtbl = unsafe { *(ptr as *const *const usize) };
        type ReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;
        // vtable[2] = Release
        // SAFETY: vtable 槽 2 为 Release，签名与 ReleaseFn 一致。
        let release: ReleaseFn = unsafe { std::mem::transmute(*vtbl.add(2)) };
        // SAFETY: ptr 有效且持有引用（本函数 # Safety 契约），按 COM 规则释放。
        unsafe { release(ptr) };
    }

    // ── DllCanUnloadNow ─────────────────────────────────────────────────────

    #[test]
    fn can_unload_when_empty() {
        let _l = serial_lock();
        inst_count::reset_for_test();
        factory::lock_reset_for_test();
        assert_eq!(DllCanUnloadNow(), S_OK);
    }

    #[test]
    fn cannot_unload_with_instance() {
        let _l = serial_lock();
        inst_count::reset_for_test();
        factory::lock_reset_for_test();

        // 创建 APO 对象实例，INST_COUNT + 1
        let _apo = crate::object::apo::ApoObject::new(CLSID_VXAPO_PRE_MIX);
        assert_eq!(inst_count::get(), 1);
        assert_eq!(DllCanUnloadNow(), S_FALSE);

        // drop 时析构函数调用 Release，INST_COUNT - 1
        drop(_apo);
        assert_eq!(DllCanUnloadNow(), S_OK);
    }

    #[test]
    fn cannot_unload_with_lock() {
        let _l = serial_lock();
        inst_count::reset_for_test();
        factory::lock_reset_for_test();

        factory::lock_increment();
        assert_eq!(DllCanUnloadNow(), S_FALSE);

        factory::lock_decrement();
        assert_eq!(DllCanUnloadNow(), S_OK);
    }

    #[test]
    fn cannot_unload_with_both() {
        let _l = serial_lock();
        inst_count::reset_for_test();
        factory::lock_reset_for_test();

        inst_count::increment();
        factory::lock_increment();
        assert_eq!(DllCanUnloadNow(), S_FALSE);

        // 仅释放实例，仍有锁定
        inst_count::decrement();
        assert_eq!(DllCanUnloadNow(), S_FALSE);

        // 释放锁定后全部清零
        factory::lock_decrement();
        assert_eq!(DllCanUnloadNow(), S_OK);
    }

    // ── DllGetClassObject ───────────────────────────────────────────────────

    #[test]
    fn get_class_object_premix() {
        let _l = serial_lock();
        inst_count::reset_for_test();
        let clsid = CLSID_VXAPO_PRE_MIX;
        let iid = IUnknown::IID;
        let mut ppv: *mut c_void = std::ptr::null_mut();

        // SAFETY: clsid/iid 为本地存活 GUID，ppv 为本地出参；
        // 参数均满足 DllGetClassObject 的契约（非空且对齐）。
        let hr = unsafe {
            DllGetClassObject(
                &clsid as *const GUID,
                &iid as *const GUID,
                &mut ppv as *mut *mut c_void,
            )
        };

        assert_eq!(hr, S_OK);
        assert!(!ppv.is_null());

        // 通过 vtable 调用 Release 释放
        // SAFETY: ppv 由上面的 DllGetClassObject 成功返回（已断言非空），持有 +1 引用，
        // 按 COM 规则释放；release_com_ptr 内部走 vtable[2]。
        unsafe {
            release_com_ptr(ppv);
        }
    }

    #[test]
    fn get_class_object_postmix() {
        let _l = serial_lock();
        inst_count::reset_for_test();
        let clsid = CLSID_VXAPO_POST_MIX;
        let iid = IUnknown::IID;
        let mut ppv: *mut c_void = std::ptr::null_mut();

        // SAFETY: clsid/iid 与出参 ppv 均为本作用域的本地变量，生命周期覆盖调用。
        let hr = unsafe {
            DllGetClassObject(
                &clsid as *const GUID,
                &iid as *const GUID,
                &mut ppv as *mut *mut c_void,
            )
        };

        assert_eq!(hr, S_OK);
        assert!(!ppv.is_null());

        // 通过 vtable 调用 Release 释放
        // SAFETY: ppv 是成功返回的接口指针，持有 +1 引用，此处释放恰好抵消该引用。
        unsafe {
            release_com_ptr(ppv);
        }
    }

    #[test]
    fn get_class_object_unknown_clsid() {
        let clsid = GUID::zeroed();
        let iid = IUnknown::IID;
        let mut ppv: *mut c_void = std::ptr::null_mut();

        // SAFETY: GUID::zeroed() 是合法的“未注册 CLSID”，用于验证 E_INVALIDARG 分支；
        // clsid/iid 与 ppv 均为本地存活对象。
        let hr = unsafe {
            DllGetClassObject(
                &clsid as *const GUID,
                &iid as *const GUID,
                &mut ppv as *mut *mut c_void,
            )
        };

        assert_eq!(hr, CLASS_E_CLASSNOTAVAILABLE);
        assert!(ppv.is_null());
    }

    #[test]
    fn get_class_object_null_pointers() {
        // SAFETY: 本用例专门验证空指针入参。DllGetClassObject 在入口先做 null 检查
        // 并返回 E_POINTER，不会解引用传入的空指针。
        let hr =
            unsafe { DllGetClassObject(std::ptr::null(), std::ptr::null(), std::ptr::null_mut()) };
        assert_eq!(hr, E_POINTER);
    }

    // ── DllMain ─────────────────────────────────────────────────────────────

    #[test]
    fn dll_main_attach_returns_true() {
        // DLL_PROCESS_ATTACH = 1
        // SAFETY: DllMain 允许以默认 HMODULE 与 null 保留参数直接调用（实现不使用它们），
        // 本用例验证返回值语义。
        let result = unsafe { DllMain(HMODULE::default(), 1, std::ptr::null_mut()) };
        assert!(result.as_bool());
    }

    #[test]
    fn dll_main_detach_returns_true() {
        // DLL_PROCESS_DETACH = 0
        // SAFETY: 默认 HMODULE 与 null 保留参数，DllMain 实现在该分支不访问它们。
        let result = unsafe { DllMain(HMODULE::default(), 0, std::ptr::null_mut()) };
        assert!(result.as_bool());
    }

    #[test]
    fn dll_main_unknown_reason() {
        // 未定义的 reason 值也始终返回 TRUE
        // SAFETY: 未定义的 reason 走返回值分支，实现不解引用任何指针。
        let result = unsafe { DllMain(HMODULE::default(), 999, std::ptr::null_mut()) };
        assert!(result.as_bool());
    }

    // ── 端到端：获取工厂 → 释放 → 确认可卸载 ────────────────

    #[test]
    fn full_lifecycle_simulation() {
        let _l = serial_lock();
        inst_count::reset_for_test();
        factory::lock_reset_for_test();

        // 1. 获取 ClassFactory（通过 DllGetClassObject → QI IUnknown）
        let clsid = CLSID_VXAPO_PRE_MIX;
        let iid = IUnknown::IID;
        let mut ppv: *mut c_void = std::ptr::null_mut();

        // SAFETY: 本地存活的 clsid/iid 与本地出参 ppv，满足导出函数契约。
        let hr = unsafe {
            DllGetClassObject(
                &clsid as *const GUID,
                &iid as *const GUID,
                &mut ppv as *mut *mut c_void,
            )
        };
        assert_eq!(hr, S_OK);
        assert!(!ppv.is_null());

        // 2. 释放工厂（#[implement] COM 智能指针）
        // SAFETY: ppv 为 DllGetClassObject 成功返回的 +1 引用，此处按 COM 规则释放，
        // 之后 DllCanUnloadNow 才可能返回可卸载。
        unsafe {
            release_com_ptr(ppv);
        }

        // 3. 确认可卸载
        assert_eq!(DllCanUnloadNow(), S_OK);
    }
}
