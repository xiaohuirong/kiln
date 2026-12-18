# Lilac 配方兼容性清单

快照取自 [xiaohuirong/lilac 的 42b4724d6c80](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9)，生产自动打包目录为 archoream。其余目录单独解析，嵌套目录在各自父目录内解析依赖。

| 目录 | 配方目录 | PKGBUILD | YAML | Python | 静态检查无报错 | 需复核 |
|---|---:|---:|---:|---:|---:|---:|
| archoream | 826 | 824 | 817 | 41 | 785 | 41 |
| archoreamarm | 45 | 45 | 6 | 0 | 44 | 1 |
| games | 26 | 26 | 0 | 0 | 26 | 0 |
| manual | 9 | 9 | 0 | 0 | 9 | 0 |
| 总计 | 906 | 904 | 823 | 41 | 864 | 42 |

静态检查覆盖配置解析、更新源规范化、参数检查和仓库依赖计划。无报错不代表架构可用、远端可达、脚本通过或产物正确。共有 86 份脚本配置参与无网络回放，包含 41 份 lilac.py。回放使用替代的 PKGBUILD、AUR 快照、版本和命令，未发布或写回。

## 迁移边界

- 依赖项使用包目录及实际子包名。缺失目录需要确认是否已移入官方仓库，不能直接删掉声明。依赖图的上游异常也会阻断下游。
- managed=false 跳过自动任务。手工构建仍需有效 PKGBUILD。pre_build_scripts 是未知字段，请核对后改成 pre_build_script。
- update_on_build 支持本仓使用的 pkgbase 形式。正则变换、跨实例联动以及外部构建事件尚未覆盖。附加架构默认只接受手工任务。
- 显式启用的 Worker 配置才允许切换 devtools 构建前缀。GOPROXY 仅接受仓库已用的固定值。超时受控制端和 Worker 的上限约束。
- 兼容钩子仍由 Python 执行。代码提交、AUR 推送、邮件通知和维护者策略需要独立验收。禁止将离线回放当成生产替代签收。

## 用法索引

每项计数为包含该特征的配方目录数，允许重叠。declared 表示声明的源，source 表示展开别名后的执行源。PKGBUILD 特征采用文本匹配。

| 用法 | 数量 | 示例 |
|---|---:|---|
| `PKGBUILD only` | 83 | [archoream/1panel](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/1panel) |
| `PKGBUILD/PGP` | 34 | [archoream/archuseriso](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/archuseriso) |
| `PKGBUILD/VCS` | 312 | [archoream/activate-linux-wayland-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/activate-linux-wayland-git) |
| `PKGBUILD/arch sources` | 55 | [archoream/alist-bin](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/alist-bin) |
| `PKGBUILD/check` | 120 | [archoream/amberol-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/amberol-git) |
| `PKGBUILD/patch` | 113 | [archoream/balena-etcher](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/balena-etcher) |
| `PKGBUILD/split` | 70 | [archoream/adwaita-qt-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/adwaita-qt-git) |
| `_G.newver` | 17 | [archoream/audio-share](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/audio-share) |
| `_G.newver.lstrip` | 1 | [archoreamarm/cpp-httplib](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoreamarm/cpp-httplib) |
| `alias/boost` | 1 | [archoreamarm/yuzu-early-access](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoreamarm/yuzu-early-access) |
| `alias/protobuf` | 1 | [archoream/gazebo](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/gazebo) |
| `call/add_depends` | 8 | [archoream/glpaper-hg](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/glpaper-hg) |
| `call/add_makedepends` | 32 | [archoream/aliyunpan-liupan1890](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/aliyunpan-liupan1890) |
| `call/aur_pre_build` | 62 | [archoream/alist-bin](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/alist-bin) |
| `call/edit_file` | 22 | [archoream/alist-bin](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/alist-bin) |
| `call/git_add_files` | 1 | [archoream/breeze-icons](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/breeze-icons) |
| `call/git_commit` | 1 | [archoream/breeze-icons](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/breeze-icons) |
| `call/git_pkgbuild_commit` | 7 | [archoream/crow-translate-patched](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/crow-translate-patched) |
| `call/run_cmd` | 4 | [archoream/lceda-bin](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/lceda-bin) |
| `call/try_remove_pkgrel` | 1 | [archoream/breeze-icons](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/breeze-icons) |
| `call/try_remove_pkgrel_and_epoch` | 2 | [archoream/spacedrive-bin](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/spacedrive-bin) |
| `call/update_aur_repo` | 4 | [archoream/totalmapper-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/totalmapper-git) |
| `call/update_pkgrel` | 1 | [archoream/waybar-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/waybar-git) |
| `call/update_pkgver_and_pkgrel` | 17 | [archoream/audio-share](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/audio-share) |
| `call/vcs_update` | 1 | [archoream/waybar-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/waybar-git) |
| `declared/alpm` | 1 | [archoreamarm/yuzu-early-access](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoreamarm/yuzu-early-access) |
| `declared/archpkg` | 10 | [archoream/breeze-icons](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/breeze-icons) |
| `declared/aur` | 663 | [archoream/activate-linux-wayland-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/activate-linux-wayland-git) |
| `declared/git` | 1 | [archoream/fuzzel-hoream-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/fuzzel-hoream-git) |
| `declared/github` | 209 | [archoream/adw-gtk-theme-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/adw-gtk-theme-git) |
| `declared/gitlab` | 11 | [archoream/amberol-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/amberol-git) |
| `declared/manual` | 240 | [archoream/adw-gtk-theme](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/adw-gtk-theme) |
| `declared/vcs` | 1 | [archoreamarm/yuzu-early-access](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoreamarm/yuzu-early-access) |
| `field/build_prefix` | 803 | [archoream/activate-linux-wayland-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/activate-linux-wayland-git) |
| `field/maintainers` | 823 | [archoream/activate-linux-wayland-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/activate-linux-wayland-git) |
| `field/makechrootpkg_args` | 7 | [archoream/alist](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/alist) |
| `field/managed` | 55 | [archoream/apostrophe-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/apostrophe-git) |
| `field/post_build` | 813 | [archoream/activate-linux-wayland-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/activate-linux-wayland-git) |
| `field/post_build_script` | 6 | [archoream/crow-translate-patched](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/crow-translate-patched) |
| `field/pre_build` | 609 | [archoream/activate-linux-wayland-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/activate-linux-wayland-git) |
| `field/pre_build_script` | 40 | [archoream/audio-share](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/audio-share) |
| `field/pre_build_scripts` | 1 | [archoream/leagueoflegends-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/leagueoflegends-git) |
| `field/repo_depends` | 160 | [archoream/adw-gtk-theme](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/adw-gtk-theme) |
| `field/time_limit_hours` | 5 | [archoream/chromium-wayland-vaapi](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/chromium-wayland-vaapi) |
| `field/update_on` | 821 | [archoream/activate-linux-wayland-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/activate-linux-wayland-git) |
| `field/update_on_build` | 21 | [archoream/cambalache](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/cambalache) |
| `hook/aur_post_build` | 574 | [archoream/activate-linux-wayland-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/activate-linux-wayland-git) |
| `hook/aur_pre_build` | 607 | [archoream/activate-linux-wayland-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/activate-linux-wayland-git) |
| `hook/git_pkgbuild_commit` | 239 | [archoream/aliyundrive-webdav-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/aliyundrive-webdav-git) |
| `hook/vcs_update` | 2 | [archoreamarm/discord-rpc-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoreamarm/discord-rpc-git) |
| `keyword/maintainers` | 1 | [archoreamarm/zotero](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoreamarm/zotero) |
| `keyword/updpkgsums` | 5 | [archoream/glm-trigger](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/glm-trigger) |
| `lilac.py` | 41 | [archoream/alist-bin](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/alist-bin) |
| `managed=false` | 27 | [archoream/apostrophe-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/apostrophe-git) |
| `missing dependency` | 35 | [archoream/adw-gtk-theme](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/adw-gtk-theme) |
| `multi-source` | 286 | [archoream/adw-gtk-theme](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/adw-gtk-theme) |
| `needs review` | 42 | [archoream/adw-gtk-theme](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/adw-gtk-theme) |
| `nested directory` | 9 | [games/dont-starve/dont-starve](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/games/dont-starve/dont-starve) |
| `no PKGBUILD` | 2 | [archoream/hyprpaper-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/hyprpaper-git) |
| `option/alias` | 2 | [archoream/gazebo](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/gazebo) |
| `option/alpm` | 1 | [archoreamarm/yuzu-early-access](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoreamarm/yuzu-early-access) |
| `option/archpkg` | 10 | [archoream/breeze-icons](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/breeze-icons) |
| `option/aur` | 663 | [archoream/activate-linux-wayland-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/activate-linux-wayland-git) |
| `option/branch` | 10 | [archoream/foliate-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/foliate-git) |
| `option/git` | 1 | [archoream/fuzzel-hoream-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/fuzzel-hoream-git) |
| `option/github` | 209 | [archoream/adw-gtk-theme-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/adw-gtk-theme-git) |
| `option/gitlab` | 11 | [archoream/amberol-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/amberol-git) |
| `option/host` | 7 | [archoream/amberol-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/amberol-git) |
| `option/lilac_throttle` | 10 | [archoream/gtk4-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/gtk4-git) |
| `option/manual` | 89 | [archoream/alist](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/alist) |
| `option/prefix` | 5 | [archoream/audio-share](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/audio-share) |
| `option/repo` | 1 | [archoreamarm/yuzu-early-access](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoreamarm/yuzu-early-access) |
| `option/source` | 821 | [archoream/activate-linux-wayland-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/activate-linux-wayland-git) |
| `option/strip_release` | 10 | [archoream/fcitx5-chinese-addons-noweb](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/fcitx5-chinese-addons-noweb) |
| `option/use_latest_release` | 8 | [archoream/alist](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/alist) |
| `option/use_max_tag` | 2 | [archoream/audio-share](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/audio-share) |
| `option/vcs` | 1 | [archoreamarm/yuzu-early-access](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoreamarm/yuzu-early-access) |
| `profile/archlinuxcn-x86_64` | 23 | [archoream/clash-nyanpasu-bin](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/clash-nyanpasu-bin) |
| `profile/archoream-x86_64` | 6 | [archoream/useful-scripts-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/useful-scripts-git) |
| `profile/default` | 103 | [archoream/1panel](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/1panel) |
| `profile/extra-x86_64` | 757 | [archoream/activate-linux-wayland-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/activate-linux-wayland-git) |
| `profile/multilib` | 17 | [archoream/bottles](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/bottles) |
| `replayed` | 86 | [archoream/alist-bin](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/alist-bin) |
| `review writeback` | 819 | [archoream/activate-linux-wayland-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/activate-linux-wayland-git) |
| `source/alpm` | 2 | [archoream/gazebo](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/gazebo) |
| `source/archpkg` | 10 | [archoream/breeze-icons](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/breeze-icons) |
| `source/aur` | 663 | [archoream/activate-linux-wayland-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/activate-linux-wayland-git) |
| `source/git` | 2 | [archoream/fuzzel-hoream-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/fuzzel-hoream-git) |
| `source/github` | 209 | [archoream/adw-gtk-theme-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/adw-gtk-theme-git) |
| `source/gitlab` | 11 | [archoream/amberol-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/amberol-git) |
| `source/manual` | 240 | [archoream/adw-gtk-theme](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/adw-gtk-theme) |
| `split package` | 6 | [archoream/cuda11.1](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/cuda11.1) |
| `throttle/5d` | 6 | [archoream/inkscape-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/inkscape-git) |
| `throttle/7d` | 4 | [archoream/gtk4-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/gtk4-git) |

## 缺失的本仓依赖

| 依赖目录 | 直接引用者 |
|---|---|
| archoream/adw-gtk3 | adw-gtk-theme |
| archoream/gtklock | gtklock-userinfo-module |
| archoream/ignition-msgs-5 | gazebo, ignition-fuel_tools-4 |
| archoream/ignition-tools-1 | ignition-fuel_tools-4 |
| archoream/ignition-transport-8 | gazebo |
| archoream/libfm-qt-patched-git | pcmanfm-qt-patched-git |
| archoream/libltdl | gazebo |
| archoream/neatvnc-git | wayvnc-git |
| archoream/nng | satdump-git |
| archoream/pkg-config | ignition-cmake-2, ignition-tools |
| archoream/python-colcon-core | python-colcon-argcomplete, python-colcon-bash, python-colcon-cd, python-colcon-cmake, python-colcon-common-extensions, python-colcon-defaults, python-colcon-devtools, python-colcon-library-path, python-colcon-metadata, python-colcon-notification, python-colcon-output, python-colcon-package-information, python-colcon-package-selection, python-colcon-pkg-config, python-colcon-powershell, python-colcon-python-setup-py, python-colcon-recursive-crawl, python-colcon-test-result, python-colcon-zsh |
| archoream/python-colcon-parallel-executor | python-colcon-common-extensions |
| archoream/python-jellyfin-apiclient | jellyfin-mpv-shim |
| archoream/python-mpv-jsonipc | jellyfin-mpv-shim |
| archoream/python-openai | chatgpt-cli-git |
| archoream/ros2-arch-deps | ros2-galactic, ros2-iron |
| archoream/ruby-ronn | gazebo, ignition-cmake-2, ignition-tools |
| archoream/sdformat-9 | gazebo |
| archoream/sofia-sip | janus-gateway |
| archoream/tbb | gazebo |
| archoream/wayfire7 | wayfire-plugins-extra7 |
| archoreamarm/cpp-jwt | yuzu-early-access |
| archoreamarm/cubeb-git | yuzu-early-access |
| archoreamarm/vulkan-memory-allocator-git | yuzu-early-access |

## 所有静态检查异常

| 包 | 原因 |
|---|---|
| [archoream/adw-gtk-theme](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/adw-gtk-theme) | unknown package adw-gtk3 |
| [archoream/chatgpt-cli-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/chatgpt-cli-git) | unknown package python-openai |
| [archoream/gazebo](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/gazebo) | unknown package ruby-ronn |
| [archoream/gtklock-userinfo-module](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/gtklock-userinfo-module) | unknown package gtklock |
| [archoream/hyprpaper-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/hyprpaper-git) | unknown package hyprpaper-git |
| [archoream/ignition-cmake-2](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/ignition-cmake-2) | unknown package pkg-config |
| [archoream/ignition-common-3](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/ignition-common-3) | unknown package pkg-config |
| [archoream/ignition-fuel_tools-4](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/ignition-fuel_tools-4) | unknown package pkg-config |
| [archoream/ignition-math-6](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/ignition-math-6) | unknown package pkg-config |
| [archoream/ignition-tools](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/ignition-tools) | unknown package pkg-config |
| [archoream/ignition-utils-1](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/ignition-utils-1) | unknown package pkg-config |
| [archoream/janus-gateway](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/janus-gateway) | unknown package sofia-sip |
| [archoream/jellyfin-mpv-shim](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/jellyfin-mpv-shim) | unknown package python-mpv-jsonipc |
| [archoream/leagueoflegends-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/leagueoflegends-git) | unknown pre_build_scripts (use pre_build_script) |
| [archoream/lib32-obs-vkcapture-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/lib32-obs-vkcapture-git) | unknown package lib32-obs-vkcapture-git |
| [archoream/pcmanfm-qt-patched-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/pcmanfm-qt-patched-git) | unknown package libfm-qt-patched-git |
| [archoream/python-colcon-argcomplete](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/python-colcon-argcomplete) | unknown package python-colcon-core |
| [archoream/python-colcon-bash](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/python-colcon-bash) | unknown package python-colcon-core |
| [archoream/python-colcon-cd](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/python-colcon-cd) | unknown package python-colcon-core |
| [archoream/python-colcon-cmake](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/python-colcon-cmake) | unknown package python-colcon-core |
| [archoream/python-colcon-common-extensions](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/python-colcon-common-extensions) | unknown package python-colcon-core |
| [archoream/python-colcon-defaults](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/python-colcon-defaults) | unknown package python-colcon-core |
| [archoream/python-colcon-devtools](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/python-colcon-devtools) | unknown package python-colcon-core |
| [archoream/python-colcon-library-path](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/python-colcon-library-path) | unknown package python-colcon-core |
| [archoream/python-colcon-metadata](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/python-colcon-metadata) | unknown package python-colcon-core |
| [archoream/python-colcon-notification](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/python-colcon-notification) | unknown package python-colcon-core |
| [archoream/python-colcon-output](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/python-colcon-output) | unknown package python-colcon-core |
| [archoream/python-colcon-package-information](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/python-colcon-package-information) | unknown package python-colcon-core |
| [archoream/python-colcon-package-selection](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/python-colcon-package-selection) | unknown package python-colcon-core |
| [archoream/python-colcon-pkg-config](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/python-colcon-pkg-config) | unknown package python-colcon-core |
| [archoream/python-colcon-powershell](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/python-colcon-powershell) | unknown package python-colcon-core |
| [archoream/python-colcon-python-setup-py](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/python-colcon-python-setup-py) | unknown package python-colcon-core |
| [archoream/python-colcon-recursive-crawl](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/python-colcon-recursive-crawl) | unknown package python-colcon-core |
| [archoream/python-colcon-test-result](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/python-colcon-test-result) | unknown package python-colcon-core |
| [archoream/python-colcon-zsh](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/python-colcon-zsh) | unknown package python-colcon-core |
| [archoream/ros2-galactic](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/ros2-galactic) | unknown package ros2-arch-deps |
| [archoream/ros2-iron](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/ros2-iron) | unknown package ros2-arch-deps |
| [archoream/satdump-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/satdump-git) | unknown package nng |
| [archoream/sdformat](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/sdformat) | unknown package pkg-config |
| [archoream/wayfire-plugins-extra7](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/wayfire-plugins-extra7) | unknown package wayfire7 |
| [archoream/wayvnc-git](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoream/wayvnc-git) | unknown package neatvnc-git |
| [archoreamarm/yuzu-early-access](https://github.com/xiaohuirong/lilac/tree/42b4724d6c80c130baf81f86054a8778da8234b9/archoreamarm/yuzu-early-access) | unknown package cubeb-git |
