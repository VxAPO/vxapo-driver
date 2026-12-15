//! object/apo/aggregate 手写 COM 多接口 vtable 布局与 IUnknown 委托。

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::sys::com::apo_interfaces::{
    IID_IAPO, IID_IAPO_CONFIG, IID_IAPO_RT, IID_IAUDIO_SYSTEM_EFFECTS,
};
use crate::sys::com::prelude::{
    E_NOINTERFACE, E_POINTER, GUID, HRESULT, IUnknown, Interface, S_OK,
};

use super::AGG_DESTROYED;

// ── vtable 槽位类型 ─────────────────────────────────────────────
pub(super) type QiFn =
    unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;
pub(super) type RefFn = unsafe extern "system" fn(*mut c_void) -> u32;

#[repr(C)]
pub(super) struct IapoVtbl {
    qi: QiFn,
    addref: RefFn,
    release: RefFn,
    reset: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    get_latency: unsafe extern "system" fn(*mut c_void, *mut i64) -> HRESULT,
    get_reg_props: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
    initialize: unsafe extern "system" fn(*mut c_void, u32, *const u8) -> HRESULT,
    is_input_fmt: unsafe extern "system" fn(
        *mut c_void,
        *mut c_void,
        *mut c_void,
        *mut *mut c_void,
    ) -> HRESULT,
    is_output_fmt: unsafe extern "system" fn(
        *mut c_void,
        *mut c_void,
        *mut c_void,
        *mut *mut c_void,
    ) -> HRESULT,
    get_input_channels: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
}

#[repr(C)]
pub(super) struct IapoRtVtbl {
    qi: QiFn,
    addref: RefFn,
    release: RefFn,
    apo_process:
        unsafe extern "system" fn(*mut c_void, u32, *const *const c_void, u32, *mut *mut c_void),
    calc_input: unsafe extern "system" fn(*mut c_void, u32) -> u32,
    calc_output: unsafe extern "system" fn(*mut c_void, u32) -> u32,
}

#[repr(C)]
pub(super) struct IapoCfgVtbl {
    qi: QiFn,
    addref: RefFn,
    release: RefFn,
    lock_for_process: unsafe extern "system" fn(
        *mut c_void,
        u32,
        *const *const c_void,
        u32,
        *const *const c_void,
    ) -> HRESULT,
    unlock_for_process: unsafe extern "system" fn(*mut c_void) -> HRESULT,
}

#[repr(C)]
pub(super) struct IapoAseVtbl {
    qi: QiFn,
    addref: RefFn,
    release: RefFn,
}

// ── NApo 聚合对象（多接口 offset 布局） ───────────────────────
// repr(C) 字段顺序固定：vtbl_apo(0) / vtbl_rt(8) / vtbl_cfg(16) / vtbl_ase(24)。
// 每个接口指针 = 对应 vtable 字段地址；stub 用偏移还原基址（标准 COM 多接口 offset）。
#[repr(C)]
pub(super) struct IUnknownVtbl {
    qi: QiFn,
    addref: RefFn,
    release: RefFn,
}

// 常量（x64 指针 8 字节）：
pub(super) const OFF_RT: usize = 8;
pub(super) const OFF_CFG: usize = 16;
pub(super) const OFF_ASE: usize = 24;
/// 非委托 IUnknown 视图（EAPO INonDelegatingUnknown 子对象，offset 32）。
/// CreateInstance 返回此视图，引擎 QI(IAPO) 走此视图的 NonDelegatingQI。
pub(super) const OFF_ND_UNKNOWN: usize = 32;

// 编译期护栏：偏移常量按 x64（8 字节指针）硬编码，
// 32 位构建直接编译失败，不得带错误布局进入链接/运行。
const _: () = assert!(core::mem::size_of::<*const ()>() == 8);

#[repr(C)]
pub struct NApo {
    /// IAudioProcessingObject vtable 指针（offset 0 = 对象基址首字段）。
    pub(super) vtbl_apo: *const IapoVtbl,
    /// IAudioProcessingObjectRT vtable 指针（offset 8）。
    pub(super) vtbl_rt: *const IapoRtVtbl,
    /// IAudioProcessingObjectConfiguration vtable 指针（offset 16）。
    pub(super) vtbl_cfg: *const IapoCfgVtbl,
    /// IAudioSystemEffects vtable 指针（offset 24）。
    pub(super) vtbl_ase: *const IapoAseVtbl,
    /// 非委托 IUnknown 视图（offset 32，EAPO INonDelegatingUnknown）。
    /// 槽 0-2 = NonDelegatingQI/AddRef/Release（自维护 + 直接暴露 inner 接口）。
    /// **CreateInstance 聚合/非聚合统一返回此视图**（EAPO 同语义）。
    pub(super) vtbl_nondeg_unknown: *const IUnknownVtbl,
    /// 聚合外壳 IUnknown（NULL = 非聚合）。
    pub(super) p_unk_outer: *mut c_void,
    /// 引用计数（自维护，NonDelegating 语义）。
    pub(super) cref: AtomicU32,
    /// 内部 4 接口（ApoObject 创建后 QI 缓存，NApo Release 归零时释放）。
    pub(super) i_apo: *mut c_void,
    pub(super) i_apo_rt: *mut c_void,
    pub(super) i_cfg: *mut c_void,
    pub(super) i_ase: *mut c_void,
}

/// 从接口指针还原 NApo 基址（offset 回退）。
pub(super) fn base_from_iface(iface: *mut c_void, offset: usize) -> *mut NApo {
    // SAFETY: 调用方保证 iface 是指向 NApo 内某字段的地址，回退 offset 得基址。
    ((iface as usize) - offset) as *mut NApo
}

fn as_apo<'a>(base: *mut NApo) -> &'a NApo {
    // SAFETY: 调用方保证 base 指向有效 NApo。
    unsafe { &*base }
}

/// 从任意接口视图还原 NApo 基址。
unsafe fn base_from_this(this: *mut c_void) -> *mut NApo {
    // SAFETY: 调用方保证 this 指向 NApo 内某个视图字段地址。
    //
    // 不变式（文档化）：RT/CFG/ASE 三个接口视图的 stub 一律先经
    // `base_from_iface` 回退到基址，再进 `na_*`；IAPO 视图 offset 为 0，
    // `this == base`。因此运行时唯一可能走到本函数的“非基址视图”只有
    // `vtbl_nondeg_unknown`（offset 32），用 vtable 静态地址唯一性区分。
    // 新增直接以 RT/CFG/ASE 视图调用 `na_qi` 的路径前，必须重新论证此不变式。
    // SAFETY: this 由调用方按 COM 契约传入（NApo 内某视图字段地址）；按 COM 布局读首
    // 字段只为比较 vtable 地址，不解引用其它字段。
    let this_vtbl = unsafe { *(this as *const *const usize) };
    if std::ptr::eq(this_vtbl, &raw const ND_UNKNOWN_VTBL as *const usize) {
        base_from_iface(this, OFF_ND_UNKNOWN)
    } else {
        this as *mut NApo
    }
}

// ── Delegating IUnknown（聚合语义核心）───────────────────────
// 引擎通过 IAPO/RT/CFG/ASE 接口指针调 QI/AddRef/Release 时，走的是 **delegating 版本**
// （委托 pUnkOuter）：引擎 IAPO->QI(IUnknown) 必须返回 outer IUnknown（聚合身份），
// 身份检查才通过（否则判接口来自不同对象 → 弃用 → 方法零调用）。
// NonDelegating（na_qi/na_addref/na_release）保留为 inner 真实实现，供 outer 经特殊路径调用。

/// delegating QI 核心：非聚合 → na_qi；聚合 → 委托 outer->QI。
unsafe fn delegate_qi_at(base: *mut NApo, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT {
    let apo = as_apo(base);
    if apo.p_unk_outer.is_null() {
        // SAFETY: base 指向有效 NApo（本 unsafe fn 的指针契约）；riid/ppv 由 COM 契约保证。
        return unsafe { na_qi(base as *mut c_void, riid, ppv) };
    }
    // 委托 outer，引擎身份检查通过（IAPO->QI(IUnknown） = outer IUnknown)
    // SAFETY: COM 聚合契约保证 p_unk_outer 是有效 IUnknown 实现（引擎外壳，
    // 生命周期由引擎管理）；vtable 槽 0 为该对象的 QI。
    let outer_vtbl = unsafe { *(apo.p_unk_outer as *const *const usize) };
    // SAFETY: vtable 槽 0 为该 outer 的 QueryInterface，签名与 QiFn 一致。
    let qi: QiFn = unsafe { std::mem::transmute(*outer_vtbl) };
    // SAFETY: qi 为上述 QueryInterface；p_unk_outer 有效，riid/ppv 由 COM 契约保证有效。
    unsafe { qi(apo.p_unk_outer, riid, ppv) }
}

/// delegating AddRef：非聚合 → na_addref；聚合 → 委托 outer->AddRef。
unsafe fn delegate_addref_at(base: *mut NApo) -> u32 {
    let apo = as_apo(base);
    if apo.p_unk_outer.is_null() {
        // SAFETY: base 指向有效 NApo（本 unsafe fn 的指针契约）。
        return unsafe { na_addref(base as *mut c_void) };
    }
    // SAFETY: 同 delegate_qi_at。p_unk_outer 为有效聚合外壳，槽 1 为 AddRef。
    let outer_vtbl = unsafe { *(apo.p_unk_outer as *const *const usize) };
    // SAFETY: vtable 槽 1 为该 outer 的 AddRef，签名与 RefFn 一致。
    let addref: RefFn = unsafe { std::mem::transmute(*outer_vtbl.add(1)) };
    // SAFETY: addref 为上述 AddRef，参数为有效的 outer 指针（p_unk_outer）。
    unsafe { addref(apo.p_unk_outer) }
}

/// delegating Release：非聚合 → na_release；聚合 → 委托 outer->Release。
unsafe fn delegate_release_at(base: *mut NApo) -> u32 {
    let apo = as_apo(base);
    if apo.p_unk_outer.is_null() {
        // SAFETY: base 指向有效 NApo（本 unsafe fn 的指针契约）。
        return unsafe { na_release(base as *mut c_void) };
    }
    // SAFETY: 同 delegate_qi_at。p_unk_outer 为有效聚合外壳，槽 2 为 Release。
    let outer_vtbl = unsafe { *(apo.p_unk_outer as *const *const usize) };
    // SAFETY: vtable 槽 2 为该 outer 的 Release，签名与 RefFn 一致。
    let release: RefFn = unsafe { std::mem::transmute(*outer_vtbl.add(2)) };
    // SAFETY: release 为上述 Release，参数为有效且持有引用的 outer 指针。
    unsafe { release(apo.p_unk_outer) }
}

// IAPO 接口 ptr = base+0（offset 0，this 即 base）。
unsafe extern "system" fn apo_dl_qi(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: this 是 COM 传入的 IAPO 视图指针（base+0），指向有效 NApo。
    unsafe { delegate_qi_at(this as *mut NApo, riid, ppv) }
}
unsafe extern "system" fn apo_dl_addref(this: *mut c_void) -> u32 {
    // SAFETY: this 是 COM 传入的 IAPO 视图指针（base+0），指向有效 NApo。
    unsafe { delegate_addref_at(this as *mut NApo) }
}
unsafe extern "system" fn apo_dl_release(this: *mut c_void) -> u32 {
    // SAFETY: this 是 COM 传入的 IAPO 视图指针（base+0），指向有效 NApo。
    unsafe { delegate_release_at(this as *mut NApo) }
}

// IAPO_RT 接口 ptr = base+8，需回退。
unsafe extern "system" fn rt_dl_qi(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: base_from_iface 把 RT 视图指针（base+8）回退为对象基址；
    // delegate_qi_at 按其 # Safety 契约处理。
    unsafe { delegate_qi_at(base_from_iface(this, OFF_RT), riid, ppv) }
}
unsafe extern "system" fn rt_dl_addref(this: *mut c_void) -> u32 {
    // SAFETY: base_from_iface 把 RT 视图指针（base+8）回退为对象基址。
    unsafe { delegate_addref_at(base_from_iface(this, OFF_RT)) }
}
unsafe extern "system" fn rt_dl_release(this: *mut c_void) -> u32 {
    // SAFETY: base_from_iface 把 RT 视图指针（base+8）回退为对象基址。
    unsafe { delegate_release_at(base_from_iface(this, OFF_RT)) }
}

// IAPO_CFG 接口 ptr = base+16，需回退。
unsafe extern "system" fn cfg_dl_qi(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: base_from_iface 把 CFG 视图指针（base+16）回退为对象基址；
    // delegate_qi_at 按其 # Safety 契约处理。
    unsafe { delegate_qi_at(base_from_iface(this, OFF_CFG), riid, ppv) }
}
unsafe extern "system" fn cfg_dl_addref(this: *mut c_void) -> u32 {
    // SAFETY: base_from_iface 把 CFG 视图指针（base+16）回退为对象基址。
    unsafe { delegate_addref_at(base_from_iface(this, OFF_CFG)) }
}
unsafe extern "system" fn cfg_dl_release(this: *mut c_void) -> u32 {
    // SAFETY: base_from_iface 把 CFG 视图指针（base+16）回退为对象基址。
    unsafe { delegate_release_at(base_from_iface(this, OFF_CFG)) }
}

// IAPO_ASE 接口 ptr = base+24，需回退。
unsafe extern "system" fn ase_dl_qi(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: base_from_iface 把 ASE 视图指针（base+24）回退为对象基址；
    // delegate_qi_at 按其 # Safety 契约处理。
    unsafe { delegate_qi_at(base_from_iface(this, OFF_ASE), riid, ppv) }
}
unsafe extern "system" fn ase_dl_addref(this: *mut c_void) -> u32 {
    // SAFETY: base_from_iface 把 ASE 视图指针（base+24）回退为对象基址。
    unsafe { delegate_addref_at(base_from_iface(this, OFF_ASE)) }
}
unsafe extern "system" fn ase_dl_release(this: *mut c_void) -> u32 {
    // SAFETY: base_from_iface 把 ASE 视图指针（base+24）回退为对象基址。
    unsafe { delegate_release_at(base_from_iface(this, OFF_ASE)) }
}

// ── NonDelegatingQI（EAPO:519-538）───────────────────────────
// this 可能是任意接口视图（非委托 IUnknown 视图 base+32 / IAPO base / RT base+8 …），
// 统一按指向的 vtable 判断当前这是哪个视图，还原 base 再暴露接口。
unsafe extern "system" fn na_qi(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if riid.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    // SAFETY: ppv 非空已在上方检查；按 COM 惯例预置 null 供调用方判断失败。
    unsafe { *ppv = std::ptr::null_mut() };
    // SAFETY: riid 非空已在入口检查，读取一次 GUID 值（只读）。
    let iid = unsafe { *riid };

    // 判断当前视图：this 指向的 vtable 地址 = ND_UNKNOWN_VTBL → 非委托 IUnknown 视图（offset 32）。
    // 否则视为对象基址（offset 0，非聚合直接对对象调 QI 的路径）。
    // SAFETY: this 必须是 NApo 内某视图字段地址（create_aggregate 返回的偏移指针）。
    let base = unsafe { base_from_this(this) };
    let apo = as_apo(base);

    // QI(IUnknown) → 返回非委托 IUnknown 视图（EAPO:521-522，NonDelegatingUnknown 身份）。
    // 返回 `&vtbl_nondeg_unknown`（base+32），基址 base 是 IAPO 委托视图，
    // 引擎对它的 QI 走委托 outer → 外壳不认 → 弃用零方法（实测根因）。
    if iid == IUnknown::IID {
        let nd_view = &raw const apo.vtbl_nondeg_unknown as *const IUnknownVtbl as *mut c_void;
        // SAFETY: ppv 非空已检查；nd_view 指向本对象内的 vtable 字段，
        // 其生命周期与 NApo 对象一致。
        unsafe { *ppv = nd_view };
        // SAFETY: nd_view 是刚构造的合法视图指针，NonDelegating AddRef 会经
        // base_from_this 回退到同一 NApo 基址自增计数。
        unsafe { na_addref(nd_view) }; // NonDAddRef（自维护，base_from_this 自动回退）
        return S_OK;
    }

    // 其余接口 → 返回 NApo 对应 vtable 字段地址（多接口 offset）。
    let target: *mut c_void = if iid == IID_IAPO {
        &raw const apo.vtbl_apo as *const IapoVtbl as *mut c_void
    } else if iid == IID_IAPO_RT {
        &raw const apo.vtbl_rt as *const IapoRtVtbl as *mut c_void
    } else if iid == IID_IAPO_CONFIG {
        &raw const apo.vtbl_cfg as *const IapoCfgVtbl as *mut c_void
    } else if iid == IID_IAUDIO_SYSTEM_EFFECTS {
        &raw const apo.vtbl_ase as *const IapoAseVtbl as *mut c_void
    } else {
        return E_NOINTERFACE;
    };
    // SAFETY: ppv 非空已检查；target 是本对象内的 vtable 字段地址，偏移与所选接口一致。
    unsafe { *ppv = target };
    // 与 EAPO 行为对齐：QI 成功后调用「返回视图」的 AddRef。
    // IUnknown 视图 = NonDAddRef；IAPO/RT/CFG/ASE 视图 = 该视图自己的 AddRef
    // （聚合时委托 outer->AddRef，非聚合时 na_addref）。
    // SAFETY: target 有效（本对象 vtable 字段）；其 vtable 槽 1 为该视图的 AddRef，
    // 签名与 RefFn 一致；QI 成功后对返回视图 AddRef 是 COM 契约要求。
    unsafe {
        let vtbl = *(target as *const *const usize);
        let addref: RefFn = std::mem::transmute(*vtbl.add(1));
        addref(target);
    }
    S_OK
}

// ── NonDelegatingAddRef/Release（EAPO:541-555，自维护）────────
unsafe extern "system" fn na_addref(this: *mut c_void) -> u32 {
    // SAFETY: this 指向本对象某视图字段（vtable 契约），base_from_this 回退基址。
    let apo = as_apo(unsafe { base_from_this(this) });
    apo.cref.fetch_add(1, Ordering::Relaxed) + 1
}

pub(super) unsafe extern "system" fn na_release(this: *mut c_void) -> u32 {
    // SAFETY: this 指向本对象某视图字段（vtable 契约），base_from_this 回退基址。
    let base = unsafe { base_from_this(this) };
    let apo = as_apo(base);
    let r = apo.cref.fetch_sub(1, Ordering::Release) - 1;
    if r == 0 {
        AGG_DESTROYED.fetch_add(1, Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Acquire);
        let apo = as_apo(base);
        let release_inner = |p: *mut c_void| {
            if !p.is_null() {
                // SAFETY: p 非空（上面刚判空）；create_aggregate 保存的接口指针，
                // COM 布局保证首字段为 vtable。
                let vtbl = unsafe { *(p as *const *const usize) };
                // SAFETY: vtable 槽 2 为该接口的 Release，签名与 RefFn 一致。
                let release: RefFn = unsafe { std::mem::transmute(*vtbl.add(2)) };
                // SAFETY: p 有效且本对象持有其 +1 引用（create_aggregate 中取得），
                // 此处按 COM 规则释放。
                unsafe { release(p) };
            }
        };
        release_inner(apo.i_apo);
        release_inner(apo.i_apo_rt);
        release_inner(apo.i_cfg);
        release_inner(apo.i_ase);
        // SAFETY: base 由 create_aggregate 用 Box::into_raw 交出所有权，且引用计数已
        // 归零（上面 r==0 分支），此处是唯一一次回收，base 此后失效。
        drop(unsafe { Box::from_raw(base) });
    }
    r
}

// ── vtable 转发宏（零成本：仅展开为既有的直接 vtable 调用） ──────
macro_rules! forward_method {
    ($name:ident, $base:expr, $inner:ident, $slot:expr, $ret:ty,
     ($($param:ident: $pty:ty),*), ($($arg:ident),*)) => {
        unsafe extern "system" fn $name(this: *mut c_void $(, $param: $pty)*) -> $ret {
            let base = $base(this);
            // SAFETY: $base(this) 由各 stub 的定位闭包给出有效对象基址；$inner 是
            // create_aggregate 中取得并保持 +1 引用的有效接口指针；COM 布局保证
            // 其首字段为 vtable。
            let vtbl = unsafe { *(base.$inner as *const *const usize) };
            let f: unsafe extern "system" fn(*mut c_void $(, $pty)*) -> $ret;
            // SAFETY: vtable 槽 $slot 为该接口的对应方法，其签名与下面 f 的类型一致
            // （由各 forward_method! 调用点给出的参数表保证）。
            f = unsafe {
                std::mem::transmute::<
                    usize,
                    unsafe extern "system" fn(*mut c_void $(, $pty)*) -> $ret,
                >(*vtbl.add($slot))
            };
            // SAFETY: f 为上述方法指针；base.$inner 与参数由 COM 契约保证有效，
            // 本函数只做零成本转发。
            unsafe { f(base.$inner $(, $arg)*) }
        }
    };
}

// ── IAPO vtable stub（offset 0 = 基址） ─────────────────────────
forward_method!(
    na_reset,
    |this| as_apo(this as *mut NApo),
    i_apo,
    3,
    HRESULT,
    (),
    ()
);
forward_method!(na_get_latency, |this| as_apo(this as *mut NApo), i_apo, 4, HRESULT, (out: *mut i64), (out));
forward_method!(na_get_reg_props, |this| as_apo(this as *mut NApo), i_apo, 5, HRESULT, (out: *mut *mut c_void), (out));
forward_method!(na_initialize, |this| as_apo(this as *mut NApo), i_apo, 6, HRESULT, (cb: u32, data: *const u8), (cb, data));
forward_method!(na_is_input_fmt, |this| as_apo(this as *mut NApo), i_apo, 7, HRESULT, (a: *mut c_void, b: *mut c_void, out: *mut *mut c_void), (a, b, out));
forward_method!(na_is_output_fmt, |this| as_apo(this as *mut NApo), i_apo, 8, HRESULT, (a: *mut c_void, b: *mut c_void, out: *mut *mut c_void), (a, b, out));
forward_method!(na_get_input_channels, |this| as_apo(this as *mut NApo), i_apo, 9, HRESULT, (out: *mut u32), (out));

// ── IAPO_RT vtable stub（offset 8，需回退） ────────────────────
forward_method!(rt_apo_process, |this| as_apo(base_from_iface(this, OFF_RT)), i_apo_rt, 3, (), (nin: u32, pin: *const *const c_void, nout: u32, pout: *mut *mut c_void), (nin, pin, nout, pout));
forward_method!(rt_calc_input, |this| as_apo(base_from_iface(this, OFF_RT)), i_apo_rt, 4, u32, (f: u32), (f));
forward_method!(rt_calc_output, |this| as_apo(base_from_iface(this, OFF_RT)), i_apo_rt, 5, u32, (f: u32), (f));

// ── IAPO_CFG vtable stub（offset 16） ───────────────────────────
forward_method!(cfg_lock, |this| as_apo(base_from_iface(this, OFF_CFG)), i_cfg, 3, HRESULT, (nin: u32, pin: *const *const c_void, nout: u32, pout: *const *const c_void), (nin, pin, nout, pout));
forward_method!(
    cfg_unlock,
    |this| as_apo(base_from_iface(this, OFF_CFG)),
    i_cfg,
    4,
    HRESULT,
    (),
    ()
);

// ── IAPO_ASE vtable stub（offset 24） ───────────────────────────
// IUnknown 槽 0-2 = delegating。

/// 非委托 IUnknown vtable（EAPO INonDelegatingUnknown）：槽 0-2 = na_qi/na_addref/na_release
/// （自维护 + 直接暴露 inner 接口）。CreateInstance 返回此视图，引擎对它的 QI 走 NonDQI。
pub(super) static ND_UNKNOWN_VTBL: IUnknownVtbl = IUnknownVtbl {
    qi: na_qi,
    addref: na_addref,
    release: na_release,
};
pub(super) static IAPO_VTBL: IapoVtbl = IapoVtbl {
    qi: apo_dl_qi,
    addref: apo_dl_addref,
    release: apo_dl_release,
    reset: na_reset,
    get_latency: na_get_latency,
    get_reg_props: na_get_reg_props,
    initialize: na_initialize,
    is_input_fmt: na_is_input_fmt,
    is_output_fmt: na_is_output_fmt,
    get_input_channels: na_get_input_channels,
};

pub(super) static IAPO_RT_VTBL: IapoRtVtbl = IapoRtVtbl {
    qi: rt_dl_qi,
    addref: rt_dl_addref,
    release: rt_dl_release,
    apo_process: rt_apo_process,
    calc_input: rt_calc_input,
    calc_output: rt_calc_output,
};

pub(super) static IAPO_CFG_VTBL: IapoCfgVtbl = IapoCfgVtbl {
    qi: cfg_dl_qi,
    addref: cfg_dl_addref,
    release: cfg_dl_release,
    lock_for_process: cfg_lock,
    unlock_for_process: cfg_unlock,
};

pub(super) static IAPO_ASE_VTBL: IapoAseVtbl = IapoAseVtbl {
    qi: ase_dl_qi,
    addref: ase_dl_addref,
    release: ase_dl_release,
};
