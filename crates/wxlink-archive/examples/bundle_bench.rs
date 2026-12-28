//! 分进程比较整包读取和逐条扫描，避免前一次分配影响峰值工作集。
use std::io::{BufWriter, Write};
use std::{env, fs, time::Instant};
use wxlink_archive::list_archive_sessions;
use wxlink_formats::{read_html_bundle, read_json_bundle, ExportBundleMeta};

fn main() {
    let mut args = env::args().skip(1);
    let mode = args.next().unwrap();
    let format = args.next().unwrap();
    let rows: usize = args.next().unwrap().parse().unwrap();
    assert!(matches!(format.as_str(), "json" | "html"));
    let path = env::temp_dir().join(format!("wxlink-bundle-{}.{format}", std::process::id()));
    let mut out = BufWriter::new(fs::File::create_new(&path).unwrap());
    if format == "html" {
        write!(out, r#"<script type="application/json" id="wxlink-data">"#).unwrap();
    }
    let meta = serde_json::to_string(&ExportBundleMeta::default()).unwrap();
    write!(out, r#"{{"schema_version":2,"meta":{meta},"messages":["#).unwrap();
    for id in 1..=rows {
        if id > 1 {
            out.write_all(b",").unwrap();
        }
        write!(out, r#"{{"shard":"demo","local_id":"{id}","sort_seq":{id},"create_time":{id},"time_text":"2026-01-01 12:00:00","local_type":1,"kind":"text","is_self":false,"sender_id":"1","sender_wxid":"demo","sender_display":"合成用户","text":"会议安排"}}"#).unwrap();
    }
    out.write_all(b"]}").unwrap();
    if format == "html" {
        out.write_all(b"</script>").unwrap();
    }
    out.flush().unwrap();
    drop(out);
    let start = Instant::now();
    let count = match mode.as_str() {
        "full" if format == "html" => read_html_bundle(&path).unwrap().messages.len(),
        "full" => read_json_bundle(&path).unwrap().messages.len(),
        "stream" => list_archive_sessions(&path).unwrap().sources[0].message_count,
        _ => panic!("请选择 full 或 stream"),
    };
    assert_eq!(rows, count);
    println!(
        "{mode} {format} {rows} rows {} ms",
        start.elapsed().as_millis()
    );
    fs::remove_file(path).unwrap();
}
