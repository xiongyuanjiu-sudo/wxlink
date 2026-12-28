//! 在线媒体适配层：把离线媒体索引接到只读 Service、内存密钥探测与语音提取。
//!
//! 纯离线部分（`.dat` 解密、本地图片/文件/视频索引与物化）已下沉到
//! [`wxlink_media`]；它不依赖 core、不接触进程或注入。这里保留旧
//! `wxlink_core::media::*` 入口与 [`MediaIndex`] 包装类型，在线补全仍只走既有
//! 只读 Service 路径。离线归档库直接使用 `wxlink-media`，不再反向依赖 core。

use std::fs;
use std::path::{Path, PathBuf};

pub use wxlink_archive::export::sanitize_filename;
use wxlink_media::MediaIndex as LocalMediaIndex;
pub use wxlink_media::{
    account_wxid_candidates, collect_kvcomm_codes, decrypt_dat, decrypt_dat_file, decrypt_wxgf_raw,
    derive_v2_image_key_from_kvcomm, detect_image_header, detect_tail_xor, extract_wxgf_hevc,
    find_v2_image_key_in_buffer, parse_aes16_key, resolve_account_from_path, v2_sample_priority,
    DecryptedMedia, ImageKind, MediaOutput, MediaResolution, V1_AES_KEY, V1_MAGIC, V2_MAGIC,
    V2_TRAILER_LEN,
};

use crate::keyfind::ProcessMem;
use crate::service::Service;

/// 只读扫描运行中微信进程私有内存，寻找能解密 V2 `.dat` 首块的 16 字节 AES 密钥。
///
/// 默认硬上限 45 秒（满足项目「单次实验 ≤ 60 秒」红线），超时即返回 `Ok(None)`。
pub fn find_v2_image_key_in_process(
    pid: u32,
    sample_dat: &[u8],
) -> Result<Option<[u8; 16]>, String> {
    find_v2_image_key_in_process_bounded(pid, sample_dat, std::time::Duration::from_secs(45))
}

/// 带明确时间预算的只读 V2 密钥扫描：每个内存区域读取前后检查截止时间，到点立即收工。
pub fn find_v2_image_key_in_process_bounded(
    pid: u32,
    sample_dat: &[u8],
    budget: std::time::Duration,
) -> Result<Option<[u8; 16]>, String> {
    if sample_dat.len() < 31 || !sample_dat.starts_with(&V2_MAGIC) {
        return Err("样本不是有效的 V2 .dat 文件".into());
    }
    let deadline = std::time::Instant::now() + budget;
    let mut sample_block = [0u8; 16];
    sample_block.copy_from_slice(&sample_dat[15..31]);

    let mut handle = ProcessMem::open(pid).map_err(|e| e.to_string())?;
    let mut regions = handle.regions().map_err(|e| e.to_string())?;
    regions.retain(|r| r.kind == 0x20000);
    regions.sort_by_key(|r| {
        (
            r.kind_rank(),
            std::cmp::Reverse(r.size.min(64 * 1024 * 1024)),
        )
    });

    let mut scratch = Vec::new();
    for r in &regions {
        if std::time::Instant::now() >= deadline {
            return Ok(None);
        }
        if r.size == 0 || r.size > 256 * 1024 * 1024 {
            continue;
        }
        let Some(got) = handle.read_into(r.base, r.size, &mut scratch) else {
            continue;
        };
        if let Some(key) = find_v2_image_key_in_buffer(&scratch[..got], &sample_block) {
            return Ok(Some(key));
        }
    }
    Ok(None)
}

/// 自动定位微信账号数据根目录（包含 `db_storage` 与 `msg` 的目录）。
///
/// 显式参数优先；未传时与实时数据库快照共用 `live_read` 规则（含 `WXLINK_ACCOUNT_DIR`），
/// 防止数据库与媒体各自挑到不同账号目录。
pub fn find_account_dir(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return resolve_account_from_path(p);
    }
    if crate::live_read::env_account_dir_raw().is_some() {
        return crate::live_read::find_default_account_root();
    }
    if let Some(found) = crate::live_read::find_default_account_root() {
        return Some(found);
    }
    for p in crate::sender::db_paths_from_handles_cache() {
        if let Some(found) = resolve_account_from_path(Path::new(&p)) {
            return Some(found);
        }
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let base = PathBuf::from(profile)
            .join("Documents")
            .join("xwechat_files");
        if let Some(found) = resolve_account_from_path(&base) {
            return Some(found);
        }
    }
    None
}

/// 在线媒体索引包装：离线定位/解密委托给 `wxlink-media`，本层只加在线增强。
#[derive(Debug, Clone, Default)]
pub struct MediaIndex {
    inner: LocalMediaIndex,
    voice_table_hint: Option<String>,
    pub v2_probe_attempted: bool,
}

impl MediaIndex {
    pub fn build(
        account_root: Option<&Path>,
        session_wxid: &str,
        v2_key: Option<[u8; 16]>,
    ) -> Self {
        Self {
            inner: LocalMediaIndex::build(account_root, session_wxid, v2_key),
            voice_table_hint: None,
            v2_probe_attempted: false,
        }
    }

    pub fn account_root(&self) -> Option<&Path> {
        self.inner.account_root()
    }

    /// 构造轻量索引（不预扫目录），供按 md5 精确 SQL 补全路径后内存解密。
    pub fn for_exact_lookup(
        account_root: Option<&Path>,
        session_wxid: &str,
        v2_key: Option<[u8; 16]>,
    ) -> Self {
        Self {
            inner: LocalMediaIndex::empty_for_session(account_root, session_wxid, v2_key),
            voice_table_hint: None,
            v2_probe_attempted: false,
        }
    }

    /// 在内存中读取并解密一条图片消息，并返回是否从原图回退到了缩略图。
    pub fn read_image_bytes_with_fallback(
        &self,
        msg: &wxlink_message::ParsedMessage,
        create_time: i64,
    ) -> Result<(Vec<u8>, &'static str, bool), String> {
        self.inner.read_image_bytes_with_fallback(msg, create_time)
    }

    /// 优先解码原图（含微信 4.2 私有 `wxgf` → HEVC → `ffmpeg` 纯内存管道转 JPEG），
    /// 失败或本机无 `ffmpeg` 时再自动回退同 `md5` 的 `_t.dat` 缩略图。
    pub fn read_image_best_bytes(
        &self,
        msg: &wxlink_message::ParsedMessage,
        create_time: i64,
        xor_hint: Option<u8>,
    ) -> Result<(Vec<u8>, &'static str, bool), String> {
        const MAX_READ_BYTES: u64 = 32 * 1024 * 1024;
        let candidates = self.inner.find_image_candidates(msg, create_time);
        if candidates.is_empty() {
            return Err("not_downloaded".to_string());
        }
        let v2_key = self.inner.v2_key();
        let mut saw_key_missing = false;
        let mut primary_err: Option<String> = None;
        for (idx, src) in candidates.iter().enumerate() {
            let Ok(meta) = fs::metadata(src) else {
                continue;
            };
            if meta.len() > MAX_READ_BYTES {
                if primary_err.is_none() {
                    primary_err = Some(format!(
                        "图片文件过大（{} 字节），超过 32MB 上限",
                        meta.len()
                    ));
                }
                continue;
            }
            let raw = match fs::read(src) {
                Ok(b) => b,
                Err(e) => {
                    if primary_err.is_none() {
                        primary_err = Some(format!("读取图片文件失败：{e}"));
                    }
                    continue;
                }
            };
            let is_thumb = src
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.to_ascii_lowercase().ends_with("_t"));
            if let Some(kind) = detect_image_header(&raw) {
                return Ok((raw, kind.mime(), idx > 0 && is_thumb));
            }
            match decrypt_dat(&raw, v2_key, xor_hint) {
                Ok(dec) => return Ok((dec.bytes, dec.kind.mime(), idx > 0 && is_thumb)),
                Err(e) if e == "unsupported_wxgf_format" => {
                    match decrypt_wxgf_raw(&raw, v2_key, xor_hint)
                        .and_then(|w| decode_wxgf_to_jpeg(&w))
                    {
                        Ok(jpg) => return Ok((jpg, "image/jpeg", false)),
                        Err(we) => {
                            if primary_err.is_none() {
                                primary_err = Some(format!("unsupported_wxgf_format: {we}"));
                            }
                        }
                    }
                }
                Err(e) => {
                    if e == "encrypted_v2_key_missing" {
                        saw_key_missing = true;
                    }
                    if primary_err.is_none() {
                        primary_err = Some(e);
                    }
                }
            }
        }
        if saw_key_missing {
            Err("encrypted_v2_key_missing".to_string())
        } else {
            Err(primary_err.unwrap_or_else(|| "not_downloaded".to_string()))
        }
    }

    /// 在内存中读取并解密一条图片消息，不写任何输出文件。
    pub fn read_image_bytes(
        &self,
        msg: &wxlink_message::ParsedMessage,
        create_time: i64,
    ) -> Result<(Vec<u8>, &'static str), String> {
        self.inner.read_image_bytes(msg, create_time)
    }

    pub fn set_v2_key(&mut self, key: [u8; 16]) {
        self.inner.set_v2_key(key);
    }

    pub fn v2_key(&self) -> Option<[u8; 16]> {
        self.inner.v2_key()
    }

    pub fn has_files(&self) -> bool {
        self.inner.has_files()
    }

    /// 找出一个 V2 `.dat` 样本文件，用于按需只读探测账号 V2 图片密钥。
    pub fn first_v2_sample(&self) -> Option<PathBuf> {
        self.inner.first_v2_sample()
    }

    /// 从在线 `hardlink.db` 按当前会话 `session_hash` 精确补全 `md5 -> 本地 .dat 路径` 映射
    /// （微信 4.x 图片 XML 里的 `md5` 与磁盘 `.dat` 命名不同，全靠此表桥接）。
    pub fn enrich_from_service(&mut self, svc: &Service) {
        let Some(root) = self.inner.account_root().map(Path::to_path_buf) else {
            return;
        };
        let session_hash = self.inner.session_hash().to_string();
        let sh = session_hash.replace('\'', "''");
        let q = format!(
            "SELECT h.md5, h.file_name, COALESCE(d2.username, '') \
             FROM image_hardlink_info_v4 h \
             JOIN dir2id d1 ON d1.rowid = h.dir1 \
             LEFT JOIN dir2id d2 ON d2.rowid = h.dir2 \
             WHERE d1.username = '{sh}'"
        );
        if let Ok(rs) = svc.sql("hardlink.db", &q) {
            if let Some(first) = rs.first() {
                let session_attach_dir = root.join("msg").join("attach").join(&session_hash);
                for row in &first.rows {
                    if row.len() >= 3 && !row[0].is_empty() && !row[1].is_empty() {
                        let md5_low = row[0].to_ascii_lowercase();
                        let ym = row[2].as_str();
                        let fname = row[1].as_str();
                        if !ym.is_empty() {
                            let img_dir = session_attach_dir.join(ym).join("Img");
                            let cand = img_dir.join(fname);
                            if cand.is_file() {
                                self.inner.insert_md5_candidate(md5_low.clone(), cand);
                                self.insert_image_siblings(&md5_low, &img_dir, fname);
                                continue;
                            }
                        }
                        if let Some(found) = self.inner.name_candidate(fname) {
                            if let Some(parent) = found.parent().map(Path::to_path_buf) {
                                self.insert_image_siblings(&md5_low, &parent, fname);
                            }
                            self.inner.insert_md5_candidate(md5_low, found);
                        }
                    }
                }
            }
        }
    }

    /// 按消息列表里的具体 MD5 集合，从 `hardlink.db` 补充跨会话转发图片、文件与视频路径。
    pub fn enrich_for_md5s(&mut self, svc: &Service, md5s: &[String]) {
        let Some(root) = self.inner.account_root().map(Path::to_path_buf) else {
            return;
        };
        let missing = self.inner.missing_md5s(md5s);
        if missing.is_empty() {
            return;
        }
        let mut queries: Vec<(String, String)> = Vec::new();
        // 每块最多 200 个 md5，单次 sql_batch 查完 image/file/video 三张硬链接表
        for chunk in missing.chunks(200) {
            let in_list = chunk
                .iter()
                .map(|m| format!("'{}'", m.replace('\'', "''")))
                .collect::<Vec<_>>()
                .join(",");
            queries.push((
                "hardlink.db".into(),
                format!(
                    "SELECT 'img', h.md5, h.file_name, COALESCE(d1.username, ''), COALESCE(d2.username, '') \
                     FROM image_hardlink_info_v4 h \
                     LEFT JOIN dir2id d1 ON d1.rowid = h.dir1 \
                     LEFT JOIN dir2id d2 ON d2.rowid = h.dir2 \
                     WHERE h.md5 IN ({in_list})"
                ),
            ));
            queries.push((
                "hardlink.db".into(),
                format!(
                    "SELECT 'file', h.md5, h.file_name, COALESCE(d1.username, ''), '' \
                     FROM file_hardlink_info_v4 h \
                     LEFT JOIN dir2id d1 ON d1.rowid = h.dir1 \
                     WHERE h.md5 IN ({in_list})"
                ),
            ));
            queries.push((
                "hardlink.db".into(),
                format!(
                    "SELECT 'video', h.md5, h.file_name, COALESCE(d1.username, ''), '' \
                     FROM video_hardlink_info_v4 h \
                     LEFT JOIN dir2id d1 ON d1.rowid = h.dir1 \
                     WHERE h.md5 IN ({in_list})"
                ),
            ));
        }
        if let Ok(rs) = svc.sql_batch(queries) {
            let msg_dir = root.join("msg");
            let msg_attach_dir = msg_dir.join("attach");
            let msg_file_dir = msg_dir.join("file");
            let msg_video_dir = msg_dir.join("video");
            for r in rs {
                for row in r.rows {
                    if row.len() < 5 || row[1].is_empty() || row[2].is_empty() {
                        continue;
                    }
                    let md5_low = row[1].to_ascii_lowercase();
                    match row[0].as_str() {
                        "img" if !row[3].is_empty() && !row[4].is_empty() => {
                            let img_dir = msg_attach_dir.join(&row[3]).join(&row[4]).join("Img");
                            let cand = img_dir.join(&row[2]);
                            if cand.is_file() {
                                self.inner.insert_md5_candidate(md5_low.clone(), cand);
                            }
                            // 微信 4.2 原图常为私有 wxgf 格式，同时登记同 stem 的 _h/_t.dat 供自动回退
                            self.insert_image_siblings(&md5_low, &img_dir, &row[2]);
                        }
                        "file" if !row[3].is_empty() => {
                            let cand = msg_file_dir.join(&row[3]).join(&row[2]);
                            if cand.is_file() {
                                self.inner.insert_md5_candidate(md5_low, cand);
                            }
                        }
                        "video" if !row[3].is_empty() => {
                            let dir = msg_video_dir.join(&row[3]);
                            let primary = dir.join(&row[2]);
                            if primary.is_file() {
                                self.inner.insert_md5_candidate(md5_low.clone(), primary);
                            }
                            // 完整 .mp4 尚未下载时，尝试同 stem 的封面缩略图（.jpg / _thumb.jpg）
                            let stem = Path::new(&row[2])
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .unwrap_or("");
                            if !stem.is_empty() {
                                for ext in [".mp4", ".jpg", "_thumb.jpg"] {
                                    let sib = dir.join(format!("{stem}{ext}"));
                                    if sib.is_file() {
                                        self.inner.insert_md5_candidate(md5_low.clone(), sib);
                                    }
                                }
                            }
                        }
                        _ => continue,
                    }
                }
            }
        }
    }

    /// 在 `Img/` 目录中登记同 `stem` 的原图、`_h` 高清与 `_t` 缩略图 `.dat` 候选。
    fn insert_image_siblings(&mut self, md5_low: &str, img_dir: &Path, file_name: &str) {
        let stem_raw = Path::new(file_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        let base = stem_raw
            .strip_suffix("_t")
            .or_else(|| stem_raw.strip_suffix("_h"))
            .unwrap_or(stem_raw);
        if base.is_empty() {
            return;
        }
        for suffix in ["", "_h", "_t"] {
            let sib = img_dir.join(format!("{base}{suffix}.dat"));
            if sib.is_file() {
                self.inner.insert_md5_candidate(md5_low.to_string(), sib);
            }
        }
    }

    /// 定位并物化（解密 / 复制 / 提取）一条消息的附件媒体。
    ///
    /// 图片、文件、视频、表情完全由离线层完成；只有语音提取与 hardlink 补全
    /// 需要 `svc_opt`。没有 Service 时语音明确报 `db_voice_offline`，不尝试注入。
    pub fn resolve_message(
        &mut self,
        msg: &wxlink_message::ParsedMessage,
        msg_id: &str,
        create_time: i64,
        output: &MediaOutput,
        svc_opt: Option<&Service>,
    ) -> MediaResolution {
        if msg.kind == "voice" {
            self.resolve_voice(msg, msg_id, create_time, output, svc_opt)
        } else {
            self.inner.resolve_message(msg, msg_id, create_time, output)
        }
    }

    fn resolve_voice(
        &mut self,
        msg: &wxlink_message::ParsedMessage,
        msg_id: &str,
        create_time: i64,
        output: &MediaOutput,
        svc_opt: Option<&Service>,
    ) -> MediaResolution {
        if !output.copy_assets {
            return MediaResolution {
                status: if svc_opt.is_some() {
                    "db_voice_available"
                } else {
                    "db_voice_offline"
                }
                .into(),
                ..Default::default()
            };
        }
        let Some(svc) = svc_opt else {
            return MediaResolution {
                status: "db_voice_offline".into(),
                ..Default::default()
            };
        };

        let svr_id = msg.detail.get("svr_id").cloned().unwrap_or_default();
        if self.voice_table_hint.is_none() {
            self.voice_table_hint = Some("VoiceInfo".to_string());
        }
        let Ok(media_dbs) = discover_media_dbs(svc) else {
            return MediaResolution {
                status: "db_voice_offline".into(),
                ..Default::default()
            };
        };
        for db in media_dbs {
            let cond = if !svr_id.is_empty() && svr_id.chars().all(|c| c.is_ascii_digit()) {
                format!("svr_id = {svr_id}")
            } else if create_time > 0 {
                format!("create_time = {create_time}")
            } else {
                continue;
            };
            let q = format!("SELECT hex(voice_data) FROM VoiceInfo WHERE {cond} LIMIT 1");
            if let Ok(rs) = svc.sql(&db, &q) {
                if let Some(hex_str) = rs
                    .first()
                    .and_then(|r| r.rows.first())
                    .and_then(|row| row.first())
                {
                    if let Some(bytes) = decode_hex_bytes(hex_str) {
                        // 微信 SILK v3 常在开头带 0x02 前导字节，去掉后兼容常见解码器
                        let payload = if bytes.starts_with(b"\x02#!SILK_V3") {
                            &bytes[1..]
                        } else {
                            &bytes[..]
                        };
                        let fname = sanitize_filename(&format!("voice_{msg_id}.silk"));
                        let out = output.dir.join(&fname);
                        if let Some(parent) = out.parent() {
                            let _ = fs::create_dir_all(parent);
                        }
                        if fs::write(&out, payload).is_ok() {
                            return MediaResolution {
                                status: "extracted_silk".into(),
                                rel_path: join_rel(&output.rel_prefix, &fname),
                                mime: "audio/silk".into(),
                                size: payload.len() as u64,
                                source_path: db,
                            };
                        }
                    }
                }
            }
        }
        MediaResolution {
            status: "not_downloaded".into(),
            ..Default::default()
        }
    }
}

fn discover_media_dbs(svc: &Service) -> crate::error::Result<Vec<String>> {
    let mut from_cache: Vec<String> = crate::sender::db_paths_from_handles_cache()
        .into_iter()
        .filter_map(|p| {
            let name = p.rsplit(['\\', '/']).next()?.to_string();
            (name.starts_with("media_") && name.ends_with(".db")).then_some(name)
        })
        .collect();
    from_cache.sort();
    from_cache.dedup();
    if !from_cache.is_empty() {
        return Ok(from_cache);
    }

    let v = svc.call(crate::payload_ipc::Op::Discover)?;
    let mut out: Vec<String> = v
        .get("dbs")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|d| d.get("basename").and_then(|x| x.as_str()))
                .filter(|name| name.starts_with("media_") && name.ends_with(".db"))
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out.dedup();
    Ok(out)
}

fn join_rel(prefix: &str, fname: &str) -> String {
    if prefix.is_empty() {
        fname.to_string()
    } else {
        format!("{}/{}", prefix.trim_end_matches('/'), fname)
    }
}

fn decode_hex_bytes(hex: &str) -> Option<Vec<u8>> {
    let h = hex.trim();
    if h.is_empty() || !h.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(h.len() / 2);
    for i in (0..h.len()).step_by(2) {
        let b = u8::from_str_radix(&h[i..i + 2], 16).ok()?;
        out.push(b);
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// 多模态图片理解：内存解密 + 缩放/JPEG 编码 + base64 data URL + 后台有界 V2 密钥缓存
// ---------------------------------------------------------------------------

/// RFC 4648 标准 base64 编码器（纯标准库实现，不新增外部依赖）。
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// 把已解密的图片字节打包成模型可直接接收的 `data:image/...;base64,...` data URL。
///
/// - JPG / PNG / BMP：本地解码后按 `max_edge` 等比缩放（最长边超限才缩，小图不放大），
///   再以 `jpeg_quality` 重编码为 JPEG（体积小、所有视觉模型都支持）。
/// - WebP / GIF：`image` 默认未启用这两种格式的解码器，但主流视觉 API（OpenAI 兼容标准）
///   原生支持 `image/webp` 与 `image/gif`，因此在不超过 6MB 的前提下**原样透传** data URL。
pub fn pack_image_data_url(
    raw: &[u8],
    mime_hint: &str,
    max_edge: u32,
    jpeg_quality: u8,
) -> Result<String, String> {
    if raw.is_empty() {
        return Err("图片字节为空".into());
    }
    let edge = max_edge.clamp(256, 4096);
    let quality = jpeg_quality.clamp(50, 95);
    let detected = detect_image_header(raw);
    let mime = detected.map(|k| k.mime()).unwrap_or(mime_hint);

    if mime.eq_ignore_ascii_case("image/webp") || mime.eq_ignore_ascii_case("image/gif") {
        if raw.len() > 6 * 1024 * 1024 {
            return Err(format!(
                "WebP/GIF 图片超过 6MB（{} 字节），暂不附带",
                raw.len()
            ));
        }
        return Ok(format!("data:{mime};base64,{}", base64_encode(raw)));
    }

    let img = image::load_from_memory(raw)
        .map_err(|e| format!("图片像素解码失败（文件可能损坏或格式暂不支持）：{e}"))?;
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        return Err("图片尺寸为 0".into());
    }
    let scaled = if w.max(h) > edge {
        img.resize(edge, edge, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    if mime.eq_ignore_ascii_case("image/jpeg") {
        // 完整 JPEG 必须含 EOI（FF D9）结束标记；尾部残缺图会被容错解码成「上半真图+下半全灰」。
        let tail_win = &raw[raw.len().saturating_sub(64)..];
        if !tail_win.windows(2).any(|w| w == [0xFF, 0xD9]) {
            return Err("JPEG 缺少 EOI 结束标记（图片解密不完整），已拒绝附带残缺画面".into());
        }
    }
    let rgb = scaled.to_rgb8();
    let mut buf = std::io::Cursor::new(Vec::with_capacity(rgb.len() / 4));
    let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
    image::ImageEncoder::write_image(
        enc,
        rgb.as_raw(),
        rgb.width(),
        rgb.height(),
        image::ExtendedColorType::Rgb8,
    )
    .map_err(|e| format!("JPEG 编码失败：{e}"))?;
    Ok(format!(
        "data:image/jpeg;base64,{}",
        base64_encode(buf.get_ref())
    ))
}

/// `ImageKeyCache` 后台探测当前真实状态（避免探测失败后仍误报「正在探测」）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyProbeStatus {
    Idle,
    Probing,
    Ready,
    Failed,
}

/// 通过本机 `ffmpeg` 纯内存管道（`pipe:0 -> pipe:1`，零临时文件落盘）
/// 将已解密的微信 `wxgf` 容器主 HEVC 帧解码为全分辨率 JPEG。
pub fn decode_wxgf_to_jpeg(wxgf: &[u8]) -> Result<Vec<u8>, String> {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};

    const MAX_HEVC_BYTES: usize = 32 * 1024 * 1024;
    const MAX_JPEG_BYTES: u64 = 32 * 1024 * 1024;
    const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

    let hevc = extract_wxgf_hevc(wxgf).ok_or_else(|| "wxgf_hevc_stream_not_found".to_string())?;
    if hevc.len() > MAX_HEVC_BYTES {
        return Err("wxgf_hevc_stream_too_large".to_string());
    }

    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "hevc",
        "-i",
        "pipe:0",
        "-frames:v",
        "1",
        "-q:v",
        "2",
        "-f",
        "image2pipe",
        "-c:v",
        "mjpeg",
        "pipe:1",
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("ffmpeg_unavailable: {e}"))?;
    let mut stdin = child.stdin.take().ok_or("ffmpeg_stdin_missing")?;
    let stdout = child.stdout.take().ok_or("ffmpeg_stdout_missing")?;
    let stderr = child.stderr.take().ok_or("ffmpeg_stderr_missing")?;

    let payload = hevc.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&payload);
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.take(4096).read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).trim().to_string()
    });
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.take(MAX_JPEG_BYTES).read_to_end(&mut buf);
        buf
    });

    let start = std::time::Instant::now();
    let mut timed_out = false;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() >= TIMEOUT => {
                timed_out = true;
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(15)),
            Err(_) => break,
        }
    }

    let _ = writer.join();
    let out = out_reader.join().unwrap_or_default();
    let err_msg = err_reader.join().unwrap_or_default();
    if timed_out {
        return Err("ffmpeg_timeout".to_string());
    }
    if out.len() >= 4 && out[0] == 0xFF && out[1] == 0xD8 {
        return Ok(out);
    }
    if err_msg.is_empty() {
        Err("ffmpeg_decode_empty".to_string())
    } else {
        Err(format!("ffmpeg_decode_failed: {err_msg}"))
    }
}

#[derive(Debug, Default)]
struct KeyCacheState {
    key: Option<[u8; 16]>,
    xor_hint: Option<u8>,
    probing: bool,
    last_fail: Option<std::time::Instant>,
    /// 离线 `kvcomm` 派生独立冷却与在途标记：不复用 `last_fail`，避免改变后台内存探测的 `probe_status()` 语义。
    offline_fail_at: Option<std::time::Instant>,
    offline_trying: bool,
}

/// 进程内存中的 V2 图片密钥缓存 + 后台只读探测状态（不写磁盘保存密钥）。
///
/// 按 `account_root` 分桶隔离，避免多账号场景下把 A 账号的密钥或冷却状态误用到 B 账号；
/// 同时保留不传账号参数的旧槽位以兼容既有调用方。
///
/// # 为什么探测必须放后台线程
///
/// 扫描微信主进程几百 MB 私有内存找 16 字节密钥需要 1~5 秒。若在 bot 监督线程里同步扫，
/// 期间所有会话的连发窗口、定时回复、审批回执都会卡住。放到后台线程异步扫，首轮图片先用
/// 文字占位回，密钥一就绪后续所有轮次立即都能读图，互不阻塞。
#[derive(Debug, Default)]
pub struct ImageKeyCache {
    state: std::sync::Mutex<KeyCacheState>,
    per_account: std::sync::Mutex<std::collections::HashMap<PathBuf, KeyCacheState>>,
    /// 目录扫描兜底的按图冷却表（避免同一张本地未下载图在上下文里反复出现时每轮都重扫磁盘）。
    fallback_guard: std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
}

fn account_cache_key(account_root: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(
            account_root
                .to_string_lossy()
                .replace('/', "\\")
                .to_ascii_lowercase(),
        )
    }
    #[cfg(not(windows))]
    {
        account_root.to_path_buf()
    }
}

fn status_of(s: &KeyCacheState) -> KeyProbeStatus {
    if s.key.is_some() {
        KeyProbeStatus::Ready
    } else if s.probing {
        KeyProbeStatus::Probing
    } else if s.last_fail.is_some() {
        KeyProbeStatus::Failed
    } else {
        KeyProbeStatus::Idle
    }
}

impl ImageKeyCache {
    pub fn get_key(&self) -> Option<[u8; 16]> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).key
    }

    pub fn get_key_and_xor(&self) -> (Option<[u8; 16]>, Option<u8>) {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (s.key, s.xor_hint)
    }

    pub fn get_key_and_xor_for(&self, account_root: &Path) -> (Option<[u8; 16]>, Option<u8>) {
        let key = account_cache_key(account_root);
        let m = self.per_account.lock().unwrap_or_else(|e| e.into_inner());
        m.get(&key)
            .map(|s| (s.key, s.xor_hint))
            .unwrap_or((None, None))
    }

    pub fn probe_status(&self) -> KeyProbeStatus {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        status_of(&s)
    }

    pub fn probe_status_for(&self, account_root: &Path) -> KeyProbeStatus {
        let key = account_cache_key(account_root);
        let m = self.per_account.lock().unwrap_or_else(|e| e.into_inner());
        m.get(&key).map(status_of).unwrap_or(KeyProbeStatus::Idle)
    }

    /// 原子「检查并登记」某张图的兜底目录扫描：距上次尝试不足 30 秒返回 `false`（跳过本次磁盘扫描）。
    ///
    /// 快路径 `hardlink.db` 精确 md5 SQL 不受此冷却影响（每次仅几毫秒且新下载入库能立刻查到）；
    /// 只有重的目录遍历冷却 30 秒。表上限 256 项防无限增长。
    pub fn try_begin_image_fallback(&self, key: &str) -> bool {
        let mut m = self
            .fallback_guard
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if m.len() >= 256 {
            m.retain(|_, t| t.elapsed() < std::time::Duration::from_secs(60));
            if m.len() >= 256 {
                m.clear();
            }
        }
        if m.get(key)
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(30))
        {
            return false;
        }
        m.insert(key.to_string(), std::time::Instant::now());
        true
    }

    /// 存入已知密钥（测试注入或外部只读缓存拿到密钥时可直接喂入，省去内存扫描）。
    pub fn store_key(&self, key: [u8; 16]) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.key = Some(key);
        s.last_fail = None;
    }

    /// 按账号存入已知 V2 图片密钥。
    pub fn store_key_for(&self, account_root: &Path, key: [u8; 16]) {
        let bucket_key = account_cache_key(account_root);
        let mut m = self.per_account.lock().unwrap_or_else(|e| e.into_inner());
        if m.len() >= 16 && !m.contains_key(&bucket_key) {
            m.retain(|_, s| s.probing || s.offline_trying);
        }
        let s = m.entry(bucket_key).or_default();
        s.key = Some(key);
        s.last_fail = None;
    }

    /// 尝试毫秒级离线从本地 `kvcomm` 统计文件名派生 V2 图片密钥与尾部 XOR 键并写入账号分桶缓存（不扫内存、不落盘）。
    pub fn try_derive_offline(&self, account_root: &Path) -> Option<([u8; 16], Option<u8>)> {
        self.try_derive_offline_with(account_root, derive_v2_key_from_local_kvcomm)
    }

    /// 派生函数可注入以便单测计数：多图上下文每张图都会调一次，离线派生不可用时
    /// 若不冷却会让每张图都同步遍历样本目录（上限 5000 项）并读文件。
    fn try_derive_offline_with<F>(
        &self,
        account_root: &Path,
        derive: F,
    ) -> Option<([u8; 16], Option<u8>)>
    where
        F: FnOnce(&Path) -> Option<([u8; 16], u8)>,
    {
        let bucket_key = account_cache_key(account_root);
        {
            let mut m = self.per_account.lock().unwrap_or_else(|e| e.into_inner());
            if m.len() >= 16 && !m.contains_key(&bucket_key) {
                m.retain(|_, s| s.probing || s.offline_trying);
            }
            let s = m.entry(bucket_key.clone()).or_default();
            if let Some(k) = s.key {
                return Some((k, s.xor_hint));
            }
            if s.probing
                || s.offline_trying
                || s.offline_fail_at
                    .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(60))
            {
                return None;
            }
            s.offline_trying = true;
        }

        // 目录与文件 I/O 放在锁外执行，结束后无论成败都立即清掉 offline_trying。
        let derived = derive(account_root);
        let mut m = self.per_account.lock().unwrap_or_else(|e| e.into_inner());
        let s = m.entry(bucket_key).or_default();
        s.offline_trying = false;
        match derived {
            Some((key, xor_hint)) => {
                s.key = Some(key);
                s.xor_hint = Some(xor_hint);
                s.last_fail = None;
                s.offline_fail_at = None;
                Some((key, Some(xor_hint)))
            }
            None => {
                s.offline_fail_at = Some(std::time::Instant::now());
                None
            }
        }
    }

    /// 若该账号尚无密钥且当前未在探测、距上次失败已超过 60 秒，启动一个后台只读探测线程（立即返回）。
    pub fn ensure_probe_async(self: &std::sync::Arc<Self>, account_root: PathBuf) {
        let bucket_key = account_cache_key(&account_root);
        {
            let mut m = self.per_account.lock().unwrap_or_else(|e| e.into_inner());
            if m.len() >= 16 && !m.contains_key(&bucket_key) {
                m.retain(|_, s| s.probing || s.offline_trying);
            }
            let s = m.entry(bucket_key.clone()).or_default();
            if s.key.is_some() || s.probing {
                return;
            }
            if s.last_fail
                .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(60))
            {
                return;
            }
            s.probing = true;
        }

        let me = std::sync::Arc::clone(self);
        let thread_key = bucket_key.clone();
        let spawned = std::thread::Builder::new()
            .name("wxlink-imgkey-probe".to_string())
            .spawn(move || {
                let found = probe_v2_key_from_disk_samples(
                    &account_root,
                    std::time::Duration::from_secs(40),
                );
                let mut m = me.per_account.lock().unwrap_or_else(|e| e.into_inner());
                let s = m.entry(thread_key).or_default();
                if let Some((k, xor_opt)) = found {
                    s.key = Some(k);
                    if xor_opt.is_some() {
                        s.xor_hint = xor_opt;
                    }
                    s.last_fail = None;
                } else {
                    s.last_fail = Some(std::time::Instant::now());
                }
                s.probing = false;
            });
        if spawned.is_err() {
            let mut m = self.per_account.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(s) = m.get_mut(&bucket_key) {
                s.probing = false;
            }
        }
    }
}

/// 在 `msg/attach` 下做有界目录遍历找 V2 `.dat` 样本（只读文件头 31 字节与尾 32 字节）。
///
/// 优先返回「`_t.dat` 且物理末尾即标准 JPG/PNG/GIF 结束符」的样本，其次带 24B 尾缀的标准图片，
/// 避免挑到私有 `wxgf` 原图或尾缀不可解文件导致密钥交叉验证误判。
fn find_v2_samples(account_root: &Path, limit: usize) -> Vec<PathBuf> {
    use std::io::{Read, Seek, SeekFrom};
    let attach = account_root.join("msg").join("attach");
    let mut preferred = Vec::new();
    let mut with_trailer = Vec::new();
    let mut other = Vec::new();
    let mut stack = vec![(attach, 0usize)];
    let mut visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        if visited > 5_000 || preferred.len() >= limit {
            break;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            visited += 1;
            if visited > 5_000 || preferred.len() >= limit {
                break;
            }
            let p = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() && depth < 4 {
                stack.push((p, depth + 1));
            } else if ft.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("dat")) {
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                let len = meta.len();
                if !(64..=8 * 1024 * 1024).contains(&len) {
                    continue;
                }
                let Ok(mut f) = fs::File::open(&p) else {
                    continue;
                };
                let mut head = [0u8; 31];
                if f.read_exact(&mut head).is_err() || !head.starts_with(&V2_MAGIC) {
                    continue;
                }
                let mut tail = [0u8; 32];
                let prio = if f.seek(SeekFrom::End(-32)).is_ok() && f.read_exact(&mut tail).is_ok()
                {
                    v2_sample_priority(&tail)
                } else {
                    2
                };
                let is_thumb = p
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| s.to_ascii_lowercase().ends_with("_t"));
                match (prio, is_thumb) {
                    (0, true) => preferred.push(p),
                    (0, false) | (1, _) => with_trailer.push(p),
                    _ => other.push(p),
                }
            }
        }
    }
    preferred.extend(with_trailer);
    preferred.extend(other);
    preferred.truncate(limit);
    preferred
}

fn derive_v2_key_from_local_kvcomm(account_root: &Path) -> Option<([u8; 16], u8)> {
    let appdata = std::env::var_os("APPDATA")?;
    let xwechat_dir = PathBuf::from(appdata).join("Tencent").join("xwechat");
    if !xwechat_dir.is_dir() {
        return None;
    }
    let samples = find_v2_samples(account_root, 3);
    let mut buffers = Vec::with_capacity(samples.len());
    for p in samples {
        if let Ok(bytes) = fs::read(&p) {
            buffers.push(bytes);
        }
    }
    let refs: Vec<&[u8]> = buffers.iter().map(Vec::as_slice).collect();
    derive_v2_image_key_from_kvcomm(&xwechat_dir, account_root, &refs)
}

fn probe_v2_key_from_disk_samples(
    account_root: &Path,
    budget: std::time::Duration,
) -> Option<([u8; 16], Option<u8>)> {
    // 优先走毫秒级离线 kvcomm 派生，零进程访问且不受内存布局/超时影响。
    if let Some((k, xor)) = derive_v2_key_from_local_kvcomm(account_root) {
        return Some((k, Some(xor)));
    }
    let deadline = std::time::Instant::now() + budget;
    let samples = find_v2_samples(account_root, 3);
    let Ok(procs) = crate::wechat::list_processes() else {
        return None;
    };
    let pids: Vec<u32> = procs
        .into_iter()
        .filter(|p| p.responding)
        .take(6)
        .map(|p| p.pid)
        .collect();
    if pids.is_empty() {
        return None;
    }
    let loaded: Vec<Vec<u8>> = samples
        .iter()
        .take(3)
        .filter_map(|p| fs::read(p).ok())
        .collect();
    for pid in pids {
        for sample in &loaded {
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            if rem.is_zero() {
                return None;
            }
            let per_try = rem.min(std::time::Duration::from_secs(20));
            if let Ok(Some(k)) = find_v2_image_key_in_process_bounded(pid, sample, per_try) {
                // 交叉验证：真用这个 key 解一遍整张样本图片，确认不是内存里的偶然字节巧合。
                if decrypt_dat(sample, Some(k), None).is_ok() {
                    return Some((k, None));
                }
            }
        }
    }
    None
}

/// 为一条图片消息生成给 LLM 的 `data:image/...` data URL（全程内存处理、零注入、不写图片文件）。
///
/// - 快速路径：按消息 XML 的 md5 用**只读 SQL** 查 `hardlink.db` 精确拿到 `.dat` 路径（不扫目录）；
/// - 目录兜底：hardlink 未收录（如刚下载延迟）时只接受文件名含该消息 md5 的候选（优先非 `_t` 原图），
///   绝不按 mtime 抓未匹配的其它图片冒充原图（防张冠李戴与多条消息重复同一张）；
/// - 缺 V2 密钥：触发后台异步只读探测并本轮返回 `Ok(None)`，绝不阻塞 bot 监督线程。
pub fn read_message_image_for_llm(
    svc: &Service,
    conversation_id: &str,
    row: &wxlink_message::MessageRow,
    max_edge: u32,
    jpeg_quality: u8,
    key_cache: &std::sync::Arc<ImageKeyCache>,
) -> Result<Option<String>, String> {
    let session_wxid = conversation_id.trim();
    if session_wxid.is_empty() {
        return Ok(None);
    }
    // 在线只读快照的 `MessageRow.body` 是 hex 编码字符串（SQL 侧 `hex()`），必须先 decode_hex 再解压解析；
    // 单测/外部若传明文 XML 则 decode_hex 返回 None，回退原始字节保持兼容。
    let raw_body =
        crate::parse::decode_hex(&row.body).unwrap_or_else(|| row.body.as_bytes().to_vec());
    let parsed = wxlink_message::parse_message(row.local_type, &raw_body);
    if parsed.kind != "image" {
        return Ok(None);
    }
    let Some(account_root) = svc.read_account_root().or_else(|| find_account_dir(None)) else {
        return Ok(None);
    };
    let (v2_key, xor_hint) = match key_cache.get_key_and_xor_for(&account_root) {
        (Some(k), x) => (Some(k), x),
        (None, _) => match key_cache.try_derive_offline(&account_root) {
            Some((k, x)) => (Some(k), x),
            None => (None, None),
        },
    };

    // 1) 精确 md5 快路径（hardlink.db 按索引查，几毫秒，零目录遍历）
    let md5 = parsed
        .detail
        .get("md5")
        .or_else(|| parsed.detail.get("cdnthumbmd5"))
        .cloned()
        .unwrap_or_default();
    let mut last_err: Option<String> = None;
    if !md5.is_empty() && !svc.read_injects() {
        let mut idx = MediaIndex::for_exact_lookup(Some(&account_root), session_wxid, v2_key);
        idx.enrich_for_md5s(svc, std::slice::from_ref(&md5));
        match idx.read_image_best_bytes(&parsed, row.create_time, xor_hint) {
            Ok((bytes, mime, _)) => {
                return pack_image_data_url(&bytes, mime, max_edge, jpeg_quality).map(Some);
            }
            Err(e) if e.contains("encrypted_v2_key_missing") => {
                key_cache.ensure_probe_async(account_root.clone());
                return Ok(None);
            }
            Err(e) => {
                // 精确索引没找到或缩略图未物化，落到下面的目录扫描兜底再试一次；保留真实原因供最终上报
                if !e.contains("not_downloaded") {
                    last_err = Some(e);
                }
            }
        }
    }

    // 2) 有界目录扫描兜底（仅快路径未成功时才走）。
    // 不用通用导出用的 `MediaIndex::build`（它会扫 attach 4 万 + file 2 万 + video 2 万共 8 万个文件并做 HashMap 索引，
    // 外加整会话 `enrich_from_service` SQL，在 bot 监督线程上可能造成数百毫秒卡顿，而我们要的只是这一张图）。
    // 改为：同一张图 30 秒失败冷却 + 只看消息所在前后共 3 个月目录的 `Img` 子目录 + 40ms 时间预算 + 按修改时间最接近挑候选。
    let cooldown_key = format!(
        "{}|{}|{}",
        account_root.display(),
        session_wxid,
        row.local_id
    );
    if !key_cache.try_begin_image_fallback(&cooldown_key) {
        return Ok(None);
    }

    let candidates = find_bounded_month_image_candidates(
        &account_root,
        session_wxid,
        row.create_time,
        &md5,
        std::time::Duration::from_millis(40),
    );
    for path in candidates {
        // 单文件上限 32MB，防异常大文件吃内存
        if std::fs::metadata(&path)
            .map(|m| m.len() > 32 * 1024 * 1024)
            .unwrap_or(true)
        {
            continue;
        }
        let Ok(raw) = std::fs::read(&path) else {
            continue;
        };
        match wxlink_media::decrypt_dat(&raw, v2_key, xor_hint) {
            Ok(dec) => {
                return pack_image_data_url(&dec.bytes, dec.kind.mime(), max_edge, jpeg_quality)
                    .map(Some);
            }
            Err(e) if e == "unsupported_wxgf_format" => {
                match decrypt_wxgf_raw(&raw, v2_key, xor_hint).and_then(|w| decode_wxgf_to_jpeg(&w))
                {
                    Ok(jpg) => {
                        return pack_image_data_url(&jpg, "image/jpeg", max_edge, jpeg_quality)
                            .map(Some);
                    }
                    Err(we) => {
                        last_err = Some(format!("unsupported_wxgf_format: {we}"));
                        continue;
                    }
                }
            }
            Err(e) if e.contains("encrypted_v2_key_missing") => {
                key_cache.ensure_probe_async(account_root.clone());
                return Ok(None);
            }
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        }
    }
    match last_err {
        Some(e) => Err(e),
        None => Ok(None),
    }
}

/// 在会话 `msg/attach/<hash>/<yyyy-mm>/Img` 里找**文件名直接含消息 md5** 的候选路径（优先非 `_t` 原图）。
///
/// 为什么不用「mtime 最接近」兜底：实测很多群图本地只下载了缩略图或根本没下载，按 mtime 猜文件会
/// 抓到同目录里时间相近的其它消息图片（甚至让同秒两条消息抓到同一个文件），导致模型对着别人的图编画面。
/// 这里只返回有文件名 md5 强关联的候选；非 md5 匹配一律不交差。
fn find_bounded_month_image_candidates(
    account_root: &std::path::Path,
    session_wxid: &str,
    create_time: i64,
    md5: &str,
    budget: std::time::Duration,
) -> Vec<std::path::PathBuf> {
    let md5_lower = md5.trim().to_ascii_lowercase();
    if md5_lower.is_empty() || create_time <= 0 {
        return Vec::new();
    }
    let session_hash = format!("{:x}", md5::compute(session_wxid.as_bytes()));
    let attach_root = account_root.join("msg").join("attach").join(&session_hash);
    if !attach_root.is_dir() {
        return Vec::new();
    }

    let offset = wxlink_common::time::local_offset_secs();
    let local_day = (create_time + offset).div_euclid(86_400);
    let mut months: Vec<String> = Vec::new();
    for delta in [0i64, -31, 31] {
        let (y, m, _) = wxlink_common::time::civil_from_days(local_day + delta);
        let ym = format!("{y:04}-{m:02}");
        if !months.contains(&ym) {
            months.push(ym);
        }
    }

    let deadline = std::time::Instant::now() + budget;
    let mut plain: Vec<std::path::PathBuf> = Vec::new();
    let mut thumb: Vec<std::path::PathBuf> = Vec::new();
    let mut visited = 0usize;

    'months: for ym in &months {
        let img_dir = attach_root.join(ym).join("Img");
        let Ok(rd) = std::fs::read_dir(&img_dir) else {
            continue;
        };
        for (count_in_dir, entry) in rd.enumerate() {
            if count_in_dir >= 2_000 {
                break;
            }
            visited += 1;
            if visited.is_multiple_of(32) && std::time::Instant::now() > deadline {
                break 'months;
            }
            let Ok(ent) = entry else { continue };
            let name = ent.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let lower_name = name_str.to_ascii_lowercase();
            if !lower_name.contains(&md5_lower) {
                continue;
            }
            const IMG_EXTS: &[&str] = &[".dat", ".jpg", ".jpeg", ".png", ".bmp", ".webp", ".gif"];
            if !IMG_EXTS.iter().any(|ext| lower_name.ends_with(ext)) {
                continue;
            }
            if !ent.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            if lower_name.ends_with("_t.dat") {
                thumb.push(ent.path());
            } else {
                plain.push(ent.path());
            }
        }
    }

    plain.extend(thumb);
    plain
}

/// 按需读取单条消息的完整解析详情与本地媒体预览/路径（供桌面端点击查看真实内容）。
///
/// - `image` / `emoji`：优先精确 `hardlink.db` 索引解密，失败时回退有界目录扫描；返回 `data_url`（<=1600px JPEG/PNG）供 UI 直接显示，不写临时文件；
/// - `file` / `video`：通过 `hardlink.db` 定位本机已下载文件/视频路径（`copy_assets = false`），供用户一键用系统程序打开；
/// - 其它消息（链接 / 引用 / 聊天记录 / 语音 / 小程序 / 红包等）：返回完整 `detail` 字典与 `quote_text`。
pub fn read_message_detail_and_media(
    svc: &Service,
    conversation_id: &str,
    row: &wxlink_message::MessageRow,
    key_cache: &std::sync::Arc<ImageKeyCache>,
) -> serde_json::Value {
    let raw_body =
        crate::parse::decode_hex(&row.body).unwrap_or_else(|| row.body.as_bytes().to_vec());
    let parsed = wxlink_message::parse_message(row.local_type, &raw_body);

    let mut data_url: Option<String> = None;
    let mut local_path: Option<String> = None;
    let mut media_status;
    let mut media_error: Option<String> = None;
    let mut mime = String::new();
    let mut media_size: u64 = 0;

    let session_wxid = conversation_id.trim();
    let account_root = svc.read_account_root().or_else(|| find_account_dir(None));

    match parsed.kind.as_str() {
        "image" | "emoji" => {
            if let Some(root) = account_root.as_ref() {
                let (v2_key, xor_hint) = match key_cache.get_key_and_xor_for(root) {
                    (Some(k), x) => (Some(k), x),
                    (None, _) => match key_cache.try_derive_offline(root) {
                        Some((k, x)) => (Some(k), x),
                        None => (None, None),
                    },
                };
                let md5 = parsed
                    .detail
                    .get("md5")
                    .or_else(|| parsed.detail.get("cdnthumbmd5"))
                    .cloned()
                    .unwrap_or_default();
                let mut idx = MediaIndex::for_exact_lookup(Some(root), session_wxid, v2_key);
                if !md5.is_empty() && !svc.read_injects() {
                    idx.enrich_for_md5s(svc, std::slice::from_ref(&md5));
                }
                match idx.read_image_best_bytes(&parsed, row.create_time, xor_hint) {
                    Ok((bytes, m, used_thumb_fallback)) => {
                        mime = m.to_string();
                        media_size = bytes.len() as u64;
                        match pack_image_data_url(&bytes, m, 1600, 90) {
                            Ok(url) => {
                                data_url = Some(url);
                                if used_thumb_fallback {
                                    media_status = "thumb_only".into();
                                    media_error = Some(
                                        "原图为微信私有 wxgf 格式，本机未能通过 ffmpeg 解码，当前展示缩略图"
                                            .into(),
                                    );
                                } else {
                                    media_status = "ok".into();
                                }
                            }
                            Err(e) => {
                                media_status = "decode_error".into();
                                media_error = Some(e);
                            }
                        }
                    }
                    Err(e) if e.contains("encrypted_v2_key_missing") => {
                        let before = key_cache.probe_status_for(root);
                        key_cache.ensure_probe_async(root.clone());
                        let after = key_cache.probe_status_for(root);
                        match (before, after) {
                            (KeyProbeStatus::Failed, KeyProbeStatus::Failed) => {
                                media_status = "v2_key_missing".into();
                                media_error = Some(
                                    "后台探测未找到 V2 图片密钥（微信可能尚未在内存中加载过该密钥，或扫描超时）。请先在微信内点开任意一张图片后等待 60 秒再点「重新尝试读取」".into(),
                                );
                            }
                            _ => {
                                media_status = "v2_key_probing".into();
                                media_error = Some(
                                    "该图片使用 V2 加密，正在后台探测密钥（最长约 40 秒）；请稍候点击「重新尝试读取」".into(),
                                );
                            }
                        }
                    }
                    Err(e) => {
                        // 再走一次有界目录兜底（仅对 image 生效，捕获 hardlink 尚未收录的新图）
                        if parsed.kind == "image" {
                            match read_message_image_for_llm(
                                svc,
                                session_wxid,
                                row,
                                1600,
                                90,
                                key_cache,
                            ) {
                                Ok(Some(url)) => {
                                    data_url = Some(url);
                                    mime = "image/jpeg".into();
                                    media_status = "ok".into();
                                }
                                Ok(None) => {
                                    if e.contains("unsupported_wxgf_format") {
                                        media_status = "unsupported_format".into();
                                        media_error = Some(
                                            "该图片原图为微信私有 wxgf/WxAM 格式，且本机无可用 JPEG 缩略图，暂无法直接预览"
                                                .into(),
                                        );
                                    } else {
                                        media_status = "not_downloaded".into();
                                        media_error = Some(if e.contains("not_downloaded") {
                                            "微信尚未将该图片下载到本机（或尚未生成硬链接索引）"
                                                .into()
                                        } else {
                                            e
                                        });
                                    }
                                }
                                Err(fe) => {
                                    if fe.contains("unsupported_wxgf_format") {
                                        media_status = "unsupported_format".into();
                                        media_error = Some(
                                            "该图片原图为微信私有 wxgf/WxAM 格式，且本机无可用 JPEG 缩略图，暂无法直接预览"
                                                .into(),
                                        );
                                    } else {
                                        media_status = "error".into();
                                        media_error = Some(fe);
                                    }
                                }
                            }
                        } else {
                            media_status = "not_downloaded".into();
                            media_error = Some("表情包本地未缓存，仅显示元数据".into());
                        }
                    }
                }
            } else {
                media_status = "no_account_dir".into();
                media_error = Some("未能定位微信本地账号目录（xwechat_files）".into());
            }
        }
        "file" | "video" => {
            if let Some(root) = account_root.as_ref() {
                let md5 = if parsed.kind == "file" {
                    parsed.detail.get("file_md5").cloned()
                } else {
                    parsed
                        .detail
                        .get("md5")
                        .or_else(|| parsed.detail.get("cdnthumbmd5"))
                        .cloned()
                }
                .unwrap_or_default();
                let mut idx = MediaIndex::for_exact_lookup(Some(root), session_wxid, None);
                if !md5.is_empty() && !svc.read_injects() {
                    idx.enrich_for_md5s(svc, std::slice::from_ref(&md5));
                }
                let out = MediaOutput {
                    dir: root.to_path_buf(),
                    rel_prefix: String::new(),
                    copy_assets: false,
                };
                let res = idx.resolve_message(&parsed, &row.local_id, row.create_time, &out, None);
                media_status = res.status;
                mime = res.mime;
                media_size = res.size;
                if !res.source_path.is_empty() && std::path::Path::new(&res.source_path).is_file() {
                    local_path = Some(res.source_path);
                } else if !res.rel_path.is_empty() && std::path::Path::new(&res.rel_path).is_file()
                {
                    local_path = Some(res.rel_path);
                } else {
                    media_error = Some(
                        "微信尚未将该文件/视频下载到本机（或尚未生成硬链接索引）；可先在微信客户端点开后再试"
                            .into(),
                    );
                }
                // 视频完整 .mp4 未下载但找到封面缩略图时，直接内嵌预览封面并提示用户。
                if parsed.kind == "video" {
                    if let Some(lp) = local_path.as_deref() {
                        let lower = lp.to_ascii_lowercase();
                        if lower.ends_with(".jpg")
                            || lower.ends_with(".jpeg")
                            || lower.ends_with(".png")
                        {
                            if let Ok(bytes) = fs::read(lp) {
                                let img_mime = if lower.ends_with(".png") {
                                    "image/png"
                                } else {
                                    "image/jpeg"
                                };
                                if let Ok(url) = pack_image_data_url(&bytes, img_mime, 1600, 90) {
                                    data_url = Some(url);
                                    mime = img_mime.into();
                                    media_status = "thumb_only".into();
                                    media_error = Some(
                                        "完整视频尚未在微信中下载到本机，当前展示封面缩略图；在微信里播放一次后再点「重新尝试读取」即可打开原视频".into(),
                                    );
                                }
                            }
                        }
                    }
                }
            } else {
                media_status = "no_account_dir".into();
                media_error = Some("未能定位微信本地账号目录（xwechat_files）".into());
            }
        }
        _ => {
            media_status = "metadata_only".into();
        }
    }

    serde_json::json!({
        "ok": true,
        "local_id": row.local_id,
        "db": row.db,
        "type": row.local_type,
        "type_name": crate::parse::type_name(row.local_type),
        "kind": parsed.kind,
        "text": parsed.text,
        "quote_text": parsed.quote,
        "detail": parsed.detail,
        "parse_error": parsed.error,
        "media_status": media_status,
        "media_error": media_error,
        "mime": mime,
        "media_size": media_size,
        "data_url": data_url,
        "local_path": local_path,
    })
}

#[cfg(test)]
mod llm_image_tests {
    use super::*;
    use image::{ImageBuffer, Rgb};

    #[test]
    fn base64_rfc4648_vectors_exact() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn pack_png_resizes_to_max_edge_and_produces_decodable_jpeg() {
        let img: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::from_fn(2000, 1000, |x, y| {
            Rgb([(x % 255) as u8, (y % 255) as u8, 128])
        });
        let mut png_bytes = std::io::Cursor::new(Vec::new());
        img.write_to(&mut png_bytes, image::ImageFormat::Png)
            .unwrap();

        let url = pack_image_data_url(png_bytes.get_ref(), "image/png", 1000, 80).unwrap();
        let prefix = "data:image/jpeg;base64,";
        assert!(url.starts_with(prefix));
        // 解码回 JPEG 像素确认最长边已被缩到 1000（按比例变成 1000x500）
        let b64 = &url[prefix.len()..];
        let decoded_bytes = decode_b64_for_test(b64);
        let back = image::load_from_memory(&decoded_bytes).unwrap();
        assert_eq!((back.width(), back.height()), (1000, 500));
    }

    #[test]
    fn webp_under_cap_passthrough_without_decoding() {
        // 构造合法 RIFF/WEBP 头 + 少量负载字节（pack 对 WebP 原样透传不解析像素）
        let mut webp = b"RIFF\x24\x00\x00\x00WEBPVP8 ".to_vec();
        webp.extend_from_slice(&[1u8, 2, 3, 4, 5]);
        let url = pack_image_data_url(&webp, "image/webp", 1280, 80).unwrap();
        assert!(url.starts_with("data:image/webp;base64,"));
    }

    #[test]
    fn read_message_image_for_llm_end_to_end_via_readonly_backend() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        struct FakeSnapBackend {
            sql_calls: Arc<AtomicUsize>,
            root: std::path::PathBuf,
            session_hash: String,
            file_name: String,
            md5: String,
        }
        impl crate::service::ReadBackend for FakeSnapBackend {
            fn call(&self, op: &crate::payload_ipc::Op) -> crate::error::Result<serde_json::Value> {
                match op {
                    crate::payload_ipc::Op::SqlBatch { queries } => {
                        self.sql_calls.fetch_add(1, Ordering::SeqCst);
                        // 仅允许 hardlink 索引查询，其它 SQL 一律空结果
                        let batch: Vec<serde_json::Value> = queries
                            .iter()
                            .map(|(db, q)| {
                                if db == "hardlink.db" && q.contains(&self.md5) && q.contains("image_hardlink_info_v4") {
                                    serde_json::json!({
                                        "db": db,
                                        "columns": ["t", "md5", "file_name", "d1", "d2"],
                                        "rows": [["img", self.md5, self.file_name, self.session_hash, "2026-12"]]
                                    })
                                } else {
                                    serde_json::json!({ "db": db, "columns": [], "rows": [] })
                                }
                            })
                            .collect();
                        Ok(serde_json::json!({ "batch": batch }))
                    }
                    _ => Ok(serde_json::json!({ "results": [] })),
                }
            }
            fn mode(&self) -> &'static str {
                "readonly_snapshot"
            }
            fn injects(&self) -> bool {
                false
            }
            fn account_root(&self) -> Option<std::path::PathBuf> {
                Some(self.root.clone())
            }
        }

        let root = std::env::temp_dir().join(format!(
            "wxlink-mm-e2e-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let session_wxid = "wxid_friend_e2e";
        let session_hash = format!("{:x}", md5::compute(session_wxid.as_bytes()));
        let md5 = "0123456789abcdef0123456789abcdef".to_string();
        let file_name = "e2e_img.dat".to_string();
        let img_dir = root
            .join("msg")
            .join("attach")
            .join(&session_hash)
            .join("2026-12")
            .join("Img");
        std::fs::create_dir_all(&img_dir).unwrap();

        let img: ImageBuffer<Rgb<u8>, Vec<u8>> =
            ImageBuffer::from_fn(1600, 800, |_x, _y| Rgb([200, 120, 60]));
        let mut jpg = std::io::Cursor::new(Vec::new());
        img.write_to(&mut jpg, image::ImageFormat::Jpeg).unwrap();
        std::fs::write(img_dir.join(&file_name), jpg.get_ref()).unwrap();

        let sql_calls = Arc::new(AtomicUsize::new(0));
        let svc = crate::service::Service::new(crate::service::Config::default())
            .with_read_backend(Arc::new(FakeSnapBackend {
                sql_calls: Arc::clone(&sql_calls),
                root: root.clone(),
                session_hash,
                file_name,
                md5: md5.clone(),
            }));

        let mut row = wxlink_message::MessageRow {
            db: "message_0.db".into(),
            local_id: "55".into(),
            sender_id: "2".into(),
            sender_name: "peer".into(),
            is_self: false,
            local_type: 3,
            create_time: 1_800_000_000,
            body: format!("<msg><img md5=\"{md5}\" /></msg>"),
            group_sender: None,
            kind: "image".into(),
            text: "[图片]".into(),
            error: None,
            sender_display: "peer".into(),
            sender_wxid: session_wxid.into(),
            quote_text: None,
        };

        let cache = Arc::new(ImageKeyCache::default());
        let url = read_message_image_for_llm(&svc, session_wxid, &row, 800, 80, &cache)
            .unwrap()
            .expect("应返回图片 data URL");
        assert!(url.starts_with("data:image/jpeg;base64,"));
        assert_eq!(
            sql_calls.load(Ordering::SeqCst),
            1,
            "精确快路径只查一次批量 SQL 即命中，不扫目录"
        );

        // 非图片消息直接返回 None，不查 SQL
        let before = sql_calls.load(Ordering::SeqCst);
        row.kind = "text".into();
        row.local_type = 1;
        assert!(
            read_message_image_for_llm(&svc, session_wxid, &row, 800, 80, &cache)
                .unwrap()
                .is_none()
        );
        assert_eq!(sql_calls.load(Ordering::SeqCst), before);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn read_message_image_for_llm_decodes_hex_body_for_hardlink_lookup() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let md5 = "fedcba9876543210fedcba9876543210".to_string();
        let session_wxid = "wxid_hex_body_peer";
        let root = std::env::temp_dir().join(format!(
            "wxlink-mm-hexbody-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let session_hash = format!("{:x}", md5::compute(session_wxid.as_bytes()));
        let img_dir = root
            .join("msg")
            .join("attach")
            .join(&session_hash)
            .join("2026-12")
            .join("Img");
        std::fs::create_dir_all(&img_dir).unwrap();
        let file_name = "non_md5_file_name.dat".to_string();
        let img: ImageBuffer<Rgb<u8>, Vec<u8>> =
            ImageBuffer::from_fn(320, 200, |_x, _y| Rgb([40, 180, 90]));
        let mut jpg = std::io::Cursor::new(Vec::new());
        img.write_to(&mut jpg, image::ImageFormat::Jpeg).unwrap();
        std::fs::write(img_dir.join(&file_name), jpg.get_ref()).unwrap();

        struct HexBackend {
            sql_calls: Arc<AtomicUsize>,
            root: std::path::PathBuf,
            session_hash: String,
            file_name: String,
            md5: String,
        }
        impl crate::service::ReadBackend for HexBackend {
            fn call(&self, op: &crate::payload_ipc::Op) -> crate::error::Result<serde_json::Value> {
                if let crate::payload_ipc::Op::SqlBatch { queries } = op {
                    self.sql_calls.fetch_add(1, Ordering::SeqCst);
                    let batch: Vec<serde_json::Value> = queries
                        .iter()
                        .map(|(db, q)| {
                            if db == "hardlink.db" && q.contains(&self.md5) {
                                serde_json::json!({
                                    "db": db,
                                    "columns": ["t", "md5", "file_name", "d1", "d2"],
                                    "rows": [["img", self.md5, self.file_name, self.session_hash, "2026-12"]]
                                })
                            } else {
                                serde_json::json!({ "db": db, "columns": [], "rows": [] })
                            }
                        })
                        .collect();
                    return Ok(serde_json::json!({ "batch": batch }));
                }
                Ok(serde_json::json!({ "results": [] }))
            }
            fn mode(&self) -> &'static str {
                "readonly_snapshot"
            }
            fn injects(&self) -> bool {
                false
            }
            fn account_root(&self) -> Option<std::path::PathBuf> {
                Some(self.root.clone())
            }
        }

        let sql_calls = Arc::new(AtomicUsize::new(0));
        let svc = crate::service::Service::new(crate::service::Config::default())
            .with_read_backend(Arc::new(HexBackend {
                sql_calls: Arc::clone(&sql_calls),
                root: root.clone(),
                session_hash,
                file_name,
                md5: md5.clone(),
            }));
        let xml = format!("<msg><img md5=\"{md5}\" /></msg>");
        // 在线 SQL `hex()` 产出的正是小写 hex 字符串
        let body_hex: String = xml.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
        let row = wxlink_message::MessageRow {
            db: "message_0.db".into(),
            local_id: "9001".into(),
            sender_id: "2".into(),
            sender_name: "peer".into(),
            is_self: false,
            local_type: 3,
            create_time: 1_700_000_000,
            body: body_hex,
            group_sender: None,
            kind: "image".into(),
            text: "[图片]".into(),
            error: None,
            sender_display: "peer".into(),
            sender_wxid: session_wxid.into(),
            quote_text: None,
        };
        let cache = Arc::new(ImageKeyCache::default());
        let url = read_message_image_for_llm(&svc, session_wxid, &row, 800, 80, &cache)
            .unwrap()
            .expect("hex 编码 body 也必须解出 md5 命中 hardlink 快路径");
        assert!(url.starts_with("data:image/jpeg;base64,"));
        assert_eq!(
            sql_calls.load(Ordering::SeqCst),
            1,
            "必须走精确 SQL 快路径而不是 mtime 猜图"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    pub(super) fn decode_b64_for_test(s: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let mut acc = 0u32;
        let mut bits = 0u32;
        for c in s.bytes() {
            if c == b'=' {
                break;
            }
            let v = match c {
                b'A'..=b'Z' => c - b'A',
                b'a'..=b'z' => c - b'a' + 26,
                b'0'..=b'9' => c - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => continue,
            } as u32;
            acc = (acc << 6) | v;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push(((acc >> bits) & 0xFF) as u8);
            }
        }
        out
    }
}

#[cfg(test)]
mod bounded_fallback_tests {
    use super::*;
    use image::{ImageBuffer, Rgb};
    use std::sync::Arc;

    struct RootOnlyBackend {
        root: std::path::PathBuf,
    }
    impl crate::service::ReadBackend for RootOnlyBackend {
        fn call(&self, _op: &crate::payload_ipc::Op) -> crate::error::Result<serde_json::Value> {
            Ok(serde_json::json!({ "results": [], "batch": [] }))
        }
        fn mode(&self) -> &'static str {
            "readonly_snapshot"
        }
        fn injects(&self) -> bool {
            false
        }
        fn account_root(&self) -> Option<std::path::PathBuf> {
            Some(self.root.clone())
        }
    }

    #[test]
    fn bounded_fallback_requires_md5_filename_and_never_guesses_by_mtime() {
        let root = std::env::temp_dir().join(format!(
            "wxlink-mm-bounded-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let conv = "wxid_bounded_peer";
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let offset = wxlink_common::time::local_offset_secs();
        let (y, m, _) = wxlink_common::time::civil_from_days((now + offset).div_euclid(86_400));
        let ym = format!("{y:04}-{m:02}");
        let session_hash = format!("{:x}", md5::compute(conv.as_bytes()));
        let img_dir = root
            .join("msg")
            .join("attach")
            .join(&session_hash)
            .join(&ym)
            .join("Img");
        std::fs::create_dir_all(&img_dir).unwrap();

        let svc = crate::service::Service::new(crate::service::Config::default())
            .with_read_backend(Arc::new(RootOnlyBackend { root: root.clone() }));
        let cache = Arc::new(ImageKeyCache::default());

        let md5_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let mut row = wxlink_message::MessageRow {
            db: "message_0.db".into(),
            local_id: "501".into(),
            sender_id: "2".into(),
            sender_name: "peer".into(),
            is_self: false,
            local_type: 3,
            create_time: now,
            body: format!("<msg><img md5=\"{md5_a}\" /></msg>"),
            group_sender: None,
            kind: "image".into(),
            text: "[图片]".into(),
            error: None,
            sender_display: "peer".into(),
            sender_wxid: conv.into(),
            quote_text: None,
        };

        // 1) 目录为空：返回 None 并记 30s 兜底冷却
        assert!(
            read_message_image_for_llm(&svc, conv, &row, 800, 80, &cache)
                .unwrap()
                .is_none()
        );

        // 2) 放入文件名不含消息 md5 的邻近图片：即使未冷却的新 local_id 也绝不拿它冒充原图
        let img: ImageBuffer<Rgb<u8>, Vec<u8>> =
            ImageBuffer::from_fn(600, 400, |_x, _y| Rgb([10, 120, 200]));
        let mut jpg = std::io::Cursor::new(Vec::new());
        img.write_to(&mut jpg, image::ImageFormat::Jpeg).unwrap();
        std::fs::write(img_dir.join("abcd1234_img.dat"), jpg.get_ref()).unwrap();
        row.local_id = "502".into();
        assert!(
            read_message_image_for_llm(&svc, conv, &row, 800, 80, &cache)
                .unwrap()
                .is_none()
        );

        // 3) 文件名含消息 md5 的候选可以命中；且优先非 _t 原图（缩略图排后）
        let thumb_img: ImageBuffer<Rgb<u8>, Vec<u8>> =
            ImageBuffer::from_fn(60, 40, |_x, _y| Rgb([250, 10, 10]));
        let mut tjpg = std::io::Cursor::new(Vec::new());
        thumb_img
            .write_to(&mut tjpg, image::ImageFormat::Jpeg)
            .unwrap();
        std::fs::write(img_dir.join(format!("{md5_a}_t.dat")), tjpg.get_ref()).unwrap();
        std::fs::write(img_dir.join(format!("{md5_a}_hd.dat")), jpg.get_ref()).unwrap();
        row.local_id = "503".into();
        let url = read_message_image_for_llm(&svc, conv, &row, 800, 80, &cache)
            .unwrap()
            .expect("文件名含 md5 的非缩略图候选应被读取");
        let b64 = url.split_once(',').unwrap().1;
        let raw_jpg = super::llm_image_tests::decode_b64_for_test(b64);
        let dec_img = image::load_from_memory(&raw_jpg).unwrap();
        assert_eq!(dec_img.width(), 600, "应优先选非 _t 的原图而非 60px 缩略图");

        // 4) 30s 冷却内同一 local_id 不重复扫目录兜底
        assert!(read_message_image_for_llm(&svc, conv, &row, 800, 80, &cache).is_ok());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn find_v2_samples_prefers_clean_thumb_jpeg_over_trailer_and_wxgf() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!("wxlink_v2_sample_prio_{nanos}"));
        let img_dir = root
            .join("msg")
            .join("attach")
            .join("aaaa")
            .join("2026-12")
            .join("Img");
        std::fs::create_dir_all(&img_dir).unwrap();

        let make_v2 = |tail: &[u8]| {
            let mut b = Vec::with_capacity(128);
            b.extend_from_slice(&V2_MAGIC);
            b.extend_from_slice(&16u32.to_le_bytes());
            b.extend_from_slice(&(tail.len() as u32).to_le_bytes());
            b.push(0x01);
            b.resize(15 + 32, 0x22);
            b.extend_from_slice(tail);
            b
        };

        let mut wxgf_tail = vec![0x11u8; 40];
        wxgf_tail[20..24].copy_from_slice(&[0x1E; 4]);
        let p_wxgf = img_dir.join("01_wxgf.dat");
        std::fs::write(&p_wxgf, make_v2(&wxgf_tail)).unwrap();

        let mut trailer_tail = vec![0x55u8; 40];
        trailer_tail[14] = 0xFF ^ 0x1E;
        trailer_tail[15] = 0xD9 ^ 0x1E;
        trailer_tail[20..24].copy_from_slice(&[0x1E; 4]);
        let p_trailer = img_dir.join("02_trailer_t.dat");
        std::fs::write(&p_trailer, make_v2(&trailer_tail)).unwrap();

        let mut clean_tail = vec![0x55u8; 40];
        clean_tail[38] = 0xFF ^ 0x1E;
        clean_tail[39] = 0xD9 ^ 0x1E;
        let p_clean = img_dir.join("03_clean_t.dat");
        std::fs::write(&p_clean, make_v2(&clean_tail)).unwrap();

        let picked = find_v2_samples(&root, 3);
        assert_eq!(picked, vec![p_clean, p_trailer, p_wxgf]);

        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod offline_key_cooldown_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_account_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "wxlink-offline-kv-{tag}-{}-{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn offline_derive_failure_cools_down_and_keeps_probe_status_untouched() {
        let root = temp_account_dir("cool");
        // 不创建 kvcomm 与 msg/attach，模拟离线派生不可用环境。
        std::fs::create_dir_all(&root).unwrap();
        let cache = ImageKeyCache::default();
        let calls = AtomicUsize::new(0);

        for _ in 0..5 {
            let got = cache.try_derive_offline_with(&root, |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                None
            });
            assert!(got.is_none());
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "60s 冷却内只应真实派生一次"
        );
        {
            let key = account_cache_key(&root);
            let m = cache.per_account.lock().unwrap_or_else(|e| e.into_inner());
            let s = m.get(&key).expect("account bucket must exist");
            assert!(s.offline_fail_at.is_some());
            assert!(!s.offline_trying);
            assert!(s.last_fail.is_none(), "离线失败不得占用 last_fail");
        }
        assert_eq!(cache.probe_status_for(&root), KeyProbeStatus::Idle);

        // 无注入闭包的真实入口在冷却期内也直接早退返回 None。
        assert!(cache.try_derive_offline(&root).is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 后台内存探测中或另一线程离线派生中时都不并发重扫。
        {
            let key = account_cache_key(&root);
            let mut m = cache.per_account.lock().unwrap_or_else(|e| e.into_inner());
            let s = m.get_mut(&key).unwrap();
            s.offline_fail_at = None;
            s.probing = true;
        }
        assert!(cache
            .try_derive_offline_with(&root, |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                None
            })
            .is_none());
        {
            let key = account_cache_key(&root);
            let mut m = cache.per_account.lock().unwrap_or_else(|e| e.into_inner());
            let s = m.get_mut(&key).unwrap();
            s.probing = false;
            s.offline_trying = true;
        }
        assert!(cache
            .try_derive_offline_with(&root, |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                None
            })
            .is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 冷却结束后重试成功：写入 key 与 xor_hint、清 offline_fail_at，probe_status 变 Ready。
        {
            let key = account_cache_key(&root);
            let mut m = cache.per_account.lock().unwrap_or_else(|e| e.into_inner());
            let s = m.get_mut(&key).unwrap();
            s.offline_trying = false;
            s.offline_fail_at =
                Some(std::time::Instant::now() - std::time::Duration::from_secs(61));
        }
        let expected_key = [0x5au8; 16];
        let got = cache.try_derive_offline_with(&root, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Some((expected_key, 0x33))
        });
        assert_eq!(got, Some((expected_key, Some(0x33))));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        {
            let key = account_cache_key(&root);
            let m = cache.per_account.lock().unwrap_or_else(|e| e.into_inner());
            let s = m.get(&key).unwrap();
            assert_eq!(s.key, Some(expected_key));
            assert!(s.offline_fail_at.is_none());
            assert!(!s.offline_trying);
        }
        assert_eq!(cache.probe_status_for(&root), KeyProbeStatus::Ready);

        // 另一账号分桶必须完全隔离，不受首个账号的密钥与冷却状态影响。
        let other = temp_account_dir("other");
        assert_eq!(cache.get_key_and_xor_for(&other), (None, None));
        assert_eq!(cache.probe_status_for(&other), KeyProbeStatus::Idle);
        let other_key = [0x99u8; 16];
        cache.store_key_for(&other, other_key);
        assert_eq!(cache.get_key_and_xor_for(&other), (Some(other_key), None));
        assert_eq!(
            cache.get_key_and_xor_for(&root),
            (Some(expected_key), Some(0x33))
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
