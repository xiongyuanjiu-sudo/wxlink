# 截图验证：抓的是滞后缓冲

> 这是 [试错记录索引](../LESSONS.md) 里的一条。

### 当时的想法

项目用 `eframe` 的 `__screenshot` 特性做界面验证
（`EFRAME_SCREENSHOT_TO=xxx.png`，渲染第 2 帧后存图并退出）。
这是唯一能自证"界面画对了、中文没变方块"的手段。

给配置窗口写完后，跑截图 —— **窗口完全没出现**。
主界面四个区域都正常，只有那个新加的浮层不见了。

### 排查过程

加了一堆调试，逐步排除：

| 怀疑 | 怎么验 | 结果 |
|---|---|---|
| 状态没打开？ | 打印 `state.config.open` | true |
| show 没被调用？ | 在函数入口打印 | 被调用了两次 |
| Window 建失败了？ | 打印返回的 rect | rect 正常（760x617） |
| 淡入动画没走完？ | 关掉 fade_in/fade_out | 还是看不见 |
| 整个浮层不显示？ | 用 Area 画红块 | 红块也不见 |
| 连 root ui 上画的都不显示？ | 直接在 ui 上画绿块 | 绿块也不见 |

最后一步：在 Foreground 图层画一个巨大的红块，上面写当前 pass 号。

截图出来是 **PASS = 0**。

### 根因

`eframe` 的截图逻辑在 `cumulative_pass_nr() == 2` 时触发，
但那时候读的是**上一帧已经 swap 出去的缓冲**，不是当前这一帧。

主界面的四个 Panel 从第 0 帧就存在，所以第 0 帧的缓冲里就有它们。
而配置窗口是**后来才出现的浮层**，第 0 帧的缓冲里当然没有 ——
截图抓的正是那一帧。

所以不是"窗口没画出来"，是"截图抓早了"。

### 修法

截图工具能力有限，改不了它抓哪一帧。改用**真实桌面抓屏**：

```powershell
$p = Start-Process -FilePath 'target\release\wxlink-gui.exe' -PassThru
Start-Sleep -Seconds 4
Add-Type -AssemblyName System.Windows.Forms,System.Drawing
$b = [System.Windows.Forms.SystemInformation]::VirtualScreen
$bmp = New-Object System.Drawing.Bitmap $b.Width, $b.Height
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($b.Left, $b.Top, 0, 0, $bmp.Size)
$bmp.Save('shots\real.png', [System.Drawing.Imaging.ImageFormat]::Png)
Stop-Process -Id $p.Id -Force
```

这样抓到的是窗口真实显示的样子，浮层、托盘图标、系统字体全都在里面。

### 教训

**"截图里没有"不等于"界面上没有"。**

验证工具本身也有语义边界。一个只在第 2 帧抓屏的工具，
对"后来才出现的元素"天然是瞎的。

花了大概 20 分钟在调假 bug（关动画、改位置、加调试），
如果一开始就先用最简单的"Foreground 图层画个大红块写 pass 号"，
5 分钟就能定位。


---
