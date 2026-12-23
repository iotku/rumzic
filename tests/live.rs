//! Plays something from YouTube, so it needs the internet. Start a server and a bot called `rumzic-live` with the
//! example whitelist (directly or in a container), then `cargo test --test live -- --ignored`

mod support;

use std::time::Duration;

use support::{TestClient, decode, server};

/// Resolving may take a while
const TIMEOUT: Duration = Duration::from_secs(60);

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a running bot and the internet"]
async fn plays_from_youtube() {
    let (address, password) = server();
    let user = TestClient::connect(&address, "live-user", &password).await;
    let bot = user.session_of("rumzic-live").expect("the bot isn't running");

    let url = "https://www.youtube.com/watch?v=jNQXAC9IVRw";
    for (command, title) in [
        (format!(r#"play <a href="{url}">{url}</a>"#), "Me at the zoo"),
        ("play me at the zoo jawed".into(), "Queued: "),
    ] {
        user.clear();
        user.tell(bot, &command).await;
        user.wait_for(title, TIMEOUT, |state| {
            state.texts.iter().any(|(_, text, _)| text.contains(title))
        })
        .await;
        user.wait_for("audio", TIMEOUT, |state| {
            state.voice.iter().filter(|voice| voice.sender == bot).count() > 250
        })
        .await;
        user.tell(bot, "stop").await;
        user.wait("end", |state| {
            state.voice.iter().any(|voice| voice.sender == bot && voice.last)
        })
        .await;

        let mut voice = user.state.lock().unwrap().voice.clone();
        voice.retain(|voice| voice.sender == bot);
        let pcm = decode(&voice);
        let loudest = pcm.iter().map(|sample| sample.unsigned_abs()).max().unwrap();
        assert!(loudest > 500, "silence");
        let gap = voice.windows(2).map(|w| w[1].at - w[0].at).max().unwrap();
        assert!(gap < Duration::from_millis(300), "gap of {gap:?}");
        user.tell(bot, "skip").await;
        for (_, text, _) in &user.state.lock().unwrap().texts {
            println!("{}", text.chars().take(300).collect::<String>());
        }
    }
}
