//! 标准导出将 meta 写在 messages 前，扫描时只需保留当前一条消息。
use super::{
    build_source_info, ArchiveError, ArchiveFormat, ArchiveSourceInfo, MessageRef, Result,
};
use serde::de::{DeserializeSeed, Deserializer, Error, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::fmt;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use wxlink_formats::ExportRecord;

pub(super) fn scan(
    file: &str,
    path: &Path,
    format: ArchiveFormat,
    mut accept: impl FnMut(&mut ArchiveSourceInfo, MessageRef<'_>),
) -> Result<ArchiveSourceInfo> {
    let mut input = BufReader::new(File::open(path).map_err(io_error)?);
    let html = format == ArchiveFormat::Html;
    if html {
        let mut tag = Vec::new();
        loop {
            tag.clear();
            if input.read_until(b'>', &mut tag).map_err(io_error)? == 0 {
                return Err(ArchiveError::Other(
                    "HTML 中不包含 wxlink-data 内嵌数据包".into(),
                ));
            }
            if tag.ends_with(b"<script type=\"application/json\" id=\"wxlink-data\">") {
                break;
            }
        }
    }
    let mut json = serde_json::Deserializer::from_reader(&mut input);
    let info = (&mut json)
        .deserialize_map(Bundle {
            file,
            path,
            format,
            accept: &mut accept,
        })
        .map_err(|e| ArchiveError::Other(format!("归档解析失败: {e}")))?;
    if html {
        // JSON 后紧接脚本结束标签；截断时整份来源都不能计入结果。
        let mut tail = [0; 9];
        loop {
            input.read_exact(&mut tail[..1]).map_err(io_error)?;
            if !tail[0].is_ascii_whitespace() {
                break;
            }
        }
        input.read_exact(&mut tail[1..]).map_err(io_error)?;
        if &tail != b"</script>" {
            return Err(ArchiveError::Other("wxlink-data 结束标签缺失".into()));
        }
    } else {
        json.end()
            .map_err(|e| ArchiveError::Other(format!("归档结尾无效: {e}")))?;
    }
    Ok(info)
}

fn io_error(e: std::io::Error) -> ArchiveError {
    ArchiveError::Other(format!("读取归档失败: {e}"))
}

struct Bundle<'a, F> {
    file: &'a str,
    path: &'a Path,
    format: ArchiveFormat,
    accept: &'a mut F,
}

impl<'de, F: FnMut(&mut ArchiveSourceInfo, MessageRef<'_>)> Visitor<'de> for Bundle<'_, F> {
    type Value = ArchiveSourceInfo;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WxLink 导出对象")
    }
    fn visit_map<M: MapAccess<'de>>(
        self,
        mut map: M,
    ) -> std::result::Result<Self::Value, M::Error> {
        let mut info = None;
        let mut version = None;
        let mut messages = false;
        let mut deferred = Vec::new();
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "schema_version" if version.is_none() => version = Some(map.next_value::<u32>()?),
                "meta" if info.is_none() => {
                    info = Some(build_source_info(
                        self.file,
                        self.path,
                        self.format,
                        map.next_value()?,
                    ))
                }
                "messages" if !messages => {
                    messages = true;
                    if let Some(source) = &mut info {
                        map.next_value_seed(Records(|row: ExportRecord| {
                            (self.accept)(source, MessageRef::from(&row))
                        }))?;
                    } else {
                        // 外部工具可能重排 JSON 字段；此时需等到拿到会话信息再过滤。
                        deferred = map.next_value::<Vec<ExportRecord>>()?;
                    }
                }
                "meta" | "messages" | "schema_version" => {
                    return Err(M::Error::custom(format!("重复字段 {key}")))
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        if version.is_none() {
            return Err(M::Error::missing_field("schema_version"));
        }
        if !messages {
            return Err(M::Error::missing_field("messages"));
        }
        let mut source = info.ok_or_else(|| M::Error::missing_field("meta"))?;
        for row in deferred {
            (self.accept)(&mut source, MessageRef::from(&row));
        }
        Ok(source)
    }
}

struct Records<F>(F);
impl<'de, F: FnMut(ExportRecord)> DeserializeSeed<'de> for Records<F> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> std::result::Result<(), D::Error> {
        d.deserialize_seq(self)
    }
}
impl<'de, F: FnMut(ExportRecord)> Visitor<'de> for Records<F> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("消息列表")
    }
    fn visit_seq<S: SeqAccess<'de>>(mut self, mut rows: S) -> std::result::Result<(), S::Error> {
        while let Some(row) = rows.next_element()? {
            (self.0)(row);
        }
        Ok(())
    }
}
