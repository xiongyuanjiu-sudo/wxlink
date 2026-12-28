# 配置路径：假设了工作目录

> 这是 [试错记录索引](../LESSONS.md) 里的一条。

### 当时的想法

`bot-config.toml` 就在项目根，`default_path()` 从 exe 同目录找，
找不到就用相对路径 `bot-config.toml`。

### 实际结果

在 `target/release/` 里跑 `wxlink-engine.exe`，报：

```text
读配置失败 bot-config.toml: 系统找不到指定的文件。 (os error 2)
```

用户看到这个会以为配置坏了，实际是**路径解析**问题 --
而且从错误信息里看不出它到底在哪个目录找的。

### 修法

逐级往上找（exe 同目录 -> 上 1~3 层 -> 当前目录），每步都验文件真的存在。

### 教训

开发时 `cargo run` 和直接跑 `target/` 里的 exe 是常态。
**凡是按「exe 同目录」找文件的逻辑，都要考虑往上找一层。**

---
