# 托盘图标看得见，但点不动

## 现象

托盘图标好好显示在任务栏右下角，鼠标悬停能看到「wxlink — 微信连接器」提示。

但是：

- 左键点 → 没反应（本该显示主窗口）
- 右键点 → **不弹菜单**
- 菜单里的「显示主窗口」「退出」自然也就点不到

整个程序只能靠任务管理器结束。

## 根因

窗口过程从来没有把上下文指针挂到窗口上。

`CreateWindowExW` 的最后一个参数 `lpCreateParams` 把 `ctx_ptr` 传进来了：

```rust
let ctx = Box::new(WndCtx { ev_tx, cmd_rx, bot_running, bot_live });
let ctx_ptr = Box::into_raw(ctx);

CreateWindowExW(
    ...,
    Some(ctx_ptr as *const core::ffi::c_void),   // ← 放在这里了
);
```

但 `wnd_proc` 里**没有任何代码把它取出来**。没有 `WM_NCCREATE` 分支，
也从来没调用过 `SetWindowLongPtrW`。

于是每一帧消息进来执行的都是：

```rust
let ptr = unsafe { get_ctx(hwnd) };     // GetWindowLongPtrW(hwnd, GWLP_USERDATA)
if ptr == 0 {
    return DefWindowProcW(hwnd, msg, wparam, lparam);   // ← 永远是这条路
}
```

**`GWLP_USERDATA` 永远是 0**，所以每个消息（左键、右键、菜单命令）
都被当成「没有上下文」直接丢给 `DefWindowProcW`。

实测确认：

```text
托盘窗口句柄: 25954378
GWLP_USERDATA = 0
```

## 为什么这个 bug 活了这么久

**1. 图标是正常的**

`Shell_NotifyIconW` 那一路完全独立，图标创建、提示文字、
鼠标悬停全都正常工作。视觉上一切正常。

**2. 没有报错**

`GetWindowLongPtrW` 返回 0 是完全合法的值 —— 它不报错，
因为「窗口没有用户数据」本来就是正常状态。

**3. `DefWindowProcW` 默默吃掉所有消息**

系统默认处理函数对不认识的鼠标消息就是什么都不做。
没有日志、没有异常、没有弹窗。

**4. 测试只验证了「图标建出来了」**

当时的 `tray_live_smoke` 做的是：

```rust
let t = Tray::spawn("wxlink 冒烟").expect("托盘应当能起来");
assert!(t.try_recv().is_none());   // "没有事件是正常的：没点图标"
t.shutdown();
```

它验证了托盘能起来、能正常关闭 —— **恰恰没验证点击**。
而那行注释「没点图标」正好把这个盲区合理化了。

## 修法

在 `WM_NCCREATE` 里把指针挂上去。这是 Win32 的惯例：
窗口创建过程中会收到 `WM_NCCREATE`，`lparam` 指向 `CREATESTRUCTW`，
其中 `lpCreateParams` 就是 `CreateWindowExW` 传的那个值。

```rust
if msg == WM_NCCREATE {
    let ptr = unsafe { (*(lparam.0 as *const CREATESTRUCTW)).lpCreateParams as isize };
    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr) };
    return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
}
```

同时在 `WM_NCDESTROY` 里清 0，避免窗口销毁后还有消息读到悬垂指针。

## 顺手发现的第二个问题

`ctx_ptr` 用 `Box::into_raw` 泄漏，只在失败路径和线程退出时 `from_raw` 回收。
现在补了说明：**必须先 `DestroyWindow` 再 `drop(Box::from_raw())`** ——
因为 `DestroyWindow` 会同步派发 `WM_DESTROY` / `WM_NCDESTROY` 给窗口过程，
顺序反了就是 use-after-free。

## 教训

**1. 「能看见」和「能用」是两件事，测试必须分开验。**

托盘这个功能的可见部分（图标、提示）和可用部分（点击、菜单）
走的是两条完全独立的代码路径。只测其中一条，另一条坏多久都不知道。

**2. `#[ignore]` 的测试要能真的挡住问题。**

`tray_live_smoke` 是那条 `#[ignore]` 的测试，它跑了也没用 ——
因为它检查的项目（托盘能否创建）本来就没坏。
现在补了 `tray_ctx_ptr_is_installed`，直接断言 `GWLP_USERDATA != 0`。

**3. Win32 里「传了参数」不等于「参数被收到了」。**

`lpCreateParams` 是 `CreateWindowExW` 的入参，但它**不会自动**
变成窗口的用户数据 —— 必须自己在 `WM_NCCREATE` 里取出来存。
这个 `CreateWindowExW` 的文档里写了，但很容易跳过。

**4. 0 是一个"合法"的错误值。**

`GWLP_USERDATA` 为 0 时没有任何 API 会抱怨。
凡是「取指针，0 表示失败」的地方，都必须显式判 0 并报错，
而不是默默 `DefWindowProcW`。