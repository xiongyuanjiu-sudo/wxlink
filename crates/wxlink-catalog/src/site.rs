//! 把 Catalog 导出为不依赖 WxLink、不访问网络的只读静态站点。
//!
//! 每个会话按游标分页（默认每页 `DEFAULT_PAGE_SIZE` = 2000 条，不在内存累积全会话消息）复用已验证的自包含 HTML 阅读器；
//! 超过一页时写出 `chat-<id>-pN.html` 分片并在页内与目录页提供纯数字链接。保留搜索、类型/发送人筛选、日期跳转、
//! 深浅主题），外层只生成一个纯链接目录页。图片经离线媒体层恢复成浏览器可读文件；
//! 仍然无法解密的 V2 图片保留明确提示，不把密文伪装成图片。所有页面都通过相对
//! 路径引用 `media/`，可以直接用 `file://` 打开，不需要本地服务器。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use wxlink_common::time::{format_unix_ts, now_ts_and_text};
use wxlink_formats::{escape_html, render_html, ExportBundle, ExportBundleMeta, ExportRecord};
use wxlink_message::MediaResolution;

use crate::assets::{load_offline_image, OfflineImageError};
use crate::{other, Catalog, CatalogError, ConversationView, MessageQuery, MessageView};

pub const SITE_SCHEMA_VERSION: u32 = 1;
/// 单页 HTML 默认最大消息条数（与 MessageQuery::MAX_LIMIT 对齐）。
pub const DEFAULT_PAGE_SIZE: usize = MessageQuery::MAX_LIMIT;

#[derive(Clone)]
pub struct SiteOptions {
    /// 目录页标题；留空使用 `WxLink 离线聊天档案`。
    pub title: String,
    /// 仅本次导出使用的 V2 图片密钥；不写入任何输出文件。
    pub v2_image_key: Option<[u8; 16]>,
}

impl std::fmt::Debug for SiteOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SiteOptions")
            .field("title", &self.title)
            .field("v2_image_key_set", &self.v2_image_key.is_some())
            .finish()
    }
}

impl Default for SiteOptions {
    fn default() -> Self {
        Self {
            title: "WxLink 离线聊天档案".into(),
            v2_image_key: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct SiteReport {
    pub output: String,
    pub conversations: usize,
    /// 实际写出的会话 HTML 页片总数（分页时大于会话数；index.html 与 site.json 不计入）。
    pub pages: usize,
    pub messages: usize,
    /// 成功写入输出目录的媒体文件数（明文图片、解密后的图片、原样复制的非图片附件）。
    pub media_files: usize,
    /// 原样复制的非图片附件数。
    pub files_copied: usize,
    pub images_plain: usize,
    pub images_decrypted: usize,
    /// 因缺密钥或密钥不匹配而未发布的图片数。
    pub images_need_key: usize,
    /// 非图片附件在 Catalog 中有记录，但归档文件缺失/无法读取。
    pub attachments_missing: usize,
    /// 图片记录存在，但格式损坏、超限或其他原因不能离线预览。
    pub images_skipped: usize,
    pub bytes_written: u64,
}

#[derive(Debug, Serialize)]
struct Manifest<'a> {
    schema_version: u32,
    title: &'a str,
    generated_at: &'a str,
    conversations: usize,
    messages: usize,
    pages: Vec<ManifestPage>,
}

#[derive(Debug, Serialize)]
struct ManifestPage {
    id: i64,
    title: String,
    file: String,
    messages: usize,
    last_time: String,
    source: String,
}

/// 只读导出 Catalog 到一个全新的目录；先写同父目录临时目录，全部成功后再改名。
/// 目标已存在时直接拒绝，不覆盖、不混入旧站点。
pub fn export_site(
    catalog: &Catalog,
    out_dir: &Path,
    options: &SiteOptions,
) -> Result<SiteReport, CatalogError> {
    if out_dir.exists() {
        return Err(other(format!(
            "输出目录已存在：{}；不会覆盖旧站点，请换一个新目录",
            out_dir.display()
        )));
    }
    let file_name = out_dir
        .file_name()
        .ok_or_else(|| other("输出目录必须有目录名，不能直接写磁盘根目录"))?;
    let parent = out_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let staging = parent.join(format!(
        ".{}.tmp-{}-{nonce}",
        file_name.to_string_lossy(),
        std::process::id()
    ));
    // 导出的 HTML 与恢复出的图片全是明文：先给 staging 设私有 DACL（rename 后新 out_dir 保留该 ACL，页内文件自动继承）。
    wxlink_common::win_acl::ensure_private_dir_all(&staging)?;

    let built = write_site_with_page_size(catalog, &staging, options, out_dir, DEFAULT_PAGE_SIZE);
    match built {
        Ok(mut report) => {
            report.bytes_written = match directory_bytes(&staging) {
                Ok(bytes) => bytes,
                Err(err) => {
                    let _ = fs::remove_dir_all(&staging);
                    return Err(err);
                }
            };
            if let Err(err) = fs::rename(&staging, out_dir) {
                let _ = fs::remove_dir_all(&staging);
                return Err(err.into());
            }
            Ok(report)
        }
        Err(err) => {
            let _ = fs::remove_dir_all(&staging);
            Err(err)
        }
    }
}

fn write_site_with_page_size(
    catalog: &Catalog,
    root: &Path,
    options: &SiteOptions,
    final_output: &Path,
    page_size: usize,
) -> Result<SiteReport, CatalogError> {
    let title = if options.title.trim().is_empty() {
        "WxLink 离线聊天档案"
    } else {
        options.title.trim()
    };
    let (_, generated_at) = now_ts_and_text();
    let mut report = SiteReport {
        output: final_output.display().to_string(),
        ..Default::default()
    };
    let mut manifest_pages = Vec::new();
    let mut published: BTreeMap<String, Published> = BTreeMap::new();
    let mut multi_page_links: Vec<(String, Vec<String>)> = Vec::new();

    for conversation in catalog.list_conversations()? {
        let mut page_files: Vec<String> = Vec::new();
        let mut conv_total = 0usize;
        let mut cursor: Option<(i64, i64, i64)> = None;
        let mut page_no = 1usize;

        loop {
            // limit 在 MessageQuery::effective_limit 里夹在 1..=MAX_LIMIT：
            // want < MAX_LIMIT 时用 +1 lookahead 精确知道有无下一页；want == MAX_LIMIT 时最多多一次空结果探测（由下方保护不写空尾页）。
            let want = page_size.clamp(1, MessageQuery::MAX_LIMIT);
            let query_limit = if want < MessageQuery::MAX_LIMIT {
                want + 1
            } else {
                want
            };
            let mut batch =
                catalog.query_conversation_after(conversation.id, cursor, query_limit)?;
            if batch.is_empty() && page_no > 1 {
                // 防御整数倍分页或并发删除导致的空尾页：绝不生成空页片或悬空「下一页」链接。
                break;
            }
            let has_more = if want < MessageQuery::MAX_LIMIT {
                batch.len() > want
            } else {
                batch.len() == want
            };
            if batch.len() > want {
                batch.truncate(want);
            }
            // 游标必须取截断后本页最后一条（不能含 lookahead 多取的那条），否则下一页会漏掉该条。
            if let Some(last) = batch.last() {
                cursor = Some((last.create_time, last.sort_seq, last.id));
            }
            let batch_len = batch.len();
            let records = build_records(
                &batch,
                catalog.data_dir(),
                root,
                options.v2_image_key,
                &mut published,
                &mut report,
            )?;
            let page_name = if page_no == 1 {
                format!("chat-{}.html", conversation.id)
            } else {
                format!("chat-{}-p{page_no}.html", conversation.id)
            };
            let prev_href = if page_no <= 1 {
                None
            } else if page_no == 2 {
                Some(format!("chat-{}.html", conversation.id))
            } else {
                Some(format!("chat-{}-p{}.html", conversation.id, page_no - 1))
            };
            let next_href = if has_more {
                Some(format!("chat-{}-p{}.html", conversation.id, page_no + 1))
            } else {
                None
            };
            let mut html =
                render_conversation(&conversation, records, &generated_at).map_err(|err| {
                    other(format!(
                        "渲染会话 {} 第 {page_no} 页失败：{err}",
                        conversation.id
                    ))
                })?;
            inject_page_nav(
                &mut html,
                &render_page_nav(page_no, prev_href.as_deref(), next_href.as_deref()),
            );
            fs::write(root.join(&page_name), html)?;
            report.pages += 1;
            report.messages += batch_len;
            conv_total += batch_len;
            page_files.push(page_name);
            if !has_more {
                break;
            }
            page_no += 1;
        }

        // 0 消息会话防御（正常 loop 首轮即使空也会写第 1 页，此处兜底保证 page_files 非空）。
        if page_files.is_empty() {
            let html = render_conversation(&conversation, Vec::new(), &generated_at)
                .map_err(|err| other(format!("渲染空会话 {} 失败：{err}", conversation.id)))?;
            let first = format!("chat-{}.html", conversation.id);
            fs::write(root.join(&first), html)?;
            report.pages += 1;
            page_files.push(first);
        }

        report.conversations += 1;
        if page_files.len() > 1 {
            multi_page_links.push((page_title(&conversation), page_files.clone()));
        }
        manifest_pages.push(ManifestPage {
            id: conversation.id,
            title: page_title(&conversation),
            file: page_files[0].clone(),
            messages: conv_total,
            last_time: if conversation.last_time > 0 {
                format_unix_ts(conversation.last_time)
            } else {
                conversation.last_time_text.clone()
            },
            source: conversation.source_label.clone(),
        });
    }

    let mut index = render_index(title, &generated_at, &manifest_pages, &report);
    if !multi_page_links.is_empty() {
        let mut nav = String::from(
            r#"<section style="margin:22px 0;padding:16px 20px;background:rgba(127,127,127,0.08);border-radius:10px"><h2 style="font-size:15px;margin:0 0 8px">分页直达（长会话已按页拆分）</h2>"#,
        );
        for (title_text, files) in &multi_page_links {
            nav.push_str(&format!(
                r#"<div style="margin:8px 0;line-height:1.9"><strong>{}</strong>："#,
                escape_html(title_text)
            ));
            for (idx, f) in files.iter().enumerate() {
                nav.push_str(&format!(
                    r#"<a style="margin-right:10px" href="{}">第 {} 页</a>"#,
                    escape_html(f),
                    idx + 1
                ));
            }
            nav.push_str("</div>");
        }
        nav.push_str("</section>");
        index = index.replacen("<footer>", &format!("{nav}<footer>"), 1);
    }
    fs::write(root.join("index.html"), index)?;
    let manifest = Manifest {
        schema_version: SITE_SCHEMA_VERSION,
        title,
        generated_at: &generated_at,
        conversations: report.conversations,
        messages: report.messages,
        pages: manifest_pages,
    };
    fs::write(
        root.join("site.json"),
        serde_json::to_string_pretty(&manifest)
            .map_err(|err| other(format!("写入站点清单失败：{err}")))?,
    )?;
    Ok(report)
}

fn page_title(conversation: &ConversationView) -> String {
    if conversation.display_name.trim().is_empty() {
        conversation.chat_wxid.clone()
    } else {
        conversation.display_name.clone()
    }
}

fn render_page_nav(page_no: usize, prev: Option<&str>, next: Option<&str>) -> String {
    let mut s = String::from(
        r#"<div style="max-width:960px;margin:10px auto;padding:10px 16px;display:flex;gap:16px;align-items:center;font:14px/1.5 'Microsoft YaHei UI',system-ui,sans-serif">"#,
    );
    if let Some(p) = prev {
        s.push_str(&format!(
            r#"<a style="color:#4787f7" href="{}">上一页</a>"#,
            escape_html(p)
        ));
    }
    s.push_str(&format!("<span>第 {page_no} 页</span>"));
    if let Some(n) = next {
        s.push_str(&format!(
            r#"<a style="color:#4787f7" href="{}">下一页</a>"#,
            escape_html(n)
        ));
    }
    s.push_str(r#"<a style="color:#4787f7;margin-left:auto" href="index.html">回到目录</a></div>"#);
    s
}

fn inject_page_nav(html: &mut String, nav: &str) {
    // 阅读器脚本只改 #timeline.innerHTML，不动 body 尾部节点，插在 </body> 前不会被覆盖。
    if let Some(pos) = html.rfind("</body>") {
        html.insert_str(pos, nav);
    } else {
        html.push_str(nav);
    }
}

/// 解析消息 detail_json：正常纯字符串对象直接走 BTreeMap 反序列化；若个别字段是数字/布尔
///（例如 size:123），不能因类型不符把整行抹成空 Map 而丢掉 file_name/url 等有效字段。
fn parse_detail_map(json_str: &str) -> BTreeMap<String, String> {
    let trimmed = json_str.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        return BTreeMap::new();
    }
    if let Ok(map) = serde_json::from_str::<BTreeMap<String, String>>(json_str) {
        return map;
    }
    match serde_json::from_str::<serde_json::Value>(json_str) {
        Ok(serde_json::Value::Object(obj)) => obj
            .into_iter()
            .filter_map(|(key, value)| {
                let text = match value {
                    serde_json::Value::String(s) => Some(s),
                    serde_json::Value::Number(n) => Some(n.to_string()),
                    serde_json::Value::Bool(b) => Some(b.to_string()),
                    _ => None,
                };
                text.map(|value| (key, value))
            })
            .collect(),
        _ => BTreeMap::new(),
    }
}

fn build_records(
    messages: &[MessageView],
    catalog_data_dir: &Path,
    root: &Path,
    v2_key: Option<[u8; 16]>,
    published: &mut BTreeMap<String, Published>,
    report: &mut SiteReport,
) -> Result<Vec<ExportRecord>, CatalogError> {
    let mut records = Vec::with_capacity(messages.len());

    for message in messages {
        let media = if let Some(attachment) = &message.attachment {
            let key = format!("{}:{}", attachment.sha256, attachment.ext);
            let state = if let Some(existing) = published.get(&key) {
                existing.clone()
            } else {
                let resolved =
                    publish_attachment(attachment, catalog_data_dir, root, v2_key, report)?;
                published.insert(key, resolved.clone());
                resolved
            };
            Some(state.resolution())
        } else if !message.media_status.is_empty() {
            Some(MediaResolution {
                status: message.media_status.clone(),
                ..Default::default()
            })
        } else {
            None
        };
        records.push(ExportRecord {
            shard: message.shard.clone(),
            local_id: message.local_id.clone(),
            sort_seq: message.sort_seq,
            create_time: message.create_time,
            time_text: message.time_text.clone(),
            local_type: message.local_type,
            kind: message.kind.clone(),
            is_self: message.is_self,
            sender_id: message.sender_wxid.clone(),
            sender_wxid: message.sender_wxid.clone(),
            sender_display: message.sender_display.clone(),
            text: message.text.clone(),
            quote_text: (!message.quote_text.is_empty()).then(|| message.quote_text.clone()),
            detail: parse_detail_map(&message.detail_json),
            media,
            error: None,
        });
    }
    Ok(records)
}

#[derive(Debug, Clone)]
enum Published {
    File(MediaResolution),
    MissingKey {
        mime: String,
        size: u64,
        status: &'static str,
    },
    Missing,
    Unavailable {
        mime: String,
        size: u64,
    },
}

impl Published {
    fn resolution(&self) -> MediaResolution {
        match self {
            Self::File(resolution) => resolution.clone(),
            Self::MissingKey { mime, size, status } => MediaResolution {
                status: (*status).into(),
                mime: mime.clone(),
                size: *size,
                ..Default::default()
            },
            Self::Missing => MediaResolution {
                status: "attachment_missing".into(),
                ..Default::default()
            },
            Self::Unavailable { mime, size } => MediaResolution {
                status: "offline_preview_unavailable".into(),
                mime: mime.clone(),
                size: *size,
                ..Default::default()
            },
        }
    }
}

fn publish_attachment(
    attachment: &crate::AttachmentView,
    catalog_data_dir: &Path,
    root: &Path,
    v2_key: Option<[u8; 16]>,
    report: &mut SiteReport,
) -> Result<Published, CatalogError> {
    let Some(id) = safe_asset_id(&attachment.sha256) else {
        report.attachments_missing += 1;
        return Ok(Published::Missing);
    };
    let source = match attachment_source_path(catalog_data_dir, &attachment.stored_path) {
        Some(path) => path,
        None => return Ok(missing_attachment(report)),
    };
    if !source.is_file() {
        return Ok(missing_attachment(report));
    }

    let image_candidate = attachment.mime.to_ascii_lowercase().starts_with("image/")
        || attachment.ext.eq_ignore_ascii_case("dat")
        || attachment
            .original_name
            .to_ascii_lowercase()
            .ends_with(".dat");
    if image_candidate {
        match load_offline_image(&source, v2_key) {
            Ok(image) => {
                let rel = format!("media/{id}.{}", image.extension);
                write_media_once(root, &rel, &image.bytes)?;
                report.media_files += 1;
                if image.was_decrypted() {
                    report.images_decrypted += 1;
                } else {
                    report.images_plain += 1;
                }
                Ok(Published::File(MediaResolution {
                    status: "copied".into(),
                    rel_path: rel,
                    mime: image.mime.into(),
                    size: image.bytes.len() as u64,
                    source_path: String::new(),
                }))
            }
            Err(OfflineImageError::Missing(_)) => Ok(missing_attachment(report)),
            Err(OfflineImageError::EncryptedV2KeyMissing) => {
                report.images_need_key += 1;
                Ok(Published::MissingKey {
                    mime: attachment.mime.clone(),
                    size: attachment.size,
                    status: "encrypted_v2_key_missing",
                })
            }
            Err(OfflineImageError::EncryptedV2KeyMismatch) => {
                report.images_need_key += 1;
                Ok(Published::MissingKey {
                    mime: attachment.mime.clone(),
                    size: attachment.size,
                    status: "encrypted_v2_key_mismatch",
                })
            }
            Err(OfflineImageError::Unsupported(_))
            | Err(OfflineImageError::TooLarge { .. })
            | Err(OfflineImageError::Io(_)) => {
                report.images_skipped += 1;
                Ok(Published::Unavailable {
                    mime: attachment.mime.clone(),
                    size: attachment.size,
                })
            }
        }
    } else {
        let ext = safe_extension(&attachment.ext);
        let rel = format!("media/{id}.{ext}");
        let media_dir = root.join("media");
        fs::create_dir_all(&media_dir)?;
        let destination = root.join(&rel);
        if !destination.exists() {
            fs::copy(&source, &destination)?;
        }
        let size = fs::metadata(&destination)?.len();
        report.files_copied += 1;
        report.media_files += 1;
        Ok(Published::File(MediaResolution {
            status: "copied".into(),
            rel_path: rel,
            mime: if attachment.mime.is_empty() {
                "application/octet-stream".into()
            } else {
                attachment.mime.clone()
            },
            size,
            source_path: String::new(),
        }))
    }
}

/// 只从 Catalog 自带的 `attachments/` 仓库读取；拒绝数据库里被改成绝对路径、
/// 盘符或带 `..` 的 stored_path，并在解析符号链接后再确认仍在附件仓库内，
/// 避免只读导出被一份恶意 Catalog（连同仓库里的链接）引去复制任意文件。
fn attachment_source_path(catalog_data_dir: &Path, stored_path: &str) -> Option<PathBuf> {
    use std::path::Component;
    let relative = Path::new(stored_path.trim());
    let mut components = relative.components();
    if components.next() != Some(Component::Normal("attachments".as_ref())) {
        return None;
    }
    if !components.all(|part| matches!(part, Component::Normal(_))) {
        return None;
    }
    let repository = fs::canonicalize(catalog_data_dir.join("attachments")).ok()?;
    let candidate = fs::canonicalize(catalog_data_dir.join(relative)).ok()?;
    candidate.starts_with(&repository).then_some(candidate)
}

fn missing_attachment(report: &mut SiteReport) -> Published {
    report.attachments_missing += 1;
    Published::Missing
}

fn write_media_once(root: &Path, rel: &str, bytes: &[u8]) -> Result<(), CatalogError> {
    let path = root.join(rel);
    if path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, bytes)?;
    Ok(())
}

fn safe_asset_id(sha256: &str) -> Option<String> {
    let value = sha256.trim().to_ascii_lowercase();
    (!value.is_empty() && value.bytes().all(|b| b.is_ascii_hexdigit())).then_some(value)
}

fn safe_extension(ext: &str) -> String {
    let cleaned: String = ext
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(10)
        .collect::<String>()
        .to_ascii_lowercase();
    if cleaned.is_empty() {
        "bin".into()
    } else {
        cleaned
    }
}

fn render_conversation(
    conversation: &ConversationView,
    records: Vec<ExportRecord>,
    generated_at: &str,
) -> Result<String, String> {
    let shards = records
        .iter()
        .map(|record| record.shard.clone())
        .filter(|s| !s.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let max_create_time = records.iter().map(|r| r.create_time).max().unwrap_or(0);
    let max_sort_seq = records.iter().map(|r| r.sort_seq).max().unwrap_or(0);
    let bundle = ExportBundle {
        schema_version: 2,
        meta: ExportBundleMeta {
            schema_version: 2,
            session_wxid: conversation.chat_wxid.clone(),
            session_display: page_title(conversation),
            own_wxid: conversation.account.clone(),
            table_name: String::new(),
            shards,
            exported_at: generated_at.to_string(),
            exported_ts: now_ts_and_text().0,
            max_create_time,
            max_sort_seq,
            total_messages: records.len(),
            filters: serde_json::json!({
                "source": "catalog_portable_site",
                "conversation_id": conversation.id,
                "source_kind": conversation.source_kind,
            }),
        },
        messages: records,
    };
    render_html(&bundle)
}

fn render_index(
    title: &str,
    generated_at: &str,
    pages: &[ManifestPage],
    report: &SiteReport,
) -> String {
    let mut rows = String::new();
    if pages.is_empty() {
        rows.push_str("<p class=\"empty\">档案库里还没有可发布的会话。</p>");
    } else {
        for page in pages {
            rows.push_str(&format!(
                "<li><a href=\"{}\"><span class=\"name\">{}</span><span class=\"meta\">{} 条 · {} · {}</span></a></li>",
                escape_html(&page.file),
                escape_html(&page.title),
                page.messages,
                escape_html(&page.last_time),
                escape_html(&page.source),
            ));
        }
    }
    format!(
        "<!doctype html>\n<html lang=\"zh-CN\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{title}</title><style>{style}</style></head><body><main><header><h1>{title}</h1><p>{generated} · {conversations} 个会话 · {messages} 条消息 · {media} 个已发布附件</p>{notes}</header><ul>{rows}</ul><footer>这是只读的本地归档副本，不会连接微信或外部网络。搜索、筛选和主题切换在单个会话页面内完成；原始归档保持原样。</footer></main></body></html>\n",
        title = escape_html(title),
        generated = escape_html(generated_at),
        conversations = report.conversations,
        messages = report.messages,
        media = report.media_files,
        notes = if report.images_need_key > 0 || report.attachments_missing > 0 || report.images_skipped > 0 {
            format!(
                "<p class=\"warn\">未发布：缺密钥图片 {} 个 · 源文件缺失 {} 个 · 暂不可预览图片 {} 个</p>",
                report.images_need_key, report.attachments_missing, report.images_skipped
            )
        } else {
            String::new()
        },
        rows = rows,
        style = INDEX_STYLE,
    )
}

const INDEX_STYLE: &str = r#"
:root{color-scheme:light dark;font-family:"Microsoft YaHei UI","PingFang SC",system-ui,sans-serif}
body{margin:0;background:#eef1f5;color:#202632}
main{max-width:880px;margin:40px auto;padding:0 20px}
header{background:#fff;border-radius:12px;padding:22px 26px;box-shadow:0 2px 14px #0000000d}
h1{margin:0 0 8px;font-size:24px}header p{margin:4px 0;color:#667085}
.warn{color:#a15c00!important}
ul{list-style:none;padding:0;margin:22px 0;display:grid;gap:10px}
li a{display:flex;justify-content:space-between;gap:16px;align-items:center;background:#fff;border-radius:10px;padding:16px 20px;text-decoration:none;color:inherit;box-shadow:0 1px 5px #0000000a}
li a:hover{outline:2px solid #4787f7}.name{font-weight:600}.meta{color:#667085;font-size:13px;text-align:right}
.empty,footer{color:#667085;font-size:13px}footer{margin-top:24px;line-height:1.7}
@media(prefers-color-scheme:dark){body{background:#151922;color:#e5e7eb}header,li a{background:#202633}.meta,header p,.empty,footer{color:#9aa4b2}}
"#;

fn directory_bytes(dir: &Path) -> Result<u64, CatalogError> {
    let mut total = 0u64;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        if meta.is_dir() {
            total += directory_bytes(&entry.path())?;
        } else {
            total += meta.len();
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "wxlink-site-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn png_bytes() -> Vec<u8> {
        vec![
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x11, 0x22, 0x33,
        ]
    }

    #[test]
    fn options_debug_redacts_v2_key() {
        let options = SiteOptions {
            title: "测试".into(),
            v2_image_key: Some([171; 16]),
        };
        let rendered = format!("{options:?}");
        assert!(rendered.contains("v2_image_key_set: true"));
        assert!(!rendered.contains("171"));
    }

    #[test]
    fn exports_standalone_pages_media_and_escapes_untrusted_text() {
        let tmp = temp_dir("full");
        let data = tmp.join("catalog-data");
        fs::create_dir_all(&data).unwrap();
        let source_dir = tmp.join("source");
        fs::create_dir_all(&source_dir).unwrap();
        let plain_path = source_dir.join("plain.png");
        fs::write(&plain_path, png_bytes()).unwrap();
        let pdf_path = source_dir.join("doc.pdf");
        fs::write(&pdf_path, b"%PDF-1.4 demo").unwrap();
        let mut v2 = Vec::new();
        v2.extend_from_slice(&wxlink_media::V2_MAGIC);
        v2.extend_from_slice(&32u32.to_le_bytes());
        v2.extend_from_slice(&16u32.to_le_bytes());
        v2.extend_from_slice(&[0x01, 0x02, 0x03]);
        let v2_path = source_dir.join("hidden.dat");
        fs::write(&v2_path, &v2).unwrap();

        let mut cat = Catalog::open_in_memory(&data).unwrap();
        let png = cat
            .store_attachment(&plain_path, "图.png", "image/png")
            .unwrap();
        let pdf = cat
            .store_attachment(&pdf_path, "资料.pdf", "application/pdf")
            .unwrap();
        let hidden = cat
            .store_attachment(&v2_path, "隐藏.png", "image/png")
            .unwrap();
        cat.conn
            .execute(
                "INSERT INTO sources(kind,label,account,path,imported_at) VALUES ('external_json','<来源>','demo','private.json','now')",
                [],
            )
            .unwrap();
        let source_id = cat.conn.last_insert_rowid();
        cat.conn
            .execute(
                "INSERT INTO conversations(source_id,chat_wxid,display_name,chat_type,last_time) VALUES (?1,'wxid_demo','<b>演示 & 归档</b>','direct',200)",
                rusqlite::params![source_id],
            )
            .unwrap();
        let conv = cat.conn.last_insert_rowid();
        let inserts = [
            ("text", "<img src=x onerror=alert(1)>", 100_i64, None, None),
            ("image", "[图片]", 120, Some(png.id), Some("image/png")),
            ("file", "[文件]", 140, Some(pdf.id), Some("application/pdf")),
            (
                "image",
                "[缺密钥图片]",
                160,
                Some(hidden.id),
                Some("image/png"),
            ),
        ];
        for (index, (kind, text, time, attachment, mime)) in inserts.iter().enumerate() {
            let detail = match mime {
                Some(mime) => serde_json::json!({"file_name": format!("{kind}.bin"), "mime": mime})
                    .to_string(),
                None => "{}".into(),
            };
            cat.conn.execute(
                "INSERT INTO messages(source_id,conversation_id,origin_key,shard,local_id,sort_seq,create_time,local_type,kind,is_self,sender_wxid,sender_display,text,detail_json,media_status,attachment_id) VALUES (?1,?2,?3,'message_0.db',?4,?4,?5,0,?6,0,'wxid_sender','发送者',?7,?8,?9,?10)
                ",
                rusqlite::params![source_id,conv,format!("k{index}"),(index+1).to_string(),time,kind,text,detail,mime.unwrap_or(""),*attachment],
            ).unwrap();
        }
        let out = tmp.join("site");
        let report = export_site(
            &cat,
            &out,
            &SiteOptions {
                title: "<测试站点>".into(),
                v2_image_key: None,
            },
        )
        .unwrap();
        assert_eq!(report.conversations, 1);
        assert_eq!(report.pages, 1);
        assert_eq!(report.messages, 4);
        assert_eq!(report.images_plain, 1);
        assert_eq!(report.images_decrypted, 0);
        assert_eq!(report.images_need_key, 1);
        assert_eq!(report.files_copied, 1);
        assert_eq!(report.attachments_missing, 0);
        assert_eq!(report.media_files, 2);
        assert!(report.bytes_written > 0);
        assert!(out.join("index.html").is_file());
        assert!(out.join("site.json").is_file());
        assert!(out.join("chat-1.html").is_file());
        assert!(out
            .join("media")
            .join(format!("{}.png", png.sha256))
            .is_file());
        assert_eq!(
            fs::read(out.join("media").join(format!("{}.pdf", pdf.sha256))).unwrap(),
            b"%PDF-1.4 demo"
        );
        assert!(!out
            .join("media")
            .join(format!("{}.png", hidden.sha256))
            .exists());
        assert!(!out
            .join("media")
            .join(format!("{}.dat", hidden.sha256))
            .exists());

        let index = fs::read_to_string(out.join("index.html")).unwrap();
        assert!(index.contains("&lt;测试站点&gt;"));
        assert!(index.contains("&lt;b&gt;演示 &amp; 归档&lt;/b&gt;"));
        assert!(!index.contains("<b>演示"));
        assert!(!index.contains("private.json"));
        assert!(index.contains("未发布：缺密钥图片 1 个"));
        let page = fs::read_to_string(out.join("chat-1.html")).unwrap();
        // 页面由内嵌 JSON + 固定阅读器脚本动态渲染，媒体引用应存在于数据包中。
        assert!(page.contains(&format!("\"rel_path\":\"media/{}.png\"", png.sha256)));
        assert!(page.contains(&format!("\"rel_path\":\"media/{}.pdf\"", pdf.sha256)));
        assert!(page.contains("\"status\":\"encrypted_v2_key_missing\""));
        assert!(page.contains("V2加密图片(缺密钥)"));
        assert!(!page.contains("<img src=x onerror=alert(1)>"));
        assert!(!page.contains("private.json"));

        let before = fs::read(out.join("index.html")).unwrap();
        let err = export_site(&cat, &out, &SiteOptions::default()).unwrap_err();
        assert!(err.to_string().contains("输出目录已存在"));
        assert_eq!(fs::read(out.join("index.html")).unwrap(), before);
        let _ = fs::remove_dir_all(&tmp);
    }

    fn seed_text_conversation(cat: &Catalog, chat_wxid: &str, count: usize) -> i64 {
        cat.conn
            .execute(
                "INSERT INTO sources(kind,label,account,path,imported_at) VALUES ('external_json','测试源','demo','synthetic.json','now')",
                [],
            )
            .unwrap();
        let source_id = cat.conn.last_insert_rowid();
        cat.conn
            .execute(
                "INSERT INTO conversations(source_id,chat_wxid,display_name,chat_type,last_time) VALUES (?1,?2,'分页会话','direct',500)",
                rusqlite::params![source_id, chat_wxid],
            )
            .unwrap();
        let conv = cat.conn.last_insert_rowid();
        for i in 0..count {
            let text = format!("unique_msg_{chat_wxid}_{i}");
            cat.conn
                .execute(
                    "INSERT INTO messages(source_id,conversation_id,origin_key,shard,local_id,sort_seq,create_time,local_type,kind,is_self,sender_wxid,sender_display,text,detail_json,media_status,attachment_id) VALUES (?1,?2,?3,'message_0.db',?4,?4,?5,0,'text',0,'wxid_sender','发送者',?6,'{}','',NULL)",
                    rusqlite::params![
                        source_id,
                        conv,
                        format!("k-{chat_wxid}-{i}"),
                        (i + 1).to_string(),
                        1_700_000_000_i64 + i as i64,
                        text
                    ],
                )
                .unwrap();
        }
        conv
    }

    fn write_paged_site(cat: &Catalog, out: &Path, page_size: usize) -> SiteReport {
        assert!(!out.exists());
        let staging = out.parent().unwrap().join(format!(
            ".staging-test-{}-{}",
            std::process::id(),
            out.file_name().unwrap().to_string_lossy()
        ));
        let _ = fs::remove_dir_all(&staging);
        wxlink_common::win_acl::ensure_private_dir_all(&staging).unwrap();
        let report =
            write_site_with_page_size(cat, &staging, &SiteOptions::default(), out, page_size)
                .unwrap();
        fs::rename(&staging, out).unwrap();
        report
    }

    #[test]
    fn pagination_7_messages_page_size_3_splits_into_3_linked_pages() {
        let tmp = temp_dir("p7");
        let data = tmp.join("catalog-data");
        let cat = Catalog::open_in_memory(&data).unwrap();
        let _conv = seed_text_conversation(&cat, "wxid_page_a", 7);
        let out = tmp.join("site7");
        let report = write_paged_site(&cat, &out, 3);
        assert_eq!(report.conversations, 1);
        assert_eq!(report.pages, 3, "7 条按每页 3 条应分 3 页（3+3+1）");
        assert_eq!(report.messages, 7);

        let p1 = fs::read_to_string(out.join("chat-1.html")).unwrap();
        let p2 = fs::read_to_string(out.join("chat-1-p2.html")).unwrap();
        let p3 = fs::read_to_string(out.join("chat-1-p3.html")).unwrap();
        assert!(!out.join("chat-1-p4.html").exists(), "不得有空尾页 p4");

        assert!(p1.contains("unique_msg_wxid_page_a_0") && p1.contains("unique_msg_wxid_page_a_2"));
        assert!(
            !p1.contains("unique_msg_wxid_page_a_3"),
            "第 1 页不含第 4 条"
        );
        assert!(
            p2.contains("unique_msg_wxid_page_a_3") && !p2.contains("unique_msg_wxid_page_a_6")
        );

        assert!(p1.contains("chat-1-p2.html") && !p1.contains("chat-1-p3.html"));
        assert!(p2.contains("chat-1.html") && p2.contains("chat-1-p3.html"));
        assert!(p3.contains("chat-1-p2.html") && !p3.contains("chat-1-p4.html"));

        let index = fs::read_to_string(out.join("index.html")).unwrap();
        assert!(
            index.contains("分页直达")
                && index.contains("chat-1-p2.html")
                && index.contains("chat-1-p3.html")
        );
        let manifest: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(out.join("site.json")).unwrap()).unwrap();
        assert_eq!(manifest["pages"][0]["file"], "chat-1.html");
        assert_eq!(manifest["pages"][0]["messages"], 7);
        assert_eq!(manifest["conversations"], 1);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn pagination_exact_multiple_6_by_3_has_two_pages_and_no_empty_tail() {
        let tmp = temp_dir("p6");
        let data = tmp.join("catalog-data");
        let cat = Catalog::open_in_memory(&data).unwrap();
        seed_text_conversation(&cat, "wxid_page_b", 6);
        let out = tmp.join("site6");
        let report = write_paged_site(&cat, &out, 3);
        assert_eq!(report.pages, 2, "6 条按每页 3 条恰好 2 页，不多写空第 3 页");
        assert_eq!(report.messages, 6);
        assert!(out.join("chat-1.html").is_file());
        assert!(out.join("chat-1-p2.html").is_file());
        assert!(!out.join("chat-1-p3.html").exists());
        let p1 = fs::read_to_string(out.join("chat-1.html")).unwrap();
        let p2 = fs::read_to_string(out.join("chat-1-p2.html")).unwrap();
        assert!(p1.contains("chat-1-p2.html"));
        assert!(
            !p2.contains("chat-1-p3.html"),
            "最后一页不能出现指向不存在下一页的链接"
        );
        assert!(p2.contains("unique_msg_wxid_page_b_5"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn parse_detail_map_keeps_fields_for_mixed_types() {
        assert!(parse_detail_map("").is_empty());
        assert!(parse_detail_map("{}").is_empty());
        assert!(parse_detail_map("   ").is_empty());
        assert!(parse_detail_map("null").is_empty());
        assert!(parse_detail_map("[1,2]").is_empty());
        assert!(parse_detail_map("不是 JSON").is_empty());

        let pure = parse_detail_map(r#"{"a":"1","b":"文本"}"#);
        assert_eq!(pure.len(), 2);
        assert_eq!(pure.get("a").map(String::as_str), Some("1"));
        assert_eq!(pure.get("b").map(String::as_str), Some("文本"));

        let mixed = parse_detail_map(
            r#"{"file_name":"报告.pdf","size":123,"ratio":1.5,"ok":true,"no":false,"url":"https://example.com/a","null_v":null,"arr":[1,2],"obj":{"x":1}}"#,
        );
        assert_eq!(mixed.len(), 6, "只保留 String/Number/Bool 字段: {mixed:?}");
        assert_eq!(mixed.get("file_name").map(String::as_str), Some("报告.pdf"));
        assert_eq!(mixed.get("size").map(String::as_str), Some("123"));
        assert_eq!(mixed.get("ratio").map(String::as_str), Some("1.5"));
        assert_eq!(mixed.get("ok").map(String::as_str), Some("true"));
        assert_eq!(mixed.get("no").map(String::as_str), Some("false"));
        assert_eq!(
            mixed.get("url").map(String::as_str),
            Some("https://example.com/a")
        );
        assert!(!mixed.contains_key("null_v"));
        assert!(!mixed.contains_key("arr"));
        assert!(!mixed.contains_key("obj"));
    }

    #[test]
    fn keyset_cursor_and_default_export_handle_massive_ties() {
        let tmp = temp_dir("keyset-ties");
        let data = tmp.join("catalog-data");
        let cat = Catalog::open_in_memory(&data).unwrap();
        cat.conn
            .execute(
                "INSERT INTO sources(kind,label,account,path,imported_at) VALUES ('external_json','平局源','demo','ties.json','now')",
                [],
            )
            .unwrap();
        let source_id = cat.conn.last_insert_rowid();
        cat.conn
            .execute(
                "INSERT INTO conversations(source_id,chat_wxid,display_name,chat_type,last_time) VALUES (?1,'wxid_ties','平局会话','direct',1700000003)",
                rusqlite::params![source_id],
            )
            .unwrap();
        let conv = cat.conn.last_insert_rowid();

        const N: i64 = 5123;
        cat.conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        {
            let mut stmt = cat
                .conn
                .prepare(
                    "INSERT INTO messages(source_id,conversation_id,origin_key,shard,local_id,sort_seq,create_time,local_type,kind,is_self,sender_wxid,sender_display,text,detail_json,media_status,attachment_id) VALUES (?1,?2,?3,'message_0.db',?4,?5,?6,0,'text',0,'wxid_sender','发送者',?7,?8,'',NULL)",
                )
                .unwrap();
            for i in 0..N {
                // create_time 仅 4 种取值、sort_seq 仅 3 种取值 -> 每对平局约 427 行，只能靠 id 决胜。
                let create_time = 1_700_000_000_i64 + (i % 4);
                let sort_seq = i % 3;
                let detail = if i == 0 {
                    r#"{"file_name":"报告.pdf","size":123,"pinned":true}"#
                } else {
                    "{}"
                };
                stmt.execute(rusqlite::params![
                    source_id,
                    conv,
                    format!("tie-key-{i}"),
                    format!("lid-{i:05}"),
                    sort_seq,
                    create_time,
                    format!("uniq_text_{i:05}"),
                    detail,
                ])
                .unwrap();
            }
        }
        cat.conn.execute_batch("COMMIT").unwrap();

        let reference: Vec<(i64, String)> = {
            let mut stmt = cat
                .conn
                .prepare(
                    "SELECT id, text FROM messages WHERE conversation_id = ?1 ORDER BY create_time ASC, sort_seq ASC, id ASC",
                )
                .unwrap();
            stmt.query_map(rusqlite::params![conv], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
        };
        assert_eq!(reference.len(), N as usize);

        // 直接用不整除批大小 37 遍历 keyset 游标方法：合并结果必须与一次性全量升序参考完全一致。
        for batch_limit in [37usize, 2000, 5123] {
            let mut collected: Vec<(i64, String)> = Vec::new();
            let mut cursor: Option<(i64, i64, i64)> = None;
            loop {
                let batch = cat
                    .query_conversation_after(conv, cursor, batch_limit)
                    .unwrap();
                if batch.is_empty() {
                    break;
                }
                let last = batch.last().unwrap();
                cursor = Some((last.create_time, last.sort_seq, last.id));
                collected.extend(batch.into_iter().map(|m| (m.id, m.text)));
            }
            assert_eq!(
                collected.len(),
                N as usize,
                "batch_limit={batch_limit} 条数不一致"
            );
            assert_eq!(collected, reference, "batch_limit={batch_limit} 序列不一致");
        }

        // 默认页大小（2000）完整 export_site：5123 条应切成 3 页且无空尾页，跨页顺序与参考完全一致。
        let out = tmp.join("site-default");
        let report = export_site(&cat, &out, &SiteOptions::default()).unwrap();
        assert_eq!(report.conversations, 1);
        assert_eq!(report.pages, 3, "5123 条按默认页 2000 应分 3 页");
        assert_eq!(report.messages, N as usize);
        assert!(out.join(format!("chat-{conv}.html")).is_file());
        assert!(out.join(format!("chat-{conv}-p2.html")).is_file());
        assert!(out.join(format!("chat-{conv}-p3.html")).is_file());
        assert!(!out.join(format!("chat-{conv}-p4.html")).exists());

        let mut exported: Vec<ExportRecord> = Vec::new();
        for name in [
            format!("chat-{conv}.html"),
            format!("chat-{conv}-p2.html"),
            format!("chat-{conv}-p3.html"),
        ] {
            let bundle = wxlink_formats::read_html_bundle(&out.join(name)).unwrap();
            exported.extend(bundle.messages);
        }
        assert_eq!(exported.len(), N as usize);
        let exported_texts: Vec<&str> = exported.iter().map(|r| r.text.as_str()).collect();
        let reference_texts: Vec<&str> = reference.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(exported_texts, reference_texts);

        let mixed_record = exported
            .iter()
            .find(|r| r.text == "uniq_text_00000")
            .unwrap();
        assert_eq!(
            mixed_record.detail.get("file_name").map(String::as_str),
            Some("报告.pdf")
        );
        assert_eq!(
            mixed_record.detail.get("size").map(String::as_str),
            Some("123")
        );
        assert_eq!(
            mixed_record.detail.get("pinned").map(String::as_str),
            Some("true")
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
