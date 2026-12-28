# RVA 适配

> **2026-12-22 更新：`wxlink adapt` 已把半自动流程工具化。**
> 用法、分阶段验证、版本兼容矩阵见文末「第三次：适配流水线工具化」一节。
> 工具只生成 `verified = false` 的候选草稿，全局 dispatcher 指针仍必须真机实测。
>
> **2026-11-10 更新：结论已修正。**
> 微信从 4.1.15.56 跳到 4.2.0.52 后，换方法适配成功（约 40 分钟）。
> 详见文末「第二次实测」一节。
>
> 原文的"不可行"指的是**裸字节特征码**，这个结论依然成立。
> 但数据段可以完全自动化、代码段可以靠调用图半自动化，
> 所以整体从"纯手工"变成"半自动"。

---

# 第一部分：为什么裸字节特征码不能自动适配

> 结论先说：**试过了，不可行。**
> 本文记录完整的验证过程和实测数据。

---

## 背景

wxlink 依赖 Weixin.dll 里的 6 个函数地址（RVA）：

| 函数 | 作用 |
|---|---|
| `factory_a` | 创建消息对象 |
| `build_param1` | 构造发送参数 |
| `dispatch_52f0` | 派发入口 |
| `send_message` | 实际发送 |
| `create_param2` | 构造 param2 |
| `copy_param2` | 深拷贝 param2 |

微信每升级一次，这些地址都可能变。理想情况是自动扫描定位。

---

## 测试条件

手上有两个版本可以对比：

| 版本 | 大小 | SHA256 前 16 位 |
|---|---|---|
| 4.1.15.53 | 204.3 MB | `88eabf78f961e0ab` |
| 4.1.15.56 | 204.3 MB | `e0428a7b691853de` |

**只差 26,632 字节（0.013%）** —— 这是最理想的测试条件。
如果特征码在这两个版本间都不稳定，那更远的版本就更不可能。

### 段布局差异

| 段 | 4.1.15.53 | 4.1.15.56 | 差异 |
|---|---|---|---|
| `.text` | 124,872,759 | 124,895,479 | **+22,720** |
| `.rdata` | 62,393,872 | 62,397,624 | **+3,752** |
| `.data` | 9,855,432 | 9,855,464 | +32 |
| `.pdata` | 6,166,080 | 6,166,644 | +564 |
| `.reloc` | 973,512 | 973,688 | +176 |

**`.text` 和 `.rdata` 都变长了** —— 这意味着所有后续地址都偏移，
函数体里所有 RIP 相对位移字节跟着变。

---

## 尝试一：直接字节匹配（失败）

取每个函数前 24 字节做模式搜索：

| 函数 | 24 字节模式命中数 |
|---|---|
| `factory_a` | **929 处** |
| `build_param1` | **383 处** |
| `dispatch_52f0` | **695 处** |
| `send_message` | 83 处 |
| `create_param2` | **1,141 处** |
| `copy_param2` | 8 处 |

**全部不可用。** 原因是 MSVC 的函数序言高度模式化：

```asm
push rbp / push r15 / push r14 / push r12 / push rsi / push rdi / push rbx
sub  rsp, 0xNN
lea  rbp, [rsp + 0xNN]
mov  qword ptr [rbp - 8], 0xFFFFFFFFFFFFFFFE
```

这段在所有大函数里都一样。

---

## 尝试二：用「不含 RIP 相对引用的前缀」做特征码（失败）

思路：RIP 相对位移会变，那就只取**第一个 RIP 引用之前**的字节。

以 `build_param1` 为例，反汇编显示前 0x3D 字节没有 RIP 引用：

```asm
+000: push rbp
+001: push r15
...
+037: sub rax, rcx
+03A: sub rdi, rcx
+03D: je 0x1819b9d8e        <- 第一个 RIP 相对，到这里截断
```

用 61 字节特征码测试：

| 函数 | 4.1.15.56 命中 | 4.1.15.53 命中 | 结论 |
|---|---|---|---|
| `factory_a` | 1 处 | **0 处** | ❌ 版本间已变 |
| `build_param1` | 7 处 | 7 处 | ❌ 不唯一（7 个同构函数）|
| `dispatch_52f0` | 588 处 | 588 处 | ❌ 无区分度 |
| `send_message` | 1 处 | **0 处** | ❌ 版本间已变 |
| `create_param2` | 1 处 | **0 处** | ❌ 版本间已变 |
| `copy_param2` | 1 处 | **1 处（同一 RVA）** | ✅ 唯一可用 |

### 为什么 `.53` → `.56` 差 26KB 就全变了

对比 `copy_param2`（唯一没变的）能看到原因：

```text
.53: 55564883ec48488d6c244048c74500feffffff4889d64989c80f57c00f11...
.56: 55564883ec48488d6c244048c74500feffffff4889d64989c80f57c00f11...
     64/64 字节完全相同
```

`copy_param2` 是**纯逻辑函数**，只操作寄存器，不引用任何数据。

而 `send_message`、`factory_a` 这类函数体里有大量 RIP 相对引用
（引用全局变量、虚表、字符串）。`.rdata` 增长 3752 字节后，
**所有引用目标的地址都变了**，位移字节自然全变。

即使位移占的字节数很少，但特征码里只要有一个字节不匹配，搜索就失败。

---

## 尝试三：语义锚点（部分可行，但不通用）

思路：函数会引用特定数据（虚表、全局变量），用「引用位置 - 固定偏移」反推。

实测 `build_param1` 引用的锚点 RVA `0x92EA088` 只被 2 处 `lea` 引用，
且距函数起点固定 +265 字节。**看起来可行。**

但问题在于：**锚点本身的 RVA 也会变。**

```text
4.1.15.53  0x92EA088: "80FC80E904BFF831..."  <- 数据
4.1.15.56  0x92EA088: "B05D9E8101000000..."  <- vtable
```

`.rdata` 布局完全变了，无法用固定 RVA 找锚点。
而要从代码反推锚点，又回到「先得知道函数在哪」的循环依赖。

另外 `create_param2` 的锚点被 **2478 处**引用，完全没有区分度。

---

## 结论：为什么不可行

| 障碍 | 说明 |
|---|---|
| **函数序言高度相似** | 24 字节匹配命中上百到上千处 |
| **RIP 相对引用遍布函数体** | 任何数据段变化都改变位移字节 |
| **同构函数（模板实例化）** | `build_param1` 有 7 个字节完全相同的副本 |
| **数据段布局不稳定** | 锚点 RVA 本身在版本间变化 |
| **没有 RTTI** | 该 DLL 去掉了 RTTI，无法靠类名定位 |

**在只差 26KB 的两个版本之间都无法稳定匹配，跨大版本更不可能。**

---

## 实际做法：手工适配

好在这个工作量比想象中小。

### 适配步骤

```powershell
# 1) 复制 profile
Copy-Item profiles\4.1.15.56.toml profiles\<新版本>.toml

# 2) 改 meta 段（自动校验：SHA256 不对会拒绝加载）
#    weixin_version / dll_size / dll_sha256
```

### 定位每个函数的技巧

**`copy_param2`** —— 最容易，字节完全不变，直接在旧 RVA 附近搜 64 字节即可。

**`factory_a` / `send_message` / `create_param2`** —— 用 24 字节序言 + 
「4.1.15.56 里的相对顺序」定位。它们的相对位置在同一大版本内基本稳定：

```text
4.1.15.56:
  factory_a     0x709160
  create_param2 0x000F910
  copy_param2   0x005F2B0
  build_param1  0x19B9D10
  dispatch_52f0 0x19E52F0
  send_message  0x19E5F00
```

`build_param1` → `dispatch_52f0` → `send_message` 三个函数挨得很近（相距 < 0x1000），
找到任意一个就能推出其他。

**验证方法**（不用真发消息）：

```powershell
# 1. 先跑 discover，确认 DLL 能正常读
.\wxlink.exe discover

# 2. 再跑一次 SQL（验证 sqlite 相关 RVA）
.\wxlink.exe sql "contact.db" "SELECT count(*) FROM contact"

# 3. 最后才测发送（发给 filehelper）
.\wxlink.exe send filehelper "test"
```

每步失败时 `-vv` 会打印实际用的 RVA 和校验失败原因。

---

## 已实现的辅助工具：`wxlink scan`

虽然不能全自动，但把人工适配的效率提上来了。

### 用法

```powershell
wxlink scan <dll路径> <rva十六进制>
```

### 实测输出

```
$ wxlink scan "C:\Program Files\Tencent\Weixin\4.1.15.56\Weixin.dll" 19B9D10

DLL: C:\Program Files\Tencent\Weixin\4.1.15.56\Weixin.dll
ImageBase: 0x180000000
段:
  .text        RVA 0x1000      大小 124895479  文件偏移 0x400
  .rdata       RVA 0x771E000   大小 62397624   文件偏移 0x771C600
  ...

=== 查询 RVA 0x19B9D10 ===
前 32 字节: 554157415641545657534883ec50488d6c2450...

函数起点: 0x19B9D10  (距查询点 +0 字节)
函数结束: 0x19BAA53  (长度 3395)

=== 前 0x120 字节里的 RIP 相对引用 ===
  +0x109: lea -> RVA 0x92EA088
```

### 能做什么

| 功能 | 说明 |
|---|---|
| **函数边界** | 往前找 `int3` 填充，自动定位起点 |
| **函数长度** | 往后找连续 3 个 `0xCC`，算出长度 |
| **RIP 引用** | 列出函数引用的数据地址（虚表、全局变量）|
| **段布局** | 打印所有段的 RVA / 大小 / 文件偏移 |

### 实际适配流程

```powershell
# 1) 打开微信，找到当前版本
Get-Process Weixin | Select-Object Path

# 2) 猜一个 RVA（从旧版本 profile 抄，或按相对位置推）
.\.\wxlink.exe scan <dll> 19B9D10

# 3) 看输出对不对：
#    - 函数起点应该和查询点一致（或很接近）
#    - 函数长度应该在合理范围
#    - RIP 引用应该指向 rdata 段（0x77xxxxx ~ 0xBxxxxxx）

# 4) 填进 profile
#    然后验证：
.\wxlink.exe discover                    # 先验证 sqlite 相关 RVA
.\wxlink.exe sql "contact.db" "SELECT 1"  # 再验证查询
.\wxlink.exe send filehelper "test"       # 最后测发送
```

### 各函数的预期长度（4.1.15.56 实测）

拿来判断候选是否合理：

| 函数 | RVA | 长度 | 引用的数据 |
|---|---|---|---|
| `factory_a` | 0x709160 | 276 字节 | `0x9026AB8`（block_c vtable）|
| `build_param1` | 0x19B9D10 | 3395 字节 | `0x92EA088`（param1 vtable）|
| `copy_param2` | 0x5F2B0 | — | 无（纯逻辑）|

**如果扫出来的长度和这个对不上（比如差了 10 倍），就是找错地方了。**

## 未来可能的改进

### 1. 保留多个版本的 profile

`profiles/` 目录支持多版本共存（已在 4.2.0.52 上验证）。**同时修复了一个缺陷**：

原来 payload 里的 `find_profile()` 调 `set.only()`，要求目录里**有且只有一个** profile。
一旦为适配新版本加了第二个 profile 文件，老版本也会一起失效 ——
"加一个 profile 反而把整个工具链弄坏"。

现在改成按**当前已加载的 Weixin.dll 文件大小**匹配（`find_by_size`，
只 stat 不读内容，仍然不算 SHA256）。大小撞车时明确返回 None 而不是赌一个。

---

# 第二次实测：4.1.15.56 → 4.2.0.52（大版本跳跃）

上面"不可行"的结论需要修正。**换方法之后，这次大版本跳跃反而适配成功了。**

## 为什么上次失败

上次只试了**裸字节特征码**。跨版本时函数体里的 RIP 相对位移字节全变，
所以连只差 26KB 的小补丁都匹配不上。

## 这次成功的三条路线

### 路线一：数据段用「结构特征 + 指针指纹」（可完全自动化）

**`sqlite3_api_routines`** —— 一张 241 槽的 VA 指针表，指向真实的 sqlite 实现函数。

```
1. 从旧表取出 231 个非零槽位
2. 每个槽位的函数取前 32 字节，在新 .text 里找 —— 要求唯一命中
   => 111 个函数跨大版本字节完全不变
3. 拿这 111 个"新地址"回扫新 .rdata，找一张 241*8 的表，
   使指针值恰好等于 (ImageBase + 新地址)
   => 唯一候选 0x9B9F080，111/111 全中
```

**`sqlite3_vfs`** —— 结构体特征极其鲜明：

```
+0x00 iVersion    = 3
+0x04 szOsFile    = 96
+0x08 mxPathname  = 1040   (截断到 8 字节读)
+0x10 pNext       = NULL
+0x18 zName       -> "win32"
+0x20..           -> 一串 .text 函数指针
```

在 .data 里按这套特征扫，唯一命中 **0x0B9E0BE0**。

> 这条路可以脚本化，是以后最省事的部分。

### 路线二：代码段用「.pdata + capstone 规范化指纹」

`.pdata` 段给出**全部函数边界**（这次 515031 个），不用猜函数头。

规范化 = 把 RIP 相对位移归一化：

```python
for ins in md.disasm(code, base):
    if op.type == X86_OP_MEM and op.mem.base == X86_REG_RIP:
        op_str = 'M[RIP]'          # 数据引用，抹掉具体地址
    elif op.type == X86_OP_IMM and ins.group(CS_GRP_JUMP):
        op_str = 'J%+d' % (op.imm - base)   # 跳转换算成函数内偏移
```

结果：`copy_param2`、`wxmalloc` 各自**唯一命中**。

### 路线三：调用图交叉验证（本版最有效的手段）

单个函数的指纹不稳，但**一整条调用链的拓扑关系很稳**。

旧版已知：

```
dispatch_52f0  只被 prep_5060 调用     (调用方 1 个)
prep_5060      只有 10 个调用方
其中 hub 0x19E4900：
    call wxmalloc
    call build_param1
    call copy_param2  x4
    call prep_5060
```

用助记符序列在新版定位 hub → 唯一命中 **0x196D7A0**。
再读它的调用目标，**逐个对应**：

```
旧 hub 0x19E4900              新 hub 0x196D7A0
  -> 0x754BCDC  wxmalloc        -> 0x776C55C
  -> 0x19B9D10  build_param1    -> 0x1942AB0
  -> 0x5F2B0    copy_param2 x4  -> 0x38A10   x4
  -> 0x19E5060  prep_5060       -> 0x196DF00
```

**一条链上所有函数的位置一次全部确定**，而且互相印证——
这比单独匹配每个函数可靠得多。

### 路线四：模板实例区分（param1 虚表反查）

`build_param1` 有 **4 个字节完全相同**的实例（模板实例化），
每个配一套自己的 vtable：

```
0x1942AB0 + vtable 0x93E40E8  [0]=0x196EC20  [1]=0x00AC50  [2]=0x196ED70
0x1942DC0 + vtable 0x93E4268  [0]=0x196FCD0  [1]=0x00AC50  [2]=0x196FE20
0x19430D0 + vtable 0x93E43A8  [0]=0x19707D0  [1]=0x00AC50  [2]=0x1970920
0x19433E0 + vtable 0x93E4508  [0]=0x1971410  [1]=0x00AC50  [2]=0x1971560
```

旧版 `param1` 虚表布局揭示了结构：

```
[0] 0x19E5DB0  兄弟函数
[1] 0x00AF10   纯逻辑（新版唯一命中 0x00AC50）
[2] 0x19E5F00  send_message
```

只有**第一套**的 `[2]` 落在助记符精确匹配的 `send_message` 候选上
（相似度 1.000），且 `prep → dispatch` 间距 `0x290` 与旧版完全一致。
=> 选第一套。

## 本次完整 RVA 对照

| 符号 | 4.1.15.56 | 4.2.0.52 | 定位依据 |
|---|---|---|---|
| `factory_a` | 0x709160 | **0x702C50** | 特征 `mov ecx,0x7a8` + 全长 232 字节，反汇编逐条相同 |
| `wxmalloc` | 0x754BCDC | **0x776C55C** | 助记符序列唯一命中 |
| `build_param1` | 0x19B9D10 | **0x1942AB0** | hub 调用目标 + vtable 反查 |
| `prep_5060` | 0x19E5060 | **0x196DF00** | hub 调用目标 |
| `dispatch_52f0` | 0x19E52F0 | **0x196E190** | prep 唯一调用目标 |
| `send_message` | 0x19E5F00 | **0x196ED70** | param1 vtable[2] + 助记符 1.000 |
| `create_param2` | 0xF910 | **0x000F590** | dispatch 调用目标，相似度 0.963 |
| `copy_param2` | 0x5F2B0 | **0x038A10** | 规范化指纹唯一命中 |
| `api_table` | 0x9A907F0 | **0x9B9F080** | 111/111 指针指纹 |
| `sqlite3_vfs` | 0xB9DA500 | **0x0B9E0BE0** | 结构特征唯一命中 |
| `vtable.param1` | 0x92EA088 | **0x93E40E8** | 4 组模板中第 1 组 |
| `vtable.message_c` | 0x9026B48 | **0x912A468** | block_c + 0x90（偏移不变）|
| `vtable.block_c` | 0x9026AB8 | **0x912A3D8** | factory_a 内 `lea` 直接读出 |

## 耗时与结论

约 **40 分钟**（含写脚本），和上次估计的 30-60 分钟一致。

**修正后的判断：**

| 项目 | 上次结论 | 修正后 |
|---|---|---|
| 裸字节特征码 | ❌ 不可行 | ❌ 仍然不可行 |
| 数据段（sqlite 相关）| — | ✅ **可完全自动化** |
| 代码段单个函数 | ❌ 不可行 | ⚠️ 规范化指纹可缩小到个位数候选 |
| 代码段调用链 | — | ✅ **可靠，首选** |
| 整体 | ❌ 只能手工 | ⚠️ **半自动**，仍需人工判断 |

真正的瓶颈不是"找不到"，而是**判断哪个候选是对的**。
调用图 + 虚表交叉验证能解决大部分情况，但每次仍要人工确认一遍。

---

# 第三次：适配流水线工具化（`wxlink adapt`）

`work/adapt-4257/*.py` 是 4.2.1.52 → 4.2.1.57 时写的一次性脚本。2026-12-22 把其中
可复现的部分固化进 `wxlink-core` 的 `adapt` 模块和 CLI，形成一条可重复执行的流水线：

```powershell
# 1) 只读分析并生成候选草稿（默认只打印；--out 才落盘）
.\wxlink.exe adapt "C:\Program Files\Tencent\Weixin\<新版本>\Weixin.dll" `
    --from profiles\4.2.1.57.toml `
    --out profiles\<新版本>.toml

# 可选：--old-dll <旧版 Weixin.dll>（默认按 --from 的版本号去安装目录找）
#       --version <版本号>（默认从新 DLL 父目录名推断）
#       --json（输出机器可读报告）、--force（覆盖已存在的 --out）
```

## 流水线与置信度

| 阶段 | 线索 | 产物 |
|---|---|---|
| A 代码段单函数 | 在 `.pdata` 全部函数起点中依次尝试：完整函数体逐字节唯一命中 → 前 24 字节序言唯一命中 → 对齐字节相似度（≥0.80 且领先 ≥0.05） | `[rva]` 8 项，前两种为高置信，相似度为中置信 |
| B 数据段 | `sqlite3_api_routines` 槽位函数序言指纹反查 241 槽指针表；`sqlite3_vfs` 结构特征（`iVersion=3/szOsFile=96/mxPathname=1040/pNext=0/zName="win32"`） | `[sqlite]` 2 项，高置信 |
| C 虚表与模板实例 | 用已定位函数内与旧版**同偏移的 `lea` 目标**读出 `param1`/`block_c` 虚表；多模板候选按虚表 3 槽函数体相似度评分区分；`message_c = block_c + 旧版偏移`；`send_message = param1 虚表 slot[2]` | `[vtable]` 3 项；`message_c` 为中置信需 ctor 复核 |
| D 调用链 | 已定位调用者在**同偏移的 `E8` 直接调用**目标；或旧版唯一调用者反查 + 调用点相对偏移一致 | 兜底 A 阶段的多候选/未定位函数 |
| 汇总 | `global.*` 保留旧值占位并强制 `[global].verified = false`；`struct.*` 沿用旧值待复核；未定位字段写 `0` | 每个字段在草稿注释里写明置信度、方法与依据 |

工具是纯只读 PE 分析，不注入、不启动 engine、不碰微信进程。已知限制：

- 没有反汇编器：RIP 引用按 `REX + 8D/8B + RIP` 字节模式扫描、按其偏移对齐，
  函数体结构大幅变化时退化到调用链，仍不行就留给人工；
- 全局 dispatcher 指针（`[global].dispatcher_root`）跨版本必变且无法靠静态特征可靠定位，**永远人工实测**；
- 自动生成的草稿永远 `verified = false`，engine 的版本护栏对未验证 profile 会暂停发送与自动回复。

## 分阶段验证（草稿打开前必做）

```powershell
.\wxlink.exe doctor                       # 1. profile 被识别、meta 与当前 Weixin.dll 匹配
.\wxlink.exe discover                     # 2. 注入并验证 sqlite.* 两处 RVA
.\wxlink.exe sql "contact.db" "SELECT 1"  # 3. 验证 SQLite 读取链路
.\wxlink.exe read <会话> 5                 # 4. 验证消息解析（只读）
.\wxlink.exe send <wxid> "test"           # 5. 验证发送链路（危险：仅测试号/白名单）
# 6. 全部通过后把草稿 [global].verified 改为 true，再跑一次 wxlink doctor
```

任何一步失败：`-vv` 打印实际使用的 RVA 与校验失败原因；`wxlink scan <dll> <rva>`
优先按 `.pdata` 给出函数边界并列出前 0x120 字节里的 `lea/mov` RIP 引用，用来复核中置信字段。

## 版本兼容矩阵

| 微信版本 | profile | Weixin.dll 大小 | SHA256 前 12 位 | `[global].verified` | 说明 |
|---|---|---|---|---|---|
| 4.1.15.56 | `profiles/4.1.15.56.toml` | 204,305,968 | `E0428A7B6918` | ✅ true | 历史已实测版本 |
| 4.2.0.52 | `profiles/4.2.0.52.toml` | 204,168,240 | `D733489EEA0B` | ❌ false | 大版本跳适配；数据段/代码段靠指纹与调用图定位，全局指针未实测 → 只读分析可用，发送被护栏暂停 |
| 4.2.1.52 | `profiles/4.2.1.52.toml` | 211,798,576 | `B04DE283DA11` | ❌ false | 4.2.1.57 的适配模板；静态定位完成，未做真机发送实测 |
| 4.2.1.57 | `profiles/4.2.1.57.toml` | 211,900,976 | `1854C90A8A22` | ✅ true | 当前开发/真机实测版本（filehelper 发送 + 回读落库） |

自适配回归：以 4.2.1.57 profile 为模板对同一份 DLL 跑 `wxlink adapt`，13 个可自动定位
字段全部与已验证 profile 一致（1 个中置信推导 `vtable.message_c`，6 个字段按设计保留人工）；
该回归固化在 `wxlink-core` 的忽略测试 `real_dll_self_adapt_matches_verified_profile` 中。

`wxlink-mcp` 的 doc-lint 测试会校验本矩阵覆盖 `profiles/` 里的每个版本且上述
元数据（大小、SHA256 前缀、verified 状态）与 profile 文件一致。