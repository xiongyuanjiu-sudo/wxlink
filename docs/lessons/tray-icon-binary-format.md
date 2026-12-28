# 托盘图标：格式完全正确，系统就是不收

> 这是 [试错记录索引](../LESSONS.md) 里的一条。

### 当时的想法

托盘图标要程序化生成（不依赖外部 .ico 文件，否则用户只拷 exe 就丢了图标）。
于是照着 MSDN 的 ICONDIR 格式拼了一个完整的 .ico 内存映像：

```text
ICONDIR          6 字节：reserved(2) type(2)=1 count(2)=1
ICONDIRENTRY    16 字节：w h colors reserved planes bpp size offset
BITMAPINFOHEADER 40 字节
XOR 位图       32*32*4 = 4096 字节
AND 掩码        32*32/8 = 128 字节
```

然后整个缓冲区丢给 `CreateIconFromResourceEx`。

### 实际结果

返回 NULL。而 `GetLastError()` 是 **0**。

错误信息长这样：

```text
创建托盘图标失败: CreateIconFromResourceEx 失败: 操作成功完成。 (0x00000000)
```

"操作成功完成"却失败了 —— 第一次见完全摸不着头脑。

### 根因

`CreateIconFromResourceEx` 要的是**图标资源位**（ICONIMAGE），也就是从
BITMAPINFOHEADER 开始的那一段，**不是完整的 .ico 文件**。

喂整个文件时，它把开头 4 个字节（ICONDIR 的 reserved=0 + type=2 字节 1）
当成 `biSize` 读，小端拼出来是 **0x00010000 = 65536**，
不是合法头部大小，于是干净地返回 NULL —— 干净到连错误码都没设。

### 修法

跳过 ICONDIR + ICONDIRENTRY：

```rust
const ICON_IMAGE_OFFSET: usize = 6 + 16;
let image = &bytes[ICON_IMAGE_OFFSET..];
CreateIconFromResourceEx(image, true, 0x0003_0000, 32, 32, Default::default())
```

### 为什么单测抓不到

单测只能验证"字节布局符合 MSDN 文档"——而那个布局**本来就是对的**，
错的是"该交给系统哪一段"。

只有真起一次托盘才知道。所以补了一条 `#[ignore]` 的活体冒烟测试：

```rust
#[test]
#[ignore = "需要桌面会话"]
fn tray_live_smoke() {
    let t = Tray::spawn("wxlink 冒烟").expect("托盘应当能起来");
    ...
}
```

同时补了一条纯单测守着偏移量：

```rust
let image = &b[ICON_IMAGE_OFFSET..];
assert_eq!(u32::from_le_bytes([image[0..4]]), 40, "必须是 biSize");
assert_ne!(u32::from_le_bytes([b[0..4]]), 40, "整包开头不是 biSize");
```

### 教训

**"格式符合文档"和"这个 API 要这一段"是两件事。**

用 Win32/系统 API 时，先问自己：它的参数是"整个文件"还是"其中某一段"？
这类 API 的失败还特别安静（返回 NULL 不设错误码），
错误信息反而会误导你去查格式。

---
