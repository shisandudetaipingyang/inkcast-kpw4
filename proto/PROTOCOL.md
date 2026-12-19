# InkCast v1 二进制协议规范

## 1. 适用范围与字节序

本文件冻结 InkCast v1。所有整数均为 Little-Endian。实现必须通过逐字节读写访问多字节字段，禁止把网络缓冲区强制转换为结构体，也禁止任何未对齐访问。协议没有隐式填充字节。

TCP 会话使用固定 16 字节包头。握手阶段的四个包不带会话 MAC，握手完成后每一个包都必须带 MAC。

## 2. TCP 包格式

| 偏移 | 长度 | 字段 | 约束 |
|---:|---:|---|---|
| 0 | 4 | magic | `u32 = 0x314B4E49`，字节为 `49 4E 4B 31`（`INK1`） |
| 4 | 1 | version | `u8 = 1` |
| 5 | 1 | msg_type | 见消息表 |
| 6 | 2 | flags | bit0 为 `KEYFRAME`（`0x0001`），bit2 为 `SCROLL_NAV`（`0x0004`，仅允许在 `MSG_FRAME_DELTA` 上携带，表示当前页面支持客户端右侧悬浮 `▲`/`▼` 按钮），其余位（掩码 `0xFFFA`）必须为 0，否则拒接 |
| 8 | 4 | seq | `u32`，握手后严格单调递增，重复或回退拒绝；达到或超过 `0xFFFF0000` 时主动断连并重握手 |
| 12 | 4 | payload_len | `u32`，不含会话 MAC，全局上限 `2,097,152`（握手包按固定长度校验，认证后的 C2S 控制面消息上限 `256` 字节） |

握手包线长为 `16 + payload_len`。握手完成后的线长为 `16 + payload_len + 16`。最后 16 字节是截断 HMAC-SHA256，会话密钥按方向选择，覆盖包头和 payload。接收端必须遵守 **Authenticate-then-Parse** 原则：先校验固定字段长度与 16 字节会话 MAC，再校验 `seq` 单调递增与 `0xFFFF0000` 重协商阈值，避免未认证伪造包干扰会话状态机。v1 已取消可选 CRC32，完整性和认证统一由 MAC 提供。

## 3. 四步握手

握手包不带会话 MAC。客户端先发送 HELLO，服务端发送 CHALLENGE，客户端发送 AUTH，服务端发送 WELCOME。所有字段按 Little-Endian 编码。

### MSG_HELLO `0x01`，24 字节

| 偏移 | 长度 | 字段 |
|---:|---:|---|
| 0 | 2 | `panel_w` |
| 2 | 2 | `panel_h` |
| 4 | 4 | `caps`（能力位掩码，支持协商 `CAP_COMPACT_CODEC = 0x00000008` 与 `CAP_SCROLL_NAV = 0x00000010`） |
| 8 | 16 | `client_nonce` |

### MSG_CHALLENGE `0x02`，24 字节

| 偏移 | 长度 | 字段 |
|---:|---:|---|
| 0 | 16 | `server_nonce` |
| 16 | 4 | `server_caps`（服务端协商能力位，与 `Hello.caps` 按位与启用 `CAP_COMPACT_CODEC` / `CAP_SCROLL_NAV`） |
| 20 | 2 | `lut_ver` |
| 22 | 2 | `reserved`，必须为 0 |

### MSG_AUTH `0x03`，32 字节

`client_hmac = HMAC-SHA256(token, client_nonce || server_nonce || "INK1-C2S")`。

### MSG_WELCOME `0x04`，36 字节

| 偏移 | 长度 | 字段 |
|---:|---:|---|
| 0 | 1 | `status`：0 `OK`，1 `BAD_AUTH`，2 `VER_MISMATCH`，3 `RATE_LIMITED` |
| 1 | 1 | `reserved`，必须为 0 |
| 2 | 2 | `web_port` |
| 4 | 32 | `server_hmac` |

`server_hmac = HMAC-SHA256(token, server_nonce || client_nonce || "INK1-S2C")`。

握手完成后派生方向密钥。令 `transcript = hello_payload(24B) || challenge_payload(24B)`，则

- `k_c2s = HMAC-SHA256(token, transcript || "INK1-K-C2S")`
- `k_s2c = HMAC-SHA256(token, transcript || "INK1-K-S2C")`

## 4. 业务消息

### MSG_FRAME_DELTA `0x10`

payload 先放 24 字节帧元头，再放压缩或原始载荷。

| 偏移 | 长度 | 字段 | 约束 |
|---:|---:|---|---|
| 0 | 4 | `frame_id` |
| 4 | 1 | `wfm` | `DU=1`，`GC16=2`，`A2=4`，`GL16=5`，`GLR16=6`，`DU4=7` |
| 5 | 1 | `pixel_fmt` | `Y1=1`，`Y4=2`，`Y8=3` |
| 6 | 1 | `codec` | `RAW=0`，`LZ4_BLOCK=1`，`LZ4_COMPACT=2`（需双方协商 `CAP_COMPACT_CODEC`） |
| 7 | 1 | `lut_ver` | 必须为 1 |
| 8 | 2 | `bbox_x` |
| 10 | 2 | `bbox_y` |
| 12 | 2 | `bbox_w` |
| 14 | 2 | `bbox_h` |
| 16 | 2 | `tile_count` | 不得超过 1564 |
| 18 | 2 | `reserved` | 必须为 0 |
| 20 | 4 | `uncompressed_len` | `RAW`/`LZ4_BLOCK` 时必须等于 `tile_count * rec_size`；`LZ4_COMPACT` 时必须满足 `tile_count * 3 <= uncompressed_len <= tile_count * (pix_bytes + 3)` 且通过溢出检查 |

### GRID_V1

GRID_V1 固定为 1072x1448，使用 32x32 tile，横向 34 个、纵向 46 个，共 1564 个。原点为 `(0,0)`，行优先编号 `tile_idx = ty*34 + tx`。每条记录为 `[u16 tile_idx][pixels]`。

- Y1 每 tile 128 字节，MSB-first，0 表示黑、1 表示白。
- Y4 每 tile 512 字节，偶数 x 使用 high nibble，奇数 x 使用 low nibble。
- Y8 每 tile 1024 字节，灰度字节为 `(n<<4)|n`。

因此记录长度分别为 130、514、1026 字节。接收端必须检查 `uncompressed_len == tile_count * rec_size`，检查 `tile_idx < 1564`，并拒绝重复 `tile_idx`。RAW 载荷应能逐条解析。LZ4_BLOCK 解压后必须执行同样检查。tile 记录不得跨越 payload 边界。

#### `LZ4_COMPACT`（`codec = 2`）

仅当双方在握手 `caps` 中均声明 `CAP_COMPACT_CODEC (0x00000008)` 时启用。载荷为单块 LZ4 压缩流，精确解压到 `uncompressed_len` 字节后，由两部分紧邻拼接而成：

1. **Tile 头表**（长度 `tile_count * 3` 字节）：每项为 `[tile_idx: u16][mode: u8]`：
   - `0x80` — 纯白块（全 `0xFF`），不占后续像素区；
   - `0x81` — 纯黑块（全 `0x00`），不占后续像素区；
   - `0x00` — 原始像素（占 `pix_bytes` 字节）；
   - `0x01` — 1 行步长行间异或（`XOR_ROW1`，步长 `row_bytes` = Y1:4 / Y4:16 / Y8:32，解码时从 `k = stride` 起顺序执行 `b[k] ^= b[k - stride]`）；
   - `0x02` — 4 行步长行间异或（`XOR_ROW4`，步长 `row_bytes * 4`）。
2. **混合块像素区**（长度 `mixed_count * pix_bytes` 字节）：按头表中非纯色块出现顺序紧密排列。

接收端必须在写入帧缓冲前执行两遍严格校验：`tile_idx < 1564`、无重复 `tile_idx`、`mode` 合法且 `tile_count * 3 + mixed_count * pix_bytes == uncompressed_len`。

### MSG_FRAME_ACK `0x11`，16 字节

`frame_id(u32@0)`、`status(u8@4)`、`wfm_used(u8@5)`、`pending_tiles(u16@6)`、`decode_us(u32@8)`、`epdc_us(u32@12)`。

`status` 为 0 `OK`，1 `BUSY_DROPPED`，2 `DECODE_ERR`，3 `EPDC_ERR`，4 `NEED_KEYFRAME`。

### MSG_KEYFRAME_REQ `0x12`，4 字节

`reason(u8@0)` 为 1 `INIT`、2 `RECONNECT`、3 `DECODE_ERR`、4 `MANUAL_GC16`。`reserved(u8[3]@1)` 必须全为 0。

### MSG_TOUCH_EVENT `0x20`，12 字节

`slot(u8@0)`、`action(u8@1)`、`x(u16@2)`、`y(u16@4)`、`pressure(u16@6)`、`client_ts_ms(u32@8)`。

`action` 为 0 `DOWN`、1 `MOVE`、2 `UP`、3 `CANCEL`。

### MSG_KEY_CMD `0x21`，4 字节

`cmd(u8@0)` 为 1 `BACK`、2 `HOME`、3 `VOL_UP`、4 `VOL_DOWN`、5 `FORCE_GC16`、6 `SET_MODE`（0=Adaptive / 1=Fast / 2=Crisp）、7 `SET_TONE`（0=Reading / 1=Standard / 2=DarkInvert）、8 `ANTI_FLICKER`（0=On / 1=Off）、9 `ULTRA_Y1`（0=Smart4LevelY4 / 1=UltraLiteY1）、10 `SCROLL_UP`（无惯性向上翻屏）、11 `SCROLL_DOWN`（无惯性向下翻屏）。`arg(u8@1)` 为命令参数，`reserved(u16@2)` 必须为 0。

### MSG_PING `0x30` / MSG_PONG `0x31`，各 8 字节

`ts_us(u64@0)`。

## 5. UDP 发现协议

UDP 端口为 `8767`。请求固定 32 字节。

| 偏移 | 长度 | 字段 |
|---:|---:|---|
| 0 | 4 | magic，ASCII `INKD` |
| 4 | 1 | `ver=1` |
| 5 | 3 | `rsv`，必须全为 0 |
| 8 | 16 | `client_nonce` |
| 24 | 8 | `unix_ts` |

响应固定 64 字节。

| 偏移 | 长度 | 字段 |
|---:|---:|---|
| 0 | 4 | magic，ASCII `INKR` |
| 4 | 1 | `ver=1` |
| 5 | 1 | `rsv`，必须为 0 |
| 6 | 2 | `tcp_port` |
| 8 | 4 | `ipv4` |
| 12 | 2 | `web_port` |
| 14 | 2 | `flags` |
| 16 | 16 | `client_nonce`，原样回显 |
| 32 | 32 | `hmac_tag = HMAC-SHA256(token, bytes[0..32])` |

服务端必须校验时间戳处于当前 Unix 时间的 ±10 秒窗口，并按源 IP 限流。发现响应的 HMAC 覆盖前 32 字节，仍使用 Little-Endian 字段。

## 6. 拒绝条件

魔数、版本、保留位、flags 保留位、payload 上限、消息固定长度、帧元数据、tile 范围、tile 重复、解压长度溢出、MAC、序列号或发现时间窗任一校验失败，都必须拒绝对应消息。序列号达到 `0xFFFF0000` 时主动断连并重新握手。
