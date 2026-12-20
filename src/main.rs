//! `liveloom-recorder` 可执行入口。
//!
//! 实现都在库 `liveloom_recorder` 里；这里只负责解析命令行。出错时由运行时
//! 把错误打印到 stderr，并以非零状态码退出。

use clap::Parser;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    liveloom_recorder::cli::run(liveloom_recorder::cli::Cli::parse()).await
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use liveloom_recorder::cli::{Action, Cli, UploadTarget};
    use std::path::Path;

    /// 双击可执行文件时没有任何参数：这时要直接进控制台，而不是打印用法。
    #[test]
    fn no_subcommand_is_serve() {
        let cli = Cli::parse_from(["liveloom-recorder"]);
        assert!(cli.action.is_none());
        // 显式写出 `serve` 和不写是一样的。
        let explicit = Cli::parse_from(["liveloom-recorder", "serve"]);
        assert!(matches!(explicit.action, Some(Action::Serve { .. })));
    }

    #[test]
    fn serve_accepts_its_own_flags_after_the_subcommand() {
        let cli = Cli::parse_from([
            "liveloom-recorder",
            "serve",
            "--host",
            "0.0.0.0",
            "--port",
            "9000",
            "--open",
            "--no-tray",
            "--console-password",
            "s3cret",
            "--server",
            "https://liveloom.example.com",
            "--room",
            "527206",
            "--room",
            "7",
            "--config",
            "recorder.toml",
            "--account-capacity",
            "4",
        ]);
        let Some(Action::Serve {
            host,
            port,
            open,
            no_tray,
            console_password,
            server,
            room,
            config,
            account_capacity,
            ..
        }) = cli.action
        else {
            panic!("expected serve");
        };
        assert_eq!(host, "0.0.0.0");
        assert_eq!(port, 9000);
        assert!(open);
        assert!(no_tray);
        assert_eq!(console_password.as_deref(), Some("s3cret"));
        assert_eq!(server.as_deref(), Some("https://liveloom.example.com"));
        assert_eq!(room, vec![527206, 7]);
        assert_eq!(config.as_deref(), Some(Path::new("recorder.toml")));
        assert_eq!(account_capacity, Some(4));
    }

    #[test]
    fn serve_has_friendly_defaults() {
        let cli = Cli::parse_from(["liveloom-recorder", "serve"]);
        let Some(Action::Serve {
            host,
            port,
            open,
            no_tray,
            room,
            ..
        }) = cli.action
        else {
            panic!("expected serve");
        };
        assert_eq!(host, "127.0.0.1");
        assert_eq!(port, 19610);
        assert!(!open);
        assert!(!no_tray);
        assert!(room.is_empty());
        // 全局参数放在子命令后面也要认。
        let cli = Cli::parse_from(["liveloom-recorder", "serve", "--state", "data"]);
        assert_eq!(cli.state, Path::new("data"));
    }

    #[test]
    fn serve_flags_are_optional_and_reject_conflicts() {
        // --tray 与 --no-tray 互斥。
        assert!(
            Cli::try_parse_from(["liveloom-recorder", "serve", "--tray", "--no-tray"]).is_err()
        );
        // 房间号必须是正整数。
        assert!(Cli::try_parse_from(["liveloom-recorder", "serve", "--room", "abc"]).is_err());
        assert!(Cli::try_parse_from(["liveloom-recorder", "serve", "--room", "0"]).is_err());
        // 端口必须放得进 u16。
        assert!(Cli::try_parse_from(["liveloom-recorder", "serve", "--port", "70000"]).is_err());
    }

    /// 原有的子命令一个不少，参数也不变。
    #[test]
    fn existing_subcommands_keep_their_arguments() {
        let status = Cli::parse_from(["liveloom-recorder", "--state", "data", "status"]);
        assert!(matches!(status.action, Some(Action::Status)));
        assert_eq!(status.state, Path::new("data"));

        let login = Cli::parse_from(["liveloom-recorder", "login", "--out", "cookie.txt"]);
        assert!(matches!(
            login.action,
            Some(Action::Login { ref out }) if out.as_deref() == Some(Path::new("cookie.txt"))
        ));

        let replay = Cli::parse_from(["liveloom-recorder", "replay", "--input", "x.jsonl"]);
        assert!(
            matches!(replay.action, Some(Action::Replay { ref input }) if input == Path::new("x.jsonl"))
        );

        let capture = Cli::parse_from([
            "liveloom-recorder",
            "--bili-cookie-file",
            "cookie.txt",
            "capture",
            "--room",
            "5",
            "--room",
            "6",
            "--account-capacity",
            "2",
            "--socket",
            "/run/liveloom/ingest.sock",
        ]);
        assert_eq!(
            capture.bili_cookie_file.as_deref(),
            Some(Path::new("cookie.txt"))
        );
        match capture.action {
            Some(Action::Capture {
                room,
                config,
                account_capacity,
                upload: UploadTarget { server, socket },
            }) => {
                assert_eq!(room, vec![5, 6]);
                assert!(config.is_none());
                assert_eq!(account_capacity, Some(2));
                assert_eq!(server, None);
                assert_eq!(
                    socket.as_deref(),
                    Some(Path::new("/run/liveloom/ingest.sock"))
                );
            }
            other => panic!("expected capture, got {other:?}"),
        }

        let flush = Cli::parse_from([
            "liveloom-recorder",
            "flush",
            "--server",
            "http://127.0.0.1:8080",
        ]);
        assert!(matches!(
            flush.action,
            Some(Action::Flush { upload }) if upload.server.as_deref() == Some("http://127.0.0.1:8080")
        ));

        // 互斥关系照旧：--server 与 --socket、--room 与 --config。
        assert!(Cli::try_parse_from([
            "liveloom-recorder",
            "capture",
            "--room",
            "5",
            "--server",
            "https://x.example",
            "--socket",
            "/run/x.sock"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "liveloom-recorder",
            "capture",
            "--room",
            "5",
            "--config",
            "recorder.toml"
        ])
        .is_err());
    }

    /// 默认状态目录保持不变：`recorder-data`。
    #[test]
    fn default_state_directory_is_unchanged() {
        let cli = Cli::parse_from(["liveloom-recorder", "status"]);
        assert_eq!(cli.state, Path::new("recorder-data"));
    }
}
