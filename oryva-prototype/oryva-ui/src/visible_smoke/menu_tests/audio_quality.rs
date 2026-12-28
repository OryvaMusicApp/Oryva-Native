use oryva_platform::streaming::StreamingPlayer;
use super::{App, Auth, ComponentHandle, MainWindow, Model, PhysicalSize, SnapshotClock, click};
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
    let clock = SnapshotClock::install();
    let ui = MainWindow::new().unwrap();
    ui.set_mobile(true);
    ui.global::<crate::Language>().on_translate(|_, source, _| source);
    ui.global::<Auth>().set_locked(false);
    let app = ui.global::<App>();
    app.set_now_index(0);
    ui.window().set_size(PhysicalSize::new(390, 800));
    ui.show().unwrap();
    app.set_fullscreen_player(true);
    clock.settled_frame(&ui);
    clock.settled_frame(&ui);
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
    first.prepare_file_at(&flac, 0).unwrap();
    let label = first.stream_format();
    assert_eq!(label.bits, Some(24));
    crate::publish_audio_format(&app, Some(&first));
    let choices = crate::locale::stream_rows(0, &label, std::iter::empty());
    let format = choices[1].title.clone();
    app.set_stream_choices(slint::ModelRc::new(slint::VecModel::from(choices)));
    click(ui.window(), 360., 27.);
    clock.settled_frame(&ui);
    click(ui.window(), 195., 132.);
    clock.settled_frame(&ui);
    clock.settled_frame(&ui);
    assert_eq!(ui.get_player_audio_page(), 2);
    let display = |player: &StreamingPlayer| {
        crate::publish_audio_format(&app, Some(player));
        let text = app.get_live_bitrate();
        eprintln!("VBR_UI position_ms={} codec={} text={text}", player.position().as_millis(), player.codec);
        assert_eq!(text, format!("Current bitrate: {} kbps · Ø {} kbps", app.get_audio_kbps(), app.get_average_kbps()));
        assert_eq!(app.get_stream_choices().row_data(1).unwrap().title, format);
    };
    first.play();
    wait(&first, || first.position().as_secs() >= 2 && first.kbps() > 0);
    assert!(first.kbps() < 10);
    first.pause();
    std::thread::sleep(Duration::from_millis(250));
    display(&first);
    let paused = first.measured_bps();
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(first.measured_bps(), paused);
    display(&first);
    first.play();
    let mut previous = app.get_audio_kbps();
    for second in 6..=11 {
        wait(&first, || first.position().as_secs() >= second);
        display(&first);
        let current = app.get_audio_kbps();
        if second > 6 {
            assert!(current > previous + 40, "rolling bitrate did not follow the signal");
            let frame = clock.settled_frame(&ui);
            // Hold the average and format fixed: the live number alone must repaint.
            app.set_audio_kbps(previous);
            let old = clock.settled_frame(&ui);
            assert!(frame.as_bytes() != old.as_bytes(), "open formats panel did not repaint");
            app.set_audio_kbps(current);
        }
        previous = current;
    }
    wait(&first, || first.finished());
    display(&first);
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
        crate::publish_audio_format(&app, Some(&first));
        assert_eq!(app.get_live_bitrate(), "Current bitrate: —");
        wait(&first, || first.kbps() != 0);
        display(&first);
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
    crate::publish_audio_format(&app, Some(&next));
    assert_eq!(app.get_live_bitrate(), "Current bitrate: —");
    next.replace_after_first_pcm(&first);
    next.play();
    wait(&next, || next.first_output_at().is_some());
    assert!(next.position() >= position && first.is_playing());
    assert!(next.position() < position + Duration::from_secs(1));
    wait(&next, || next.kbps() > 0);
    crate::publish_audio_format(&app, Some(&next));
    eprintln!("VBR_UI switched={} text={}", next.codec, app.get_live_bitrate());
    assert_eq!(app.get_audio_codec(), "AAC");
    assert!(app.get_audio_kbps() > 0);
    app.set_now_index(1);
    crate::publish_audio_format(&app, None);
    assert_eq!(app.get_live_bitrate(), "Current bitrate: —");
}
