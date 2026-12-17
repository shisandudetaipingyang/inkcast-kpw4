# InkCast — KPW4 番茄小说（`com.dragon.read`）算力卸载与极薄原生墨水屏终端

InkCast 彻底抛弃 Kindle Paperwhite 4（KPW4 / `imx6sll-rex` / 单核 996 MHz Cortex-A9 / 490 MB RAM / Linux 4.1.15-lab126）本地 Android 容器，将番茄小说 APK 卸载至家庭局域网宿主机（Redroid Android 12），KPW4 端仅运行静态编译的原生 C + NEON 客户端（`453 KB`、`6.1 MB` 峰值 RSS、`IDIV_COUNT=0`），以 `InkCast v1` 认证分块协议直驱 `/dev/fb0`（`mxc_epdc_fb`）。

## 目录结构

- `proto/` — 冻结协议规范 `PROTOCOL.md`、零未对齐 UB 头文件 `inkcast_proto.h`、确定性 LUT v1 / 64×64 蓝噪声生成器 `gen_lut_v1.py` 与跨语言 Golden Vectors `proto/golden/`
- `server/` — 零外部依赖 Rust 服务端 `inkcast_server`（FIPS 180-4 SHA-256 / RFC 2104 HMAC-SHA256 双向握手与每包 16B MAC、LZ4 裸块防炸弹编解码、番茄 LUT v1 + 32×32 脏块差分、EPDC 信用合帧与 150 ms GL16 精修调度器、防伪造 UDP 发现、默认 `127.0.0.1:8765` 带 Token+CSRF 防护的网页中文协同输入）
- `client-kpw4/` — 静态 ARMv7 Cortex-A9 + NEON 客户端 `inkcast-kpw4-arm`、硬件探针 `kpw4-probe-arm`（均满足 `IDIV_COUNT=0`、`ABI 3.2.0`、`<= 1.0 MB`）、单 `in_flight` 写屏障与 3000 ms 超时复位、`/var/local/inkcast/` 原子快照及零 `/mnt/us` 句柄 KUAL 插件
- `android-agent/` — Android 11–14 零压缩 `SurfaceControl + ImageReader + InputManager` 采集与注入代理（`InkcastAgent.java`）
- `deploy/` — Redroid Android 12 `docker-compose.redroid.yml` 与 fail-closed 番茄小说 + `ADBKeyboard` 预检脚本 `fanqie-setup.sh`
- `tests/test_e2e_all.sh` — 一键执行全量 Rust/C 构建、ARMv7 `IDIV=0`/`ABI 3.2.0`/`<=1MB` 门禁、跨语言 Golden Parity、负向安全鉴权/CSRF 与 `qemu-arm` 25 页端到端联调

## 一键离线验证（WSL2 / Linux）

```bash
bash tests/test_e2e_all.sh
```

## 真机 KPW4 首次上机步骤

1. 在宿主机启动 Redroid（`deploy/docker-compose.redroid.yml`），安装 `com.dragon.read` 与 `ADBKeyboard.apk`，运行 `bash deploy/fanqie-setup.sh 127.0.0.1:5550`。
2. 编译并推送 `android-agent/InkcastAgent.java` 至容器 `/data/local/tmp/inkcast-agent.jar`，启动 `inkcast_server`（生成 `0600` 32 字节配对 Token）。
3. 将 `client-kpw4/kual/` 与 `client-kpw4/build/arm/{inkcast-kpw4-arm,kpw4-probe-arm}` 放入 Kindle `extensions/inkcast/`，先从 KUAL 运行 **「运行 KPW4 硬件探针」** 检查 `/var/local/inkcast/probe_report.json`，再配置 `inkcast.conf` 中的 `TOKEN_HEX` 并启动 **「启动 InkCast」**。
