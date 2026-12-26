# Kiln 模块设计

一个 `kiln serve` 可以管理多个配方仓库。每个仓库共享一套 Git 快照、配方版本记录、定时配置和访问令牌。构建队列、Worker 调度、产物库和发布镜像按仓库及架构隔离。仓库名、架构名和任务 ID 一起定位一次构建。

| 模块 | 代码 | 职责和持久化边界 |
| --- | --- | --- |
| 主管理器 | [manager.rs](../src/controller/manager.rs) | 发起定时、Git 变更和手动批次，收集更新结果，向架构提交任务。主库记录 `batches` 和 `batch_reports`。 |
| 更新管理器 | [source.rs](../src/recipes/source.rs)、[updates.rs](../src/recipes/updates.rs)、[compat.py](../src/recipes/compat.py) | 拉取配方，运行 nvchecker，在隔离工作目录执行受支持的 Lilac 钩子和 `pkgver()`，写回配方文件。主库记录 `recipe_versions` 和待处理的 Git 变更。 |
| 构建管理器 | [build_manager.rs](../src/controller/build_manager.rs)、[history.rs](../src/controller/history.rs) | 针对同一架构判断复用、跳过或构建，固定配方目录和仓库依赖，将决策写入 `jobs`、`managed_jobs` 和 `job_inputs`。 |
| 构建调度器 | [scheduler.rs](../src/controller/scheduler.rs)、[nodes.rs](../src/worker/nodes.rs) | 根据依赖、槽位、Worker 采样和历史耗时派发。记录实际 Worker、开始时间和耗时。 |
| 构建器 | [builder/](../src/builder/)、[agent.rs](../src/builder/agent.rs)、[ui.html](../src/builder/ui.html)、[build.rs](../src/controller/build.rs)、[protocol.rs](../src/worker/protocol.rs) | 独立 Builder 支持 `arch-pkg` / `image` / `custom` 多类型任务、本地套接字与分布式拉取式 `kilnd agent` Worker、租约超时重排及内置 Web 看板。Kiln 可通过 Builder API 投递，也支持原有执行入口。 |
| 产物管理器 | [artifacts.rs](../src/controller/artifacts.rs) | 依据构建清单验证文件类型、大小和 SHA-256，提供依赖文件和发布输入，比较同输入构建的文件摘要。 |
| 发布管理器 | [release.rs](../src/controller/release.rs) | 处理自动发布和人工确认，检查运行时依赖，签名和验证 Arch 索引及包文件，原子切换当前镜像。 |
| 日志管理器 | [logs.rs](../src/controller/logs.rs)、[web.rs](../src/interface/web.rs) | 按架构、批次和任务组织日志，提供尾部查询、跨架构总览和从字节偏移读取的接口。 |
| 配置与诊断 | [config.rs](../src/config.rs)、[diagnosis.rs](../src/diagnosis.rs) | 严格校验服务端 / Worker / Builder / CLI 配置 Schema 并提示拼写错误，`doctor` 环境自检；解析构建日志（剥离 ANSI、识别阶段标记）输出结构化根因诊断。 |
| 存储清理 | [gc.rs](../src/gc.rs) | 按 `[retention]` 策略安全回收旧任务目录、历史镜像世代、过期 Git 快照、未引用 `prepared/` 缓存及 `kilnd` 未引用 Blob。 |

## 源码目录

| 目录 | 内容 |
| --- | --- |
| `src/bin/` | `kiln` 主管理器、`kilnd` 独立构建服务端、`kilnc` 独立命令行客户端 |
| `src/config.rs` | 严格 TOML Schema 校验（含拼写建议）与 `doctor` 环境自检 |
| `src/diagnosis.rs` | ANSI 清理、`[kiln:stage=...]` 阶段识别与结构化失败分类引擎 |
| `src/gc.rs` | 仓库状态目录与 `kilnd` 存储目录的保留策略垃圾回收 |
| `src/controller/` | 批次、构建管理、调度、产物、发布、启动编排和日志 |
| `src/builder/` | 独立构建服务、`agent.rs` 分布式拉取代理、`ui.html` 内置看板、共享 HTTP 客户端和 `kilnc` CLI |
| `src/worker/` | Worker 协议、驱动执行、原生策略（`/etc/kiln/native-policy.toml`）和资源采样 |
| `src/recipes/` | 配方更新、Git 同步、编辑器后端和 Lilac 兼容 |
| `src/interface/` | 控制台（`ui.html`）、Kiln HTTP API（三角色鉴权）和 MCP |

## 配方更新与版本

更新工作从固定的配方快照开始。各包使用独立目录并发计算版本，更新线程数由 `update_threads` 控制。配方版本记录保存原始与准备后目录摘要、上游观测值、准备后的版本和已推送提交。配置可写 Git 远端时，同仓库的 fetch、提交、push 和快照切换按顺序执行。写回只修改该包实际变动的文件。推送前校验上游该包的目录版本，普通 Git 推送同时保护分支前进顺序。配方推送成功后再创建构建任务，后续编译失败时提交保留。

状态目录中的 `prepared/<摘要>/` 保存准备后的配方文件。依赖配方的 Lilac 钩子使用 `_G.newver` 时，更新管理器会在允许探测的批次里为缺少有效版本记录的依赖补查上游。构建器从任务的 `source/` 创建工作副本。仓库没有配置 Git 写回时，准备结果保存在本地状态目录。任意 Lilac 钩子的支持范围取决于隔离环境和兼容层，钩子调用 AUR 写回会记入日志。一个仓库的各架构共享准备后的配方，实际产物版本按架构登记。

更新沙箱会解析 Git 源码选择器，并将原始 ref 和完整提交存入 `recipe_versions.git_sources`。需要构建时，这些提交和准备后的版本一起参与计划指纹。本地执行入口和独立 Builder 都在任务副本中应用 Git 提交锁定。Worker 执行正常的 `pkgver()`，构建管理器校验产物版本后才会接受产物。

## 构建决策与输入

构建粒度是一个仓库内的一个 `pkgbase` 和一个架构。分包由同一任务一起交付。普通请求命中相同计划指纹时，构建管理器检查历史状态和完整产物集合。成功且文件完整时复用，失败、缺失产物或首次构建分别按配置处理。`force = true` 为显式选中的包和架构创建新的任务，包括同输入已有排队或运行任务的情况。

配方依赖支持 Lilac 的 `repo_depends`、`repo_makedepends` 和 `{pkgbase: pkgname}` 分包映射。同批显式重建的依赖先构建；其余依赖优先取最新成功且文件完整的产物。运行时依赖闭包参与下游构建，构建工具依赖只沿当前包的直接构建边加入。调度前固定依赖任务和分包，构建时再校验文件和摘要。Arch 的依赖安装和具体版本约束由 makepkg 与 pacman 校验。

计划指纹用于入队去重。实际派发后，`build_inputs` 保存输入清单及摘要，包含准备后的配方树、PKGBUILD、版本、上游观测值、架构、执行配置和实际依赖文件摘要。分包有自己的文件摘要，Arch 包可额外记录 `.BUILDINFO` 摘要。同输入的两次构建可以产生不同的文件摘要，差异写入构建日志。外部源码和滚动系统镜像要由配方或部署固定版本，`build_environment` 可记录工具链或镜像世代。

## 调度与恢复

每个仓库和架构独立调度。调度器优先处理关键路径上的就绪任务，先检查在线状态、构建 profile、空闲槽位及配置的资源限制，再用近期成功耗时和负载估计完成时间。无历史样本时采用可配置的乐观估计，新 Worker 在池内先执行一个采样任务。队列、Worker 状态或依赖结果变化后重新选择。这个策略是动态启发式，日志记录估计值与实际耗时，供后续调参。

任务状态经 `queued` 进入 `running`，再进入 `success`、`failed` 或 `cancelled`。依赖失败的后续任务标记 `skipped`，错误列出阻塞任务。SSH 传输失败可有限重试，编译失败由构建策略处理。重启时保留已排队任务，将上次仍运行或取消中的任务登记为 `interrupted`。调度和发布日志分别记录决策与错误。

## 安全边界与三角色权限

每个仓库状态目录在首次启动时生成三枚独立 Bearer 令牌（均使用恒定时间哈希比对）：

- **`admin`（`token`）**：拥有完整读写和管理权限，可发起正式构建/批次、同步 Git、发布/回滚镜像、取消/重试任务、暂停/恢复节点、执行磁盘 GC 以及编辑配方。
- **`agent`（`agent-token`）**：面向 AI 协作者或受限自动化，允许所有只读查询接口，写操作严格限定在 `POST /api/v1/recipes/{pkg}/{file}`（保存/丢弃草稿、触发不可发布的隔离试构建）和 `POST /api/v1/check/{pkg}`（上游版本检查）；请求其他写接口返回 HTTP 403。
- **`reader`（`reader-token`）**：严格只读，仅可访问 `GET` 查询接口；非 `GET` 请求返回 HTTP 401。

`kiln mcp` 默认使用 `reader-token`（或 `reader_file`），仅暴露只读工具；开启 `--allow-trial`（或 `mcp_allow_trial = true`）后自动切换至 `agent-token`（或 `agent_file`），解锁草稿与试构建工具，隔离 AI 代理与正式发布路径。

## 结构化失败诊断与阶段标记

执行器、原生构建器与分布式代理在日志关键节点输出 `==> [kiln:stage=<stage>]` 标记（如 `prepare`、`deps`、`build`、`upload`、`requeue`），同时也兼容识别 `makepkg` 标准阶段行（`fetch`/`verify`/`extract`/`pkgver`/`prepare`/`build`/`check`/`package`）。

[diagnosis.rs](../src/diagnosis.rs) 对任务日志尾部（最多 128 KiB）先剥离 ANSI CSI/OSC 转义序列，再结合任务状态和错误文本提取结构化 `analysis`：包含兼容旧版的 `code`、细粒度 `category`（如 `DEPENDENCY_MISSING`、`CHECKSUM_MISMATCH`、`SIGNATURE_FAILED`、`SOURCE_FETCH_FAILED`、`PATCH_FAILED`、`COMPILE_ERROR`、`TEST_CHECK_FAILED`、`PACKAGE_ERROR`、`OOM_KILLED`、`TIMEOUT`、`VERSION_MISMATCH`、`ARCH_UNSUPPORTED`、`TRANSPORT_ERROR`、`HOOK_UNSUPPORTED`、`DEPENDENCY_FAILED`、`SERVER_RESTART`）、命中阶段 `stage`、精简 `summary`、`missing_dependencies`、`failed_files`、错误上下文 `error_excerpt` 以及 `suggested_actions`。Kiln API、独立 Builder API、`kilnc diagnose` 与 Web 控制台共用同一套诊断引擎。

## 保留策略与磁盘 GC

[gc.rs](../src/gc.rs) 根据 `[retention]` 配置执行安全清理（支持 `--dry-run` 预览及 `interval_hours` 定时后台清理）：

- **Kiln 仓库状态**：对每个架构始终保留活跃任务（`queued`/`running`/`cancelling`）、已发布任务、每包最近一次成功任务、每包最近 `jobs_per_package`（默认 20）条任务及其 `job_inputs` 引用的依赖任务；镜像目录始终保留 `mirror/current` 及最近 `releases`（默认 5）个世代；主架构另按 `sources`（默认 10）清理非当前活跃 Git 快照，并清理不被最新 `recipe_versions` 引用的 `prepared/` 目录。
- **`kilnd` 构建器存储**：保留所有活跃任务及最近 `jobs_per_package`（默认 100）条已结束任务目录，并保留活跃与保留任务引用的 Blob；超过 `blobs_days`（默认 14 天）的未引用 Blob 会被回收。

## 发布与状态目录

自动构建成功后进入该架构的发布检查。手动构建由管理员确认。发布时，运行时依赖必须出现在当前镜像中，人工确认时也可以先发布同批次中所依赖的包。发布器保持镜像世代和当前包清单，校验生成的索引、签名和文件后切换 `mirror/current`。同名 Arch 包的内容发生变化时，发布拒绝覆盖。未发布的产物可以作为后续构建输入。

~~~text
<repo-state>/
  kiln.db                       主架构任务、仓库批次、配方版本和草稿
  token                         仓库管理员令牌（admin）
  agent-token                   AI 协作者令牌（草稿与试构建）
  reader-token                  仓库只读令牌（reader）
  sources/                      已同步的 Git 快照
  prepared/                     准备后的配方文件
  jobs/<id>/{source,log,out}      任务输入、实时日志和未签名产物
  logs/{manager,scheduler,publish}.jsonl
  logs/updates/<batch>/<pkgbase>
  mirror/current                当前发布世代
  targets/<arch>/               附加架构的独立数据库、任务、日志和镜像
~~~

当前执行器支持已配置的本地或 SSH Worker。槽位预算和暂停操作作用于对应仓库及架构的池。多个池共用物理节点时，配置各池的预算应考虑节点总容量。单个常驻 Worker 每次接收一个任务。

[工作流和接口](workflows.md)

[独立构建器和 HTTP API](builder.md)
