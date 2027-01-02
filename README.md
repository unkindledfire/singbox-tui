# boxtui

boxtui 是面向 Linux 和 WSL2 的 sing-box 终端管理工具，从一条订阅链接开始，用键盘完成导入、测速、代理接入和后台管理。

![boxtui 仪表盘显示内核归属、Mixed 接入地址、复制命令入口、实时流量和订阅余量](assets/dashboard.png)

## 30 秒快速开始

在 Linux 或 WSL2 终端里用普通用户安装。

```sh
curl -qfsSL --proto '=https' --proto-redir '=https' https://raw.githubusercontent.com/unkindledfire/singbox-tui/master/install.sh | sh
```

1. **启动**　运行 `boxtui`。当前终端还找不到命令时，直接执行 `~/.local/bin/boxtui`。
2. **导入**　在仪表盘按 `i`，粘贴订阅链接并按 `Enter`。缺少 sing-box 时，按向导提示确认下载稳定版。程序会继续校验节点、准备托管配置并启动内核。
3. **接入**　仪表盘出现 Mixed 地址后按 `c`，将复制的命令粘贴到需要代理的 Shell 执行。需要在同一终端操作时，先按 `q` 再按 `Enter` 保留后台内核。也可将浏览器的代理地址设为仪表盘显示的本机地址。

首次安装和订阅下载耗时取决于网络。要让系统流量通过 TUN，请先阅读下方的网络与远程操作说明。

<details>
<summary>查看快速导入向导</summary>

![Quick Import 的链接输入、可选名称与目标配置](assets/quick-import.png)

按 `Tab` 可填写名称。重复链接会提示确认更新。缺少内核时可按 `Esc` 暂缓，稍后从仪表盘继续。向导只在收到确认后执行下载或应用。导入不会主动开启 TUN 或 LAN。

</details>

## 核心特性与高频交互

| 页面 | 常用操作 |
| --- | --- |
| `1` Dashboard | 查看运行归属、端口与流量。`i` 快速导入，`c` 复制代理命令，`T` 切换 TUN，`L` 切换 LAN，`m` 切换模式 |
| `2` Proxies | `Enter` 进入组或选择节点，`t` 单节点测速，`T` 整组测速，`o` 排序，`R` 刷新 |
| `3` Profiles | 左栏 `a` 快速导入，`i` 导入原始节点，`R` 更新订阅，`Space` 启停订阅。右栏 `a` 新建，`Enter` 应用，`p` 预览，`B` 回滚。两栏均可用 `e` 编辑、`d` 删除 |
| `4` Rules | 左右切换路由、DNS 和入站，`Enter` 编辑对应模板，`R` 刷新实时规则 |
| `5` Connections | `o` 排序，`Space` 暂停，`d` 断开选中连接，`D` 断开筛选结果，`X` 断开全部 |
| `6` Logs | `f` 切换日志等级，`Space` 暂停，`C` 复制匹配日志，`E` 导出 |
| `7` Settings | `Enter` 执行或编辑，`Space` 切换开关，`n` 编辑网络设置，`M` 切换下载镜像 |

| 通用操作 | 快捷键 |
| --- | --- |
| 页面和焦点 | `1`–`7` 直达，`[` / `]` 前后翻页，`h` / `l` 或 `←` / `→` 页内左右移动，`Tab` 切换焦点 |
| 列表和筛选 | `j` / `k` 或 `↓` / `↑` 移动，`g` / `G` 首尾定位。节点、连接和日志页用 `/` 筛选，`Esc` 清除 |
| 内核 | `s` 启动，`x` 停止，`r` 重启，`v` 校验。仪表盘和设置页用 `u` 检查、`U` 下载或更新 sing-box |
| 表单 | 单行用 `Enter` 提交。多行用 `Alt+S`，或按 `Tab` 聚焦 Save 后按 `Enter`。输入区的 `Enter` 换行 |
| 更多命令 | `:` 打开 Actions，输入关键词模糊匹配，方向键选择，`Enter` 执行。`?` 查看帮助，`F2` 运行 Doctor，`F8` 切换隐私打码 |
| 退出 | `q` 打开退出选项。支持后台保留时按 `b` 或 `Enter`，按 `x` 停止并退出，`Esc` 取消。内核停止时直接退出 |

从旧版迁移时，设置页统一为 `7`，排序改用 `o`，删除和断开改用 `d`，订阅更新改用大写 `R`。退出框中的 `s` 已停用。

<details>
<summary>查看节点页</summary>

![节点页的策略组、节点、延迟与整组测速快捷键](assets/proxies.png)

</details>

## 进阶用法与故障排查

校验、启动或重载失败时，诊断窗口会显示关键错误和已知的恢复结果。用方向键滚动，`e` 编辑可定位的源文件，`v` 重新校验，`F2` 自检，`6` 查看日志。命令行也可以运行 `boxtui doctor`。

<details>
<summary>定位配置错误、端口占用和 API 连接失败</summary>

![配置检查失败时的关键字段、模板路径和恢复操作](assets/diagnostics.png)

```sh
boxtui doctor
boxtui --data-dir ./boxtui-data --config ./config.json doctor
```

Doctor 只读检查内核身份与版本、运行归属、TUN 设备与权限、IPv6、网段重叠及 Mixed/API 监听。无法确认的项目会给出说明。诊断界面用 `r` 重查、`e` 导出。

- **Running 但应用无法联网**　先核对应用是否使用了正确的代理。Mixed 监听就绪只说明本机端口可用。再到节点页测速，检查订阅、出口和 DNS。
- **复制失败**　远程终端或 tmux 可能拦截 OSC 52。手动复制弹窗里的命令即可。弹窗中按 `u` 可复制清除代理变量的命令。启用隐私模式时复制代理地址受限。
- **API 不可达**　原生配置需启用 `experimental.clash_api`。用 Doctor 核对监听地址、认证和 PID，再用 `ss -ltnp` 排查占用。
- **配置无法应用**　程序先执行 `sing-box check`。候选配置启动或重载失败时会尝试恢复原配置。无法定位源文件时，核对当前 Profile 和模板，避免直接编辑运行快照。

</details>

<details>
<summary>多订阅、托管 Profile 和原生 JSON</summary>

快速导入优先使用托管的 `Default`。同名原生 Profile 会保留，向导会显示另一个托管目标。手动管理时，在 Profiles 页按 `:` 搜索 `Add subscription manually`。右栏可新建多个 Profile，按 `e` 编辑订阅选择和分组，按 `o` 编辑关联的原生配置。

`raw_config` 支持原生 JSON 或 JSONC，相对路径从 Profile 所在目录解析。`inject_api = true` 可注入回环控制接口。也可以用 `boxtui --config ./config.json` 直接打开原生配置。要使用快速导入，请退出后省略 `--config` 再启动。

订阅可设置包含和排除规则、前缀、刷新周期及单独的 `proxy`。指定单独代理时只使用该代理。其余请求依次尝试 `bootstrap_proxy`、确认属于托管内核的本机 Mixed 端口及直连。新缓存通过校验后再替换旧缓存。

</details>

<details>
<summary>数据目录、模板与配置字段</summary>

默认使用 XDG 配置和数据目录，通常是 `~/.config/boxtui` 和 `~/.local/share/boxtui`。用 `--data-dir PATH` 可指定独立目录，后续接管和诊断须沿用同一路径。

| 位置 | 内容 |
| --- | --- |
| `settings.toml` | `[preferences]` 中的 `mixed_port`、`api_port`、`api_secret`、`delay_url`、`refresh_seconds`、`bootstrap_proxy` 和下载选项 |
| `profiles/` | Profile 定义、原生配置引用及当前选择 |
| `templates/` | `route.json`、`dns.json`、`inbounds.json`。从规则页用 `$EDITOR` 编辑。相对路径从模板目录解析，可引用本地或远程规则集 |
| `subscriptions.json` | 订阅与节点缓存。未完成的快速导入单独暂存，避免覆盖有效订阅 |
| `runtime/` | 当前配置、上一份可用配置、事务恢复信息和 `core_state.json` |

订阅、缓存和运行文件可能含有凭据。保持目录私有，在分享截图或日志之前检查脱敏结果。内核版本差异可参考 [sing-box 迁移指南](https://sing-box.sagernet.org/en/docs/migration/)。

</details>

<details>
<summary>TUN、LAN、远程 SSH、WSL2 与 Docker</summary>

仅需某个 Shell 使用代理时，优先用 `c`。启用 TUN 前检查 `/dev/net/tun`、`CAP_NET_ADMIN` 和路由，确保地址与内网或容器网段无冲突。远程 SSH 操作前准备独立控制台或恢复路径，自动路由可能影响回程。

网络设置支持 `allow_lan`、`tun`、`tun_stack`、`tun_addresses`、`tun_auto_route`、`tun_auto_redirect` 和 `tun_filter_ipv6`。自动重定向依赖 Linux 和自动路由。开启 LAN 会让 Mixed 监听其他接口，应限制可访问的来源。

WSL2 实例关闭后后台内核也会结束。容器内启用 TUN 需要宿主设备和相应权限，例如 `--device=/dev/net/tun` 与 `--cap-add=NET_ADMIN`。只供本机使用的容器端口应绑定回环地址。Shell 中设置的代理变量不会自动应用到已运行的容器或 Docker 守护进程。

</details>

<details>
<summary>后台接管与独立 systemd 服务</summary>

后台保留要求 Linux 支持 pidfd 且进程已安全登记。以同一用户、PID 命名空间和数据目录重开 boxtui，即可重新接管并看到 Attached。无法保留时退出窗口会说明原因。

检测到 `boxtui-core.service` 运行时，仪表盘显示 External Service 和只读提示。退出 TUI 不会停止该服务。若多个运行主体冲突，先用 Doctor 核对归属。

```sh
systemctl status boxtui-core.service
journalctl -u boxtui-core.service -f
sudo systemctl restart boxtui-core.service
```

独立服务可从仓库安装。先准备通过检查的配置和由 root 持有的内核，内核及其父目录不可由组或其他用户写入。规则集使用服务可读的绝对路径或放在 `/var/lib/boxtui-core`。

```sh
sudo sh packaging/systemd/install-service.sh --core /usr/bin/sing-box --config /path/to/config.json
sudo systemctl daemon-reload
sudo systemctl enable --now boxtui-core.service
```

Debian 包提供 `/usr/share/doc/boxtui/systemd/install-service.sh`。配置位于 `/etc/boxtui-core`，服务以专用用户运行。可用 `--operator "$USER"` 授予读取权限。需要停止时运行 `sudo systemctl stop boxtui-core.service`。

</details>

<details>
<summary>发行包、glibc、源码构建与 PATH</summary>

[发行页](https://github.com/unkindledfire/singbox-tui/releases/latest)提供 x86-64 和 ARM64 产物。Linux 发行包采用 glibc 2.36 基线。用 `ldd --version` 检查环境。Debian 用户可将对应架构的包和 `SHA256SUMS` 放在同一空目录后执行以下命令。

```sh
sha256sum -c --ignore-missing SHA256SUMS
sudo apt install ./boxtui_*_"$(dpkg --print-architecture)".deb
```

在较旧的发行版上可使用支持 Rust 2024 edition 的工具链从源码编译。

```sh
cargo build --release --locked
./target/release/boxtui --data-dir ./boxtui-data
```

一键安装器校验发行包并写入用户 PATH。要在当前终端立即生效，执行 `. "$HOME/.config/boxtui/path.sh"`。用 `command -v boxtui` 检查实际路径，避免不同安装来源互相覆盖。

</details>

<details>
<summary>贡献者如何刷新界面截图</summary>

在仓库根目录执行以下命令。渲染脚本使用 Python Pillow、DejaVu Sans Mono 和文泉驿正黑字体，字体目录可用 `BOXTUI_FONTS` 指定。

```sh
BOXTUI_SCREENSHOTS=1 cargo test --locked --bin boxtui ui::screenshots::export_readme_frames
python3 tests/render-screenshots.py
```

检查 `assets/` 下的仪表盘、节点、快速导入和诊断四张图片。截图只使用合成数据，更新时核对键位、中文宽度和截断情况。

</details>

## 升级与卸载

升级 boxtui 管理工具，或先用 `boxtui upgrade --check` 查看版本。

```sh
boxtui upgrade
```

卸载前可用 `boxtui uninstall --dry-run` 查看范围。确认后会安全停止当前用户的托管内核，并按安装来源清理程序和安装器写入的 PATH 标记。默认保留配置与订阅。

```sh
boxtui uninstall
```

如需同时删除默认配置和数据目录，执行 `boxtui uninstall --purge`，核对路径后再次输入 `purge`。自定义目录可用 `boxtui uninstall --data-dir PATH` 定位托管内核，程序不会递归清理自定义目录。

Debian 包由 dpkg 管理，必要时会请求管理员权限。源码构建和无法确认来源的副本请沿用原安装方式管理。独立 systemd 服务由管理员单独维护。
