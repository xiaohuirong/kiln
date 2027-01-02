# 独立镜像构建服务（`kiln-image-controller` / `kiln-image-worker` / `kilnc image`）

独立镜像构建服务提供与既有 Arch 包构建（`/api/v1`、`kilnd`）完全隔离的 `/api/build/v1` 镜像控制面、KVM 沙箱 Worker 与 `kilnc image` 客户端子命令。协议规范见 [OpenAPI 3.1 接口规范](image-build-openapi.yaml)。

## 1. 客户端配置（`kilnc image`）

`kilnc image` 使用完全独立的端点与 Bearer 令牌配置，**严禁**与既有包构建的 `url`/`key`/`key_file` 混用，且绝不会将 Bearer 令牌输出到 stdout、stderr、日志或 `--json`。

### 配置优先级（由高到低）

1. **CLI 参数**：`--url`（别名 `--image-url`）、`--token`（别名 `--image-token`）、`--token-file`（别名 `--image-token-file`）、`--image-config`
2. **环境变量**：
   - `KILN_IMAGE_URL`：镜像控制面地址（例如 `https://image-builder.example.org` 或本地回环 `http://127.0.0.1:7196`）
   - `KILN_IMAGE_TOKEN`：客户端 Bearer 令牌（推荐改用 `KILN_IMAGE_TOKEN_FILE` 避免暴露在进程环境中）
   - `KILN_IMAGE_TOKEN_FILE`：Bearer 令牌文件路径
   - `KILN_IMAGE_CONFIG`：独立镜像客户端 TOML 配置文件路径
3. **默认配置文件搜索顺序**：
   1. `$XDG_CONFIG_HOME/kiln-image/client.toml`（未设置时为 `~/.config/kiln-image/client.toml`）
   2. `/etc/kiln-image/client.toml`
   3. `$XDG_CONFIG_HOME/kiln-builder/client.toml` 或 `/etc/kiln-builder/client.toml` 中的独立 `[image]` 表（不会读取顶层包构建的 `url`/`key`/`key_file`）

示例配置（见 [packaging/kiln-image-client.toml](../packaging/kiln-image-client.toml)）：

```toml
url = "https://image-builder.example.org"
token_file = "/etc/kiln-image/client.token"
```

## 2. `kilnc image` 子命令用法

所有子命令均支持全局 `--json` 输出；表格模式与 `--json` 模式遵循完全一致的退出码合约。

```sh
# 1) 提交镜像构建任务（同步校验配方、架构、格式与附加白名单包）
kilnc image submit --recipe arch-minimal@1 --arch x86_64 --format iso --package tree
kilnc image submit --recipe arch-minimal --recipe-version 1 --package tree --json

# 2) 查询任务状态、配方/目标摘要、失败分类与产物清单（不输出敏感令牌）
kilnc image status 1
kilnc image status 1 --json

# 3) 按字节游标续读或流式跟踪日志直至终态
kilnc image logs 1 --cursor 0
kilnc image logs 1 --after 1024 --json
kilnc image logs 1 --follow
kilnc image logs 1 --follow --json   # 逐行 NDJSON（event=chunk / event=end）

# 4) 取消排队中或运行中的镜像任务
kilnc image cancel 1
kilnc image cancel 1 --json

# 5) 常量内存流式下载产物（.part + Range/If-Range 续传 + SHA-256 校验 + 原子落盘）
kilnc image download 1 -o ./arch-minimal-x86_64.iso
kilnc image download 1 --artifact arch-minimal-x86_64.iso -o ./out --json
kilnc image download 1 -o ./arch-minimal-x86_64.iso --force
```

### `download` 断点续传与防损坏语义

- **常量内存流式传输**：以固定 128 KiB 缓冲区将响应体写入目标同目录 `<dest>.part` 临时文件，绝不将整个 ISO 读入内存（大文件下载 RSS 远低于 256 MiB）。
- **`Range` + `If-Range` 断点续传**：若 `<dest>.part` 已存在且长度小于 manifest 声明大小，读取同目录 `<dest>.part.meta` 记录的强 `ETag`（无 sidecar 时回退 manifest 强 `ETag`），发送 `Range: bytes=<offset>-` 与 `If-Range: "<etag>"`：
  - 服务端返回 `206 Partial Content` 且 `Content-Range` 与预期偏移/总长完全一致时，从 `<offset>` 续写；
  - 服务端因 `If-Range` 失配返回 `200 OK` 全量响应时，立即截断 `<dest>.part` 并从偏移 0 重写，杜绝拼接损坏；
  - 服务端返回 `416 Range Not Satisfiable` 时，清理失效 `.part` 并自动执行一次全量重试。
- **完整性校验与原子落盘**：传输完成后核对字节长度并对完整 `.part` 文件执行流式 SHA-256 校验，通过后原子落盘并清理 `.part`/`.part.meta`。校验失败立即删除损坏临时文件并返回退出码 `6`，绝不污染目标文件。
- **已有目标保护**：目标文件已存在且未传 `--force` 时拒绝覆盖（退出码 `4`，原文件内容与 mtime 保持不变）；传入 `--force` 时亦须等待新文件校验通过后再原子替换。

### 退出码表

| 退出码 | 分类 | 触发场景 |
| --- | --- | --- |
| `0` | 成功 | 命令正常完成（`logs --follow` 跟踪到 `succeeded`） |
| `2` | 请求 / 配置 / 准入校验失败 | 参数错误、配置缺失或非法、同步 4xx 拦截（`INVALID_REQUEST`、`UNSUPPORTED_VERSION`、`UNSUPPORTED_TARGET`、`UNKNOWN_RECIPE`、`UNKNOWN_PACKAGE`、`PACKAGE_GROUP`、`PAYLOAD_TOO_LARGE`） |
| `3` | 鉴权失败 | 缺令牌或无效/越权令牌（HTTP `401 UNAUTHENTICATED`、`403 FORBIDDEN`） |
| `4` | 资源不存在或状态冲突 | HTTP `404 NOT_FOUND`、`409 CONFLICT`、`LEASE_LOST`、下载目标文件已存在且未传 `--force` |
| `5` | 作业非成功终态 / 不可下载 | `logs --follow` 跟踪的作业以 `failed`/`cancelled` 结束，或 `download` 目标作业尚未 `succeeded` |
| `6` | 下载协议或完整性校验失败 | 字节长度不符、SHA-256 校验失败、非法 `Content-Range` 或不可恢复 `416` |
| `7` | 网络 / 传输 / 服务端错误 | 连接失败、超时、流中途中断、HTTP `5xx` 或服务端返回非法 JSON |

## 3. 独立服务打包与部署

模板文件清单：

- systemd 单元与账号/目录定义：
  - [packaging/systemd/kiln-image-controller.service](../packaging/systemd/kiln-image-controller.service)
  - [packaging/systemd/kiln-image-worker.service](../packaging/systemd/kiln-image-worker.service)
  - [packaging/systemd/kiln-image.sysusers](../packaging/systemd/kiln-image.sysusers)
  - [packaging/systemd/kiln-image.tmpfiles](../packaging/systemd/kiln-image.tmpfiles)
- 服务与客户端配置模板：
  - [packaging/kiln-image-controller.toml](../packaging/kiln-image-controller.toml)
  - [packaging/kiln-image-worker.toml](../packaging/kiln-image-worker.toml)
  - [packaging/kiln-image-client.toml](../packaging/kiln-image-client.toml)
- Nginx 反向代理模板：
  - [packaging/nginx/kiln-image-controller.conf](../packaging/nginx/kiln-image-controller.conf)

### 存储与权限边界（与既有包构建零冲突）

1. **独立数据盘 `/mnt/Storage`**：`kiln-image-controller` 与 `kiln-image-worker` 在启动时强制校验存储根位于独立挂载点 `/mnt/Storage`（`/dev/md126p1`）下的 `0700` 专属目录，严禁写入根分区 `/dev/sda2` 或复用 `/var/lib/kiln*`。
2. **专用账号与零附属组**：`kiln-image-controller` 与 `kiln-image-worker` 为独立非特权系统账号（`/usr/bin/nologin`），零附属组、零 sudo、零 Linux capabilities，严禁复用 `kilnrunner`、`kilnbuild` 或包构建 sudoers 规则。Worker 访问 `/dev/kvm` 通过 POSIX ACL（`kiln-image.tmpfiles` 中的 `a+ /dev/kvm ... u:kiln-image-worker:rw`）与 systemd `DevicePolicy=closed` 精确授权。
3. **独立网络与路由**：控制面仅监听本地回环 `127.0.0.1:7196`（与 `kiln` `8787`、`kilnd` `8790` 端口隔离），经独立 HTTPS Nginx vhost 仅暴露 `/api/build/v1/`，非 `/api/build/v1/` 路径直接返回 `404`。

### 部署步骤

1. 编译并安装二进制：`kiln-image-controller`、`kiln-image-worker`、`kilnc` 到 `/usr/bin/`。
2. 安装 `sysusers` 与 `tmpfiles` 并生效：
   ```sh
   install -Dm644 packaging/systemd/kiln-image.sysusers /usr/lib/sysusers.d/kiln-image.conf
   install -Dm644 packaging/systemd/kiln-image.tmpfiles /usr/lib/tmpfiles.d/kiln-image.conf
   systemd-sysusers /usr/lib/sysusers.d/kiln-image.conf
   systemd-tmpfiles --create /usr/lib/tmpfiles.d/kiln-image.conf
   ```
3. 生成独立随机令牌（`0600` 分别归属对应服务账号），按模板填写 `/etc/kiln-image/controller.toml` 与 `/etc/kiln-image/worker.toml`，并在 `/mnt/Storage/kiln-image/inputs`（`0550 root:kiln-image-worker`）放置经校验的只读输入文件（`0440 root:kiln-image-worker`）。
4. 安装 systemd 单元并验证：`systemd-analyze verify kiln-image-controller.service kiln-image-worker.service`，再启用服务。
5. 部署 [packaging/nginx/kiln-image-controller.conf](../packaging/nginx/kiln-image-controller.conf)，替换 TLS 证书占位路径并 `nginx -t && systemctl reload nginx`。

## 4. PR-C 上线 Level 2 灰度验证清单

1. **正式账号与 systemd 沙箱核验**：
   - 确认 `id -G kiln-image-worker` 仅含主 GID（零附属组），`sudo -l -U kiln-image-worker` 无授权；
   - 确认运行中进程 `/proc/<pid>/status` 满足 `CapPrm=0`、`CapEff=0`、`CapAmb=0`、`NoNewPrivs=1`、`Seccomp=2`；
   - 确认仅 `/mnt/Storage/kiln-image/{controller,worker}` 可写，`/dev/sda2` 零写入且设备列表仅含允许项。
2. **Nginx 无缓冲透传与大文件验证**：
   - 通过 HTTPS 入口上传并下载 `>2 GiB` ISO，确认 Nginx 临时目录零磁盘落盘、进程 RSS 保持常量（`<256 MiB`）；
   - 验证 `Range` + `If-Range` 匹配返回 `206`、失配返回 `200` 全量、越界返回 `416`，且 `ETag`/`Content-Range`/`Authorization`/`WWW-Authenticate` 透传无损。
3. **`kilnc image` 端到端闭环验证**：
   - 依次执行 `submit`（含非法格式/包名/未知配方 4xx 拦截与缺/错令牌 401/403 校验）-> `status` -> `logs --follow` -> `download`（全量、断手续传、`If-Range` 失配重写、已有文件保护）-> `cancel`，确认表格与 `--json` 退出码一致且全过程不泄露令牌。
4. **既有包构建零冲突确认**：
   - 验证 `kiln` / `kilnd` 服务状态、`kilnc workers` / `kilnc status` / `/api/v1` 正常且配置无冲突。
