# boxtui

boxtui 是 Linux 和 WSL2 上的 sing-box 终端管理工具，让你从一条订阅链接开始，给一个 Shell 接入代理，或用 TUN 按规则接管系统流量。

## 30 秒快速开始

本文适用于 **v1.1.0**。请先用 `boxtui --version` 核对版本。v1.0.9 的节点页按 `T` 会整组测速，升级后 `T` 专用于 TUN，整组测速改为 `Alt+T`。

在 Linux 或 WSL2 终端中用普通用户安装发行版。

```sh
curl -qfsSL --proto '=https' --proto-redir '=https' https://raw.githubusercontent.com/unkindledfire/singbox-tui/master/install.sh | sh
```

1. **打开仪表盘。** 运行 `boxtui`。当前终端还找不到命令时，直接运行 `~/.local/bin/boxtui`。
2. **导入并启动。** 按 `i`，粘贴订阅链接，按 `Enter`。名称可以留空。缺少 sing-box 时，确认下载稳定版，向导会继续校验节点、准备托管配置并启动内核。
3. **让应用用上代理。** 看到 `Mixed` 监听地址后，按 `Ctrl+O` 在原终端打开代理 Shell，或按 `c` 复制命令到其他终端。想让不读取代理变量的应用也能接入，请看下方的 [TUN 模式](#tun-模式)。

首次下载耗时取决于网络。快速导入默认不打开 TUN，也不向局域网开放代理。

<details>
<summary>用 Debian 软件包安装</summary>

从[最新发行页](https://github.com/unkindledfire/singbox-tui/releases/latest)下载对应架构的 `.deb` 和 `SHA256SUMS`，放在同一空目录中。进入该目录，校验通过后再安装。

```sh
sha256sum -c --ignore-missing SHA256SUMS &&
  sudo apt install ./boxtui_*_"$(dpkg --print-architecture)".deb
```

</details>

## Shell 代理

**只想让当前终端里的 curl、Git 等工具走代理，选 Shell 代理即可。** 无需改默认路由，也无需管理员权限。

### 在原终端打开代理 Shell

在任意页面的浏览状态按 **`Ctrl+O`**，或在终端运行 **`boxtui shell`**，直接进入已设置三个代理变量的交互式子 Shell。在子 Shell 中执行 `exit` 或按 `Ctrl+D`，从 TUI 进入就回到原页面，从命令行进入就回到原 Shell。内核继续运行，父 Shell 和启动文件保持原样。

```text
Mixed       127.0.0.1:2080 · 已验证
Shell Env   未检测到代理变量
            [c] Copy Env    [Ctrl+O] Spawn Proxy Shell
```

`Shell Env` 只反映 boxtui 启动时继承的环境，会区分未设置、指向当前 Mixed、指向其他代理和部分设置。它无法读取其他终端后续执行的 `export`，也不会显示包含凭据的变量值。

没有可验证的本机 Mixed 监听时，两个入口都会提示先启动内核或运行 Doctor。终端拦截快捷键时，可在 `:` 中搜索 `Spawn Proxy Shell`。

请用启动托管内核的普通用户运行。CLI 需要交互终端和相同的数据目录。子 Shell 只继承本次会话的代理设置，boxtui 不会修改启动文件，使用 sudo 或 pkexec 启动时禁止进入代理 Shell。

### 保留仪表盘，同时运行命令

在仪表盘按 `c`，将弹窗里的三行命令粘贴到另一个终端标签页或分屏。使用 tmux 时，可以在同一个终端按 `Ctrl+B`，松开后按 `%` 左右分屏，左边看流量，右边执行命令。

若要给启动 boxtui 的父 Shell 设置代理，请先复制命令，按 `Esc` 关闭弹窗，再按 `q`、`Enter` 保留后台并退出，最后在父 Shell 中粘贴执行。

以下示例假设仪表盘显示 `127.0.0.1:2080`。**实际地址和端口以复制结果为准。**

```sh
export http_proxy=http://127.0.0.1:2080
export https_proxy=http://127.0.0.1:2080
export all_proxy=socks5h://127.0.0.1:2080
```

用下面的命令验证 Mixed 出口。`--noproxy ''` 让这次测试忽略本地的代理例外列表。

```sh
curl --noproxy '' --proxy "${https_proxy:?请先执行复制的代理命令}" -I https://example.com
```

这些变量只影响当前 Shell 和从它启动、且支持代理变量的程序。若之前没有其他代理设置，用完可执行 `unset http_proxy https_proxy all_proxy`。已有代理设置时，建议在新 Shell 中操作，用完直接关闭它。

## TUN 模式

**希望浏览器、命令行和其他应用统一按 sing-box 规则分流，选 TUN。** TUN 负责把流量送入内核，具体走代理还是直连由路由规则决定。开启 TUN 和选择 Global 出站模式是两个独立操作。

> [!WARNING]
> 通过 SSH 管理远端机器时，自动路由可能改变 SSH 回程。请先确认管理网段的路由，并准备独立控制台或其他恢复通道。只有一条 SSH 连接时，建议先用 Shell 代理。

1. **检查环境。** 按 `F2` 或运行 `boxtui doctor`，确认 `/dev/net/tun` 可用，进程具备并能向 sing-box 传递 `CAP_NET_ADMIN`，TUN 地址与内网、容器网段没有冲突。
2. **开启。** 在任意页面浏览时按大写 `T`，核对自动路由和重定向设置，按 `y` 确认，`Enter` 取消。应用后检查内核的 TUN 状态。若内核已停止，按 `s` 启动。
3. **验证。** 用下方命令绕过 Shell 代理变量发起请求，同时在 `5` 连接页核对目标和实际出站。只收到 HTTP 响应不能证明流量经过 TUN。
4. **关闭。** 托管模式下再按一次 `T` 并确认，确认状态恢复。只想关闭 TUN 时，无需停止整个内核。

```sh
curl --noproxy '*' -I https://example.com
```

**权限不足或通过 SSH 操作时**，按 `T` 打开授权向导。按 `F2` 检查设备和权限，或按 `Esc` 取消。托管模式需要能传给 sing-box 的 `CAP_NET_ADMIN`，请在本地控制台操作。远程切换默认路由可能中断管理连接。

**可选的临时授权**使用管理员预先部署的 [systemd 服务](#用-systemd-保持服务运行)。服务配置独立于当前订阅。确认管理员准备的 `/etc/boxtui-core/config.json` 含一个 TUN 入站，且为标准 JSON。先停止托管内核，再按 `T`，选 `s` 使用 sudo 或 `p` 使用 pkexec，按 `y` 后由系统认证。检查路由提示，输入 `start`，验证网络后在 30 秒内输入 `yes`。未确认会停止服务。会话中断时，独立的 systemd 定时器会尝试在启动后约一分钟停止服务。可用 `F4` 查看结果或手动停止。

<details>
<summary>管理员安装可选授权助手</summary>

先按下文部署服务，保持单元未启动。确认系统有 Python 3 和 systemd-run，审核助手源码后，在仓库根目录执行以下命令。

```sh
sudo install -o root -g root -m 0755 packaging/systemd/enable-tun /usr/local/libexec/boxtui-core/enable-tun
```

服务使用专用账户，权能由单元的 `AmbientCapabilities` 和 `CapabilityBoundingSet` 限定。助手不接收命令或配置路径，也不向 boxtui 或用户目录的内核写入永久权能。没有预装服务时可继续用 Shell 代理。

</details>

**WSL2 和 Docker**　WSL2 内的 TUN 只影响进入相应 Linux 网络环境的流量，不会自动接管 Windows 应用。容器有独立的网络环境，Docker 守护进程、构建任务和已运行的容器也不会自动继承当前 Shell 的代理变量。

## 常用快捷键

`1`–`7` 直达页面，`[` / `]` 前后翻页。用 `h` / `l` 或 `←` / `→` 切栏，`j` 向下、`k` 向上，也可用方向键。浏览时 `Tab` / `Shift+Tab` 翻页，表单中切换焦点，`:` 搜索操作，`?` 查看帮助。

| 我想做什么 | 操作 |
| --- | --- |
| `1` 仪表盘 | `i` 快速导入，`c` 复制代理命令，`T` 切换 TUN，`L` 切换局域网监听，`m` 切换出站模式 |
| `2` 节点 | `Enter` 进入组或选择节点，`t` 测当前节点，`Alt+T` 确认后测整组，`o` 排序，`/` 筛选 |
| `3` 配置 | 左栏 `a` 添加订阅、`R` 更新。右栏 `Enter` 应用、`p` 预览、`B` 回滚。`e` 编辑，`d` 删除 |
| `4` 规则 | 左右切换路由、DNS 和入站，`Enter` 编辑对应模板 |
| `5` 连接 | `/` 筛选，`d` 断开选中连接，`D` 批量确认断开，未筛选时为全部，`Space` 暂停刷新 |
| `6` 日志 | `f` 切换级别，`/` 筛选，`Space` 暂停，`C` 复制匹配日志，`E` 导出 |
| `7` 设置 | `Enter` 编辑或执行，`Space` 切换开关，`n` 编辑网络设置 |
| 管理内核 | `s` 启动，`x` 停止，`r` 重启，`v` 校验，`F2` 自检，`F8` 隐私打码 |
| 保存表单 | 单行按 `Enter`。多行按 `Alt+S`，或 `Tab` 聚焦 Save 后按 `Enter`。敏感表单可继续按 `Tab` 聚焦 Reveal / Hide |

### 退出界面，保留后台

托管内核运行时按 `q`。支持安全接管时，按 **`Enter` 或 `b`** 保留内核，按 `x` 停止内核并退出，按 `Esc` 取消。再次打开时沿用同一用户、PID 命名空间和数据目录。无法确认进程身份或缺少 pidfd 支持时，按弹窗提示处理。

**防误触规则**

- 所有页面的浏览状态下，`T` 只切换 TUN。表单、搜索框和弹窗优先处理自己的输入，输入大写字母不会改动网络。
- 节点页 `t` 测单个节点，`Alt+T` 测整组。也可在 `:` 搜索 `Test group`。确认框列出组名和节点数，默认取消。
- `d` 删除或断开单项，`D` 批量断开。确认框展示目标和数量，没有筛选条件时明确提示「全部连接」。取消不会执行操作。
- `q` 弹窗会显示真实 PID 和已验证的端口。默认高亮保留后台，只有显式按 `x` 才会停止内核。以下为托管模式示例。

```text
sing-box   PID 2468   Mixed 127.0.0.1:2080   TUN Off

▶ [Enter/b] Detach to Background (Keep Running)
  [x]         Stop Kernel & Quit
  [Esc]       Cancel
```

## 进阶与诊断

### 连不上时，先确认哪一步失败

```sh
boxtui doctor
```

Doctor 只读检查内核身份、运行归属、TUN 权限、网段和监听端口。使用独立目录时，诊断也要带上同一路径，例如 `boxtui --data-dir ./boxtui-data doctor`。

| 现象 | 下一步 |
| --- | --- |
| 显示 Running，应用仍然连不上 | 先验证 Mixed 出口，再看 `5` 连接页。没有请求时检查应用代理设置，有请求时检查节点、DNS 和命中的规则 |
| `c` 无法复制 | 检查是否启用了 `F8` 隐私打码。SSH 或 tmux 可能拦截 OSC 52，可手动复制弹窗中的命令 |
| 配置校验、启动或重载失败 | 在诊断窗滚动查看错误和恢复结果。`e` 编辑可定位的源文件，`v` 重新校验，`F2` 自检，`6` 查看日志 |
| 内核运行但没有流量数据 | 检查原生配置的 `experimental.clash_api`，用 Doctor 核对监听地址、认证和进程归属 |
| 重开后找不到原内核 | 确认用户、数据目录和 PID 命名空间一致。WSL2 实例关闭后，实例内的后台进程也会结束 |

应用配置前会执行 `sing-box check`。启动或重载失败时，boxtui 会尝试恢复上一份可用配置。订阅缓存通过校验后才会原子替换。分享诊断信息前请核对脱敏结果，避免公开订阅链接、节点凭据和 API 密钥。

<details>
<summary>使用多份配置或已有的 sing-box JSON</summary>

快速导入优先使用托管的 `Default`，遇到同名原生配置时保留原文件。需要不同节点组合时，在 `3` 配置页右栏按 `a` 新建 Profile，按 `e` 编辑订阅选择和分组。

已有原生配置可运行 `boxtui --config ./config.json`。需要回到快速导入时，省略 `--config` 再启动。修改路由、DNS 和入站时，优先编辑源文件或模板，避免直接修改运行快照。

默认配置和数据通常位于 `~/.config/boxtui` 与 `~/.local/share/boxtui`。使用 `--data-dir PATH` 可隔离多套数据。

</details>

### 用 systemd 保持服务运行

运行独立服务时，顶部显示服务名和 PID。按 **`F4`** 打开服务面板，`L` 查看或关闭脱敏日志流，`Esc` 返回。用 `s` 启动、`r` 重启、`x` 停止固定单元，按 `y` 确认。服务管理需要 root 或 polkit 授权，读取日志需要相应的 journal 权限。服务配置只读，退出 TUI 不会停止服务。

```sh
systemctl status boxtui-core.service
journalctl -u boxtui-core.service -f
```

确需重启时运行 `sudo systemctl restart boxtui-core.service`。要停止服务，单独运行 `sudo systemctl stop boxtui-core.service`。这两项操作都可能中断现有连接。

<details>
<summary>首次部署独立服务</summary>

先准备通过校验的配置和由 root 持有的 sing-box。内核及其父目录不能允许组或其他用户写入。确认没有其他内核占用相同端口或路由，再将下方路径替换为实际路径。以下命令在仓库根目录运行。

```sh
sudo sh packaging/systemd/install-service.sh --core /usr/bin/sing-box --config /path/to/config.json
sudo systemctl daemon-reload
sudo systemctl enable --now boxtui-core.service
```

使用 Debian 包时，安装脚本位于 `/usr/share/doc/boxtui/systemd/install-service.sh`。服务以专用用户运行，配置位于 `/etc/boxtui-core`。请确保服务用户可以读取配置引用的规则集。

</details>

### 命令行速查

| 命令 | 用途 |
| --- | --- |
| `boxtui` | 打开界面，识别并接管已登记的托管内核 |
| `boxtui doctor` | 只读检查环境和运行归属 |
| `boxtui shell` | 用已验证的本机 Mixed 地址打开代理子 Shell |
| `boxtui status` | 显示归属、PID、TUN、Mixed 和实时速率。无法核实时显示 `unavailable` |
| `boxtui start` | 校验配置并启动托管内核，已运行时报告状态 |
| `boxtui stop` | 停止托管内核或已授权的运行中服务 |
| `boxtui restart` | 校验并重启托管内核，或请求 systemd 重启运行中的服务 |

首次运行可用 `boxtui --sing-box /path/to/sing-box --config ./config.json start`。指定独立目录时，将 `--data-dir` 放在子命令前。TUI 占用数据目录时，请先按 `q`、`Enter` 保留后台，再用 CLI 执行管理操作。

使用 `boxtui start --service` 启动已停止的独立单元。其余管理命令也支持 `--service`。服务通过自身的 `ExecStartPre` 检查配置，托管配置的回滚机制不适用于独立服务。归属冲突或无法核实时，控制操作会被拒绝，请运行 `boxtui doctor`。

## 升级与卸载

**升级 boxtui**　先用 `boxtui upgrade --check` 查看版本，确认后执行以下命令。要更新 sing-box 内核，在仪表盘按 `U`。

```sh
boxtui upgrade
```

**卸载并保留订阅和配置**　可先用 `boxtui uninstall --dry-run` 预览操作范围。

```sh
boxtui uninstall
```

卸载会核对并停止当前用户的托管内核。安装脚本安装的版本会移除程序、安装记录、可确认归属且未经改动的 `~/.config/boxtui/path.sh`，以及 Shell 启动文件中由 boxtui 写入的 PATH 标记块。Debian 包交由包管理器处理。独立 systemd 服务由管理员另行维护。

**同时删除默认配置和数据**　执行 `boxtui uninstall --purge`，核对路径后再次输入 `purge`。此操作会删除默认目录中的订阅和配置。自定义 `--data-dir` 目录不会被递归清理。
