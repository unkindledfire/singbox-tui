# boxtui

boxtui 是面向 Linux 和 WSL2 的 sing-box 终端管理工具。用键盘导入订阅、切换配置和查看运行状态，也可以退出界面后继续使用后台内核。

## 界面预览

以下截图使用 v1.0.5 的演示数据。v1.0.8 的布局、快捷键和代理链路展示已有调整，操作请参考[快捷键](#快捷键)。

![boxtui 仪表盘，显示已接管的内核、流量图和订阅余量](assets/dashboard.png)

<details>
<summary>查看节点页</summary>

![boxtui 节点页，显示左侧策略组、右侧节点和测速结果](assets/proxies.png)

</details>

## 安装与升级

**Linux／WSL2（Bash 或 Zsh）**

```bash
. <(curl -qfsSL --proto '=https' --proto-redir '=https' --max-time 30 https://v4.gh-proxy.org/https://raw.githubusercontent.com/unkindledfire/singbox-tui/master/bootstrap.sh)
```

安装后直接运行 `boxtui`。安装器识别 x86-64 或 ARM64，校验 `SHA256SUMS`，默认安装到 `~/.local/bin`，无需管理员权限。引导脚本加载后，安装器和归档的加速下载或校验失败时会回退到 GitHub。重新执行同一行即可升级。

| 环境 | 安装方式 |
| --- | --- |
| Debian 12／13 | 使用达到 glibc 2.36 基线的发行包。若发行页提供 `.deb`，下载对应架构的包及 `SHA256SUMS`，再用 APT 安装。 |
| Ubuntu | Ubuntu 24.04 可使用 Linux 发行包。glibc 低于 2.36 的环境可在本机从源码构建。 |
| Arch Linux | 使用一键安装或解压对应架构的归档。 |
| WSL2 | 在 Linux 发行版的终端内安装，按该发行版的 glibc 版本选择产物。 |

[发行页](https://github.com/unkindledfire/singbox-tui/releases/latest)的归档分为 `linux-x86_64` 与 `linux-aarch64`。Debian 包名使用 `boxtui_版本_amd64.deb` 或 `boxtui_版本_arm64.deb`。把选定的 Debian 包和 `SHA256SUMS` 放在同一目录，然后校验并安装。

```bash
sha256sum -c --ignore-missing SHA256SUMS
sudo apt install ./boxtui_*_"$(dpkg --print-architecture)".deb
```

使用同一种安装方式可避免 PATH 选中旧副本。旧版 v1.0.5 的归档未保证 Debian 12 兼容。Debian 12 建议使用符合新基线的产物，或在本机从源码构建。

**从源码构建**

```bash
cargo build --release --locked
./target/release/boxtui --version
./target/release/boxtui --data-dir ./boxtui-data
```

内核可通过 PATH 或 `--sing-box PATH` 指定。按 `:` 选择 **Check / update kernel**，然后选择检查最新稳定版或下载更新。boxtui 会校验产物和配置，启动新版并尝试恢复启动失败前的内核。设置页的 Download mirror 或 `[preferences]` 下的 `github_mirror = true` 可为内核下载启用加速。

## 卸载

**先停止托管内核。** 如果之前已退出界面并保留后台进程，用同一用户和数据目录重新打开 boxtui。若启动时指定过 `--data-dir`，请沿用原路径。

- v1.0.8 运行时按 `q`，再按 `s` 停止并退出。
- v1.0.5 和 v1.0.6 用大写 `Q` 停止并退出，小写 `q` 会保留后台进程。
- 若内核已停止，按 `q` 即可。

在 Bash 或 Zsh 中用 `type -a boxtui` 查看所有副本，按安装方式选择下面的一种。**以下步骤保留个人设置和订阅。**

### 一键安装或 install.sh

默认安装在当前用户的 `~/.local/bin`，无需 `sudo`。如果用过 `--install-dir`，将第一行改为该目录下的 `boxtui` 路径。第二行会移除安装器写入的 PATH 脚本，若其他工具也依赖它，请跳过第二行。

```bash
rm -f -- "$HOME/.local/bin/boxtui"
rm -f -- "$HOME/.config/boxtui/path.sh"
hash -r
```

移除脚本后，下面两行会自动跳过。若想清理启动文件，可检查 `~/.profile`、`~/.bash_profile`、`~/.bash_login`、`~/.bashrc` 和 `${ZDOTDIR:-$HOME}/.zshrc`，只删除匹配的这两行。

```sh
# boxtui PATH
[ ! -r "$HOME/.config/boxtui/path.sh" ] || . "$HOME/.config/boxtui/path.sh"
```

### Debian 包、手动安装或源码运行

- 通过 `.deb` 安装时，运行 `sudo apt remove boxtui`。即使用 `sudo apt purge boxtui`，个人目录下的数据也会保留。
- 手动解压或复制时，只删除自己放置的可执行文件或专用解压目录。
- 仅用 `cargo run --locked` 或 `./target/release/boxtui` 运行时，无需系统卸载。若使用过 `cargo install --path .`，运行 `cargo uninstall boxtui`。

重新打开终端并运行 `type -a boxtui`。若仍显示路径，检查是否还装有其他副本。

### 可选清理

**个人数据。** 仅在确定不再需要时，备份并手动删除以下目录。数据可能含订阅地址、API 密钥和运行配置。

| 内容 | Linux / WSL2 默认位置 |
| --- | --- |
| 设置文件 `settings.toml` | `${XDG_CONFIG_HOME:-$HOME/.config}/boxtui` |
| 订阅、配置、模板、日志、运行快照和下载的内核 | `${XDG_DATA_HOME:-$HOME/.local/share}/boxtui` |

使用 `--data-dir` 时，两类数据都在指定目录中。若指定的是 `.` 或其他共用目录，请逐项核对，避免删除整个目录。单独安装的 sing-box 和外部配置文件无需删除。

**独立 systemd 服务。** 仅在手动运行过 `packaging/systemd/install-service.sh` 且希望一并移除服务时执行。停止服务会中断经它转发的连接。

```bash
sudo systemctl disable --now boxtui-core.service
sudo rm -f -- /etc/systemd/system/boxtui-core.service
sudo systemctl daemon-reload
sudo rm -f -- /usr/local/libexec/boxtui-core/sing-box
```

这些命令保留 `/etc/boxtui-core`、`/var/lib/boxtui-core` 以及服务用户和组。确认没有其他用途后再单独清理。

## 功能速览

| 页面 | 能做什么 |
| --- | --- |
| 仪表盘 | 查看内核 PID、API 状态、Mixed 端口、速率和订阅余量。启停、重启、校验或更新内核。 |
| 节点 | 模糊过滤、切换节点、限流测速并查看进度。区分超时和请求失败，标出最快节点。 |
| 配置与订阅 | 两步导入、后台刷新、额度与到期时间、预览、应用和回滚。 |
| 规则与模板 | 查看实时规则，编辑路由、DNS 和入站模板。 |
| 连接 | 按采样速率、总流量、时长、规则或目标排序，断开所选、筛选命中项或全部连接。 |
| 日志 | 有界缓冲、实时模糊过滤、暂停、导出与复制。 |
| 设置 | 编辑网络覆盖和首选项，查看隐私、镜像及内核设置。 |

## 配置、订阅与后台运行

默认使用 XDG 配置与数据目录。可用 `--data-dir` 把设置、订阅和运行文件放在同一目录。

- `settings.toml` 的 `[preferences]` 保存 Mixed/API 端口、API 密钥、测速 URL、刷新频率、代理及网络选项。设置页 `n` 打开网络覆盖表单，`Ctrl+S` 保存。`allow_lan` 控制 Mixed 监听 `0.0.0.0` 或 `127.0.0.1`。TUN 选项包括 `tun`、`tun_stack`、`tun_addresses`、`tun_auto_route`、`tun_auto_redirect` 和 `tun_filter_ipv6`。`tun_auto_redirect` 需要 Linux 和 `tun_auto_route`。启用 IPv6 过滤后，系统禁用 IPv6 时会去掉生成配置中的 TUN IPv6 地址。
- `profiles/` 保存配置定义。`raw_config` 可指向原生 JSON 或 JSONC，相对路径以配置定义目录为准。`inject_api = true` 可注入回环控制接口。也可直接用 `boxtui --config ./config.json` 启动。覆盖和注入只写运行副本，保留原件及未修改的原生字段。
- `templates/` 中的 `route.json`、`dns.json` 和 `inbounds.json` 可从规则页调用 `$EDITOR` 编辑。模板中的相对路径以该目录为基准，路由支持本地或远程 `.srs` 规则集。
- `subscriptions.json` 保存订阅和节点缓存。支持包含/排除正则、前缀、刷新间隔及单订阅的 `proxy`。设置了单订阅代理时仅使用该代理。其余请求依次尝试 `bootstrap_proxy`、经确认属于当前托管内核的本地 Mixed 端口和直连。候选节点经校验后才替换旧缓存。初次导入时若缺少内核，缓存会标记待验证，验证前不会参与配置编译。
- `runtime/` 保存当前运行配置、上一份可用配置及进程状态。配置应用执行 `sing-box check`，弃用提示与致命错误分别处理。候选启动或重载失败时，boxtui 会尝试恢复此前配置。运行时页面需要启用 `experimental.clash_api`，断线时显示重连状态。

首次使用可在仪表盘的 **Quick Start** 中用方向键选中步骤，按 `Enter` 执行。缺少内核时，从 `:` 的内核维护菜单下载。添加订阅时依次输入名称和 HTTP(S) 地址，第二步可按 `Esc` 返回修改名称。导入成功后，在 Profiles 右栏用 `a` 创建托管配置，选中配置按 `Enter` 应用，再按 `s` 启动。

内核已停止时按 `q` 直接退出。运行时按 `q` 打开确认框，`s` 停止并退出，`Esc` 取消。支持 pidfd 的 Linux／WSL2 环境可按 `Enter` 保留后台 sing-box，退出提示包含 PID 和监听端口。用同一用户和数据目录重开 `boxtui` 会接管原进程。其他平台不支持保留后台内核。`runtime/core_state.json` 和运行快照可能含有凭据，保持其私有权限。后台标准输出和错误输出仍写入运行目录。

已用 sing-box 1.12、1.13 和 1.14 验证托管流程。这些版本的 TUN stack 可选 `system`、`gvisor` 或 `mixed`，以实际内核支持为准。1.15 起，托管配置使用内核默认 TUN stack。原生配置的版本差异可通过 `doctor` 查看，例如旧 TUN 地址、旧 DNS 写法和 `store_rdrc`。具体语法以当前内核 `sing-box check` 结果为准。[sing-box 迁移指南](https://sing-box.sagernet.org/en/docs/migration/)

## 快捷键

底栏左侧最多显示三个当前操作，右侧固定为 `: Actions · ? Help`。弹窗和输入期间右侧提示变暗。`?` 打开当前页帮助，`:` 打开 Actions，使用 `↑` / `↓` 选择、`Enter` 执行、`Esc` 关闭。每页都可以从这里维护内核、运行 Doctor、切换隐私打码、校验配置和查看 Shell 代理命令（Windows 为系统代理）。菜单还会按当前页面和焦点提供其他操作。

| 页面 | 操作 |
| --- | --- |
| 全局 | `1`–`6` 切页，`7` 或 `0` 打开设置，`h` / `l` 前后切页，`s` 在停止时启动，`q` 退出 |
| 仪表盘 | `x` 停止，`r` 重启，`m` 切换模式，Actions 中可切换 LAN 和 TUN |
| 节点 | `Tab` 或 `←` / `→` 切栏，`Enter` 进入节点栏或选择节点，`/` 筛选，`t` 测速。整组测速、排序和刷新在 Actions 中 |
| 配置与订阅 | `Tab` 或 `←` / `→` 切栏。左栏 `a` 添加订阅或导入节点，`Space` 启停订阅。右栏 `a` 新建配置，`Enter` 应用。两栏都可用 `e` 编辑。表单用 `Ctrl+S` 保存 |
| 规则与模板 | `←` / `→` 切换路由、DNS 和入站，`Enter` 编辑本地模板。停机时仍可查看 DNS 和入站模板 |
| 连接 | `/` 筛选，`Space` 暂停或恢复，`x` 断开所选。排序与批量断开在 Actions 中 |
| 日志 | `f` 循环选择全部、Debug、Info、Warn、Error，`/` 筛选，`Space` 暂停或恢复。从 Actions 复制或导出 |
| 设置 | `↑` / `↓` 选中设置，`Space` 切换开关，`Enter` 编辑或执行。在 Kernel & Updates 中按 `Enter` 检查版本，发现新版后可按 `Enter` 确认更新。右侧滚动条在列表超出窗口时显示 |
| 诊断 | `r` 重查，`e` 导出，方向键滚动，`Esc` 返回 |

批量断开筛选结果需要非空筛选和匹配项，确认框会显示目标数量。关闭全部连接会忽略筛选。日志导出和复制按当前筛选、级别和暂停边界取数据。导出文件位于 `logs/`，复制使用 OSC 52，取最近最多 48 KiB 的匹配日志，需终端允许写入剪贴板。

Actions 中的 Toggle Privacy Mask 或 `[preferences]` 下的 `privacy_mask` 可启用脱敏。界面、日志复制与诊断导出会遮蔽 IP、域名、UUID、Reality 参数、订阅地址和 API 密钥等信息。原配置、订阅缓存和后台落盘日志仍可能含有敏感数据，分享前请检查。

## 环境诊断与排查

```bash
boxtui doctor
boxtui --data-dir ./boxtui-data --config ./config.json doctor
```

CLI 和 Actions 中的 Run Doctor 共用只读检查。结果包括内核身份与版本、TUN 设备和能力、IPv6、网段重叠、Mixed/API 监听及防火墙线索。环境限制或权限不足时会报告无法判断。诊断建议需要用户自行执行。

| 现象 | 排查 |
| --- | --- |
| 运行提示 `GLIBC_* not found` | 用 `ldd --version` 检查环境。Debian 12 需要使用 glibc 不高于 2.36 的产物，或在本机编译。 |
| 安装后找不到命令 | 重新打开终端，或执行 `. "$HOME/.config/boxtui/path.sh"`，再运行 `command -v boxtui`。 |
| Clash API 不可达 | 用 `doctor` 核对托管 PID、绑定地址、端口和认证状态，也可用 `ss -ltnp` 查看监听。boxtui 的回环 API 请求直连，shell 的代理变量可能影响外部工具的测试结果。 |
| TUN 失败或 Docker 网络异常 | 先检查 `/dev/net/tun` 和 `CAP_NET_ADMIN`，用 `ip -br address`、`ip route` 确认网段。确认无冲突后可试 `198.18.0.1/30`。 |
| 配置校验失败 | 按 `v` 后在 `6` 日志页查看原因，或在配置所在目录执行 `sing-box check -c ./config.json`。 |

**WSL2 和 Docker**

接管需要同一个 Linux 实例、PID 命名空间和数据目录。WSL2 中的后台进程随实例关闭而结束。容器使用 TUN 时需要可用的宿主设备和容器权限，例如 `--device=/dev/net/tun` 与 `--cap-add=NET_ADMIN`。发布容器端口时，同时检查容器监听地址和宿主端口映射。只供本机使用的映射应绑定宿主回环地址。

**可选 systemd 服务**

在启用了 systemd 的 Linux 或 WSL2 上，可从仓库安装独立内核服务。内核二进制与其上级目录必须由 root 持有，且不可被组或其他用户写入。准备一份已通过 `sing-box check` 的自有配置。规则集等文件应使用服务可读取的绝对路径，或放在服务工作目录 `/var/lib/boxtui-core`，服务无法读取用户家目录。

```bash
sudo sh packaging/systemd/install-service.sh --core /usr/bin/sing-box --config /path/to/config.json
sudo systemctl daemon-reload
sudo systemctl enable --now boxtui-core.service
sudo systemctl status boxtui-core.service
```

Debian 包内的安装脚本位于 `/usr/share/doc/boxtui/systemd/install-service.sh`。安装器拒绝覆盖内容不同的现有系统文件。服务以专用 `boxtui-core` 用户和组运行，配置存放在 `/etc/boxtui-core`。可用 `--operator "$USER"` 授予指定用户读取服务配置和运行目录的组权限。服务由 `systemctl` 启停，TUI 的退出操作 只作用于自己的托管进程。服务只保留网络所需的 `CAP_NET_ADMIN`、`CAP_NET_BIND_SERVICE` 和 `CAP_NET_RAW`。使用独立数据目录，并为并行实例分配不同监听端口。停止服务可运行 `sudo systemctl stop boxtui-core.service`。
