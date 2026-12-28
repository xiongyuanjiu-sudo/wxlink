//! MCP stdout 原子 JSON 行写出（实时与纯离线共用的唯一写出口）。
use serde::Serialize;
use serde_json::Value;
use std::cell::RefCell;
use std::sync::{Arc, Mutex};

/// 输出的 JSON 写入器类型（由 main 注入）。
pub type Out = Arc<Mutex<Box<dyn std::io::Write + Send>>>;

thread_local! {
    // 复用线程本地缓冲减少大响应反复分配；序列化在拿 stdout 锁之前完成，
    // 序列化失败时缓冲清空、一个字节也不写，杜绝半截 JSON 撕裂行协议。
    static EMIT_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// 直接把可序列化值序列化成一行紧凑 JSON 并一次写出（省去先转 `Value` 的深拷贝）。
pub fn emit_serializable<T: Serialize + ?Sized>(out: &Out, v: &T) {
    EMIT_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        buf.clear();
        if serde_json::to_writer(&mut *buf, v).is_err() {
            buf.clear();
            return;
        }
        buf.push(b'\n');
        let mut w = match out.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if std::io::Write::write_all(&mut *w, buf.as_slice()).is_ok() {
            let _ = std::io::Write::flush(&mut *w);
        }
        buf.clear();
    });
}

/// 往 stdout 写一条原子 JSON 行（与 `main.rs` 共用同一套互斥格式化逻辑）。
pub fn emit_json(out: &Out, v: &Value) {
    emit_serializable(out, v);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io;

    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl io::Write for SharedBuf {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn make_out() -> (Out, Arc<Mutex<Vec<u8>>>) {
        let writer = SharedBuf::default();
        let captured = writer.0.clone();
        let out: Out = Arc::new(Mutex::new(Box::new(writer)));
        (out, captured)
    }

    #[test]
    fn emit_serializable_and_emit_json_write_atomic_lines() {
        let (out, captured) = make_out();
        emit_serializable(&out, &json!({"a": 1, "b": 2}));
        emit_json(&out, &json!({"ok": true}));

        let bytes = captured.lock().unwrap().clone();
        let text = String::from_utf8(bytes).unwrap();
        let expected = format!("{}\n{}\n", r#"{"a":1,"b":2}"#, r#"{"ok":true}"#);
        assert_eq!(text, expected);
    }

    #[test]
    fn failed_serialization_emits_zero_bytes() {
        struct FailingValue;

        impl serde::Serialize for FailingValue {
            fn serialize<S: serde::Serializer>(&self, _s: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("模拟序列化失败"))
            }
        }

        let (out, captured) = make_out();
        // 元组首元素会先写进缓冲，第二元素失败时整段缓冲必须丢弃、不落半个字节。
        emit_serializable(&out, &(42_u8, FailingValue));
        emit_serializable(&out, &json!({"after": "ok"}));

        let bytes = captured.lock().unwrap().clone();
        let text = String::from_utf8(bytes).unwrap();
        assert_eq!(text, format!("{}\n", r#"{"after":"ok"}"#));
    }
}
