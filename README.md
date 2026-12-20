# InkCast — KPW4 番茄小说（`com.dragon.read`）算力卸载与极薄原生墨水屏终端

InkCast 彻底抛弃 Kindle Paperwhite 4（KPW4 / `imx6sll-rex` / 单核 996 MHz Cortex-A9 / 490 MB RAM / Linux 4.1.15-lab126）本地 Android 容器，将番茄小说 APK 卸载至家庭局域网宿主机（Redroid Android 12），KPW4 端仅运行静态编译的原生 C + NEON 客户端（`~530 KB`、`< 6 MB` 峰值 RSS、`IDIV_COUNT=0`），以 `InkCast v1` 认证分块协议直驱 `/dev/fb0`（`mxc_epdc_fb`）。

## 目录结构

- `proto/` — 冻结协议规范 `PROTOCOL.md`、零未对齐 UB 头文件 `inkcast_proto.h`、确定性 LUT v1 / 64×64 蓝噪声生成器 `gen_lut_v1.py` 与跨语言 Golden Vectors `proto/golden/`
- `server/` — 零外部依赖 Rust 服务端 `inkcast_server`（FIPS 180-4 SHA-256 / RFC 2104 HMAC-SHA256 双向握手与 Authenticate-then-Parse 每包 16B MAC、`LZ4_BLOCK` / `LZ4_COMPACT` 行间异或与纯色块省略编码、番茄 LUT v1 + 32×32 脏块差分、EPDC 信用合帧与 GL16 精修调度器、防伪造 UDP 发现、默认 `127.0.0.1:8765` 带会话 Cookie+CSRF 防护的网页中文协同输入）
- `server-app/` — 独立跨平台桌面客户端（Linux 原生 GTK4 / Windows 原生 Win32，共享跨平台 `ui_model` 状态机与 `deploy_core` 事务/锁/三向配置/归属核验核心层，内置 ADB 连接、Kindle USB 挂载自动同步与双频局域网连通性检测）
- `client-kpw4/` — 静态 ARMv7 Cortex-A9 + NEON 客户端 `inkcast-kpw4-arm`、硬件探针 `kpw4-probe-arm`（均满足 `IDIV_COUNT=0`、`ABI 3.2.0`、`<= 1.0 MB`）、单 `in_flight` 写屏障与 3000 ms 超时复位、右下角悬浮无惯性 `▲`/`▼` 翻屏按钮、`/var/local/inkcast/` 原子快照及零 `/mnt/us` 句柄 KUAL 插件
- `android-agent/` — Android 9–15 零压缩 `SurfaceControl + ImageReader + InputManager` 采集与注入代理（`InkcastAgent.java`，含 15s 空闲休眠节能与无惯性翻屏注入）
- `deploy/` — Redroid Android 12 `docker-compose.redroid.yml`、Linux 模块化统一入口 `redroid.sh`（`deploy/lib/*.sh` + 原有 7 个兼容转发脚本）、跨端单一配置清单 `deploy/config/{redroid-debloat.txt,fanqie-domains.txt}` 及 Windows 权限分离安装/卸载脚本（`deploy/windows/`）
- `tools/` — 一键预编译脚本 `prebuild.sh`（支持 `--require-windows` 发布门禁）、Kindle 打包部署脚本 `package-kpw4.sh` 与 Windows 离线包原子构建校验脚本 `build-windows-bundle.sh` / `verify-windows-bundle.py`
- `tests/test_e2e_all.sh` — 一键执行全量 Rust/C 构建、ARMv7 `IDIV=0`/`ABI 3.2.0`/`<=1MB` 门禁、跨语言 Golden Parity、负向安全鉴权/CSRF 与 `qemu-arm` 25 页端到端联调

## 一键部署 Redroid

### Linux / WSL2 宿主机

统一入口为 `deploy/redroid.sh`（支持 `up` / `host-setup` / `houdini` / `download-fanqie` / `debloat` / `fanqie-setup` / `tune` 子命令；原有的 `one-click.sh`、`start-redroid-sim.sh`、`setup-host.sh`、`fanqie-setup.sh`、`debloat-redroid.sh`、`download-fanqie.sh`、`stage-houdini.sh` 均保留为 100% 参数与退出码兼容的转发入口）。

```bash
bash deploy/redroid.sh up --fanqie-apk /path/to/fanqie.apk
# 或沿用兼容入口：
bash deploy/one-click.sh --fanqie-apk /path/to/fanqie.apk
```

如果 APK 已放在 `deploy/apks/fanqie.apk`，可以省略 `--fanqie-apk`。未找到本地 APK 时，脚本会按 `deploy/config/fanqie-domains.txt` 域名白名单从番茄官网自动下载并校验后安装。默认只监听本机回环地址。终止前台命令会同时清理 InkcastAgent 与服务端进程，Redroid 容器的数据保存在 Docker volume `redroid_data` 中。

### Windows 10/11

Windows 桌面客户端提供统一主按钮 **「一键部署并启动」**（首次点击自动部署并启动服务，就绪后同一按钮直接启停服务）：

- **离线优先 + 事务化断点续传**：本地 `runtime/` 完整且兼容时可直接全程断网离线部署；缺失时在目标同盘暂存目录 `runtime.staging/` 中带实时 `MB / %` 进度与版本绑定断点续传下载 `InkCast-Windows-Offline.zip`，纯 Rust 流式校验 `SHA256SUMS.txt` 后原子切换，仅在阅读服务同步验收就绪后才清理 `runtime.bak`，升级失败自动回滚。
- **权限分离与无损续装**：管理员 UAC 仅执行 WSL2 系统特性、共享内核与防火墙（多用户机器锁引用计数）；`.wslconfig` 三向合并、`HKCU\RunOnce`、WSL 发行版导入/旧版一次性迁移（`config_version = 2`）均以原始登录用户身份运行；需重启时先持久化待续装状态，即使续装进程中断下次正常启动也能自动恢复。
- **双模式安全卸载**：主界面底部「卸载环境」、命令行 `InkCast-Windows.exe --uninstall [--purge-data]` 或「卸载并还原环境.bat」均默认走**保留阅读数据模式**（不注销发行版、按三向差异仅还原程序写入的 `.wslconfig` 键）；**完全卸载**需二次确认并通过 SID / `Lxss BasePath` / 发行版 `instance-id` 归属核验，归属不明时严禁停止或注销无关发行版。

构建离线包前需要准备已审核的 `deploy/apks/ADBKeyboard.apk`。番茄小说 APK 可放在 `deploy/apks/fanqie.apk`，也可用 `FANQIE_APK=/path/to/fanqie.apk` 指定。`tools/build-windows-bundle.sh` 会强制执行 `prebuild.sh --require-windows`，先构建到空临时目录并经 `tools/verify-windows-bundle.py` 全量校验（EXE 一致性、3 个 UTF-8 BOM PowerShell 脚本、内核/ADB/DLL/APK 及 rootfs 内 `config_version == 2`）后再原子替换发布目录，确保失败不破坏旧包。

## 一键离线验证（WSL2 / Linux）

```bash
bash tests/test_e2e_all.sh
```

部署契约检查可以单独运行，不会启动 Docker、WSL 或 Android 容器：

```bash
bash tests/test_deploy_contract.sh
```

服务端会在检测到 Kindle USB 连接后自动同步最新的 KPW4 客户端、KUAL 配置、脚本和配对参数。每次服务端内嵌客户端重新构建都会更新 `extensions/inkcast/VERSION`，下次连接会自动覆盖旧文件。同步使用临时文件和原子替换，后台轮询也会合并重复同步任务。

Kindle 客户端在连接、断线和重连时会显示对应状态，远程画面首帧到达后自动清除状态提示。客户端继续使用脏 tile、Y1/DU4 和压缩差分传输，服务端 UI 的 USB 与网络状态轮询已降低空闲唤醒频率。

Redroid 使用阅读兼容型极简配置（由 `deploy/config/redroid-debloat.txt` 统一维护，Shell 与服务端共用）。它关闭蓝牙、电话、短信、打印、备份、桌面启动器和诊断组件，保留 WebView、文件选择器、DownloadManager、媒体提供者、字体、权限、安装器、输入法和网络栈，保证登录、下载、漫画图片和网页渲染可用。容器默认使用 12 FPS、384 MB Dalvik 堆和 128 KB 日志缓冲，应用数据保留在持久化卷中。

Windows 端可通过 `INKCAST_WINDOWS_BUNDLE_URL` 指定同一 GitHub 仓库下的固定 Release ZIP 下载地址。

## 真机 KPW4 首次上机步骤

1. 运行 `bash deploy/redroid.sh up`（或兼容入口 `bash deploy/start-redroid-sim.sh`）一键启动 Redroid、InkCastAgent、服务端与 KPW4 模拟器。也可以手动启动 Redroid（`deploy/docker-compose.redroid.yml`），安装 `com.dragon.read` 与 `ADBKeyboard.apk`，再运行 `bash deploy/redroid.sh fanqie-setup 127.0.0.1:5550`。
2. 编译并推送 `android-agent/InkcastAgent.java` 至容器 `/data/local/tmp/inkcast-agent.jar`，启动 `inkcast_server`（生成 `0600` 32 字节配对 Token）。
3. 将 `client-kpw4/kual/` 与 `client-kpw4/build/arm/{inkcast-kpw4-arm,kpw4-probe-arm}` 放入 Kindle `extensions/inkcast/`，先从 KUAL 运行 **「运行 KPW4 硬件探针」** 检查 `/var/local/inkcast/probe_report.json`，再配置 `inkcast.conf` 中的 `TOKEN_HEX` 并启动 **「启动 InkCast」**。
