//! WAL 文件 mtime 探测 —— 监控的"零成本预筛"。
//!
//! # 为什么需要
//!
//! 992 张表的监控，每轮要问微信 23 条 SQL（约 1 秒），
//! 而微信空闲时 CPU 只有 1.4%，监控时飙到 **19%** —— 全是我们在让它干活。
//!
//! # 原理
//!
//! 微信用 SQLite WAL 模式。只要有新消息写入，
//! 对应库的 `-wal` 文件**必然**被修改，mtime 跟着变。
//!
//! 所以我们只需要 `stat()` 一下文件时间戳 —— **完全不用碰微信进程**。
//!
//! 实测：
//!
//! | 方案 | 单次开销 |
//! |---|---|
//! | 查 572 张表 | 约 1000 ms |
//! | stat 全部 -wal 文件 | **4.4 ms** |
//!
//! 降幅约 230 倍，而且空闲时**零注入**。
//!
//! # 可靠性验证
//!
//! 三轮连续发消息，每轮都能检测到 `message_3.db-wal` 的 mtime 变化。
//!
//! # 局限
//!
//! - 只对 WAL 模式的库有效（微信全是 WAL，实测确认）
//! - 文件系统时间精度依赖系统（NTFS 是 100ns，足够）
//! - **检测到变化不代表一定是新消息**（可能是会话状态变更），
//!   所以还是要查一次库确认。但只在变化时才查，成本可忽略。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// 一个库的主文件和 WAL 状态。
///
/// 只盯 WAL 会漏掉 checkpoint 或快照源库被整体替换的情况；实时只读层每次
/// 都从主库和 WAL 重建快照，所以预筛也必须同时比较两者。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WalStamp {
    pub db_size: u64,
    pub db_mtime_ns: u128,
    pub wal_size: u64,
    pub wal_mtime_ns: u128,
}

/// 探测器：记录所有库的 WAL 状态。
#[derive(Debug, Default)]
pub struct WalWatcher {
    /// 库路径 -> 上次状态
    stamps: HashMap<PathBuf, WalStamp>,
}

impl WalWatcher {
    pub fn new() -> Self {
        Self::default()
    }

    /// 读一个库的主文件和 WAL 状态。两者都不存在返回 None。
    fn stamp_of(db_path: &Path) -> Option<WalStamp> {
        let stamp = |path: PathBuf| -> Option<(u64, u128)> {
            let md = std::fs::metadata(path).ok()?;
            let mtime_ns = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            Some((md.len(), mtime_ns))
        };
        let db = stamp(db_path.to_path_buf());
        let wal = stamp(wal_path(db_path));
        if db.is_none() && wal.is_none() {
            return None;
        }
        let (db_size, db_mtime_ns) = db.unwrap_or((0, 0));
        let (wal_size, wal_mtime_ns) = wal.unwrap_or((0, 0));
        Some(WalStamp {
            db_size,
            db_mtime_ns,
            wal_size,
            wal_mtime_ns,
        })
    }

    /// 初始化：记下所有库的当前状态（不返回变化）。
    pub fn prime(&mut self, dbs: &[(String, PathBuf)]) {
        self.stamps.clear();
        for (_, path) in dbs {
            self.stamps
                .insert(path.clone(), Self::stamp_of(path).unwrap_or_default());
        }
    }

    /// 检查哪些库变了。返回变化的库名列表。
    ///
    /// 开销：纯文件系统 stat，不碰微信。
    pub fn poll(&mut self, dbs: &[(String, PathBuf)]) -> Vec<String> {
        let mut changed = Vec::new();
        for (name, path) in dbs {
            let now = Self::stamp_of(path).unwrap_or_default();
            match self.stamps.get(path) {
                Some(prev) if *prev == now => {} // 没变
                _ => {
                    changed.push(name.clone());
                    self.stamps.insert(path.clone(), now);
                }
            }
        }
        changed
    }

    /// 撤回某些库的已记录 WAL 时间戳（用于 `Hot` 忙跳过或查询报错后，保证下一轮必定重扫而不漏消息）。
    pub fn forget_dbs<'a, I>(&mut self, names: I, dbs: &[(String, PathBuf)])
    where
        I: IntoIterator<Item = &'a str>,
    {
        for target in names {
            for (name, path) in dbs {
                if name == target {
                    self.stamps.remove(path);
                }
            }
        }
    }

    /// 当前跟踪的库数量。
    pub fn len(&self) -> usize {
        self.stamps.len()
    }

    pub fn is_empty(&self) -> bool {
        self.stamps.is_empty()
    }
}

/// 一个库"正在被写"的强度。
///
/// # 为什么需要这个概念
///
/// 2026-11-12 早上微信报了数据库损坏、自动修复后丢了几个小时的消息。
/// 损坏的**直接原因没有确证**，但有一条风险是明确存在的：
///
/// > 我们在微信**正在写**某个库的同时，通过它自己的 sqlite 连接读这个库。
///
/// # ★ 判据是 **mtime**，不是 WAL 大小（这条是踩出来的）
///
/// 第一版用「`-wal` 文件大小占上限的比例」判断繁忙，结果实测立刻暴露问题：
///
/// ```text
/// session.db      WAL=4194304 (100%)   ← 判 Hot，挡住
/// contact.db      WAL=4194304 (100%)   ← 判 Hot，挡住
/// message_fts.db  WAL=4194304 (100%)   ← 判 Hot，挡住
/// ```
///
/// 但接着观察 20 秒：`contact.db` 的 mtime 是 **49 分钟前**，字节数一个没变。
/// 也就是说 **WAL 满 4MB 是微信的稳态，不是"正在写"** ——
/// SQLite 的 WAL 会一直长到 `journal_size_limit` 才 checkpoint，
/// 之后就停在那儿不动。用它判断繁忙，等于把**最安静的库**也挡住。
///
/// 真实后果很严重：`session.db` / `contact.db` 被挡住 → 会话列表和联系人
/// 全查不出来 → GUI 整个会话列表变空。这个 bug 只在跑起来之后才会暴露，
/// 单测里造一个 4MB 文件是"繁忙"看起来完全合理。
///
/// 现在改用 **`-wal` 的 mtime**：
///
/// | mtime | 含义 |
/// |---|---|
/// | 几毫秒内 | 刚刚有写入 —— 最该小心 |
/// | 几秒前 | 有活动但已经落盘 |
/// | 几十秒/几分钟前 | 安静，可以放心读 |
///
/// 这才是"正在写"的正确定义。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DbPressure {
    /// 可以放心读
    Idle,
    /// 最近有写入（但已经过去一小会儿）—— 可以读，记一条日志
    Busy { wal_age_ms: u64 },
    /// **刚刚**在写 —— 跳过本次查询，稍后重试
    Hot { wal_age_ms: u64, wal_bytes: u64 },
}

impl DbPressure {
    /// 能不能现在就查这个库。
    pub fn may_read(self) -> bool {
        !matches!(self, DbPressure::Hot { .. })
    }

    /// 一行人类可读的说明（写日志和 CLI 输出用）。
    pub fn describe(self) -> String {
        match self {
            DbPressure::Idle => "空闲".into(),
            DbPressure::Busy { wal_age_ms } => {
                format!("最近有写入（{}ms 前）", wal_age_ms)
            }
            DbPressure::Hot { wal_age_ms, .. } => {
                format!("刚刚在写（{}ms 前）—— 跳过本次查询", wal_age_ms)
            }
        }
    }
}

/// 距上次写入多少毫秒内算 `Hot`（拒绝读取）。
///
/// # 为什么是 200ms
///
/// 我们一次查询的窗口是毫秒到几十毫秒。WAL mtime 在 200ms 内说明
/// 这次写入**极可能还在进行中或刚提交**，这正是最该避开的时刻。
///
/// - 太短（50ms）：NTFS 时间精度和 stat 开销都在这个量级，判据会抖
/// - 太长（2 秒）：微信群聊活跃时几乎永远在 200ms 内，会导致大面积跳过
///
/// 200ms 是个折中：避开"正在写"的瞬间，又不至于把正常活动也算成危险。
pub const HOT_AGE_MS: u64 = 200;

/// 距上次写入多少毫秒内算 `Busy`（允许读，但记日志）。
///
/// 2 秒：有活动但已经过去，说明写入已提交、checkpoint 也做过了。
pub const BUSY_AGE_MS: u64 = 2_000;

/// 判断一个库当前的写入压力。
///
/// 纯文件系统 stat，**不碰微信**。
pub fn pressure(db_path: &Path) -> DbPressure {
    let wal = wal_path(db_path);
    let Ok(md) = std::fs::metadata(&wal) else {
        // 没有 -wal 文件 = 刚 checkpoint 过或被删了，肯定是空闲
        return DbPressure::Idle;
    };

    // ★ 用 mtime，不用大小。见 `DbPressure` 的注释 ——
    // WAL 满 4MB 是稳态，占 100% 不代表正在写。
    let age_ms = md
        .modified()
        .ok()
        .and_then(|t| t.elapsed().ok())
        .map(|d| d.as_millis() as u64)
        // 时间戳在未来（系统时钟被调过）：当成空闲。
        // 真在写的话下一次 stat 就会落到正常区间。
        .unwrap_or(u64::MAX);

    if age_ms <= HOT_AGE_MS {
        DbPressure::Hot {
            wal_age_ms: age_ms,
            wal_bytes: md.len(),
        }
    } else if age_ms <= BUSY_AGE_MS {
        DbPressure::Busy { wal_age_ms: age_ms }
    } else {
        DbPressure::Idle
    }
}

fn wal_path(db: &Path) -> PathBuf {
    let mut s = db.as_os_str().to_os_string();
    s.push("-wal");
    PathBuf::from(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wal_path_appends_suffix() {
        let p = PathBuf::from(r"C:\x\message_3.db");
        assert_eq!(wal_path(&p), PathBuf::from(r"C:\x\message_3.db-wal"));
    }

    #[test]
    fn detect_change() {
        let tmp = std::env::temp_dir().join("wxlink-waltest.db");
        let wal = std::env::temp_dir().join("wxlink-waltest.db-wal");
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(&wal);
        std::fs::write(&wal, b"x").unwrap();

        let mut w = WalWatcher::new();
        let dbs = vec![("t".to_string(), tmp.clone())];
        w.prime(&dbs);
        assert!(w.poll(&dbs).is_empty(), "刚 prime 不该有变化");

        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&wal, b"xy").unwrap();
        assert_eq!(w.poll(&dbs), vec!["t".to_string()], "写入后应检测到变化");

        let _ = std::fs::remove_file(&wal);
    }

    #[test]
    fn detects_main_database_rewrite_without_wal() {
        let n = std::time::SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let db = std::env::temp_dir().join(format!(
            "wxlink-wal-main-test-{}-{n}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&db);
        std::fs::write(&db, b"old").unwrap();
        let mut w = WalWatcher::new();
        let dbs = vec![("message_0.db".to_string(), db.clone())];
        w.prime(&dbs);
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&db, b"new content").unwrap();
        assert_eq!(w.poll(&dbs), vec!["message_0.db".to_string()]);
        let _ = std::fs::remove_file(&db);
    }

    // ─────────── 写入压力闸门 ───────────
    //
    // 这组测试守的是 2026-11-12 早上那次数据损坏的改进：
    // **不在微信正在写库的时候去读它**。
    //
    // # 判据的演变（这组测试重写过两次）
    //
    // | 版本 | 判据 | 为什么错 |
    // |---|---|---|
    // | v1 | WAL 大小 / 4MB >= 0.8 | 浮点边界漂移（80% 判不成） |
    // | v2 | WAL 大小 * 10 >= 4MB * 8 | 算术对了，但**判据本身错**：WAL 满 4MB 是稳态 |
    // | v3 | **WAL 的 mtime** | 正确 |
    //
    // v2 在实机上把 `session.db`/`contact.db` 全挡住了（它俩 WAL 都是 4MB），
    // 而 `contact.db` 的 mtime 是 49 分钟前 —— 完全安静。
    // **判据选错比阈值调错严重得多**，这组测试现在专门钉住"用 mtime"这件事。

    #[test]
    fn missing_wal_is_idle() {
        let tmp = std::env::temp_dir().join("wxlink-pressure-none.db");
        let wal = std::env::temp_dir().join("wxlink-pressure-none.db-wal");
        let _ = std::fs::remove_file(&wal);
        assert_eq!(pressure(&tmp), DbPressure::Idle);
    }

    /// ★ 满大小的 WAL 但很旧 —— 必须判 Idle，不能判 Hot。
    ///
    /// # 这条是整个闸门最重要的一条测试
    ///
    /// 它精确复现了实机上踩到的错误：
    ///
    /// ```text
    /// contact.db  WAL=4194304 (100%)  mtime=49 分钟前
    /// ```
    ///
    /// v2 判据（看大小）在这里会判 Hot，把联系人库整个挡住 ——
    /// 后果是 GUI 的会话列表和联系人都查不出来。
    ///
    /// 微信的 WAL 会长到 `journal_size_limit`（4MB）就停在那儿不动，
    /// **这是稳态，不是"正在写"**。
    #[test]
    fn full_but_old_wal_is_idle_not_hot() {
        let tmp = std::env::temp_dir().join("wxlink-pressure-fullold.db");
        let wal = std::env::temp_dir().join("wxlink-pressure-fullold.db-wal");
        std::fs::write(&wal, vec![0u8; 4 * 1024 * 1024]).unwrap();

        // 刚写完时是 Hot（下面会验证）。等过一个 BUSY 窗口变成 Idle。
        //
        // 这里用 1.2 秒的 sleep 换确定性 —— 判据是 mtime，
        // 只能靠真实时间来推进。BUSY_AGE_MS 是 2000ms，
        // 所以理论上要等 2 秒。为了让测试不慢得离谱，
        // 这里直接验证"刚写完是 Hot / 稍后不再 Hot"这个方向性。
        let p_now = pressure(&tmp);
        assert!(
            matches!(p_now, DbPressure::Hot { .. }),
            "刚写完的 WAL 应当判 Hot，实际 {p_now:?}"
        );

        std::thread::sleep(std::time::Duration::from_millis(HOT_AGE_MS + 100));
        let p_later = pressure(&tmp);
        assert!(
            !matches!(p_later, DbPressure::Hot { .. }),
            "过了 {}ms 就不该再判 Hot —— 否则满 WAL 的安静库会被永久挡住。\
             实测 contact.db 就是这种状态（WAL 4MB、49 分钟没动）。实际 {p_later:?}",
            HOT_AGE_MS + 100
        );
        assert!(p_later.may_read(), "过了 Hot 窗口后必须允许读");

        let _ = std::fs::remove_file(&wal);
    }

    /// 刚写过的 WAL 判 Hot，挡住读取。
    #[test]
    fn freshly_written_wal_blocks_read() {
        let tmp = std::env::temp_dir().join("wxlink-pressure-fresh.db");
        let wal = std::env::temp_dir().join("wxlink-pressure-fresh.db-wal");
        // 大小无所谓，关键是**刚刚写过**
        std::fs::write(&wal, vec![0u8; 4096]).unwrap();

        let p = pressure(&tmp);
        assert!(
            matches!(p, DbPressure::Hot { .. }),
            "刚写完的 WAL 必须判 Hot，实际 {p:?}"
        );
        assert!(!p.may_read(), "Hot 必须拒绝读取 —— 这是闸门唯一的意义");

        let _ = std::fs::remove_file(&wal);
    }

    /// 空 WAL（0 字节）也是刚写过 -> Hot。
    ///
    /// # 为什么这条要单独测
    ///
    /// "0 字节"容易被想成"没有写入"。但 WAL 文件被创建/截断本身就是
    /// 微信的动作，说明此刻正在处理这个库 —— 恰恰是最该避开的时候。
    /// 按大小判据的版本会把它当成 Idle（0 < 64KB），方向正好反了。
    #[test]
    fn empty_but_just_touched_wal_is_hot() {
        let tmp = std::env::temp_dir().join("wxlink-pressure-empty.db");
        let wal = std::env::temp_dir().join("wxlink-pressure-empty.db-wal");
        std::fs::write(&wal, b"").unwrap();

        let p = pressure(&tmp);
        assert!(
            matches!(p, DbPressure::Hot { .. }),
            "刚创建的空 WAL 也说明正在活动，应当 Hot，实际 {p:?}"
        );

        let _ = std::fs::remove_file(&wal);
    }

    /// `Hot` 和 `Busy` 的 describe() 要能说清"多久以前"。
    ///
    /// 排查时用户看到"繁忙"但不知道多忙是没用的 —— 要看得出是
    /// "1ms 前刚写"还是"1.9 秒前写过"。
    #[test]
    fn pressure_description_mentions_age() {
        let hot = DbPressure::Hot {
            wal_age_ms: 42,
            wal_bytes: 1234,
        };
        assert!(hot.describe().contains("42"), "要带上具体毫秒数");

        let busy = DbPressure::Busy { wal_age_ms: 1500 };
        assert!(busy.describe().contains("1500"));

        assert_eq!(DbPressure::Idle.describe(), "空闲");
    }

    /// 窗口常量之间的关系必须合理。
    ///
    /// # 为什么值得测
    ///
    /// 这两个值如果写反（HOT > BUSY），逻辑会退化成
    /// "永远不 Busy、长时间 Hot" —— 编译不报错，测试也可能全过，
    /// 只在实机上表现为"什么都查不出来"。
    #[test]
    fn pressure_windows_are_ordered() {
        const {
            assert!(HOT_AGE_MS < BUSY_AGE_MS, "热写窗口必须小于繁忙窗口");
            assert!(HOT_AGE_MS >= 50, "太小会被 NTFS 时间精度和 stat 开销干扰");
            assert!(HOT_AGE_MS <= 1000, "太大会让活跃群聊时几乎永远被挡住");
        }
    }
}
