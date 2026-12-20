# 原生 Clean Chroot Worker

控制端和 Worker 使用同一份 Kiln 源码。在目标架构上安装对应的二进制到 /usr/local/bin/kiln，属主 root，权限 0755。两台机器各使用自己的 /var/lib/kiln-chroots。不要把此目录指向其他打包服务。

## 权限和服务

- 创建无登录权限的系统用户 kilnrunner 和 kilnbuild，分别用于运行 Worker 和 devtools 的源码准备。为 kilnbuild 设置独立的只读主目录 /var/lib/kilnbuild，属主 root，权限 0755。建立 /var/lib/kiln-jobs，属主 kilnrunner，权限 0711。
- 安装 ../kiln-native.service 和 worker.toml 到 /etc/systemd/system/kiln-native.service 及 /etc/kiln/native.toml。服务的 Group 应为获准提交任务的本地账号所属的专用组。控制端和 Worker 之间使用 /run/kiln-native/worker.sock。
- 用 `visudo -cf kiln.sudoers` 检查后，将该文件安装到 /etc/sudoers.d/kiln-native，属主 root，权限 0440。仅 kilnrunner 可以免密调用固定的 native-build 子命令。保持 Kiln 二进制、devtools、服务和配置文件由 root 控制。不要给 Web 服务或源码准备账号授予构建提权权限。
- 使用 `systemctl daemon-reload` 和 `systemctl enable --now kiln-native`。用控制端账号运行 `kiln worker-status /etc/kiln/native.toml` 检查连接。
- 只允许可信维护者提交任务。devtools 会在宿主机以 kilnbuild 身份执行源码校验和部分 PKGBUILD 逻辑。Clean Chroot 用于隔离构建依赖，无法提供恶意代码所需的完整安全边界。

## x86_64

安装 devtools 和 sudo。创建 /var/lib/kiln-chroots 后，extra-x86_64-build 可在首次构建时初始化基础环境。可提前执行以下命令初始化。

```sh
mkdir -p /var/lib/kiln-chroots/extra-x86_64
mkarchroot -C /usr/share/devtools/pacman.conf.d/extra.conf \
  -M /usr/share/devtools/makepkg.conf.d/x86_64.conf \
  /var/lib/kiln-chroots/extra-x86_64/root base-devel
```

主服务示例配置如下。使用 Lilac 兼容钩子时保留 rootfs 和 mirror_dir 用于隔离执行钩子。实际打包由 Worker 调用 devtools。

```toml
builder = "arch"
node = "local"
daemon_worker = true
worker_config = "/etc/kiln/native.toml"
probe_interval = 60
workers = 1
timeout = 1800
```

## Arch Linux ARM

使用 devtools-alarm。在安装前检查 arm.conf 和 devtools-kilnbuild.slice 中的组名、CPU 编号和磁盘设备名。将 arm.conf 作为 kiln-native.service 的 drop-in，将 slice 安装到 /etc/systemd/system/。在 native.toml 中设置 light = true 和 timeout = 600。把 ssh-worker 作为专用受限公钥的强制命令，以 SSH 普通用户连接套接字。控制端对应架构的超时应长于 Worker 超时。

安装 arm-pacman.conf 到 /etc/kiln/，核对镜像、签名和 keyring。从本机 /etc/makepkg.conf 复制独立的 /etc/kiln/arm-makepkg.conf，确认 CARCH 为 aarch64。小型节点建议 MAKEFLAGS="-j1" 并限制压缩线程数。基础环境只初始化一次。

```sh
mkdir -p /var/lib/kiln-chroots/extra-aarch64
mkarchroot -C /etc/kiln/arm-pacman.conf -M /etc/kiln/arm-makepkg.conf \
  /var/lib/kiln-chroots/extra-aarch64/root base-devel archlinuxarm-keyring
```

每次先用 arch-nspawn 在基础 chroot 内执行完整更新，再执行 makechrootpkg -c 生成干净副本。为 devtools 单独分配的 slice 也涵盖 nspawn 创建的 scope。首次初始化比单次小包构建需要更多磁盘、时间和进程额度，建议单独限速。

## 在 x86_64 宿主机构建 aarch64

安装 `qemu-user-static` 和 `qemu-user-static-binfmt`。确认 `/proc/sys/fs/binfmt_misc/qemu-aarch64` 显示已启用，解释器为 `/usr/bin/qemu-aarch64-static` 且带 `F` 标志。宿主运行 devtools、systemd-nspawn 和 pacman。ARM chroot 内的安装钩子、makepkg 和编译器由 QEMU 用户态执行。

将 `arm-pacman.conf` 安装到 `/etc/kiln/`，它使用 `mirrors.hoream.top` 的 Arch Linux ARM 镜像。用已信任 Arch Linux ARM 签名公钥的独立引导 keyring，通过 pacstrap 安装 `base base-devel archlinuxarm-keyring`。引导配置需设 `Architecture = aarch64`，将 `GPGDir` 指向引导 keyring，并保持签名验证。使用 `pacstrap -GMc -C <引导配置> <chroot目录> base base-devel archlinuxarm-keyring`。生成的 chroot 放在 `/var/lib/kiln-chroots/extra-aarch64/root`。

将 ARM pacman 配置复制到 chroot 的 `etc/pacman.conf`，将 chroot 内的 `etc/makepkg.conf` 复制到宿主的 `/etc/kiln/arm-makepkg.conf`，确认 `CARCH="aarch64"`。在 chroot 中用 `systemd-nspawn -D <chroot目录>` 执行 `pacman-key --init` 和 `pacman-key --populate archlinuxarm`。将本机 `/usr/share/devtools/lib/archroot.sh` 中的 `CHROOT_VERSION` 写入 chroot 的 `.arch-chroot`，并建立 `/var/cache/kiln/aarch64`。

将 `qemu-user/arch-nspawn` 和 `qemu-user/prepare-build` 安装到 `/usr/lib/kiln/qemu-user/`（root 属主，0755）。devtools 跳过宿主的 setarch 调用，并给 ARM 使用独立的 pacman 缓存。装包阶段在 ARM chroot 中运行只读挂载的原生 pacman 和它的动态库。pacman 使用 chroot 自己的 ARM 软件源、包数据库和签名密钥。构建前以普通用户读取配方的依赖元数据，装完缺失依赖后重新进入 chroot 进行实际构建。校验并安装 `qemu-user.sudoers` 到 `/etc/sudoers.d/kiln-qemu-user`（0440），安装 `qemu-user.toml` 到 `/etc/kiln/`，启用 `kiln-qemu-user.service`。控制端可使用以下目标配置。

```toml
[targets.aarch64]
builder = "arch"
node = "local"
daemon_worker = true
worker_config = "/etc/kiln/qemu-user.toml"
probe_interval = 60
workers = 1
timeout = 1560
prefix_map = { extra-x86_64 = "extra-aarch64" }
```

用控制端账号运行 `python tests/chroot.py /usr/local/bin/kiln qemu-user`，可验证 ARM chroot 内的仓库依赖注入和 aarch64 ELF 产物。

## 仓库内依赖

```yaml
repo_depends:
  - my-runtime
repo_makedepends:
  - my-tools-base: my-codegen
```

Kiln 按依赖顺序构建同一任务中的包，从 .PKGINFO 识别实际子包。它将 my-runtime、my-codegen 和两者的运行时依赖随任务传输，逐包用 -I 安装到工作副本。上游仅用于编译的工具、无关子包和调试包不会自动进入下游。未找到或存在多个匹配产物时构建失败。依赖需显式声明，当前不扫描任意宿主机包或其他仓库目录。

普通单元测试运行 `cargo test --locked`。已配置本地 Worker 时，可用控制端账号运行 `python tests/chroot.py /usr/local/bin/kiln`。此测试真实构建两个轻量包，并检查下游 chroot 能读取上游安装的标记文件。
