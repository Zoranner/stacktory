# Winget 本地索引设计

## 结论

新增只作为直接入口使用的 Winget `index` source。每次成功同步只发布一个不可变
快照，快照同时包含目录索引和与之对应的 manifest；同一 source 只有一个
`current.toml`，目录和 manifest 不会独立切换。搜索、manifest 读取和保留清理
都以这个快照为单位，现有 REST `proxy`、`group` 和安装包缓存契约保持不变。

## 依据

- 微软默认 Winget 源提供 `source.msix` 预索引，不提供
  `/information`、`/manifestSearch` 和 `/packageManifests`；现有 Winget
  适配器只支持 `Microsoft.Rest`。
- `source.msix` 是目录输入，`microsoft/winget-pkgs` 提供 manifest YAML，两者
  不包含安装包内容。安装包必须在客户端请求后按需下载和校验。
- 仓库既有架构要求相互依赖的 metadata 通过同一次原子发布产生，不能由不同
  指针指向彼此不匹配的内容；当前与上一 revision 必须可读取。
- 本地存储、不可变 revision、后台清理、JSONL 审计和公网 URL 访问已有统一
  公共实现。本设计复用这些边界，不引入数据库、第二套缓存或新的调度框架。

## 边界

本文定义 `index` source 的配置、快照、同步、查询、安全、保留和验证契约。
现有 REST `proxy`/`group` 的来源选择、安装包重写和缓存路径不因本设计改变。
本设计不评价 Winget 客户端 UI，也不把本地 fixture 测试写成真实客户端验收。

## 目标

让完全内网的 Windows 客户端只访问 Stacktory，就能完成 Winget 搜索、manifest
读取和安装包下载。只有 Stacktory 所在服务器需要访问互联网。

最终形态不引入 WinGetty 或第二层 Winget 源服务。Stacktory 自己维护 Winget
目录索引、manifest 镜像和安装包缓存。

## 非目标

- 不代理微软默认的 `Microsoft.PreIndexed.Package` 协议。
- 不实现 Winget 写入、发布、删除或私有认证。
- 不把安装包全量预下载；安装包按客户端实际请求缓存。
- 不改变现有 REST proxy 模式的来源回退语义。
- 不改变客户端可见的 `/mirror/winget/{name}/...` 路径。

## 背景与约束

微软默认 `winget` 源是：

```text
https://cdn.winget.microsoft.com/cache
Microsoft.PreIndexed.Package
```

它提供 `source.msix` 预索引包，不提供 `/information`、
`/manifestSearch` 和 `/packageManifests`。当前 Stacktory 的 Winget 适配器只支持
`Microsoft.Rest`，不能直接使用这个默认源。

`source.msix` 当前约 22.5 MB，解压出的 `Public/index.db` 约 45.6 MB，包含约
19 万条 manifest 记录和 6.9 万个版本。它是目录索引，不是完整 manifest 内容。

`microsoft/winget-pkgs` 仓库当前约 0.9 GB，包含 manifest YAML，不包含安装包。
全量安装包不适合预下载，客户端请求什么就缓存什么。

## 总体架构

新增 Winget `index` source。它和现有 `proxy`、`group` 一样是来源模型的一部分，
但由 Stacktory 本地目录提供数据，不调用上游 REST 服务。

```text
内网 Winget 客户端
  -> Stacktory /mirror/winget/{local}/...
  -> 本地 source.msix 目录索引 + 本地 winget-pkgs manifest
  -> 按需访问公网安装包地址并缓存
```

一个可发布的快照同时拥有目录索引和 manifest：

```text
WingetSnapshot
  source identity
  revision
  catalog/index.db
  manifests/** + pinned manifest commit
```

搜索读取快照中的目录，manifest 请求从同一个快照读取对应版本的 YAML。请求
开始后不再读取或切换到另一个快照。

现有 `proxy` source 和 `group` source 保持不变，用于有真实 Microsoft.Rest
上游的场景。`index` source 是独立的直接入口，不加入 group。

## 配置

Winget 只新增一个刷新间隔，和 Rustup 的刷新间隔处于同一层级：

```toml
[winget]
refresh_interval_secs = 86400

[[winget.sources]]
name = "local"
type = "index"
base_url = "https://cdn.winget.microsoft.com/cache"
```

约束：

- `index` source 的 `base_url` 必须是 HTTPS，适配器请求
  `<base_url>/source.msix`。
- `index` source 不接受 `installer_hosts`；它使用下面的公网主机策略。
- 现有 `proxy` source 继续要求 `installer_hosts`，`group` 继续不能配置
  `installer_hosts`。
- `refresh_interval_secs` 缺省 86400 秒，必须大于零。
- 不新增索引、manifest、安装包的独立保留参数；分别复用
  `[retention].metadata_retention_secs`、`[retention].artifact_idle_secs` 和
  `[retention].binding_idle_secs`。

## 数据布局

索引和 manifest 共同组成不可变快照，放在现有 `stores/winget` 下：

```text
<data_dir>/stores/winget/snapshots/<source>/<revision>/snapshot.toml
<data_dir>/stores/winget/snapshots/<source>/<revision>/catalog/index.db
<data_dir>/stores/winget/snapshots/<source>/<revision>/manifests/...
<data_dir>/stores/winget/snapshots/<source>/current.toml
<data_dir>/stores/winget/sync/<source>/repository.git
<data_dir>/stores/winget/artifacts/...                 现有安装包缓存
<data_dir>/stores/winget/metadata/...                 现有 binding sidecar
```

`snapshot.toml` 记录 source 指纹、revision、发布时间、目录摘要、索引 schema
版本和 manifest commit。`current.toml` 只指向一个已经完整发布的 revision。
读取时先校验 source 指纹；当前配置与快照来源不一致时视为未就绪，不能继续使用
旧来源的快照。

`source.msix` 只存在于同步临时目录。校验和解压完成后发布其中的 `index.db`，
原始包不进入长期快照。`repository.git` 是同步任务拥有的可重建浅克隆缓存，
只维护单个当前引用，并在自动 GC 时清理失效对象；它不参与在线查询，也不累积
完整仓库历史。快照保存导出后的 manifest，因此 Git 仓库维护不会改变已发布
内容。

同步临时目录必须与目标快照位于同一文件系统，发布前不能被 `current.toml`
引用。当前快照、最近一次成功发布的非当前快照和仍有请求租约的快照由快照保留
规则固定保留；旧快照在进入 metadata 保留窗口后清理。

## 同步与发布

服务启动后立即执行一次同步，之后按 `refresh_interval_secs` 执行。同步是后台
任务，不阻塞其他生态的启动。

一个同步 run 在同一临时目录中组装完整快照：

1. 取得该 source 的同步权，拒绝同一 source 的重叠同步。
2. 通过现有 HTTP 客户端下载 `<base_url>/source.msix`，使用 `[proxy]` 和
   `[upstream].metadata_timeout_secs`。
3. 校验 ZIP 结构、`Public/index.db` 存在、SQLite 文件头及必要表和列，再将
   `index.db` 解压到临时快照的 `catalog/`。
4. 在 `repository.git` 以深度 1 抓取远端 `HEAD`，固定解析后的 manifest
   commit，再通过 `git archive` 导出到临时快照的 `manifests/`。
5. 校验目录中对外可返回的 manifest 路径在本次导出的 manifest 树中可解析，
   并校验协议需要的基础文件存在。目录和 manifest 来自不同上游发布时间时，
   不兼容的组合不能发布。
6. 写入 `snapshot.toml`，把临时快照目录移动到最终 revision 路径，最后用现有
   原子写入方式切换 `current.toml`。

Git 子进程必须：

- 使用 HTTPS；
- 解析 `[proxy]` 并设置 `HTTP_PROXY`/`HTTPS_PROXY`，遵守 `no_proxy`；
- 设置 `GIT_TERMINAL_PROMPT=0`，禁止交互式凭据；
- 受超时和进程关闭控制，失败时终止子进程；
- 输出到同步临时目录，不在在线快照中原地改写。

`current.toml` 的切换是唯一可见的发布动作。目录失败、manifest 失败、内容不
兼容、磁盘写入失败或进程在切换前退出时，旧 `current.toml` 保持不变，未完成
目录在本次失败处理或下次启动时清理。同步失败记录
`winget_index_sync_failed`；没有可用快照时，Winget 元数据入口返回 `503`。

同步由每个 source 的单一协调器执行。周期触发时若上一轮仍未完成，本轮直接
跳过；所有 source 共用一个重型同步并发额度。失败后的内部退避有上限且不超过
`refresh_interval_secs`，成功后退避复位。

服务关闭时停止接受新同步，取消尚未发布的操作，并在切换 `current.toml` 前
保留旧快照。启动清理只删除没有被 `current.toml` 引用的不完整临时目录。

## 查询与响应

`/information` 在索引就绪后返回固定入口标识和
`ServerSupportedVersions = ["1.0.0"]`；未就绪时返回 `503`。

每次元数据请求先读取一次当前快照并取得租约。`/manifestSearch` 在该租约的
`index.db` 中查询包、名称、版本、标签和标识表，按
Winget REST 1.0 的 `RequestMatch`、`Filters`、`Inclusions`、`MaximumResults`
和 `FetchAllManifests` 返回包列表。支持索引中已有的 PackageIdentifier、
PackageName、Moniker、Tag、Command、PackageFamilyName、ProductCode、
UpgradeCode、Version、Channel、NormalizedName、NormalizedPublisher 和
NormalizedPackageNameAndPublisher 条件；无法映射的过滤条件返回 `400`，
不静默忽略。

搜索结果在 JSON 顶层返回 `ContinuationToken`，客户端下一页通过 HTTP
`ContinuationToken` 请求头发送。游标绑定 snapshot revision、请求摘要、offset
和剩余结果数；`MaximumResults` 是跨页累计上限。`FetchAllManifests=true` 表示
无搜索条件枚举，仍受响应大小和游标限制。

`/packageManifests/{id}` 使用同一次请求所持快照中的 `index.db` 定位版本目录，
再从该快照的 manifest 树读取 YAML：

- 将版本、installer 和 locale manifest 合并为 Winget REST 的 `Data.Versions`
  结构；
- 保留未知字段；
- 识别并校验 `Version`、`Channel` 和 `Market`；前两者过滤目录，`Market` 表示
  操作系统区域，不作为 BCP-47 locale 等值条件，也不剔除全球 manifest；
- locale YAML 中的默认 locale 进入 `DefaultLocale`，其余进入 `Locales`；
  installer YAML 顶层的默认安装选项继承到每个 installer；
- 版本不存在返回 `404`；
- manifest 解析失败按来源失败返回 `502`，不返回部分 manifest；
- 安装包继续使用现有的 URL 重写、token、binding sidecar 和完整性校验。
  快照切换不使已经签发的 installer token 和有效 binding 失效。

index.db 的 schema 是外部输入，当前以 Winget catalog 1.7 验证 metadata 和核心
表/列；兼容的后续 minor 可以读取。schema 不匹配时拒绝发布新 revision 并保留
旧 revision，不把数据库结构变化误报成包不存在。

`pathparts` 链末尾的四位十六进制是索引内部叶节点，不直接存在于 GitHub
`winget-pkgs` 目录。定位版本目录时先移除该叶节点，以剩余 `pathparts` 作为
manifest 目录，不再用版本字符串逐段匹配目录名。该目录是否与本次 manifest
树兼容，由同步时对 `<id>.yaml`、installer、locale 文件实际存在的校验确认；
manifest 文件名使用 `PackageIdentifier`，不把内部叶节点当作完整性校验或稳定
目录名。

## 安装包下载与安全

`index` 模式不再维护人工 `installer_hosts`，因为完整 Winget 的安装包主机集合
很大且持续变化。安全策略为：

- 只允许 `https`；
- URL 不含凭据、fragment、反斜杠、控制字符和 `.`/`..` 路径段；
- DNS 解析后的所有地址必须是公网地址，拒绝 loopback、私网、链路本地和保留
  地址；
- 使用现有公网解析器把过滤后的地址交给连接层，避免校验与连接分别解析导致的
  DNS rebinding；
- 每一跳重定向重新执行相同校验，最多三跳；
- 只允许从微软预索引和本地 manifest 得到的安装包 URL，不接受客户端任意 URL；
- 安装包仍先校验 SHA-256，再发布到 artifact cache。

现有 `proxy` 模式继续使用显式 `installer_hosts` 白名单，不放宽它的边界。

下载使用现有 `[proxy]`、`[upstream].artifact_timeout_secs`、
`FetchOperation::Artifact`、artifact budget 和审计，不建立第二套 HTTP 客户端。

## 生命周期与审计

- `WingetSnapshot` 是不可变 metadata 单位。当前快照、最近一次成功发布的非当前
  快照和请求持有租约的快照固定保留；其余快照使用
  `metadata_retention_secs` 判断是否清理。
- 快照读取租约只覆盖一次请求；切换当前指针不会使已经读取索引的请求改用新
  manifest。清理任务在删除前重新检查当前指针、上一快照和租约。
- `repository.git` 由同步协调器维护和压缩，不纳入快照保留判定；重新克隆该
  缓存不能改变任何已发布快照。
- 安装包对象使用 `artifact_idle_secs` 淘汰。
- installer binding 使用 `binding_idle_secs` 淘汰。
- `cleanup_interval_secs` 继续控制后台清理周期。
- 同步、发布、读取、搜索、manifest、安装包和回退都写入现有 JSONL 审计。
- 不新增数据库服务；`index.db` 是只读索引文件，不是运行时数据库。

## 影响面

- 配置新增 Winget `index` source 和 `[winget].refresh_interval_secs`；
  `index` 只能作为直接入口，不能加入 group。
- 存储新增 `snapshots/` 和可重建的 `sync/`；`current.toml` 只保留一个。
- 现有 `/mirror/winget/{name}/...` 路径、REST proxy/group 行为和 installer
  sidecar 保持兼容。
- 在线查询复用当前快照目录；协议查询、安装包下载和审计继续使用现有模块。
- 运行时镜像需要提供受控的 `git` 进程。这个依赖只属于 manifest 同步，在线
  manifest 读取不调用 Git。
- 这是尚未实现能力的首次落地，不需要迁移既有 Winget REST 数据。

## 不变量

1. 每个 `current.toml` 只引用包含目录索引和 manifest 的完整快照。
2. 只有目录、manifest、schema 和两者兼容性全部通过后，指针才能切换。
3. 一次请求的搜索或 manifest 读取使用同一个快照；请求期间切换版本不能改变
   已取得的查询对象。
4. 同一 source 同时最多有一个同步 run；服务内所有来源共享一个重型同步额度。
5. 清理不删除当前快照、最近一次成功发布的非当前快照或仍有租约的快照。
6. 客户端只能看到 Stacktory 的元数据地址和 installer token，不能获得可自行
   访问的上游安装包地址。
7. 现有 REST proxy/group 的白名单、回退和完整性语义不因 `index` 模式改变。

## 对象与归属

- `WingetSnapshot`：目录、manifest、来源指纹和发布事实组成的不可变对象，归
  快照存储管理。
- `current.toml`：每个 source 唯一可见的当前快照指针，只由快照存储在完整发布
  的最后一步切换。
- `SnapshotLease`：一次请求持有的读取范围，归请求作用域，清理任务只读取其
  占用状态。
- `IndexSyncRun`：一次临时同步过程，归同步协调器，不进入对外持久状态。
- `repository.git`：同步协调器可重建的内部缓存，不承担在线读取。
- installer artifact 和 binding：继续归现有安装包缓存与来源绑定，不并入
  `WingetSnapshot`。

## 状态轴

快照只有以下对外可见状态：

```text
不存在 -> 已发布且为当前快照 -> 已发布且为上一快照 -> 可回收
```

临时目录、下载中的 `source.msix` 和正在导出的 manifest 不属于可见快照。
同步失败不会建立可见状态；没有当前快照时入口保持 `503`，已有当前快照时继续
提供原快照。

同步 run 使用单次内存状态：等待 -> 同步中 -> 成功/失败 -> 等待。同步中的周期
触发被跳过，进程退出会取消尚未发布的工作。

## 操作归属

- 同步协调器负责下载、Git 更新、导出、兼容性校验、失败退避和关闭取消。
- 快照存储负责临时目录提交、单指针原子切换、读取租约和保留枚举。
- Winget 查询服务只在当前快照租约内读取目录和 manifest。
- 统一保留任务通过快照所有者取得可删除集合，不自行解释目录和 manifest 结构。
- 安装包下载服务继续负责 URL 策略、SHA-256、artifact cache 和 binding。

## 依赖与运行环境

实现需要：

- 只读 SQLite 访问能力，用于 `index.db`；
- ZIP 解压能力，用于 `source.msix`；
- YAML 解析能力，用于 `winget-pkgs` manifest；
- 运行镜像内提供 `git`，供 manifest 镜像同步使用。

新增依赖必须使用当前 Rust 1.98 工具链可构建的稳定版本，并纳入
`cargo build --release --locked` 门禁。

## 验证与回退

测试不下载完整仓库，使用最小 fixture：

- 伪造 source.msix、index.db 和本地 manifest commit，验证只有目录与 manifest
  都通过校验后才切换唯一的 `current.toml`；
- 分别在目录失败、manifest 导出失败、路径不兼容和 schema 不匹配时验证指针
  不变，首次同步前返回 `503`；
- 验证搜索读取目录后发生指针切换时，后续 manifest 读取仍使用同一租约中的
  快照；
- 验证当前、上一和租约内快照不会被清理，过期且无租约的旧快照可以回收；
- 验证进程在快照移动前和指针切换前退出后，旧快照仍可用且临时目录可清理；
- 验证重叠周期触发被跳过、不同 source 的重型同步受统一并发额度约束，以及
  关闭时尚未发布的工作不会切换指针；
- 验证安装包公网策略拒绝私网、重定向回环、HTTP 和非 HTTPS；
- 验证安装包 SHA-256、缓存命中、binding 和 artifact retention；
- 验证现有 REST proxy 和 group 行为不回归；
- 全量运行 `cargo fmt --check`、`cargo clippy --all-targets --all-features -- -D warnings`、
  `cargo test --all-targets --all-features`、`cargo build --release --locked`。

回退时停止并移除 `index` source 的后台同步和查询分支，删除其快照与同步缓存即可
恢复现有 REST proxy/group 行为。快照不进入 REST 模式缓存，installer artifact
仍按现有来源身份和完整性规则保留，不需要数据格式迁移。

## 分阶段交付

1. 配置 source 类型、revision 布局、readiness 和文档。
2. source.msix 下载、解压、SQLite 校验与目录索引发布。
3. `/information`、`/manifestSearch` 和索引查询。
4. `winget-pkgs` 镜像同步、manifest 选择、YAML 合并和版本过滤。
5. 安装包公网策略、现有重写/缓存/binding 接入。
6. 统一 retention、审计、失败回退和全量验证。

## 成功标准

- 完全内网客户端可以添加 Stacktory 的 `Microsoft.Rest` source；
- 能搜索全量 Winget 包并读取指定版本 manifest；
- 能安装至少一个真实包，客户端不访问除 Stacktory 外的任何网络地址；
- 同步失败不会破坏上一个可用 revision；
- 目录索引、manifest 和安装包分别遵守统一 metadata/artifact/binding 生命周期；
- 不再需要 WinGetty，也不再需要维护人工 Winget 安装包主机列表。
