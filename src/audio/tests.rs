use std::f32::consts::TAU;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use image::DynamicImage;
use opus::{Channels, Decoder};
use rustix::process::{Pid, test_kill_process};
use tempfile::TempDir;
use tokio::sync::{oneshot, watch};
use tokio::time::{sleep, timeout};

use super::feed;
use super::pacer::{self, Outcome, Shared};
use super::preload::Preload;
use super::process::Source;
use super::stream::{self, STALL_TIMEOUT, Stream};
use super::{local_source, remote_source};
use crate::types::{AudioSink, Lookup, StreamControl, StreamEnd, Track, UserError};

const FRAME: Duration = Duration::from_millis(20);
/// Both channels of the test audio have this amplitude
const AMPLITUDE: f32 = 0.5;

struct Packet {
    time: Instant,
    opus: Vec<u8>,
    duration: Duration,
    last: bool,
}

#[derive(Default)]
struct Recorder {
    packets: Mutex<Vec<Packet>>,
    bandwidth: Mutex<Option<u32>>,
    /// Blocks once at the packet with this index
    hiccup: Option<(usize, Duration)>,
}

impl AudioSink for Recorder {
    fn send_audio(&self, opus: Vec<u8>, duration: Duration, last: bool) {
        let mut packets = self.packets.lock().unwrap();
        packets.push(Packet {
            time: Instant::now(),
            opus,
            duration,
            last,
        });
        if let Some((index, duration)) = self.hiccup
            && packets.len() == index
        {
            std::thread::sleep(duration);
        }
    }

    fn max_bandwidth(&self) -> Option<u32> {
        *self.bandwidth.lock().unwrap()
    }
}

impl Recorder {
    fn count(&self) -> usize {
        self.packets.lock().unwrap().len()
    }

    fn duration(&self) -> Duration {
        self.packets.lock().unwrap().iter().map(|packet| packet.duration).sum()
    }

    /// Time between the first and last packet
    fn elapsed(&self) -> Duration {
        let packets = self.packets.lock().unwrap();
        packets.last().unwrap().time - packets[0].time
    }

    fn last_flags(&self) -> Vec<usize> {
        let packets = self.packets.lock().unwrap();
        let flagged = packets.iter().enumerate().filter(|(_, packet)| packet.last);
        flagged.map(|(index, _)| index).collect()
    }

    fn assert_single_last(&self) {
        assert_eq!(self.last_flags(), [self.count() - 1]);
    }

    /// The most packets sent within any 10ms
    fn largest_burst(&self) -> usize {
        let packets = self.packets.lock().unwrap();
        let burst = |start: &Packet| {
            let within =
                |packet: &&Packet| packet.time >= start.time && packet.time - start.time < Duration::from_millis(10);
            packets.iter().filter(within).count()
        };
        packets.iter().map(burst).max().unwrap_or(0)
    }

    /// Left and right channel
    fn decode(&self) -> [Vec<f32>; 2] {
        let mut decoder = Decoder::new(48_000, Channels::Stereo).unwrap();
        let mut channels = [Vec::new(), Vec::new()];
        for packet in self.packets.lock().unwrap().iter() {
            let mut pcm = vec![0.0; 5760 * 2];
            let samples = decoder.decode_float(&packet.opus, &mut pcm, false).unwrap();
            assert_eq!(samples as u128, packet.duration.as_millis() * 48);
            for sample in pcm[..samples * 2].as_chunks().0 {
                let [left, right] = sample;
                channels[0].push(*left);
                channels[1].push(*right);
            }
        }
        channels
    }
}

/// The amplitude of a frequency
fn tone(samples: &[f32], frequency: f32) -> f32 {
    let (mut re, mut im) = (0.0, 0.0);
    for (index, sample) in samples.iter().enumerate() {
        let phase = (TAU * frequency / 48_000.0 * index as f32) % TAU;
        re += sample * phase.cos();
        im += sample * phase.sin();
    }
    2.0 * f32::hypot(re, im) / samples.len() as f32
}

fn assert_tones([left, right]: &[Vec<f32>; 2], amplitude: f32) {
    let near = |value: f32, expected: f32| (value - expected).abs() < 0.05;
    let measured = [
        tone(left, 440.0),
        tone(left, 1000.0),
        tone(right, 440.0),
        tone(right, 1000.0),
    ];
    let expected = [amplitude, 0.0, 0.0, amplitude];
    assert!(
        measured.iter().zip(expected).all(|(m, e)| near(*m, e)),
        "{measured:?}, expected {expected:?}"
    );
}

/// 440 Hz left, 1000 Hz right
fn generate(dir: &TempDir, name: &str, seconds: f32) -> String {
    let path = dir.path().join(name).to_str().unwrap().to_owned();
    let tones = format!("aevalsrc={AMPLITUDE}*sin(2*PI*440*t)|{AMPLITUDE}*sin(2*PI*1000*t):s=48000:d={seconds}");
    let status = Command::new("ffmpeg")
        .args(["-nostdin", "-loglevel", "error", "-f", "lavfi", "-i", &tones])
        .arg(format!("file:{path}"))
        .status();
    assert!(status.unwrap().success());
    path
}

/// The same audio as `generate`
fn pcm(samples: usize) -> Vec<u8> {
    let value = |frequency: f32, index: usize| {
        let phase = (TAU * frequency / 48_000.0 * index as f32) % TAU;
        ((phase.sin() * AMPLITUDE * 32767.0) as i16).to_le_bytes()
    };
    (0..samples)
        .flat_map(|index| [value(440.0, index), value(1000.0, index)])
        .flatten()
        .collect()
}

fn script(script: &str, arg: &str) -> Source {
    Source::Command {
        program: "sh".into(),
        args: vec!["-c".into(), script.into(), "sh".into(), arg.into()],
    }
}

fn start(source: Source, sink: &Arc<Recorder>) -> (Box<Stream>, oneshot::Receiver<StreamEnd>) {
    let (sender, ended) = oneshot::channel();
    let stream = stream::start(source, sink.clone(), 1.0, STALL_TIMEOUT, sender).unwrap();
    (Box::new(stream), ended)
}

async fn wait_for(ended: oneshot::Receiver<StreamEnd>) -> StreamEnd {
    timeout(Duration::from_secs(20), ended)
        .await
        .expect("stream doesn't end")
        .unwrap()
}

async fn play(source: Source) -> (Arc<Recorder>, StreamEnd) {
    let sink = Arc::default();
    let (stream, ended) = start(source, &sink);
    let end = wait_for(ended).await;
    assert_gone(&stream.pids);
    // Nothing keeps the sink alive, so the thread has ended
    assert_eq!(Arc::strong_count(&sink), 1);
    (sink, end)
}

async fn wait_for_packets(sink: &Recorder, count: usize) {
    let enough = async {
        while sink.count() < count {
            sleep(Duration::from_millis(5)).await;
        }
    };
    timeout(Duration::from_secs(20), enough)
        .await
        .expect("not enough packets");
}

/// Neither running nor zombies
fn assert_gone(pids: &[Pid]) {
    assert!(!pids.is_empty());
    for pid in pids {
        assert!(test_kill_process(*pid).is_err(), "{pid:?} still exists");
    }
}

/// Orphans are reaped by init, which takes a moment
async fn assert_orphan_ends(pid_file: &str) {
    let pid = std::fs::read_to_string(pid_file).unwrap().trim().parse().unwrap();
    let pid = Pid::from_raw(pid).unwrap();
    let gone = async {
        while test_kill_process(pid).is_ok() {
            sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(Duration::from_secs(5), gone)
        .await
        .expect("child is still running");
}

/// Runs only the sending thread, `feed` provides the audio.
async fn pace<F: Future<Output = ()>>(sink: Recorder, feed: impl FnOnce(Arc<Shared>) -> F) -> (Arc<Recorder>, Outcome) {
    let sink = Arc::new(sink);
    let shared = Arc::new(Shared::new(1.0));
    let thread = {
        let (sink, shared) = (sink.clone(), shared.clone());
        std::thread::spawn(move || pacer::run(&shared, &*sink, STALL_TIMEOUT))
    };
    feed(shared).await;
    let outcome = tokio::task::spawn_blocking(|| thread.join().unwrap()).await.unwrap();
    (sink, outcome)
}

#[tokio::test]
async fn plays_files_in_real_time() {
    let dir = TempDir::new().unwrap();
    let (sink, end) = play(Source::File(generate(&dir, "a.flac", 1.0))).await;
    assert_eq!(
        end,
        StreamEnd {
            played: Duration::from_secs(1),
            error: None
        }
    );
    assert_eq!(sink.count(), 50);
    assert_eq!(sink.duration(), Duration::from_secs(1));
    sink.assert_single_last();
    assert_tones(&sink.decode(), AMPLITUDE);
    let elapsed = sink.elapsed();
    assert!(elapsed >= Duration::from_millis(850), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
}

#[tokio::test]
async fn file_names_are_never_options_or_protocols() {
    let dir = TempDir::new().unwrap();
    for name in ["-x.flac", "concat:a.flac", "http:b.flac", "with space 100%41 'ü\".flac"] {
        let path = generate(&dir, name, 0.1);
        let (sink, end) = play(local_source(&path).unwrap()).await;
        assert_eq!((end.error, sink.count()), (None, 5), "{name}");
    }
    // Without a directory in front, which would hide the problem. None of these exist.
    for name in ["-version", "concat:a", "lavfi:sine"] {
        let (_, end) = play(Source::File(name.into())).await;
        assert!(end.error.unwrap().contains(&format!("file:{name}")));
    }
}

#[tokio::test]
async fn plays_output_of_programs() {
    let dir = TempDir::new().unwrap();
    let (sink, end) = play(script("cat \"$1\"", &generate(&dir, "a.mp3", 0.5))).await;
    assert_eq!(end.error, None);
    assert!(end.played >= Duration::from_millis(500), "{end:?}");
    sink.assert_single_last();
    assert_tones(&sink.decode(), AMPLITUDE);
}

#[tokio::test]
async fn stopping_kills_everything() {
    let dir = TempDir::new().unwrap();
    generate(&dir, "a.flac", 20.0);
    let sink = Arc::default();
    let source = script(
        "cd \"$1\"; sleep 100 & echo $! > pid; cat a.flac; wait",
        dir.path().to_str().unwrap(),
    );
    let (stream, ended) = start(source, &sink);
    wait_for_packets(&sink, 10).await;

    let pids = stream.pids.clone();
    let before = Instant::now();
    stream.stop().await;
    assert!(before.elapsed() < Duration::from_secs(1), "{:?}", before.elapsed());
    let count = sink.count();
    assert_eq!(pids.len(), 2);
    assert_gone(&pids);
    assert_orphan_ends(dir.path().join("pid").to_str().unwrap()).await;

    let end = wait_for(ended).await;
    assert_eq!(end.error, None);
    // All but the silent packet at the end
    assert_eq!(end.played, FRAME * (count as u32 - 1));
    sleep(Duration::from_millis(100)).await;
    assert_eq!(sink.count(), count);
    sink.assert_single_last();
}

#[tokio::test]
async fn dropping_stops_in_background() {
    let dir = TempDir::new().unwrap();
    let sink = Arc::default();
    let (stream, ended) = start(Source::File(generate(&dir, "a.flac", 20.0)), &sink);
    wait_for_packets(&sink, 3).await;
    let pids = stream.pids.clone();
    drop(stream);
    assert_eq!(wait_for(ended).await.error, None);
    assert_gone(&pids);
    sink.assert_single_last();
}

#[tokio::test]
async fn stopping_before_there_is_audio_sends_nothing() {
    let sink = Arc::default();
    let (stream, ended) = start(script("sleep 100", ""), &sink);
    let pids = stream.pids.clone();
    stream.stop().await;
    assert_gone(&pids);
    let end = wait_for(ended).await;
    assert!(end.played.is_zero() && end.error.is_some());
    assert_eq!(sink.count(), 0);
}

#[tokio::test]
async fn children_left_behind_are_killed() {
    let dir = TempDir::new().unwrap();
    let pid_file = dir.path().join("pid").to_str().unwrap().to_owned();
    play(script("sleep 100 > /dev/null & echo $! > \"$1\"", &pid_file)).await;
    assert_orphan_ends(&pid_file).await;
}

#[tokio::test]
async fn failures_are_reported() {
    let (sink, end) = play(script("echo 'ERROR: not available' >&2; exit 3", "")).await;
    let error = end.error.unwrap();
    assert!(error.contains("ERROR: not available") && error.contains('3'), "{error}");
    assert!(end.played.is_zero());
    assert_eq!(sink.count(), 0);

    let dir = TempDir::new().unwrap();
    let text = dir.path().join("text.mp3").to_str().unwrap().to_owned();
    std::fs::write(&text, "This is not audio").unwrap();
    let (sink, end) = play(Source::File(text)).await;
    assert!(end.error.unwrap().contains("ffmpeg failed"));
    assert!(end.played.is_zero());
    assert_eq!(sink.count(), 0);
}

#[tokio::test]
async fn failure_after_audio_is_reported() {
    let dir = TempDir::new().unwrap();
    let (sink, end) = play(script(
        "cat \"$1\"; echo oops >&2; exit 1",
        &generate(&dir, "a.flac", 0.2),
    ))
    .await;
    assert_eq!(end.played, Duration::from_millis(200));
    assert!(end.error.unwrap().contains("oops"));
    sink.assert_single_last();
}

#[tokio::test]
async fn error_output_is_limited() {
    let noise = "i=0; while [ $i -lt 3000 ]; do echo \"line $i is äöü\"; i=$((i+1)); done >&2; exit 1";
    let (_, end) = play(script(noise, "")).await;
    let error = end.error.unwrap();
    assert!(error.contains("line 2999") && !error.contains("line 100 "), "{error}");
    assert!(error.len() < 3000, "{}", error.len());
}

#[tokio::test]
async fn piped_playlists_cannot_open_anything() {
    let dir = TempDir::new().unwrap();
    let audio = generate(&dir, "a.ts", 0.2);
    let playlists = [
        format!("#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:1.0,\nfile:{audio}\n#EXT-X-ENDLIST\n"),
        format!("ffconcat version 1.0\nfile 'file:{audio}'\n"),
    ];
    for playlist in playlists {
        let (sink, end) = play(script("printf %s \"$1\"", &playlist)).await;
        assert!(end.error.is_some());
        assert_eq!(sink.count(), 0);
    }
}

#[tokio::test]
async fn missing_programs_are_reported() {
    let source = Source::Command {
        program: "does-not-exist".into(),
        args: vec![],
    };
    let (sender, _ended) = oneshot::channel();
    let result = stream::start(source, Arc::new(Recorder::default()), 1.0, STALL_TIMEOUT, sender);
    assert_eq!(result.err(), Some(UserError::new("does-not-exist is not installed")));
}

#[tokio::test]
async fn sources_without_data_time_out() {
    let sink: Arc<Recorder> = Arc::default();
    let (sender, ended) = oneshot::channel();
    let source = script("echo waiting >&2; sleep 100", "");
    let stream = stream::start(source, sink.clone(), 1.0, Duration::from_millis(500), sender).unwrap();
    let end = wait_for(ended).await;
    let error = end.error.unwrap();
    assert!(
        error.contains("No audio received") && error.contains("waiting"),
        "{error}"
    );
    assert!(end.played.is_zero());
    assert_gone(&stream.pids);
    assert_eq!(sink.count(), 0);
}

#[tokio::test]
async fn volume_changes_apply_immediately() {
    let dir = TempDir::new().unwrap();
    let sink = Arc::default();
    let (stream, ended) = start(Source::File(generate(&dir, "a.flac", 1.0)), &sink);
    wait_for_packets(&sink, 15).await;
    stream.set_volume(0.5);
    // One packet might be on its way already, the next one is for the transition
    let changed = (sink.count() + 2) * 960;
    wait_for(ended).await;

    let channels = sink.decode();
    assert_tones(
        &channels.clone().map(|samples| samples[960..10 * 960].to_vec()),
        AMPLITUDE,
    );
    assert!(changed + 4800 < channels[0].len(), "too slow to test this");
    assert_tones(
        &channels.map(|samples| samples[changed + 960..changed + 4800].to_vec()),
        AMPLITUDE / 2.0,
    );
}

#[tokio::test]
async fn volume_is_limited() {
    for (volume, expected) in [(7.0, AMPLITUDE), (-1.0, 0.0), (f32::NAN, 0.0)] {
        let (sink, _) = pace(Recorder::default(), async |shared: Arc<Shared>| {
            shared.set_volume(volume);
            shared.push(&pcm(9600)).await;
            shared.complete();
        })
        .await;
        // The volume may change from its initial value during the first frame
        assert_tones(&sink.decode().map(|samples| samples[1920..].to_vec()), expected);
    }
}

#[tokio::test]
async fn partial_frames_are_padded() {
    // Includes incomplete samples
    for (bytes, packets) in [(4, 1), (3839, 1), (3840, 1), (3841, 2), (3840 * 3 + 400, 4)] {
        let (sink, outcome) = pace(Recorder::default(), async |shared: Arc<Shared>| {
            shared.push(&pcm(4800)[..bytes]).await;
            shared.complete();
            // Wait here as this is also about what counts as played
            while Arc::strong_count(&shared) > 1 {
                sleep(Duration::from_millis(5)).await;
            }
            let samples = (shared.played().as_secs_f64() * 48_000.0).round() as usize;
            assert_eq!(samples, bytes / 4);
        })
        .await;
        assert_eq!(outcome, Outcome::Finished);
        assert_eq!(sink.duration(), FRAME * packets, "{bytes}");
        sink.assert_single_last();
        sink.decode();
    }
}

#[tokio::test]
async fn interruptions_delay_audio_instead_of_causing_bursts() {
    let (sink, outcome) = pace(Recorder::default(), async |shared: Arc<Shared>| {
        let pcm = pcm(28_800);
        let (first, second) = pcm.split_at(pcm.len() / 2);
        shared.push(first).await;
        sleep(Duration::from_millis(1500)).await;
        shared.push(second).await;
        shared.complete();
    })
    .await;
    assert_eq!(outcome, Outcome::Finished);
    // Listeners were told about the break by an additional packet. One frame was held back until then.
    assert_eq!(sink.last_flags(), [14, 30]);
    assert!(sink.elapsed() >= Duration::from_millis(1700), "{:?}", sink.elapsed());
    assert!(sink.largest_burst() <= 7, "{}", sink.largest_burst());
}

#[tokio::test]
async fn catches_up_only_briefly() {
    let sink = Recorder {
        hiccup: Some((10, Duration::from_millis(500))),
        ..Recorder::default()
    };
    let (sink, _) = pace(sink, async |shared: Arc<Shared>| {
        shared.push(&pcm(48_000)).await;
        shared.complete();
    })
    .await;
    assert_eq!(sink.count(), 50);
    assert!(sink.largest_burst() <= 7, "{}", sink.largest_burst());
    assert!(sink.elapsed() >= Duration::from_millis(1250), "{:?}", sink.elapsed());
}

#[tokio::test]
async fn follows_changes_of_the_bandwidth_limit() {
    let sink = Arc::new(Recorder::default());
    let shared = Arc::new(Shared::new(1.0));
    shared.push(&pcm(48_000)).await;
    shared.complete();
    let thread = {
        let (sink, shared) = (sink.clone(), shared.clone());
        std::thread::spawn(move || pacer::run(&shared, &*sink, STALL_TIMEOUT))
    };
    wait_for_packets(&sink, 10).await;
    *sink.bandwidth.lock().unwrap() = Some(24_000);
    let changed = sink.count() + 1;
    tokio::task::spawn_blocking(|| thread.join().unwrap()).await.unwrap();

    let packets = sink.packets.lock().unwrap();
    assert!(packets.len() > changed, "too slow to test this");
    for packet in &packets[changed..] {
        assert_eq!(packet.duration, FRAME * 3);
        assert!((packet.opus.len() + 42) * 8000 / 60 <= 24_000);
    }
    drop(packets);
    assert!(sink.duration() >= Duration::from_secs(1));
    sink.assert_single_last();
    sink.decode();
}

struct NothingAllowed;

#[async_trait]
impl Lookup for NothingAllowed {
    fn is_allowed(&self, _url: &str) -> bool {
        false
    }
    async fn track(&self, _url: &str) -> Result<Track, UserError> {
        unreachable!()
    }
    async fn search(&self, _query: &str) -> Result<String, UserError> {
        unreachable!()
    }
    async fn thumbnail(&self, _url: &str) -> Result<DynamicImage, UserError> {
        unreachable!()
    }
}

#[test]
fn sources_are_checked() {
    let result = remote_source(&NothingAllowed, "https://example.com");
    assert_eq!(result.unwrap_err(), UserError::new("URL doesn't meet whitelist"));

    let dir = TempDir::new().unwrap();
    let missing = dir.path().join("missing.flac");
    for path in [dir.path(), &missing] {
        assert_eq!(
            local_source(path.to_str().unwrap()).unwrap_err(),
            UserError::new("file not found")
        );
    }
}

#[tokio::test]
async fn preloads_are_played() {
    let dir = TempDir::new().unwrap();
    let file = generate(&dir, "a.flac", 1.0);
    let preload = |script: &str| {
        let args = ["-c", script, "sh", &file].map(String::from);
        Preload::start("x".into(), "sh", &args).unwrap()
    };
    // Finished, still running, and pausing while it's played
    for (script, wait) in [
        (r#"cat "$1""#, 500),
        (r#"sleep 0.3; cat "$1""#, 0),
        (r#"head -c 20000 "$1"; sleep 0.7; tail -c +20001 "$1""#, 300),
    ] {
        let preload = preload(script);
        sleep(Duration::from_millis(wait)).await;
        let (sink, end) = play(Source::Download(preload.take().unwrap())).await;
        assert_eq!(end.error, None, "{script}");
        assert_eq!(sink.duration(), Duration::from_secs(1), "{script}");
        sink.assert_single_last();
    }

    for script in ["exit 1", r#"cat "$1"; exit 1"#, "exit 0"] {
        let preload = preload(script);
        sleep(Duration::from_millis(500)).await;
        assert!(preload.take().is_none(), "{script}");
    }
    let (_, end) = play(Source::Download(
        preload("sleep 0.5; echo oops >&2; exit 3").take().unwrap(),
    ))
    .await;
    assert!(end.error.unwrap().contains("oops"));
}

#[tokio::test]
async fn preloads_end_when_dropped_or_too_large() {
    let dir = TempDir::new().unwrap();
    let pid_file = dir.path().join("pid").to_str().unwrap().to_owned();
    let start = |limit| {
        let _ = std::fs::remove_file(&pid_file);
        let args = ["-c", r#"echo $$ > "$1"; echo 12345; exec sleep 60"#, "sh", &pid_file].map(String::from);
        Preload::with_limit("x".into(), "sh", &args, limit).unwrap()
    };
    let written = async || {
        while !std::fs::read_to_string(&pid_file).is_ok_and(|pid| pid.ends_with('\n')) {
            sleep(Duration::from_millis(10)).await;
        }
    };
    let preload = start(1000);
    written().await;
    sleep(Duration::from_millis(700)).await;
    drop(preload);
    assert_orphan_ends(&pid_file).await;

    let preload = start(3);
    written().await;
    assert_orphan_ends(&pid_file).await;
    assert!(preload.take().is_none());
}

/// Responds to each connection with the first response whose path is requested
async fn serve(responses: Vec<(&'static str, Vec<u8>)>) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut connection, _)) = listener.accept().await {
            let mut request = vec![0; 4096];
            let length = connection.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..length]).to_ascii_lowercase();
            assert!(request.contains("icy-metadata: 1"));
            let path = request.split(' ').nth(1).unwrap();
            let response = responses.iter().find(|(name, _)| *name == path).unwrap();
            let _ = connection.write_all(&response.1).await;
        }
    });
    format!("http://{address}")
}

async fn play_station(url: String) -> (Arc<Recorder>, StreamEnd, Option<String>) {
    let (title, receiver) = watch::channel(None);
    let client = feed::client().unwrap();
    let (sink, end) = play(Source::Station(feed::Station { client, url, title })).await;
    let title = receiver.borrow().clone();
    (sink, end, title)
}

#[tokio::test]
async fn plays_stations() {
    let dir = TempDir::new().unwrap();
    let audio = std::fs::read(generate(&dir, "a.flac", 1.0)).unwrap();
    let mut stream = b"HTTP/1.1 200 OK\r\nicy-metaint: 5000\r\n\r\n".to_vec();
    for (index, chunk) in audio.chunks(5000).enumerate() {
        stream.extend_from_slice(chunk);
        if chunk.len() == 5000 {
            stream.push(2);
            stream.extend_from_slice(format!("{:\0<32}", format!("StreamTitle='Song {}';", index.min(3))).as_bytes());
        }
    }
    let playlist = b"HTTP/1.1 200 OK\r\nContent-Type: audio/x-scpls\r\n\r\n[playlist]\nFile1=/live\n".to_vec();
    let missing = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec();
    let server = serve(vec![("/live", stream), ("/list.pls", playlist), ("/missing", missing)]).await;
    for path in ["/live", "/list.pls"] {
        let (sink, end, title) = play_station(format!("{server}{path}")).await;
        assert_eq!(end.error, None);
        assert_eq!(sink.duration(), Duration::from_secs(1));
        assert_eq!(title.as_deref(), Some("Song 3"));
    }
    let (_, end, _) = play_station(format!("{server}/missing")).await;
    assert_eq!(end.error.unwrap(), "The station returned 404 Not Found");
    let (_, end, _) = play_station("http://127.0.0.1:1/".into()).await;
    assert!(end.error.unwrap().to_lowercase().contains("refused"));
}
