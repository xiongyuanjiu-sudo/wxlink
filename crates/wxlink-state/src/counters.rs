//! 共享计数原子读写：单文件自定义路径加锁替换；生产共享路径额外在旧 `%TEMP%` 锁协议下同步镜像。
use serde::{de::DeserializeOwned, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) trait CounterMerge: DeserializeOwned + Serialize + Default {
    /// 消费双镜像状态做原地合并；`keep_secs` 为调用方账本保留窗口（None 走限流默认 24h 合并口径）。
    fn merge_owned(a: Self, b: Self, now_unix: f64, keep_secs: Option<f64>) -> Self;
}

impl CounterMerge for u32 {
    fn merge_owned(a: Self, b: Self, _now_unix: f64, _keep_secs: Option<f64>) -> Self {
        a.max(b)
    }
}

fn now_unix_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub(crate) fn legacy_mirror_for(path: &Path) -> Option<PathBuf> {
    if path == wxlink_paths::quota_file() {
        Some(wxlink_paths::legacy_quota_file())
    } else if path == wxlink_paths::rate_state_file() {
        Some(wxlink_paths::legacy_rate_state_file())
    } else {
        None
    }
}

fn prepare_parent(dir: &Path) -> io::Result<()> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    if dir == wxlink_paths::shared_state_dir() {
        wxlink_common::win_acl::ensure_private_dir_all(dir)
    } else {
        fs::create_dir_all(dir)
    }
}

/// 同一事务内同一目录只 ensure 一次，避免锁准备与原子写重复收紧目录 DACL。
fn prepare_parent_once(dir: &Path, prepared: &mut Vec<PathBuf>) -> io::Result<()> {
    if dir.as_os_str().is_empty() || prepared.iter().any(|d| d == dir) {
        return Ok(());
    }
    prepare_parent(dir)?;
    prepared.push(dir.to_path_buf());
    Ok(())
}

fn lock_exclusive(path: &Path, prepared: &mut Vec<PathBuf>) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        prepare_parent_once(parent, prepared)?;
    }
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    f.lock()?;
    Ok(f)
}

/// 只读共享锁只打开已经存在的 `.lock` 文件；不存在时不创建任何文件。
/// 读-读之间用共享锁并发，不与其它快照互斥；与写路径的独占锁仍互斥。
fn lock_existing_shared_if_any(path: &Path) -> io::Result<Option<File>> {
    let lock_path = path.with_extension("lock");
    let f = match OpenOptions::new().read(true).write(true).open(&lock_path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    f.lock_shared()?;
    Ok(Some(f))
}

fn write_atomic(path: &Path, bytes: &[u8], prepared: &mut Vec<PathBuf>) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        prepare_parent_once(parent, prepared)?;
    }
    let tmp = path.with_extension(format!(
        "{}.{}.tmp",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let write_result = (|| -> io::Result<()> {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(bytes)?;
        drop(f);
        wxlink_common::win_acl::restrict_private_dacl(&tmp)?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_result
}

fn read_opt<T: DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(io::Error::from),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn combine<T: CounterMerge>(
    legacy: Option<T>,
    canonical: Option<T>,
    merge_keep_secs: Option<f64>,
) -> T {
    match (legacy, canonical) {
        (Some(l), Some(c)) => T::merge_owned(l, c, now_unix_f64(), merge_keep_secs),
        (Some(l), None) => l,
        (None, Some(c)) => c,
        (None, None) => T::default(),
    }
}

pub fn read<T: CounterMerge>(path: &Path) -> io::Result<T> {
    let legacy = legacy_mirror_for(path);
    read_paired(path, legacy.as_deref())
}

pub(crate) fn read_paired<T: CounterMerge>(path: &Path, legacy: Option<&Path>) -> io::Result<T> {
    // 只打开已存在的锁文件（绝不 create 新建）；锁顺序与写入路径一致：先旧锁后新锁。
    let _legacy_lock = match legacy {
        Some(l) => lock_existing_shared_if_any(l)?,
        None => None,
    };
    let _canon_lock = lock_existing_shared_if_any(path)?;
    let l_state = match legacy {
        Some(l) => read_opt(l)?,
        None => None,
    };
    match legacy {
        Some(_) => Ok(combine(l_state, read_opt(path)?, None)),
        None => Ok(read_opt(path)?.unwrap_or_default()),
    }
}

pub fn snapshot<T: CounterMerge>(path: &Path) -> T {
    read(path).unwrap_or_else(|e| {
        tracing::warn!("读取计数 {} 失败，暂按默认值处理：{e}", path.display());
        T::default()
    })
}

pub fn update<T: CounterMerge>(path: &Path, change: impl FnOnce(&mut T)) -> io::Result<()> {
    let legacy = legacy_mirror_for(path);
    update_paired(path, legacy.as_deref(), change)
}

pub(crate) fn update_paired<T: CounterMerge>(
    path: &Path,
    legacy: Option<&Path>,
    change: impl FnOnce(&mut T),
) -> io::Result<()> {
    update_paired_window(path, legacy, None, |st| {
        change(st);
        true
    })
    .map(|_| ())
}

/// 闭包返回 `false` 表示未产生需要落盘的变更：直接跳过序列化与双镜像原子写。
pub(crate) fn update_dirty<T: CounterMerge>(
    path: &Path,
    change: impl FnOnce(&mut T) -> bool,
) -> io::Result<bool> {
    let legacy = legacy_mirror_for(path);
    update_paired_window(path, legacy.as_deref(), None, change)
}

/// 带合并窗口的脏标记更新：合并双镜像时即按 `merge_keep_secs` 过滤，
/// 避免另一份旧镜像把已裁剪的超窗时间戳在下次写入时重新并回。
pub(crate) fn update_dirty_window<T: CounterMerge>(
    path: &Path,
    merge_keep_secs: f64,
    change: impl FnOnce(&mut T) -> bool,
) -> io::Result<bool> {
    let legacy = legacy_mirror_for(path);
    update_paired_window(path, legacy.as_deref(), Some(merge_keep_secs), change)
}

pub(crate) fn update_paired_window<T: CounterMerge>(
    path: &Path,
    legacy: Option<&Path>,
    merge_keep_secs: Option<f64>,
    change: impl FnOnce(&mut T) -> bool,
) -> io::Result<bool> {
    // 锁顺序固定：先旧 %TEMP% 锁（与未升级旧进程完全同名同路径），后新持久锁；永不反向获取。
    let mut prepared_dirs = Vec::new();
    let _legacy_lock = match legacy {
        Some(l) => Some(lock_exclusive(
            &l.with_extension("lock"),
            &mut prepared_dirs,
        )?),
        None => None,
    };
    let _canon_lock = lock_exclusive(&path.with_extension("lock"), &mut prepared_dirs)?;

    let l_state: Option<T> = match legacy {
        Some(l) => read_opt(l)?,
        None => None,
    };
    let mut state: T = combine(l_state, read_opt(path)?, merge_keep_secs);
    if !change(&mut state) {
        return Ok(false);
    }
    let bytes = serde_json::to_vec(&state)?;
    // 先写旧锁同目录的镜像再写持久主本；两边都在同两把锁保护下，崩溃任一点下次 merge 都能收敛。
    if let Some(l) = legacy {
        write_atomic(l, &bytes, &mut prepared_dirs)?;
    }
    write_atomic(path, &bytes, &mut prepared_dirs)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    #[test]
    fn unreadable_json_is_preserved_and_lock_is_released() {
        let dir = std::env::temp_dir().join(format!("counter-errors-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("usage.json");
        fs::write(&path, b"{").unwrap();
        assert!(update(&path, |n: &mut u32| *n += 1).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"{");
        fs::write(&path, b"3").unwrap();
        update(&path, |n: &mut u32| *n += 1).unwrap();
        assert_eq!(snapshot::<u32>(&path), 4);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn paired_migration_and_mirror_survive_temp_deletion_without_double_counting() {
        let dir = std::env::temp_dir().join(format!("counter-paired-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let canon = dir.join("persist").join("u.json");
        let legacy = dir.join("temp-mirror.json");
        fs::write(&legacy, b"7").unwrap();

        update_paired(&canon, Some(&legacy), |n: &mut u32| *n += 1).unwrap();
        assert_eq!(
            fs::read(&canon).unwrap(),
            serde_json::to_vec(&8_u32).unwrap()
        );
        assert_eq!(read_paired::<u32>(&canon, Some(&legacy)).unwrap(), 8);

        // 模拟外部工具清空 %TEMP% 旧文件：持久主本仍在，读与写都不丢。
        fs::remove_file(&legacy).unwrap();
        assert_eq!(read_paired::<u32>(&canon, Some(&legacy)).unwrap(), 8);
        update_paired(&canon, Some(&legacy), |n: &mut u32| *n += 2).unwrap();
        assert_eq!(fs::read_to_string(&legacy).unwrap(), "10");

        // 模拟未升级旧进程只改旧文件：下一次新进程 merge 能合并增量且不重复累加已有值。
        fs::write(&legacy, b"12").unwrap();
        update_paired(&canon, Some(&legacy), |n: &mut u32| *n += 1).unwrap();
        assert_eq!(read_paired::<u32>(&canon, Some(&legacy)).unwrap(), 13);
        assert_eq!(fs::read_to_string(&legacy).unwrap(), "13");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_never_creates_lock_or_state_file() {
        let dir = std::env::temp_dir().join(format!("counter-readonly-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let canon = dir.join("u.json");
        let legacy = dir.join("legacy.json");
        assert_eq!(read_paired::<u32>(&canon, Some(&legacy)).unwrap(), 0);
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            0,
            "只读不得创建任何文件"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_threads_under_one_lock_serialize_increments() {
        let dir = std::env::temp_dir().join(format!("counter-threads-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = Arc::new(dir.join("n.json"));
        let barrier = Arc::new(Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let p = path.clone();
                let b = barrier.clone();
                std::thread::spawn(move || {
                    b.wait();
                    for _ in 0..25 {
                        update(&p, |n: &mut u32| *n += 1).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(snapshot::<u32>(&path), 200);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_dirty_false_skips_write_and_true_writes_atomically() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("counter-dirty-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("n.json");

        update(&path, |n: &mut u32| *n = 7).unwrap();
        let bytes_before = fs::read(&path).unwrap();
        let mtime_before = fs::metadata(&path).unwrap().modified().unwrap();
        // 拉开文件时间戳精度间隔：若 dirty=false 仍误写盘，mtime 与字节都会暴露。
        std::thread::sleep(std::time::Duration::from_millis(30));

        let wrote_false = update_dirty(&path, |n: &mut u32| {
            *n = 999;
            false
        })
        .unwrap();
        assert!(!wrote_false);
        assert_eq!(fs::read(&path).unwrap(), bytes_before);
        assert_eq!(
            fs::metadata(&path).unwrap().modified().unwrap(),
            mtime_before
        );
        assert_eq!(snapshot::<u32>(&path), 7);

        let wrote_true = update_dirty(&path, |n: &mut u32| {
            *n += 5;
            true
        })
        .unwrap();
        assert!(wrote_true);
        assert_eq!(fs::read_to_string(&path).unwrap(), "12");
        assert_eq!(read::<u32>(&path).unwrap(), 12);
        assert_eq!(snapshot::<u32>(&path), 12);

        let _ = fs::remove_dir_all(&dir);
    }
}
