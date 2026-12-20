# boxtui

boxtui 是一个键盘优先的 sing-box 终端管理工具，支持本机内核启停、运行时控制、订阅和托管配置。当前提供 Linux 和 WSL2 安装包。

## 界面预览

仪表盘展示内核状态、实时流量和订阅余量。截图使用演示数据。

![boxtui 仪表盘，显示已接管的内核、流量图和订阅余量](assets/dashboard.png)

<details>
<summary>查看节点页</summary>

![boxtui 节点页，显示左侧策略组、右侧节点和测速结果](assets/proxies.png)

</details>

## 安装与启动

一键安装会识别 x86-64 或 ARM64，从 [GitHub Releases](https://github.com/unkindledfire/singbox-tui/releases/latest) 下载对应产物并校验 SHA-256。安装到当前用户目录，无需管理员权限。

**Linux／WSL（Bash 或 Zsh）**

```bash
. <(curl -qfsSL --proto '=https' --proto-redir '=https' --max-time 30 https://v4.gh-proxy.org/https://raw.githubusercontent.com/unkindledfire/singbox-tui/master/bootstrap.sh)
```

安装后直接运行 `boxtui`。安装器和发行包校验失败或下载失败时，会回退到 GitHub。

在仪表盘按 `u` 查看 sing-box 的最新稳定版，按 `U` 或点击 **Download / update** 下载或更新官方内核。确认后会自动校验发行包和配置，然后启动新版。若新版启动失败，boxtui 会尝试恢复原先运行的内核。

内核下载也支持加速。在设置页按 `M` 开启 **Download mirror**，或在 `settings.toml` 的 `[preferences]` 中设置 `github_mirror = true`。开启后，内核发行包优先从 v4.gh-proxy.org 下载，失败时回退到官方链接。

**从源码构建**

使用当前稳定版 Rust。

```bash
cargo build --release --locked
cargo run --locked -- --data-dir ./boxtui-data
cargo run --locked -- --data-dir ./boxtui-data --config ./config.json --sing-box /path/to/sing-box
```

内核路径可省略，boxtui 会从 PATH 查找。运行时页要求配置启用 `experimental.clash_api`。托管配置在回环地址启用该接口，原生 JSON 可照原样运行。启停前可以按 `v` 单独校验配置。

## 后台运行与接管

在支持 pidfd 的 Linux 和 WSL2 内核上，按 `q` 退出界面时会把运行中的 sing-box 留在后台，终端会提示 PID 和监听端口。关闭终端后，内核仍可继续提供代理服务。用同一个数据目录重新运行 `boxtui`，顶部状态栏和仪表盘会显示原 PID 及 `Attached`，已启用的 Clash API 会自动重连。

需要结束内核时，按 `Q` 停止并退出，或在仪表盘按 `x` 停止并留在界面。后台运行期间，内核的标准输出和错误输出仍会写入 `runtime/`。内核退出后，boxtui 会清理 `runtime/core_state.json`、当前内核快照和这些日志。状态文件仅供当前用户读取和写入，其中包含已配置的 Clash API 地址和密钥。

## 配置和订阅

默认使用 XDG 配置和数据目录。使用 `--data-dir` 可以把所有数据放在指定目录。

- `settings.toml` 管理内核路径和 `[preferences]` 下的 Mixed 端口、控制接口端口与密钥、测速 URL、刷新频率、更新代理和 TUN 参数。
- `subscriptions.json` 保存订阅及缓存。配置页支持添加 HTTP(S) 订阅、粘贴节点和设置包含/排除正则、前缀及刷新间隔。
- `profiles/` 保存配置定义。托管配置可选择订阅、测速组和地区组。设置 `raw_config` 可指向原生 JSON，相对路径以配置定义所在目录为基准。使用 `inject_api = true` 可以对生成的运行配置注入控制接口。
- `templates/` 中的 `route.json`、`dns.json` 和 `inbounds.json` 可用 `$EDITOR` 编辑。路由模板可定义本地或远程 `.srs` 规则集及自定义分流规则，模板内相对路径基于此目录。
- `runtime/` 保存校验通过的当前配置和上一份备份。切换配置前会校验，生成的配置可在配置页预览。日志导出保存在 `logs/`。

按 `3` 打开配置与订阅页，再按 `a`。输入名称并按 `Enter`，再粘贴 HTTP(S) 地址并按 `Enter` 提交。第二步按 `Esc` 返回修改名称。导入成功后会显示节点数。如果你还停留在原来的操作位置，界面会选中新订阅。按 `→` 进入配置栏，选择托管配置后按 `Enter` 应用。内核未运行时，按 `1` 返回仪表盘，再按 `s` 启动。节点页可用 `t` 测选中节点，用 `T` 测整组。

## 快捷键

| 页面 | 操作 |
| --- | --- |
| 全局 | `1`–`6` 切页，`0` 设置，`?` 帮助，`q` 后台退出（Linux／WSL2），`Q` / `Ctrl+C` 停止并退出 |
| 仪表盘 | `s` 启动，`x` 停止，`r` 重启，`v` 校验，`m` 切换模式 |
| 仪表盘 | `u` 检查 sing-box 最新版本，`U` 下载或更新 |
| 仪表盘 | `L` 局域网监听，`T` TUN，`P` 系统代理 |
| 节点 | `←`/`→` 切换焦点，左栏 `Enter` 进入节点，右栏 `Enter` 选择节点，`/` 搜索，`Esc` 清除筛选，`s` 排序，`t` 测单节点，`T` 测整组，`R` 刷新运行数据，`r` 重启内核 |
| 配置与订阅 | `←`/`→` 切换焦点，`a` 添加订阅，`A` 新建配置，`e` 编辑，`x` 删除，配置栏 `Enter` 应用所选配置，`p` 预览，`B` 回滚 |
| 配置与订阅 | 订阅栏 `r` 刷新、`Space` 启停，`i` 导入节点，配置栏 `o` 编辑原生 JSON。表单按 `Ctrl+S` 保存 |
| 规则与模板 | `a` 编辑路由，`d` 编辑 DNS，`n` 编辑入站，`R` 刷新规则，`r` 重启内核 |
| 连接 | `/` 搜索，`s` 排序，`Space` 暂停，`x` 断开所选，`X` 断开全部 |
| 日志 | `d/i/w/e` 筛选级别，`/` 搜索，`Space` 暂停滚动，`E` 导出 |
| 设置 | `e` 编辑，`u` 检查 sing-box 最新版本，`U` 下载或更新，`M` 切换下载加速 |

在 Linux 和 WSL2 上，系统代理操作会显示可复制到 shell 的环境变量命令。开启 TUN 前会检查当前进程权限和设备。启用 LAN 会让 Mixed 端口监听所有 IPv4 接口，请在可信网络上使用。
