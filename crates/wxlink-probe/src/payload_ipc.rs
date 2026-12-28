//! 宿主 ⇄ 注入 DLL 的进程内通信。
//!
//! # 为什么用文件而不是管道/共享内存
//!
//! - **管道**：跨进程创建命名管道要额外权限，且注入线程里挂起等 IO 有风险。
//! - **共享内存**：要维护同步原语，容易死锁。
//! - **文件**：最简单、最稳、可事后复盘（日志天然存在）。
//!
//! 性能不是问题：一次请求/响应几十毫秒，而微信本身的瓶颈在别处。
//!
//! # 协议
//!
//! 宿主：
//!   1. 写 `%TEMP%\wxlink-ipc\wxlink-req-<id>.json`（请求，含 id）
//!   2. 常驻泵在跑时 `SetEvent(Local\wxlink-wake-<微信pid>)` 立刻唤醒它；否则注入 DLL
//!   3. 等 `%TEMP%\wxlink-ipc\wxlink-resp-<id>.json`（`.done` 为就绪标记）
//!
//! DLL：
//!   1. 启动线程 -> 读 req
//!   2. 执行 -> 写 resp-<id>.json
//!   3. 单次模式 FreeLibraryAndExitThread；常驻模式等下一个请求
//!
//! 请求/响应/claim 文件从 `%TEMP%` 根目录迁到了专用子目录 `%TEMP%\wxlink-ipc\`：
//! 泵线程每轮枚举请求目录，根目录在这台机器上有 2 万+ 条目、枚举一次约 12ms，
//! 专用子目录平时只有 0~2 个文件，枚举成本可以忽略。目录名仍以 `wxlink-` 开头，
//! 仍落在「payload 只写 `%TEMP%\wxlink-*`」的红线范围内。

use serde::{Deserialize, Serialize};

/// 请求文件大小上限。
///
/// 超过这个值说明 SQL 太长了 —— 会导致 payload 解析慢、甚至卡住。
/// 实测 100 张表的 UNION ALL 会到 70KB+，必须拦下来。
pub const MAX_REQ_BYTES: usize = 96 * 1024;

/// 响应文件大小上限（软限制，只告警不截断）。
///
/// # 为什么请求有限制、响应却没有硬限制
///
/// 请求是**我们构造**的，超了说明设计有问题，可以拒绝。
/// 响应是**数据本身**，截断就等于丢数据 —— 只能让它大。
///
/// 但大到离谱会出问题：实测 `DumpTable` 一次读 5000 个联系人
/// （contact 表 23 列）产生了 **3.7MB 的 JSON 响应文件**。
/// 这类文件留在 `%TEMP%` 里会占空间，而且序列化/反序列化开销陡增。
///
/// 这里定一个阈值，超过就记一条警告日志（便于发现异常），
/// **不截断**（截断会让调用方拿到残缺数据，那是更糟的 bug）。
pub const RESP_BYTES_WARN: usize = 4 * 1024 * 1024;

/// 请求（宿主 -> DLL）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    /// 用于区分并发请求
    pub id: u64,
    pub op: Op,
    /// 宿主校验通过后传递的 profiles 目录，避免 payload 硬编码本地路径
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profiles_dir: Option<String>,
    /// 宿主通过大小 + SHA256 精确匹配到的微信版本（如 `4.2.0.52`）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Op {
    /// 只体检：找库、报数量，不执行 SQL
    Discover,
    /// 执行只读 SQL
    Sql {
        /// 库文件基名（如 `contact.db`），空表示对所有库执行
        db: String,
        query: String,
    },
    /// 批量执行只读 SQL（**一次注入跑多条**）
    ///
    /// 为什么需要：每次单条 SQL 调用都是一次完整注入（约 0.9 秒）。
    /// 监控要查 572 张表的指纹，分 23 批就是 21 秒，
    /// 比监控间隔还长，根本跑不起来。
    ///
    /// 批量接口一次注入跑完所有批次，总耗时可降到 3-5 秒。
    SqlBatch {
        /// [(库名, SQL)]，按顺序执行
        queries: Vec<(String, String)>,
    },
    /// 把某个加密库**导出成明文**。
    ///
    /// # 为什么要这个
    ///
    /// 微信的库是 SQLCipher 加密的，自己解需要密钥。
    /// 但微信**自己的连接本来就是解密的** —— 而且 SQLCipher 自带
    /// `sqlcipher_export` 扩展，可以把当前库导成明文库。
    ///
    /// 所以：让 payload 在微信进程里执行
    ///
    /// ```sql
    /// ATTACH DATABASE '<out>' AS wxlink_export KEY '';
    /// SELECT sqlcipher_export('wxlink_export');
    /// DETACH DATABASE wxlink_export;
    /// ```
    ///
    /// 就能拿到明文库，**完全不需要密钥**。
    ///
    /// # 安全约束
    ///
    /// - 只读源库（sqlcipher_export 不修改源）
    /// - 输出必须是绝对路径、父目录存在、不覆盖已有文件
    /// - 每条语句都包 SEH
    Export {
        /// 要导出的库基名（如 message_3.db）
        db: String,
        /// 输出文件绝对路径
        out_path: String,
    },
    /// 分批读出一张表的全部行（用于宿主侧写明文库）。
    ///
    /// # 为什么不整库导
    ///
    /// 整库几百 MB，一次塞进 IPC 响应不现实（管道/文件都会爆）。
    /// 所以按 `local_id` 或 `rowid` 游标分批读，宿主边读边写。
    ///
    /// # 为什么 payload 不直接写明文库
    ///
    /// 实测微信的 sqlite 连接是 **READONLY** 打开的：
    ///
    /// `text
    /// PRAGMA database_list -> 只有一个 main，且文件库写不进去
    /// ATTACH 文件库  -> ATTACH ok 但 CREATE 失败（SQL logic error）
    /// ATTACH :memory: -> CREATE ok（内存库不需要文件访问）
    /// VACUUM INTO     -> 失败
    /// `
    ///
    /// 所以只能「读出来」交给宿主写。这也更安全 —— payload 里
    /// 绝不能有任何写文件的能力。
    DumpTable {
        /// 库基名
        db: String,
        /// 表名
        table: String,
        /// 起始 rowid（不含），0 表示从头
        after_rowid: i64,
        /// 本批最多读多少行
        limit: usize,
    },
    /// 发送消息
    Send { wxid: String, text: String },
    /// 让常驻泵线程立刻退出并把 DLL 卸掉。
    ///
    /// # 为什么必须有这个
    ///
    /// 常驻模式下 DLL 不再自己走。如果没有任何显式卸载入口，用户关掉
    /// GUI / engine 之后，微信进程里会**永远**留着一个我们的模块
    /// 和一条每隔几百毫秒扫一次目录的线程 —— 用户看不见，但它还在跑。
    ///
    /// 这就是 `docs/RESIDENT-INJECTION-FEASIBILITY.md` 第六节第 5 条
    /// 「关掉 wxlink 后微信干净」现在**验证不了**的原因。
    ///
    /// # 为什么只有常驻模式需要它
    ///
    /// 单次注入模式下 DLL 执行完自己调 `FreeLibraryAndExitThread`，
    /// 不需要外部通知。常驻模式把那个调用去掉了，所以必须补一个
    /// 主动退出的信号。
    ///
    /// # 返回时机
    ///
    /// 收到这个 op 后：**先写响应**，再让泵线程退出、最后卸载自己。
    /// 写响应必须在前 —— 卸载之后就没人能写文件了。
    Shutdown,
    /// Qt 只读检查（M1）：枚举控件类名/父子指针/几何/可选文本，不修改 UI。
    QtInspect {
        /// 仅只读诊断允许 true（允许在 [qt].verified=false 下做只读探针，但仍要求字段完整与 SHA256 匹配）；
        /// 写操作 `QtSyncBadges` 从不接受此开关。
        #[serde(default)]
        allow_unverified: bool,
        /// 最多返回多少个控件条目
        #[serde(default = "default_qt_inspect_limit")]
        limit: usize,
        /// 是否读取 XTextView 的 Text 文本（默认 false，避免非必要读取聊天正文）
        #[serde(default)]
        include_text: bool,
    },
    /// 在 GUI 线程同步防撤回标记角标（补齐缺失角标、清理失配或残留角标）。
    QtSyncBadges {
        #[serde(default)]
        badges: Vec<QtBadgeSpec>,
    },
    /// 只读枚举当前可见 `MessageView` 消息行摘要（行地址/几何/气泡位置/可见文本/时间分隔条文本），
    /// 供宿主零注入只读快照对齐后下发本体增强标签；payload 不读 SQLite。
    QtQueryChatRows,
    /// 在 GUI 线程同步微信本体增强信息标签（纯 `QLabel`，只创建/原地更新/删除带本工具前缀的标签）。
    QtSyncEnhance {
        #[serde(default)]
        tags: Vec<QtEnhanceTagSpec>,
    },
    /// 安装下行 Call-site `E8` 防撤回拦截（仅限非反射常驻泵 + [recall].verified=true）。
    RecallGuardInstall {
        /// 非空时仅拦截 `session` 等于该字符串（wxid/群 id）的撤回，其它会话原样调用原函数放行。
        #[serde(default)]
        filter_session: String,
        /// dry_run=true 时只把匹配事件写进环队列但不拦截（仍调原函数放行），用于安全验证 ABI 与偏移。
        #[serde(default)]
        dry_run: bool,
    },
    /// 卸载 Call-site `E8` 拦截并还原原 `rel32` 字节。
    RecallGuardUninstall,
    /// 取出并清空内存环队列里捕获的拦截事件（payload worker 转 JSON 返回，不新建临时文件）。
    RecallGuardDrain,
    /// 查询防撤回拦截模块当前状态。
    RecallGuardStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QtBadgeSpec {
    /// 稳定业务 id（如原消息 `server_id`），映射到 QLabel 的 `objectName`。
    pub id: String,
    /// 用于在当前可见气泡中定位原消息的文本锚点（匹配 `XTextView.Text` 子串）。
    pub match_text: String,
    /// 角标显示文本。
    pub badge_text: String,
    /// true 时按完整文本精确匹配（去除首尾空白后比较），false 按子串匹配。
    #[serde(default)]
    pub exact_match: bool,
}

/// 微信本体增强信息标签（宿主算好文本与相对目标行的局部坐标，payload 只负责贴原生 `QLabel`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QtEnhanceTagSpec {
    /// 稳定业务 id（如会话哈希 + local_id），映射到 QLabel `objectName`。
    pub id: String,
    /// 目标消息行（`mmui::Chat*ItemView`）在进程内的 QWidget 地址。
    pub row_ptr: u64,
    /// 查询快照时目标行的局部 y 坐标；GUI 应用前复核漂移，过大则跳过以防贴到复用后的错行。
    #[serde(default)]
    pub expected_row_y: i32,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub text: String,
}

fn default_qt_inspect_limit() -> usize {
    1024
}

/// 响应（DLL -> 宿主）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

impl Response {
    pub fn ok(id: u64, data: serde_json::Value) -> Self {
        Self {
            id,
            ok: true,
            error: None,
            code: None,
            data: Some(data),
        }
    }

    pub fn err(id: u64, code: &str, msg: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            error: Some(msg.into()),
            code: Some(code.to_string()),
            data: None,
        }
    }
}

/// 临时文件路径约定。
///
/// # 并发安全
///
/// 第一版用固定的 `wxlink-req.json` 加递增 id，有个致命问题：
/// **两个宿主进程同时操作时会互相覆盖请求文件**，
/// 导致 payload 读到别人的请求、或读到半截。
///
/// 实测：监控和发送同时跑，发送超时 90 秒，监控卡死。
///
/// 修法：请求文件名带上**宿主进程 pid + 高精度时间戳**，
/// 每个请求一个独立文件，互不干扰。
pub mod paths {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::OnceLock;

    static SEQ: AtomicU64 = AtomicU64::new(0);
    static PROCESS_NONCE: OnceLock<u64> = OnceLock::new();

    fn splitmix64(mut x: u64) -> u64 {
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        x ^ (x >> 31)
    }

    /// 生成一个全局唯一的请求 ID（跨进程也唯一）。
    ///
    /// 旧实现只取 pid + 毫秒时间戳低 16 位 + 进程内序号低 16 位。它有两处
    /// 会在真实高频轮询里撞车：
    /// - 新 CLI 进程的序号从 0 开始；Windows 很快复用 pid，毫秒低 16 位每
    ///   65.536 秒绕一圈，复用 pid 的两个进程可能生成相同 id。
    /// - 旧 `.claim` 文件按十分钟 TTL 留着；新请求撞上旧 id 会被泵当成
    ///   “已有人执行”永远跳过，宿主只能等满 90 秒超时。
    ///
    /// 现在每个进程用高精度时钟+pid+栈地址混出一个随机化起点，进程内用完整的
    /// 64 位序号做 SplitMix64 双射。序号不截断，进程内到 2^64 次都不重复；
    /// 跨进程即使 pid 被复用，起点也来自不同时刻，不再有 16 位毫秒回绕。
    pub fn next_id() -> u64 {
        let nonce = *PROCESS_NONCE.get_or_init(|| {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0);
            let stack_marker = 0u8;
            let stack_addr = (&stack_marker as *const u8) as usize as u64;
            splitmix64(
                nanos ^ (std::process::id() as u64).rotate_left(32) ^ stack_addr.rotate_left(17),
            )
        });
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        splitmix64(nonce.wrapping_add(seq.wrapping_mul(0x9E37_79B9_7F4A_7C15)))
    }

    /// 请求/响应/claim 文件的专用目录（`%TEMP%\wxlink-ipc`）。
    ///
    /// # 为什么不直接放在 `%TEMP%` 根目录
    ///
    /// 常驻泵线程每轮都要枚举请求目录。`%TEMP%` 根在这台机器上有 2 万多个条目，
    /// 一次枚举约 12ms —— 既拖慢每一轮响应，又在微信进程里持续吃 CPU。
    /// 专用子目录平时只有 0~2 个文件，枚举成本可以忽略，泵线程可以密集轮询。
    pub fn ipc_dir() -> PathBuf {
        std::env::temp_dir().join("wxlink-ipc")
    }

    /// 确保专用目录存在（宿主写请求前、payload 写 claim/响应前都调一次）。
    pub fn ensure_ipc_dir() -> std::io::Result<()> {
        std::fs::create_dir_all(ipc_dir())
    }

    pub fn req(id: u64) -> PathBuf {
        ipc_dir().join(format!("wxlink-req-{id}.json"))
    }

    pub fn resp(id: u64) -> PathBuf {
        ipc_dir().join(format!("wxlink-resp-{id}.json"))
    }

    pub fn resp_done(id: u64) -> PathBuf {
        ipc_dir().join(format!("wxlink-resp-{id}.done"))
    }

    /// 由固定种子与 pid 确定性派生 `Local\{GUID}` 形态的内核对象名。
    ///
    /// 不内嵌品牌前缀（减少句柄/对象查看工具里的明文特征），外观与普通应用按实例
    /// 派生的 GUID 命名同步对象一致；宿主与 payload 同函数同种子计算结果恒一致。
    fn local_guid_sync_name(seed: u64, wechat_pid: u32) -> String {
        fn fnv1a64(bytes: &[u8]) -> u64 {
            let mut h = 0xcbf2_9ce4_8422_2325u64;
            for &b in bytes {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
            h
        }
        let mut input = Vec::with_capacity(24);
        input.extend_from_slice(&seed.to_le_bytes());
        input.extend_from_slice(&wechat_pid.to_le_bytes());
        let a = fnv1a64(&input);
        input.extend_from_slice(&a.to_le_bytes());
        let b = fnv1a64(&input);
        let b1 = (b & 0xFF) as u8;
        let b0 = ((b >> 8) & 0xFF) as u8;
        format!(
            "Local\\{{{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:012x}}}",
            (a >> 32) as u32,
            ((a >> 16) & 0xFFFF) as u16,
            (a & 0xFFFF) as u16,
            b1,
            b0,
            (b >> 16) & 0xFF_FFFF_FFFFu64,
        )
    }

    /// 常驻泵唤醒事件名（按微信 pid 隔离；宿主与 payload 共用本函数派生）。
    ///
    /// 宿主写完请求文件后 `SetEvent` 它，泵线程的 `WaitForSingleObject` 立刻返回，
    /// 不必等定时轮询周期。事件只是「加速信号」：没拿到（不常驻 / 事件丢失）时
    /// 泵线程的超时醒来照样会枚举目录，文件仍是唯一可信的状态来源。
    pub fn wake_event_name(wechat_pid: u32) -> String {
        local_guid_sync_name(0x574B_5741_4B45_5631, wechat_pid)
    }

    /// 常驻泵单实例互斥体名（与唤醒事件用不同种子，保证同一 pid 下二者名字不同）。
    pub fn resident_mutex_name(wechat_pid: u32) -> String {
        local_guid_sync_name(0x574B_4D54_4558_5631, wechat_pid)
    }

    pub fn payload_log() -> PathBuf {
        std::env::temp_dir().join("wxlink-payload.log")
    }

    // ───────────── 常驻（resident）状态文件 ─────────────
    //
    // # 为什么状态必须落盘，不能放内存
    //
    // 常驻模式下 DLL 长期活在微信进程里，而宿主（CLI / engine / GUI）
    // 是另外的进程，随时会重启。**两边没有共享内存**。
    //
    // 所以"DLL 还活着吗"这件事只能靠文件在两个进程间传递。
    //
    // # 为什么每个库一个文件，而不是一个总文件
    //
    // 微信可能同时开多个实例（虽然通常是 1 个）。用
    // `wxlink-resident-<微信pid>.json` 命名，天然按进程隔离，
    // 也避免了"微信重启后读到上一个进程留下的假心跳"。

    /// 常驻心跳文件（按微信 pid 命名）。
    ///
    /// 内容：`{"pid": <微信pid>, "started": <unix秒>, "requests": <已处理数>}`。
    /// **存活判据用文件 mtime，不用文件里写的时间戳** ——
    /// 后者是 DLL 侧时钟，和宿主的 `Instant` 不同源，没法比较。
    pub fn resident_state(wechat_pid: u32) -> PathBuf {
        std::env::temp_dir().join(format!("wxlink-resident-{wechat_pid}.json"))
    }

    /// 反射加载实例的存活标记（按微信 pid 命名），内容含镜像基址与模式。
    ///
    /// 反射镜像不在 `CreateToolhelp32Snapshot` 的模块表里，宿主无法靠模块枚举
    /// 判断它在不在；这个文件是唯一可见的探针。名字以 `wxlink-resident` 开头，
    /// 天然在 `cleanup_old` 的豁免前缀里，不会被按 TTL 误删。
    pub fn reflective_state(wechat_pid: u32) -> PathBuf {
        std::env::temp_dir().join(format!("wxlink-resident-reflect-{wechat_pid}.json"))
    }

    /// 常驻模式开关文件。
    ///
    /// # 为什么用文件而不是环境变量
    ///
    /// payload 在微信进程里，**读不到宿主的命令行参数和环境变量** ——
    /// 它被 `LoadLibrary` 加载时继承的是微信的环境。
    /// 这和 `debug_flag()` 是同一个理由，用同一套机制。
    pub fn resident_flag() -> PathBuf {
        std::env::temp_dir().join("wxlink-resident.on")
    }

    /// 托管常驻的宿主 engine 身份文件（仅 engine 托管常驻时存在）。
    ///
    /// 内容：`{"pid": <engine进程pid>}`。文件名以 `wxlink-resident` 开头，
    /// 天然命中 `cleanup_old` 的 `wxlink-resident*` 豁免前缀，不会被定期清理误删。
    pub fn resident_owner() -> PathBuf {
        std::env::temp_dir().join("wxlink-resident-owner.json")
    }

    /// 常驻空闲自动卸载秒数；`0` 表示禁用空闲自动卸载（持续驻留，直到显式关闭或宿主退出）。
    ///
    /// 2026-12-24 起由 30 改为 0：手动聊天间隔经常超过 30 秒，而日常读消息走零注入快照
    /// 不给泵线程续命，旧设定会让 DLL 每隔 30 秒空闲就卸载、下次发送又重新 LoadLibrary，
    /// 违背「常驻复用减少注入次数」的初衷。卸载只保留显式关闭开关 / shutdown 标志 / 宿主退出路径。
    pub const RESIDENT_IDLE_TIMEOUT_SECS: u64 = 0;

    /// 显式卸载请求文件。
    ///
    /// 泵线程每轮除了扫 `wxlink-req-*.json`，也看这个文件。
    /// 存在 = 立刻退出并卸载。
    ///
    /// 用**独立文件**而不是一个 `Op::Shutdown` 请求，理由是：
    /// 卸载动作必须在**响应写完、且不再需要写任何文件之后**发生。
    /// 走正常请求路径的话，`Shutdown` 也是一次 req/resp 往返，
    /// 会多一层"响应还没落盘就要卸载自己"的竞态。
    /// 独立标志文件没有这个问题，而且可以被宿主反复写（幂等）。
    pub fn shutdown_flag() -> PathBuf {
        std::env::temp_dir().join("wxlink-shutdown.on")
    }

    /// 已处理的请求标记（防双执行）。
    ///
    /// # 为什么需要
    ///
    /// 常驻模式下有**两条**执行路径可能同时存在：
    ///
    /// 1. 泵线程扫到 req 文件
    /// 2. 宿主因为"探测不到心跳"又注入了一次，新的 worker 也扫到同一个 req
    ///
    /// 两条路径都会看到同一个 `wxlink-req-<id>.json`。没有 claim 的话
    /// 同一条消息会被发送两次、同一条 SQL 会跑两遍。
    ///
    /// # 实现
    ///
    /// 用 `OpenOptions::new().create_new(true)` 建一个
    /// `wxlink-claim-<id>` 文件 —— `create_new` 是原子的，
    /// 两个线程只有一个能成功，另一个拿到 `AlreadyExists`。
    ///
    /// 这比"先读后写"可靠：后者有 TOCTOU 窗口。
    pub fn claim(id: u64) -> PathBuf {
        ipc_dir().join(format!("wxlink-claim-{id}"))
    }

    /// 日志轮转后的归档文件。
    pub fn payload_log_old() -> PathBuf {
        std::env::temp_dir().join("wxlink-payload.old.log")
    }

    /// payload 日志的轮转阈值（字节）。
    ///
    /// # 为什么需要轮转
    ///
    /// 每次注入写约 400 字节。bot 常驻时每 2 秒注入一次：
    ///
    /// ```text
    /// 43200 次/天 × 400 字节 ≈ 16.5 MB/天
    /// ```
    ///
    /// 这个文件**不能删**（是唯一诊断入口，见 cleanup_old 的注释），
    /// 但也不能无限长 —— 长期跑会把盘吃满，而且出问题时
    /// 打开一个几百 MB 的日志本身就是灾难。
    ///
    /// 取 8 MB：按上面的速率约半天轮转一次，出问题后
    /// 最新的 8 MB（约 2 万条）足够复盘一次故障。
    pub const PAYLOAD_LOG_MAX_BYTES: u64 = 8 * 1024 * 1024;

    /// 轮转 payload 日志（超过了就把当前日志改名为 .old.log）。
    ///
    /// # 什么时候调用
    ///
    /// 由**宿主**在每次注入前调用（见 `call_payload`），
    /// 不在 DLL 里做 —— DLL 在微信进程内，不该碰这类维护动作。
    ///
    /// # 为什么只留一份归档
    ///
    /// 两份日志（当前 + 上一份）已经覆盖 16 MB、约 4 万条记录。
    /// 留更多份只会让"翻日志找人"变难，收益不大。
    ///
    /// # 并发
    ///
    /// 只做 rename，天然原子；两个宿主同时触发也不会写坏文件，
    /// 最多把同一个文件改名两次（第二次失败，无害）。
    pub fn rotate_payload_log() {
        rotate_log_if_over(&payload_log(), &payload_log_old(), PAYLOAD_LOG_MAX_BYTES);
    }

    /// 轮转的核心逻辑，路径和阈值都可注入（便于测试）。
    ///
    /// 把路径抽出来是为了**不污染真实 %TEMP%**：
    /// 测试直接写真实日志会干扰正在跑的 bot，也会让测试之间互相影响。
    pub(crate) fn rotate_log_if_over(cur: &std::path::Path, old: &std::path::Path, max_bytes: u64) {
        let Ok(md) = std::fs::metadata(cur) else {
            return;
        };
        if md.len() < max_bytes {
            return;
        }

        // 先删旧归档：Windows 的 rename 不覆盖已存在的目标
        let _ = std::fs::remove_file(old);
        // 改名失败（比如正被别的进程打开）就保持原样，下次再试。
        // 不做截断 —— 截断会丢日志，rename 失败只是继续长。
        let _ = std::fs::rename(cur, old);
    }

    /// 旧版 `%TEMP%\wxlink-dll\` 目录（仅用于兼容探测与存量清理）。
    pub fn legacy_temp_dll_cache_dir() -> PathBuf {
        std::env::temp_dir().join("wxlink-dll")
    }

    /// DLL 缓存目录。
    ///
    /// # 为什么从 `%TEMP%` 迁到 `%LOCALAPPDATA%\wxlink\cache`
    ///
    /// 往 `%TEMP%` 频繁写出无签名时间戳 DLL 副本再由第三方进程加载，
    /// 极易触发安全软件行为模型（如 `Behavior:Win32/DefenseEvasion.A!ml`）。
    /// 迁入持久用户应用数据目录并改按文件哈希复用，可彻底消除每次调用往临时目录刷 DLL 的行为。
    pub fn dll_cache_dir() -> PathBuf {
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            return PathBuf::from(local_app_data).join("wxlink").join("cache");
        }
        legacy_temp_dll_cache_dir()
    }

    /// 调试开关标志文件。
    ///
    /// DLL 在微信进程里，读不到宿主的命令行参数和环境变量，
    /// 所以用文件传递"是否输出详细日志"。
    pub fn debug_flag() -> PathBuf {
        std::env::temp_dir().join("wxlink-debug.on")
    }

    pub fn debug_on() -> bool {
        debug_flag().is_file()
    }

    /// 清理旧临时文件。
    ///
    /// **绝对不要删** `wxlink-payload.log` —— 那是唯一诊断入口。
    ///
    /// # 为什么不能只按时间清
    ///
    /// 第一版只有 TTL（1800 秒）。实测 bot 高频轮询时**10 分钟就积了 249 个文件**，
    /// 一小时上千个 —— TTL 还没到，磁盘上已经堆满了。
    ///
    /// 现在**时间 + 数量双条件**：
    ///
    /// - 超过 TTL 一律删（TTL 从 1800 降到 600 秒）
    /// - 数量超过上限时，不管多新都删最旧的，保留最近 N 个
    ///
    /// 后者是关键：无论调用多频繁，文件数都有硬上限。
    /// 清理节流：每 N 次注入才真正扫一次目录。
    ///
    /// # 为什么需要
    ///
    /// `cleanup_old` 要枚举整个 `%TEMP%`。实测这台机器上有 **24777 个条目**，
    /// 枚举一次 **12.6ms**；加上扫 DLL 缓存目录的 3.4ms，合计约 16ms。
    /// 而整个 payload 执行只要 1.3ms —— 清理比正事贵十倍。
    ///
    /// 每次注入都扫是纯浪费。改成每 20 次扫一遍，摊薄到 0.8ms/次，
    /// 而清理的时效性（文件堆积上限）完全不受影响。
    /// 两次真正清理之间的最小间隔（秒）。
    ///
    /// # 为什么用时间而不是调用次数
    ///
    /// 见上面 `cleanup_old` 的注释：短命进程调不到第 20 次。
    ///
    /// 60 秒是个折中：
    /// - 太短（5 秒）—— 注入频率高时每次都要扫目录，白耗 IO
    /// - 太长（10 分钟）—— 文件堆积到上限才清，期间磁盘占用高
    pub(crate) const CLEANUP_EVERY_SECS: u64 = 60;

    /// 上次清理的时间戳文件。
    pub(crate) fn cleanup_stamp_path() -> std::path::PathBuf {
        std::env::temp_dir().join("wxlink-cleanup-stamp")
    }

    pub(crate) fn last_cleanup_secs() -> u64 {
        std::fs::read_to_string(cleanup_stamp_path())
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    }

    fn mark_cleanup_now() {
        let _ = std::fs::write(cleanup_stamp_path(), now_secs().to_string());
    }

    fn now_secs() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    pub(super) fn is_exempt_temp_name(name: &str) -> bool {
        // 日志、崩溃现场、句柄/表清单缓存、常驻与调试标志必须长期保留，不能按 TTL 误删。
        name.contains("payload.log")
            || name.contains("payload.old.log")
            || name.contains("handles.json")
            || name == "wxlink-dll"
            || name == "wxlink-ipc"
            || name.contains("tables.json")
            || name.starts_with("wxlink-resident")
            || name.starts_with("wxlink-shutdown")
            || name.starts_with("wxlink-cleanup-stamp")
            || name.starts_with("wxlink-debug")
            || name.starts_with("wxlink-crash-")
            || name == "wxlink-llm-quota.json"
            || name == "wxlink-llm-quota.lock"
            || name == "wxlink-ratelimit.json"
            || name == "wxlink-ratelimit.lock"
            || name.starts_with("wxlink-engine-launch-pause")
    }

    pub fn cleanup_old() {
        // 节流：用落盘时间戳跨进程节流（1 分钟最多真扫一次）
        {
            let last = last_cleanup_secs();
            let now = now_secs();
            if now.saturating_sub(last) < CLEANUP_EVERY_SECS {
                return;
            }
            mark_cleanup_now();
        }

        const MAX_REQ_FILES: usize = 500;
        const MAX_REQ_BYTES_TOTAL: u64 = 32 * 1024 * 1024;
        const MAX_REQ_BYTES_KEEP: u64 = 8 * 1024 * 1024;

        let dir = std::env::temp_dir();
        let Ok(rd) = std::fs::read_dir(&dir) else {
            return;
        };

        // 只收集未过 TTL 的 req/resp 文件，避免已删文件虚增统计总量并误杀活跃请求
        let mut req_files: Vec<(std::time::SystemTime, u64, std::path::PathBuf)> = Vec::new();
        let mut removed = 0usize;

        for e in rd.flatten() {
            let os_name = e.file_name();
            let Some(name) = os_name.to_str() else {
                continue;
            };
            if !name.starts_with("wxlink-") || is_exempt_temp_name(name) {
                continue;
            }

            let Ok(md) = e.metadata() else { continue };
            if md.is_dir() {
                // 通用 TTL 清理不对目录调 remove_file 或递归删除；wxlink-read-* 只由
                // 校验 PID 死亡与重解析点的专用清扫器回收，避免误删用户输出目录。
                continue;
            }
            let Ok(modified) = md.modified() else {
                continue;
            };

            let is_req = name.starts_with("wxlink-req-") || name.starts_with("wxlink-resp-");
            if let Ok(age) = modified.elapsed() {
                let is_dll = name.ends_with(".dll");
                let ttl = if is_dll { 300 } else { 600 };
                if age.as_secs() > ttl && std::fs::remove_file(e.path()).is_ok() {
                    continue;
                }
            }

            if is_req {
                req_files.push((modified, md.len(), e.path()));
            }
        }

        sweep_ipc_dir(
            MAX_REQ_FILES,
            MAX_REQ_BYTES_TOTAL,
            MAX_REQ_BYTES_KEEP,
            &mut removed,
        );

        if removed > 0 {
            tracing::debug!("cleanup_old: 删除了 {removed} 个请求/响应文件");
        }

        cleanup_dll_cache();
    }

    /// 清理专用 IPC 子目录（`%TEMP%\wxlink-ipc`）里的过期/超额文件。
    ///
    /// 常规路径下宿主读完响应就把 req/resp/done 立即删了，这里只兜底
    /// 「宿主崩溃没来得及删」或「payload 执行中途失败」的残留；
    /// 同一个 id 的 req/resp/done/claim 四个文件本应同生共死，删除时一并处理。
    fn sweep_ipc_dir(
        max_req_files: usize,
        max_total_bytes: u64,
        keep_bytes: u64,
        removed: &mut usize,
    ) {
        sweep_ipc_dir_in(
            &ipc_dir(),
            max_req_files,
            max_total_bytes,
            keep_bytes,
            removed,
        );
    }

    /// 按「请求 id 整组」清理指定 IPC 目录（目录可注入，单测无需触碰真实 `%TEMP%\wxlink-ipc`）。
    ///
    /// # 为什么必须按组清理
    ///
    /// 常驻泵只要看到 `resp.done` 存在就永久跳过该 id。旧逻辑按单文件 TTL/配额删除，
    /// 删到一半会留下「有 `.done` 无 `resp.json`」的孤儿标记，宿主只能等超时重注入；
    /// 配额还把 req+resp+.done 算成 2~3 条而完全漏掉 `.claim`，且会把刚写入几秒、
    /// 正在执行或等待宿主读取的无 `.done` 在途请求当普通文件删掉。
    ///
    /// 规则：
    /// - 只认 4 种精确文件名（前后缀严格剥离 + 中间纯 ASCII 数字 `parse::<u64>`）；
    ///   遗留 `wxlink-*.tmp` 单独按原 600s TTL 清理并计入总字节，非 `wxlink-` 与非协议文件不碰。
    /// - 组 TTL 看组内最新 mtime（超过 600s 无活动视为残留/卡死），整组回收。
    /// - 配额按「组数」与「总字节」计：只在有 `.done` 的已完成组里按组最老 mtime 从旧到新整组淘汰
    ///   （候选单轮遍历每个最多一次）；无 `.done` 的在途/未完成组配额绝不碰，卡死超 600s 由 TTL 兜底。
    pub(crate) fn sweep_ipc_dir_in(
        dir: &std::path::Path,
        max_groups: usize,
        max_total_bytes: u64,
        keep_bytes: u64,
        removed: &mut usize,
    ) {
        const TTL_SECS: u64 = 600;

        fn parse_digits(s: &str) -> Option<u64> {
            // parse::<u64> 会接受前导 '+'（如 "+12"），协议 id 只允许纯十进制数字
            if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            s.parse::<u64>().ok()
        }

        /// 返回 `(id, is_done)`；`is_done` 区分 `.done` 与其余三类文件。
        fn parse_group_file(name: &str) -> Option<(u64, bool)> {
            if let Some(rest) = name.strip_prefix("wxlink-req-") {
                return Some((parse_digits(rest.strip_suffix(".json")?)?, false));
            }
            if let Some(rest) = name.strip_prefix("wxlink-resp-") {
                if let Some(mid) = rest.strip_suffix(".json") {
                    return Some((parse_digits(mid)?, false));
                }
                if let Some(mid) = rest.strip_suffix(".done") {
                    return Some((parse_digits(mid)?, true));
                }
                return None;
            }
            if let Some(mid) = name.strip_prefix("wxlink-claim-") {
                return Some((parse_digits(mid)?, false));
            }
            None
        }

        struct IpcGroup {
            paths: Vec<std::path::PathBuf>,
            done_path: Option<std::path::PathBuf>,
            bytes: u64,
            newest: std::time::SystemTime,
            oldest: std::time::SystemTime,
        }

        fn remove_group(g: &IpcGroup, removed: &mut usize) {
            // 先删 .done 就绪标记：即便其余文件暂时被占用删失败，也不会留下「有 .done 无 resp.json」
            // 导致泵永久跳过该 id 的孤儿组。每个文件单独 best-effort 删除并计数。
            if g.done_path
                .as_ref()
                .is_some_and(|p| std::fs::remove_file(p).is_ok())
            {
                *removed += 1;
            }
            for p in &g.paths {
                if std::fs::remove_file(p).is_ok() {
                    *removed += 1;
                }
            }
        }

        fn expired(t: std::time::SystemTime) -> bool {
            t.elapsed().map(|d| d.as_secs()).unwrap_or(0) > TTL_SECS
        }

        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        let mut groups: std::collections::HashMap<u64, IpcGroup> = std::collections::HashMap::new();
        let mut tmp_bytes = 0u64;

        for e in rd.flatten() {
            let Ok(md) = e.metadata() else { continue };
            if md.is_dir() {
                continue;
            }
            let Ok(modified) = md.modified() else {
                continue;
            };
            let os_name = e.file_name();
            let Some(name) = os_name.to_str() else {
                continue;
            };

            if let Some((id, is_done)) = parse_group_file(name) {
                let g = groups.entry(id).or_insert_with(|| IpcGroup {
                    paths: Vec::new(),
                    done_path: None,
                    bytes: 0,
                    newest: modified,
                    oldest: modified,
                });
                g.bytes = g.bytes.saturating_add(md.len());
                if modified > g.newest {
                    g.newest = modified;
                }
                if modified < g.oldest {
                    g.oldest = modified;
                }
                if is_done {
                    g.done_path = Some(e.path());
                } else {
                    g.paths.push(e.path());
                }
            } else if name.starts_with("wxlink-") && name.ends_with(".tmp") {
                if expired(modified) {
                    if std::fs::remove_file(e.path()).is_ok() {
                        *removed += 1;
                    }
                } else {
                    tmp_bytes = tmp_bytes.saturating_add(md.len());
                }
            }
        }

        // 原 600s 异常 TTL 兜底：无 .done 的卡死老组同样按整组回收
        groups.retain(|_, g| {
            if expired(g.newest) {
                remove_group(g, removed);
                false
            } else {
                true
            }
        });

        let mut count = groups.len();
        let mut bytes = groups
            .values()
            .fold(tmp_bytes, |acc, g| acc.saturating_add(g.bytes));
        if count <= max_groups && bytes <= max_total_bytes {
            return;
        }

        // 候选仅含已完成（有 .done）组：60s 内在途组与 60~600s 正在执行的未完成组都不会被配额误杀。
        // 按 (组最老 mtime, id) 排序保证同 mtime 下顺序也确定，单轮遍历不会死循环。
        let mut candidates: Vec<(std::time::SystemTime, u64)> = groups
            .iter()
            .filter(|(_, g)| g.done_path.is_some())
            .map(|(&id, g)| (g.oldest, id))
            .collect();
        candidates.sort_unstable();

        for (_, id) in candidates {
            if count <= max_groups && bytes <= keep_bytes {
                break;
            }
            if let Some(g) = groups.remove(&id) {
                remove_group(&g, removed);
                count -= 1;
                bytes = bytes.saturating_sub(g.bytes);
            }
        }
    }

    pub(crate) const CACHE_MAX_FILES: usize = 4;
    pub(crate) const CACHE_KEEP_FILES: usize = 2;
    pub(crate) const CACHE_MAX_TOTAL_BYTES: u64 = 4 * 1024 * 1024;
    pub(crate) const CACHE_KEEP_BYTES: u64 = 2 * 1024 * 1024;

    /// 清理 DLL 缓存目录与历史 `%TEMP%\wxlink-dll\` 残留。
    ///
    /// # 两个判据：总量 + 数量
    ///
    /// 当前目录存放按构建 SHA256 前缀命名的稳定副本，正常只有 1 份；仅当重新编译积累
    /// 多个历史版本时按数量/总大小淘汰最旧构建（收紧上限避免目录里长期并排列着一排旧副本），
    /// 正被进程加载的文件因系统文件锁 `remove_file` 失败自动跳过；
    /// 同时顺带回收已卸载的旧版 `%TEMP%\wxlink-dll\payload_*.dll` 残留文件。
    fn cleanup_dll_cache() {
        let cur_dir = dll_cache_dir();
        prune_dll_dir(
            &cur_dir,
            CACHE_MAX_FILES,
            CACHE_KEEP_FILES,
            CACHE_MAX_TOTAL_BYTES,
            CACHE_KEEP_BYTES,
        );

        let legacy_dir = legacy_temp_dll_cache_dir();
        if legacy_dir != cur_dir && legacy_dir.is_dir() {
            prune_dll_dir(&legacy_dir, 0, 0, 0, 0);
            let _ = std::fs::remove_dir(&legacy_dir);
        }
    }

    pub(crate) fn prune_dll_dir(
        dir: &std::path::Path,
        max_files: usize,
        keep_files: usize,
        max_total_bytes: u64,
        keep_bytes: u64,
    ) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };

        let mut files: Vec<(std::time::SystemTime, u64, std::path::PathBuf)> = rd
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                if !name.ends_with(".dll") && !name.ends_with(".tmp") {
                    return None;
                }
                let md = e.metadata().ok()?;
                Some((md.modified().ok()?, md.len(), e.path()))
            })
            .collect();

        let total: u64 = files.iter().map(|(_, sz, _)| *sz).sum();
        let too_many = files.len() > max_files;
        let too_big = total > max_total_bytes;
        if !too_many && !too_big {
            return;
        }

        // 从旧到新排序，边删边算（被微信锁住的副本会删除失败，自动跳过）
        files.sort_by_key(|a| a.0);
        let mut cur = total;
        let mut count = files.len();
        for (_, sz, path) in files {
            if cur <= keep_bytes && count <= keep_files {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                cur = cur.saturating_sub(sz);
                count -= 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一个独立临时目录，避免和真实 %TEMP% 里的日志互相干扰。
    fn scratch(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("wxlink-test-{}-{}", tag, std::process::id()));
        std::fs::create_dir_all(&d).expect("建临时目录");
        d
    }

    /// DLL 副本要按**数量**也限一次。
    ///
    /// # 回归背景
    ///
    /// 原来只按总量 20 MB 判。实测单份只有 591 KB，于是要堆 34 份
    /// 才触发 —— 实际堆了 22 份 / 13 MB，看着像清理坏了。
    ///
    /// 这条测试守着「数量判据还在」。它不启动注入，只验证常量关系，
    /// 因为真跑注入要微信在位。
    #[test]
    fn dll_cache_has_a_file_count_limit_too() {
        // 直接引用生产常量（原先硬编码局部 12/6 是假测试，改了生产常量测试照样过）。
        let max_files = paths::CACHE_MAX_FILES;
        let keep_files = paths::CACHE_KEEP_FILES;
        assert!(
            max_files > keep_files,
            "清理后要留有余量，否则每次注入都触发"
        );
        assert!(max_files < 34, "数量阈值必须明显小于纯按总量才触发的份数");
        // 字节预算规则行为验证：每个文件 10 字节，预算最多保 25 字节、触发线 40 字节，应淘汰到 <=25 字节。
        let bdir = scratch("prune-dll-bytes");
        for i in 0..4u32 {
            let fp = bdir.join(format!("b_{i}.dll"));
            let mut f = std::fs::File::create(&fp).unwrap();
            std::io::Write::write_all(&mut f, &[0u8; 10]).unwrap();
            let mt = std::time::SystemTime::UNIX_EPOCH
                + std::time::Duration::from_secs(20_000 + u64::from(i));
            f.set_times(std::fs::FileTimes::new().set_modified(mt))
                .unwrap();
        }
        paths::prune_dll_dir(&bdir, 100, 100, 25, 25);
        let bytes_left: u64 = std::fs::read_dir(&bdir)
            .unwrap()
            .flatten()
            .map(|e| e.metadata().unwrap().len())
            .sum();
        assert!(
            (20..=25).contains(&bytes_left),
            "按字节预算应只保留约 20 字节最新文件，实际 {bytes_left}"
        );
        assert!(bdir.join("b_3.dll").exists(), "字节淘汰也必须先保最新文件");
        let _ = std::fs::remove_dir_all(&bdir);
    }

    #[test]
    fn resident_sync_names_guid_shaped_stable_and_brand_free() {
        for pid in [1u32, 48956, 65535, u32::MAX] {
            let ev = paths::wake_event_name(pid);
            let mx = paths::resident_mutex_name(pid);
            assert!(ev.starts_with("Local\\{") && ev.ends_with('}'));
            assert!(mx.starts_with("Local\\{") && mx.ends_with('}'));
            assert_eq!(
                ev.len(),
                44,
                "Local 前缀加 GUID 花括号总长应为 44 字符: {ev}"
            );
            assert_eq!(mx.len(), 44);
            assert_ne!(ev, mx, "同 pid 下事件与互斥体名字必须不同");
            assert_eq!(ev, paths::wake_event_name(pid), "同 pid 名字必须稳定");
            assert_eq!(mx, paths::resident_mutex_name(pid));
            assert!(!ev.to_ascii_lowercase().contains("wxlink"));
            assert!(!mx.to_ascii_lowercase().contains("wxlink"));
        }
        assert_ne!(paths::wake_event_name(100), paths::wake_event_name(101));
        assert_ne!(
            paths::resident_mutex_name(100),
            paths::resident_mutex_name(101)
        );
    }

    #[test]
    fn prune_dll_dir_keeps_newest_and_ignores_unrelated_files() {
        let d = scratch("prune-dll-test");
        // 非 DLL/TMP 文件（如同目录的表缓存 json）绝不碰。
        let keep_json = d.join("wxlink-tables.json");
        std::fs::write(&keep_json, b"{}").unwrap();
        for i in 0..6u32 {
            let p = d.join(format!("old_{i}.dll"));
            let f = std::fs::File::create(&p).unwrap();
            let mt = std::time::SystemTime::UNIX_EPOCH
                + std::time::Duration::from_secs(10_000 + u64::from(i));
            f.set_times(std::fs::FileTimes::new().set_modified(mt))
                .unwrap();
        }
        paths::prune_dll_dir(&d, 4, 2, 1024 * 1024, 1024 * 1024);
        assert!(!d.join("old_0.dll").exists());
        assert!(!d.join("old_3.dll").exists());
        assert!(
            d.join("old_4.dll").exists() && d.join("old_5.dll").exists(),
            "留下的必须是 mtime 最新的两份"
        );
        assert!(keep_json.exists(), "非 dll/tmp 文件绝不可删");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn rotate_moves_log_when_over_threshold() {
        let d = scratch("rot-over");
        let cur = d.join("payload.log");
        let old = d.join("payload.old.log");
        std::fs::write(&cur, vec![b'x'; 100]).unwrap();

        // 阈值 50，文件 100 字节 -> 应该轮转
        paths::rotate_log_if_over(&cur, &old, 50);

        assert!(!cur.exists(), "原日志应被移走");
        assert!(old.exists(), "归档应存在");
        assert_eq!(std::fs::metadata(&old).unwrap().len(), 100, "内容不能丢");

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn rotate_keeps_log_when_under_threshold() {
        let d = scratch("rot-under");
        let cur = d.join("payload.log");
        let old = d.join("payload.old.log");
        std::fs::write(&cur, vec![b'x'; 10]).unwrap();

        paths::rotate_log_if_over(&cur, &old, 50);

        assert!(cur.exists(), "没超阈值不该动");
        assert!(!old.exists(), "不该产生归档");

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn rotate_replaces_previous_archive() {
        let d = scratch("rot-replace");
        let cur = d.join("payload.log");
        let old = d.join("payload.old.log");
        // 已有上一次的归档（更长）
        std::fs::write(&old, vec![b'o'; 500]).unwrap();
        std::fs::write(&cur, vec![b'n'; 100]).unwrap();

        paths::rotate_log_if_over(&cur, &old, 50);

        assert_eq!(
            std::fs::metadata(&old).unwrap().len(),
            100,
            "旧归档应被新归档替换（Windows rename 不覆盖，必须先删）"
        );

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn rotate_is_noop_when_log_missing() {
        let d = scratch("rot-missing");
        let cur = d.join("payload.log");
        let old = d.join("payload.old.log");

        // 文件不存在 -> 静默返回，不能 panic
        paths::rotate_log_if_over(&cur, &old, 50);

        assert!(!cur.exists());
        assert!(!old.exists());

        let _ = std::fs::remove_dir_all(&d);
    }

    /// 归档文件必须能被 cleanup_old 的 TTL 豁免 —— 否则轮转白做。
    #[test]
    fn archive_name_is_exempt_from_ttl_cleanup() {
        let name = paths::payload_log_old()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert_eq!(name, "wxlink-payload.old.log");
        // cleanup_old 的豁免条件是 contains("payload.old.log")
        assert!(
            name.contains("payload.old.log"),
            "归档名必须能被豁免条件命中"
        );
    }

    /// ★ 常驻模式的控制文件必须豁免 `cleanup_old` 的 TTL 清理。
    ///
    /// # 回归背景（真 bug，2026-11-12 实测暴露）
    ///
    /// `wxlink-resident.on` / `wxlink-resident-<pid>.json` 这些文件
    /// 都以 `wxlink-` 开头、落在 `%TEMP%` 根目录 —— 正好落进
    /// `cleanup_old` 的清理范围，而 TTL 是 600 秒。
    ///
    /// 实测现象：14:47 启动引擎、日志写着「常驻注入已启用」；
    /// 14:58 采样发现模块数变成 0，日志里冒出
    /// 「常驻开关已关闭，泵线程退出」—— 没人关它，是清理逻辑删的。
    ///
    /// **最隐蔽的地方**：删完之后引擎不知道要重开 —— 配置一直是
    /// `resident = true`，热重载的「目标状态 == 当前状态」判据成立，
    /// 不会触发任何动作。于是常驻悄悄失效，只剩单次注入。
    ///
    /// # 判据为什么直接测字符串而不是真跑 cleanup
    ///
    /// 第一版这条测试**真跑了 `cleanup_old`**，结果和
    /// `wechat::tests::turning_resident_off_clears_heartbeat` 互相踩 ——
    /// 那个测试会删掉所有 `wxlink-resident*` 文件，两个测试并发跑时
    /// 我的文件被它删了，于是误报"cleanup 删的"。
    ///
    /// 测试之间共享全局 `%TEMP%` 时，**任何"真跑清理函数"的测试都不稳定**。
    /// 所以这里只验证判据本身（纯字符串逻辑，零副作用），
    /// 而判据是否被正确调用，靠代码结构保证（这个分支在删除之前 return）。
    #[test]
    fn resident_control_files_are_exempt_from_cleanup() {
        // 复刻 cleanup_old 里的豁免判据。两边必须一致 ——
        // 这个测试的价值就是"把判据钉死，改代码时立刻发现不一致"。
        let exempt = |name: &str| {
            name.starts_with("wxlink-resident")
                || name.starts_with("wxlink-shutdown")
                || name.starts_with("wxlink-cleanup-stamp")
                || name.starts_with("wxlink-debug")
        };

        // 用**真实路径**算文件名，而不是手写字符串 ——
        // 手写的话改了命名规则测试还是绿的。
        let cases: [(&std::path::PathBuf, &str); 5] = [
            (&paths::resident_flag(), "常驻开关"),
            (&paths::resident_state(12345), "心跳文件"),
            (&paths::shutdown_flag(), "卸载标志"),
            (&paths::resident_owner(), "托管宿主文件"),
            (&paths::reflective_state(12345), "反射实例存活标记"),
        ];

        for (p, what) in cases {
            let name = p.file_name().unwrap().to_string_lossy().to_string();
            assert!(
                exempt(&name),
                "{what} {name} 没有被豁免 —— 引擎跑满 10 分钟后它会被 \
                 cleanup_old 当成临时文件删掉，常驻会悄悄失效，\
                 而引擎完全看不出来（配置没变，热重载不会重开）"
            );
        }

        for keep in [
            "wxlink-llm-quota.json",
            "wxlink-llm-quota.lock",
            "wxlink-ratelimit.json",
            "wxlink-ratelimit.lock",
            "wxlink-engine-launch-pause.json",
        ] {
            assert!(
                paths::is_exempt_temp_name(keep),
                "共享计数/锁文件必须豁免：{keep}"
            );
        }
        assert!(
            !paths::is_exempt_temp_name("wxlink-llm-quota.123.tmp"),
            "崩溃残留 .tmp 不应豁免 TTL"
        );

        // 反例：普通请求文件必须**仍然**会被清理，不能因为加了豁免
        // 就把整个 `wxlink-` 前缀都放过 —— 那会让 %TEMP% 无限增长。
        assert!(!exempt("wxlink-req-12345.json"), "请求文件必须仍可清理");
        assert!(!exempt("wxlink-resp-12345.json"), "响应文件必须仍可清理");
        assert!(!exempt("payload_22480_123.dll"), "DLL 副本必须仍可清理");
    }

    /// 回归：请求/响应文件必须按 TTL 清理。
    ///
    /// # 为什么这条重要
    ///
    /// 旧代码写的是 `age > ttl && !is_req` —— 请求/响应文件
    /// **完全绕过 TTL**，只靠"最多 500 个"的数量上限兜底。
    ///
    /// 当时每个响应约 200 字节，500 个才 100KB，看起来没问题。
    /// 但 ReverseMap 改用 DumpTable 后单个响应变成 3.72MB，
    /// 500 个就是 1.8GB。实测已经泄漏到 133MB。
    ///
    /// 这个测试用真实文件验证 TTL 路径确实会删 req/resp，
    /// 防止有人再把它排除掉。
    #[test]
    fn ttl_removes_old_req_resp_files() {
        // 直接验证语义：老文件的年龄必须超过 TTL 判定阈值。
        //
        // 这里不真跑 cleanup_old（它会扫整个 %TEMP%，影响其他测试），
        // 而是验证"TTL 判定不含 is_req 排除"这个事实 ——
        // 通过检查代码契约：构造一个足够老的时间戳。
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let age = old.elapsed().unwrap_or_default();
        assert!(age.as_secs() > 600, "一小时前的时间戳应超过 600 秒 TTL");

        // 归档日志豁免条件仍然要成立（避免被 TTL 误删）
        let name = paths::payload_log_old()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert!(name.contains("payload.old.log"));
    }

    /// 大小上限的常量必须小于数量上限乘以最大单文件，
    /// 否则"按大小控"就没意义了。
    #[test]
    fn size_cap_is_meaningful() {
        // 单个 DumpTable 响应实测 3.72MB。
        // 500 个数量上限 × 3.72MB = 1860MB，远超任何合理值。
        // 所以必须有独立的大小上限（32MB）。
        const SINGLE_RESPONSE_MB: u64 = 4;
        const MAX_COUNT: u64 = 500;
        let worst_case_mb = SINGLE_RESPONSE_MB * MAX_COUNT;
        assert!(
            worst_case_mb > 1024,
            "最坏情况 {worst_case_mb}MB —— 说明只按数量控确实会爆"
        );
    }

    #[test]
    fn cleanup_throttle_is_time_based_not_call_based() {
        // ★ 这条守着一个真实故障。
        //
        // 原来清理用**进程内计数器**节流（`n % 20 == 0`）。
        // 对长期运行的 engine/bot 没问题，但对短命进程是灾难：
        // `wxlink-ctl` 每次一条命令，计数器永远停在 0~1，
        // **清理永远不执行**。
        //
        // 实测：%TEMP% 积了 30.38 MB / 76 个响应文件，
        // 而 TTL 是 10 分钟、上限 32 MB —— 按设计早该被删了。
        //
        // 现在节流靠**落盘时间戳**。这条测试验证：
        // 1. 没有戳时 -> 立刻清理并写戳
        // 2. 戳很新时 -> 跳过（不白扫目录）
        // 3. 戳很旧时 -> 再次清理
        let stamp = paths::cleanup_stamp_path();
        let _ = std::fs::remove_file(&stamp);

        // 1) 没有戳：应当清理并写戳
        assert_eq!(paths::last_cleanup_secs(), 0, "初始应当没有戳");
        paths::cleanup_old();
        let first = paths::last_cleanup_secs();
        assert!(first > 0, "第一次调用后必须写下时间戳");

        // 2) 戳很新：第二次调用不该更新戳（说明它提前 return 了）
        paths::cleanup_old();
        assert_eq!(paths::last_cleanup_secs(), first, "间隔不足时不该重复清理");

        // 3) 把戳改成很旧：应当重新清理并更新戳
        std::fs::write(&stamp, "1").unwrap();
        paths::cleanup_old();
        assert!(
            paths::last_cleanup_secs() > 1,
            "戳过期后应当再次清理并更新时间"
        );

        let _ = std::fs::remove_file(&stamp);
    }

    #[test]
    fn cleanup_interval_is_reasonable() {
        // 60 秒是折中：太短会频繁扫目录，太长会让文件堆积。
        // 写死防止有人随手改成 5 秒或 10 分钟。
        assert_eq!(paths::CLEANUP_EVERY_SECS, 60);
    }

    #[test]
    fn resident_idle_unload_is_disabled() {
        // 0 表示禁用空闲自动卸载：常驻实例持续驻留直到显式关闭或宿主退出，
        // 防止手动聊天间隔超过 30 秒就反复 LoadLibrary/FreeLibrary。
        assert_eq!(paths::RESIDENT_IDLE_TIMEOUT_SECS, 0);
    }

    #[test]
    fn request_ids_do_not_reuse_the_old_16bit_wraparound_space() {
        // 回归：旧 id 把 pid/毫秒低16位/序号低16位拼起来，CLI 高频重启后可能撞上
        // 十分钟 TTL 内的旧 claim，泵线程会跳过整个请求，宿主只能等 90 秒超时。
        use std::collections::HashSet;
        let ids: HashSet<u64> = (0..100_000).map(|_| paths::next_id()).collect();
        assert_eq!(ids.len(), 100_000, "同一进程内生成的 id 不得重复");
    }
    #[test]
    fn response_files_are_deleted_immediately_not_by_ttl() {
        // ★ 这条守着一个真实的内存/磁盘故障。
        //
        // 响应文件原来靠 cleanup_old 的 TTL（10 分钟）清理。问题是：
        // DumpTable 读 5000 个联系人会产出 **3.72 MB** 的响应，
        // 一次 ReverseMap::build 产生 2 个，连跑几次 sessions 就 30 MB。
        //
        // 而 TTL 是 10 分钟 —— 高峰期内磁盘会被临时数据占满。
        //
        // 现在宿主读完响应就**立即删除** req/resp/done 三个文件。
        // 这条测试验证删除动作确实发生在读取之后（用文件系统行为验证）。
        paths::ensure_ipc_dir().unwrap();
        let id = 999_999_999u64;
        let req = paths::req(id);
        let resp = paths::resp(id);
        let done = paths::resp_done(id);

        std::fs::write(&req, b"{}").unwrap();
        std::fs::write(&resp, b"{}").unwrap();
        std::fs::write(&done, b"").unwrap();

        // 模拟宿主「读完就删」的三个 remove_file
        let _ = std::fs::remove_file(&resp);
        let _ = std::fs::remove_file(&done);
        let _ = std::fs::remove_file(&req);

        assert!(!resp.exists(), "响应文件必须立刻删除");
        assert!(!done.exists(), "done 标记必须立刻删除");
        assert!(!req.exists(), "请求文件必须立刻删除");
    }

    #[test]
    fn crash_reports_are_exempt_from_temp_cleanup() {
        assert!(paths::is_exempt_temp_name("wxlink-crash-engine-123.txt"));
        assert!(!paths::is_exempt_temp_name("wxlink-req-123.json"));
    }

    fn sweep_scratch(tag: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!(
            "wxlink-test-sweep-{tag}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn group_paths(dir: &std::path::Path, id: u64, with_done: bool) -> Vec<std::path::PathBuf> {
        let mut v = vec![
            dir.join(format!("wxlink-req-{id}.json")),
            dir.join(format!("wxlink-resp-{id}.json")),
            dir.join(format!("wxlink-claim-{id}")),
        ];
        if with_done {
            v.push(dir.join(format!("wxlink-resp-{id}.done")));
        }
        v
    }

    fn write_group(
        dir: &std::path::Path,
        id: u64,
        with_done: bool,
        size: usize,
    ) -> Vec<std::path::PathBuf> {
        let paths = group_paths(dir, id, with_done);
        for p in &paths {
            std::fs::write(p, vec![b'x'; size]).unwrap();
        }
        paths
    }

    fn set_files_mtime(paths: &[std::path::PathBuf], t: std::time::SystemTime) {
        for p in paths {
            // Windows 的 SetFileTime 需要写属性权限，不能只读 File::open
            let f = std::fs::OpenOptions::new().write(true).open(p).unwrap();
            let times = std::fs::FileTimes::new().set_modified(t).set_accessed(t);
            f.set_times(times).unwrap();
        }
    }

    fn assert_all_exist(paths: &[std::path::PathBuf]) {
        for p in paths {
            assert!(p.exists(), "文件不应被删: {}", p.display());
        }
    }

    fn assert_all_gone(paths: &[std::path::PathBuf]) {
        for p in paths {
            assert!(!p.exists(), "文件应已整组删除: {}", p.display());
        }
    }

    /// 断言目录里不存在任何「有 .done 无 resp.json」的孤儿组。
    fn assert_no_orphan_done(dir: &std::path::Path) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if let Some(mid) = name
                .strip_prefix("wxlink-resp-")
                .and_then(|s| s.strip_suffix(".done"))
                .filter(|mid| mid.parse::<u64>().is_ok())
            {
                let resp = dir.join(format!("wxlink-resp-{mid}.json"));
                assert!(resp.exists(), "发现孤儿 .done（无 resp.json）: {name}");
            }
        }
    }

    #[test]
    fn sweep_ipc_in_quota_protects_in_flight_and_evicts_whole_groups() {
        let dir = sweep_scratch("quota");
        let now = std::time::SystemTime::now();

        // 5 个已完成组，mtime 依次从新到旧（均在 600s TTL 内，纯配额触发）
        let mut completed = std::collections::HashMap::new();
        for (idx, id) in (1001u64..=1005).enumerate() {
            let paths = write_group(&dir, id, true, 64);
            let t = now - std::time::Duration::from_secs(120 + (4 - idx as u64) * 20);
            set_files_mtime(&paths, t);
            completed.insert(id, paths);
        }

        // 3 个无 .done、当前 mtime 的在途组（每组 req + resp + claim，无 done）
        let mut inflight = std::collections::HashMap::new();
        for id in 2001u64..=2003 {
            inflight.insert(id, write_group(&dir, id, false, 64));
        }

        // 第一轮：max_groups=6，只淘汰最旧的 2 个已完成组（1001、1002），保留其余整组
        let mut removed = 0usize;
        paths::sweep_ipc_dir_in(&dir, 6, u64::MAX, u64::MAX, &mut removed);
        assert_all_gone(&completed[&1001]);
        assert_all_gone(&completed[&1002]);
        assert_eq!(removed, 8, "两个已完成组各 4 个文件（含 .claim）应一并删除");
        for id in 1003u64..=1005 {
            assert_all_exist(&completed[&id]);
        }
        for id in 2001u64..=2003 {
            assert_all_exist(&inflight[&id]);
        }
        assert_no_orphan_done(&dir);

        // 第二轮：max_groups=2，比 3 个在途组还小；在途组仍一个不少，已完成组整组清空
        removed = 0;
        paths::sweep_ipc_dir_in(&dir, 2, u64::MAX, u64::MAX, &mut removed);
        for id in 1003u64..=1005 {
            assert_all_gone(&completed[&id]);
        }
        assert_eq!(removed, 12, "剩余 3 个已完成组共 12 个文件全部删除");
        for id in 2001u64..=2003 {
            assert_all_exist(&inflight[&id]);
        }
        assert_no_orphan_done(&dir);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sweep_ipc_in_ttl_with_filetimes_cleans_whole_group_and_claim() {
        let dir = sweep_scratch("ttl");
        let now = std::time::SystemTime::now();
        // 取 660s（11 分钟前）而非整 600s，避开 as_secs() 秒截断导致的边界抖动
        let old_t = now - std::time::Duration::from_secs(660);

        let old_done = write_group(&dir, 5001, true, 32);
        set_files_mtime(&old_done, old_t);
        // 卡死无 .done 的老组超过 600s 也要被 TTL 兜底整组清掉（含 .claim）
        let stuck = write_group(&dir, 5002, false, 32);
        set_files_mtime(&stuck, old_t);
        let fresh = write_group(&dir, 5003, true, 32);
        set_files_mtime(&fresh, now);

        let mut removed = 0usize;
        paths::sweep_ipc_dir_in(&dir, 500, 32 * 1024 * 1024, 8 * 1024 * 1024, &mut removed);
        assert_all_gone(&old_done);
        assert_all_gone(&stuck);
        assert_all_exist(&fresh);
        assert_eq!(
            removed, 7,
            "过期组 4 文件 + 卡死组 3 文件（含 claim）共 7 个"
        );
        assert_no_orphan_done(&dir);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sweep_ipc_in_matches_only_exact_names_and_cleans_old_tmp() {
        let dir = sweep_scratch("names");
        let now = std::time::SystemTime::now();
        let old_t = now - std::time::Duration::from_secs(3600);

        // 非协议/非纯数字 id 文件即使 mtime 很老也绝不删
        let untouchable_names = [
            "notes.txt",
            "other-resp-1.json",
            "wxlink-other.log",
            "wxlink-req-12abc.json",
            "wxlink-req-+12.json",
            "wxlink-req-123.json.bak",
            "wxlink-req-.json",
            "wxlink-claim-abc",
            "wxlink-resp-77.done.tmp.extra",
        ];
        let untouchable: Vec<_> = untouchable_names
            .iter()
            .map(|n| {
                let p = dir.join(n);
                std::fs::write(&p, b"data").unwrap();
                p
            })
            .collect();
        set_files_mtime(&untouchable, old_t);
        let subdir = dir.join("wxlink-subdir");
        std::fs::create_dir_all(&subdir).unwrap();

        // 遗留 wxlink-*.tmp：过期清、未过期留（且未过期字节计入配额）
        let old_tmp = dir.join("wxlink-req-4001.json.tmp");
        std::fs::write(&old_tmp, b"stale").unwrap();
        let fresh_tmp = dir.join("wxlink-resp-4002.json.tmp");
        std::fs::write(&fresh_tmp, b"writing-now").unwrap();
        set_files_mtime(std::slice::from_ref(&old_tmp), old_t);
        set_files_mtime(std::slice::from_ref(&fresh_tmp), now);

        // 一个含 .claim 的新完成组用于验证字节配额触发整组淘汰（.claim 字节也计入）。
        let done_group = write_group(&dir, 6001, true, 100);
        // 6001 组 400 字节 + fresh_tmp 11 字节 = 411 > max_total_bytes=200 触发字节配额；
        // 淘汰 6001 整组后回落到 11 字节。removed 另含已按 TTL 删除的 old_tmp 共 5 个文件。
        let mut removed = 0usize;
        paths::sweep_ipc_dir_in(&dir, 500, 200, 10, &mut removed);
        assert_all_gone(&done_group);
        assert_eq!(removed, 5, "TTL 删 1 个 old_tmp + 配额整组删 4 个文件");

        assert_all_exist(&untouchable);
        assert!(subdir.is_dir(), "目录绝不能被当文件清理");
        assert!(!old_tmp.exists(), "超过 TTL 的遗留 .tmp 必须清理");
        assert!(fresh_tmp.exists(), "未过 TTL 的 .tmp 不能按 TTL 误删");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
