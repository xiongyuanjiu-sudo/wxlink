//! 逐行读取 WxLink CSV；保留旧文件原始字节，避免重新编码历史消息。
use super::{push_csv_row, snapshot, ExportRecord};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;

pub(super) const HEADER: &str = "\u{FEFF}time,create_time,sender,sender_wxid,is_self,kind,text,quote,media_path,media_status,shard,local_id\n";

pub fn csv_max_time(path: &Path) -> Result<i64, String> {
    scan(path, |_, _| {})
}

/// CSV 没有 sort_seq，只有分片和本地 ID 均可用时才能跨批次比较。
pub fn append_unique_csv(path: &Path, mut records: Vec<ExportRecord>) -> Result<usize, String> {
    let mut pending: HashMap<String, HashSet<String>> = HashMap::new();
    let mut incomplete = HashSet::new();
    let identified = |r: &ExportRecord| !r.shard.is_empty() && !r.local_id.is_empty();
    // 只保留本批候选键；历史记录数通常远大于本批新增数。
    records.retain(|r| {
        if identified(r) {
            pending
                .entry(r.shard.clone())
                .or_default()
                .insert(r.local_id.clone())
        } else {
            incomplete.insert(r.dedup_key())
        }
    });
    scan(path, |shard, id| {
        if let Some(ids) = pending.get_mut(shard) {
            ids.remove(id);
        }
    })?;
    records.retain(|r| !identified(r) || pending[&r.shard].contains(&r.local_id));
    append_csv_rows(path, &records)?;
    Ok(records.len())
}

pub fn read_csv_watermark(path: &Path) -> Result<(i64, HashSet<String>), String> {
    let mut seen = HashSet::new();
    let max = scan(path, |shard, id| {
        if !shard.is_empty() && !id.is_empty() {
            seen.insert(format!("{shard}:{id}"));
        }
    })?;
    Ok((max, seen))
}

fn scan(path: &Path, mut visit: impl FnMut(&str, &str)) -> Result<i64, String> {
    let error = |e| format!("读取 CSV {} 失败：{e}", path.display());
    let mut reader = BufReader::new(File::open(path).map_err(error)?);
    let mut line = String::new();
    reader.read_line(&mut line).map_err(error)?;
    if line
        .trim_start_matches('\u{feff}')
        .trim_end_matches(['\r', '\n'])
        != HEADER.trim_start_matches('\u{feff}').trim_end()
    {
        return Err("CSV 表头与 WxLink 导出格式不符，请检查输出文件".into());
    }
    let mut max = 0;
    let mut row = 1;
    let mut fields: [String; 12] = Default::default();
    let mut col = 0;
    #[derive(PartialEq)]
    enum Field {
        Start,
        Plain,
        Quoted,
        Closed,
    }
    use Field::*;
    let mut state = Start;
    loop {
        line.clear();
        if reader.read_line(&mut line).map_err(error)? == 0 {
            break;
        }
        if state != Quoted && line.trim_end_matches(['\r', '\n']).is_empty() {
            continue;
        }
        // 引号内的换行属于正文，下一物理行继续当前字段。
        let mut chars = line.chars().peekable();
        while let Some(c) = chars.next() {
            let value = match c {
                '"' if state == Quoted && chars.peek() == Some(&'"') => {
                    chars.next();
                    '"'
                }
                '"' if state == Quoted => {
                    state = Closed;
                    continue;
                }
                '"' if state == Start => {
                    state = Quoted;
                    continue;
                }
                ',' if state != Quoted => {
                    col += 1;
                    if col == fields.len() {
                        return Err(format!("CSV 第 {row} 条记录列数过多，请检查文件"));
                    }
                    state = Start;
                    continue;
                }
                '\r' | '\n' if state != Quoted => continue,
                _ if state == Closed || c == '"' => {
                    return Err(format!("CSV 第 {row} 条记录引号异常，请检查文件"))
                }
                _ => {
                    if state == Start {
                        state = Plain;
                    }
                    c
                }
            };
            if matches!(col, 1 | 10 | 11) {
                fields[col].push(value);
            }
        }
        if state == Quoted {
            continue;
        }
        if col + 1 != fields.len() {
            return Err(format!("CSV 第 {row} 条记录不完整，请检查文件"));
        }
        let ts = fields[1]
            .parse::<i64>()
            .map_err(|_| format!("CSV 第 {row} 条记录时间戳无效，请检查文件"))?;
        max = max.max(ts);
        visit(&fields[10], &fields[11]);
        for field in &mut fields {
            field.clear();
        }
        col = 0;
        state = Start;
        row += 1;
    }
    if state == Quoted {
        return Err(format!("CSV 第 {row} 条记录引号未闭合，请检查文件末尾"));
    }
    Ok(max)
}

fn write_rows(out: &mut impl Write, records: &[ExportRecord]) -> io::Result<()> {
    let mut line = String::new();
    for record in records {
        line.clear();
        push_csv_row(&mut line, record);
        out.write_all(line.as_bytes())?;
    }
    Ok(())
}

pub fn write_csv_snapshot(path: &Path, records: &[ExportRecord]) -> Result<(), String> {
    snapshot::replace(path, |out| {
        out.write_all(HEADER.as_bytes())?;
        write_rows(out, records)
    })
}

pub fn append_csv_rows(path: &Path, records: &[ExportRecord]) -> Result<(), String> {
    if records.is_empty() {
        return Ok(());
    }
    snapshot::replace(path, |out| {
        let mut old = File::open(path)?;
        if io::copy(&mut old, out)? > 0 {
            old.seek(SeekFrom::End(-1))?;
            let mut last = [0];
            old.read_exact(&mut last)?;
            if last[0] != b'\n' {
                out.write_all(b"\n")?;
            }
        }
        write_rows(out, records)
    })
}
