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
   - **节点设置与账号绑定**：填入中心站地址，在「中心站账号与设备绑定」用万象台账号登录（首次注册贡献者账号需管理员提供的邀请码），自动签发并保存设备凭据；也可以手动填写节点令牌（`LIVELOOM_NODE_TOKEN`），然后点「测试连接」；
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

### 方式三：Linux 原生发行包

根据系统架构从 Releases 下载对应的 tar.gz 和校验文件，将整个压缩包解压到独立目录。以 v0.1.2 为例：

~~~bash
archive="LiveLoom-Recorder-0.1.2-linux-$(uname -m).tar.gz"
sha256sum -c "$archive.sha256"
mkdir -p liveloom-recorder
tar -xzf "$archive" -C liveloom-recorder
cd liveloom-recorder
./liveloom-recorder --state ./data serve
~~~

控制台默认监听 127.0.0.1:19610。原生包面向 glibc Linux（推荐 Debian 12、Ubuntu 24.04 或更新版本），请保留程序旁边的 models 和 ffmpeg 目录。旧版单文件更新器只替换程序，首次升级请手动解压完整发行包到原安装目录。升级已有节点后可在「节点与管线设置」选择内置中文流式模型并开启演唱识别。

### 方式四：命令行 / 源码运行

```sh
# 构建内嵌前端（需 Node 22+）并启动控制台服务
cd web && npm ci && npm run build && cd ..
cargo run --release -- --state ./data serve --open
```

---

## 内置 Web 控制台功能

- **运行概览**：节点在线状态、中心站连通性测试、默认房间同步、上传队列监控与一键 `flush`。后台检测与「测试连接」通过 `GET /api/v1/recorder/me` 查询设备、账号和中心站已接收的三类数量，支持手填令牌和账号绑定。旧版中心站返回 404 时继续探测默认房间接口。
- **默认房间**：超级管理员在中心站「默认房间」维护清单。节点通过 `GET /api/v1/node/rooms` 同步房间号、备注和启停状态。手动添加的房间保留本地设置，已在节点删除的默认房间会被跳过。
- **B 站账号池**：网页扫码登录、手动导入 Cookie、单账号连接数上限调度、`-352` 临时风控冷却自动恢复、`-101` 失效自动迁移房间；
- **采集房间**：支持输入房间号或 `live.bilibili.com` / `b23.tv` 链接添加、区分「中心站默认 / 本地添加 / 配置文件」来源、随时暂停或移除；
- **节点与扩展管线设置**：配置中心站地址与令牌，或通过「中心站账号与设备绑定」用万象台账号登录并自动签发设备凭据（调用 `POST /api/v1/recorder/login`，支持首次注册邀请码，失败原因中文提示）；以及「音频字幕识别（ASR）」与「结合字幕与弹幕的 AI 自动解析」参数、一键测试连接与用量护栏；单个房间可在「采集房间」页三态覆盖（跟随全局 / 强制开启 / 关闭）并一键「立即解析」；
- **版本与自动更新**：查看当前版本、检查 GitHub Releases 新版本、展示更新说明与下载进度；发现更新会自动下载当前平台安装包、校验 SHA-256、替换程序并优雅重启（Windows x64 与 Linux x86_64 / aarch64 原生运行支持；Docker 容器内提示拉取最新镜像）。自动更新开关默认开启，可单独关闭。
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

### 直播字幕与演唱时间轴

Windows 安装包、便携包、Linux 发行包和 Docker 镜像均内置 FFmpeg、中文流式 Zipformer Small CTC INT8 和两级歌声模型。首次启动默认开启本地流式字幕和演唱识别。已有配置可以在「节点与管线设置」中选择本地识别、使用内置中文流式模型，并开启「识别演唱片段」。每个房间沿用音频字幕开关与时长上限。自定义模型需支持流式 ASR。源码运行可设置环境变量 LIVELOOM_MODELS_DIR 指向含 zh、ced、zip 的目录。

AI 总结默认关闭。需要时在「节点与管线设置」填写 OpenAI 兼容 API 的 Base URL、模型名及服务所需的 API Key，再开启 AI 自动解析。升级时会关闭旧预览版自动启用的本地总结，已配置的 API 仍可使用。歌名提示只从开唱前后明确报幕且带书名号的字幕提取，标为待确认。新版上传含识别版本元数据，请先升级 Web。旧版 Web 的歌曲入口会拒收新字段。

录制时一条双声道音频流同时提供字幕输入与歌声特征，按 20 秒推进并保留左右上下文。演唱结束通常约一分钟后定稿，断流时结算尾段。歌曲事件使用 Unix 毫秒，独立进入 SQLite 上传队列并发送到 POST /api/v1/songs。需配置中心站和节点凭据，场次详情的 songs 数组返回演唱区间。点击 Web 端「演唱片段」中的时间可查看同期弹幕。

### 从录播提取歌曲候选

```sh
liveloom-recorder detect-songs --input live.mp4 --models ./models --subtitles live.srt --min-song-secs 60 > songs.json
```

需要 FFmpeg 和本地歌声模型包。可通过 `--ffmpeg` 指定程序路径，省略 `--subtitles` 时仅分析音频。
模型根目录下的 `ced/` 和 `zip/` 各包含 `model.int8.onnx`、`class_labels_indices.csv` 和 `forest.json`。
前两项分别来自 CED Tiny 和 Zipformer Small 的 AudioSet 模型。两份 `forest.json` 是配套的校准分类器，分别接收 324 和 336 维特征。Windows 包内的 models 目录已包含这些文件。

输出的 `songs` 按录播时间排序，`start_ms` 和 `end_ms` 为相对录播起点的毫秒数，结束位置不含在区间内。
默认先合并短暂停顿和最长 36 秒的连续音乐间奏，再保留跨度至少 60 秒且歌声占比至少一半的片段。
`singing_ms` 只计判为歌声的时间。`needs_review` 标出依赖弱歌声判断的候选。播放的歌曲、跟唱和现场演唱均可能入选。

---

## 阶段二：字幕识别与 AI 自动解析

在「节点与管线设置」中分别开启「音频抽取与字幕识别（ASR）」和「AI 自动解析」（支持全局开关与房间级三态覆盖），房间开播后节点会自动：

1. **只拉音频流**：调用 B 站 `getRoomPlayInfo` 优先取纯音频流（`only_audio=true`），用 FFmpeg 抽取 `chunk_secs`（默认 60 秒）的 16 kHz 单声道 48 kbps MP3 分片，**不落盘视频**；临时音频转写完即删除。开启静音跳过时（`-35dB` 持续 2 秒以上）整块几乎无声的分片直接跳过，不浪费转写额度。
2. **ASR 字幕识别**：把音频分片送到 OpenAI 兼容 `/audio/transcriptions` 接口（需要分句时间戳时自动请求 `verbose_json`，服务不支持则退回整段 `text`），换算到场次时间轴后作为 `SubtitleBatch` 入本地 outbox（`kind=subtitle_batch`），上传到中心站 `POST /api/v1/subtitles`。
   - **本地识别（`provider = local_sherpa`）**：在 Recorder 进程内直接加载 sherpa-onnx 模型，不需要外部服务或 API Key；在设置页把「本地模型目录」指向包含 `.onnx` 与 `tokens.txt`（或 `tokenizer`）的模型目录即可，模型格式与 DeskRadio 相同（可复用 DeskRadio 下载的模型目录，可选 `model.meta.json` 标记模型类型）。流式模型（transducer / paraformer / ctc）自动走连续 PCM 采集 + `OnlineRecognizer`，按端点实时产出定稿字幕；离线模型（SenseVoice / FireRed / Qwen3）按分片识别，若模型目录上级有 `_vad/silero_vad_v5.onnx` 会优先用 VAD 切句，唱歌/音乐导致 VAD 覆盖率不足时自动退回整块识别。
3. **联合字幕与弹幕的 AI 解析**：字幕仍每 60 秒分片实时转写上传，但**不是每批字幕都调模型**——满足以下任一条件就聚合分析一次：① 距上次分析满 `analysis_interval_secs` 秒（默认 300 秒 / 5 分钟，可配 30–3600 秒）；② 自上次分析后累计新增弹幕达到 `analysis_min_danmaku` 条（默认 100 条，可配 0–1000，0 表示关闭条数触发）。每次把这段时间内累计的新字幕与该时段弹幕（含 SC / 礼物 / 舰长等高价值事件）聚合一次，送给 OpenAI 兼容 `/chat/completions`，解析出总结、高光时刻（`highlights`）、话题与关键词，作为 `AiAnalysisReport` 入 outbox（`kind=ai_analysis`），上传到中心站 `POST /api/v1/analyses`；下播时会把尾段内容补做一次收尾分析；也可以在房间卡片上点「立即解析」手动触发当前最近内容的分析。
4. **预算与限流护栏**：单场转写分钟数上限（`max_asr_minutes_per_session`，默认 300）、单场对话 Token 上限（`max_chat_tokens_per_session`，默认 300000）在调用前预估拦截；429 / 5xx 按退避重试并遵守 `Retry-After`，密钥（`api_key`）仅保存在本地数据库，接口返回与日志均打码。

> 中心站 `LiveLoom-Web` 已提供 `POST /api/v1/subtitles` 与 `POST /api/v1/analyses` 两个接收端点（以及公开读取 `GET /api/v1/sessions/{id}/subtitles`、`GET /api/v1/sessions/{id}/analyses`）；中心站未升级或暂不可用时，字幕批次与 AI 报告会保留在本地 outbox 等待重试，不影响弹幕上传。设备凭据归属的账号可在中心站「我的设备」查看和撤销。

---

## 自动更新与发布

### 节点端：检查更新与自动升级

「设置 → 版本与自动更新」卡片提供：

- **当前版本 / 最新版本 / 最近检查时间** 与更新阶段状态（尚未检查、检查中、已是最新、发现新版本、下载中、安装重启中、更新失败）；
- **检查更新**：调用 `POST /api/v1/update/check` 读取 GitHub Releases 最新版本；开启自动更新时，发现新版本会继续下载、校验 SHA-256、替换程序并重启；
- **立即下载并更新**：自动更新关闭时，可手动触发 `POST /api/v1/update/apply` 安装已发现的新版本；
- **自动检查并安装更新**：默认开启（`auto_update_enabled`，可在设置里单独开关）。开启后节点启动约 20 秒检查一次，之后每 6 小时检查一次；发现新版本自动完成下载、校验与重启。手动打开开关会立刻触发一次检查。

工作方式：

1. 通过 GitHub API `GET /repos/sfqy211/LiveLoom-Recorder/releases/latest` 获取最新版本并按 `X.Y.Z` 比较（`v` 前缀自动忽略）；
2. 按当前平台与架构选择发布包：Windows x64 使用 `*-windows-x64-portable.zip`，Linux x86_64 使用 `*-linux-x86_64.tar.gz`，Linux aarch64 使用 `*-linux-aarch64.tar.gz`；
3. 下载到 `<数据目录>/updates/`，校验文件大小与 GitHub Release 提供的 `sha256` 摘要；
4. 启动系统更新脚本等待旧进程优雅退出 → 解压 → 原子替换可执行文件 → 以原启动参数重新拉起（Windows 去除 `--open`，避免更新后重复弹出浏览器；新进程在后台隐藏启动）；旧进程的控制台 HTTP 服务会在 10 秒内优雅关闭，更新完成后页面自动刷新到新版本；
5. **Docker 容器内**（设置 `LIVELOOM_CONTAINER=1` 或存在 `/.dockerenv`）不会自替换二进制，只提示发现新版本并引导拉取最新镜像；其他不支持的平台/架构同样给出发布页链接供手动下载。

权限与安全注意：

- 替换程序需要当前账号能写入可执行文件所在目录：Windows 按用户目录安装可直接更新；若安装在只读目录或以服务账号运行，请赋予权限或以管理员/root 运行；
- Linux 手动部署到 `/usr/local/bin` 等 root 目录时，需以 root 运行节点或手动替换二进制；Docker 部署请更新镜像；
- 更新接口、开关与状态：`GET /api/v1/update`、`POST /api/v1/update/check`、`POST /api/v1/update/apply`、设置项 `auto_update_enabled`；可通过 `LIVELOOM_UPDATE_API_BASE` 指向 GitHub API 镜像（默认 `https://api.github.com`，遵循系统/环境代理设置）。

### 发布端：GitHub Actions 自动打包

`.github/workflows/release.yml` 在以下场景自动打包并发布：

- 修改 `Cargo.toml` 的 `version`（例如 `0.1.0` → `0.2.0`）后推送到 `master`：检测到对应标签 `v0.2.0` 尚不存在，自动开始打包；
- 推送 `v*` 标签：校验标签与 `Cargo.toml` 版本一致后打包；
- 手动触发 `workflow_dispatch`。

工作流会产出并附加到 GitHub Release `vX.Y.Z`（同时更新 `ghcr.io/sfqy211/liveloom-recorder` 的 `vX.Y.Z`、`X.Y.Z`、`latest` 多架构镜像）：

- `LiveLoom-Recorder-<version>-windows-x64-setup.exe`（Inno Setup 安装包，免管理员权限、原生无 WebView）与 `.sha256`；
- `LiveLoom-Recorder-<version>-windows-x64-portable.zip` 与 `.sha256`；
- `LiveLoom-Recorder-<version>-linux-x86_64.tar.gz` 与 `.sha256`；
- `LiveLoom-Recorder-<version>-linux-aarch64.tar.gz` 与 `.sha256`。

构建机按清单获取并校验模型和 FFmpeg，Linux 各架构直接从对应镜像导出原生包。发布前用空配置检查内置 ASR 和歌声检测能否启动，并确认 AI 总结默认关闭。CI 会同步锁文件中 Recorder 自身的版本，依赖项仍按锁文件构建。

日常发版只需修改 `Cargo.toml` 版本号并提交，推送 `master` 后等待 Actions 完成即可在老节点控制台看到新版本并自动更新。

---

## 演进路线

- **阶段一（已完成）**：纯文本/事件采集 + 内置浏览器控制台 + Windows 原生安装包（无 WebView）+ 1Panel Docker 一键部署 + 中心站默认房间同步。
- **阶段二（已完成）**：可选开启「只拉音频流（FFmpeg `-vn`）→ 静音跳过 + ASR 字幕识别 → 结合字幕与弹幕的 AI 自动解析」，复用同一本地持久队列与独立更新通道上传至中心站。
- **中心站联动**：场次页可展开并搜索字幕，查看分时段 AI 总结、高光、话题和关键词。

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
