//! 读取 Antigravity 的 `jetbox_summaries_proto.pb` 所需的最小 protobuf 支持。
//!
//! 这个文件由若干条顶层记录组成，每条记录都是 1 号字段（长度前缀），
//! 记录里的第一个子字段是会话 ID 字符串。

/// 读出一个 varint，返回 (值, 下一个位置)。
fn varint(data: &[u8], mut i: usize) -> Option<(u64, usize)> {
    let mut value = 0u64;
    let mut shift = 0;
    loop {
        let byte = *data.get(i)?;
        i += 1;
        if shift > 63 || (shift == 63 && byte > 0x01) {
            return None;
        }
        value |= u64::from(byte & 0x7F) << shift;
        shift += 7;
        if byte & 0x80 == 0 {
            return Some((value, i));
        }
    }
}

/// 把文件拆成顶层记录，返回 (记录的原始字节, 首个子字段)。
///
/// 文件不能被完整解析、或结构不是预期的那样时返回 `None`，调用方不处理该文件。
pub fn records(data: &[u8]) -> Option<Vec<(Vec<u8>, String)>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < data.len() {
        let start = i;
        let (tag, next) = varint(data, i)?;
        if tag != 0x0A {
            return None;
        }
        let (length, next) = varint(data, next)?;
        let end = next.checked_add(usize::try_from(length).ok()?)?;
        let body = data.get(next..end)?;
        let (sub_tag, j) = varint(body, 0)?;
        let (sub_len, j) = varint(body, j)?;
        let id_end = j.checked_add(usize::try_from(sub_len).ok()?)?;
        let id = body.get(j..id_end)?;
        if sub_tag != 0x0A {
            return None;
        }
        let id = std::str::from_utf8(id).ok()?.to_owned();
        out.push((data[start..end].to_vec(), id));
        i = end;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一条记录：1 号字段里再放一个字符串字段。
    fn record(id: &str) -> Vec<u8> {
        let mut body = vec![0x0A, id.len() as u8];
        body.extend_from_slice(id.as_bytes());
        let mut out = vec![0x0A, body.len() as u8];
        out.extend_from_slice(&body);
        out
    }

    #[test]
    fn splits_records_and_keeps_their_bytes() {
        let mut data = record("aaaa");
        data.extend_from_slice(&record("bbbb"));
        let parsed = records(&data).unwrap();
        assert_eq!(parsed.iter().map(|(_, id)| id.as_str()).collect::<Vec<_>>(), ["aaaa", "bbbb"]);
        assert_eq!(parsed[0].0, record("aaaa"));
        assert_eq!(records(&[]).unwrap().len(), 0);
    }

    #[test]
    fn rejects_unexpected_structure() {
        assert!(records(&[0x12, 0x01, 0x00]).is_none());
        assert!(records(&[0x0A, 0x05, 0x0A]).is_none());
        // 第 10 个字节超过 1，会溢出 u64。
        let overflow = [0x0A, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x02];
        assert!(records(&overflow).is_none());
        // 会话 ID 包含非法 UTF-8。
        assert!(records(&[0x0A, 0x04, 0x0A, 0x02, 0xFF, 0xFE]).is_none());
    }
}
