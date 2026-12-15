//! install/device/sysfx 注册表常量与变更/备份类型。

// ── DeviceClasses 路径与 KS 分类 GUID ──────────────────────────────────────

pub(super) const DEVICE_CLASSES_ROOT: &str = r"SYSTEM\CurrentControlSet\Control\DeviceClasses";
/// KSCATEGORY_RENDER（65E8773E-...）。
pub(super) const KS_RENDER_CLASS: &str = "{65E8773E-8F56-11D0-A3B9-00A0C9223196}";
/// KSCATEGORY_AUDIO（6994AD04-...）。
pub(super) const KS_AUDIO_CLASS: &str = "{6994AD04-93EF-11D0-A3CC-00A0C9223196}";

// ── CAPX 模板（MSFX\N）值名（audioenginebaseapo.h 实证）────────────────────

/// `PKEY_FX_Association`（`,0`）：节点类型 GUID，用于把端点映射到 `MSFX\N`。
pub(super) const PKEY_FX_ASSOCIATION: &str = "{D04E05A6-594B-4FB6-A80D-01AF5EED7D1D},0";
/// 模板键的 `PKEY_FX_StreamEffectClsid`（`,5`）：StreamEffect APO。
pub const PKEY_FX_STREAM_EFFECT_CLSID: &str = "{D04E05A6-594B-4FB6-A80D-01AF5EED7D1D},5";
/// 模板键的 `PKEY_FX_ModeEffectClsid`（`,6`）：ModeEffect APO。
pub const PKEY_FX_MODE_EFFECT_CLSID: &str = "{D04E05A6-594B-4FB6-A80D-01AF5EED7D1D},6";

// ── 端点 FxProperties 槽位值名（与模板值名字符串相同，语义是端点槽位）────────
//
// FxProperties 的 SFX（`,5`）与 MFX（`,6`）槽位与 MSFX 模板的 StreamEffect/ModeEffect
// 同名但属于不同键。模板变更只写 `MSFX\N` 键；端点槽位由安装/卸载流程按 ApoSlot 管理，
// CAPX 接管只在端点 MFX 槽位值为微软 CAPX MFX 时清理它。

/// 端点 FxProperties 的 SFX 槽位值名（`,5`）。
pub const FX_SLOT_SFX_VALUE_NAME: &str = "{D04E05A6-594B-4FB6-A80D-01AF5EED7D1D},5";
/// 端点 FxProperties 的 MFX 槽位值名（`,6`）。
pub const FX_SLOT_MFX_VALUE_NAME: &str = "{D04E05A6-594B-4FB6-A80D-01AF5EED7D1D},6";
/// 微软 WMALFXGFX APO 的设置上下文子键。
pub(super) const WMALFX_CONTEXT: &str = "{B13412EE-07AF-4C57-B08B-E327F8DB085B}";

// ── 微软 CAPX APO CLSID（wdmaudio.inf FXCapX.AddReg 实证）──────────────────

/// WM LFX APO（StreamEffect）。
pub(super) const MS_CAPX_STREAM_CLSID: &str = "{C9453E73-8C5C-4463-9984-AF8BAB2F5447}";
/// WM GFX APO（ModeEffect）。
pub(super) const MS_CAPX_MODE_CLSID: &str = "{13AB3EBD-137E-4903-9D89-60BE8277FD17}";

// ── 端点 Properties 值名（Windows 11 实证）─────────────────────────────────

/// `PKEY_DeviceInstanceId`。
pub(super) const PKEY_DEVICE_INSTANCE_ID: &str = "{B3F8FA53-0004-438E-9003-51A46E139BFC},2";
/// `PKEY_AudioEndpoint_JackSubType`（`,8`）＝端点 KS 节点类型 GUID，
/// 与 `MSFX\N` 的 `PKEY_FX_Association`（`,0`）对应。
pub(super) const PKEY_AUDIO_ENDPOINT_ASSOCIATION: &str = "{1DA5D803-D492-4EDD-8C23-E0C0FFEE7F0E},8";

/// VxAPO 安装信息区中保存的 MSFX 原始值（REG_MULTI_SZ）。
pub const SYSFX_BACKUP_VALUE: &str = "SysFxBackups";

// ── 变更描述 ───────────────────────────────────────────────────────────────

/// 对某个注册表值的一次接管/恢复变更。
///
/// - `original`：变更前的 REG_SZ 值（None 表示该值当时不存在）。
/// - `target`：变更后的值（None 表示删除该值）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SysFxChange {
    pub key_path: String,
    pub value_name: String,
    pub original: Option<String>,
    pub target: Option<String>,
}

/// 单个注册表值的原始值备份（供卸载恢复）。
///
/// 覆盖两类键：`MSFX\N` 模板键（`PKEY_FX_StreamEffectClsid` / `PKEY_FX_ModeEffectClsid`）
/// 与端点 `FxProperties` 上的 MFX 槽位值。`original` 为 None 表示该值当时不存在。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SysFxBackup {
    pub key_path: String,
    pub value_name: String,
    pub original: Option<String>,
}
