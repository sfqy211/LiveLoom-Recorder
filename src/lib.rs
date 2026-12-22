//! LiveLoom Recorder 的实现库。
//!
//! 可执行文件 `liveloom-recorder` 只是薄薄一层壳（见 `main.rs`），所有逻辑都在
//! 这里，集成测试可以直接拿 [`cli::Cli`]、[`runtime::RecorderRuntime`] 与
//! [`web::router`] 来测。
//!
//! # 模块一览
//!
//! | 模块 | 职责 |
//! | --- | --- |
//! | [`cli`] | 命令行定义与各子命令的流程（`serve` / `login` / `capture` / `replay` / `flush` / `status`） |
//! | [`runtime`] | 常驻录制运行时：账号、房间、调度与后台循环，全部支持热更新 |
//! | [`web`] | Web 控制台：Axum 路由、登录鉴权、前端静态资源 |
//! | [`tray`] | 系统托盘（仅 Windows） |
//! | [`bilibili`] | B 站登录态、房间探测、弹幕连接 |
//! | [`capture`] | 把弹幕帧解析成归档事件并落库 |
//! | [`scheduler`] | 多账号多房间的分配与迁移 |
//! | [`store`] | SQLite：归档、上传队列、设置、受管账号与房间 |
//! | [`hub`] | 中心站：上传目标、连通性测试、默认房间同步 |
//! | [`uploader`] | 弹幕批次上传 |
//! | [`pipeline`] | Stage 2 流水线的配置与数据契约（音频转字幕、AI 分析） |
//! | [`local_asr`] | 本地 sherpa-onnx 识别引擎：模型目录解析、流式/离线识别 |
//! | [`update`] | 自动更新：检查 GitHub Release、下载校验并替换重启（Windows / Linux） |
//! | [`logs`] | 运行日志：终端与控制台共用一条日志流 |
//! | [`guild`] | 主播所属公会查询 |

pub mod analyzer;
pub mod asr;
pub mod bilibili;
pub mod capture;
pub mod cli;
pub mod guild;
pub mod hub;
pub mod local_asr;
pub mod logs;
pub mod pipeline;
pub mod runtime;
pub mod scheduler;
pub mod singing;
pub mod store;
pub mod tray;
pub mod update;
pub mod uploader;
pub mod web;
