# Kiln

用 Rust 编写的 Arch Linux 构建服务。一个程序提供 Git 同步、任务队列、隔离构建、Web 控制台、HTTP API、只读 MCP 和 pacman 仓库发布。前端和 SQLite 编译进二进制文件。

## 本地试用

在 Linux 上安装 Rust、C 编译器、tar 和 coreutils，进入项目根目录运行以下命令。

```sh
cargo build --locked --release
./target/release/kiln serve demo.toml
```

访问 http://127.0.0.1:8787 ，从另一个终端用 `cat state/demo/token` 获取管理令牌。只读令牌位于 `state/demo/reader-token`。选择 hello，调度器会先归档 base-demo。演示模式只生成 tar.gz。所有相对路径从进程工作目录解析。

[配方示例仓库](https://github.com/xiaohuirong/demorepo) 的 packages 目录包含实际 PKGBUILD 和 lilac.yaml。安装其中的 kiln 包后可编辑 /etc/kiln/server.toml 并启动 kiln.service。默认示例使用 127.0.0.1:8787，令牌在 /var/lib/kiln/demo 下。服务不会在安装时自动启动。

## 构建配置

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

- source 指向现有配方目录，每个包一个子目录。用 `kiln scan server.toml` 检查配置。每个实例绑定一个目标架构和仓库，切换时请使用独立的 state。
- 可选 git_url、git_path 和 interval 用于定时同步 main 分支。首次同步建立基线，之后 build_changes=true 对变更目录排队。watch 和 check_updates 可调用 nvchecker 检查上游版本。
- arch 模式使用管理员准备的 Arch rootfs、bubblewrap 和 makepkg。mirror_dir 指向本地官方镜像，需有 core、extra、pool 目录。仅提供构建所需的系统文件、公开密钥环和 pacman 数据库，切勿向构建环境提供私钥。默认隔离网络，加入 network 的包共享宿主网络。未设置 rootfs 时调用对应的 devtools 构建命令。
- compat 列表开启部分 Lilac Python 钩子，需要 Python、updpkgsums 和 mirror_dir。Git 和 AUR 写回只记录日志。allow_snapshot_hooks=true 允许其他配方跳过钩子，直接构建快照。插件模式 builder="plugin" 以服务账号执行受信的绝对路径 plugin，依次传入包名、架构和输出目录。
- 管理员可发布构建产物。Arch 发布需 GnuPG、repo-add、bsdtar 和 signing_key。验证成功后切换镜像快照，可在控制台重新激活历史版本。公开路径为 /mirror/仓库名/架构/。日志、源码和快照需要自行规划磁盘清理。

## 接口与远程执行

HTTP API 位于 /api/v1，使用 Bearer 令牌。GET /jobs、/jobs/ID/log、/jobs/ID/diagnosis、/plans/包名 可用于查询。POST /jobs 接受 `{"package":"hello"}`。发布、取消、重试均需管理令牌。运行 `kiln mcp server.toml` 可通过标准输入输出提供只读工具，使用回环地址和 reader-token。

远端安装同架构的 Kiln 和 /etc/kiln/worker.toml，参考 deploy/worker.toml。调度端设置 node 为已验证 SSH 主机名。用户级安装可用 `python deploy/send-worker.py user@host`，需设置 user_worker=true。该脚本上传 target/release/kiln，目标主机必须能执行该二进制。使用独立低权限账号和受限 SSH 密钥。远端没有动态节点发现或自动故障迁移。

## 测试与安全

```sh
cargo fmt --check
cargo clippy --locked -- -D warnings
cargo build --locked
python tests/git.py
python tests/ui.py
python tests/smoke.py
```

测试需要 Python、Git、Node.js、nvchecker、GnuPG、tar、bsdtar 和 repo-add。tests/production.py 需要预先准备的 rootfs 和本地镜像。tests/live.py 会访问真实外部系统，SSH 模式通过 KILN_SSH_NODE 指定主机。

仅为信任的配方和维护者部署。HTTP 服务没有内置 TLS，远程访问应使用受保护的 HTTPS 入口。日志没有自动脱敏，令牌和签名私钥不要放入仓库。执行器和发布器共享服务账号，当前版本不适用于不受信任的多租户构建。
