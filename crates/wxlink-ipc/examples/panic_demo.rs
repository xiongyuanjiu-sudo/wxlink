//! 崩溃留痕的**真 abort 模式**自检。
//!
//! # 为什么需要这个 example
//!
//! `cargo test` 和 `cargo test --release` 跑的都是 **panic = unwind**：
//! cargo 对测试目标强制用 unwind（这是 fixed 行为，不是配置问题）。
//! 所以测试里永远验不到 release 真实使用的 `panic = "abort"` 路径。
//!
//! 而线上跑的是 release —— abort 就是 2026-11-12 那次事故的形态
//! （`0xc0000409`）。**这个模式不验证，等于没验证。**
//!
//! # 怎么用
//!
//! ```powershell
//! # 必须带 --release，否则不是 abort 模式
//! cmd /c "build.bat run --release -p wxlink-ipc --example panic_demo"
//! ```
//!
//! 预期输出（进程会崩，退出码 0xC0000409 = -1073740791）：
//!
//! ```text
//! 装了 hook，准备崩...
//! === itest-abort 崩溃现场 ===
//! 位置: examples/panic_demo.rs:NN:5
//! 消息: 这是 abort 模式下的验证崩溃
//! 调用栈: ...
//! ```
//!
//! 然后检查 `%TEMP%\wxlink-crash-itest-abort-<pid>.txt` 在不在。

fn main() {
    wxlink_ipc::crash::install_panic_hook("itest-abort");
    println!("装了 hook，准备崩...");
    println!("预期：写出崩溃报告，然后以 0xC0000409 退出");
    panic!("这是 abort 模式下的验证崩溃");
}
