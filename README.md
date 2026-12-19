# boxtui

boxtui 是一个键盘优先的 sing-box 终端管理工具，支持本机内核启停、运行时控制、订阅和托管配置。面向 Linux、WSL2 和 Windows Terminal。

## 安装与启动

一键安装会识别 x86-64 或 ARM64，从 [GitHub Releases](https://github.com/unkindledfire/singbox-tui/releases/latest) 下载对应产物并校验 SHA-256。安装到当前用户目录，无需管理员权限。

**Linux／WSL**

```sh
(installer=$(mktemp) && trap 'rm -f "$installer"' EXIT &&
  curl -fsSLo "$installer" https://raw.githubusercontent.com/unkindledfire/singbox-tui/master/install.sh &&
  sh "$installer") && . "$HOME/.config/boxtui/path.sh"
```

安装后直接运行 `boxtui`。命令会为当前终端加载 PATH，安装器也会更新 Bash、Zsh 或登录 shell 的启动配置。可用 `--version v1.0.0` 固定版本，或用 `--install-dir PATH` 指定目录。

**Windows PowerShell**

```powershell
& {
    $installer = Join-Path $env:TEMP "boxtui-install-$([guid]::NewGuid()).ps1"
    try {
        Invoke-WebRequest -UseBasicParsing 'https://raw.githubusercontent.com/unkindledfire/singbox-tui/master/install.ps1' -OutFile $installer -ErrorAction Stop
        Unblock-File -LiteralPath $installer -ErrorAction Stop
        powershell.exe -NoProfile -ExecutionPolicy RemoteSigned -File $installer
        if ($LASTEXITCODE -ne 0) { throw 'boxtui installation failed.' }
        $bin = Join-Path $env:LOCALAPPDATA 'Programs\boxtui'
        $env:Path = (@($bin) + @($env:Path -split ';' | Where-Object { $_ -ne $bin })) -join ';'
    } finally {
        Remove-Item -LiteralPath $installer -ErrorAction SilentlyContinue
    }
}
```

安装后直接运行 `boxtui`。安装器会更新用户 PATH。可用 `-Version v1.0.0` 固定版本，或用 `-InstallDir PATH` 指定目录。

在仪表盘按 `u` 查看 sing-box 的最新稳定版，按 `U` 或点击 **Download / update** 下载或更新官方内核。确认后会自动校验发行包和配置，然后启动新版。若新版启动失败，boxtui 会尝试恢复原先运行的内核。

**从源码构建**

使用当前稳定版 Rust。

```bash
cargo build --release --locked
cargo run --locked -- --data-dir ./boxtui-data
cargo run --locked -- --data-dir ./boxtui-data --config ./config.json --sing-box /path/to/sing-box
```

内核路径可省略，boxtui 会从 PATH 查找。运行时页要求配置启用 `experimental.clash_api`。托管配置在回环地址启用该接口，原生 JSON 可照原样运行。启停前可以按 `v` 单独校验配置。

## 配置和订阅

Linux 使用 XDG 配置和数据目录，Windows 使用 `%APPDATA%\boxtui`。使用 `--data-dir` 可以把所有数据放在指定目录。

- `settings.toml` 管理内核路径和 `[preferences]` 下的 Mixed 端口、控制接口端口与密钥、测速 URL、刷新频率、更新代理和 TUN 参数。
- `subscriptions.json` 保存订阅及缓存。配置页支持添加 HTTP(S) 订阅、粘贴节点和设置包含/排除正则、前缀及刷新间隔。
- `profiles/` 保存配置定义。托管配置可选择订阅、测速组和地区组。设置 `raw_config` 可指向原生 JSON，相对路径以配置定义所在目录为基准。使用 `inject_api = true` 可以对生成的运行配置注入控制接口。
- `templates/` 中的 `route.json`、`dns.json` 和 `inbounds.json` 可用 `$EDITOR` 编辑。路由模板可定义本地或远程 `.srs` 规则集及自定义分流规则，模板内相对路径基于此目录。
- `runtime/` 保存校验通过的当前配置和上一份备份。切换配置前会校验，生成的配置可在配置页预览。日志导出保存在 `logs/`。

## 快捷键

| 页面 | 操作 |
| --- | --- |
| 全局 | `1`–`6` 切页，`0` 设置，`?` 帮助，`q` 退出 |
| 仪表盘 | `s` 启动，`x` 停止，`r` 重启，`v` 校验，`m` 切换模式 |
| 仪表盘 | `u` 检查 sing-box 最新版本，`U` 下载或更新 |
| 仪表盘 | `L` 局域网监听，`T` TUN，`P` 系统代理 |
| 节点 | `←`/`→` 切换列表，`/` 搜索，`s` 排序，`t` 测单节点，`T` 测整组，`Enter` 选择 |
| 配置与订阅 | `←`/`→` 切换列表，`a` 添加，`e` 编辑，`x` 删除，`Enter` 应用配置，`p` 预览，`B` 回滚 |
| 配置与订阅 | `r` 刷新订阅，`Space` 启停订阅，`i` 导入，`o` 编辑原生 JSON。表单按 `Ctrl+S` 保存 |
| 规则与模板 | `a` 编辑路由，`d` 编辑 DNS，`n` 编辑入站，`R` 刷新规则 |
| 连接 | `/` 搜索，`s` 排序，`Space` 暂停，`x` 断开所选，`X` 断开全部 |
| 日志 | `d/i/w/e` 筛选级别，`/` 搜索，`Space` 暂停滚动，`E` 导出 |
| 设置 | `e` 编辑，`u` 检查 sing-box 最新版本，`U` 下载或更新 |

在 Linux 和 WSL2 上，系统代理操作会显示可复制到 shell 的环境变量命令。开启 TUN 前会检查当前进程权限和设备。启用 LAN 会让 Mixed 端口监听所有 IPv4 接口，请在可信网络上使用。
