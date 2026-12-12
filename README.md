# LiveLoom Recorder

LiveLoom（万象）的 B 站直播文本采集节点。连接直播间，把弹幕、礼物、醒目留言等事件
按 B 站下发的时间戳记录到本地 SQLite，再上传到 [LiveLoom Web](https://github.com/sfqy211/LiveLoom-Web) 归档服务。

- 事件类型、时间归一与消息 ID 来自 [DanmakuKit](https://github.com/sfqy211/DanmakuKit)，与
  DeskRadio 客户端和 LiveLoom Web 使用同一份实现
- 上传协议由 [`liveloom-contract`](https://crates.io/crates/liveloom-contract) 定义
- 先落盘再上传：网络中断时数据留在本地，恢复后自动补传

## 录制需要 B 站账号

匿名连接会被 B 站降级：弹幕缺 `uid`、用户名打码成 `0***`、部分事件不带时间戳。
这会让跨节点去重的 `id` 失去唯一性，所以**登录是硬性要求**，未配置时直接拒绝启动。

### 扫码登录

```sh
cargo run --release -- --state ./data login
```

终端会打印二维码，同时在 `<state>/login-qr.png` 存一份图片。用哔哩哔哩 App 扫码确认后，
Cookie 写入 `<state>/bili-cookie.txt`。

多个账号用不同的 `--state` 或 `--out`：

```sh
cargo run --release -- --state ./node-a login --out ./node-a/cookie.txt
cargo run --release -- --state ./node-b login --out ./node-b/cookie.txt
```

### 直接用已有 Cookie

```sh
export LIVELOOM_BILI_COOKIE="SESSDATA=...; bili_jct=...; DedeUserID=..."
```

或：

```sh
cargo run --release -- --bili-cookie-file ./cookie.txt --state ./data capture --room 527206
```

至少需要 `SESSDATA` 和 `bili_jct`。启动时会用 nav 接口校验登录态，无效则退出。

## 录制

```sh
cargo run --release -- \
  --state ./data \
  --bili-cookie-file ./cookie.txt \
  capture --room 527206 \
  --socket /run/liveloom/ingest.sock
```

上传目标二选一：

| 参数 | 用途 |
| --- | --- |
| `--socket <path>` | 与本机 API 共享的 Unix socket（容器部署推荐） |
| `--server <url>` | HTTPS 服务地址；回环地址允许 HTTP |

节点令牌通过 `LIVELOOM_NODE_TOKEN` 提供，由 LiveLoom Web 管理员签发。

## 其他命令

```sh
# 查看采集与上传状态（JSON）
liveloom-recorder --state ./data status

# 补传本地待传批次
LIVELOOM_NODE_TOKEN=... liveloom-recorder --state ./data flush --socket /run/liveloom/ingest.sock

# 用录好的原始命令回放，验证解析与批次生成（不连 B 站）
liveloom-recorder --state ./data replay --input ./fixtures/room.jsonl
```

## 容器部署

```sh
docker build -t liveloom-recorder .
docker run -d --name recorder \
  -e LIVELOOM_NODE_TOKEN=lln_xxx \
  -e LIVELOOM_BILI_COOKIE="SESSDATA=..." \
  -v recorder-data:/data \
  -v liveloom-web_ingest:/run/liveloom \
  liveloom-recorder \
  capture --socket /run/liveloom/ingest.sock --room 527206
```

`ingest` 卷必须与 LiveLoom Web 的 API 容器共享，socket 才能连通。

## 归档范围

只收录 `id` 与时间都来自 B 站 payload 的事件：`danmaku`、`gift`、`entry`、
`superChat`、`guard`、`like`。

内核里有几类事件的 `id` 或时间依赖本机时钟（开播标记、房间统计等），两个节点会得到
不同值，因此不进归档。详见 `src/capture.rs` 的 `ARCHIVE_EVENT_TYPES`。

## 开发

```sh
cargo test        # 单元测试
cargo fmt --all -- --check
cargo check
```

`tests/core_e2e.py` 是端到端验收脚本，跑落盘、重试、撤回与多节点合并。需要 Python 和
PostgreSQL 二进制（`initdb` / `pg_ctl`）；它假设 LiveLoom Web 的 API 二进制在
`../LiveLoom-Web/target/debug/`。

## 许可

AGPL-3.0-or-later，详见 [LICENSE](LICENSE)。
