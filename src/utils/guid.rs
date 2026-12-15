//! utils/guid.rs — GUID 纯解析工具（无 I/O、无业务逻辑）
//!
//! 职责：提供 16 字节小端原始数据 → GUID、标准字符串 `{XXXXXXXX-...}` → GUID
//! 的纯函数转换。GUID → 字符串格式化仍由 `sys/com/prelude::guid_to_string`
//! （StringFromGUID2 安全收窄）负责，本模块只做反向解析。

use windows::core::GUID;

/// 16 字节小端（data1/data2/data3）+ data4 原始 → GUID。
pub fn guid_from_bytes(bytes: &[u8]) -> Option<GUID> {
    if bytes.len() < 16 {
        return None;
    }
    Some(GUID {
        data1: u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        data2: u16::from_le_bytes([bytes[4], bytes[5]]),
        data3: u16::from_le_bytes([bytes[6], bytes[7]]),
        data4: [
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
        ],
    })
}

/// GUID 是否为全零（Windows「无 APO」占位）。
pub fn is_zero_guid(g: &GUID) -> bool {
    *g == GUID::zeroed()
}

/// 解析 `{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}` 格式 GUID 字符串。
pub fn parse_guid_string(s: &str) -> Option<GUID> {
    let s = s.trim();
    if !s.starts_with('{') || !s.ends_with('}') {
        return None;
    }
    let inner = &s[1..s.len() - 1];
    // xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx = 8-4-4-4-12
    let parts: Vec<&str> = inner.split('-').collect();
    if parts.len() != 5 {
        return None;
    }
    let data1 = u32::from_str_radix(parts[0], 16).ok()?;
    let data2 = u16::from_str_radix(parts[1], 16).ok()?;
    let data3 = u16::from_str_radix(parts[2], 16).ok()?;
    if parts[3].len() != 4 || parts[4].len() != 12 {
        return None;
    }
    // data4 共 16 个 hex 字符 = 8 字节：parts[3](4 字符) + parts[4](12 字符)。
    // 每 2 个 hex 字符 = 1 字节，写入 data4[i + 4]
    // （data4 仅 [u8; 8]）。EAPO REG_SZ 真实 GUID 解析会触发 panic，此处已修正。
    let hex4 = format!("{}{}", parts[3], parts[4]);
    let hex = hex4.as_bytes();
    let mut data4 = [0u8; 8];
    for (i, b) in data4.iter_mut().enumerate() {
        *b = (hex_val(hex[i * 2])? << 4) | hex_val(hex[i * 2 + 1])?;
    }
    Some(GUID {
        data1,
        data2,
        data3,
        data4,
    })
}

/// 解析快照基线中的 GUID 文本。
///
/// 接受 windows-core `Debug` 形态（无花括号，如 `EACD2258-FCAC-4FF4-B36D-419E924A6D79`）
/// 与 [`guid_to_string`] 输出形态（带一对花括号），十六进制大小写不敏感。
/// 两段花括号、缺失或多余花括号、段长不符、非十六进制字符均返回 `None`。
pub fn parse_snapshot_guid(text: &str) -> Option<GUID> {
    let inner = if let Some(stripped) = text.strip_prefix('{') {
        stripped.strip_suffix('}')?
    } else {
        text
    };
    if inner.contains(['{', '}']) {
        return None;
    }
    let parts: Vec<&str> = inner.split('-').collect();
    if parts.len() != 5 {
        return None;
    }
    let widths = [8usize, 4, 4, 4, 12];
    if parts
        .iter()
        .zip(widths)
        .any(|(part, width)| part.len() != width || !part.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return None;
    }
    parse_guid_string(&format!("{{{inner}}}"))
}

/// 单个 ASCII hex 字符 → 数值（0-15）。
fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guid_from_bytes_roundtrip() {
        let guid = GUID::from_values(
            0x1234_5678,
            0x9ABC,
            0xDEF0,
            [0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF],
        );
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&guid.data1.to_le_bytes());
        bytes.extend_from_slice(&guid.data2.to_le_bytes());
        bytes.extend_from_slice(&guid.data3.to_le_bytes());
        bytes.extend_from_slice(&guid.data4);
        assert_eq!(guid_from_bytes(&bytes), Some(guid));
    }

    #[test]
    fn guid_from_bytes_zeroed() {
        let parsed = guid_from_bytes(&[0u8; 16]).unwrap();
        assert_eq!(parsed, GUID::zeroed());
    }

    #[test]
    fn guid_from_bytes_max() {
        let bytes = [0xFFu8; 16];
        let parsed = guid_from_bytes(&bytes).unwrap();
        assert_eq!(parsed.data1, u32::MAX);
        assert_eq!(parsed.data2, u16::MAX);
        assert_eq!(parsed.data3, u16::MAX);
        assert_eq!(parsed.data4, [0xFF; 8]);
    }

    #[test]
    fn guid_from_bytes_too_short() {
        assert!(guid_from_bytes(&[0u8; 15]).is_none());
    }

    #[test]
    fn parse_guid_string_valid() {
        let s = "{12345678-9ABC-DEF0-0123-456789ABCDEF}";
        let guid = parse_guid_string(s).unwrap();
        assert_eq!(guid.data1, 0x1234_5678);
        assert_eq!(guid.data2, 0x9ABC);
        assert_eq!(guid.data3, 0xDEF0);
        assert_eq!(guid.data4, [0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF]);
    }

    #[test]
    fn parse_guid_string_rejects_malformed() {
        assert!(parse_guid_string("12345678-9ABC-DEF0-0123-456789ABCDEF").is_none());
        assert!(parse_guid_string("{12345678-9ABC-DEF0-0123-456789ABCDE}").is_none());
        assert!(parse_guid_string("{}").is_none());
    }

    #[test]
    fn parse_guid_string_rejects_invalid_charset() {
        // 各段长度合法但含非 hex 字符 → None（不 panic）。
        assert!(parse_guid_string("{GGGGGGGG-9ABC-DEF0-0123-456789ABCDEF}").is_none());
        assert!(parse_guid_string("{12345678-9ABC-DEF0-0123-456789ABCDEZ}").is_none());
        assert!(parse_guid_string("{12345678-9ABC-DEF0-0123-45_789ABCDEF}").is_none());
    }

    const SNAPSHOT_DEBUG: &str = "EACD2258-FCAC-4FF4-B36D-419E924A6D79";
    const SNAPSHOT_BRACED: &str = "{EACD2258-FCAC-4FF4-B36D-419E924A6D79}";

    #[test]
    fn parse_snapshot_guid_accepts_debug_and_braced_forms() {
        let debug = parse_snapshot_guid(SNAPSHOT_DEBUG).expect("Debug 形态应可解析");
        let braced = parse_snapshot_guid(SNAPSHOT_BRACED).expect("花括号形态应可解析");
        assert_eq!(debug, braced);
        assert_eq!(debug, parse_guid_string(SNAPSHOT_BRACED).unwrap());
        assert_eq!(debug.data1, 0xEACD_2258);
        assert_eq!(
            debug.data4,
            [0xB3, 0x6D, 0x41, 0x9E, 0x92, 0x4A, 0x6D, 0x79]
        );
    }

    #[test]
    fn parse_snapshot_guid_is_case_insensitive() {
        let upper = parse_snapshot_guid(SNAPSHOT_DEBUG).unwrap();
        let lower = parse_snapshot_guid(&SNAPSHOT_DEBUG.to_ascii_lowercase()).unwrap();
        let mixed = parse_snapshot_guid("{eacD2258-fcac-4FF4-b36d-419e924a6D79}").unwrap();
        assert_eq!(upper, lower);
        assert_eq!(upper, mixed);
        assert_eq!(
            crate::sys::com::prelude::guid_to_string(&upper),
            SNAPSHOT_BRACED
        );
    }

    #[test]
    fn parse_snapshot_guid_rejects_other_formats() {
        let rejected = [
            "",
            "(NoKey)",
            "(NoValue)",
            "EACD2258-FCAC-4FF4-B36D-419E924A6D7",
            "EACD2258-FCAC-4FF4-B36D-419E924A6D790",
            "EACD2258FCAC4FF4B36D419E924A6D79",
            "{{EACD2258-FCAC-4FF4-B36D-419E924A6D79}}",
            "{EACD2258-FCAC-4FF4-B36D-419E924A6D79",
            "EACD2258-FCAC-4FF4-B36D-419E924A6D79}",
            "{EACD2258-FCAC-4FF4-B36D-419E924A6D79} ",
            " EACD2258-FCAC-4FF4-B36D-419E924A6D79",
            "EACD2258-FCAC-4FF4-B36D-419E924A6D7G",
            "EACD2258-FCAC-4FF4-B36D-419E924A6D7_",
            "EACD2258-FCAC-4FF4-B36D_419E924A6D79",
            "EACD2258-FCAC-4FF4-8B36D-419E924A6D79",
            "EACD2258-FCAC-4FF4-B36D-419E924A-6D79",
        ];
        for text in rejected {
            assert!(
                parse_snapshot_guid(text).is_none(),
                "快照 GUID 解析应拒绝：{text:?}"
            );
        }
    }
}
