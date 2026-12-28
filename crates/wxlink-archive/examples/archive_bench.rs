//! 固定每百条命中一次，便于比较不同规模下的列表、搜索耗时和结果顺序。
use rusqlite::Connection;
use std::{env, fs, time::Instant};
use wxlink_archive::{list_archive_sessions, search_archive, ArchiveSearchQuery};

fn main() {
    let n = env::args()
        .nth(1)
        .map_or(100_000, |s| s.parse::<usize>().unwrap());
    assert!(n >= 100);
    let dir = env::temp_dir().join(format!("wxlink-bench-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let path = dir.join("synthetic.db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(&format!(
        "CREATE TABLE decoded_messages AS
         WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<{n})
         SELECT 'demo' shard, CAST(i AS TEXT) local_id, i sort_seq, i create_time,
                '2026-01-01 12:00:00' time_text, 1 local_type, 'text' kind, 0 is_self,
                '1' sender_id, 'demo' sender_wxid, '合成用户' sender_display,
                CASE WHEN i%100=0 THEN '项目周报' ELSE '普通消息' END text,
                NULL quote_text, '{{}}' detail_json, NULL media_rel_path,
                NULL media_status, NULL media_mime, NULL error FROM seq;"
    ))
    .unwrap();
    drop(db);
    let query = ArchiveSearchQuery {
        text: "周报".into(),
        ..Default::default()
    };
    for _ in 0..3 {
        let start = Instant::now();
        let list = list_archive_sessions(&path).unwrap();
        let list_ms = start.elapsed().as_millis();
        assert_eq!(list.sources[0].message_count, n);
        let report = search_archive(&path, &query).unwrap();
        assert_eq!(report.total_matches, n / 100);
        assert_eq!(report.hits.len(), (n / 100).min(query.effective_limit()));
        assert_eq!(report.hits[0].create_time, (n / 100 * 100) as i64);
        println!(
            "rows={n} list_ms={list_ms} search_ms={:.1}",
            report.seconds * 1000.0
        );
    }
    fs::remove_dir_all(dir).unwrap();
}
