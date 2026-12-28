//! 不依赖业务库的文本与文件名处理。

/// 把任意显示名变成可作单个路径组件的安全文件名。
///
/// 导出附件和离线媒体物化都要生成文件名；规则必须一致，否则同一附件在两处会
/// 得到不同名字。只保留 ASCII 字母数字、点、横线、下划线和非控制 Unicode 字符，
/// 其余替换为下划线，最长 120 个字符；空结果用 `file`，不会返回空路径组件。
pub fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric()
                || matches!(c, '.' | '-' | '_')
                || (!c.is_ascii() && !c.is_control())
            {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "file".to_string()
    } else {
        cleaned.chars().take(120).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::sanitize_filename;

    #[test]
    fn sanitize_filename_keeps_safe_unicode_and_has_nonempty_fallback() {
        assert_eq!(sanitize_filename("预算_v1-final.pdf"), "预算_v1-final.pdf");
        assert_eq!(sanitize_filename("a/b:c*?"), "a_b_c__");
        assert_eq!(sanitize_filename(""), "file");
        assert_eq!(sanitize_filename(&"x".repeat(200)).chars().count(), 120);
        assert_eq!(sanitize_filename("line\nbreak"), "line_break");
    }
}
