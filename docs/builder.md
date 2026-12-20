# 独立构建器

`kilnd` 是独立构建服务端，`kilnc` 是它的命令行客户端。可以由同一个服务连接多种架构的常驻 Worker，例如原生 x86_64 和本机 QEMU static aarch64。服务负责接单、依赖文件获取、任务历史、日志和产物下载。Worker 在 Arch 构建环境中运行 makepkg，从 PKGBUILD 的 `source` 获取上游源码。Kiln 通过 Builder API 使用该服务，并继续管理配方更新、依赖发现和仓库签名发布。

[OpenAPI 3.1 接口规范](builder-openapi.yaml)

## 启动服务

1. `cargo build --locked --release` 生成 `target/release/kilnd`、`target/release/kilnc` 和仓库主管理器 `target/release/kiln`。
2. 用 `kilnd keygen /安全目录/builder.key` 创建新密钥。服务和受信客户端通过文件读取该密钥。对外服务使用 HTTPS 入口，把 `public_url` 设置成客户端可访问的完整服务前缀。
3. 从 [示例配置](../packaging/kiln-builder.toml) 填写监听地址、存储目录、密钥路径和 Worker 套接字。放到 `/etc/kiln-builder/server.toml` 后执行 `kilnd`，也可用 `kilnd -c ./server.toml` 指定配置。每个 Worker 表对应一个常驻套接字和一个并发槽位，同一架构可以配置多个 Worker。指定 `profiles` 可允许该 Worker 支持的额外 Arch 构建配置。
4. 独立服务可连接现有 Kiln 常驻 Worker。新 Worker 也可用 `kilnd worker -c worker.toml` 启动，Worker 默认读取 `/etc/kiln-builder/worker.toml`，配置沿用 `socket`、`executor`、`rootfs` 和其他 Worker 选项。服务账号需能访问配置的 Unix 套接字。对使用 sudo 的独立原生 Worker，可在 Worker 配置中设 `native_helper = "/usr/bin/kilnd"`，并在对应 sudoers 规则中授权该路径的 `native-build` 或 `native-build-aarch64` 子命令。
5. [systemd 单元](../packaging/kiln-builder.service) 和 [服务账号定义](../packaging/kiln-builder.sysusers) 提供部署模板。示例中的 `kiln` 补充组用于访问现有 Worker 套接字。请将实际 Worker 套接字和密钥文件权限配给对应服务账号。

一个密钥授权该服务的提交、取消、日志和产物读取。PKGBUILD 会执行代码，只向受信的构建客户端分发密钥，并使用已经隔离的 Worker 执行构建。URL 依赖由 Builder 服务账号获取，支持 HTTP 和 HTTPS。CLI 和 Kiln 使用相同的 Bearer 认证，密钥通过进程输入交给 HTTP 客户端。镜像代理应允许相应的上传体积。服务还按 `max_upload_bytes` 限制单个依赖文件和 blob，默认 2 GiB。

## CLI

`kilnc` 默认读取 `$XDG_CONFIG_HOME/kiln-builder/client.toml`。未设置 `XDG_CONFIG_HOME` 时使用 `~/.config/kiln-builder/client.toml`。用户配置不存在时读取 `/etc/kiln-builder/client.toml`。如需显式指定，执行 `kilnc -c ./client.toml workers`。相对的 `key_file` 从客户端配置文件所在目录解析。

~~~toml
url = "http://127.0.0.1:8790"
key_file = "/安全目录/builder.key"
~~~

~~~sh
kilnc workers
kilnc submit --pkgbuild ./PKGBUILD --arch aarch64 \
  --dep ./libfoo-2-1-aarch64.pkg.tar.zst \
  --dep https://mirror.example.org/libbar-1-1-any.pkg.tar.xz
kilnc list
kilnc status 17
kilnc attach 17
kilnc cancel 17
kilnc download 17 --output ./out
~~~

`submit` 在标准输出返回任务 ID。每个 `--dep` 可以是本地包文件、URL，或者 `包文件名=URL`。可用 `--profile` 指定构建配置，用 `--timeout` 指定超时秒数。`list --before ID` 继续分页，`attach --offset 字节数` 从已读取位置续接。`download --artifact 文件名` 获取单个分包，CLI 在写入目标之前检查服务提供的 SHA-256。

如果 PKGBUILD 的 `source` 依赖仓库内的补丁、安装脚本等本地配方文件，可在服务端 `[recipe_sources]` 登记允许读取的 Git 仓库，并在提交时传入 `--source demorepo --revision 完整提交哈希 --directory packages/包名`。Builder 从指定提交取普通配方文件，使用本次投递的 PKGBUILD 执行构建。对需要从网络取的普通源码，由 makepkg 根据 PKGBUILD 和 Worker 的网络配置处理。

## 接口与状态

所有接口以 `/api/v1` 开头，发送 `Authorization: Bearer <key>`。以 Blob API 上传 PKGBUILD 和本地依赖，使用返回的 SHA-256 来提交任务。多个任务可以引用同一已上传 Blob。可直接传入 HTTP/HTTPS 依赖 URL，可选提供预期 SHA-256。创建任务可带 Idempotency-Key，同一个键和请求体会返回原任务 ID，键已用于其他请求时返回 409。

| 操作 | 方法与路径 |
| --- | --- |
| 检查服务和 Worker | `GET /health`、`GET /workers` |
| 上传一个文件 | `POST /blobs`，请求体为文件字节 |
| 创建任务 | `POST /jobs`，返回 HTTP 202、任务 ID 和状态 URL |
| 列表、详情 | `GET /jobs?before=<id>&limit=50`、`GET /jobs/{id}` |
| 取消 | `POST /jobs/{id}/cancel` |
| 日志 | `GET /jobs/{id}/log?offset=0&limit=65536` |
| 产物清单、下载 | `GET /jobs/{id}/artifacts`、`GET /jobs/{id}/artifacts/{name}` |

日志响应包含起始字节偏移、下一偏移和任务状态。客户端从返回的 `next_offset` 继续读。等待构建时，无新内容的日志请求会返回空文本。终态下读到空文本即可关闭跟随。API 错误提供 HTTP 状态码和 `error.code`、`error.message`。任务不存在或产物文件缺失返回 404，终态任务不可取消时返回 409。

任务排队后可立即取消。运行中任务先进入 `cancelling`。支持取消协议的新 Worker 收到停止信号后终止构建。旧 Worker 会完成本次执行，Builder 丢弃该任务的返回产物并将任务记录为取消。重启 Builder 后，排队的任务保留，之前正在执行的任务登记为 `interrupted`。

产物 URL 需要携带同一密钥。设置 `public_url` 时，返回使用该地址的绝对 URL。监听具体 IP 时，缺省地址取实际监听端口。监听通配地址且没有配置公开地址时，返回相对路径，客户端以服务地址为基准解析。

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
# recipe_source = "demorepo"
# recipe_path = "packages"
~~~

Kiln 上传准备好的 PKGBUILD 和已锁定的仓库包，可选提交配方 Git 来源。Builder 自己取源码并构建。Kiln 代理日志，转发取消，校验并取回包文件。Kiln 的任务详情把包名和 Builder 任务 ID 记录在 `builder_jobs`。测试可运行 `cargo build --locked && python tests/builder.py`。
