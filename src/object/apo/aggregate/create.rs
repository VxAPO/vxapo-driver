//! object/apo/aggregate 聚合对象创建与释放入口。

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::object::apo::ApoObject;
use crate::sys::com::apo_interfaces::{
    IID_IAPO, IID_IAPO_CONFIG, IID_IAPO_RT, IID_IAUDIO_SYSTEM_EFFECTS,
};
use crate::sys::com::prelude::{GUID, IUnknown};

use super::AGG_CREATED;
use super::NApo;
use super::vtable::{
    IAPO_ASE_VTBL, IAPO_CFG_VTBL, IAPO_RT_VTBL, IAPO_VTBL, ND_UNKNOWN_VTBL, OFF_ND_UNKNOWN, QiFn,
    RefFn, na_release,
};

// ── 创建入口 ────────────────────────────────────────────────────
///
/// 创建聚合 APO 对象（多接口 offset 布局）。
/// QI(接口) → 返回对应 vtable 字段地址；IUnknown → 对象基址；AddRef/Release 自维护。
///
/// # Safety
/// - `clsid` 必须是 VxAPO PreMix/PostMix。
/// - `p_unk_outer` 必须为 null 或指向有效 IUnknown 聚合外壳（COM 聚合契约，
///   生命周期由调用方/引擎管理；NApo 仅借用指针，不 AddRef/Release outer）。
pub unsafe fn create_aggregate(p_unk_outer: *mut c_void, clsid: GUID) -> *mut c_void {
    // 1. 创建 ApoObject（复用全部 DSP 逻辑）。
    let apo = ApoObject::new(clsid);
    let unknown: IUnknown = apo.into();

    // 2. QI 出 4 个内部接口指针（缓存供转发）。
    // SAFETY: unknown 是刚构造的有效 COM 接口引用；transmute_copy 仅复制出其
    // 原始接口指针（unknown 仍在本作用域内负责释放）。
    let raw = unsafe { std::mem::transmute_copy::<IUnknown, *mut c_void>(&unknown) };
    // SAFETY: COM 布局保证接口指针首字段为 vtable 指针。
    let vtbl = unsafe { *(raw as *const *const usize) };
    // SAFETY: vtable 槽 0 为 QueryInterface，签名与 QiFn 一致。
    let qi: QiFn = unsafe { std::mem::transmute(*vtbl) };

    let iapoid = IID_IAPO;
    let rtid = IID_IAPO_RT;
    let cfgid = IID_IAPO_CONFIG;
    let aseid = IID_IAUDIO_SYSTEM_EFFECTS;

    let mut i_apo: *mut c_void = std::ptr::null_mut();
    // SAFETY: qi/raw 来自上方 vtable 构造；IID 为静态常量，出参为本地变量，满足 QI 契约。
    let hr_apo = unsafe { qi(raw, &iapoid, &mut i_apo) };
    let mut i_apo_rt: *mut c_void = std::ptr::null_mut();
    // SAFETY: qi/raw 来自上方 vtable 构造；IID_IAPO_RT 为静态常量，出参为本地变量，满足 QI 契约。
    let hr_rt = unsafe { qi(raw, &rtid, &mut i_apo_rt) };
    let mut i_cfg: *mut c_void = std::ptr::null_mut();
    // SAFETY: qi/raw 来自上方 vtable 构造；IID_IAPO_CONFIG 为静态常量，出参为本地变量，满足 QI 契约。
    let hr_cfg = unsafe { qi(raw, &cfgid, &mut i_cfg) };
    let mut i_ase: *mut c_void = std::ptr::null_mut();
    // SAFETY: qi/raw 来自上方 vtable 构造；IID_IAUDIO_SYSTEM_EFFECTS 为静态常量，出参为本地变量，满足 QI 契约。
    let hr_ase = unsafe { qi(raw, &aseid, &mut i_ase) };

    if hr_apo.0 != 0 || hr_rt.0 != 0 || hr_cfg.0 != 0 || hr_ase.0 != 0 {
        let rel = |p: *mut c_void| {
            if !p.is_null() {
                // SAFETY: p 非空（上方判空），是 QI 成功取得的接口指针；COM 布局
                // 保证首字段为 vtable。
                let v = unsafe { *(p as *const *const usize) };
                // SAFETY: vtable 槽 2 为 Release，签名与 RefFn 一致。
                let r: RefFn = unsafe { std::mem::transmute(*v.add(2)) };
                // SAFETY: p 持有 QI 取得的 +1 引用，按 COM 规则释放。
                unsafe { r(p) };
            }
        };
        rel(i_apo);
        rel(i_apo_rt);
        rel(i_cfg);
        rel(i_ase);
        drop(unknown);
        return std::ptr::null_mut();
    }

    // 3. 构造 NApo（多接口 offset 布局）。
    let apo_box = Box::new(NApo {
        vtbl_apo: &IAPO_VTBL,
        vtbl_rt: &IAPO_RT_VTBL,
        vtbl_cfg: &IAPO_CFG_VTBL,
        vtbl_ase: &IAPO_ASE_VTBL,
        vtbl_nondeg_unknown: &ND_UNKNOWN_VTBL,
        p_unk_outer,
        cref: AtomicU32::new(1),
        i_apo,
        i_apo_rt,
        i_cfg,
        i_ase,
    });

    // 4. 释放 unknown 临时引用（内部接口由 NApo 持有引用）。
    drop(unknown);

    // 5. 返回**非委托 IUnknown 视图**（offset 32，与 EAPO ClassFactory 语义一致），
    //    引擎对返回值调 QI(IAPO) → na_qi（NonDQI，不委托）→ 直接返回 NApo 的 IAPO 视图。
    //    （返回 IAPO 视图（委托 QI）；引擎 QI 走 outer，外壳不认，弃用零方法）
    let base = Box::into_raw(apo_box);
    AGG_CREATED.fetch_add(1, Ordering::Relaxed);
    (base as usize + OFF_ND_UNKNOWN) as *mut c_void
}

/// 释放聚合对象（CreateInstance QI 失败时清理用）。
///
/// # Safety
/// `obj` 必须是 create_aggregate 返回的有效指针或 null。
pub unsafe fn release_aggregate(obj: *mut c_void) {
    if !obj.is_null() {
        // na_release 现在能自动识别非委托 IUnknown 视图并回退基址。
        // SAFETY: obj 非空（上方判空）且是 create_aggregate 返回的有效指针（# Safety 契约）。
        unsafe { na_release(obj) };
    }
}
