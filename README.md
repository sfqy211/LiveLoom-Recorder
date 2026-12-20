# LiveLoom Recorder

LiveLoom（万象）的分布式 B 站直播文本采集节点，内置轻量 Web 控制台与多账号调度器，支持 **Windows 双击安装包（原生无 WebView）** 与 **Linux 1Panel / 宝塔 Docker 一键部署**。

节点持续连接直播间，将弹幕、礼物、醒目留言、进房、舰长、点赞与场次汇总落盘到本地 SQLite，再异步批量上传至中心站 [LiveLoom Web](https://github.com/sfqy211/LiveLoom-Web)；网络中断时数据留在本地，恢复后自动补传。

- 事件解析、时间归一与消息 ID 来自 [DanmakuKit](https://github.com/sfqy211/DanmakuKit)，与 DeskRadio 和 LiveLoom Web 使用同一份实现
- 上传协议由 [`liveloom-contract`](https://crates.io/crates/liveloom-contract) 定义
- **架构定位**：中心站由官方运维，普通用户只需部署本节点，扫码登录 B 站账号后即可接收中心站默认 UP 主任务或添加自己关注的直播间，挂机贡献归档数据

---

## 快速开始

### 方式一：Windows 安装包（无 WebView，极低内存）

1. 从 [Releases](https://github.com/sfqy211/LiveLoom-Recorder/releases) 下载 `LiveLoom-Recorder-*-windows-x64-setup.exe` 双击安装（免管理员权限，不依赖 WebView2）。
2. 启动后会常驻系统托盘，并在默认浏览器打开本地控制台 `http://127.0.0.1:19610`。
3. 在网页控制台按 3 步完成配置：
   - **节点设置**：填入中心站地址与节点令牌（`LIVELOOM_NODE_TOKEN`），点击「测试连接」；
   - **B 站账号池**：点击「扫码添加 B 站账号」用哔哩哔哩 App 扫码登录（录制需要登录态，避免 B 站匿名降级导致跨节点去重失效）；
   - **采集房间**：等待中心站同步默认 UP 主，或直接输入房间号 / 直播间链接添加关注的主播。

如需自行在 Windows 本地编译：

```powershell
powershell -ExecutionPolicy Bypass -File packaging\windows\build-windows.ps1
```

### 方式二：Linux / 1Panel / 宝塔 Docker 一键部署

在 1Panel 或宝塔面板的「容器编排」中直接粘贴 `docker-compose.yml`（或命令行执行）：

```yaml
services:
  liveloom-recorder:
    image: ghcr.io/sfqy211/liveloom-recorder:latest
    container_name: liveloom-recorder
    restart: unless-stopped
    environment:
      TZ: Asia/Shanghai
      LIVELOOM_SERVER_URL: https://your-liveloom-web.example.com
      LIVELOOM_NODE_TOKEN: lln_你的节点令牌
      LIVELOOM_CONSOLE_PASSWORD: 暴露公网时请设置控制台密码
    ports:
      - "19610:19610"
    volumes:
      - recorder-data:/data

volumes:
  recorder-data:
```

启动后浏览器访问 `http://<服务器IP>:19610` 即可扫码登录 B 站账号并管理采集房间。

### 方式三：命令行 / 源码运行

```sh
# 构建内嵌前端（需 Node 22+）并启动控制台服务
cd web && npm ci && npm run build && cd ..
cargo run --release -- --state ./data serve --open
```

---

## 内置 Web 控制台功能

- **运行概览**：节点在线状态、中心站连通性测试、默认房间同步、上传队列监控与一键 `flush`；
- **B 站账号池**：网页扫码登录、手动导入 Cookie、单账号连接数上限调度、`-352` 临时风控冷却自动恢复、`-101` 失效自动迁移房间；
- **采集房间**：支持输入房间号或 `live.bilibili.com` / `b23.tv` 链接添加、区分「中心站默认 / 本地添加 / 配置文件」来源、随时暂停或移除；
- **节点与扩展管线设置**：配置中心站地址与令牌、预留阶段二「音频字幕识别（ASR）」与「结合字幕与弹幕的 AI 自动解析」参数及用量护栏；
- **实时日志**：按级别筛选与关键字检索，便于排查网络或风控状态。

> 默认仅监听 `127.0.0.1:19610`。若在 Docker 或局域网监听 `0.0.0.0` 且对外暴露，强烈建议通过 `LIVELOOM_CONSOLE_PASSWORD` 或 `--console-password` 开启控制台访问密码保护。

---

## 命令行模式（完全向后兼容）

原有 CLI 子命令全部保留，适合脚本化或无头环境使用：

```sh
# 启动内置控制台服务（不带子命令时默认执行 serve）
liveloom-recorder --state ./data serve --host 127.0.0.1 --port 19610 --open

# 终端扫码保存 Cookie
liveloom-recorder --state ./data login

# 查看采集与上传状态（JSON）
liveloom-recorder --state ./data status

# 手动补传本地待传批次
LIVELOOM_NODE_TOKEN=lln_... liveloom-recorder --state ./data flush --server https://your-liveloom-web.example.com

# 纯命令行录制（单房间或 TOML 多账号配置）
LIVELOOM_NODE_TOKEN=lln_... liveloom-recorder --state ./data --bili-cookie-file ./cookie.txt capture --room 527206 --server https://your-liveloom-web.example.com
LIVELOOM_NODE_TOKEN=lln_... liveloom-recorder --state ./data capture --config recorder.toml --socket /run/liveloom/ingest.sock

# 离线回放原始命令，验证解析与批次生成
liveloom-recorder --state ./data replay --input ./fixtures/room.jsonl
```

---

## 演进路线

- **阶段一（当前）**：纯文本/事件采集 + 内置浏览器控制台 + Windows 原生安装包（无 WebView）+ 1Panel Docker 一键部署 + 中心站默认房间同步。
- **阶段二（规划中）**：可选开启「只拉音频流（FFmpeg `-vn`）→ 静音跳过 + ASR 字幕识别 → 结合字幕与高能弹幕的 AI 自动解析」，复用同一本地持久队列与 `liveloom-contract` 协议上传至中心站。

---

## 开发

```sh
# 前端类型检查与构建
cd web && npm run build

# Rust 单元测试与接口集成测试
cargo test
cargo fmt --all -- --check
```

`tests/core_e2e.py` 为端到端验收脚本，验证落盘、重试、撤回与多节点合并。

## 许可

AGPL-3.0-or-later，详见 [LICENSE](LICENSE)。
