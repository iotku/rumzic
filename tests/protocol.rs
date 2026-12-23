//! Checks assumptions about the protocol against a real server: `tests/server.sh start`, then
//! `cargo test --test protocol -- --ignored`

mod support;

use std::time::Duration;
use support::{TestClient, decode, server, tone};

#[tokio::test]
#[ignore = "needs a Mumble server"]
async fn stereo_opus_is_forwarded() {
    let (address, password) = server();
    let sender = TestClient::connect(&address, "spike-tx", &password).await;
    let receiver = TestClient::connect(&address, "spike-rx", &password).await;
    let sender_session = sender.session();

    // 440 Hz on the left, 1000 Hz on the right
    let mut encoder = opus::Encoder::new(48000, opus::Channels::Stereo, opus::Application::Audio).unwrap();
    encoder.set_bitrate(opus::Bitrate::Bits(192_000)).unwrap();
    let mut interval = tokio::time::interval(Duration::from_millis(20));
    for packet in 0..100usize {
        let pcm: Vec<i16> = (0..960)
            .flat_map(|i| {
                let t = (packet * 960 + i) as f64 / 48000.0 * std::f64::consts::TAU;
                [(t * 440.0).sin(), (t * 1000.0).sin()].map(|s| (s * 16000.0) as i16)
            })
            .collect();
        interval.tick().await;
        let opus = encoder.encode_vec(&pcm, 1000).unwrap();
        sender.send_voice(0, packet as u64 * 2, opus, packet == 99).await;
    }

    receiver
        .wait("last packet", |state| {
            state.voice.iter().any(|v| v.sender == sender_session && v.last)
        })
        .await;
    // Other tests may use the same server
    let mut voice = receiver.state.lock().unwrap().voice.clone();
    voice.retain(|v| v.sender == sender_session);
    assert_eq!(voice.len(), 100, "packets were lost");
    assert!(voice.windows(2).all(|w| w[1].sequence == w[0].sequence + 2));
    let pcm = decode(&voice);
    let pcm = &pcm[9600..];
    assert!(tone(pcm, 0, 440.0) > 0.4 && tone(pcm, 1, 1000.0) > 0.4);
    assert!(
        tone(pcm, 0, 1000.0) < 0.02 && tone(pcm, 1, 440.0) < 0.02,
        "channels were mixed"
    );
}
