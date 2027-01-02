# Kiln

用 Rust 编写的 Arch Linux 构建服务。`kiln` 提供配方同步、构建管理、Web 控制台、三角色权限控制、MCP 工具服务、磁盘保留 GC 和 pacman 仓库发布。`kilnd` 提供支持多任务类型、分布式拉取 Worker 和内置 Web 看板的独立构建服务，`kilnc` 是它的命令行客户端。

- [独立构建服务 kilnd、客户端 kilnc 与 HTTP API](docs/builder.md)
- [独立镜像构建服务与 kilnc image 客户端](docs/image-build.md)
- [模块设计与数据模型](docs/architecture.md)
- [配置、定时构建、手动构建和发布流程](docs/workflows.md)

## 本地试用

在 Linux 上安装 Rust、C 编译器、tar 和 coreutils，进入项目根目录运行以下命令。

```sh
cargo build --locked --release
./target/release/kiln serve demo.toml
```

访问 http://127.0.0.1:8787 ，从另一个终端用 `cat state/demo/token` 获取管理令牌。AI 协作令牌（草稿编辑、试构建、检查上游）位于 `state/demo/agent-token`，只读令牌位于 `state/demo/reader-token`。选择 hello，调度器会先归档 base-demo。演示模式只生成 tar.gz。所有相对路径从进程工作目录解析。

[配方示例仓库](https://github.com/xiaohuirong/demorepo) 的 packages 目录包含实际 PKGBUILD 和 lilac.yaml。安装其中的 kiln 包后可编辑 /etc/kiln/server.toml 并启动 kiln.service。默认示例使用 127.0.0.1:8787，令牌在 /var/lib/kiln/demo 下。服务不会在安装时自动启动。

## 构建配置

使用 Arch 原生 devtools 和独立 chroot 的部署步骤见 [Clean Chroot Worker](deploy/native/README.md)。本地与 SSH Worker 都可使用此模式。仓库内依赖通过 lilac.yaml 的 repo_depends、repo_makedepends 声明，使用 -I 注入当前工作副本。

```toml
name = "example"
source = "/srv/kiln/packages"
state = "/var/lib/kiln/example"
builder = "arch"
listen = "127.0.0.1:8787"
workers = 1
rootfs = "/srv/kiln/rootfs"
mirror_dir = "/srv/mirrors/archlinux"
# network = ["kiln"]
# signing_key = "GPG fingerprint"
```

- source 指向现有配方目录，每个包一个子目录。用 `kiln scan server.toml` 检查配置。单仓库可以沿用原有配置。一个服务也可以用 `[repositories.<仓库>]` 管理多个仓库，每个仓库使用独立的 state 和访问令牌。各仓库可配置多个构建架构。
- 可选 `git_url`、`git_path` 和 `interval`（秒）用于定时同步 main 分支。首次同步建立基线，之后 `build_changes = true` 会处理变更目录。定时任务检查 `watch` 指定的包，省略 `watch` 时检查仓库里的受管包。用 `check_updates = false` 关闭定时 nvchecker 检查，用 `update_threads` 配置并行更新数。
- arch 模式使用管理员准备的 Arch rootfs、bubblewrap 和 makepkg。mirror_dir 指向本地官方镜像，需有 core、extra、pool 目录。仅提供构建所需的系统文件、公开密钥环和 pacman 数据库，切勿向构建环境提供私钥。默认隔离网络，加入 network 的包共享宿主网络。未设置 rootfs 时调用对应的 devtools 构建命令。
- 在主配置的 `compat` 列表开启 Lilac Python 更新钩子，需要本地 `rootfs`、`mirror_dir`、Python 和 updpkgsums。管理器在隔离工作区更新 PKGBUILD、本地文件和 VCS 版本。配置 `git_url` 时，服务账号用已有 Git 凭证将配方变更提交并推送到 main，再排队构建。可用 `git_author`、`git_email` 指定提交者。配方上游冲突记录在更新日志中。钩子自身的 AUR 写回仅记录日志。插件模式 `builder = "plugin"` 以服务账号执行受信的绝对路径 `plugin`，依次传入包名、架构和输出目录。
- 管理员可发布构建产物。Arch 发布需 GnuPG、repo-add、bsdtar 和 signing_key。验证成功后切换镜像快照，可在控制台重新激活历史版本。公开路径为 /mirror/仓库名/架构/。
- 配置加载执行严格 Schema 校验，未知配置项会报错并给出拼写相近的键名提示。可用 `[retention]` 配置保留策略（`jobs_per_package`、`releases`、`sources`、`blobs_days`、`interval_hours`），开启定时或在控制台 / API / CLI 中手动执行磁盘垃圾回收（GC）。
- 原生 Clean Chroot 构建器支持根用户只读策略文件 `/etc/kiln/native-policy.toml`（root 拥有且不可组/全局写），可自定义 `chroots_dir`、`jobs_dir`、`qemu_tools_dir`、`runner_user`、`build_user`、各架构 `[arches.<arch>]`（`pacman_conf`/`makepkg_conf`）及 `[profiles]` 命令映射。

## 运维命令

```sh
kiln config-check server.toml                # 严格校验配置 Schema（含拼写建议）
kiln doctor server.toml [--json]             # 检查配置、依赖工具、rootfs、签名与 nvchecker
kiln gc server.toml [REPO] [--dry-run]       # 清理过期任务、历史快照、旧源码与未引用缓存
kiln init-worker ./worker-dir                # 生成 worker.toml 模板与 qemu-user 辅助脚本
kilnd doctor [-c FILE] [--worker] [--json]   # 检查独立构建服务端或 Worker 环境
kilnd gc [-c FILE] [--dry-run] [--keep-jobs N] [--blobs-days N]
kilnd agent -c worker.toml                   # 启动分布式出站拉取式构建代理
```

## Web 控制台与独立构建器

Kiln 控制台提供「总览队列」（跨架构队列统计、活跃/失败/未发布筛选与软件包 × 架构状态矩阵）、「构建记录」（含结构化失败诊断卡片与「构建输入与溯源」折叠面板）、「配方仓库」、「构建节点」、「批次与日志」（批次详情与 `manager`/`scheduler`/`publish` 服务日志）和「Lilac 兼容性」视图，并支持 `#arch=...&page=...&pkg=...&job=...` URL 深度链接。

`kilnd` 内置 Web 看板（访问 `GET /`），提供任务队列、实时日志、结构化诊断、Worker 暂停/恢复和存储 GC 操作。独立构建器支持多任务类型（`arch-pkg`、`.qcow2`/`.iso` 等 `image` 构建、`custom` 自定义驱动），既可连接本地 Unix 套接字 Worker，也可通过 `kilnd agent -c worker.toml` 接入跨网段的分布式出站拉取 Worker。详见 [独立构建器文档](docs/builder.md)。

## 接口与远程执行

HTTP API 位于 /api/v1，使用 Bearer 令牌并划分三类角色：`token`（`admin`，完整管理权限）、`agent-token`（`agent`，仅允许读取状态、保存/丢弃配方草稿、发起不可发布的试构建及检查上游版本）、`reader-token`（`reader`，严格只读）。常用查询接口包括 `GET /overview`、`GET /jobs`、`GET /jobs/ID/log`、`GET /jobs/ID/diagnosis`、`GET /plans/包名`，以及 `POST /gc` 触发清理。`POST /jobs` 接受 `{"package":"hello"}`。发布、取消、重试、节点控制与 GC 均需管理员令牌。

运行 `kiln mcp CONFIG [REPOSITORY]` 可通过标准输入输出提供 19 个只读 MCP 工具（连接本地回环服务，使用 `reader-token` 或 `reader_file`）。添加 `--allow-trial`（或在配置中设 `mcp_allow_trial = true`）后，MCP 自动改用 `agent-token`（或 `agent_file`），额外开放 `save_draft`、`discard_draft`、`trial_build`、`check_upstream` 四个安全协作工具，让 AI Agent 在不触碰 Git `main` 和不发布产物的前提下完成诊断与试构建验证。

远端安装同架构的 Kiln 和 /etc/kiln/worker.toml，参考 deploy/worker.toml。调度端设置 node 为已验证 SSH 主机名。用户级安装可用 `python deploy/send-worker.py user@host`，需设置 user_worker=true。该脚本上传 target/release/kiln，目标主机必须能执行该二进制。使用独立低权限账号和受限 SSH 密钥。远端没有动态节点发现或自动故障迁移。

## 测试与安全

```sh
cargo fmt --check
cargo clippy --locked -- -D warnings
cargo build --locked
python tests/git.py
python tests/ui.py
python tests/smoke.py
python tests/platform_upgrades.py
```

测试需要 Python、Git、Node.js、nvchecker、GnuPG、tar、bsdtar 和 repo-add。tests/production.py 需要预先准备的 rootfs 和本地镜像。tests/live.py 会访问真实外部系统，SSH 模式通过 KILN_SSH_NODE 指定主机。

仅为信任的配方和维护者部署。HTTP 服务没有内置 TLS，远程访问应使用受保护的 HTTPS 入口。日志没有自动脱敏，令牌和签名私钥不要放入仓库。内置执行器和发布器共享服务账号，单独部署的原生 Worker 使用独立账号。当前版本不适用于不受信任的多租户构建。

## 配方仓库

登录后进入「配方仓库」，搜索包名并选择文件。支持包目录第一层、文件名符合 Kiln 命名规则的 UTF-8 普通文本，单文件上限 128 KiB。反向代理的请求体上限建议设为 1 MiB，以容纳 JSON 转义。

管理员和 AI 协作者（`agent-token`）可以保存共享草稿、预览差异和试构建。草稿在 SQLite 中持久化，保存不会修改 Git 快照或触发构建。试构建仅将当前文件的草稿加入任务快照，其他文件与依赖取自当前仓库。试构建不能发布，日志对只读账号可见。配方会执行代码，只允许受信任的管理员或受控代理操作。

对于配置了 HTTPS GitHub 源并已同步的实例，可通过安全上下文中的「提交到 GitHub」写入 main。浏览器使用临时输入的仓库 Contents 读写令牌直接请求 GitHub，提交时检查远端文件版本。成功后请求 Kiln 同步，由 build_changes 决定是否启动正式构建。同步失败时请先核对远端记录。若出现冲突，先复制草稿，再丢弃并基于最新版本重新编辑。

- GET `api/v1/recipes/{pkg}` 列出文件。
- GET `api/v1/recipes/{pkg}/{file}` 返回仓库内容。管理员另可读取草稿、冲突标志和 etag。
- POST 到同一文件路径，传入 `{"etag":"…","text":"…"}` 保存草稿，或传入 etag 和 action（build 或 discard）试构建或丢弃。过期写入返回 HTTP 409。

运行 `cargo build` 后执行 `python tests/recipes.py` 和 `python tests/editor_browser.py`。浏览器测试需要 Firefox，使用临时配置和模拟的 GitHub 请求。

## 多架构与常驻 Worker

一个 `kiln serve` 进程可以同时调度本地和远程构建。主配置保留本机架构，在配置文件末尾添加目标表。每个架构可以配置单个节点或 Worker 池。各架构共用 Git 快照、配方、草稿和访问令牌。任务队列、日志、产物和镜像按架构隔离。旧版附加架构草稿会在启动时合并，冲突时保留共享版本，原始记录可从目标数据库的 legacy_drafts 表恢复。同步和定时检查共享更新结果，参与构建的架构各自做依赖解析和任务调度。

```toml
[targets.aarch64]
builder = "arch"
node = "arm-builder"
user_worker = true
daemon_worker = true
workers = 1
timeout = 95
probe_interval = 180
# prefix_map = { extra-x86_64 = "extra-aarch64" }
```

同一份 PKGBUILD 可以声明 `arch=(x86_64 aarch64)`，与架构无关的包可声明 `arch=(any)`。进入配方仓库后，在试构建按钮旁选择构建目标。可用 prefix_map 将旧 Lilac 配方中的构建前缀映射到目标节点的配置。此映射不会改写 PKGBUILD 或绕过 makepkg 的架构校验。

节点名是 Kiln 服务账号的 SSH 主机别名。使用独立密钥并固定主机公钥。远端安装同一源码编译的目标架构二进制到 ~/.local/lib/kiln/kiln。在 ~/.config/kiln/worker.toml 中使用实际用户的绝对路径，将配置目录权限设为 0700。

```toml
rootfs = "/"
timeout = 55
socket = "/home/alarm/.config/kiln/worker.sock"
light = true
```

配置 socket 后，`kiln worker` 会常驻并监听本地 Unix 套接字，每个守护进程同时处理一个任务。省略 socket 时保留原有标准输入输出模式。SSH 使用 `kiln worker-connect` 转发任务，`kiln worker-status` 读取守护进程的采样数据。无需开放额外 TCP 端口。可参考 deploy/arm-light.sh 为专用公钥配置 restrict 和强制命令。

四核树莓派示例见 deploy/kiln-worker-light.service。复制到 ~/.config/systemd/user 后执行 `systemctl --user enable --now kiln-worker-light.service`，需要退出登录后仍运行时启用 loginctl enable-linger。该示例绑定 CPU 2，CPU 配额为单核 25%，每进程地址空间上限 192 MiB。light 模式要求温度低于 68 °C、一分钟负载低于 1.5、可用内存大于 768 MiB。仅适用于轻量离线任务，依赖必须已就绪。

在「构建节点」中查看本地和远程状态，管理员可探测、暂停和恢复。暂停设置持久化，正在执行的任务继续，未开始的任务保持排队。远程自动探测由 probe_interval 启用，单位为秒。探测失败时暂停派发，探测恢复后继续。节点 API 为 GET `api/v1/nodes` 和 POST `api/v1/nodes/{arch}/{probe|pause|resume}`。附加架构的任务 API 以 `targets/{arch}/` 为前缀。镜像统一使用 `mirror/$repo/$arch/`，可直接作为 pacman 的 Server 路径。

### Lilac 迁移检查

在控制台打开「Lilac 兼容性」，可查看当前配方的更新源、依赖计划和配置异常。设置 `lilac_report` 可以附加只读的全量参考清单。详见[配方类型、统计和异常清单](reports/lilac.md)。使用 `kiln audit CONFIG` 可在本地检查单个包目录集合。

`rebuild_dependents = true` 启用 `update_on_build` 的仓库内后续构建。已支持该仓库使用的 `pkgbase` 规则。`managed: false` 会跳过自动更新。上游观测值写入配方版本记录。新版本钩子采用第一条更新规则的版本，构建规则按各架构的 Worker 配置执行。

本地和 Worker 两端均需显式配置 `profiles` 才可使用 `multilib`、`archlinuxcn-x86_64`、`archoream-x86_64`。这些前缀要求目标机安装对应的 devtools 命令和可信仓库密钥。当前服务仅启用默认 extra。形如 `GOPROXY=https://goproxy.cn` 的现有配方参数只作用于当前构建副本。


## 批次、发布与产物指纹

网页可以选多个包和架构。手动构建会重新检查所选配方，并强制构建选中的包和架构。也可以通过 `POST /api/v1/batches` 提交多个包和架构，例如 `{"packages":["lib","app"],"architectures":["x86_64","aarch64"],"force":true}`。任务依赖失败时，受影响的下游任务会显示依赖错误。

`force` 在构建管理器入队时生效。`force: true` 为选中的包和架构创建新任务，跳过历史成功复用、同输入任务合并、失败重试、产物丢失和首次构建策略。未选中的依赖按常规复用，缺失的依赖仍需构建成功。传入 `force: false` 按常规策略决策。单包接口 `POST /api/v1/jobs` 也接受此布尔字段。

定时和 Git 变更触发的构建默认自动发布。可在主架构或目标架构设置 `publish = "manual"`。手动构建的产物在控制台确认后发布。相同输入的编译失败默认保留失败记录，可设 `retry_failed = true` 允许后续巡检重试。缺产物和首次构建默认允许排队，分别由 `rebuild_missing` 和 `build_new` 控制。Arch 发布仍需要配置签名密钥。

每个架构可为调度器配置多个已验证的节点。常驻 Worker 的每个节点提供一个槽位。以下是主架构配置示例，附加架构可以使用 `targets.aarch64.worker_pool` 和 `targets.aarch64.scheduler`。

```toml
[scheduler]
default_seconds = 60
exploration_factor = 0.65
sample_interval = 30
load_weight = 0.15
transport_retries = 1

[worker_pool.local]
workers = 2

[worker_pool.build01]
node = "build01"
user_worker = true
daemon_worker = true
min_memory_mb = 2048
max_load = 6.0
```

调度和发布日志写入架构状态目录的 `logs/scheduler.jsonl` 和 `logs/publish.jsonl`，配方更新日志写入主状态目录的 `logs/updates/<批次号>/`。

`GET /api/v1/jobs/{id}/inputs` 可读取已派发批次任务的输入清单和 SHA-256。输入包括完整配方目录、PKGBUILD、已解析版本、观察到的上游版本、架构和锁定的仓库内依赖包摘要。可设置 `build_environment` 标记 Worker 的工具链或镜像世代。外部下载和滚动镜像仍需要由配方或部署固定版本。每个未签名分包另有独立文件摘要，`GET /api/v1/jobs/{id}/artifacts` 会检查文件是否存在且摘要匹配。同一输入的重建差异会记入任务日志。同名的 Arch 包内容不同会阻止覆盖发布。
