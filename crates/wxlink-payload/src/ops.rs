//! payload 里执行的具体操作。

use std::sync::Arc;

use serde_json::json;

use wxlink_probe::data::{conn, query};
use wxlink_probe::payload_ipc as ipc;
use wxlink_probe::payload_ipc::{Op, Request};
use wxlink_probe::profile::{Profile, ProfileSet};
use wxlink_probe::{Result, WxError};

/// 句柄缓存 —— 避免每次都扫微信内存。
///
/// # 为什么能缓存
///
/// `discover` 要遍历约 4GB 内存找 sqlite3 句柄，
/// 单次耗时 1.5 秒、消耗微信 0.49 秒 CPU（33% 占用）。
/// 而句柄地址在微信运行期间**基本不变**。
///
/// # 关键坑：必须写到文件
///
/// 第一版用静态变量缓存，**完全没生效** ——
/// 因为每次注入都是全新的 DLL 实例，静态变量不共享。
///
/// 现在写到 %TEMP%\wxlink-handles.json，跨注入共享。
fn handles_cache_path() -> std::path::PathBuf {
    std::env::temp_dir().join("wxlink-handles.json")
}

/// 缓存格式：[(库名, 句柄地址, 库路径)]
#[derive(serde::Serialize, serde::Deserialize)]
struct CachedHandle {
    basename: String,
    ptr: usize,
    path: String,
}

const CACHE_TTL_SECS: u64 = 60;

/// 常驻模式下的进程内缓存。
///
/// # 为什么值得缓存
///
/// 单次注入模式下每个 DLL 实例都活不过一个请求，缓存毫无意义（所以
/// 原来只有落盘的句柄缓存，给跨注入复用）。常驻模式下泵线程活几小时，
/// 缓存才有价值：
///
/// | 东西 | 重建一次的成本 |
/// |---|---|
/// | `SqliteApi`（从 Weixin.dll 读 12 个函数指针）| 微秒级，但不该每轮做 |
/// | `Discovery`（扫微信 4GB 内存找 sqlite 句柄）| **300~450ms**，还要让微信执行我们的代码 |
///
/// 实测：`discover` 每次 400ms 左右、扫 400 多个候选句柄、对每个候选调
/// 一次 `call_errcode` 和一次 `PRAGMA database_list`。这是整个项目里
/// 对微信侵入性最强的操作 —— 缓存它比优化任何 SQL 都值。
///
/// # 为什么不再按 60 秒强制重扫
///
/// 句柄不是永久的：微信可能关闭某个库、或者重新打开（今早 09:09 / 09:29
/// 就发生过 message_3.db 被关掉后重开）。句柄失效后继续用就是
/// 在野指针上调用函数 —— 这正是 2026-11-12 早上那类访问违例的来源。
///
/// 但按时间强制重扫本身也增加风险：真实 15 分钟测试捕获的访问违例中，就有一次
/// 紧跟在“缓存过期→重新 discover”之后。现在常驻缓存不按时间丢弃，而是每次取用前
/// 对整份句柄表做健康检查：
/// - 全部仍可用就继续用，不再每 60 秒扫一遍微信约 4GB 内存；
/// - 任一失效就丢弃缓存并重新 discover；
/// - 健康检查或查询若被 SEH 接住，`execute_safe` 会立即丢弃缓存，宿主随后重试时
///   必须重新 discover，不能继续拿可疑的旧句柄表。
///
/// 这只能降低触发概率，不能证明长期缓存安全：微信可能在任何两次调用之间关闭
/// 一个库，健康检查本身也可能正好碰到野指针。因此实验后端仍然不推荐正式启用。
static DISCOVERY_CACHE: std::sync::Mutex<Option<CachedDiscovery>> = std::sync::Mutex::new(None);
/// 宿主每次真实请求带来的已校验 `profiles_dir`（泵自卸时没有 `Request` 也能找回正确目录，绝不靠临时目录向上猜）。
static PROFILES_DIR_CACHE: std::sync::Mutex<Option<std::path::PathBuf>> =
    std::sync::Mutex::new(None);

/// Profile 配置缓存：按 (path, len, mtime) 复用 Arc<Profile>。
///
/// 防撤回心跳每 0.3s 一次 RecallGuardDrain 都会走 find_profile；不缓存时每秒 4~10 次
/// 重复读盘并 toml::from_str 解析整份 TOML。锁只在比对/替换 Arc 瞬间持有，
/// 绝不跨文件 I/O、TOML 解析、Qt FFI 或 SEH 调用（SEH 退栈跳过 Drop 会永久死锁）。
static PROFILE_CACHE: std::sync::OnceLock<std::sync::Mutex<Option<CachedProfile>>> =
    std::sync::OnceLock::new();

struct CachedProfile {
    path: std::path::PathBuf,
    len: u64,
    mtime: Option<std::time::SystemTime>,
    profile: Arc<Profile>,
}

impl CachedProfile {
    fn matches(
        &self,
        path: &std::path::Path,
        len: u64,
        mtime: Option<std::time::SystemTime>,
    ) -> bool {
        self.path.as_path() == path && self.len == len && self.mtime == mtime
    }
}

struct CachedDiscovery {
    at: std::time::Instant,
    d: conn::Discovery,
}

/// # 安全性
///
/// 健康检查本身也必须在 SEH 保护下 —— 句柄可能在任何时刻失效。
/// `call_errcode` 是外部函数指针，调用它等于在微信进程里执行代码，
/// 传入的指针如果已经野了就是访问违例。
/// 这里靠 `execute_safe` 外层的 SEH 兜住整个 `ops::execute`，
/// 所以这一层不需要再包一次。
/// 验证整份句柄清单中的**每一个**句柄都仍然有效。
///
/// 只探第一个句柄会漏掉其他库被微信关掉/重开的情况（如 `message_3.db` 重建）。
fn all_handles_alive(api: &conn::SqliteApi, dbs: &[conn::DbHandle]) -> bool {
    !dbs.is_empty()
        && dbs.iter().all(|h| {
            let ec = unsafe { api.call_errcode(h.ptr) };
            ec == 0 || ec == 21
        })
}

/// 使常驻模式下的进程内句柄缓存失效，下一次查询将重新扫内存。
pub(crate) fn invalidate_discovery_cache() {
    let mut guard = match DISCOVERY_CACHE.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    *guard = None;
}

fn write_handles_cache(dbs: &[conn::DbHandle]) {
    let handles: Vec<CachedHandle> = dbs
        .iter()
        .map(|h| CachedHandle {
            basename: h.basename().to_string(),
            ptr: h.ptr,
            path: h.path.clone(),
        })
        .collect();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let payload = serde_json::json!({ "ts": now, "handles": handles });
    if let Ok(s) = serde_json::to_string(&payload) {
        let cache_path = handles_cache_path();
        let tmp = cache_path.with_extension("json.tmp");
        if std::fs::write(&tmp, s).is_ok() && std::fs::rename(&tmp, &cache_path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// 拿一份可用的句柄列表，优先用缓存。
///
/// # 为什么锁绝对不能跨越 SEH / FFI 调用
///
/// 本函数运行在外层 `seh::protect` 之内。若握着 `DISCOVERY_CACHE.lock()` 去调
/// `api.call_errcode` 或 `conn::discover`，一旦微信触发访问违例被 SEH 接住，
/// Rust 不会执行 `MutexGuard::drop()`，后续所有常驻请求都会在 `lock()` 上永久死锁。
/// 因此只在读取快照和写回结果的两瞬间短暂持锁。
fn get_cached_dbs(api: &conn::SqliteApi, vfs: usize) -> Result<conn::Discovery> {
    let snapshot = {
        let guard = match DISCOVERY_CACHE.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.as_ref().map(|c| (c.at, c.d.dbs.clone()))
    };

    if let Some((at, dbs)) = snapshot {
        if all_handles_alive(api, &dbs) {
            crate::logv(&format!(
                "[常驻] 句柄缓存命中（{} 个库，{}ms 前扫的）",
                dbs.len(),
                at.elapsed().as_millis()
            ));
            return Ok(conn::Discovery {
                regions_scanned: 0,
                candidates: 0,
                dbs,
            });
        }
        invalidate_discovery_cache();
        crate::log("[常驻] 句柄健康检查未通过，重新 discover");
    } else {
        crate::log("[常驻] 尚无句柄缓存，重新 discover");
    }

    let t = std::time::Instant::now();
    let d = conn::discover(api, vfs, 40)?;
    crate::log(&format!(
        "[常驻] discover 完成：{} 个库，耗时 {:?}",
        d.dbs.len(),
        t.elapsed()
    ));
    write_handles_cache(&d.dbs);

    let cached_dbs = d.dbs.clone();
    let mut guard = match DISCOVERY_CACHE.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    *guard = Some(CachedDiscovery {
        at: std::time::Instant::now(),
        d: conn::Discovery {
            regions_scanned: d.regions_scanned,
            candidates: d.candidates,
            dbs: cached_dbs,
        },
    });

    Ok(d)
}

/// 单个库的查询前闸门：微信正在大量写这个库时**拒绝读**。
///
/// # 为什么要在 payload 里做，而不是在宿主里做
///
/// 宿主当然也能 stat `-wal` 文件（`walwatch::pressure` 就是纯文件系统操作）。
/// 但这里必须补一道**就近**的检查，因为：
///
/// 1. 宿主检查完到 payload 真正执行之间有个窗口（写请求 → 注入/泵线程调度
///    → 执行）。常驻模式下这个窗口是毫秒级，单次模式下是上百毫秒。
/// 2. payload 手里有句柄列表（知道库的**绝对路径**），
///    宿主只有 basename。用绝对路径 stat 更准。
///
/// # 为什么拒绝而不是等待
///
/// 等待会把一次查询拖成几十秒 —— 上层的超时（45 秒看门狗、
/// 90 秒宿主）会先触发，用户看到的是"超时"，比"跳过"更难理解。
///
/// 而且读库失败是**可以重试**的（下一次轮询还会来），
/// 拖长反而挤占后续请求。
///
/// 返回 `Some(错误说明)` 表示应当拒绝这次查询。
fn pressure_gate(h: &conn::DbHandle) -> Option<String> {
    // 只有真实文件路径才能 stat。-wal 不存在时 pressure 返回 Idle，无害。
    let p = wxlink_sqlite_guard::walwatch::pressure(std::path::Path::new(&h.path));
    if p.may_read() {
        // Busy 也允许读，但记一条 —— 出问题时能看出"当时库在忙"
        if !matches!(p, wxlink_sqlite_guard::walwatch::DbPressure::Idle) {
            crate::logv(&format!("{} 写入压力: {}", h.basename(), p.describe()));
        }
        return None;
    }
    let msg = format!(
        "{} 正在被微信大量写入（{}），本次跳过以免干扰。—— 请稍后重试",
        h.basename(),
        p.describe()
    );
    crate::log(&msg);
    Some(msg)
}

fn get_dbs(api: &conn::SqliteApi, vfs: usize) -> Result<conn::Discovery> {
    // ★ 常驻模式优先走**进程内**缓存。
    //
    // 单次模式用不了这个（DLL 实例活不过一个请求），但常驻模式下
    // 泵线程能活几小时 —— 这时重复 discover 纯属浪费，而且
    // discover 是侵入性最强的操作（扫 4GB 内存、对 400 多个候选
    // 调微信的 sqlite 函数）。
    //
    // 两套缓存的关系：
    // - 进程内（这里）：常驻模式用，零 IO、零解析
    // - 落盘（下面）：单次模式用，跨注入共享
    //
    // 常驻模式下如果还用落盘缓存，每 60 秒就要读+解析一次 JSON，
    // 而进程内缓存连这一步都省了。
    if ipc::paths::resident_flag().is_file() {
        return get_cached_dbs(api, vfs);
    }

    let cache_path = handles_cache_path();

    // 尝试从文件读缓存
    if let Ok(text) = std::fs::read_to_string(&cache_path) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
            let age = v.get("ts").and_then(|x| x.as_u64()).unwrap_or(0);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            if now.saturating_sub(age) < CACHE_TTL_SECS {
                if let Ok(list) = serde_json::from_value::<Vec<CachedHandle>>(
                    v.get("handles").cloned().unwrap_or(serde_json::Value::Null),
                ) {
                    if !list.is_empty() {
                        let dbs: Vec<conn::DbHandle> = list
                            .into_iter()
                            .map(|h| conn::DbHandle {
                                ptr: h.ptr,
                                path: h.path,
                            })
                            .collect();
                        // 验证全部缓存句柄都有效，避免部分库重开后留下野指针
                        if all_handles_alive(api, &dbs) {
                            crate::log(&format!("句柄缓存命中（{} 个库）", dbs.len()));
                            return Ok(conn::Discovery {
                                regions_scanned: 0,
                                candidates: 0,
                                dbs,
                            });
                        } else {
                            crate::log("句柄缓存中有库已关闭，重扫");
                        }
                    }
                }
            }
        }
    }

    // 缓存无效，重新扫
    crate::log("句柄缓存未命中，重新 discover");
    let t_disc = std::time::Instant::now();
    let d = conn::discover(api, vfs, 40)?;
    crate::logv(&format!("discover 耗时 {:?}", t_disc.elapsed()));

    // 写缓存
    write_handles_cache(&d.dbs);

    Ok(d)
}

/// 获取库列表；若指定库名不在当前缓存中，先失效缓存再重扫一次（捕获新打开的分片库）。
fn get_dbs_for(
    api: &conn::SqliteApi,
    vfs: usize,
    wanted_db: Option<&str>,
) -> Result<conn::Discovery> {
    let d = get_dbs(api, vfs)?;
    if let Some(target) = wanted_db.filter(|s| !s.is_empty()) {
        let base_name = target.rsplit(['\\', '/']).next().unwrap_or(target);
        if !d.dbs.iter().any(|h| h.basename() == base_name) {
            if ipc::paths::resident_flag().is_file() {
                invalidate_discovery_cache();
            } else {
                let _ = std::fs::remove_file(handles_cache_path());
            }
            return get_dbs(api, vfs);
        }
    }
    Ok(d)
}

/// 解析 profiles 目录：优先宿主下发路径，其次 `WXLINK_PROFILES`，最后沿当前 DLL 祖先目录查找。
///
/// 不再硬编码开发机路径，且找不到时明确报错。
fn resolve_profiles_dir(req: &Request) -> Result<std::path::PathBuf> {
    if let Some(ref dir) = req.profiles_dir {
        if !dir.trim().is_empty() {
            let p = std::path::PathBuf::from(dir);
            if p.is_dir() {
                return Ok(p);
            }
        }
    }
    if let Ok(p) = std::env::var("WXLINK_PROFILES") {
        let path = std::path::PathBuf::from(p);
        if path.is_dir() {
            return Ok(path);
        }
    }
    if let Some(mut cur) = crate::self_module_dir() {
        for _ in 0..5 {
            let cand = cur.join("profiles");
            if cand.is_dir() {
                return Ok(cand);
            }
            if !cur.pop() {
                break;
            }
        }
    }
    Err(WxError::Other(
        "找不到 profiles 目录（宿主未提供 profiles_dir、未设置 WXLINK_PROFILES，且 DLL 附近也不存在 profiles/）".into(),
    ))
}

/// 严格按宿主已做 SHA256 校验后下发的 `profile_version` 查找，并核对当前 `Weixin.dll` 实际大小。
/// 禁止缺版本号或版本未命中时静默降级为 `find_by_size()` / `only()`。
fn find_profile(req: &Request) -> Result<Arc<Profile>> {
    let dir = resolve_profiles_dir(req)?;
    let size = current_dll_size();

    let Some(ref ver) = req.profile_version else {
        let known = ProfileSet::load_dir(&dir)
            .map(|s| s.known_versions())
            .unwrap_or_default();
        return Err(WxError::VersionMismatch {
            actual: format!(
                "请求缺少宿主 SHA256 校验后的 profile_version（Weixin.dll 大小={}）",
                size.map(|s| s.to_string()).unwrap_or_else(|| "未知".into()),
            ),
            known,
        });
    };

    // 优先直读主目标文件并按 (path, len, mtime) 查缓存；只有目标文件本身加载成功、
    // 内部版本与文件名一致且通过 dll_size 门禁的条目才入缓存。文件不存在、解析失败或
    // 内部版本不符时回退目录扫描，回退结果绝不写入主目标文件名义的缓存槽。
    let primary_hit = if !ver.is_empty() && !ver.contains(['\\', '/']) && !ver.contains("..") {
        let primary = dir.join(format!("{ver}.toml"));
        if primary.is_file() {
            let cache = PROFILE_CACHE.get_or_init(|| std::sync::Mutex::new(None));
            load_primary_cached(cache, &primary, ver, size)
        } else {
            None
        }
    } else {
        None
    };

    if let Some(p) = primary_hit {
        // 缓存命中与新鲜加载都再过一次 dll_size 门禁：缓存绝不豁免版本/大小安全校验。
        if size == Some(p.meta.dll_size) {
            return Ok(p);
        }
        let known = ProfileSet::load_dir(&dir)
            .map(|s| s.known_versions())
            .unwrap_or_default();
        return Err(WxError::VersionMismatch {
            actual: format!(
                "Weixin.dll 实际大小 {} 与宿主指定的版本 {ver} (期望 {}) 不一致",
                size.map(|s| s.to_string()).unwrap_or_else(|| "未知".into()),
                p.meta.dll_size
            ),
            known,
        });
    }

    // 回退分支：单次 find_profile 内只 load_dir 一次，错误提示的 known_versions 直接复用本次结果。
    let set = ProfileSet::load_dir(&dir)?;
    let Some(p) = set.find_by_version(ver).map(Arc::new) else {
        return Err(WxError::VersionMismatch {
            actual: format!(
                "宿主指定的 profile 版本 {ver} 在 {} 中不存在",
                dir.display()
            ),
            known: set.known_versions(),
        });
    };

    if size != Some(p.meta.dll_size) {
        return Err(WxError::VersionMismatch {
            actual: format!(
                "Weixin.dll 实际大小 {} 与宿主指定的版本 {ver} (期望 {}) 不一致",
                size.map(|s| s.to_string()).unwrap_or_else(|| "未知".into()),
                p.meta.dll_size
            ),
            known: set.known_versions(),
        });
    }

    Ok(p)
}

/// 主目标 <dir>/<ver>.toml 的带缓存加载。
///
/// 短锁内只做 (path, len, mtime) 纯内存比对并 Arc::clone；未命中放锁后才做 load_file 与解析，
/// 写回缓存前同样校验内部版本与 dll_size，确保后续命中不可能绕过原校验。
fn load_primary_cached(
    cache: &std::sync::Mutex<Option<CachedProfile>>,
    path: &std::path::Path,
    expected_ver: &str,
    expected_size: Option<u64>,
) -> Option<Arc<Profile>> {
    let md = std::fs::metadata(path).ok()?;
    if !md.is_file() {
        return None;
    }
    let len = md.len();
    let mtime = md.modified().ok();

    {
        let guard = match cache.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if let Some(c) = guard.as_ref() {
            if c.matches(path, len, mtime) && expected_size == Some(c.profile.meta.dll_size) {
                return Some(Arc::clone(&c.profile));
            }
        }
    }

    // 锁外文件 I/O 与 TOML 解析：任何失败或内部版本不符都交回上层走原目录回退，不写缓存。
    let cand = ProfileSet::load_file(path).ok()?;
    if cand.meta.weixin_version.as_str() != expected_ver {
        return None;
    }
    let arc = Arc::new(cand);
    if expected_size == Some(arc.meta.dll_size) {
        let mut guard = match cache.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        *guard = Some(CachedProfile {
            path: path.to_path_buf(),
            len,
            mtime,
            profile: Arc::clone(&arc),
        });
    }
    Some(arc)
}

/// 取当前已加载的 Weixin.dll 文件大小（进程内缓存，避免 RecallGuardDrain 每次轮询都 stat 200MB DLL）。
fn current_dll_size() -> Option<u64> {
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;

    static CACHED_DLL_SIZE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let cached = CACHED_DLL_SIZE.load(std::sync::atomic::Ordering::Relaxed);
    if cached != 0 {
        return Some(cached);
    }

    unsafe {
        let h: HMODULE = GetModuleHandleW(windows::core::w!("Weixin.dll")).ok()?;
        let mut buf = [0u16; 1024];
        let n = GetModuleFileNameW(h, &mut buf);
        if n == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..n as usize]);
        let len = std::fs::metadata(path).ok().map(|m| m.len())?;
        if len != 0 {
            CACHED_DLL_SIZE.store(len, std::sync::atomic::Ordering::Relaxed);
        }
        Some(len)
    }
}

pub fn execute(base: usize, req: &Request) -> Result<serde_json::Value> {
    if let Ok(d) = resolve_profiles_dir(req) {
        if let Ok(mut g) = PROFILES_DIR_CACHE.lock() {
            if g.as_ref() != Some(&d) {
                *g = Some(d);
            }
        }
    }
    // 卸载命令无需匹配 RVA/SQLite，确保常驻泵线程在任何版本状态下都能干净退出
    if matches!(&req.op, Op::Shutdown) {
        if !crate::reflective::is_reflective() {
            if let Ok(p) = find_profile(req) {
                let _ = crate::qt_ui::clear_all_badges(base, &p.qt);
            }
        }
        // 卸载前先在当前泵线程尝试还原 E8 拦截（即使还原失败也返回响应，外层 lib.rs 的卸载闸门会兜底保模块不卸）
        let hook_uninstalled = crate::recall_hook::shutdown_uninstall_report();
        crate::STOP.store(true, std::sync::atomic::Ordering::SeqCst);
        crate::log("收到 Op::Shutdown，已置停止标志");
        return Ok(
            json!({ "ok": true, "shutdown": true, "recall_hook_uninstalled": hook_uninstalled }),
        );
    }

    let t0 = std::time::Instant::now();
    let profile = find_profile(req)?;
    crate::logv(&format!("[t] find_profile {:?}", t0.elapsed()));

    // 发送链路不触碰 SQLite API 表，避免无谓读取与误报“SQLite 表未初始化”。
    if let Op::Send { wxid, text } = &req.op {
        use crate::log;
        use wxlink_probe::seh;
        use wxlink_probe::send::Sender;

        log(&format!(
            "profile={} 准备发送 -> {wxid} ({} 字节)",
            profile.meta.weixin_version,
            text.len()
        ));

        let sender = Sender::new(base, (*profile).clone());
        return match seh::protect(|| sender.send(wxid, text)) {
            Ok(Ok(seq)) => Ok(json!({ "ok": true, "seq": seq, "target": wxid })),
            Ok(Err(e)) => Err(e),
            Err(code) => Err(WxError::SendFailed(format!("发送时 SEH 异常 0x{code:X}"))),
        };
    }

    // Qt UI 与 Call-site 防撤回均不触碰 SQLite API 表，在 validate_sqlite 前早返回。
    match &req.op {
        Op::QtInspect {
            allow_unverified,
            limit,
            include_text,
        } => {
            return crate::qt_ui::inspect(
                base,
                &profile.qt,
                *allow_unverified,
                *limit,
                *include_text,
            );
        }
        Op::QtSyncBadges { badges } => {
            return crate::qt_ui::sync_badges(base, &profile.qt, badges);
        }
        Op::QtQueryChatRows => {
            return crate::qt_ui::query_chat_rows(base, &profile.qt);
        }
        Op::QtSyncEnhance { tags } => {
            return crate::qt_ui::sync_enhance(base, &profile.qt, tags);
        }
        Op::RecallGuardInstall {
            filter_session,
            dry_run,
        } => {
            if !crate::RESIDENT_PUMP_ACTIVE.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(WxError::Other(
                    "RecallGuardInstall 只允许在非反射常驻泵模式下安装（禁止单次注入自卸后留下悬空 E8）".to_string(),
                ));
            }
            return crate::recall_hook::install(base, &profile.recall, filter_session, *dry_run);
        }
        Op::RecallGuardUninstall => {
            let res = crate::recall_hook::uninstall();
            if !crate::reflective::is_reflective() {
                if let Ok(p) = find_profile(req) {
                    let _ = crate::qt_ui::clear_all_badges(base, &p.qt);
                }
            }
            return res;
        }
        Op::RecallGuardDrain => {
            // 每次宿主桥接轮询拉取事件即视为一次保活心跳（约 300ms 一次），并同步最新超时配置。
            crate::recall_hook::note_host_beat(profile.recall.heartbeat_timeout_ms);
            let events = crate::recall_hook::drain_events();
            let arr: Vec<serde_json::Value> = events
                .into_iter()
                .map(|ev| json!({ "server_id": ev.server_id, "session": ev.session, "ts": ev.ts, "intercepted": ev.intercepted }))
                .collect();
            return Ok(json!({
                "ok": true,
                "events": arr,
                "status": crate::recall_hook::status_value("drain"),
            }));
        }
        Op::RecallGuardStatus => {
            return Ok(crate::recall_hook::status_value("status"));
        }
        _ => {}
    }

    profile.validate_sqlite()?;
    let api = conn::SqliteApi::load(base, profile.as_ref())?;
    let vfs = api.vfs_ptr(base, profile.as_ref());
    crate::logv(&format!("[t] SqliteApi::load {:?}", t0.elapsed()));
    crate::log(&format!(
        "profile={} prepare=0x{:X} vfs=0x{vfs:X}",
        profile.meta.weixin_version, api.prepare
    ));

    match &req.op {
        Op::Discover => {
            let d = conn::discover(&api, vfs, 40)?;
            write_handles_cache(&d.dbs);
            if ipc::paths::resident_flag().is_file() {
                let mut guard = match DISCOVERY_CACHE.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                *guard = Some(CachedDiscovery {
                    at: std::time::Instant::now(),
                    d: conn::Discovery {
                        regions_scanned: d.regions_scanned,
                        candidates: d.candidates,
                        dbs: d.dbs.clone(),
                    },
                });
            }
            let list: Vec<_> = d
                .dbs
                .iter()
                .map(|h| {
                    json!({
                        "basename": h.basename(),
                        "path": h.path,
                        "ptr": format!("0x{:X}", h.ptr),
                    })
                })
                .collect();
            Ok(json!({
                "regions": d.regions_scanned,
                "candidates": d.candidates,
                "db_count": d.dbs.len(),
                "dbs": list,
            }))
        }

        Op::Sql { db, query: sql } => {
            wxlink_sqlite_guard::sqlguard::check(sql).map_err(|e| WxError::Database(e.0))?;
            let sql = &wxlink_sqlite_guard::sqlguard::ensure_limit(sql, 500);

            let d = get_dbs_for(&api, vfs, (!db.is_empty()).then_some(db.as_str()))?;
            crate::logv(&format!("[t] get_dbs {:?}", t0.elapsed()));
            let targets: Vec<&conn::DbHandle> = if db.is_empty() {
                d.dbs.iter().collect()
            } else {
                let base_name = db.rsplit(['\\', '/']).next().unwrap_or(db);
                d.dbs.iter().filter(|h| h.basename() == base_name).collect()
            };
            if targets.is_empty() {
                let avail: Vec<&str> = d.dbs.iter().map(|h| h.basename()).collect();
                return Err(WxError::Database(format!(
                    "找不到库 {db:?}（可用: {avail:?}）"
                )));
            }

            let mut results = Vec::new();
            for h in targets {
                // ★ 查询前闸门：微信正在大量写这个库就别碰。
                //
                // 这是 2026-11-12 数据损坏事故后的改进 —— 详见
                // walwatch::DbPressure 的注释。判为 Hot 时**跳过**这个库，
                // 但其他库照常查（一个库忙不该拖累所有库）。
                if let Some(reason) = pressure_gate(h) {
                    results.push(json!({
                        "db": h.basename(),
                        "error": reason,
                        "skipped_busy": true,
                    }));
                    continue;
                }
                match query::run(&api, h.ptr, sql) {
                    Ok(q) => {
                        // 按值消费 q：Text 直接移交 String 所有权，转换完一行即释放原始行缓冲。
                        let query::QueryResult {
                            columns,
                            rows: raw_rows,
                            truncated,
                        } = q;
                        let rows: Vec<Vec<String>> = raw_rows
                            .into_iter()
                            .map(|r| r.into_iter().map(query::SqlValue::into_display).collect())
                            .collect();
                        results.push(json!({
                            "db": h.basename(),
                            "columns": columns,
                            "rows": rows,
                            "truncated": truncated,
                        }));
                    }
                    Err(e) => {
                        results.push(json!({
                            "db": h.basename(),
                            "error": e.to_string(),
                        }));
                    }
                }
            }
            crate::logv(&format!("[t] query::run 完成 {:?}", t0.elapsed()));
            Ok(json!({ "results": results }))
        }

        Op::SqlBatch { queries } => {
            // payload 侧同样强制校验每条 SQL，防止宿主绕过或手工构造请求文件执行危险语句
            for (_, sql) in queries {
                wxlink_sqlite_guard::sqlguard::check(sql).map_err(|e| WxError::Database(e.0))?;
            }
            let mut d = get_dbs(&api, vfs)?;
            // 如果批量里请求的某个库不在当前缓存句柄里，触发一次强制重扫，避免微信刚打开新库却持续误报未打开
            let missing_any = queries.iter().any(|(db, _)| {
                let base_name = db.rsplit(['\\', '/']).next().unwrap_or(db);
                !d.dbs.iter().any(|h| h.basename() == base_name)
            });
            if missing_any {
                if ipc::paths::resident_flag().is_file() {
                    invalidate_discovery_cache();
                } else {
                    let _ = std::fs::remove_file(handles_cache_path());
                }
                d = get_dbs(&api, vfs)?;
            }

            let mut results = Vec::new();
            for (db, sql) in queries {
                let base_name = db.rsplit(['\\', '/']).next().unwrap_or(db);
                let Some(h) = d.dbs.iter().find(|h| h.basename() == base_name) else {
                    results.push(json!({
                        "db": base_name,
                        "error": format!("库未打开: {base_name}"),
                    }));
                    continue;
                };
                // 批量接口同样要过闸门 —— 监控走的就是这条路，
                // 它比单条查询更容易撞上微信正在写库的时刻（每轮都查）。
                if let Some(reason) = pressure_gate(h) {
                    results.push(json!({
                        "db": base_name,
                        "error": reason,
                        "skipped_busy": true,
                    }));
                    continue;
                }
                match query::run(&api, h.ptr, sql) {
                    Ok(q) => {
                        let query::QueryResult {
                            columns,
                            rows: raw_rows,
                            truncated,
                        } = q;
                        let rows: Vec<Vec<String>> = raw_rows
                            .into_iter()
                            .map(|r| r.into_iter().map(query::SqlValue::into_display).collect())
                            .collect();
                        results.push(json!({
                            "db": base_name,
                            "columns": columns,
                            "rows": rows,
                            "truncated": truncated,
                        }));
                    }
                    Err(e) => {
                        results.push(json!({
                            "db": base_name,
                            "error": e.to_string(),
                        }));
                    }
                }
            }
            Ok(json!({ "batch": results }))
        }

        Op::Export { db, out_path } => do_export(&api, vfs, db, out_path),

        Op::DumpTable {
            db,
            table,
            after_rowid,
            limit,
        } => {
            // 分批读一张表。宿主拿走后写进**宿主自己**的明文 SQLite。
            //
            // 这样完全绕开「微信连接只读」的限制：
            // 读是允许的，写由宿主完成。
            if db.contains('\\') || db.contains('/') || db.contains("..") {
                return Err(WxError::Other(format!("非法的库名: {db:?}")));
            }
            if !crate::ops::is_safe_ident(table) {
                return Err(WxError::Other(format!("非法的表名: {table:?}")));
            }
            let lim = (*limit).clamp(1, 5000);

            let sql = format!(
                "SELECT rowid AS __rowid, * FROM \"{table}\" WHERE rowid > {after_rowid} \
                 ORDER BY rowid LIMIT {lim}"
            );
            // DumpTable 也必须走 sqlguard，确保 SessionTable 等敏感表在导出链路也永久受阻。
            wxlink_sqlite_guard::sqlguard::check(&sql).map_err(|e| WxError::Database(e.0))?;

            let d = get_dbs_for(&api, vfs, Some(db.as_str()))?;
            let base_name = db.rsplit(['\\', '/']).next().unwrap_or(db);
            let Some(h) = d.dbs.iter().find(|h| h.basename() == base_name) else {
                return Err(WxError::Database(format!("库未打开: {base_name}")));
            };
            if let Some(reason) = pressure_gate(h) {
                return Err(WxError::Database(reason));
            }

            // ★ SQL 已带 LIMIT {lim}，再用 run_with_limit 同时受行数上限与 32 MiB 字节预算保护：
            //   单批超大 BLOB 超预算时显式返回中文 Err 让宿主调小 limit，绝不把内存撑爆或静默截断。
            let q = query::run_with_limit(&api, h.ptr, &sql, lim)?;
            let last_rowid = q
                .rows
                .last()
                .and_then(|r| r.first())
                .and_then(|v| v.as_i64())
                .unwrap_or(*after_rowid);
            let query::QueryResult {
                columns,
                rows: raw_rows,
                truncated,
            } = q;
            let count = raw_rows.len();
            let mut rows: Vec<Vec<String>> = Vec::with_capacity(count);
            // 随行附带精确类型标记（n=null, i=int, f=float, t=text, b=blob-hex），
            // 让备份导出可以无损还原 BLOB / INT / REAL / NULL，而非全压成 TEXT。
            // 逐行消费 raw_rows：每转完一行原始 Vec<SqlValue> 立即释放，不再同时驻留两份 rows。
            let mut types: Vec<String> = Vec::with_capacity(count);
            for r in raw_rows {
                let mut type_row = String::with_capacity(r.len());
                let mut out_row = Vec::with_capacity(r.len());
                for v in r {
                    type_row.push(v.type_tag());
                    out_row.push(v.into_display());
                }
                rows.push(out_row);
                types.push(type_row);
            }

            Ok(json!({
                "db": base_name,
                "table": table,
                "columns": columns,
                "rows": rows,
                "types": types,
                "count": count,
                "last_rowid": last_rowid,
                "truncated": truncated,
            }))
        }

        // panic=abort 下不用 unreachable!：路由前置条件若未来改坏，返回错误比直接杀掉微信进程安全。
        Op::Send { .. } => Err(WxError::Other(
            "内部路由状态不一致：Op::Send 应在加载 SqliteApi 前处理".into(),
        )),

        Op::Shutdown
        | Op::QtInspect { .. }
        | Op::QtSyncBadges { .. }
        | Op::QtQueryChatRows
        | Op::QtSyncEnhance { .. }
        | Op::RecallGuardInstall { .. }
        | Op::RecallGuardUninstall
        | Op::RecallGuardDrain
        | Op::RecallGuardStatus => Err(WxError::Other(
            "内部路由状态不一致：该 Op 应在加载 SqliteApi 前处理".into(),
        )),
    }
}

/// payload 泵线程内因通道2 心跳超时退出前的收尾：清 Qt 角标、还原并校验 E8、等在途调用归零、清理常驻开关。
///
/// 之后的停泵收尾（删心跳文件、置 `RESIDENT_PUMP_ACTIVE=false`）由 `run_resident` 正常执行，
/// 再由 `lib.rs` 外层卸载闸门幂等复核 `prepare_dll_unload` 后 `FreeLibraryAndExitThread` 自卸 DLL。
/// 泵循环任意原因退出前的纯 Qt 标签收尾：清掉防撤回角标与本体增强标签（纯 Qt 对象，无需模块存活）。
/// 不动 `resident` 标志与 owner 文件，E8 由外层 `prepare_dll_unload` 闸门统一兜底。
pub(crate) fn clear_qt_overlays_for_pump_exit(base: usize) {
    if crate::reflective::is_reflective() || base == 0 {
        return;
    }
    // 首选本实例画标签时缓存的 QtProfile（最快且不依赖目录）；回退用宿主请求缓存的 profiles 目录查当前 Weixin.dll 对应 profile。
    // 每一分支都把结果或错误写进 payload 日志，绝不静默跳过。
    match crate::qt_ui::clear_all_badges_cached(base) {
        Ok(ref v) if v.get("skipped").and_then(|x| x.as_str()) != Some("no_qt_profile_cached") => {
            crate::log(&format!(
                "[pump] 退出前清 Qt 叠加标签完成（缓存 QtProfile）: {v}"
            ));
            return;
        }
        Ok(_) => {}
        Err(ref e) => {
            crate::log(&format!(
                "[pump] 退出前清 Qt 标签（缓存 QtProfile）失败，尝试目录回退: {e}"
            ));
        }
    }
    let dir_opt = PROFILES_DIR_CACHE.lock().ok().and_then(|g| g.clone());
    match dir_opt {
        Some(dir) => match ProfileSet::load_dir(&dir) {
            Ok(set) => match current_dll_size().and_then(|sz| set.find_by_size(sz)) {
                Some(p) => match crate::qt_ui::clear_all_badges(base, &p.qt) {
                    Ok(v) => {
                        crate::log(&format!("[pump] 退出前清 Qt 叠加标签完成（目录回退）: {v}"))
                    }
                    Err(e) => crate::log(&format!(
                        "[pump] 退出前清 Qt 标签失败（目录回退执行错误）: {e}"
                    )),
                },
                None => {
                    crate::log("[pump] 退出前清 Qt 标签告警：ProfileSet 未匹配当前 Weixin.dll 大小")
                }
            },
            Err(e) => crate::log(&format!("[pump] 退出前清 Qt 标签 ProfileSet 加载失败: {e}")),
        },
        None => {
            crate::log("[pump] 退出前清 Qt 标签告警：既无缓存 QtProfile 也无 profiles 目录缓存")
        }
    }
}

/// payload 泵线程内自卸退出前的收尾：先撤常驻标志防宿主单次回注 → 清全部 Qt 标签 → 还原并校验 E8、等在途归零、清理常驻文件。
pub(crate) fn cleanup_recall_guard_for_pump_unload(base: usize) {
    let _ = std::fs::remove_file(ipc::paths::resident_flag());
    clear_qt_overlays_for_pump_exit(base);
    let ok = crate::recall_hook::prepare_dll_unload();
    crate::log(&format!(
        "[recall-guard] 心跳超时自卸 E8 还原闸门结果: {ok}"
    ));
    crate::recall_hook::disarm_bridge_heartbeat_for_exit();
    let _ = std::fs::remove_file(ipc::paths::resident_flag());
    let _ = std::fs::remove_file(ipc::paths::resident_owner());
}

/// 表名/列名安全校验。
///
/// # 为什么需要
///
/// 表名会直接拼进 SQL 字符串。虽然不可能有恶意输入（表名来自
/// sqlite_master），但一旦这里出 bug 就是 SQL 注入 ——
/// 而且注入的目标是**用户的微信数据库**。
///
/// 所以只允许 [A-Za-z0-9_]，且长度合理。
pub fn is_safe_ident(s: &str) -> bool {
    !s.is_empty() && s.len() <= 200 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// 校验 payload 导出的暂存路径：绝对路径、TEMP 内、wxlink- 前缀文件名且目标不存在。
fn validate_export_staging_path(out_path: &str) -> Result<std::path::PathBuf> {
    let out = std::path::Path::new(out_path);
    if !out.is_absolute() {
        return Err(WxError::Other("导出暂存路径必须是绝对路径".into()));
    }
    if out
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(WxError::Other(format!(
            "导出暂存路径不允许包含 ..: {out_path}"
        )));
    }
    let name_ok = out
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.starts_with("wxlink-"))
        .unwrap_or(false);
    if !name_ok {
        return Err(WxError::Other(format!(
            "payload 导出仅允许写 TEMP 下 wxlink- 前缀暂存文件，文件名不符合 wxlink- 前缀: {out_path}"
        )));
    }
    // 既检查 exists() 也检查 symlink_metadata：悬挂符号链接也不能被跟随写入到别处。
    if out.exists() || std::fs::symlink_metadata(out).is_ok() {
        return Err(WxError::Other(format!(
            "导出暂存路径已存在，拒绝覆盖或删除已有文件（请传不存在的唯一暂存路径）: {out_path}"
        )));
    }
    let parent = out
        .parent()
        .ok_or_else(|| WxError::Other("导出暂存路径缺少父目录".into()))?;
    if !parent.is_dir() {
        return Err(WxError::Other(format!(
            "输出目录不存在: {}",
            parent.display()
        )));
    }
    // canonicalize 同时消除符号链接/目录联接逃逸；比对用 Path::starts_with 按组件比较，
    // 避免字符串前缀把 C:\Temp2 误判成 C:\Temp 的子路径。
    let canon_parent = std::fs::canonicalize(parent)
        .map_err(|e| WxError::Other(format!("解析输出目录失败 {}: {e}", parent.display())))?;
    let temp_root = std::env::temp_dir();
    let canon_temp = std::fs::canonicalize(&temp_root)
        .map_err(|e| WxError::Other(format!("解析 TEMP 目录失败: {e}")))?;
    if !canon_parent.starts_with(&canon_temp) {
        return Err(WxError::Other(format!(
            "payload 导出仅允许写 TEMP 下 wxlink- 前缀暂存文件（父目录不在 TEMP 内）: {out_path}"
        )));
    }
    Ok(out.to_path_buf())
}

/// 借微信自己的句柄导出明文库到暂存路径（由宿主发布到用户目标）。
///
/// # 约束（安全红线）
///
/// - **只读源库**。绝不向微信的库写任何东西；也不建探针表污染导出库 schema。
/// - 输出必须是绝对路径、位于 %TEMP% 下、文件名以 wxlink- 开头且**不存在**：
///   绝不覆盖或删除调用方已有文件，最终落盘由宿主移动到用户目标。
/// - 所有查询包 SEH；SEH 异常立即失效句柄缓存并中止（绝不在故障连接上继续发 SQL），
///   普通 SQL 层的 VACUUM INTO 不支持可回退 sqlcipher_export，其余失败均返回 Err。
fn do_export(
    api: &conn::SqliteApi,
    vfs: usize,
    db: &str,
    out_path: &str,
) -> Result<serde_json::Value> {
    use crate::log;
    use wxlink_probe::seh;

    // 安全闸门 1：库基名，禁止路径片段
    if db.contains('\\') || db.contains('/') || db.contains("..") {
        return Err(WxError::Other(format!("非法的库名: {db:?}")));
    }
    // 安全闸门 2：仅限 TEMP 下 wxlink- 前缀且尚不存在的暂存路径；本函数全程绝不删除或覆盖 out。
    let out_buf = validate_export_staging_path(out_path)?;
    let out = out_buf.as_path();

    let d = get_dbs_for(api, vfs, Some(db))?;
    let base_name = db.rsplit(['\\', '/']).next().unwrap_or(db);
    let Some(src) = d.dbs.iter().find(|h| h.basename() == base_name) else {
        let avail: Vec<&str> = d.dbs.iter().map(|h| h.basename()).collect();
        return Err(WxError::Database(format!(
            "库未打开: {db}（可用: {avail:?}）"
        )));
    };

    // 统一执行器：包 SEH。返回值 Err 的第二项 bool 标记是否为 SEH 故障：
    // SEH 退栈意味着连接/句柄状态不可信，立即失效缓存且调用方必须中止（绝不再碰该连接）；
    // 普通 SQL 错误（Ok(Err(e))）连接本身健康，允许 VACUUM INTO 失败后按原设计回退 sqlcipher_export。
    let run = |stmt: &str| -> std::result::Result<query::QueryResult, (bool, WxError)> {
        match seh::protect(|| query::run(api, src.ptr, stmt)) {
            Ok(Ok(q)) => Ok(q),
            Ok(Err(e)) => Err((false, e)),
            Err(code) => {
                invalidate_discovery_cache();
                Err((
                    true,
                    WxError::Other(format!(
                        "导出触发 SEH 异常（{}，0x{code:X}）",
                        seh::explain(code)
                    )),
                ))
            }
        }
    };
    // 严格步骤：SQL 错误与 SEH 故障都返回 Err 中止整个导出（SEH 已在上方失效缓存）。
    let run_strict = |stmt: &str| -> Result<query::QueryResult> { run(stmt).map_err(|(_, e)| e) };
    let mut diag: Vec<String> = Vec::new();
    // SQLite 字符串字面量只有单引号需要双写，反斜杠是普通路径字符；
    // ATTACH/VACUUM 目标只有经过校验的 out 自身（SQLite 派生 -wal/-shm/-journal 也在 TEMP 下共享 wxlink- 前缀）。
    let escaped = out_path.replace('\'', "''");

    // 预检：先看连接上挂了哪些库，预检失败立即中止，不碰后续导出 SQL。
    let q = run_strict("PRAGMA database_list")?;
    let list: Vec<Vec<String>> = q
        .rows
        .into_iter()
        .map(|r| r.into_iter().map(query::SqlValue::into_display).collect())
        .collect();
    diag.push(format!("database_list ({} 行): {list:?}", list.len()));

    // VACUUM INTO：SEH 故障必须立即中止；普通 SQL 失败（如只读连接不支持）按原设计回退 sqlcipher_export。
    let mut vacuum_ok = false;
    match run(&format!("VACUUM INTO '{escaped}'")) {
        Ok(_) => {
            let vac_sz = std::fs::metadata(out).map(|m| m.len()).unwrap_or(0);
            vacuum_ok = vac_sz > 0;
            if vacuum_ok {
                diag.push(format!("VACUUM INTO ok, 输出 {vac_sz} 字节"));
            } else {
                diag.push("VACUUM INTO 返回 ok 但没输出，尝试 sqlcipher_export".to_string());
            }
        }
        Err((true, e)) => return Err(e),
        Err((false, e)) => {
            diag.push(format!(
                "VACUUM INTO 返回 SQL 错误，回退 sqlcipher_export: {e}"
            ));
        }
    }

    if !vacuum_ok {
        // out 是进入函数前已校验不存在的本次专属 TEMP 暂存文件：VACUUM 若留下半截产物，
        // 先清掉再 ATTACH，避免 ATTACH 读到半截非 SQLite 文件失败；绝不碰任何预先存在的文件。
        if std::fs::symlink_metadata(out)
            .map(|m| m.is_file() && !m.file_type().is_symlink())
            .unwrap_or(false)
        {
            std::fs::remove_file(out).map_err(|e| {
                WxError::Other(format!(
                    "清理 VACUUM 半截暂存文件失败 {}: {e}",
                    out.display()
                ))
            })?;
        }
        let attach_sql = format!("ATTACH DATABASE '{escaped}' AS wxlink_export KEY ''");
        run_strict(&attach_sql)?;
        diag.push("ATTACH ok".to_string());

        // 不再建探针表：探针表会写进导出库 schema 污染产物；
        // 后续 sqlcipher_export 成功本身就证明 ATTACH 目标库可写。
        let q = run_strict("SELECT name FROM wxlink_export.sqlite_master")?;
        diag.push(format!("读 export.sqlite_master: {} 行", q.rows.len()));

        match run_strict("SELECT sqlcipher_export('wxlink_export')") {
            Ok(q) => diag.push(format!("sqlcipher_export ok: {} 行", q.rows.len())),
            Err(e) => {
                // 失败时也尽量把附加库从微信连接上卸下来，不把 wxlink_export 挂在微信连接上残留。
                let _ = run_strict("DETACH DATABASE wxlink_export");
                return Err(e);
            }
        }

        run_strict("DETACH DATABASE wxlink_export")?;
        diag.push("DETACH wxlink_export ok".to_string());
    }
    let size = std::fs::metadata(out).map(|m| m.len()).unwrap_or(0);
    let mut head = [0u8; 16];
    let is_plain = std::fs::File::open(out)
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut head))
        .map(|_| &head[..] == b"SQLite format 3\0")
        .unwrap_or(false);

    log(&diag.join(" | "));
    Ok(json!({
        "ok": is_plain,
        "db": base_name,
        "out": out_path,
        "bytes": size,
        "plaintext": is_plain,
        "diag": diag,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("wxlink-test-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("创建测试临时目录失败");
        dir
    }

    fn sample_profile_toml(ver: &str, dll_size: u64) -> String {
        format!(
            "[meta]\nweixin_version = \"{ver}\"\ndll_size = {dll_size}\ndll_sha256 = \"0000000000000000000000000000000000000000000000000000000000000000\"\n\n[rva]\nfactory_a = 1\nwxmalloc = 2\nbuild_param1 = 3\ndispatch_52f0 = 4\n"
        )
    }

    #[test]
    fn profile_cache_hits_by_arc_and_invalidates_on_change_path_ver() {
        let dir = unique_temp_dir("prof-cache");
        let p1 = dir.join("4.9.9.9.toml");
        let p2 = dir.join("4.9.9.8.toml");
        let other_name = dir.join("renamed.toml");
        std::fs::write(&p1, sample_profile_toml("4.9.9.9", 100)).unwrap();
        std::fs::write(&p2, sample_profile_toml("4.9.9.8", 200)).unwrap();
        // 文件名不是 <ver>.toml、但内部版本恰好等于别的版本：模拟回退来源，绝不许混进主路径缓存。
        std::fs::write(&other_name, sample_profile_toml("4.9.9.7", 300)).unwrap();

        let cache: std::sync::Mutex<Option<CachedProfile>> = std::sync::Mutex::new(None);

        // ① 文件不变第二次命中：Arc::ptr_eq 为 true，证明没有重新解析。
        let a1 = load_primary_cached(&cache, &p1, "4.9.9.9", Some(100)).expect("首次加载");
        let a2 = load_primary_cached(&cache, &p1, "4.9.9.9", Some(100)).expect("二次加载");
        assert!(Arc::ptr_eq(&a1, &a2));
        assert_eq!(a2.meta.dll_size, 100);

        // ② 改内容且改变文件字节 len 后拿到新值与新 Arc。
        let old_len = std::fs::metadata(&p1).unwrap().len();
        std::fs::write(&p1, sample_profile_toml("4.9.9.9", 100000)).unwrap();
        let new_len = std::fs::metadata(&p1).unwrap().len();
        assert_ne!(old_len, new_len);
        let b1 = load_primary_cached(&cache, &p1, "4.9.9.9", Some(100000)).expect("变更后加载");
        assert!(!Arc::ptr_eq(&a1, &b1));
        assert_eq!(b1.meta.dll_size, 100000);
        let b2 = load_primary_cached(&cache, &p1, "4.9.9.9", Some(100000)).expect("变更后命中");
        assert!(Arc::ptr_eq(&b1, &b2));

        // ③ 不同路径/版本互不串：加载 p2 后缓存槽换到 p2，再取 p1 仍按 p1 的 metadata 独立判断。
        let c1 = load_primary_cached(&cache, &p2, "4.9.9.8", Some(200)).expect("加载 p2");
        assert_eq!(c1.meta.weixin_version, "4.9.9.8");
        assert_eq!(c1.meta.dll_size, 200);
        assert!(!Arc::ptr_eq(&b1, &c1));
        let b3 = load_primary_cached(&cache, &p1, "4.9.9.9", Some(100000)).expect("再取 p1");
        assert_eq!(b3.meta.weixin_version, "4.9.9.9");
        assert_eq!(b3.meta.dll_size, 100000);
        assert!(!Arc::ptr_eq(&c1, &b3));

        // 内部 weixin_version 与文件名/期望版本不符：返回 None 且不写缓存污染已有槽位。
        assert!(load_primary_cached(&cache, &other_name, "4.9.9.9", Some(300)).is_none());
        let b4 = load_primary_cached(&cache, &p1, "4.9.9.9", Some(100000)).expect("回读 p1");
        assert_eq!(b4.meta.dll_size, 100000);

        // dll_size 门禁不符的加载结果不写入缓存，且缓存命中本身也要求 expected_size 匹配。
        let bad_sz =
            load_primary_cached(&cache, &p2, "4.9.9.8", Some(999)).expect("返回真实 profile");
        assert_eq!(bad_sz.meta.dll_size, 200);
        let good_c = load_primary_cached(&cache, &p2, "4.9.9.8", Some(200)).expect("原有效缓存");
        assert_eq!(good_c.meta.dll_size, 200);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cached_profile_matches_tuple_exactly() {
        let dir = unique_temp_dir("prof-match");
        let p = dir.join("4.9.9.9.toml");
        std::fs::write(&p, sample_profile_toml("4.9.9.9", 42)).unwrap();
        let cache: std::sync::Mutex<Option<CachedProfile>> = std::sync::Mutex::new(None);
        let arc = load_primary_cached(&cache, &p, "4.9.9.9", Some(42)).expect("加载");
        let mtime = std::fs::metadata(&p).and_then(|m| m.modified()).ok();
        let cached = CachedProfile {
            path: p.clone(),
            len: 123,
            mtime,
            profile: arc,
        };
        assert!(cached.matches(&p, 123, mtime));
        assert!(!cached.matches(&p, 124, mtime));
        assert!(!cached.matches(&p, 123, None));
        assert!(!cached.matches(&dir.join("other.toml"), 123, mtime));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_staging_gate_enforces_temp_prefix_and_never_deletes() {
        let dir = unique_temp_dir("export-gate");
        // 合法：位于 TEMP 子目录下、文件名 wxlink- 开头、尚不存在。
        let ok_path = dir.join("wxlink-export-test-1.db");
        assert!(validate_export_staging_path(&ok_path.to_string_lossy()).is_ok());

        // 已存在文件：拒绝且不删除、不修改原字节。
        let existing = dir.join("wxlink-export-exists.db");
        std::fs::write(&existing, b"KEEP_ME").unwrap();
        assert!(validate_export_staging_path(&existing.to_string_lossy()).is_err());
        assert_eq!(std::fs::read(&existing).unwrap(), b"KEEP_ME");

        // 非 wxlink- 前缀文件名：拒绝。
        let bad_prefix = dir.join("export-without-prefix.db");
        assert!(validate_export_staging_path(&bad_prefix.to_string_lossy()).is_err());

        // 相对路径与含 .. 路径：拒绝。
        assert!(validate_export_staging_path("wxlink-export-rel.db").is_err());
        let dotdot = dir.join("..").join("wxlink-export-dotdot.db");
        assert!(validate_export_staging_path(&dotdot.to_string_lossy()).is_err());

        // 不在 TEMP 下（父目录在 TEMP 的上一级）：拒绝。
        if let Some(outside) = std::env::temp_dir()
            .parent()
            .filter(|p| p.is_dir())
            .map(|p| p.join(format!("wxlink-export-outside-{}.db", std::process::id())))
        {
            assert!(validate_export_staging_path(&outside.to_string_lossy()).is_err());
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
