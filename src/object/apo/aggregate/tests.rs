use std::ffi::c_void;

use super::vtable::{OFF_ASE, OFF_CFG, OFF_ND_UNKNOWN, OFF_RT, QiFn, RefFn, base_from_iface};
use super::{create_aggregate, release_aggregate};
use crate::object::vx_reg_props::CLSID_VXAPO_PRE_MIX;
use crate::sys::com::apo_interfaces::{
    IID_IAPO, IID_IAPO_CONFIG, IID_IAPO_RT, IID_IAUDIO_SYSTEM_EFFECTS,
};
use crate::sys::com::prelude::{E_NOINTERFACE, GUID, HRESULT, IUnknown, Interface, S_OK};

#[test]
fn non_aggregated_qi_unknown_succeeds() {
    // obj 现在是「非委托 IUnknown 视图」（base+OFF_ND_UNKNOWN），与 EAPO 一致。
    // SAFETY: 测试创建。pUnkOuter=null 表示非聚合；返回指针随即断言非空，
    // 并在用例末尾用 release_aggregate 释放。
    let obj = unsafe { create_aggregate(std::ptr::null_mut(), CLSID_VXAPO_PRE_MIX) };
    assert!(!obj.is_null());

    // SAFETY: obj 已断言非空，是 create_aggregate 返回的 COM 视图；
    // COM 布局保证首字段为 vtable 指针。
    let vtbl = unsafe { *(obj as *const *const usize) };
    // SAFETY: 该非委托 IUnknown 视图的 vtable 槽 0 为 QueryInterface，
    // 签名与 QiFn 一致。
    let qi: QiFn = unsafe { std::mem::transmute(*vtbl) };
    let mut ppv: *mut c_void = std::ptr::null_mut();
    // SAFETY: qi 与 obj 有效；IUnknown::IID 与 &mut ppv 均为本地存活对象。
    let hr = unsafe { qi(obj, &IUnknown::IID as *const GUID, &mut ppv) };
    assert_eq!(hr.0, 0);
    // QI(IUnknown) 应返回非委托视图自身（base+OFF_ND_UNKNOWN），且等于 obj。
    assert_eq!(ppv as usize, obj as usize);
    // SAFETY: obj 持有 create_aggregate 的 +1 引用（非委托视图），用例结束释放一次。
    unsafe { release_aggregate(obj) };
}

#[test]
fn qi_rt_returns_rt_interface() {
    // SAFETY: pUnkOuter 为空指针表示非聚合创建，返回指针随即断言非空并由本用例释放。
    let obj = unsafe { create_aggregate(std::ptr::null_mut(), CLSID_VXAPO_PRE_MIX) };
    assert!(!obj.is_null());

    // SAFETY: obj 非空且为有效 COM 视图；首字段为 vtable。
    let vtbl = unsafe { *(obj as *const *const usize) };
    // SAFETY: 槽 0 为 QueryInterface，签名与 QiFn 一致。
    let qi: QiFn = unsafe { std::mem::transmute(*vtbl) };
    let rtid = IID_IAPO_RT;
    let mut rt: *mut c_void = std::ptr::null_mut();
    // SAFETY: qi/obj 有效；rtid 与 &mut rt 为本地存活对象。
    let hr = unsafe { qi(obj, &rtid, &mut rt) };
    assert_eq!(hr.0, 0);
    assert!(!rt.is_null());
    // RT 接口指针应等于 NApo + OFF_RT（多接口偏移）；obj = base+OFF_ND_UNKNOWN。
    let base = base_from_iface(obj, OFF_ND_UNKNOWN);
    assert_eq!((rt as usize) - (base as usize), OFF_RT);
    // SAFETY: obj 的 +1 引用由本用例释放。
    unsafe { release_aggregate(obj) };
}

#[test]
fn qi_cfg_returns_cfg_interface() {
    // SAFETY: pUnkOuter 为空指针表示非聚合创建，返回指针随即断言非空并由本用例释放。
    let obj = unsafe { create_aggregate(std::ptr::null_mut(), CLSID_VXAPO_PRE_MIX) };
    assert!(!obj.is_null());

    // SAFETY: obj 非空且为有效 COM 视图；首字段为 vtable。
    let vtbl = unsafe { *(obj as *const *const usize) };
    // SAFETY: 槽 0 为 QueryInterface，签名与 QiFn 一致。
    let qi: QiFn = unsafe { std::mem::transmute(*vtbl) };
    let cfgid = IID_IAPO_CONFIG;
    let mut cfg: *mut c_void = std::ptr::null_mut();
    // SAFETY: qi/obj 有效；cfgid 与 &mut cfg 为本地存活对象。
    let hr = unsafe { qi(obj, &cfgid, &mut cfg) };
    assert_eq!(hr.0, 0);
    assert!(!cfg.is_null());
    let base = base_from_iface(obj, OFF_ND_UNKNOWN);
    assert_eq!((cfg as usize) - (base as usize), OFF_CFG);
    // SAFETY: obj 的 +1 引用由本用例释放。
    unsafe { release_aggregate(obj) };
}

#[test]
fn qi_ase_returns_ase_interface() {
    // SAFETY: pUnkOuter 为空指针表示非聚合创建，返回指针随即断言非空并由本用例释放。
    let obj = unsafe { create_aggregate(std::ptr::null_mut(), CLSID_VXAPO_PRE_MIX) };
    assert!(!obj.is_null());

    // SAFETY: obj 非空且为有效 COM 视图；首字段为 vtable。
    let vtbl = unsafe { *(obj as *const *const usize) };
    // SAFETY: 槽 0 为 QueryInterface，签名与 QiFn 一致。
    let qi: QiFn = unsafe { std::mem::transmute(*vtbl) };
    let aseid = IID_IAUDIO_SYSTEM_EFFECTS;
    let mut ase: *mut c_void = std::ptr::null_mut();
    // SAFETY: qi/obj 有效；aseid 与 &mut ase 为本地存活对象。
    let hr = unsafe { qi(obj, &aseid, &mut ase) };
    assert_eq!(hr.0, 0);
    assert!(!ase.is_null());
    let base = base_from_iface(obj, OFF_ND_UNKNOWN);
    assert_eq!((ase as usize) - (base as usize), OFF_ASE);
    // SAFETY: obj 的 +1 引用由本用例释放。
    unsafe { release_aggregate(obj) };
}

#[test]
fn nondelegating_addref_release_handles_offset_view() {
    // SAFETY: pUnkOuter 为空指针表示非聚合创建，返回指针随即断言非空并由本用例释放。
    let obj = unsafe { create_aggregate(std::ptr::null_mut(), CLSID_VXAPO_PRE_MIX) };
    assert!(!obj.is_null());

    // SAFETY: obj 非空且为有效 COM 视图；首字段为 vtable。
    let vtbl = unsafe { *(obj as *const *const usize) };
    // SAFETY: 槽 1 为 AddRef，签名与 RefFn 一致。
    let addref: RefFn = unsafe { std::mem::transmute(*vtbl.add(1)) };
    // SAFETY: 槽 2 为 Release，签名与 RefFn 一致。
    let release: RefFn = unsafe { std::mem::transmute(*vtbl.add(2)) };

    // obj 是非委托 IUnknown 视图（base+OFF_ND_UNKNOWN）；AddRef/Release 必须
    // 先回退到 NApo 基址再改 cref，否则会在错误偏移上读写。
    // SAFETY: addref 为上述槽位函数，obj 有效（实现会经 base_from_this 回退基址
    // 再改 cref，不会在错误偏移上读写）。
    assert_eq!(unsafe { addref(obj) }, 2);
    // SAFETY: release 为 vtable 槽 2 的函数指针，obj 为 create_aggregate 返回的有效指针。
    assert_eq!(unsafe { release(obj) }, 1);

    // SAFETY: 用例结束释放 create_aggregate 的 +1 引用。
    unsafe { release_aggregate(obj) };
}

#[test]
fn aggregated_qi_adds_outer_ref() {
    use std::sync::atomic::{AtomicU32, Ordering};

    #[repr(C)]
    struct Outer {
        vtbl: *const OuterVtbl,
        refs: AtomicU32,
        inner: *mut c_void,
    }
    #[repr(C)]
    struct OuterVtbl {
        qi: QiFn,
        addref: RefFn,
        release: RefFn,
    }

    unsafe extern "system" fn outer_qi(
        this: *mut c_void,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> HRESULT {
        // SAFETY: this 指向用例栈上存活的 Outer（COM this 契约）。
        let outer = unsafe { &mut *(this as *mut Outer) };
        // SAFETY: 本函数是测试用 outer 的 QueryInterface；COM 契约保证 riid 有效
        // （用例传入 &IUnknown::IID），只读一次。
        let iid = unsafe { *riid };
        if iid == IUnknown::IID {
            // SAFETY: ppv 由用例传入（&mut unk），this 指向栈上存活的 Outer。
            unsafe { *ppv = this };
            // SAFETY: this 指向栈上存活的 Outer（见上），AddRef 只增计数。
            unsafe { outer_addref(this) };
            S_OK
        } else if outer.inner.is_null() {
            E_NOINTERFACE
        } else {
            // SAFETY: outer.inner 在上方分支已排除 null，是本用例赋值的有效 COM 视图；
            // 首字段为 vtable。
            let vtbl = unsafe { *(outer.inner as *const *const usize) };
            // SAFETY: 槽 0 为 QueryInterface，签名与 QiFn 一致。
            let qi: QiFn = unsafe { std::mem::transmute(*vtbl) };
            // SAFETY: outer.inner 有效；riid/ppv 由 COM 契约保证有效。
            unsafe { qi(outer.inner, riid, ppv) }
        }
    }

    unsafe extern "system" fn outer_addref(this: *mut c_void) -> u32 {
        // SAFETY: this 指向用例栈上存活的 Outer（COM this 契约），只读字段。
        let outer = unsafe { &*(this as *mut Outer) };
        outer.refs.fetch_add(1, Ordering::SeqCst) + 1
    }

    unsafe extern "system" fn outer_release(this: *mut c_void) -> u32 {
        // SAFETY: this 指向用例栈上存活的 Outer（COM this 契约），只读字段。
        let outer = unsafe { &*(this as *mut Outer) };
        outer.refs.fetch_sub(1, Ordering::SeqCst) - 1
    }

    static OUTER_VTBL: OuterVtbl = OuterVtbl {
        qi: outer_qi,
        addref: outer_addref,
        release: outer_release,
    };

    let mut outer = Outer {
        vtbl: &OUTER_VTBL,
        refs: AtomicU32::new(1),
        inner: std::ptr::null_mut(),
    };
    let outer_ptr = (&mut outer as *mut Outer) as *mut c_void;

    // 模拟 CoCreateInstance(pUnkOuter)：inner 返回非委托 IUnknown 视图。
    // SAFETY: outer_ptr 指向本用例栈上存活、已按 COM 布局（#[repr(C)]）初始化的
    // Outer；pUnkOuter 非空即聚合创建。
    let obj = unsafe { create_aggregate(outer_ptr, CLSID_VXAPO_PRE_MIX) };
    assert!(!obj.is_null());
    outer.inner = obj;

    let before = outer.refs.load(Ordering::SeqCst);
    // SAFETY: obj 已断言非空，是聚合创建的返回视图；首字段为 vtable。
    let nd_vtbl = unsafe { *(obj as *const *const usize) };
    // SAFETY: 非委托 IUnknown 视图的槽 0 为 QueryInterface，签名与 QiFn 一致。
    let nd_qi: QiFn = unsafe { std::mem::transmute(*nd_vtbl) };

    // 引擎对返回的 inner 调 QI(IAPO)：NonDQI 返回 IAPO 视图，AddRef 应委托 outer。
    let iapoid = IID_IAPO;
    let mut iao: *mut c_void = std::ptr::null_mut();
    // SAFETY: nd_qi 有效；obj 有效；iapoid 与 &mut iao 为本地存活对象。
    let hr = unsafe { nd_qi(obj, &iapoid, &mut iao) };
    assert_eq!(hr.0, 0);
    assert!(!iao.is_null());
    assert_eq!(outer.refs.load(Ordering::SeqCst), before + 1);

    // 身份检查：IAPO->QI(IUnknown) 必须返回 outer（聚合身份）。
    // SAFETY: iao 已断言非空，是该视图的有效 COM 指针；首字段为 vtable。
    let iao_vtbl = unsafe { *(iao as *const *const usize) };
    // SAFETY: 槽 0 为 QueryInterface，签名与 QiFn 一致。
    let iao_qi: QiFn = unsafe { std::mem::transmute(*iao_vtbl) };
    let mut unk: *mut c_void = std::ptr::null_mut();
    // SAFETY: iao_qi 与 iao 有效；IUnknown::IID 与 &mut unk 为本地存活对象。
    let hr2 = unsafe { iao_qi(iao, &IUnknown::IID as *const GUID, &mut unk) };
    assert_eq!(hr2.0, 0);
    assert_eq!(unk as usize, outer_ptr as usize);
    // QI(IUnknown) 的返回值也要 Release，否则 outer 计数会多 1。
    // SAFETY: unk 是上一步 QI 成功返回的 outer 视图（已断言等于 outer_ptr），
    // 持有一个引用；其首字段为 vtable。
    let unk_vtbl = unsafe { *(unk as *const *const usize) };
    // SAFETY: 槽 2 为 Release，签名与 RefFn 一致。
    let unk_release: RefFn = unsafe { std::mem::transmute(*unk_vtbl.add(2)) };
    // SAFETY: unk_release 为上述 Release，unk 持有 +1 引用，此处释放。
    unsafe { unk_release(unk) };

    // 释放 IAPO 视图：委托 outer->Release，计数回到 QI 前。
    // SAFETY: iao_vtbl 有效（iao 非空）；槽 2 为 Release，签名与 RefFn 一致。
    let iao_release: RefFn = unsafe { std::mem::transmute(*iao_vtbl.add(2)) };
    // SAFETY: iao_release 为上述 Release，iao 持有 +1 引用（QI 成功后 AddRef 委托
    // outer），此处释放使其回到 QI 前的计数。
    unsafe { iao_release(iao) };
    assert_eq!(outer.refs.load(Ordering::SeqCst), before);

    // SAFETY: 用例结束释放 create_aggregate 的 +1 引用（对象此时引用计数归零，
    // 由 na_release 内部回收）。
    unsafe { release_aggregate(obj) };
}
