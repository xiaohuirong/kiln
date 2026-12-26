# Kiln 工作流

## 配置仓库和架构

用 `kiln serve CONFIG` 启动服务。单仓库配置继续使用顶层的 `source`、`state`、`builder` 和 `[targets.<架构>]`。多个仓库采用以下结构。示例使用归档构建器，可以直接复用项目的示例配方。

~~~toml
listen = "127.0.0.1:8787"
state = "state"
default_repository = "demo"

[repositories.demo]
source = "examples/packages"
builder = "archive"
arch = "x86_64"
interval = 900
watch = ["hello"]

[repositories.demo.targets.aarch64]
builder = "archive"
publish = "manual"

[repositories.sandbox]
source = "examples/packages"
builder = "archive"
arch = "x86_64"
publish = "manual"
~~~

仓库的状态目录默认是 `state/<仓库>`，也可单独指定。默认仓库提供原有的 `/api/v1/` 路由。具体仓库的控制台位于 `/repositories/<仓库>/`。该仓库的 API 以同一路径为前缀，附加架构再加 `targets/<架构>/`。镜像统一通过 `/mirror/<仓库>/<架构>/` 访问。管理员、AI 协作者和只读请求分别使用对应仓库的 `token`、`agent-token` 和 `reader-token`。`kiln scan CONFIG REPOSITORY`、`kiln audit CONFIG REPOSITORY`、`kiln gc CONFIG REPOSITORY [--dry-run]` 和 `kiln mcp CONFIG REPOSITORY [--allow-trial]` 可选择仓库。启动前可用 `kiln config-check CONFIG` 与 `kiln doctor CONFIG [--json]` 校验配置和宿主环境。

## 定时构建与 Git 变更

~~~mermaid
sequenceDiagram
    participant M as 主管理器
    participant U as 更新管理器
    participant B as 各架构构建管理器
    participant S as 调度器和 Worker
    participant A as 产物管理器
    participant P as 发布管理器

    M->>U: 到期后固定配方快照并并行检查
    U->>U: 固定上游 Git 提交并计算 pkgver
    U->>U: 顺序提交和推送有变化的配方
    U-->>M: 配方版本、源码提交与准备后的目录
    M->>B: 提交同一批配方给各架构
    B->>A: 核对历史成功产物
    B->>S: 入队待构建任务及依赖
    S->>A: 获取并核对已锁定的依赖包
    S->>A: 核对包版本并登记成功产物
    A->>P: 产物可供发布策略检查
    P->>P: 依赖就绪后签名并切换镜像
~~~

1. `interval` 至少为 60 秒，启动后执行一次，再按间隔巡检。`watch` 指定检查的包，省略时检查当前仓库内的受管配方。配方的 `managed: false` 会略过自动更新。
2. `git_url` 和 `git_path` 配置配方同步。首次同步建立 Git 基线。`build_changes = true` 时，后续变更目录也进入更新和构建，失败的更新留待后续巡检。管理员可通过 `POST /api/v1/sync` 立即同步 Git。
3. 更新管理器运行配置允许的版本探测和准备钩子。配置 Git 写回时，有修改的包由 Kiln 提交并推送。上游同时修改同一包时，该包记录冲突，其他包继续。编译失败可以从任务追到已经推送的配方提交。
4. 主架构和附加架构各自判断是否编译。`retry_failed` 默认为关闭，`rebuild_missing` 和 `build_new` 默认为开启。所需依赖就绪后调度器派工，失败分支的下游任务标记为跳过。
5. 自动构建默认采用 `publish = "auto"`。可按仓库及架构设置 `publish = "manual"`，附加架构可以覆盖仓库策略。补齐签名配置后，Arch 发布会检查包、依赖和索引的完整性。

对于有更新沙箱的 Git 配方，更新器记录软件源码的分支和完整提交，构建器在任务副本中应用这些提交。配方仓库的提交仍单独记录。构建阶段继续执行 makepkg 和 `pkgver()`，有源码锁定的任务还会校验产物版本。可通过配方版本历史和任务输入接口查看记录。

启用 `rebuild_dependents = true` 后，同一架构上包版本变化会触发 Lilac `update_on_build` 的 `pkgbase` 规则。后续包沿用更新、构建和产物检查流程，发布权限跟随触发构建。触发环和不支持的过滤条件会记入管理日志。

## 手动强制构建

在控制台输入一个或多个包名并选择目标架构。用逗号分隔多个包。提交后先更新所选配方，再对选中的包和架构强制创建构建任务。未选中的依赖依照常规策略复用，缺失的依赖先构建。

批次 API 示例，使用目标仓库的管理员令牌。

~~~http
POST /repositories/demo/api/v1/batches
Authorization: Bearer <token>
Content-Type: application/json

{"packages":["base-demo","hello"],"architectures":["x86_64","aarch64"],"force":true}
~~~

`force: true` 即使版本、输入和现有任务相同也创建任务。`force: false` 使用历史构建规则。单包可调用 `POST /api/v1/jobs` 并传入 `{"package":"hello","force":true}`。省略该字段的单包请求保留旧任务入口。接口响应包含批次号、各架构的任务号和更新错误。手动任务的产物由管理员确认发布。

编辑器的试构建使用草稿副本执行，结果供检查，控制台不会提供发布操作。正式构建使用已同步的配方或准备后的版本。

## AI Agent 安全试构建工作流

Kiln 通过独立角色 `agent-token` 和 MCP `--allow-trial` 将 AI 代理严格限制在「诊断 → 草稿修改 → 隔离试构建」闭环内，不触碰 Git `main`，也无法触发正式构建或发布产物：

1. 默认 `kiln mcp CONFIG [REPOSITORY]` 读取 `reader-token`（或 `reader_file`），仅提供 19 个只读工具（`health`、`overview`、`nodes`、`jobs`、`diagnose`、`log`、`plan`、`history`、`list_recipes`、`recipe_files`、`read_recipe`、`batches`、`batch_detail`、`update_log`、`job_inputs`、`job_artifacts`、`package_builds`、`recipe_versions`、`service_logs`）。
2. 启动 `kiln mcp CONFIG [REPOSITORY] --allow-trial`（或在配置中设 `mcp_allow_trial = true`）后，MCP 自动读取 `agent-token`（或 `agent_file`），额外开放 4 个协作工具：`save_draft`、`discard_draft`、`trial_build`、`check_upstream`。
3. 典型修复流程：AI 先通过 `overview` / `diagnose` 定位失败任务的结构化根因，再用 `read_recipe` 读取文件与 `etag`，调用 `save_draft` 保存草稿到 SQLite，最后调用 `trial_build` 在目标架构执行不可发布的隔离试构建，并通过 `diagnose` / `log` 验证修复结果。管理员确认无误后在控制台预览差异并提交到 Git。

## 调度、诊断、日志与存储清理

| 查什么 | 接口 |
| --- | --- |
| 跨架构总览、活跃队列与包 × 架构矩阵 | `GET /api/v1/overview` |
| 最近批次、单个批次 | `GET /api/v1/batches`、`GET /api/v1/batches/<批次>` |
| 一次配方更新的日志 | `GET /api/v1/batches/<批次>/logs/<包>` |
| 配方版本历史 | `GET /api/v1/recipe-versions/<包>` |
| 架构的 Worker、采样和暂停状态 | `GET /api/v1/nodes` |
| 构建状态与结构化失败诊断 | `GET /api/v1/jobs/<任务>`、`GET /api/v1/jobs/<任务>/diagnosis` |
| 构建实时日志 | `GET /api/v1/jobs/<任务>/log` 和 `GET /api/v1/jobs/<任务>/log/raw/<字节偏移>` |
| 配方和产物摘要 | `GET /api/v1/jobs/<任务>/inputs`、`GET /api/v1/jobs/<任务>/artifacts` |
| 主管理器、调度器和发布器的日志 | `GET /api/v1/logs/manager`、`GET /api/v1/logs/scheduler`、`GET /api/v1/logs/publish` |
| 触发磁盘保留策略 GC（管理员） | `POST /api/v1/gc`（可选 `{"dry_run": true}`） |

`GET /api/v1/overview` 汇总所有架构的 `summary`（活跃、排队、近期失败、包总数、在线 Worker 数）、各架构近期任务 `targets`、按优先状态排序的 `matrix`（软件包 × 架构最新状态）及 `recent_batches`，驱动控制台的「总览队列」视图。

`GET /api/v1/jobs/<任务>/diagnosis` 保留兼容字段 `code` 与 `job`，并新增结构化 `analysis` 对象，自动剥离 ANSI 转义序列并解析阶段标记，返回 `category`（如 `DEPENDENCY_MISSING`、`CHECKSUM_MISMATCH`、`COMPILE_ERROR`、`OOM_KILLED`、`TIMEOUT`、`PATCH_FAILED` 等）、`stage`、`summary`、`missing_dependencies`、`failed_files`、`error_excerpt` 和 `suggested_actions`。

可在顶层、仓库级或 `[targets.<架构>]` 中配置 `[retention]` 控制磁盘保留策略：

~~~toml
[retention]
jobs_per_package = 20   # 每包保留最近任务目录数（默认 20；活跃/已发布/最新成功及被引用依赖始终保留）
releases = 5            # 每架构保留镜像世代数（默认 5；mirror/current 始终保留）
sources = 10            # 保留历史 Git 快照数（默认 10；当前修订始终保留）
interval_hours = 24     # 后台定时 GC 周期（小时）；0 或省略表示仅手动触发
~~~

管理员可随时调用 `POST /api/v1/gc`（传入 `{"dry_run": true}` 可仅统计待释放空间）或在宿主机运行 `kiln gc CONFIG [REPOSITORY] [--dry-run]` 执行清理。

用任务 ID 依次核对配方提交、实际 Worker、依赖产物及构建日志。编译失败后，管理员可修复配方，再手动强制构建。资源不足时任务保留排队。暂停架构的 Worker 池会停止新的派发，已运行的任务继续。用调度日志中的 Worker 估计、候选排除原因和实测耗时调整 `scheduler` 和 `worker_pool`。

## 确认发布与回滚

1. 打开成功任务，确认分包清单和依赖状态，然后点击发布。API 为 `POST /api/v1/jobs/<任务>/publish`。附加架构在对应的架构路由调用。
2. 发布器加入产物、检查当前或同批运行时依赖，对 Arch 包和索引签名并验证，最后切换当前世代。若同名包的摘要不同，提升配方 `pkgrel` 后重新构建并发布。
3. 用 `GET /api/v1/releases` 查询当前和历史世代。 用 `GET /api/v1/releases/current` 查看当前登记的已发布包和产物摘要。管理员可以在控制台激活历史世代，或调用 `POST /api/v1/releases/<任务>/activate`。回滚影响该仓库和架构的整个镜像。已安装的包仍由客户端按其升级或降级策略处理。

[模块设计和状态目录](architecture.md)
