# payload DLL 陈旧：构建系统不会帮你

> 这是 [试错记录索引](../LESSONS.md) 里的一条。

### 当时的想法

`cargo build -p wxlink-engine` 会把我改的代码编进去。

### 实际结果

payload 是**独立 crate**，不是 engine 的依赖。
`cargo build -p wxlink-engine` **不会**重新构建 payload DLL。

于是 `target/debug/wxlink_payload.dll` 一直是几小时前的旧版本，
engine 照常启动、照常注入。

症状不是「报错」，而是**运行时的诡异行为**：

```text
contact 表缺少 __rowid 列，实际列: ["id", "id", ...]
```

看起来像「数据库结构不对」，会让人往完全错误的方向查。

### 修法

`default_payload_dll()` 里比较 DLL 和 payload 源码的时间戳，
旧了就警告（打 stderr，不用开 `-v` 也能看到）。

### 教训

**多 crate 项目里，「我改了代码」不等于「产物更新了」。**
凡是跨 crate 的产物（DLL、生成的配置文件），都值得加陈旧检查。

---
