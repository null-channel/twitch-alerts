//! Runs the real executable in local mode and sends it test events.
//! Only the binary is started: no mock servers, credentials, or outside services.
use std::{
    fs,
    future::Future,
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use futures_util::StreamExt;
use reqwest::StatusCode;
use serde_json::{json, Value};

fn unused_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct LocalServer {
    child: Child,
    directory: PathBuf,
    http: u16,
    websocket: u16,
}

impl LocalServer {
    fn start(extra_args: &[&str]) -> Self {
        let (http, websocket) = (unused_port(), unused_port());
        let name = format!("alerts-local-events-{}-{http}", std::process::id());
        let directory = std::env::temp_dir().join(name);
        fs::create_dir(&directory).unwrap();
        let output = fs::File::create(directory.join("output.log")).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_twitch_alerts"))
            .current_dir(&directory)
            .env_clear()
            // Local mode saves its tokens under the temporary directory.
            .envs(["TMPDIR", "TMP", "TEMP"].map(|name| (name, &directory)))
            .env("DB_PATH", directory.join("alerts.db"))
            .env("TWITCH_ALERTS_LOG", directory.join("tracing.log"))
            .args(["server", "--local"])
            .args(["--host", "127.0.0.1", "--port", &http.to_string()])
            .args([
                "--ws-host",
                "127.0.0.1",
                "--ws-port",
                &websocket.to_string(),
            ])
            .args(extra_args)
            .stdout(Stdio::from(output.try_clone().unwrap()))
            .stderr(Stdio::from(output))
            .spawn()
            .unwrap();
        Self {
            child,
            directory,
            http,
            websocket,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.http)
    }

    fn output(&self) -> String {
        fs::read_to_string(self.directory.join("output.log")).unwrap()
    }

    /// Repeat `attempt` until it returns a value. Fails if the server exits or takes too long.
    async fn wait_for<T, F: Future<Output = Option<T>>>(
        &mut self,
        mut attempt: impl FnMut() -> F,
    ) -> T {
        let start = Instant::now();
        loop {
            if let Some(value) = attempt().await {
                return value;
            }
            assert!(
                self.child.try_wait().unwrap().is_none(),
                "server exited: {}",
                self.output()
            );
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "timed out: {}",
                self.output()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for LocalServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.directory);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_events_reach_the_overlay_without_twitch_or_an_ai() {
    let mut server = LocalServer::start(&["--channel-login", "local_dev"]);
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();

    let overlay = format!("ws://127.0.0.1:{}/", server.websocket);
    let mut browser = server
        .wait_for(|| {
            let overlay = overlay.clone();
            async move { Some(tokio_tungstenite::connect_async(overlay).await.ok()?.0) }
        })
        .await;

    // Until the server has subscribed, an event is refused: Twitch would not send it either.
    let follow_url = server.url("/test-events/channel.follow");
    let follow = server
        .wait_for(|| {
            let request = client
                .post(&follow_url)
                .json(&json!({ "user_name": "Ferris" }));
            async move {
                let response = request.send().await.ok()?;
                (response.status() != StatusCode::CONFLICT).then_some(response)
            }
        })
        .await;
    assert_eq!(follow.status(), StatusCode::ACCEPTED);
    let sent: Value = follow.json().await.unwrap();
    assert_eq!(sent["user_name"], "Ferris");
    assert_eq!(sent["broadcaster_user_login"], "local_dev");

    let alert = tokio::time::timeout(Duration::from_secs(5), browser.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_text()
        .unwrap();
    assert!(alert.contains("Followed"), "{}", alert);
    assert!(alert.contains("Ferris"), "{}", alert);
    assert!(alert.contains("local storyteller"), "{}", alert);

    // The other event types the server subscribes to are turned into alerts as well.
    for (event_type, changes) in [
        ("channel.subscribe", json!({ "user_name": "Subscriber" })),
        (
            "channel.subscription.message",
            json!({ "user_name": "Returner" }),
        ),
        (
            "channel.subscription.gift",
            json!({ "user_name": "Gifter" }),
        ),
        (
            "channel.raid",
            json!({ "from_broadcaster_user_name": "Raider" }),
        ),
        ("channel.cheer", json!({ "user_name": "Cheerer" })),
    ] {
        let response = client
            .post(server.url(&format!("/test-events/{event_type}")))
            .json(&changes)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED, "{event_type}");
    }
    let latest_url = server.url("/events/latest/all");
    server
        .wait_for(|| {
            let request = client.get(&latest_url);
            async move {
                let alerts = request.send().await.ok()?.text().await.ok()?;
                [
                    "Ferris",
                    "Subscriber",
                    "Returner",
                    "Gifter",
                    "Raider",
                    "Cheerer",
                ]
                .iter()
                .all(|name| alerts.contains(name))
                .then_some(())
            }
        })
        .await;

    let unknown = client
        .post(server.url("/test-events/channel.unknown"))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    assert!(unknown.text().await.unwrap().contains("channel.follow"));
    let malformed = client.post(&follow_url).body("[]").send().await.unwrap();
    assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);

    let admin = client
        .get(server.url("/admin"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(admin.contains("hx-post=\"/test-events/channel.cheer\""));

    // Startup went through production token handling: the saved access token had expired, so
    // the server renewed it before it could subscribe.
    assert!(server.output().contains("Twitch access token renewed"));
    // Local tokens stay out of the working directory, where real ones are saved by default.
    assert!(!server.directory.join("twitch-tokens.json").exists());
    let tokens = format!("twitch-alerts-local/twitch-tokens-{}.json", server.http);
    assert!(server.directory.join(tokens).exists());
}
