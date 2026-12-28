use oryva_platform::streaming::StreamingPlayer;
use std::{io::Write, process::{Command, Stdio}, time::{Duration, Instant}};

fn wait(player: &StreamingPlayer, ready: impl Fn() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(!player.failed() && start.elapsed() < Duration::from_secs(15),
            "timeout or failure at {:?}, {:?}", player.position(), player.measured_bps());
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
#[ignore = "requires FFmpeg and a configured output (CI uses ALSA null)"]
fn actual_output_transport_vbr_seek_and_quality_change() {
    // Six seconds of silence followed by six seconds of deterministic broadband PCM.
    let dir = tempfile::tempdir().unwrap();
    let flac = dir.path().join("vbr.flac");
    let mut encoder = Command::new("ffmpeg").args([
        "-v", "error", "-f", "s24le", "-ar", "48000", "-ac", "1", "-i", "-", "-c:a", "flac",
    ]).arg(&flac).stdin(Stdio::piped()).spawn().unwrap();
    let mut pcm = vec![0u8; 6 * 48000 * 3];
    let mut state = 1u32;
    for _ in 0..6 * 48000 {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        pcm.extend_from_slice(&state.to_le_bytes()[1..]);
    }
    encoder.stdin.take().unwrap().write_all(&pcm).unwrap();
    assert!(encoder.wait().unwrap().success());

    let mut first = StreamingPlayer::new().unwrap();
    first.set_volume(0.);
    first.play_file(&flac).unwrap();
    let label = first.stream_format();
    assert_eq!(label.bits, Some(24));
    wait(&first, || first.position().as_secs() >= 2 && first.kbps() > 0);
    assert!(first.kbps() < 10);
    wait(&first, || first.finished());
    let (average, current) = first.measured_bps();
    eprintln!("VBR whole={average} last_5s={current}");
    assert!((550000..630000).contains(&average));
    assert!((1100000..1200000).contains(&current));
    assert_eq!(first.stream_format(), label);

    first.play_file_at(&flac, 7000).unwrap();
    wait(&first, || first.kbps() > 1000);
    for (target, loud) in [(1000,false), (8000,true), (2000,false)] {
        first.seek_to_ms(target);
        assert_eq!(first.measured_bps(), (0,0));
        wait(&first, || first.kbps() != 0);
        let (average, current) = first.measured_bps();
        assert_eq!(average, current);
        assert_eq!(current > 1000000, loud);
        assert_eq!(first.stream_format(), label);
    }

    let aac = dir.path().join("variant.m4a");
    assert!(Command::new("ffmpeg").args(["-v", "error", "-i"]).arg(&flac)
        .args(["-c:a", "aac", "-b:a", "128k"]).arg(&aac).status().unwrap().success());
    let mut next = StreamingPlayer::new().unwrap();
    next.set_volume(0.);
    let position = first.position();
    next.prepare_file_at(&aac, position.as_millis() as u64).unwrap();
    assert_eq!(next.codec, "AAC");
    assert_eq!(next.bits, None);
    assert_eq!(next.measured_bps(), (0,0));
    next.replace_after_first_pcm(&first);
    next.play();
    wait(&next, || next.first_output_at().is_some());
    assert!(next.position() >= position && first.is_playing());
    assert!(next.position() < position + Duration::from_secs(1));
}
