//! 仅比较正文与引用的子串检索。独立合成库，不接受外部归档路径。
use rusqlite::{params, Connection};
use std::{env, fs, time::Instant};

fn fixture(db: &Connection, rows: i64) -> rusqlite::Result<()> {
    db.execute_batch("CREATE TABLE messages(body TEXT, quote TEXT)")?;
    db.execute(
        "WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i < ?1)
         INSERT INTO messages SELECT
            CASE i%100 WHEN 0 THEN '请查看项目周报 WxLink'
                       WHEN 1 THEN '备注：100%_完成，\"OK\" 😄'
                       WHEN 2 THEN 'École OR 计划'
                       ELSE '普通消息编号 ' || i END,
            CASE i%100 WHEN 0 THEN '项目周报' WHEN 3 THEN '转发项目周报' END FROM seq",
        [rows],
    )?;
    Ok(())
}

// 插入分隔符后两个字符即可构成一个 trigram。索引与查询都沿用归档的 Rust 小写转换。
fn encode(text: &str, spaced: bool) -> String {
    if !spaced {
        return text.to_lowercase();
    }
    let mut result = String::new();
    for c in text.to_lowercase().chars() {
        if !result.is_empty() {
            result.push('\u{1f}');
        }
        result.push(c);
    }
    result
}

fn build(db: &mut Connection, spaced: bool) -> rusqlite::Result<()> {
    let tx = db.transaction()?;
    tx.execute_batch("CREATE VIRTUAL TABLE idx USING fts5(body, quote, content='', tokenize='trigram case_sensitive 1')")?;
    {
        let mut insert = tx.prepare("INSERT INTO idx(rowid,body,quote) VALUES (?1,?2,?3)")?;
        let mut src = tx.prepare("SELECT rowid,body,coalesce(quote,'') FROM messages")?;
        let mut rows = src.query([])?;
        while let Some(row) = rows.next()? {
            insert.execute(params![
                row.get::<_, i64>(0)?,
                encode(&row.get::<_, String>(1)?, spaced),
                encode(&row.get::<_, String>(2)?, spaced)
            ])?;
        }
    }
    tx.commit()
}

fn phrase(term: &str, spaced: bool) -> Option<String> {
    let s = encode(term, spaced);
    (s.chars().count() >= 3 && !s.contains('\0')).then(|| format!("\"{}\"", s.replace('"', "\"\"")))
}

// 两种路径都逐条复核原文，避免分隔符或 FTS 语法引入误报。返回全部行号对照。
fn search(db: &Connection, term: &str, query: Option<&str>) -> rusqlite::Result<Vec<i64>> {
    let sql = if query.is_some() {
        "SELECT m.rowid,m.body,m.quote FROM idx JOIN messages m ON m.rowid=idx.rowid WHERE idx MATCH ?1 ORDER BY idx.rowid"
    } else {
        "SELECT rowid,body,quote FROM messages ORDER BY rowid"
    };
    let mut stmt = db.prepare(sql)?;
    let mut rows = stmt.query(rusqlite::params_from_iter(query))?;
    let needle = term.to_lowercase();
    let mut ids = Vec::new();
    while let Some(row) = rows.next()? {
        if row.get::<_, String>(1)?.to_lowercase().contains(&needle)
            || row
                .get::<_, Option<String>>(2)?
                .is_some_and(|s| s.to_lowercase().contains(&needle))
        {
            ids.push(row.get(0)?);
        }
    }
    Ok(ids)
}

fn measure(db: &Connection, term: &str, query: Option<&str>) -> (Vec<i64>, f64) {
    let mut times = [0; 3];
    let mut ids = Vec::new();
    for elapsed in &mut times {
        let start = Instant::now();
        ids = search(db, term, query).unwrap();
        *elapsed = start.elapsed().as_micros();
    }
    times.sort_unstable();
    (ids, times[1] as f64 / 1000.0)
}

fn main() {
    let n = env::args()
        .nth(1)
        .map_or(100_000, |s| s.parse::<i64>().unwrap());
    assert!(n >= 100);
    let dir = env::temp_dir().join(format!("wxlink-fts-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    for spaced in [false, true] {
        let path = dir.join("fixture.db");
        let mut db = Connection::open(&path).unwrap();
        fixture(&db, n).unwrap();
        let base = fs::metadata(&path).unwrap().len();
        let start = Instant::now();
        build(&mut db, spaced).unwrap();
        println!(
            "rows={n} spaced={spaced} build_ms={} base_bytes={base} index_bytes={}",
            start.elapsed().as_millis(),
            fs::metadata(&path).unwrap().len() - base
        );
        for term in ["报", "周报", "项目周报", "wXLINK", "普通消息", "没有此词"] {
            let (expected, scan) = measure(&db, term, None);
            let Some(q) = phrase(term, spaced) else {
                println!("{term} hits={} scan_ms={scan:.3} fallback", expected.len());
                continue;
            };
            let (actual, fts) = measure(&db, term, Some(&q));
            assert_eq!(actual, expected);
            println!(
                "{term} hits={} scan_ms={scan:.3} fts_ms={fts:.3}",
                actual.len()
            );
        }
        drop(db);
        fs::remove_file(path).unwrap();
    }
    fs::remove_dir(dir).unwrap();
}

#[test]
fn fts_matches_literal_substrings_in_body_and_quote() {
    for spaced in [false, true] {
        let mut db = Connection::open_in_memory().unwrap();
        fixture(&db, 100).unwrap();
        db.execute(
            "INSERT INTO messages VALUES (?1, ?2)",
            ["前缀\0标点😄测试", "字符\u{1f}分隔符"],
        )
        .unwrap();
        build(&mut db, spaced).unwrap();
        assert_eq!(search(&db, "周报", None).unwrap(), [3, 100]);
        assert!(phrase("报", spaced).is_none());
        assert_eq!(phrase("周报", spaced).is_some(), spaced);
        let raw_hits: i64 = db
            .query_row(
                "SELECT count(*) FROM idx WHERE idx MATCH '周报'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(raw_hits, 0);
        for term in [
            "周报",
            "项目周报",
            "wxlink",
            "100%_",
            "\"OK\"",
            "éCOLE",
            " OR ",
            "成交",
            "😄",
            "标点😄",
            "😄测试",
            "前缀\0标点",
            "符\u{1f}分",
            "分隔符",
            "普通消息",
            "不存在",
        ] {
            let q = phrase(term, spaced);
            assert_eq!(
                search(&db, term, q.as_deref()).unwrap(),
                search(&db, term, None).unwrap(),
                "{term} spaced={spaced}"
            );
        }
    }
}
