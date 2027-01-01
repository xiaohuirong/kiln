# 独立构建器

`kilnd` 是独立构建服务端，`kilnc` 是它的命令行客户端。同一个服务可以同时调度本地 Unix 套接字 Worker 与跨主机出站拉取式分布式代理（`kilnd agent`），支持多架构（如原生 `x86_64`、QEMU static `aarch64` 或远端 ARM 节点）和多任务类型（`arch-pkg`、`image`、`custom` 等）。服务负责接单、Blob 存储、租约与超时重试、日志流、结构化诊断、产物校验下载以及内置 Web 看板。Kiln 可通过 Builder API 使用该服务，并继续管理配方更新、依赖发现和仓库签名发布。

[OpenAPI 3.1 接口规范](builder-openapi.yaml)

## 启动服务

1. `cargo build --locked --release` 生成 `target/release/kilnd`、`target/release/kilnc` 和仓库主管理器 `target/release/kiln`。
2. 用 `kilnd keygen /安全目录/builder.key` 创建客户端密钥；若启用分布式 Worker，可另用 `kilnd keygen /安全目录/worker.key` 创建独立的 Worker 密钥（`worker_key_file` / `worker_key`；未配置时回退使用主密钥）。对外服务使用 HTTPS 入口，把 `public_url` 设置成客户端可访问的完整服务前缀。
3. 从 [示例配置](../packaging/kiln-builder.toml) 填写监听地址、存储目录、密钥路径、Worker 配置以及可选的 `allow_remote_workers`、`lease_seconds`（15–3600，默认 90）、`max_retries`（0–5，默认 1）、`[retention]` 和 `[namcap]`（最低模式防降级策略：`min_mode` 与 `[namcap.profiles]`）。放到 `/etc/kiln-builder/server.toml` 后执行 `kilnd`，也可用 `kilnd -c ./server.toml` 指定配置。静态套接字 Worker 的每个表对应一个并发槽位，可声明 `profiles`、`kinds`（默认 `["arch-pkg"]`）、`labels` 与 `weight`（1–10000，默认 100）。
4. 独立服务既可连接本地 Unix 套接字 Worker（`kilnd worker -c worker.toml`），也可接受远端 `kilnd agent -c worker.toml` 出站注册（未配置静态 `[workers]` 时 `allow_remote_workers` 默认为 `true`）。对使用 sudo 的独立原生 Worker，可在 Worker 配置中设 `native_helper = "/usr/bin/kilnd"`，并在 sudoers 规则中授权 `native-build` 或 `native-build-aarch64` 子命令。
5. 部署前后可用运维子命令自检和清理：
   - `kilnd doctor [-c FILE] [--worker] [--json]`：校验服务端或 Worker 的配置 Schema、依赖工具、套接字、rootfs、QEMU binfmt 和驱动路径。
   - `kilnd gc [-c FILE] [--dry-run] [--keep-jobs N] [--blobs-days N]`：清理过期任务目录与超出保留天数的未引用 Blob。
6. [systemd 单元](../packaging/kiln-builder.service) 和 [服务账号定义](../packaging/kiln-builder.sysusers) 提供部署模板。示例中的 `kiln` 补充组用于访问现有 Worker 套接字。请将实际 Worker 套接字和密钥文件权限配给对应服务账号。

主密钥（`key` / `key_file`）授权提交、取消、日志、诊断、Worker 暂停/恢复、GC 和产物读取；Worker 密钥（`worker_key` / `worker_key_file`）仅能调用 Worker 注册、心跳、领单、拉取 Blob、追加日志、上传产物与上报完成接口。任务会执行构建代码，只向受信客户端和隔离 Worker 分发密钥。URL 依赖由服务端（本地套接字模式）或 Agent（分布式模式）获取，支持 HTTP/HTTPS。服务按 `max_upload_bytes` 限制单个上传与产物文件体积，默认 2 GiB。

## 内置 Web 看板

访问 `kilnd` 根路径 `GET /`（或 `/index.html`）可打开内置单页 Web 看板（无需额外前端服务，输入 Builder API 密钥连接）：

- **Jobs 视图**：按状态或关键字筛选任务，查看任务类型（`kind`）、标签、重试次数、实时增量日志（支持搜索高亮、自动跟随与 `.log` 下载）、结构化失败诊断卡片以及带签名的产物下载链接，支持取消运行中任务。
- **Workers 视图**：展示所有本地套接字与远端 Agent Worker 的架构、模式（`socket`/`remote`）、支持的 `kinds`/`labels`/`profiles`、负载与可用内存，支持一键暂停/恢复接单。
- **维护操作**：支持亮暗主题切换、GC 试运行（Dry Run）与立即执行 GC。

## 多任务类型与通用产物

除默认的 Arch 打包任务（`kind = "arch-pkg"`）外，`kilnd` 支持任意合法任务类型（例如 `image` 用于构建 `.qcow2`/`.iso` 系统镜像、`custom` 用于自定义脚本或工具链构建）：

- **任务提交字段**：在 `POST /api/v1/jobs` 中可指定 `kind`（默认 `arch-pkg`）、`name`（可选展示名，最长 128 字节，自动去除首尾空白并拒绝控制字符）、`tags`（最多 32 个展示/备注标签，单个最长 64 字符，允许字母、数字、`-`、`_`、`.`、`:`、`=`，禁止空白、控制字符与 `/`，按首次出现顺序去重，仅用于展示与列表筛选，不参与 Worker 调度匹配）、`entrypoint`（相对工作目录的入口路径）、`args`（最多 64 个字符串参数）、`env`（最多 64 个大写环境变量，禁止覆盖 `KILN_*`/`PATH`/`LD_PRELOAD`/`LD_LIBRARY_PATH`/`HOME`）和 `labels`（最多 32 个 Worker 路由标签）。非 `arch-pkg` 任务不强制要求 `pkgbuild`，但须至少提供 `files`、`recipe` 或 `entrypoint` 之一，且调度时忽略 `profile`，按 `arch` + `kind` + 全部所需 `labels` 匹配 Worker。
- **Worker 驱动配置**：在 `worker.toml` 中可配置 `kinds = ["arch-pkg", "image"]`、`labels = ["native", "kvm"]`、`[drivers]`（例如 `image = "/usr/local/bin/kiln-image-driver"`，须为绝对路径）或 `allow_custom_entrypoint = true`（仅允许受信任环境直接执行任务上传的 `entrypoint`）。执行驱动时注入环境变量 `KILN_KIND`、`KILN_ARCH`、`KILN_WORK_DIR`、`KILN_DEPS_DIR`、`KILN_OUT_DIR`、`KILN_ARGS`（JSON 数组）及 `KILN_ENTRYPOINT`（如提供），驱动需将产物写入 `KILN_OUT_DIR`。
- **通用产物白名单与 `media_type`**：`arch-pkg` 任务继续要求 `.pkg.tar.zst` / `.pkg.tar.xz` 并校验 `.PKGINFO`。非 `arch-pkg` 任务支持 `.qcow2`、`.iso`、`.raw`、`.raw.zst`、`.raw.xz`、`.img`、`.img.zst`、`.img.xz`、`.tar.gz`、`.tar.zst`、`.tar.xz`、`.efi`、`.vmlinuz`、`.sha256`、`.sig`、`.json`、`.bin` 及 `.pkg.tar.{zst,xz}` 等产物，清单记录 `kind` 与 `media_type`（如 `application/x-qemu-disk`、`application/x-iso9660-image`、`application/vnd.archlinux.package+zstd`）。

## 分布式拉取式 Worker（`kilnd agent`）

跨网络或 NAT 后的构建节点无需暴露 SSH 或监听端口，只需出站访问 `kilnd` 的 HTTPS/HTTP API：

~~~toml
# /etc/kiln-builder/worker.toml
id = "arm-box-1"
arch = "aarch64"
executor = "devtools"          # sandbox | devtools | qemu-user | driver
server = "https://build.example.org"
key_file = "/etc/kiln-builder/worker.key"
kinds = ["arch-pkg", "image"]
labels = ["native", "kvm"]
weight = 100
heartbeat_seconds = 30
poll_seconds = 3
timeout = 1800

[drivers]
image = "/usr/local/bin/kiln-image-driver"
~~~

运行 `kilnd agent -c worker.toml` 后，Agent 执行以下生命周期：

1. 启动时调用 `POST /api/v1/worker/register` 注册能力并获取服务端 `lease_seconds`。
2. 后台线程按 `heartbeat_seconds` 定期调用 `POST /api/v1/worker/heartbeat` 上报资源采样、续约运行中任务租约，并接收暂停状态与取消列表（`cancel_jobs`）。
3. 主循环在未暂停且未触发 `light` 限流时调用 `POST /api/v1/worker/claim` 领取匹配的任务。
4. 通过 `GET /api/v1/blobs/{sha256}` 拉取 PKGBUILD/输入文件与本地依赖，流式调用 `POST /api/v1/jobs/{id}/log/append` 推送日志，完成后用 `POST /api/v1/jobs/{id}/artifacts/upload/{name}` 上传产物并调用 `POST /api/v1/jobs/{id}/complete` 触发服务端校验与定稿。
5. 若 Agent 异常离线导致任务超过 `lease_seconds` 未续约，服务端租约回收线程会按 `max_retries` 自动将任务重新入队（并写入 `[kiln:stage=requeue]` 日志），重试耗尽后标记为 `interrupted`。

## CLI

`kilnc` 默认读取 `$XDG_CONFIG_HOME/kiln-builder/client.toml`。未设置 `XDG_CONFIG_HOME` 时使用 `~/.config/kiln-builder/client.toml`。用户配置不存在时读取 `/etc/kiln-builder/client.toml`。如需显式指定，执行 `kilnc -c ./client.toml workers`。相对的 `key_file` 从客户端配置文件所在目录解析。

~~~toml
url = "http://127.0.0.1:8790"
key_file = "/安全目录/builder.key"
~~~

客户端和服务端都可以在 TOML 中用 `key = "实际密钥"` 替代 `key_file`。`key` 和 `key_file` 必须二选一。使用内联密钥时，请将配置文件权限设为 `0600`。

~~~sh
kilnc help
kilnc help submit
kilnc workers
kilnc submit
kilnc submit --json
kilnc submit --wait --wait-timeout 10m
kilnc submit --arch x86_64 --arch aarch64 --namcap warn --json
kilnc submit --pkgbuild ./packages/demo --arch aarch64 \
  --name demo-rc --tag release --tag nightly \
  --file scripts/helper.sh \
  --dep ./libfoo-2-1-aarch64.pkg.tar.zst \
  --dep https://mirror.example.org/libbar-1-1-any.pkg.tar.xz
kilnc submit --kind image --arch x86_64 --entrypoint build.sh --arg --qcow2 --label kvm --tag vm
kilnc list
kilnc list --status failed --arch aarch64 --tag release --limit 20
kilnc --json list
kilnc status 17
kilnc status 17 --verbose
kilnc diagnose 17
kilnc logs 17 --tail 200
kilnc logs 17 -f
kilnc wait 17 18 --timeout 5m
kilnc attach 17
kilnc cancel 17
kilnc download 17 --output ./out
kilnc download 17 --output ./out --json
kilnc gc --dry-run
~~~

`kilnc --help` 查看命令总览，`kilnc 命令 --help` 查看该命令的参数和示例。帮助和 `kilnc --version` 可在配置前使用。

`list`、`status`、`cancel`、`wait`、`diagnose`、`gc`、`workers` 和 `health` 默认显示表格或结构化摘要，`submit` 默认输出任务 ID，`download` 默认逐行输出本地文件路径，`logs` 默认非阻塞输出最近 200 行日志，`attach` 从指定偏移持续输出实时日志。`list`、`status` 与 `wait` 均展示任务 `name`（`list`/`status` 同时展示 `tags`；历史无 `name`/`tags` 的旧任务在 JSON 中分别返回 `null` 与 `[]`，表格中显示 `-`）。脚本可加 `--json` 获取稳定的结构化 JSON（适用于 `submit`、`download`、`logs` 快照、`wait`、`list`、`status`、`cancel`、`diagnose`、`gc`、`workers`、`health`；`logs -f` 不可与 `--json` 同用）。

`status ID` 的表格默认折叠产物下载链接（不直接打印访问签名 token），仅在存在 `namcap` 检查结果时显示一行紧凑状态摘要。如需浏览器直接打开或分享下载链接，可使用 `status ID --verbose` 或 `status ID --json` 获取包含访问签名的完整链接。新完成的 Arch 包可通过 `status ID --verbose` 查看 `.PKGINFO` 与 `namcap` 完整摘要（全部文本经控制字符转义清洗），`status ID --json` 将摘要分别放在 `artifacts[].pkginfo` 与顶层 `namcap`。

`submit` 在标准输出默认返回任务 ID；加 `--json` 返回 `{"id", "arch", "kind", "status", "url", "name", "tags"}` 结构化 JSON；加 `--wait` 可在提交后静默等待任务结束（可配合 `--wait-timeout <DURATION>`，退出码与 `wait` 保持一致；与 `--json` 组合时输出终态或超时快照任务 JSON）。每个 `--dep` 可以是本地文件、URL，或者 `文件名=URL`。可用 `--kind` 指定任务类型（默认 `arch-pkg`），用 `--namcap <off|warn|strict>` 指定 Worker 侧 Arch 包 `namcap` 检查模式（仅支持 `arch-pkg`，非法值或非 `arch-pkg` 传入 `warn`/`strict` 会在上传任何 Blob 前以退出码 `2` 拒绝；未显式传入时默认 `off` 或继承服务端/Profile 最低模式策略，显式低于策略下限时服务端返回 HTTP `400` 拒绝降级），用 `--name` 显式指定展示名（未指定时，对 `arch-pkg` 优先读取 `pkgbase`，其次取首个 `pkgname`，若 PKGBUILD 中无可用名称则回退上传目录名或 `--directory` 末段且不阻断提交；非 `arch-pkg` 未指定 `--name` 时为 `null`），用 `--tag`（可重复，允许字母、数字、`-`、`_`、`.`、`:`、`=`，单个最长 64 字符，最多 32 个）附加展示/备注标签（与用于 Worker 路由匹配的 `--label` 严格隔离），用 `--entrypoint`、`--arg`（可重复）传递非打包任务入口与参数，用 `--label`（可重复）要求匹配 Worker 标签，用 `--profile` 指定 Arch 构建配置，用 `--timeout` 指定构建超时秒数。`list` 支持 `--status`、`--arch`、`--tag`（可重复，按 AND 语义过滤）、`--limit`（1–100，默认 50）与 `--before ID` 组合筛选和游标分页，服务端先按筛选条件过滤再应用游标与分页。

重复传入 `--arch` 会按参数顺序为各架构创建独立任务。每个 `--arch` 接受一个架构，重复架构和多架构搭配 `--profile` 会在上传前报错。在上传任何 Blob 前，客户端先检查全部架构的本地输入。客户端分别解析各架构的 `source_<arch>`，同一命令内按内容哈希复用 Blob。每个任务使用独立的幂等键，再次执行命令会创建新任务。多架构共用一份 `--dep` 列表，客户端会在 stderr 提醒确认依赖适用于所有目标。

多架构文本输出每行是一个受理成功的任务，格式为 `<arch><TAB><id>`。加 `--json` 时，一旦开始提交，标准输出会收到一个完整的 `{"jobs":[...], "errors":[...]}` 对象。`jobs` 包含各架构的任务 ID、状态和回执信息，`errors` 各项含 `arch` 和 `error`。提交失败也会写入 stderr，已受理的任务继续执行，任一提交失败时退出码为 `1`。本地检查失败时标准输出为空。

多架构 `--wait` 在所有提交尝试后轮询已受理的任务，共用一个 `--wait-timeout` 时限，即使部分提交失败也继续等待。文本模式仍输出受理任务 ID，等待失败写入 stderr。JSON 模式在等待结束后输出同一对象，更新 `jobs` 中的任务状态，并附加 `timed_out` 和 `unfinished` 字段。查询失败时附加 `wait_error` 并保留受理回执。查询失败退出码为 `2`，超时为 `124`，其他提交或构建失败为 `1`。

`logs ID [--tail N] [-f|--follow]` 默认非阻塞读取任务日志末尾 `N` 行（默认 200 行，服务端单次尾读上限 1 MiB）并立即退出，无论任务处于运行中还是终态都不阻塞；支持 `--tail 0 -f` 从当前日志末尾开始跟随；加 `-f` / `--follow` 时先读取尾部快照并取得服务端返回的精确字节偏移 `next_offset`，再无缝续读至任务结束。`attach --offset 字节数` 从指定字节位置持续跟踪日志。

`wait ID... [--timeout DURATION] [--json]` 静默轮询一个或多个任务（自动对重复 ID 去重）直至全部到达终态，随后输出简洁汇总表（含 ID、名称（无名称显示 `-`）、终态、架构、耗时及失败错误）或结构化 JSON（含 `ok`、`timed_out`、`unfinished`、`jobs`、`summary`）。`Ctrl-C` 仅退出本地等待，不会取消远端任务。`--timeout` 支持纯整数秒（如 `120`）或带单位时长（`ms`/`s`/`m`/`h`，如 `500ms`、`30s`、`5m`、`1h`、`1m30s`），最大上限 `365d`（`31536000s`）。退出码固定为：`0`（全部任务为 `success`）、`1`（存在任意非成功终态如 `failed`/`cancelled`/`interrupted`）、`124`（等待超时，并在 stderr 列出未完成任务 ID；加 `--json` 时仍向 stdout 输出完整状态汇总 JSON）、`2`（参数错误、未知任务 ID、认证失败或服务端查询错误，此时 stdout 为空）。

等待时限覆盖首次查询、后续轮询请求和轮询间隔。超时时，`jobs` 保留截止前取得的最新状态，`unfinished` 包含全部未完成 ID（包括尚未取得状态的任务），`summary.total` 统计去重后的所有任务。超时只结束本地等待，远端任务继续运行。`submit --wait` 在提交受理后开始计时，超时且尚未取得查询结果时，`--json` 输出提交回执并标记 `timed_out` 为 `true`。

`download --artifact 文件名` 获取单个产物，CLI 在写入目标之前检查服务提供的 SHA-256；加 `--json` 待全部产物校验落盘后一次性输出 `{"id", "output", "artifacts": [...]}`（每项含 `name`、`path`、`size`、`sha256` 等），若部分下载失败仅向 stderr 报错并以非零码退出，不会向 stdout 输出半截 JSON。`diagnose ID` 输出失败分类、阶段、缺失依赖、建议操作与错误片段；`gc [--dry-run]` 触发服务端旧任务与未引用 Blob 清理。

`submit` 默认读取当前目录的 `PKGBUILD`，目标架构默认使用客户端架构。可用 `--arch` 指定其他架构，`--pkgbuild` 接受相对或绝对的文件路径和目录路径。客户端用 Bubblewrap 和 Bash 在无网络的只读环境中读取 `pkgbase`、`pkgname`、`source`、目标架构的 `source_<arch>` 及顶层 `install`、`changelog`。声明的本地文件会一并上传。仅在构建函数中引用的辅助文件，可用可重复的 `--file` 添加，路径相对于 PKGBUILD 所在目录。`--dep` 仍用于安装构建依赖包。Worker 负责下载源码并执行 makepkg，包括配方的 `pkgver()`。

也可以在服务端 `[recipe_sources]` 登记配方 Git 仓库，然后提交 `--source demorepo --revision 完整提交哈希 --directory packages/包名`。Builder 从指定提交取配方文件，并以本次上传的 PKGBUILD 和附带文件覆盖同路径的内容。

## 固定上游 Git 提交

配方仓库的 `recipe.revision` 用来取得 PKGBUILD 旁的文件。软件源码的 Git 选择器由独立的 `git_sources` 记录，包含展开后的 `source` 字符串、原始 ref 和完整提交哈希。Kiln 更新管理器在更新沙箱中先解析这些选择器，再用固定的提交运行 VCS 版本计算。更新沙箱需要安装 Git，并能访问对应上游。记录会进入配方版本历史和构建指纹。构建时只改工作副本，推回配方仓库的 PKGBUILD 保留原来的分支选择器。

有 `git_sources` 的任务会在 Worker 中把匹配的源码选择器换成 `#commit=...`，并继续跑正常的 prepare、pkgver、build 和 package 阶段。上游移动分支后仍可构建原提交，只要远端仍提供该对象。固定提交取不到，或产物 `.PKGINFO` 的版本与 `expected_version` 不符时，任务失败。签名标签保留 makepkg 的标签与签名验证流程。Git 提交锁定不涵盖非 Git 下载、构建工具链和未固定的间接依赖，也不保证包文件逐字节相同。

## 接口与状态

接口以 `/api/v1` 开头。任务、日志和上传等接口使用 `Authorization: Bearer <key>`，直接下载链接使用 URL 中的产物签名。以 Blob API 上传 PKGBUILD 和本地依赖，使用返回的 SHA-256 来提交任务。多个任务可以引用同一已上传 Blob。可直接传入 HTTP/HTTPS 依赖 URL，可选提供预期 SHA-256。创建任务可带 Idempotency-Key，同一个键和请求体会返回原任务 ID，键已用于其他请求时返回 409。

| 操作 | 方法与路径 |
| --- | --- |
| Web 看板（无认证外壳） | `GET /`、`GET /index.html` |
| 检查服务和 Worker | `GET /health`、`GET /workers` |
| 暂停 / 恢复 Worker | `POST /workers/{id}/pause`、`POST /workers/{id}/resume` |
| 上传一个文件 | `POST /blobs`，请求体为文件字节 |
| 创建任务 | `POST /jobs`，返回 HTTP 202、任务 ID 和状态 URL |
| 列表、详情、诊断 | `GET /jobs?status=<status>&arch=<arch>&tag=<tag>&before=<id>&limit=50`、`GET /jobs/{id}`、`GET /jobs/{id}/diagnosis` |
| 取消 | `POST /jobs/{id}/cancel` |
| 日志 | `GET /jobs/{id}/log?offset=0&limit=65536`、`GET /jobs/{id}/log?tail=200` |
| 产物清单、下载 | `GET /jobs/{id}/artifacts`、`GET /jobs/{id}/artifacts/{name}` |
| 浏览器直接下载 | `GET /downloads/{id}/{name}?token=<签名>` |
| 触发存储 GC | `POST /gc`（可选 JSON：`dry_run`、`keep_jobs`、`blobs_days`） |
| 远端 Worker 注册、心跳与领单 | `POST /worker/register`、`POST /worker/heartbeat`、`POST /worker/claim`（Worker 密钥） |
| 远端 Worker 拉取与回传 | `GET /blobs/{sha256}`、`POST /jobs/{id}/log/append`、`POST /jobs/{id}/artifacts/upload/{name}`、`POST /jobs/{id}/complete`（Worker 密钥） |

日志响应包含起始字节偏移、下一偏移和任务状态。`offset` 模式从指定字节位置分页读取；`tail` 模式（与 `offset` 互斥，单次返回字节上限 `1 MiB`）从日志文件尾反向分块读取最近 `N` 行并在同一文件长度快照边界下返回精确的 `next_offset`，客户端随后可用 `?offset=<next_offset>` 无缝续读而不重复、不漏行。等待构建时，无新内容的日志请求会返回空文本。终态下读到空文本即可关闭跟随。`GET /jobs/{id}/diagnosis` 返回 `id`、`status`、`analysis`（`code`/`category`/`stage`/`summary`/`missing_dependencies`/`failed_files`/`error_excerpt`/`suggested_actions`）和 `job`。API 错误提供 HTTP 状态码和 `error.code`、`error.message`。任务不存在或产物文件缺失返回 404，终态任务不可取消或 Worker ID 冲突返回 409。

任务排队后可立即取消。运行中任务先进入 `cancelling`。支持取消协议的套接字 Worker 和通过心跳收到 `cancel_jobs` 的分布式 Agent 会终止构建。旧 Worker 会完成本次执行，Builder 丢弃该任务的返回产物并将任务记录为取消。重启 Builder 后，排队的任务保留，之前正在执行的任务登记为 `interrupted`。

API 先用 Blob 接口上传本地输入文件，再通过 `files` 提交文件相对路径、摘要和执行权限。通过 `git_sources` 和 `expected_version` 提交源码锁定和版本预期。`GET /health` 在 `features` 中列出 `["recipe_files", "git_sources", "job_kinds", "remote_workers", "diagnosis", "gc", "log_tail", "namcap"]`，客户端在使用对应特性前可先检查能力声明。

产物清单的 `url` 包含单个产物的下载签名。持有完整链接即可下载该文件，无需登录或添加 HTTP 认证头。更换服务端密钥后，已有链接失效，可查询任务取得新链接。设置 `public_url` 时，返回使用该地址的绝对 URL。监听具体 IP 时，缺省地址取实际监听端口。监听通配地址且没有配置公开地址时，返回相对路径，客户端以服务地址为基准解析。

任务详情和单任务产物清单可返回 `artifacts[].pkginfo`。其中 `pkgname`、`pkgver`、`arch`、`pkgdesc` 和 `url` 为字符串，`license`、`depend`、`optdepend`、`provides` 和 `conflicts`（映射自 `.PKGINFO` 中的 `conflict` 键）为按包内顺序保留重复项的字符串数组。包主页位于 `pkginfo.url`，下载链接位于 `artifacts[].url`，`artifacts[].size` 仍是产物文件的字节数。任务列表 `GET /jobs` 与完成回执 `POST /api/v1/jobs/{id}/complete` 省略摘要，旧记录和非打包产物也可能没有该字段。`.PKGINFO` 提取失败、超过 64 KiB 或 5 秒，缺失、重复或无效的核心字段（`pkgname`、`pkgver`、`arch`），以及架构或 `expected_version` 不匹配时，Builder 按 fail-closed 拒绝该产物并使任务失败；仅非核心扩展字段的值无效、超过 2048 字节或列表超过 128 项时，省略该字段并记录告警。

## Worker 侧 `namcap` 产物检查

对 `kind = "arch-pkg"` 任务，可在提交时指定 `namcap` 模式（`off` / `warn` / `strict`，默认 `off`），也可在服务端配置最低模式防降级策略（顺序 `off < warn < strict`）：

~~~toml
# server.toml
[namcap]
min_mode = "off"          # 全局最低模式（off | warn | strict）

[namcap.profiles]
extra-x86_64 = "warn"     # 按 profile 覆盖最低模式
extra-aarch64 = "strict"
~~~

- **执行位置与沙箱隔离**：仅在 Worker 侧（Socket Worker 与 `kilnd agent` 统一覆盖）构建产出 `.pkg.tar.*` 后、上传/回报 `kilnd` 前执行，绝不在 `kilnd` 控制面同步 HTTP 线程、构建 chroot 内或以 `root` 身份运行，也不对 `PKGBUILD` 做无沙箱检查。运行前拒绝符号链接与非常规文件产物及符号链接配置/缓存路径，并通过低权限运行账号 + `prlimit`（内存/文件大小/句柄限制）+ `timeout`（单包 30s、单任务多拆分包总预算 120s）+ 独立进程组强杀 + 断网只读 `bwrap`（`--unshare-all --die-with-parent --new-session --cap-drop ALL --clearenv --setenv TMPDIR /tmp --size 268435456 --tmpfs /tmp`）只读挂载目标 chroot 的 `/var/lib/pacman`、`pacman.conf`、`makepkg.conf`、`/etc/ld.so.cache` 与单个产物路径，并以 `--` 分隔参数调用 `namcap`。`aarch64` 复用宿主机原生 `namcap` 并只读绑定 ARM chroot 的 `/var/lib/pacman` 与 `/etc/ld.so.cache`，无需 QEMU。同架构任务可回退到宿主机上符合类型要求的非符号链接路径。跨架构任务缺少目标缓存时，`warn` 记录原因并继续，`strict` 阻断；目标配置目录缺失时省略该挂载。
- **模式与 fail-closed 语义**：`namcap` 检出 `E:` 或解析错误时退出码仍可能为 `0`，因此 Worker 按行解析 `E:` / `W:` / `I:` 并检测非 0 退出码、Python traceback 与 `Error:` 行。`warn` 模式下检出错误、工具缺失（`skipped`）、超时（`timeout`）或执行异常（`error`）均仅记录结构化摘要并放行构建；`strict` 模式下检出任一 `E:` 或上述任意异常均在上传产物前直接阻断（任务标记 `failed`、`artifacts = []`），但保留日志与 `namcap` 摘要便于排查。
- **日志、诊断与摘要边界**：日志用 `==> [kiln:stage=namcap]` 和 `==> [kiln:stage=namcap:end]` 标记检查区块，原始输出按 UTF-8 字符边界截断在 256 KiB 内。结构化 `namcap` 摘要包含 `mode`、`status`（`passed`/`warnings`/`failed`/`skipped`/`timeout`/`error`）、`error_count`、`warning_count`、`info_count`、`truncated` 与 `messages`（优先保留 `E:`，再保留诊断与 `W:`/`I:`，最多 64 条、单条最长 512 字节，严守 Socket 16 KiB 单帧上限且保留完整计数）。服务端在 `POST /api/v1/jobs/{id}/complete` 与 Socket 通道均做严格白名单和边界校验，拒绝畸形、超限或含控制字符的摘要；仅单任务详情（`GET /api/v1/jobs/{id}`、`GET /api/v1/jobs/{id}/diagnosis`、`kilnc status --verbose`/`--json`）返回 `namcap` 摘要，`GET /api/v1/jobs` 列表与 `POST /api/v1/jobs/{id}/complete` 响应均省略以保护 8 MiB 客户端预算。诊断读取最近 512 KiB 日志，并根据任务模式及 Worker 摘要隔离 namcap 区块。`strict` 检查失败归类为 `NAMCAP_FAILED`（`stage = "namcap"`）。启用 namcap 的 Socket 任务在接收产物时记录 `transfer` 阶段，断连归类为 `TRANSPORT_ERROR`。

## 目录与 Kiln 接入

~~~text
storage/
  builder.db
  blobs/<sha256>
  jobs/<id>/
    build.log
    artifacts/<package>
~~~

SQLite 保存架构、分配的 Worker、时间、状态、错误和摘要。可用 `database` 指定独立数据库路径。日志与产物均按任务保存在配置的 `storage` 目录下。未成功的任务没有可下载的产物。

Kiln 仍配置 `builder = "arch"`。添加以下表即可改走 Builder API。附加架构可继承该配置，也可以指定另一个 Builder。

~~~toml
[builder_service]
url = "http://127.0.0.1:8790"
key_file = "/etc/kiln-builder/key"
# Or replace key_file with key = "..."
# recipe_source = "demorepo"
# recipe_path = "packages"
# labels = ["native"]
# kind = "arch-pkg"
~~~

Kiln 上传准备好的 PKGBUILD 和已锁定的仓库包，可选提交配方 Git 来源。Builder 自己取源码并构建。Kiln 代理日志，转发取消，校验并取回包文件。Kiln 的任务详情把包名和 Builder 任务 ID 记录在 `builder_jobs`。测试可运行 `cargo build --locked && python tests/builder.py`。

附加架构会继承主仓库的 `[builder_service]`，也可配置各自的地址。对于同机的 systemd 服务，可为 `kiln.service` 添加 `LoadCredential=builder-key:/etc/kiln-builder/key`，并将客户端的 `key_file` 指向 `/run/credentials/kiln.service/builder-key`。构建产物由 Builder 保存，Kiln 取回后执行仓库产物校验、签名和发布。
