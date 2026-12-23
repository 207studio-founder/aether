use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;

#[tokio::test]
async fn pinned_downgrade_check_exits_zero_but_install_fails_before_download() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", server.local_addr().unwrap());
    let manifest = json!({
        "tag": "pinned", "version": "0.0.0", "git_hash": "older",
        "assets": {(env!("AETHER_TARGET")): {"name": "aether-test", "sha256": "0".repeat(64)}}
    })
    .to_string();
    let mock = tokio::spawn(async move {
        for _ in 0..3 {
            let (mut stream, _) = server.accept().await.unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut request = String::new();
            reader.read_line(&mut request).await.unwrap();
            assert!(request.starts_with("GET /manifest.json "));
            loop {
                request.clear();
                assert!(reader.read_line(&mut request).await.unwrap() > 0);
                if request == "\r\n" {
                    break;
                }
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{manifest}",
                manifest.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });
    for extra in [&["--check"][..], &["--check", "--force"], &[]] {
        let output = Command::new(env!("CARGO_BIN_EXE_aether"))
            .args(["update", "--tag", "pinned", "--json"])
            .args(extra)
            .env("AETHER_UPDATE_BASE_URL", &base)
            .output()
            .await
            .unwrap();
        if extra.is_empty() {
            assert!(!output.status.success());
            assert!(String::from_utf8_lossy(&output.stderr).contains("refusing to downgrade"));
        } else {
            assert_eq!(output.status.code(), Some(0));
            let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(result["status"], "local_ahead");
            assert_eq!(result["downgrade"], true);
        }
    }
    tokio::time::timeout(std::time::Duration::from_secs(10), mock)
        .await
        .expect("mock server did not receive all three manifest requests")
        .unwrap();
}

#[test]
fn explicit_tag_conflicts_with_channel_flags() {
    for channel in ["--stable", "--nightly"] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_aether"))
            .args(["update", "--tag", "pinned", channel, "--check"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
    }
}

#[test]
fn default_and_stable_resolve_repo_before_using_asset_override() {
    for (flags, expected) in [
        (&[][..], "invalid --repo"),
        (&["--stable"], "invalid --repo"),
        (&["--nightly"], "refusing insecure AETHER_UPDATE_BASE_URL"),
        (
            &["--tag", "nightly"],
            "refusing insecure AETHER_UPDATE_BASE_URL",
        ),
    ] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_aether"))
            .args(["update", "--repo", "invalid", "--check"])
            .args(flags)
            .env("AETHER_UPDATE_BASE_URL", "invalid")
            .output()
            .unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(expected), "{flags:?} {stderr}");
    }
}
