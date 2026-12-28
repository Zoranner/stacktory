# 包搜索能力设计

## 结论

搜索只按客户端真实命令和上游协议提供：上游有可用搜索接口的做协议透传，没有
的不做，不为搜索新建本地索引。不提供跨生态统一搜索接口，也不缓存搜索结果。

本轮唯一代码缺口是 `cargo search`：在 Cargo 入口补齐 registry `config.json`
的 `api` 声明和 `/api/v1/crates` 搜索透传。

已支持并保持：

- npm / UPM：`GET /-/v1/search` 透传；
- NuGet：`SearchQueryService` 透传；
- VS Code：`POST extensionquery` 透传；
- Winget REST 源：`POST manifestSearch` 透传。

明确不做：

- `pip search`：PyPI 已永久停用 XML-RPC 搜索，没有可透传的上游；
- `docker search`：Docker CLI 只能查 Docker Hub，Registry V2 没有搜索协议；
- `uv`、`rustup`：没有搜索命令；
- Winget 默认源的本地索引按其独立设计推进，不并入本轮。

## 依据

- Cargo 从 registry `config.json` 读取 `api` 作为 web API 基地址，并请求
  `{api}/api/v1/crates?q=<query>&per_page=<limit>`。成功响应结构为
  `{"crates": [{"name": "...", "max_version": "...", "description": "..."}], "meta": {"total": 1}}`。
- crates.io 的 sparse index `config.json` 提供 `api = "https://crates.io"`，
  搜索 API 可用；索引主机 `index.crates.io` 与 API 主机不同，`api` 必须从
  上游 `config.json` 读取，不能由入口 `base_url` 推导。
- Stacktory 当前生成的 Cargo `config.json` 只有 `dl`
  （`src/ecosystems/cargo/service/mod.rs:153`），`serve` 不接收查询串，也没有
  `/api/v1/crates` 路由。
- 现有搜索均为透传或目录扫描，不建本地索引：npm
  （`src/ecosystems/npm/service/search.rs:4`）、NuGet
  （`src/ecosystems/nuget/search.rs:28`）、VS Code
  （`src/ecosystems/vscode/query.rs:18`）、Winget
  （`src/ecosystems/winget/service/source.rs:120`）、Docker
  （`src/ecosystems/docker/query.rs:341`）。
- PyPI 的 XML-RPC `search` 已永久禁用（Warehouse 文档
  `search(spec[, operator])`，2020-12-14 事故记录，2021-03-24 永久禁用）。

## 边界

- 只改 Cargo 入口的搜索与 `config.json`；不改 sparse index、crate 下载、来源
  解析、配置模型、缓存和保留策略。
- 不新增 source 类型、配置字段、后台任务、数据库或本地索引。
- 不改其他生态实现，仅补文档中的能力说明。
- 不跨来源合并结果，不缓存搜索结果。

## 目标与非目标

### 目标

- `cargo search --registry <stacktory 入口> <term>` 经由 Stacktory 返回与上游
  一致的搜索结果。
- `config.json` 暴露 Stacktory 的 `api` 地址，不暴露上游地址。
- 搜索结果绑定单一 `selected_proxy` 并写入审计。

### 非目标

- 不实现 `pip search`、`docker search` 或 uv 搜索。
- 不做跨生态统一搜索入口、本地搜索索引或搜索结果缓存。
- 不实现 Cargo 的发布、yank、owners 等写接口。

## 事实与约束

- Cargo 以字符串拼接方式生成 API 地址：`{api}/api/v1/crates?...`，因此
  Stacktory 输出的 `api` 不带尾斜杠。
- Cargo 搜索响应解析要求 `crates` 数组和 `meta.total` 数字；条目只需
  `name`、`max_version`、`description`（可为 null）。
- Cargo 搜索请求不带 Authorization，`Accept: application/json`。
- Stacktory 只有 proxy 与 group 两种 Cargo 来源形态；group 按成员顺序尝试，
  单来源成功即返回，全部失败返回错误。
- 上游访问必须沿用 `SourcePool` 的 URL 安全规则：
  `fetch_discovered_url_with_query_following_safe_redirects` 只接受 http/https、
  无凭据、无片段，且为同源私有地址或公网主机。
- `config.json` 的 `dl` 已由 Stacktory 生成并指向入口自身；新增 `api` 必须
  同样指向入口自身。

## 方案与取舍

### 采用的方案

1. `CargoService::config` 输出的 `config.json` 增加
   `"api": "<public_url>/mirror/cargo/<entry>"`（无尾斜杠）。
2. 新增入口内路径 `GET api/v1/crates`：
   - 校验查询串只包含 `q` 与 `per_page`；总长不超过 16 KiB，不能含控制字符
     或 `#`；`per_page` 必须是 1..=100 的整数；不合法返回 `400`。
   - 按 group 顺序遍历成员：读取该成员的 `config.json`，取
     `CargoRegistryConfig.api`；缺失视为该成员不支持搜索；构造
     `{api}/api/v1/crates?<原查询串>` 并通过
     `fetch_discovered_url_with_query_following_safe_redirects` 请求。
   - 校验响应为 JSON 对象，含数组 `crates` 与数字 `meta.total`；不合法按来源
     失败处理，group 可回退，否则返回 `502`。
   - 成功时原样返回上游 JSON，记录 `cargo_search_read`（`object_type=search`、
     `cache_status=miss`、`selected_proxy`），不落盘缓存。
   - 全部失败记录 `cargo_search_fetch_failed` 并返回既有 `AllSourcesFailed`。
     直接来源保留上游终端错误状态；group 全部成员为 `404` 时返回 `404`，其他
     全失败返回 `502`。
3. `CargoRegistryConfig` 增加可选字段 `api`，由上游 `config.json` 解析；
   Stacktory 自身输出的 `config.json` 始终带 `api`。
4. `CargoService::handle_request` 接收查询串，由 `Adapter::handle` 传入
   `request.query`。

### 不采用的备选

- 本地索引：crates.io 已有搜索 API，本地索引重复上游数据，还要维护同步与
  新鲜度，不符合“有上游接口就透传”的规则。
- 跨生态统一搜索：各生态字段、分页和来源语义不同，且没有客户端会调用。
- 搜索结果缓存：各生态现有搜索均不缓存，缓存会引入过期语义。
- 从入口 `base_url` 推导 API 地址：crates.io 的索引主机与 API 主机不同，
   会得到错误地址。

## 影响面

- `src/ecosystems/cargo/index.rs`：`CargoRegistryConfig` 增加 `api` 字段并
  解析上游 `config.json`。
- `src/ecosystems/cargo/service/mod.rs`：`config.json` 输出 `api`；新增
  `api/v1/crates` 路由；把 `request.query` 传入；新增搜索错误变体与状态映射。
- `src/ecosystems/cargo/service/search.rs`（新增）：搜索实现。
- `tests/cargo_service_test.rs`、`tests/cargo_index_test.rs`：新增搜索、回退、
  参数校验和配置输出测试。
- `docs/architecture/cargo-mvp.md`、`README.md`：说明 `cargo search` 支持范围。
- 不改 `config.toml` 结构、存储布局和保留策略；既有 `config.json` 仅多一个
  字段，`dl` 和 sparse index 行为不变。

## 不变量

1. `config.json` 的 `dl` 与 `api` 只指向 Stacktory，不含上游 host 或凭据。
2. 搜索不写制品或 metadata 缓存，不触发 crate 下载。
3. 每次成功搜索只绑定一个 `selected_proxy`；group 只回退，不合并来源。
4. 查询串只放行 `q`、`per_page`，不合法返回 `400`；上游无 `api` 或响应不合法
   时按来源失败处理，group 继续回退，直接入口返回 `502`。直接来源保留上游返回
   的终端错误状态；group 全部成员失败时，全部为 `404` 返回 `404`，其他情况
   返回 `502`。
5. 既有 sparse index 和 crate 下载的成功路径不变；Cargo 审计存储失败统一返回
   `500`，不允许继续返回成功响应。
6. 搜索成功响应体只做校验，不改写字段。

## 对象与归属

- `CargoRegistryConfig.api`：上游 registry 配置字段的解析结果，属于成员
  source 的配置事实，不是 Stacktory 全局配置。
- 搜索请求：入口级、Cargo 生态私有的只读操作，归 `CargoService`。
- `config.json` 的 `api`：Stacktory 生成的入口级值，归
  `CargoService::config`。
- 搜索结果：不建立持久对象；仅上游响应和审计记录。
- 无索引或快照对象。

## 状态轴

- 搜索请求无持久状态：不写缓存、不登记 revision。
- 每次搜索都重新读取成员 `config.json` 并请求上游搜索；与现有 artifact 路径
  先读取 `config.json` 的做法一致。
- 来源选择只在请求内通过 group 回退发生，不写 metadata sidecar。

## 操作归属

- `GET /mirror/cargo/{entry}/config.json`：`CargoService::config` 生成 `dl`
  与 `api`。
- `GET /mirror/cargo/{entry}/api/v1/crates`：`CargoService::search` 负责查询
  校验、成员配置发现、上游请求、响应校验、审计和回退。
- 上游访问统一走 `SourcePool`；审计走 `CargoService::record_cargo`。
- 不新增后台任务或运维操作。

## 验证与回退

- 先行测试并记录红色，再实现取得绿色：
  - `config.json` 含 Stacktory 的 `api`，不含上游 host；
  - 搜索把 `q`、`per_page` 转发到上游 `{api}/api/v1/crates` 并返回响应体；
  - group 首个成员无 `api` 或失败时回退第二个成员并记录 `selected_proxy`；
  - 未知参数、超长查询、非法 `per_page` 返回 `400`；
  - 上游无 `api`、响应缺少 `crates`/`meta.total` 返回 `502`；
  - group 全部成员为 `404` 返回 `404`，其他全失败返回 `502`；直接来源保留
    上游终端错误状态；
  - 连续两次搜索都请求上游，证明不缓存。
- 回归：`cargo test --test cargo_service_test --test cargo_index_test --test cargo_path_test`。
- 全量检查：`cargo fmt --all -- --check`、
  `cargo clippy --all-targets --all-features -- -D warnings`、
  `cargo test --all-targets --all-features`。
- 未覆盖边界：真实 crates.io 的端到端 `cargo search` 需要可访问外网，由手工
  验证说明结果；自动化测试使用本地 mock 上游。
- 回退：移除 `config.json` 的 `api`、搜索路由和错误变体即可恢复到原行为，无
  数据迁移或缓存清理。
