# InkCast — KPW4 番茄小说（`com.dragon.read`）算力卸载与极薄原生墨水屏终端

InkCast 彻底抛弃 Kindle Paperwhite 4（KPW4 / `imx6sll-rex` / 单核 996 MHz Cortex-A9 / 490 MB RAM / Linux 4.1.15-lab126）本地 Android 容器，将番茄小说 APK 卸载至家庭局域网宿主机（Redroid Android 12），KPW4 端仅运行静态编译的原生 C + NEON 客户端（`~530 KB`、`< 6 MB` 峰值 RSS、`IDIV_COUNT=0`），以 `InkCast v1` 认证分块协议直驱 `/dev/fb0`（`mxc_epdc_fb`）。

## 目录结构

- `proto/` — 冻结协议规范 `PROTOCOL.md`、零未对齐 UB 头文件 `inkcast_proto.h`、确定性 LUT v1 / 64×64 蓝噪声生成器 `gen_lut_v1.py` 与跨语言 Golden Vectors `proto/golden/`
- `server/` — 零外部依赖 Rust 服务端 `inkcast_server`（FIPS 180-4 SHA-256 / RFC 2104 HMAC-SHA256 双向握手与 Authenticate-then-Parse 每包 16B MAC、`LZ4_BLOCK` / `LZ4_COMPACT` 行间异或与纯色块省略编码、番茄 LUT v1 + 32×32 脏块差分、EPDC 信用合帧与 GL16 精修调度器、防伪造 UDP 发现、默认 `127.0.0.1:8765` 带会话 Cookie+CSRF 防护的网页中文协同输入）
- `server-app/` — 独立跨平台桌面客户端（Linux 原生 GTK4 / Windows 原生 Win32 零配置离线一键部署，内置 ADB 连接、Kindle USB 挂载自动同步、双频/局域网连通性检测与一键重启）
- `client-kpw4/` — 静态 ARMv7 Cortex-A9 + NEON 客户端 `inkcast-kpw4-arm`、硬件探针 `kpw4-probe-arm`（均满足 `IDIV_COUNT=0`、`ABI 3.2.0`、`<= 1.0 MB`）、单 `in_flight` 写屏障与 3000 ms 超时复位、右下角悬浮无惯性 `▲`/`▼` 翻屏按钮、`/var/local/inkcast/` 原子快照及零 `/mnt/us` 句柄 KUAL 插件
- `android-agent/` — Android 9–15 零压缩 `SurfaceControl + ImageReader + InputManager` 采集与注入代理（`InkcastAgent.java`，含 15s 空闲休眠节能与无惯性翻屏注入）
- `deploy/` — Redroid Android 12 `docker-compose.redroid.yml`、Linux 一键部署入口 `one-click.sh`、fail-closed 番茄小说 + `ADBKeyboard` 预检脚本 `fanqie-setup.sh` 及 Windows 一键安装/卸载脚本（`deploy/windows/`）
- `tools/` — 一键预编译脚本 `prebuild.sh`、Kindle 打包部署脚本 `package-kpw4.sh` 与 Windows 离线整合包构建脚本 `build-windows-bundle.sh`
- `tests/test_e2e_all.sh` — 一键执行全量 Rust/C 构建、ARMv7 `IDIV=0`/`ABI 3.2.0`/`<=1MB` 门禁、跨语言 Golden Parity、负向安全鉴权/CSRF 与 `qemu-arm` 25 页端到端联调

## 一键部署 Redroid

### Linux / WSL2 宿主机

首次部署先安装 Docker、ADB 和 Binder 内核支持。脚本会自动准备 Houdini 构建上下文、启动 Redroid Android 12 容器、等待 ADB 完成启动、安装可用的 ADBKeyboard 与番茄小说 APK，然后启动 InkCast 服务端和 KPW4 模拟器。

```bash
bash deploy/one-click.sh --fanqie-apk /path/to/fanqie.apk
```

如果 APK 已放在 `deploy/apks/fanqie.apk`，可以省略 `--fanqie-apk`。未找到本地 APK 时，脚本会从番茄官网自动下载并校验后安装。默认只监听本机回环地址。终止前台命令会同时清理 InkcastAgent 与服务端进程，Redroid 容器的数据保存在 Docker volume `redroid_data` 中。

### Windows 10/11

Windows 离线包中的桌面客户端提供「一键部署环境」。首次点击会以管理员权限启用 WSL2、安装 BinderFS 内核、导入内置 `InkCast-Redroid` 发行版并自动启动 Redroid。重启完成后，程序会继续启动 Android 环境和 InkCast 服务，不需要 Docker Desktop 或访问 Docker Hub。

构建离线包前需要准备已审核的 `deploy/apks/ADBKeyboard.apk`。番茄小说 APK 可放在 `deploy/apks/fanqie.apk`，也可用 `FANQIE_APK=/path/to/fanqie.apk` 指定。未提供时，目标电脑首次部署会从番茄官网通过 HTTPS 自动下载并校验。`tools/build-windows-bundle.sh` 会将 Redroid 12、libhoudini、ADB 和 WSL2 启动脚本打入 `runtime/`，确保干净电脑点击一次即可使用。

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

Redroid 使用阅读兼容型极简配置。它关闭蓝牙、电话、短信、打印、备份、桌面启动器和诊断组件，保留 WebView、文件选择器、DownloadManager、媒体提供者、字体、权限、安装器、输入法和网络栈，保证登录、下载、漫画图片和网页渲染可用。容器默认使用 12 FPS、384 MB Dalvik 堆和 128 KB 日志缓冲，应用数据保留在持久化卷中。

Windows 端首次点击「一键部署环境」会先检查 `runtime/`。如果用户只拿到单个 EXE 或压缩包未完整解压，程序会从 GitHub Release 下载 `InkCast-Windows-Offline.zip`，校验 `SHA256SUMS.txt` 后补齐 Redroid rootfs、BinderFS 内核、ADB Platform-Tools、ADBKeyboard 和 WSL 启动脚本，再继续启用 WSL2、导入安卓环境、安装番茄小说并启动服务。也可以设置 `INKCAST_WINDOWS_BUNDLE_URL` 指向同一 GitHub 仓库下的固定 Release ZIP。

## 真机 KPW4 首次上机步骤

1. 运行 `bash deploy/start-redroid-sim.sh` 一键启动 Redroid、InkCastAgent、服务端与 KPW4 模拟器。也可以手动启动 Redroid（`deploy/docker-compose.redroid.yml`），安装 `com.dragon.read` 与 `ADBKeyboard.apk`，再运行 `bash deploy/fanqie-setup.sh 127.0.0.1:5550`。
2. 编译并推送 `android-agent/InkcastAgent.java` 至容器 `/data/local/tmp/inkcast-agent.jar`，启动 `inkcast_server`（生成 `0600` 32 字节配对 Token）。
3. 将 `client-kpw4/kual/` 与 `client-kpw4/build/arm/{inkcast-kpw4-arm,kpw4-probe-arm}` 放入 Kindle `extensions/inkcast/`，先从 KUAL 运行 **「运行 KPW4 硬件探针」** 检查 `/var/local/inkcast/probe_report.json`，再配置 `inkcast.conf` 中的 `TOKEN_HEX` 并启动 **「启动 InkCast」**。
