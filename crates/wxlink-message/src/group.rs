use super::contact::clean_name_part;
use std::collections::HashMap;
/// 从 `chat_room.ext_buffer`（hex 文本）解析群成员专属群昵称映射：`wxid -> 群昵称`。
pub fn parse_room_ext_buffer_hex(hex_str: &str) -> HashMap<String, String> {
    let trimmed = hex_str.trim();
    if trimmed.is_empty() {
        return HashMap::new();
    }
    let Some(bytes) = crate::parse::decode_hex(trimmed) else {
        return HashMap::new();
    };
    parse_room_ext_buffer_nicks(&bytes)
}

/// 从 `chat_room.ext_buffer` 原始 protobuf 字节流解析群成员专属群昵称映射：`wxid -> 群昵称`。
///
/// 实测微信 4.x `chat_room.ext_buffer` 顶层反复出现 `field 1`（wire type 2）：
/// - 内层 `field 1` (string): 成员 `username` (`wxid_...`)
/// - 内层 `field 2` (string): 成员在该群内设置的群昵称（未设置时省略）
pub fn parse_room_ext_buffer_nicks(blob: &[u8]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut i = 0usize;
    while let Some((fn_num, wt, next_i)) = read_pb_tag(blob, i) {
        i = next_i;
        if fn_num == 1 && wt == 2 {
            let Some((entry, adv)) = read_pb_bytes(blob, i) else {
                break;
            };
            i = adv;
            let mut j = 0usize;
            let mut username: Option<&str> = None;
            let mut group_nick: Option<&str> = None;
            while let Some((sfn, swt, next_j)) = read_pb_tag(entry, j) {
                j = next_j;
                if swt == 2 {
                    let Some((sbytes, adv_j)) = read_pb_bytes(entry, j) else {
                        break;
                    };
                    j = adv_j;
                    if let Ok(s) = std::str::from_utf8(sbytes) {
                        match sfn {
                            1 => username = Some(s),
                            2 => group_nick = Some(s),
                            _ => {}
                        }
                    }
                } else {
                    let Some(adv_j) = skip_pb_value(entry, j, swt) else {
                        break;
                    };
                    j = adv_j;
                }
            }
            if let (Some(u), Some(gn)) = (username, group_nick) {
                let u = u.trim();
                let gn = clean_name_part(gn);
                if !u.is_empty() && !gn.is_empty() {
                    out.insert(u.to_string(), gn.to_string());
                }
            }
        } else {
            let Some(adv) = skip_pb_value(blob, i, wt) else {
                break;
            };
            i = adv;
        }
    }
    out
}

fn read_pb_varint(b: &[u8], mut i: usize) -> Option<(u64, usize)> {
    let mut val = 0u64;
    let mut shift = 0u32;
    while i < b.len() && shift < 64 {
        let byte = b[i];
        i += 1;
        val |= ((byte & 0x7f) as u64) << shift;
        if byte & 0x80 == 0 {
            return Some((val, i));
        }
        shift += 7;
    }
    None
}

fn read_pb_tag(b: &[u8], i: usize) -> Option<(u32, u8, usize)> {
    if i >= b.len() {
        return None;
    }
    let (tag, next) = read_pb_varint(b, i)?;
    Some(((tag >> 3) as u32, (tag & 0x07) as u8, next))
}

fn read_pb_bytes(b: &[u8], i: usize) -> Option<(&[u8], usize)> {
    let (len, start) = read_pb_varint(b, i)?;
    let len = usize::try_from(len).ok()?;
    let end = start.checked_add(len)?;
    if end > b.len() {
        return None;
    }
    Some((&b[start..end], end))
}

fn skip_pb_value(b: &[u8], i: usize, wt: u8) -> Option<usize> {
    match wt {
        0 => read_pb_varint(b, i).map(|(_, next)| next),
        1 => i.checked_add(8).filter(|&end| end <= b.len()),
        2 => read_pb_bytes(b, i).map(|(_, next)| next),
        5 => i.checked_add(4).filter(|&end| end <= b.len()),
        _ => None,
    }
}

/// 从 `chat_room.ext_buffer` 原始 protobuf 字节流解析**群管理员** wxid 列表（不含群主）。
///
/// 微信 4.x 实测布局（100 个群统计验证：有 field 5 的群人数严格分布在 1/2/3 人，
/// 与微信「最多 3 位群管理员」一致，且均不等于 `chat_room.owner`）：
/// - 顶层 `field 1`（wire type 2）：成员条目子消息（field 1=wxid, field 2=群昵称, field 3=标志位掩码, field 4=邀请人）
/// - 顶层 `field 5`（wire type 2）：**群管理员 `username` 字符串**（`repeated string`，不含群主）
pub fn parse_room_admin_wxids(blob: &[u8]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut i = 0usize;
    while let Some((fn_num, wt, next_i)) = read_pb_tag(blob, i) {
        i = next_i;
        if fn_num == 5 && wt == 2 {
            let Some((sbytes, adv)) = read_pb_bytes(blob, i) else {
                break;
            };
            i = adv;
            if let Ok(s) = std::str::from_utf8(sbytes) {
                let s = s.trim();
                if !s.is_empty() && s.len() <= 64 && !out.iter().any(|x| x == s) {
                    out.push(s.to_string());
                }
            }
        } else {
            let Some(adv) = skip_pb_value(blob, i, wt) else {
                break;
            };
            i = adv;
        }
    }
    out
}

/// `parse_room_admin_wxids` 的 hex 文本入口（SQL `hex(ext_buffer)` 结果）。
pub fn parse_room_admin_wxids_hex(hex_str: &str) -> Vec<String> {
    let trimmed = hex_str.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let Some(bytes) = crate::parse::decode_hex(trimmed) else {
        return Vec::new();
    };
    parse_room_admin_wxids(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pb_varint(mut v: u64, out: &mut Vec<u8>) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(b);
                break;
            }
            out.push(b | 0x80);
        }
    }

    fn pb_len_field(field: u32, bytes: &[u8], out: &mut Vec<u8>) {
        pb_varint(((field as u64) << 3) | 2, out);
        pb_varint(bytes.len() as u64, out);
        out.extend_from_slice(bytes);
    }

    #[test]
    fn admin_field5_parsed_distinct_from_members_and_inviters() {
        let mut blob = Vec::new();
        // 顶层 field 3/4 varint 干扰
        pb_varint(3u64 << 3, &mut blob);
        pb_varint(700000076, &mut blob);
        // 成员子消息 field 1：内含 wxid 与邀请人 wxid，绝不能被误认成管理员
        let mut member1 = Vec::new();
        pb_len_field(1, b"wxid_member1", &mut member1);
        pb_len_field(2, "群昵称甲".as_bytes(), &mut member1);
        pb_varint(3u64 << 3, &mut member1);
        pb_varint(17, &mut member1);
        pb_len_field(4, b"wxid_owner", &mut member1);
        pb_len_field(1, &member1, &mut blob);
        pb_len_field(5, b"wxid_admin_a", &mut blob);
        pb_len_field(5, b"wxid_admin_b", &mut blob);
        pb_len_field(5, b"wxid_admin_a", &mut blob); // 去重
        pb_len_field(5, b"", &mut blob); // 空串忽略

        let admins = parse_room_admin_wxids(&blob);
        assert_eq!(admins, vec!["wxid_admin_a", "wxid_admin_b"]);

        let hex: String = blob.iter().map(|x| format!("{x:02x}")).collect();
        assert_eq!(parse_room_admin_wxids_hex(&hex), admins);
        assert!(parse_room_admin_wxids_hex("zz-not-hex").is_empty());
    }

    #[test]
    fn admin_parser_never_panics_on_truncated_or_garbage_bytes() {
        for len in 0..64usize {
            let v: Vec<u8> = (0..len).map(|i| ((i * 37 + 11) & 0xff) as u8).collect();
            for cut in 0..=v.len() {
                let _ = parse_room_admin_wxids(&v[..cut]);
            }
        }
        let _ = parse_room_admin_wxids(&[0xff, 0xff, 0xff, 0x0a, 0x05, b'a']);
        assert!(parse_room_admin_wxids(&[0x2a, 0x20, b'x']).is_empty());
    }
}
