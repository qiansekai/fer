# fer — File Express Retriever

> **fer** = **F**ile **E**xpress **R**etriever（文件极速检索器）。
> Everything 级「秒定位全局文件」搜索引擎，纯 Rust。
> 索引走 **原始 $MFT 扫描**（与 Everything 同款内核路径），搜索走 **FERIDX01 dump 内存引擎**
> （mmap 零拷贝，毫秒级），支持硬链接别名、文件大小/时间/属性过滤，CLI + HTTP API + 桌面 GUI
> 三通道，agent 友好。`fer serve` 自 2026-11-09 起只提供 HTTP API（Web UI 已摘除，图形入口是 `fer-gui`）。

## 特性

- **完整 MFT 解析**：直读 NTFS `$MFT`（runlist + USA fixup + `$FILE_NAME` 全属性），
  一次拿到：**全部硬链接别名**（`System32\ntdll.dll` → WinSxS 本体也能搜到）、
  真实大小、修改/创建时间、hidden/system/readonly/reparse 标志；
  **$MFT::$BITMAP 跳读**（已删除记录区段不读不解析，40-55% I/O 削减）+
  **分片并行解析**（scoped 线程池 + 按序提交，构建 12.3s → 7.9s）；
  **降级必须显式**：auto/mft/usn 非提权直接拒绝（`--method walk` 才是显式降级选项）
- **低内存**：紧凑数组 + 流式 DFS 构建，全盘 400 万条峰值内存 ~170 MB
- **毫秒级搜索**：全查询走内存引擎——子串（memchr SIMD 扫描）、`*.rs` 后缀（反向列二分）、
  通配符、大小写不敏感、CJK；锚定结尾的 glob（`a?c`、`*a.c`）走反向名二分 + 完整模式验证，
  弱字面量模式不再付全 arena 扫描税
- **大集合组合器（2026-09-03）**：多 term 求值并行 + 按势升序相交 + galloping
  intersect（大小比 >= 8x 时指数跳跃二分）；高势结果（`dm:`/`size:`/`!flag:`）用
  512KB 级 bitset 表示——`dm:thisweek` 47ms→11ms、`!hidden:true` 63ms→5ms
  （665 万条目实测，旧数字为 416 万条目时代）
- **serve 常驻加速**：CLI `fer search` 自动探测默认端口上的 `fer serve` 并转发
  （无 serve 时静默回退本地加载）；serve 带 TTL 查询缓存（重复查询 0ms）、
  启动后台预热线程（首查不付 mmap 缺页税）与 **dump 热重载**——`fer monitor` /
  `fer index` 重写 dump 后 2 秒内自动换引擎，常驻进程无需重启
- **过滤查询语言**：`ext: size: dm: dc: type: hidden: parent: path: name:` + 取反（`!`）
- **实时监控**：`fer monitor` 轮询 USN 日志增量更新（删除按 FRN 直删；内容写大、属性变更
  `attrib +h`、`SetFileTime` touch 都在一个轮询周期内刷新元数据）；变更经推送 overlay
  **实测 1-5 秒**出现在 CLI 与 GUI；停机重启自动从 pending 快照续跑，不必手工 `fer index`
- **HTTP API + 桌面 GUI** + **CLI --json**（稳定 JSON 输出，面向 agent）；
  GUI 是独立 exe（`--features gui`），数据面走 `fer serve`，**没有 Web UI**
- **谁占着这个路径（`fer lock`）**：打开句柄 + 进程工作目录 + 加载中的映像/模块 + 端口，
  四类一次查完（`handle.exe` 只给第一类，对 cwd 与 image 都是假阴性）；不依赖索引
- **monitor 元数据成本可调**：`--stat-policy full|fast|off`（默认 fast，每事件一次
  `GetFileAttributesExW`）+ `--exclude-dir` 构建产物目录排除；目录改名/移动连带迁移子树
- **Everything 架构**：`fer index` 一次性把全盘扫进内存引擎并写成
  **FERIDX01 dump**（~1.2GB）；查询全靠内存的排序数组 + **整 arena 单遍 SIMD 扫描**
  （子串/正则走 memchr 大缓冲扫 + `name_offs`/`path_offs` 游标映射）+
  **trigram 倒排段**（≥3 字节子串 O(posting) 候选），dump 用
  **mmap 零拷贝加载**（serve 启动 ~135ms，CLI 全查询 17-336ms）
- **USN 实时监控**（需管理员）：monitor 常驻内存增量追平 + 防抖写回 dump，
  崩溃后从 USN 日志回放，无需重建
- 测试闭环：单元 + 端到端 + 真实卷（`#[ignore]`）

## 构建

仅支持 Windows（依赖 NTFS `$MFT` / USN 原生 API）。

```bash
cargo build --release               # 产物 target-gnu/release/fer.exe（独立 exe，无运行时依赖）
cargo build --profile min-size      # 精简编译（opt-level="z"）

# 桌面 GUI（可选）：需要 windres 在 PATH（本机在 DevEnv\mingw64\bin，可用 WINDRES 覆盖）
cargo build --release --features gui --bin fer-gui
# 产物 target-gnu/release/fer-gui.exe
```

没有 MSVC 链接器时可走 GNU 工具链：

```bash
rustup target add x86_64-pc-windows-gnu
rustup run stable-x86_64-pc-windows-gnu cargo build --release
```

## CLI 使用

```bash
fer volumes                          # 列出固定 NTFS 卷（--json 输出 JSON）
fer index                            # 全盘建索引（auto = 纯 MFT；非提权时弹 UAC 自动请求提权）
fer index --volumes D --method mft   # 指定卷 / 强制 MFT 路径
fer index --method walk              # 显式降级（无硬链接/大小/时间，仅应急）
fer search "AGENTS.md"               # 秒搜（子串）
fer search "*.rs"                    # 通配符
fer search "ext:mp4 size:>1gb dm:thisweek"   # 过滤查询语言
fer search "foo" --limit 50 --count-only     # 只看命中数
fer search "size:>1gb" --sort size --desc --limit 10   # 服务端排序：全库最大的 10 个文件
fer search "ext:log dm:today" --sort mtime --desc      # 最新的日志排在最前
fer serve --addr 127.0.0.1:19876   # HTTP API（默认端口；无 Web UI，图形入口用 fer-gui）
fer upgrade                          # 格式迁移：老 dump 就地重建 trigram 段并写为最新版（免管理员）
fer monitor --volume D               # USN 实时增量（需管理员）
fer monitor --volume D,H             # 多卷监视（逗号列表或重复传参；每卷独立 journal）
fer flush                            # 让常驻 monitor 立刻把内存索引落盘（不等 --flush-secs）
fer rebuild                          # 让常驻 monitor 立刻重扫本卷 $MFT 并重写 dump（~5-20s）
fer monitor --volume D --stat-policy fast   # 每事件元数据策略：full 精确最费 / fast 一次 GetFileAttributesExW（默认）/ off 完全不 stat
fer monitor --volume D --exclude-dir tmp,out # 追加不索引的目录名（默认已含 target,node_modules,.gradle,build,dist,obj,.git,__pycache__）
fer monitor --volume D --no-exclude          # 取消默认排除，全量索引（构建产物也进索引）
fer stats                            # 索引统计
fer dupes --min-size 1kb --limit 50  # 找重复文件（同大小分组 + 内容哈希 + 字节校验）
fer dupes --name adb.exe             # 只看文件名含 adb.exe 的重复组
fer du "D:\proj" --top 20            # 磁盘占用聚合（WizTree 式 du，见下节）
fer du "D:\" --depth 1 --top 10 --json  # 整卷顶层占用，JSON 输出
fer lock "D:\proj"                   # 谁占着这个路径（句柄 + 工作目录，两类一起查）
fer lock "D:\proj" --probe           # 额外请求 DELETE 权限（改名/删除真正需要的），报 Win32 错误码
fer lock "D:\proj" --cwd-only        # 只查 handle 的盲点：进程工作目录
fer lock --port 8899                 # 端口占用
fer --db <path> <cmd>                # 自定义索引库（默认 %LOCALAPPDATA%\file-engine-rust\index.db）
```

## 查询语言（CLI 与 HTTP 共用）

空白分隔的 term，全部大小写不敏感；`!term` 取反。示例：
`ext:rs,png size:>1mb dm:thisweek parent:D:\proj !hidden:true`

| 语法 | 含义 |
|------|------|
| `foo` | 文件名子串（basename contains） |
| `*.rs` `main*` `a?c*` | 通配符（`*` 任意串、`?` 单字符；`*.rs` 为精确后缀） |
| `D:\proj\src`（含分隔符的裸词） | 全路径子串 |
| `name:foo` | 显式文件名匹配（同裸词） |
| `regex:^foo.*bar$` | 正则匹配文件名（大小写不敏感，全名扫描档耗时） |
| `ext:rs,png` | 扩展名（逗号列表，不带点） |
| `size:>1mb` `size:<10kb` `size:1kb-5mb` `size:1024` | 大小（kb=1024, mb=1024², gb=1024³；`>` `<` 区间；裸值为精确字节） |
| `dm:today` `dm:yesterday` `dm:thisweek` `dm:thismonth` | 修改时间（近 7 天/30 天） |
| `dm:2026-01-01` `dm:>2026-01-01` `dm:2026-01-01..2026-01-31` | 修改时间绝对日期（本地时区，含当日） |
| `dc:...` | 创建时间（同上语法） |
| `type:file` / `type:dir` | 只文件 / 只目录 |
| `hidden:` `system:` `readonly:` `reparse:` | 属性过滤（后接 true/false/1/0） |
| `parent:D:\proj` | 该目录**子树**（前缀匹配） |
| `path:D:\proj\src` | 全路径前缀 |
| `skip:.git,node_modules` | 排除路径中含该**完整组件**的条目（`skip:.git` 不匹配 `a.gitb`）；恒为排除，带不带 `!` 都一样 |
| `!term` | 取反（与其它 term 为 AND 关系） |

> 注意：`parent:`/`path:` 是**朴素前缀**——`parent:D:\proj` 也会匹配 `D:\proj2`。
> 需要组件边界语义（`d:\proj` 绝不匹配 `d:\proj2`）请用 `fer du`，其底层
> `subtree_ids` 是边界感知的。

## fer lock — 谁占着这个路径（句柄 + 工作目录）

`handle.exe` 只答一半：它能列出句柄，但**看不见进程的工作目录** —— 而「子目录都能改名、
父目录改不了」最常见的原因正是某个 GUI（照片 / 画图 / 编辑器 / shell）以该目录为 cwd 启动。
2026-11-11 的实战就是这形态：`Photos.exe` 与 `mspaint.exe` 的 cwd 挡在目录里，
`handle -a` 报 "No matching handles found"。`fer lock` 一次给两半：

```bash
fer lock "D:\proj"               # 句柄 + cwd，默认两类都查
fer lock "D:\proj" --cwd-only    # 只查 handle 的盲点
fer lock "D:\proj" --modules     # 连加载着的 dll 也查（默认只查 exe 映像，快 10 倍）
fer lock "D:\proj" --probe       # 额外请求 DELETE 权限（改名/删除真正需要的），报 Win32 错误码
fer lock --port 8899             # 端口占用（TCP 监听表）
fer lock "D:\proj" --json        # 稳定结构，给 agent 用
```

实现在 `src/locks.rs`，三处刻意的取舍：

- **`NtQueryObject` 一律不用**：它对同步对象（管道）的句柄名查询会死挂，业界标准做法是
  配看门狗线程。这里只关心文件 —— `GetFinalPathNameByHandleW` 直接给路径，安全。
- **File 类型索引是运行时测出来的，不写死**：各 Windows 版本的 ObjectTypeIndex 不同，
  写错会让整次扫描变成「谁也没占用」—— 恰好是这功能要防的假阴性。测法 = 打开自身 exe，
  在同一个句柄表快照里找到那个句柄的类型索引（本机实测 37）。
- **cwd 只能锁它自己或其下方**：Windows 允许改名 cwd 的子项，所以 cwd 在目标**之上**不算
  占用（按「两边互为前缀」判断会给出一堆假阳性）。

**第三个盲点：加载的映像**。运行中的 `.exe` / `.dll` 锁住自己的文件，但**不持有句柄** ——
内核持有 Section，文件句柄在加载时就关闭了。所以 handle 类工具对「程序还在跑、exe 删不掉」
同样报假阴性。对文件目标，`fer lock` 先比一次**进程映像路径**（每进程一次调用，覆盖绝大多数
场景），命中标 `kind: image`；再加 `--modules` 才逐进程枚举完整模块表
（`EnumProcessModules` + `GetModuleFileNameExW`），把加载着的 dll 也找出来，标
`kind: module`。实测：查在役 `fer.exe` 得到 `pid … fer.exe image (this process)`，
而同一份文件用句柄扫描是 0 命中。`--modules` 的代价是每进程几十个模块、全系统多花约 1.4 s，
默认不付。

查询过程本身也是 `fer.exe`，所以结果里通常会有自己，标 `(this process)`。

两个超出 handle 的信息：

- **硬链接别名**：`BY_HANDLE_FILE_INFORMATION.nFileIndex` 与 fer 索引的 `frn` 同一
  口径（`FRN_MASK`）。用户报 `h1.txt`、实际是有人经 `h2.txt` 别名打开 ——
  路径不同但记录号相同，报告标 `hard_link_alias`。
- **access mask 分级**：`hard` = 掩码含 `DELETE` / 写类权限，`soft` = 只读
  打开。真正的阻塞判据是「打开时没带 `FILE_SHARE_DELETE`」，而句柄表不报共享模式，
  所以 `hard` 是提示不是结论 —— 要结论用 `--probe`。

`--probe` **默认关**：它只是以 `DELETE` 权限打开目标再立即关闭，不删不改，但确实是
一次真实打开，所以让调用方显式选择。`would_succeed` = 没人挡；`sharing_violation` =
有句柄没带共享删除（就是被挡）；`access_denied` = ACL 或只读属性。

非管理员仍可用，只是看得到自己权限内的进程，其余计入 `processes_unreadable`。

## fer du — 磁盘占用聚合（WizTree 式）

零磁盘 IO：直接从 dump 聚合，和 WizTree 从 MFT 出树同源。

```bash
fer du <root> [--depth N] [--top N] [--allocated] [--json]
```

- `<root>`：目录、卷根（`D:\`）、或单个文件；大小写不敏感，尾部分隔符可省。
- `--depth N`：只报告 root 以下 N 层的子目录（0 = 只出总数；缺省 = 不限层）。
- `--top N`：按占用降序最多报 N 个子目录（缺省 20；`truncated` 标记是否截断）。
- `--allocated`：按**分配簇字节**（磁盘实际占用，WizTree 的 "size on disk"）排序/显示；
  缺省按逻辑大小。JSON 里两种口径始终同时输出。
- `--json`：稳定字段 `root/total_bytes/total_allocated/files/dirs/entries/children[]/truncated`，
  `children[].depth` = 相对 root 的层数（root 直接子目录 = 1），`children[]` 同时带
  `size` 与 `allocated`。

语义：只统计文件（NTFS 目录记录自身无有效大小）；**硬链接按 FRN 去重只计一次**；
每个文件计入其全部祖先目录（父目录 = 自身文件 + 子目录之和）。

两种口径：`size` = 逻辑大小（`$DATA` real_size，压缩文件为解压后大小）；
`allocated` = 分配簇字节（驻留文件为 0——它们住在 MFT 记录里不占簇）。
**allocated 需要 dump v6**（`fer index` 重扫后生效）；旧 dump（v3-v5）加载时
`allocated` 回退为 `size` 近似值，`fer upgrade` 只能迁移格式、无法补回真实簇数。

## HTTP API

```
GET /api/health                     → {"ok":true}
GET /api/search?q=<query>&limit=<n>&sort=<key>&desc=<0|1> → 命中列表（带 size/mtime/ctime/flags/allocated）
                                      sort ∈ name|path|size|allocated|mtime|ctime；缺省 = 引擎索引序（响应与旧版逐字段一致）
                                      desc 接受 1/true/yes/on 与 0/false/no/off，缺省升序；排序键非法 → ok:false
                                      排序在服务端做，页里是**整个结果集的 top N**，不是「先取 N 条再排序」
                                      total = 不设 limit 时实际会返回的命中数（已扣除实时 overlay 里的删除）
GET /api/du?path=<p>&depth=<n>&top=<n>&allocated=<bool> → 目录占用聚合（WizTree 式，字段同 `fer du --json`）
GET /api/stats                      → 索引统计（ok/entries/files/dirs/dump/dump_mb/mem_bytes —— 不含卷列表）
GET /api/feed                       → 实时 overlay 状态（pending_append/pending_remove/delta_entries/
                                      batches_applied/saturated/removed_in_dump/overlay_generation/
                                      last_apply_age_ms + sample_append/sample_remove 诊断采样）
POST /api/rescan                    → serve 进程内全量重建（扫 $MFT，需管理员；非提权时用 /api/rebuild）
POST /api/rebuild                   → 转交已提权的 `fer monitor` 重建（本机默认部署走这条）
POST /api/reveal?path=<abs>         → 资源管理器定位（explorer /select,；Origin/Referer 必须同源或缺失，
                                      只接受已存在路径）。服务端不渲染任何页面，这是 GUI「定位」的对称接口
```

> `fer serve` **没有 Web UI**（2026-11-09 摘除 Vue3 前端，`GET /` 返回 404）；图形入口是独立的
> `fer-gui.exe`，它按上面这些端点的 JSON 响应工作。

搜索响应（hits 为数组，`total` 为未截断的总命中数）：

```json
{
  "ok": true, "engine": "mem", "query": "ext:rs", "count": 100, "total": 40039, "took_ms": 5,
  "hits": [
    {"path": "D:\\proj\\main.rs", "is_dir": false, "size": 1234,
     "mtime": 1750000000, "ctime": 1749000000, "flags": 0}
  ]
}
```

curl 示例：

```bash
curl "http://127.0.0.1:19876/api/search?q=ext%3Ars%20size%3A%3E1mb&limit=10"
curl -X POST http://127.0.0.1:19876/api/rescan
```

> 默认端口 19876：`9876` 在部分主机的 WinNAT 保留段内（`netsh interface ipv4
> show excludedportrange`），绑定报 WSAEACCES。`fer search` 的自动转发与
> `serve` 默认地址必须一致。

## Agent 使用指南

- **CLI**：所有子命令支持 `--json`；错误时退出码非 0。查询语言参数**带引号传入**：
  `fer search "ext:rs dm:thisweek" --json`（注意 shell 里 `!` 需转义或使用单引号）。
  `fer search` 默认先探测本机常驻 `fer serve`（127.0.0.1:19876）并转发——有 serve 时
  每次调用只付一次 HTTP 往返（~2-5ms），无 serve 时静默回退本地加载（~17-336ms）。
- **HTTP**：长驻 `fer serve` 后直接 `GET /api/search?q=...`，URL 编码查询串。
  重复查询 3 秒 TTL 内由服务端缓存直接应答（took_ms=0）。
- **稳定契约**：`--json` 输出与 `/api/*` 的字段名视为稳定 API；`took_ms`/`total` 仅供观测。
- 已知边界：2 字短查询（尤其中文）走全名扫描，~60-150 ms；硬链接别名均已收录。

## 桌面 GUI（fer-gui）

`src/bin/fer-gui` 是 Everything 式的 Windows 原生前端：纯 Rust + winsafe（手写 Win32 绑定），
**单 exe、无 WebView2、无第三方运行时**；数据面走常驻 `fer serve` 的 HTTP API
（默认 `127.0.0.1:19876`，可用 `FER_GUI_ADDR` 覆盖）。

编译：`cargo build --release --features gui --bin fer-gui`（需要 windres 在 PATH）。
运行前确保 `fer serve` 在线。

功能全部从菜单 / 工具栏 / 右键进入，**搜索框只做搜索**：

- **搜索框**：输入即搜（150ms 防抖 + 代际号丢弃过期响应），语法完全沿用 fer
- **菜单栏**：客户区自绘（Win10 的系统菜单栏无法跟随深色）—— 文件 / 编辑 / 视图 / 搜索 / 工具
- **筛选 chip**：文件 / 目录 / 今天 / 本周 / >1MB / 隐藏 —— **开关语义**（再点即取消），
  同组互斥（文件 vs 目录、今天 vs 本周），按下态 = 该条件已启用
- **结果表**：虚拟列表（`LVS_OWNERDATA`，`LVN_GETDISPINFO` 按行号按需填充单元格，万级结果只渲染可见行）；
  列 名称 / 所在目录 / 大小 / 修改时间 / 类型 + 文件图标；点击列头三态排序
  （排序在服务端做，表头显示方向箭头）；键入名称可前缀定位（原生起点 + 回绕）
- **深色模式**：跟随系统，按 WCAG 2.1 深色规范取色（背景 `#1E1E1E` / 主文字 `#E0E0E0` /
  次要 `#A9A9AB`），列表滚动条同步深色；搜索框、按钮与筛选 chip 保留原生控件
  （Edit / Button / CheckBox）的输入法、焦点与无障碍行为，仅由 `toolbar.rs` 自绘外观
  （聚焦边框、空框提示、chip 勾选图标）
- **行交互**：双击 = 资源管理器定位；右键 = 打开 / 定位 / 分析此目录占用 /
  复制路径·文件名·所在目录
- **占用视图**：面包屑导航，`Backspace` 返回上级，列头切换 大小 / 文件数 / 占用
- **最近查询**：`Ctrl+H`；窗口几何与上次查询持久化到 `%LOCALAPPDATA%\fer-gui\config.json`
- **状态栏**：命中数 / 引擎耗时 / 索引条目数 / 实时 overlay 增量 / serve 地址（4s 轮询）

快捷键：`Enter` 立即搜索或打开选中项，`Ctrl+C` 复制聚焦行路径，`Ctrl+H` 最近查询，
`Backspace` 占用视图返回上级，`Esc` 退出占用视图。

模块接口契约见 `docs/gui/INTERFACES.md`，Win32 实施要点与踩坑见 `docs/gui/WIN32-NOTES.md`。

## 架构

```
src/
├── mft.rs      原始 $MFT 扫描：FSCTL_GET_NTFS_VOLUME_DATA → record0 $DATA runlist
│               → 分块读 + USA fixup → FILE 记录 → 全部 $FILE_NAME（硬链接）+
│               大小/时间/DOS 标志；纯函数解析器全部有单测
├── usn.rs      FSCTL_ENUM_USN_DATA / READ_USN_JOURNAL（回退索引 + 变更监控）
├── walk.rs     walkdir 回退（Windows 上 metadata 零额外 syscall）
├── mem.rs      FERIDX01 dump 内存引擎：56B 紧凑 Entry + arena + 7 排序置换
│               （含 by_frn，monitor 二分删改）+ name_offs/path_offs 加速段 +
│               trigram 倒排段（trigrams/trig_offs/trig_posts），mmap 零拷贝
│               加载，多 term 并行求值；子串/正则走整 arena 单遍 SIMD 扫描
│               （跨 entry 边界伪命中过滤 + 命中后跳到 entry 尾），≥3 字节
│               子串先走 trigram posting 交集（候选超集，逐候选 memmem 校验）；
│               同文件还含 IdSet 三形态组合器、glob Shift-And 位并行、trigram 构建
├── query.rs    查询语言解析（纯函数 + 单测）
├── indexer.rs  build 编排：auto = 纯 MFT；usn/walk 仅显式可选（非提权硬拒绝）
├── monitor.rs  USN 日志轮询 → 内存增量（FRN 直删）+ 防抖写回 dump；
│               --stat-policy 三档元数据策略、目录改名子树迁移、pending 快照
├── push.rs     monitor → serve 的变更推送（回环 TCP 19877，全量替换语义的 overlay delta）
├── control.rs  `fer flush` / `fer rebuild` 的回环控制通道（19878）
├── meta.rs     `.meta` sidecar 读写（method/volumes/built_at）
├── du.rs       磁盘占用聚合（subtree_ids 边界感知枚举 + FRN 去重 + 祖先 roll-up）
├── dupes.rs    重复文件查找（同大小分组 + FNV 哈希 + 字节校验）
├── locks.rs    `fer lock`：句柄 + cwd + 映像/模块 + 端口（不依赖索引，不用 NtQueryObject）
├── api.rs      HTTP 响应模型（服务端与 GUI 共用的唯一字段定义）
├── fmt.rs      字节格式化（CLI 与 GUI 共用一份）
├── server.rs   axum HTTP API（无 Web UI；/api/feed 叠加 monitor 推送的 overlay）
├── bin/fer-gui/ 桌面 GUI（winsafe 手写 Win32；--features gui 才编译）
│               theme.rs 配色/字体/深色适配、toolbar.rs 原生控件自绘、
│               results.rs 虚拟列表按需回调、menu.rs 自绘菜单栏
├── lib.rs      库根：模块导出 + 共享辅助（导出 api/mem/du 等给两个 bin）
└── main.rs     fer CLI（clap，--json 全局开关）
```

## 测试

```bash
cargo test --features gui                         # 单元 + 端到端（GUI 单测也跑）
cargo test --test live_serve -- --ignored --nocapture    # 对独立 serve 实例（25000 端口）
cargo test --test api_contract -- --ignored --nocapture  # HTTP 响应反序列化回共享模型
cargo test --test live_volume -- --ignored --nocapture   # 真实卷（需管理员）
# 自定义盘符：$env:FER_TEST_DRIVE='D'
```

| 测试二进制 | 用例 | 默认行为 |
|---|---:|---|
| `src/lib.rs` 单元 | 193 | 全跑 |
| `src/bin/fer-gui` 单元 | 128 | 124 跑 / 4 ignored（窗口相关） |
| `tests/integration.rs` | 1 | 跑 |
| `tests/query_state.rs` | 26 | 跑 |
| `tests/live_serve.rs` | 5 | 全 ignored（需 serve 实例） |
| `tests/api_contract.rs` | 4 | 全 ignored（需 serve 实例） |
| `tests/live_volume.rs` | 3 | 全 ignored（需管理员） |

2026-12-21 实测：`cargo test --features gui` = **344 passed / 0 failed / 16 ignored**；
`cargo clippy --all-targets --features gui -- -D warnings` 0 警告。
另对独立 serve 实例运行 `live_serve` / `api_contract`，9 项通过。

真实卷测试断言：MFT 扫描 >10 万文件、`hosts` 命中、**硬链接别名 System32\ntdll.dll 命中**、
元数据 size 真实、搜索 <1s。与 Everything(es) 交叉验证见提交历史中的验证记录。

## 实测性能（本机 6 卷 · 全盘 416.8 万条 · dump v3 · 2026-09 基准）

2026-12 的查询优化与同快照对照见 [查询性能记录](docs/search-performance.md)。
继续优化通配符、名称与分配空间排序的首查及热态数据见 [第二轮记录](docs/search-performance-round2.md)。
路径搜索的 SIMD 预筛与目录统计的逐层汇总见 [第三轮记录](docs/search-performance-round3.md)。
复用路径/FRN 排序表的目录栈聚合见 [第四轮记录](docs/search-performance-round4.md)。
通配符完整验证、候选过滤与零值排序组筛选见 [第五轮记录](docs/search-performance-round5.md)。
组合查询先用现有排序索引或 trigram posting 估计候选数量，小集合只检查剩余条件；
宽泛查询继续使用并行整库求值。路径、大小、修改时间、创建时间的 top-N 优先读取已有
排序索引，完整处理同值项后再截页；候选稀疏或同值项过多时使用线性选择。
名称排序复用 `by_name`，首次记录 Unicode 小写顺序与显示顺序不同的条目，后续合并这些例外项。
小页排序也可使用保存键前缀的有界堆，只维护一页候选；更新过密时回退到线性选择。
名称和路径通配符可直接验证选择性候选；后缀索引只作预筛，仍检查全部模式条件。
大小与分配空间升序可先筛零值组，按原始路径前缀逐步选页，最后用完整路径确定顺序。
`a?c*` 这类三字节片段会直接匹配 trigram 表并合并 posting；更长模式还会验证完整匹配，
其预筛候选过多时沿用 arena 扫描。
格式仍为 FERIDX01 v6，兼容 v3/v4/v5，无需重建索引。

可重复基准入口为 `examples/search_bench.rs`：

```powershell
cargo run --release --example search_bench                         # 确定性的 100 万条数据
cargo run --release --example search_bench -- <snapshot.feridx>    # 固定真实快照
```

输出包含每组查询的计数、全部结果 ID 的指纹、排序页指纹、首次调用耗时，以及 9 组采样的耗时中位数。
快照模式的目录查询使用本仓库路径；其它机器可按实际路径调整。计时只覆盖热态引擎调用，
不包括索引加载、HTTP 往返或 CLI 进程启动。

CLI 全查询 3 轮取 min/median（每项均含进程启动 + dump mmap 加载）：

| 类别 | 查询 | 结果数 | min | median |
|------|------|-------:|----:|-------:|
| 后缀 | `*.rs` | 40,076 | 2 ms | 2 ms |
| 后缀 | `*.jpg` | 109,730 | 4 ms | 5 ms |
| 扩展名 | `ext:rs` | 40,076 | 2 ms | 2 ms |
| 通配符 | `main*.rs` | 161 | 6 ms | 6 ms |
| 大小 | `size:>1mb` | 52,327 | 10 ms | 10 ms |
| mtime | `dm:thisweek` | 1,273,577 | 43 ms | 47 ms |
| 目录 | `type:dir` | 573,127 | **1 ms** | 1 ms |
| 文件 | `type:file` | 3,595,317 | 6 ms | 6 ms |
| 隐藏 | `hidden:true` | 583 | **0 ms** | 0 ms |
| 取反 | `!hidden:true` | 4,167,861 | 63 ms | 73 ms |
| 父目录 | `parent:D:\proj` | 2,546,957 | 72 ms | 81 ms |
| 交集 | `ext:rs size:>1mb` | 98 | 9 ms | 10 ms |
| 混合 | `dm:thisweek type:file` | 1,028,236 | 53 ms | 57 ms |
| 2 字子串 | `rs` | 183,817 | 158 ms | 168 ms（全名扫描） |
| 2 字 CJK | `报告` | 40 | 152 ms | 158 ms（全名扫描） |
| 长子串 | `report` | 7,440 | 167 ms | 171 ms（全名扫描） |
| 路径子串 | `projects\src`（含 `\`） | 86,189 | 281 ms | 294 ms |
| 并行 | `report 报告`（两全扫合取） | 0 | 158 ms | 166 ms（≈单扫描） |

索引构建：全盘 416.8 万条（MFT 路径含硬链接别名），**热缓存 7.9s（含 dump 写出）/ 冷盘 ~30-40s**
（bitmap 跳读 + 分片并行解析；峰值 RSS 1.4GB，`--json` 输出 `peak_rss`），收尾原子写
**FERIDX01 dump**（1418MB，写出 ~0.9s）。
- **serve**：mmap 零拷贝加载，**进程启动→listening 86ms**；HTTP 查询（热页）：
  `ext:rs` 2ms、`type:dir` 1ms、`dm:thisweek type:file` 34ms；逻辑内存 1021MB /
  RSS 350MB（mmap 按需缺页，OS 可回收）
- **CLI**：全查询 **0-294ms**（含进程启动 + dump 加载）
- **du**（2026-09 新增，v2 并行化）：子树 `D:\proj`（9.5 万条目/1.8 万目录）
  **35ms**；整卷 `D:\`（300 万条目/57 万目录）聚合 **~1.2s**（v1 顺序版 2.9s）。实现 =
  FRN 去重 → 连续均分块 scoped 线程并行 → 稠密 per-dir 原子计数（无 merge 阶段），
  目录查找走 FNV 折叠哈希预筛 + 精确校验，每文件零分配；serve 内热页同查询 ~35ms
- **du 双口径实测（2026-09-01 v6 重建后）**：`D:\` 逻辑 1354.38 GB vs 分配
  1327.13 GB（压缩/稀疏省 **27.25 GB**）；`Android-Tools` 160.67→143.73 GB（镜像
  稀疏文件大户）、`Games` 78.11→66.26 GB；小文件目录 allocated 略高（簇对齐税）

### serve 稳态查询（2026-09 优化后，dump v5 含 trigram 倒排段）

第二轮热页测量（`took_ms`，引擎侧耗时，不含 HTTP/CLI 进程税）：

| 查询 | 结果数 | 旧（CLI 含启动） | v4 arena 版 | v5 trigram 版 |
|------|-------:|------------------:|------------:|--------------:|
| `rs`（2 字子串，无 trigram 走 arena） | 184,011 | 158-168ms | 22ms | **21-23ms** |
| `报告`（2 字 CJK） | 40 | 152-158ms | 7ms | **0-1ms** |
| `报`（单字 CJK = 3 字节 = 单 trigram） | 66 | ~150ms | ~11ms | **1ms** |
| `report`（长子串） | 7,325 | 167-171ms | 8ms | **0-1ms** |
| `con`（常见 trigram 压力案例） | 186,357 | ~165ms | ~10ms | **14ms** |
| `projects\src`（路径子串） | 88,965 | 281-294ms | 135ms | 90-135ms |
| `regex:\.rs$`（字面量预筛） | 40,211 | ~170ms 档 | 14ms | **4ms** |
| `a?c`（glob 位并行） | 1,829 | 1,018ms | 118ms | 118-134ms |
| `zzzzzz`（trigram 缺失 → 空） | 0 | ~165ms | ~10ms | **0ms** |
| `*.rs` / `ext:rs` | 40,211 | 2ms | 0-1ms | 0-1ms（持平） |

说明：dump v4 新增 `name_offs`/`path_offs` 加速段（整 arena SIMD 扫描 + 游标映射），
v5 新增 **trigram 倒排段**（85,706 个 distinct trigram，~350MB）——≥3 字节子串先做
posting 交集得候选超集，再逐候选 memmem 校验。glob 匹配编译为 Shift-And 位并行 +
最长字面量 run 预筛。老 dump 兼容加载：v3 自动内存重建加速段，`fer upgrade`
（免管理员、~6.6s @4.14M 条）就地重建 trigram 段并重写为 v5。
首次查询含 mmap 缺页税（首轮比稳态高数十 ms）。

### 2026-09-03 组合器 + 常驻优化（KAKAR 本机 8 卷 · 665 万条 · dump v6）

CLI 全查询（含进程启动 + mmap 加载，热页；规模比旧基准大 60%）：

| 查询 | 结果数 | 旧（416 万条） | 新（665 万条） | 手段 |
|------|-------:|---------------:|--------------:|------|
| `*.rs` / `ext:rs` | 74,077 | 2ms | 1ms | by_rev 二分 |
| `报告`（CJK） | 244 | 0-1ms | 0ms | trigram |
| `con`（trigram 压力） | 280,370 | 14ms | 28-33ms | posting 交集（规模 +60%） |
| `dm:thisweek` | 1,472,018 | 43-47ms | **11ms** | range 产 bitset，不再 copy+sort |
| `!hidden:true` | 6,648,138 | 63-73ms | **5ms** | full-bitset 减小列表 |
| `dm:thisweek type:file` | 1,182,390 | 53-57ms | **20ms** | 势升序 + bitset 过滤 |
| `ext:rs size:>1mb` | 161 | 9-10ms | 2ms | galloping intersect |
| `a?c`（弱字面量 glob） | 2,808 | 118-134ms | **19-20ms** | 锚定结尾走 by_rev 反转前缀 |
| `路径子串` | — | 90-135ms | 280ms（CLI）/ **92ms**（serve 稳态） | 仍为最大慢点，待 path trigram |

serve 稳态（引擎侧 took_ms，预热线程 + TTL 缓存）：`ext:rs` 0ms、`a?c` 6ms、
`con` 17ms、路径子串 92ms；重复查询缓存命中 0ms。CLI 自动转发 serve 后
单次调用 ~1-5ms（无 serve 自动回退本地）。
- **monitor**：USN 增量进内存（by_frn 二分 + 删除影子集），默认每 60s 防抖写回 dump
  （`--flush-secs` 可调）；flush 走 arena 直达复用（零 String 分配）
- **编译**：`cargo check` 6.9s；release ~3.3MB / `--profile min-size`
  （opt-level="z" 体积更小）；clippy 0 警告（含 `--all-targets`）

### 2026-09-08 本机复测（7 卷 · 457.8 万条 · dump v6 · serve 常驻）

`fer index` 全卷 MFT 重扫 11.8 s + dump 写出 0.9 s（热缓存；394.4 万文件 +
63.4 万目录，峰值 RSS 1.56 GB）。同一 dump 双通道实测——serve 列为引擎侧
`took_ms`（稳态），CLI 列为含进程启动的墙钟：

| 查询 | 结果数 | CLI 无 serve（冷页） | CLI 转发 serve | serve 引擎 |
|------|-------:|---------------------:|---------------:|-----------:|
| `ext:rs size:>1mb` | 112 | 354 ms | 26 ms | 1 ms |
| `dm:thisweek` | 529,420 | 325 ms | 26 ms | 5 ms |
| `a?c` | 1,995 | 595 ms | 28 ms | 7 ms |
| `report` | 7,885 | 418 ms | 22 ms | 1 ms |
| `!hidden:true ext:log` | 11,512 | 261 ms | 21 ms | 0 ms |
| `报告`（CJK） | 46 | — | — | 0 ms |
| 路径子串（真实子树，12 万条命中） | 120,431 | — | — | 211 ms |

- 「冷页」= dump 22 小时未被读过；页热之后 CLI 本地加载同查询降到 88-243 ms，
  但 serve 常驻仍快一个数量级（22-28 ms 墙钟，含 HTTP 往返）
- 重复查询缓存命中 0 ms；`/api/du` 整卷工作区子树 1.67 s（255.3 万文件 /
  478.6 GB 逻辑 · 454.3 GB 分配），CLI `du` 同查询 1.27 s
- serve 常驻 RSS 251-884 MB（mmap 按需缺页，OS 可回收）
- **转发结果与本地加载逐条一致**：`--db` 强制绕过转发对照三组查询，total 完全相同
- 索引重建不中断查询：`fer index` 原子替换 dump，serve 的 mtime 轮询 2 s 内热重载
  新引擎（实测日志 `dump changed on disk — reloaded 4577969 entries`），无需重启
- 测试/静态检查：`cargo test` 库测试 150 passed、集成测试 1 passed（+3 ignored 需管理员），
  `cargo clippy --all-targets -- -D warnings` 0 警告

### 2026-09-29 索引质量大修后复测（本机 6 卷 · 4,223,028 条 · dump v6）

- `fer index` 全 6 卷：3,697,813 文件 + 525,215 目录 → **4,223,028 条 / dump 1462 MB / 19 s**
- 新建目录内的文件 **0.8-1 s** 以真实完整路径可见，且 size/mtime/allocated 与磁盘一致
  （改前：挂到不存在的假父路径 + 零元数据）；H: 卷新文件 4.3 s 可见（改前要等全量 `fer index`）
- `fer rebuild` 单卷重扫重建 17.5 s；重建后整卷 `du --allocated` 与
  `fsutil volume allocationreport` 差 **0.08%**
- `fer search --sort <key>` 为服务端 top-N（`select_nth_unstable_by`，不物化全量结果集）

## 已知限制 / TODO

- 路径子串是全库唯一「硬扫内存」的查询（serve 稳态 ~92ms @665 万条）：trigram 段
  只覆盖文件名，路径只能整 arena 单遍 memchr2（~600MB paths arena，实测 ~6.5GB/s，
  已近单线程内存带宽实用上限；CLI 含 mmap 冷页税 ~280ms）。**低优先级、暂不实施**：
  单次 92ms 人用无感、路径子串查询频率低；根治需 v7 path trigram（预计 5-15ms，
  代价 dump +~500MB 或 posting 压缩 +~150MB、构建 +~8s），等出现 agent 高频按路径
  搜索场景或做 v7 时顺手带上
- 弱字面量且非锚定结尾的 glob（`a?c*`）仍走 arena seed 扫描 + 逐候选验证
  （~236ms，候选 340 万）
- 索引 = dump 快照 + monitor 增量；monitor 不在线时文件变动不反映（下次
  `fer index` 或 monitor 启动回放 USN 日志补齐）
- v3 dump 兼容加载会在启动时重建加速段（一次性 ~百 ms 级）；`fer upgrade`
  就地重建 trigram 段并重写为最新版（免管理员），`fer index` 则是全量刷新。
  v6 新增 per-entry allocated 段（磁盘占用口径）；v5- 老 dump 加载时
  `allocated` 回退为逻辑大小，真实簇数需 `fer index` 重扫 $MFT
- trigram 段只覆盖文件名（≥3 字节子串）；路径子串与 <3 字节子串走 arena 扫描
- **实时更新的范围**（三条必须同时成立）：① 卷在 `monitor --volume` 列表里（本机 `D,H`；
  C/E/F/G 的变更要等 `fer index` / `fer rebuild`）② 查询走 serve —— 变更先进 serve 的 overlay，
  `fer search`（默认自动转发）与 GUI 的查询秒级可见，而**直读 dump 的路径**（`--db`、serve 未运行）
  看不到未落盘的部分（dump 仍是每 `--flush-secs` 重写一次，`fer flush` 可立刻落盘）
  ③ 变更属于创建/删除/重命名/硬链接增删/内容写/属性设置；安全描述符与 EA 变更不在 mask 内。
  目录的改名/移动会**连带迁移其子树**（2026-10-12 起）：Windows 只对目录本身发两条 rename 记录，
  子项不发，所以 monitor 在拿到 OLD/NEW 配对后按旧路径前缀重写子树（O(子树)；超过 5 万条则改为
  重扫本卷）。此前子树会一直停在旧路径，并被每次 flush 固化进 dump，只有 `fer index`/`fer rebuild` 能清
- **构建产物目录默认不索引**（`--exclude-dir` / `--no-exclude` 可调）：`target` / `node_modules` /
  `.gradle` / `build` / `dist` / `obj` / `.git` / `__pycache__` 下的**文件**不进索引，按整个路径组件
  匹配（`target-gnu` 不是 `target`，`build.rs` 不是 `build`）。该目录的**目录本身仍会索引**——这是
  刻意的：父目录不在索引里时，每个子事件的父路径都要走内核 FRN 走查，实测比不排除更贵。
  所以这类树的目录骨架仍可搜到，只是没有文件。**`fer index` / `fer rebuild` 走 MFT 全量扫描、
  不应用该列表**，重建后这些文件会回到索引，直到下一次编译的 DELETE 事件把它们退役。
- **每事件元数据成本可调**（`--stat-policy`，默认 `fast`）：`full` = `symlink_metadata` +
  `GetCompressedFileSizeW`（size 与 allocated 都精确，每次 2 个内核调用）；`fast` = 一次
  `GetFileAttributesExW`（attributes/size/时间戳全准，allocated 由簇大小向上取整推导，压缩与稀疏
  文件会高估）；`off` = 完全不 stat，flags 与目录位取自 USN 记录，size/时间标为「未知」
  （`FLAG_META_UNKNOWN`，与「测量为 0」区分）。编译这类高频写入场景的磁盘活动主要来自这一步。
- **`fer lock` 的两个已知边界**：① 32 位（WOW64）进程的 cwd 走的是另一套 PEB 布局，
  当前读不到 —— 记为跳过，不会误报成「没有 cwd」；② 受保护进程（PPL / 其他用户）的打开会失败，
  计入 `processes_unreadable`，非管理员时这个数会明显偏大。这条功能不依赖索引，`--db` 与它无关。
- 内存引擎的路径排序只折叠 ASCII 大小写（非 ASCII 大小写字母如 É/Ö 按字节比较）
  ——Windows 路径中极少见
- 8.3 短名（namespace=2）不入索引（避免噪音）；分片 `$MFT` 不支持 attribute-list 布局
  （报错退出，可用 `--method usn|walk` 显式降级，会丢失硬链接别名与大小/时间元数据）
- FAT/exFAT 卷不支持（监控需 ReadDirectoryChangesW，列为 TODO）
- 多卷监控：`fer monitor --volume D,H`（逗号列表或重复传参），每卷独立 journal 与位置边车；
  单卷打不开只记日志并每 60 s 重试。**停机重启不再需要手工 `fer index`**：monitor 每轮把
  未落盘的变更集与内存位置写成 `<dump>.pending` 快照（内容变化即写，写速率按集合大小自适应
  限流），重启时先恢复它、再从该位置重放 journal；只有连快照位置都被日志回收时才自动重扫
  $MFT 重建（实测 24 s），日志逐条明示
- USN 日志窗口很短：本机 D: 的 32 MB 日志在忙时约 20-30 s 绕一圈（实测窗口 ≈ 3600 万 USN
  单位）。因此「dump 位置」通常落后于日志，这是刻意的——dump 每 `--flush-secs` 才重写一次，
  重启靠 pending 快照而非 dump 位置；任何「危险就提前重写 dump」的策略都会变成每轮写 1.6 GB
- 变更推送无节流：每轮序列化整个 pending 集并与上次发送的字节比较，有变化立即发、无变化不发
  （≈空闲不写，忙时每轮都发）；新接收方接入时清空记忆，必定收到一份全量快照
- `desc` 只认小写字面量（`desc=TRUE` 报 `ok:false`；`sort` 键本身大小写不敏感）
- release 构建开 `target-cpu=native`（本机专用，exe 不可分发）

## 与上游对照

| | File-Engine-Core (Java) | Everything | fer (File Express Retriever) |
|---|---|---|---|
| 索引 | C++ JNI 读 USN | 完整 MFT 解析 | **完整 MFT 解析（mft.rs）** |
| 硬链接别名 | 无 | 有 | 有 |
| 大小/时间/属性 | 部分 | 有 | 有 |
| 存储 | SQLite | 内存索引 | **FERIDX01 dump 内存引擎（mmap 零拷贝）** |
| 搜索 | HTTP API | GUI + IPC | CLI + HTTP + GUI |
| 监控 | fileMonitor | USN + RDCW | USN 轮询 |
| 依赖 | JDK21+VS+GraalVM | 闭源 | 单一 exe |
