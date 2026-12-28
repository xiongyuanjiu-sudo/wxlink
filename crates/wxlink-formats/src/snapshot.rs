//! JSON 和 HTML 都保存完整快照，共用合并语义和写入流程。
use super::{sort_records, write_html, ExportBundle, ExportBundleMeta, ExportRecord};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// 返回合并后的快照、本批新增数、本批跳过数。重复记录沿用第一份内容。
pub fn merge_snapshot(
    previous: Option<ExportBundle>,
    mut meta: ExportBundleMeta,
    incoming: Vec<ExportRecord>,
) -> Result<(ExportBundle, usize, usize), String> {
    let batch = incoming.len();
    let (records, before) = if let Some(prev) = previous {
        for (label, old, new) in [
            ("账号", prev.meta.own_wxid, &mut meta.own_wxid),
            ("会话", prev.meta.session_wxid, &mut meta.session_wxid),
        ] {
            if new.is_empty() {
                *new = old;
            } else if !old.is_empty() && *new != old {
                return Err(format!(
                    "增量导出的{label}与已有快照不一致，请选择其他输出文件"
                ));
            }
        }
        for shard in prev.meta.shards {
            if !meta.shards.contains(&shard) {
                meta.shards.push(shard);
            }
        }
        let mut records = prev.messages;
        let mut seen = HashSet::with_capacity(records.len() + batch);
        records.retain(|r| seen.insert(r.dedup_key()));
        let before = records.len();
        records.extend(incoming.into_iter().filter(|r| seen.insert(r.dedup_key())));
        drop(seen);
        sort_records(&mut records);
        (records, before)
    } else {
        (super::dedup_and_sort_records(incoming), 0)
    };
    let added = records.len() - before;
    meta.total_messages = records.len();
    meta.max_create_time = records.last().map_or(0, |r| r.create_time);
    meta.max_sort_seq = records.iter().map(|r| r.sort_seq).max().unwrap_or(0);
    Ok((
        ExportBundle {
            schema_version: 2,
            meta,
            messages: records,
        },
        added,
        batch - added,
    ))
}

pub fn write_json_snapshot(path: &Path, bundle: &ExportBundle) -> Result<(), String> {
    replace(path, |out| Ok(serde_json::to_writer_pretty(out, bundle)?))
}

pub fn write_html_snapshot(path: &Path, bundle: &ExportBundle) -> Result<(), String> {
    replace(path, |out| write_html(out, bundle))
}

// 同目录完成写入后才替换，避免磁盘满或序列化失败时截断旧快照。
pub(super) fn replace(
    path: &Path,
    write: impl FnOnce(&mut BufWriter<File>) -> io::Result<()>,
) -> Result<(), String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let tmp = path.with_file_name(format!(
        ".wxlink-{}-{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let file =
        File::create_new(&tmp).map_err(|e| format!("无法创建临时文件 {}：{e}", tmp.display()))?;
    let save = || -> io::Result<()> {
        let mut out = BufWriter::new(file);
        write(&mut out)?;
        out.flush()?;
        out.get_ref().sync_all()?;
        drop(out);
        fs::rename(&tmp, path)
    };
    save().map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!(
            "保存 {} 失败，请检查磁盘空间和文件占用：{e}",
            path.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_csv_staging_keeps_original_and_allows_retry() {
        use std::process::{self, Command};
        const CHILD: &str = "WXLINK_CSV_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let path = Path::new("history.csv");
            let _ = replace(path, |out| {
                io::copy(&mut File::open(path)?, out)?;
                out.write_all(b"partial")?;
                out.flush()?;
                // 跳过析构与错误清理，模拟文件写了一半进程就退出。
                process::exit(42)
            });
            panic!("测试子进程未能写入暂存文件");
        }
        let dir = std::env::temp_dir().join(format!("wxlink-csv-interrupt-{}", process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("history.csv");
        let original = crate::render_csv(&[]);
        fs::write(&path, &original).unwrap();
        let result = Command::new(std::env::current_exe().unwrap())
            .arg("interrupted_csv_staging_keeps_original_and_allows_retry")
            .env(CHILD, "1")
            .current_dir(&dir)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(42), "{result:?}");
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        let bundle = crate::tests::sample_bundle();
        assert_eq!(
            crate::append_unique_csv(&path, bundle.messages.clone()).unwrap(),
            2
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            crate::render_csv(&bundle.messages)
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_write_preserves_destination_and_cleans_staging_file() {
        let dir = std::env::temp_dir().join(format!("wxlink-write-test-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("test.json");
        fs::write(&path, b"original").unwrap();
        let result = replace(&path, |out| {
            out.write_all(b"partial")?;
            Err(io::Error::other("模拟写入中断"))
        });
        assert!(result.unwrap_err().contains("模拟写入中断"));
        assert_eq!(fs::read(&path).unwrap(), b"original");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }
}
