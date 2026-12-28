//! 报告只接收检查结果，不启动服务或探测进程。
use serde::Serialize;
use serde_json::{json, Value};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub id: &'static str,
    pub level: Level,
    pub title: &'static str,
    pub detail: String,
    pub hint: Option<String>,
}

#[derive(Debug, Default, Clone)]
pub struct Report {
    pub checks: Vec<Check>,
}

impl Report {
    pub fn add(
        &mut self,
        id: &'static str,
        level: Level,
        title: &'static str,
        detail: impl Into<String>,
        hint: Option<String>,
    ) {
        self.checks.push(Check {
            id,
            level,
            title,
            detail: detail.into(),
            hint,
        });
    }
    pub fn ok(&mut self, id: &'static str, title: &'static str, detail: impl Into<String>) {
        self.add(id, Level::Ok, title, detail, None);
    }
    pub fn warn(
        &mut self,
        id: &'static str,
        title: &'static str,
        detail: impl Into<String>,
        hint: impl Into<String>,
    ) {
        self.add(id, Level::Warn, title, detail, Some(hint.into()));
    }
    pub fn fail(
        &mut self,
        id: &'static str,
        title: &'static str,
        detail: impl Into<String>,
        hint: impl Into<String>,
    ) {
        self.add(id, Level::Fail, title, detail, Some(hint.into()));
    }
    pub fn optional_file(&mut self, id: &'static str, title: &'static str, path: &Path) {
        let detail = path.display().to_string();
        match std::fs::metadata(path) {
            Ok(meta) if !meta.is_file() => self.fail(
                id,
                title,
                detail,
                "此处需要普通文件，请先移走同名目录或更换运行目录",
            ),
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => self.fail(
                id,
                title,
                detail,
                format!("无法检查路径：{e}，请核对父目录和访问权限"),
            ),
            Err(_) if path.parent().is_some_and(|p| p.is_file()) => {
                self.fail(id, title, detail, "父目录被文件占用，请更换路径")
            }
            _ => self.ok(id, title, detail),
        }
    }
    fn count(&self, level: Level) -> usize {
        self.checks.iter().filter(|c| c.level == level).count()
    }
    pub fn exit_code(&self) -> i32 {
        i32::from(self.count(Level::Fail) > 0)
    }
    pub fn render_text(&self) -> String {
        let mut out =
            String::from("wxlink doctor —— 只读体检（不注入、不改配置、不碰微信内存）\n\n");
        let width = self
            .checks
            .iter()
            .map(|c| c.title.chars().count())
            .max()
            .unwrap_or(0);
        for c in &self.checks {
            let tag = match c.level {
                Level::Ok => "[OK]  ",
                Level::Warn => "[WARN]",
                Level::Fail => "[FAIL]",
            };
            out.push_str(&format!("{tag} {:width$}  {}\n", c.title, c.detail));
            if let Some(h) = &c.hint {
                out.push_str(&format!("       提示: {h}\n"));
            }
        }
        out.push_str(&format!(
            "\n结论: {} 项失败 / {} 项警告 / {} 项通过\n",
            self.count(Level::Fail),
            self.count(Level::Warn),
            self.count(Level::Ok)
        ));
        out.push_str(if self.exit_code() == 0 {
            "体检通过。\n"
        } else {
            "存在必须处理的问题，见上面的 [FAIL] 项。\n"
        });
        out
    }
    pub fn to_json(&self) -> Value {
        json!({"ok":self.exit_code()==0,"summary":{"ok":self.count(Level::Ok),"warn":self.count(Level::Warn),"fail":self.count(Level::Fail)},"checks":self.checks})
    }
}

#[test]
fn report_preserves_cli_contract() {
    let mut r = Report::default();
    r.ok("paths.config", "配置", "ok");
    r.warn("optional", "可选", "缺失", "可稍后创建");
    assert_eq!(r.exit_code(), 0);
    r.fail("required", "必需", "缺失", "请指定配置");
    assert_eq!(r.exit_code(), 1);
    let report = r.to_json();
    assert_eq!(report["summary"], json!({"ok":1,"warn":1,"fail":1}));
    assert_eq!(report["checks"][2]["level"], "fail");
    assert_eq!(report["checks"][0]["hint"], Value::Null);
    assert!(r
        .render_text()
        .contains("[FAIL] 必需  缺失\n       提示: 请指定配置"));
}
