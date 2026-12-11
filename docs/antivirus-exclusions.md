# 杀毒软件排除项与磁盘扫描优化研究

> 研究对象：Windows 下杀毒软件（Microsoft Defender 及第三方）对 Rust `target` 目录的扫描，如何影响扫描/清理性能，以及 rutarget 应如何处理。
>
> 结论先行：**给构建产物目录加“排除项”是有效且被广泛采用的做法；但“由程序自动修改杀毒软件配置”是被恶意软件滥用的高危行为，rutarget 只在用户明确知情的前提下做“检测 + 引导”，绝不静默修改安全配置。**

---

## 1. 问题背景

在 Windows 上扫描或清理 `target` 目录时，经常出现“明明是删除/统计几个文件，却慢得离谱”的现象。常见原因有两个：

1. **实时防护逐文件扫描**：每当有进程创建、读取或删除文件，杀毒引擎都会介入检查。`target` 目录里动辄上万个 `.rlib`、`.rmeta`、`.o` 小文件，逐文件扫描会显著拖慢操作。
2. **搜索索引**：Windows Search（`SearchIndexer.exe`）会为文件建立索引，工程目录文件数量大、变动频繁时，索引服务会持续读盘。

这类问题的典型特征是：任务管理器里磁盘占用长时间接近 100%，而 `MsMpEng.exe`（Defender 反恶意软件服务）或 `SearchIndexer.exe` 排在磁盘占用前列。

---

## 2. 第一步永远是定位，而不是盲目改配置

在动任何设置之前，先用资源监视器确认“真凶”：

1. `Win + R` 输入 `resmon`，回车打开资源监视器。
2. 切到 **磁盘** 标签页。
3. 查看 **磁盘活动的进程** 列表，按读写排序。
4. 查看 **磁盘活动** 明细，能看到具体被反复读写的文件路径——如果指向 `target` 目录，基本可以确认是构建产物被扫描。

任务管理器（按磁盘列排序）也能看个大概，但资源监视器能看到“具体文件”，定位更准。

常见占用来源与对应处理：

| 进程 | 来源 | 处理方式 |
| --- | --- | --- |
| `MsMpEng.exe` | Microsoft Defender | 加排除项（见第 3 节） |
| `SearchIndexer.exe` | Windows Search 索引 | 先确认 target 在不在索引范围，再排除（见第 5 节） |
| `Everything.exe` | Everything 文件搜索索引 | 在“选项 → 排除”里加筛选器（见第 6 节） |
| 第三方杀软进程 | 火绒 / 360 / 管家等 | 在软件内加信任区（见第 4 节） |
| `SysMain` | 预加载服务 | SSD 上收益很小，可改延迟启动或禁用 |
| 云盘客户端 | OneDrive / 网盘同步 | 构建/清理期间暂停同步 |

---

## 3. Microsoft Defender：加排除项，而不是关闭防护

### 3.1 为什么不直接关实时保护

- Windows 10 1903 之后默认开启 **篡改保护（Tamper Protection）**：实时保护被人关掉后会自动恢复，通过注册表或组策略的关闭方式也会被拦截。
- 彻底关闭防护会让整个系统暴露在风险中，得不偿失。
- **排除项**只让信任目录跳过扫描，其余防护照常工作——这是性能与安全之间的正确取舍。

### 3.2 三类排除项

Defender 的排除项分三种，作用范围差别很大：

| 类型 | PowerShell 参数 | 作用 | 建议 |
| --- | --- | --- | --- |
| 路径（文件夹/文件） | `-ExclusionPath` | 该路径下的文件不再被扫描 | 推荐，范围可控 |
| 进程 | `-ExclusionProcess` | 该进程打开的文件不被扫描（进程本身不在排除范围） | 谨慎，范围易被低估 |
| 扩展名 | `-ExclusionExtension` | 任意位置该扩展名文件都被跳过 | 不推荐，全局影响面太大 |

> 官方语义提醒：`-ExclusionProcess` 排除的是“进程打开的文件”，不是进程本身；要排除程序文件请用 `-ExclusionPath`。

对构建场景，**优先用路径排除**，只针对 `target` 目录，作用范围最小、最可控。

### 3.3 图形界面操作

`Windows 安全中心 → 病毒和威胁防护 → 管理设置 → 排除项 → 添加或删除排除项`，选择“文件夹”添加工程的 `target` 目录。

### 3.4 命令行操作（管理员 PowerShell）

```powershell
# 查看当前排除项（只读，不需要管理员）
Get-MpPreference | Select-Object ExclusionPath, ExclusionProcess, ExclusionExtension

# 查看 Defender 运行状态（只读）
Get-MpComputerStatus | Select-Object RealTimeProtectionEnabled, IsTamperProtected, AMRunningMode

# 添加路径排除（需要管理员）
Add-MpPreference -ExclusionPath "E:\code\rgpui_code\rutarget\target"

# 移除路径排除（需要管理员）
Remove-MpPreference -ExclusionPath "E:\code\rgpui_code\rutarget\target"
```

`AMRunningMode` 的含义：`Normal` 为正常接管；`Passive`（被动模式）说明系统已注册第三方杀软，Defender 的实时保护已让位给第三方——这种情况下给 Defender 加排除项没有意义，应该去第三方杀软里加。

---

## 4. 第三方杀毒软件：没有统一接口

第三方杀软（火绒、360、腾讯电脑管家、卡巴斯基、ESET、Bitdefender、Avast、Norton 等）本质上都有“信任区 / 白名单 / 排除项”，但**各家没有统一的编程接口**，只能走各自的设置界面，或用各家私有的命令行/注册表方式。因此任何程序都不可能用一个 API 通吃所有杀软。

常见入口（供手动操作参考）：

| 软件 | 入口 |
| --- | --- |
| 火绒 | 设置 → 病毒防护 → 信任区 → 添加文件/目录 |
| 360 安全卫士 | 木马查杀 → 信任区（或 设置 → 白名单） |
| 腾讯电脑管家 | 病毒查杀 → 信任区 |
| 卡巴斯基 | 设置 → 安全威胁与排除 → 管理排除项 |
| ESET | 设置 → 检测引擎 → 排除 |
| Bitdefender | 保护 → 防病毒 → 设置 → 管理例外 |
| Avast / AVG | 设置 → 常规 → 排除项 |
| Norton / McAfee | 设置中搜索 Exclusions / 排除 |

另外注意：**兼容的第三方杀软注册后，Defender 会自动退出实时保护**（进入被动模式）。所以先确认当前是哪款软件在管实时防护，再去对应软件里加排除，避免“加错对象、毫无效果”。

---

## 5. Windows Search 索引：先确认，再排除

和杀软不同，索引服务只影响“搜索速度”，不涉及安全风险，改起来更自由。但**先确认 `target` 是否真的在索引范围内**——不在范围内时，加排除规则没有任何收益。

### 5.1 先看 target 在不在索引范围

- 打开索引选项：`Win + R` 输入 `control.exe srchadmin.dll` 回车；也可从 `设置 → 隐私和安全 → 搜索 Windows → 高级索引选项` 进入。
- 点 **修改**，展开磁盘目录树，看 `target` 所在的父目录是否被勾选：
  - 未勾选，或父目录压根不在列表里 → **target 根本没被索引，无需任何改动**。
  - 已勾选（常见于“增强”模式索引整块磁盘）→ 才需要下面的排除步骤。
- 看真实读盘：`resmon → 磁盘`，检查 `SearchIndexer.exe` 是否排在前列、磁盘活动明细是否指向 `target`。

> **rutarget 本机的实测结论**：索引规则里“纳入索引”的只有 `C:\Users\`、`E:\desktop\`、`E:\download\`、开始菜单等 6 条；`E:\code`（rutarget/rgpui 的项目根）不在任何规则里，`E:\desktop\` 下的项目也早已逐项目排除。索引进程读盘采样为 0 KB/s、磁盘队列为 0。**所以对本机而言，再给 target 加 Windows Search 排除项没有提升，这一步应跳过。** 之前磁盘延迟的下降来自关闭第三方杀软，与索引无关。

### 5.2 图形界面排除（推荐）

两种方式任选其一：

1. **整文件夹排除（最简单）**：`设置 → 隐私和安全 → 搜索 Windows → 从搜索中排除的文件夹 → 添加`，选中 `target` 目录。
2. **精细控制**：在索引选项里点 **修改**，展开目录树，**取消勾选** `target` 所在的文件夹，确定。

补充：同一页面的“查找我的文件”有 **经典 / 增强** 两种模式——经典只索引库、桌面、邮件，增强索引整块磁盘。若不需要全盘搜索，切回经典能一次性避开所有工程目录（切换后会触发一轮重建，短时间内搜索不全属正常）。

### 5.3 命令行临时验证 / 服务开关

```powershell
# 查看服务状态（只读）
Get-Service WSearch

# 临时停止，观察磁盘占用是否立刻下降（需管理员）
net stop WSearch

# 恢复（需管理员）
net start WSearch
```

只有确认“停掉后明显变快”才考虑长期处理；即便如此，也优先用 5.2 的排除方式，而不是永久禁用服务——后者会让全盘文件搜索整体变慢。永久禁用入口：`services.msc → Windows Search → 启动类型改为“禁用”`。

### 5.4 参考资料

- [Windows 搜索性能疑难解答（Microsoft 支持）](https://support.microsoft.com/zh-cn/help/4558579/troubleshoot-windows-search-performance)
- [在 Windows 中搜索索引（Microsoft 支持）](https://support.microsoft.com/zh-cn/Windows/experience/performance-optimization/search-indexing-in-windows)

---

## 6. Everything 索引排除

Everything（voidtools）是第三方文件搜索工具，自己维护一份 NTFS 索引，与 Windows Search、杀毒软件互不相关。目录里文件爆炸式增长时（刚构建完、`target` 下有上万个文件），Everything 的索引更新同样会带来磁盘活动——用 `resmon` 看 `Everything.exe` 是否在读盘即可判断。

### 6.1 永久排除（推荐）

`工具 → 选项 → 排除（Exclude）`，右侧有两个按钮：

- **添加文件夹...**：选具体的 `target` 目录，逐个添加。
- **添加筛选器...**：填通配符，一次排除所有匹配目录。要排除任意位置的 `target` 就填 `*\target`；只排除某个项目下的，填 `E:\code\rgpui_code\*\target`。

选中列表里的条目点 **移除** 即可撤销。改动排除列表会触发一次索引重建，目录多时可能较慢，属正常现象。

> rutarget 本机已经配置了 `*\target` 这条筛选器，Everything 侧无需再动。

### 6.2 临时排除（不改配置）

只在当前搜索里排除，不影响索引，随时可改：

```
!*\target\
```

`!` 表示“不含”，后面不要加空格。想长期生效还是用 6.1 的排除列表。

### 6.3 参考资料

- [Everything 选项 - 排除（voidtools 官方中文文档）](https://www.voidtools.com/zh-cn/support/everything/options/)

---

## 7. 安全边界：为什么程序不该“静默代劳”

这是本文最重要的部分。

**排除项是一把双刃剑，也是被公开记录的攻击技术。** 恶意软件的常见手法就是：

```powershell
Add-MpPreference -ExclusionPath "C:\Windows\Temp"
Set-MpPreference -ExclusionProcess "java.exe"
Set-MpPreference -ExclusionExtension ".sec"
```

一旦某个目录/进程/扩展名被排除，落进来的恶意文件就不会被实时扫描。安全社区将其归类为“静默绕过检测”的逃避技术。相应地，**“未签名程序调用 PowerShell 修改 Defender 排除项”这一行为组合，本身就与恶意软件特征高度重叠**，可能导致 rutarget 自己被杀软误报。

因此，如果 rutarget 内置此功能，必须遵守以下原则：

1. **绝不静默修改**：任何对安全配置的改动都必须由用户在系统提供的确认关卡（UAC 弹窗、安全中心设置页）亲自完成。
2. **只针对明确的 target 目录**：不排除程序自身、不排除宽泛路径（如整个磁盘、用户目录、临时目录）。
3. **作用范围最小化**：能用精确路径就不用进程排除，能用进程排除就不用扩展名排除。
4. **可发现、可撤销**：明确列出要排除的路径，并提供移除方式；排除项属于安全基线，用户应能随时审计（`Get-MpPreference`）。
5. **不用隐蔽手法**：不使用 `-ExecutionPolicy Bypass`、不写注册表绕过、不伪装进程、不后台常驻。
6. **承认边界**：第三方杀软无法程序化统一处理，只提供手动指引。

基于这些原则，rutarget 的定位是：**帮用户“看清楚”和“准备好”，最终改动由用户在系统界面亲自完成。**

---

## 8. 实现方案对比

| 方案 | 做法 | 优点 | 缺点 | 结论 |
| --- | --- | --- | --- | --- |
| A. 只读检测 + 引导 | 只读检测 Defender 状态与现有排除项，提供一键复制命令、打开安全中心设置页、第三方指引 | 最安全，不触碰安全配置，不会引入误报特征 | 用户需手动执行几步 | **推荐** |
| B. 半自动脚本 | 生成带确认提示的 `.ps1`，用户以管理员身份手动运行 | 比纯引导少一步 | 脚本落盘、仍需用户运行，且文件本身可能被查杀 | 备选 |
| C. 全自动提权 | 点击后程序直接弹 UAC 调用 `Add-MpPreference` | 体验最顺 | 正是恶意软件典型行为，易触发误报；第三方杀软无法覆盖；违背第 7 节原则 | 不采用 |

当前 rutarget **仅实现方案 A 的文档与引导部分**，具体的功能实现（检测、复制命令、打开设置页）后续按需要做。

---

## 9. 给 rutarget 用户的实操建议

如果扫描/清理 `target` 目录很慢，按此顺序处理：

1. 用 `resmon` 确认是不是 Defender、第三方杀软或索引在扫盘——**先定位，再动手**（第 2 节）。
2. 如果是 Defender：在安全中心把工程的 `target` 目录（或工作区根目录）加入排除项；或复制本文命令在管理员 PowerShell 执行（第 3 节）。
3. 如果装了第三方杀软（如火绒）：先确认谁在管实时防护（看 `AMRunningMode`），再去对应软件的信任区添加目录（第 4 节）。
4. 如果是 Windows Search：先在索引选项里确认 `target` 到底在不在索引范围（第 5.1 节），在范围内才排除，否则跳过，别做无效优化。
5. 如果是 Everything：在 `工具 → 选项 → 排除` 里加 `*\target` 筛选器（第 6 节）。
6. 处理完再用 rutarget 清理一次，对比速度。

> 加排除项 = 该目录不再被实时扫描。请只对可信的构建产物目录这样做，不要对整个磁盘或用户目录开白名单。

---

## 10. 参考资料

- Microsoft Learn：[配置 Microsoft Defender 防病毒排除项](https://learn.microsoft.com/zh-cn/defender-endpoint/microsoft-defender-antivirus-exclusions-configure)
- Microsoft Learn：[Defender PowerShell cmdlet（Add/Get/Remove-MpPreference）](https://learn.microsoft.com/zh-tw/powershell/module/defender/)
- Microsoft Learn：[进程打开文件排除项](https://learn.microsoft.com/en-us/defender-endpoint/configure-process-opened-file-exclusions-microsoft-defender-antivirus)
- 安全研究：[防病毒软件排除项与白名单的滥用](https://blog.itpub.net/70041412/viewspace-3049171)
- 相关文档：`docs/size-scan-benchmark.md`（扫描性能基准）
