//! 跨进程「自动回复单运行实例」租约。
//!
//! 互斥锁（内核命名 Mutex）是唯一权威判据；旁边的 JSON 文件只记录「谁在持有」，供报错时
//! 告诉用户该去关哪个进程。进程被强杀时内核自动释放互斥锁并把下一次等待标记为
//! `WAIT_ABANDONED`（仍算拿到锁），绝不会出现「进程死了锁还在」的死锁。

use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// 生成默认作用域的互斥锁名。`Local\` 限定在当前登录会话内，不需要管理员权限。
pub fn mutex_name_for(tag: &str) -> String {
    format!("Local\\WxLink.Bot.Runner.{tag}")
}

/// FNV-1a 32 位哈希的 8 位 hex：纯函数、无外部依赖（core 不能依赖 wxlink-ipc 取用户名哈希）。
fn fnv1a_32_hex(text: &str) -> String {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in text.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    format!("{hash:08x}")
}

/// 按用户名 + 域算稳定短标签：同一台机器不同登录用户的 bot 互不影响，同一用户跨进程共享。
pub fn current_user_tag() -> String {
    let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".into());
    let domain = std::env::var("USERDOMAIN").unwrap_or_default();
    fnv1a_32_hex(&format!("{domain}\\{user}"))
}

/// 解析持有者说明 JSON，产出给人看的一行描述。
pub fn parse_holder_desc(json_text: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json_text).ok()?;
    let pid = v.get("pid").and_then(serde_json::Value::as_u64)?;
    let kind = v
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown");
    Some(format!("kind={kind}, pid={pid}"))
}

fn sanitize_tag(tag: &str) -> String {
    let cleaned: String = tag
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "empty".to_string()
    } else {
        cleaned
    }
}

fn scoped_mutex_tag(scope_tag: &str) -> String {
    format!("test-{}", sanitize_tag(scope_tag))
}

fn default_holder_path() -> PathBuf {
    std::env::temp_dir().join(format!("wxlink-bot-runner-{}.json", current_user_tag()))
}

fn scoped_holder_path(scope_tag: &str, dir: &Path) -> PathBuf {
    dir.join(format!(
        "wxlink-bot-runner-{}.json",
        scoped_mutex_tag(scope_tag)
    ))
}

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn read_holder_desc(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    parse_holder_desc(&text)
}

fn write_holder_file(path: &Path, kind: &str) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let body = serde_json::json!({
        "pid": std::process::id(),
        "kind": kind,
        "started_at": unix_now_secs(),
    })
    .to_string();
    // 先写临时文件再 rename，避免另一个没抢到锁的进程读到半截 JSON 而误报「未知持有者」。
    let tmp = path.with_extension(format!("json.tmp-{}", std::process::id()));
    if std::fs::write(&tmp, &body).is_ok() {
        if std::fs::rename(&tmp, path).is_ok() {
            return;
        }
        let _ = std::fs::remove_file(&tmp);
    }
    if let Err(e) = std::fs::write(path, body) {
        tracing::warn!(path = %path.display(), "写 bot 租约持有者说明失败（不影响互斥锁本身）: {e}");
    }
}

/// 默认（生产）持有者描述：只在确认没抢到互斥锁后读取。
pub fn describe_default_holder() -> String {
    read_holder_desc(&default_holder_path())
        .unwrap_or_else(|| "未知持有者（租约锁被占用，可能正在启动或退出）".to_string())
}

/// 测试作用域（指定目录）的持有者描述。
pub fn describe_scoped_holder(scope_tag: &str, dir: &Path) -> String {
    read_holder_desc(&scoped_holder_path(scope_tag, dir))
        .unwrap_or_else(|| "未知持有者（租约锁被占用，可能正在启动或退出）".to_string())
}

/// 按 `test_scope` 选择读取默认或测试临时目录下的持有者描述。
pub fn describe_holder_for(test_scope: Option<&str>) -> String {
    match test_scope {
        Some(scope) => describe_scoped_holder(scope, &std::env::temp_dir()),
        None => describe_default_holder(),
    }
}

pub struct BotRunnerLease {
    #[cfg(windows)]
    handle: windows::Win32::Foundation::HANDLE,
    #[cfg(windows)]
    holder_path: PathBuf,
    #[cfg(windows)]
    owner_pid: u32,
    // Windows 互斥锁有线程所有权：ReleaseMutex 必须由拿到锁的同一个线程调用。
    // 带 PhantomData<Rc<()>> 让本类型 !Send，编译期禁止把租约移到别的线程去 Drop，
    // 杜绝「ReleaseMutex 在非持有线程失败、锁一直滞留到进程退出」的坑。
    _not_send: PhantomData<Rc<()>>,
}

#[cfg(windows)]
impl BotRunnerLease {
    /// 抢锁。`test_scope` 为 `None` 时用生产默认锁名；为 `Some` 时用隔离的测试锁名与临时目录。
    pub fn try_acquire(kind: &str, test_scope: Option<&str>) -> Result<Option<Self>, String> {
        match test_scope {
            Some(scope) => Self::try_acquire_scoped(kind, scope, &std::env::temp_dir()),
            None => Self::try_acquire_default(kind),
        }
    }

    pub fn try_acquire_default(kind: &str) -> Result<Option<Self>, String> {
        Self::acquire_at(
            kind,
            &mutex_name_for(&current_user_tag()),
            default_holder_path(),
        )
    }

    /// 测试或隔离作用域专用：锁名和持有者文件都带测试后缀，绝不碰生产默认租约。
    pub fn try_acquire_scoped(
        kind: &str,
        scope_tag: &str,
        temp_dir: &Path,
    ) -> Result<Option<Self>, String> {
        Self::acquire_at(
            kind,
            &mutex_name_for(&scoped_mutex_tag(scope_tag)),
            scoped_holder_path(scope_tag, temp_dir),
        )
    }

    fn acquire_at(
        kind: &str,
        mutex_name: &str,
        holder_path: PathBuf,
    ) -> Result<Option<Self>, String> {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::{
            CloseHandle, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
        };
        use windows::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};

        let name_w: Vec<u16> = mutex_name
            .encode_utf16()
            .chain(std::iter::once(0u16))
            .collect();
        // bInitialOwner=false：创建句柄和获得所有权分开，由下面的 WaitForSingleObject(0) 裁决。
        let handle = unsafe { CreateMutexW(None, false, PCWSTR(name_w.as_ptr())) }
            .map_err(|e| format!("创建 bot 互斥锁失败（{mutex_name}）: {e}"))?;

        let waited = unsafe { WaitForSingleObject(handle, 0) };
        if waited == WAIT_OBJECT_0 || waited == WAIT_ABANDONED {
            write_holder_file(&holder_path, kind);
            Ok(Some(Self {
                handle,
                holder_path,
                owner_pid: std::process::id(),
                _not_send: PhantomData,
            }))
        } else if waited == WAIT_TIMEOUT {
            // 别人持有：只关句柄，绝不 ReleaseMutex（不属于自己的锁）。
            unsafe {
                let _ = CloseHandle(handle);
            }
            Ok(None)
        } else {
            unsafe {
                let _ = CloseHandle(handle);
            }
            Err(format!(
                "等待 bot 互斥锁失败（{mutex_name}，返回码 0x{:08x}）",
                waited.0
            ))
        }
    }
}

#[cfg(windows)]
impl Drop for BotRunnerLease {
    fn drop(&mut self) {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::ReleaseMutex;

        // 趁自己仍持有互斥锁时清理持有者文件：此时别的进程不可能在写它，
        // 先 ReleaseMutex 再删文件才会和刚抢到锁的新持有者产生删错文件的竞态。
        if read_holder_desc(&self.holder_path).is_some() {
            let ours = std::fs::read_to_string(&self.holder_path)
                .ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                .and_then(|v| v.get("pid").and_then(serde_json::Value::as_u64))
                == Some(u64::from(self.owner_pid));
            if ours {
                let _ = std::fs::remove_file(&self.holder_path);
            }
        }
        unsafe {
            let _ = ReleaseMutex(self.handle);
            let _ = CloseHandle(self.handle);
        }
    }
}

#[cfg(not(windows))]
impl BotRunnerLease {
    pub fn try_acquire(kind: &str, test_scope: Option<&str>) -> Result<Option<Self>, String> {
        let _ = (kind, test_scope);
        Err("跨进程 bot 租约仅支持 Windows".into())
    }

    pub fn try_acquire_default(kind: &str) -> Result<Option<Self>, String> {
        Self::try_acquire(kind, None)
    }

    pub fn try_acquire_scoped(
        kind: &str,
        scope_tag: &str,
        temp_dir: &Path,
    ) -> Result<Option<Self>, String> {
        let _ = (kind, scope_tag, temp_dir);
        Err("跨进程 bot 租约仅支持 Windows".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_tag_is_stable_8_hex_and_mutex_name_scoped() {
        let tag = current_user_tag();
        assert_eq!(tag.len(), 8);
        assert!(tag.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(fnv1a_32_hex("DOMAIN\\alice"), fnv1a_32_hex("DOMAIN\\alice"));
        assert_ne!(fnv1a_32_hex("DOMAIN\\alice"), fnv1a_32_hex("DOMAIN\\bob"));
        assert_eq!(
            mutex_name_for("abcd1234"),
            "Local\\WxLink.Bot.Runner.abcd1234"
        );
        // 测试互斥名和生产默认名绝不相同。
        assert_ne!(
            mutex_name_for(&scoped_mutex_tag("abcd1234")),
            mutex_name_for("abcd1234")
        );
    }

    #[test]
    fn holder_desc_parses_kind_and_pid() {
        assert_eq!(
            parse_holder_desc(r#"{"pid":12345,"kind":"standalone","started_at":1700000000}"#),
            Some("kind=standalone, pid=12345".to_string())
        );
        assert_eq!(
            parse_holder_desc(r#"{"pid":7}"#),
            Some("kind=unknown, pid=7".to_string())
        );
        assert_eq!(parse_holder_desc("not json"), None);
        assert_eq!(parse_holder_desc(r#"{"kind":"x"}"#), None);
    }

    #[cfg(windows)]
    #[test]
    fn lease_excludes_other_threads_and_releases_cleanly_on_drop() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let scope = format!(
            "unit-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        );
        let dir = std::env::temp_dir().join(format!("wxlink-lease-test-{}", scope));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 租约必须在创建它的线程内持有与 Drop（!Send 编译期保证），测试里用 channel 把结果传回来。
        let lease = BotRunnerLease::try_acquire_scoped("engine", &scope, &dir)
            .unwrap()
            .expect("首次获取测试租约必须成功");
        let desc = describe_scoped_holder(&scope, &dir);
        assert!(desc.contains("kind=engine"), "{desc}");
        assert!(desc.contains(&std::process::id().to_string()), "{desc}");

        let (tx, rx) = std::sync::mpsc::channel();
        let s2 = scope.clone();
        let d2 = dir.clone();
        let handle = std::thread::spawn(move || {
            // 主线程持有锁期间，另一个线程抢同名锁必须拿到 Ok(None)（Windows 同线程才可重入）。
            let r = BotRunnerLease::try_acquire_scoped("standalone", &s2, &d2);
            let _ = tx.send(matches!(r, Ok(None)));
        });
        assert!(
            rx.recv().unwrap(),
            "别的线程在主线程持锁时绝不能拿到同一租约"
        );
        handle.join().unwrap();

        drop(lease);
        assert!(
            !scoped_holder_path(&scope, &dir).exists(),
            "Drop 释放租约后应清理自己的持有者说明文件"
        );

        // 释放后别的线程能拿到锁，并在它自己的线程内 Drop 释放。
        let (tx2, rx2) = std::sync::mpsc::channel();
        let s3 = scope.clone();
        let d3 = dir.clone();
        let handle2 = std::thread::spawn(move || {
            let got = BotRunnerLease::try_acquire_scoped("standalone", &s3, &d3)
                .unwrap()
                .is_some();
            let _ = tx2.send(got);
        });
        assert!(rx2.recv().unwrap(), "主线程释放后，其他线程应当能拿到租约");
        handle2.join().unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }
}
