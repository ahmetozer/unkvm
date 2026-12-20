// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

use super::source::fake::{Scripted, Step};
use super::*;
use std::collections::VecDeque;

#[test]
fn config_defaults_and_forms() {
    let c: crate::config::Config = toml::from_str("").unwrap();
    assert_eq!(c.audio, AudioConfig::default());
    assert_eq!(c.audio.enabled, Enabled::Auto);
    assert_eq!(c.audio.device, "auto");
    assert_eq!(c.audio.bitrate_kbps, 64);
    for (text, want) in [
        ("enabled = \"auto\"", Enabled::Auto),
        ("enabled = \"AUTO\"", Enabled::Auto),
        ("enabled = true", Enabled::On),
        ("enabled = false", Enabled::Off),
    ] {
        let c: crate::config::Config = toml::from_str(&format!("[audio]\n{text}")).unwrap();
        assert_eq!(c.audio.enabled, want, "{text}");
    }
    let e = toml::from_str::<crate::config::Config>("[audio]\nenabled = \"yes\"").unwrap_err();
    assert!(e.to_string().contains("audio.enabled"), "{e}");
    // The default file round-trips and documents the section.
    let t = crate::config::Config::default().to_toml();
    assert!(t.contains("[audio]\nenabled = \"auto\""), "{t}");
    let back: crate::config::Config = toml::from_str(&t).unwrap();
    assert_eq!(back.audio, AudioConfig::default());
    let off = AudioConfig {
        enabled: Enabled::Off,
        ..Default::default()
    };
    assert!(Audio::from_config(&off, "auto").is_none());
}

#[test]
fn framer_cuts_20ms_frames_with_their_capture_time() {
    let mut f = Framer::default();
    let mut got = Vec::new();
    // 10 ms periods (480 stereo frames).
    for k in 0..5u64 {
        let p = vec![k as i16; 960];
        f.push(&p, 1_000_000 + k * 10_000, |fr, t| {
            got.push((fr.len(), fr[0], fr[1919], t))
        });
    }
    assert_eq!(got, vec![(1920, 0, 1, 1_000_000), (1920, 2, 3, 1_020_000)]);
    // Odd period sizes (the driver may choose 5 or 20 ms).
    let mut f = Framer::default();
    let mut times = Vec::new();
    for k in 0..6u64 {
        f.push(&vec![0; 720], k * 7_500, |_, t| times.push(t));
    }
    assert_eq!(times, vec![0, 20_000]);
    // After a reset the next frame takes the new period's time.
    f.reset();
    f.push(&vec![0; 1920], 5_000_000, |_, t| times.push(t));
    assert_eq!(times.last(), Some(&5_000_000));
}

#[test]
fn rtp_clock_is_continuous_and_never_goes_back() {
    let mut c = RtpClock::default();
    assert_eq!(c.stamp(1_000_000), 48_000);
    // Capture jitter does not move the timestamps.
    assert_eq!(c.stamp(1_020_700), 48_960);
    assert_eq!(c.stamp(1_039_000), 49_920);
    // A gap: continue from the capture clock.
    c.gap();
    assert_eq!(c.stamp(2_000_000), 96_000);
    assert_eq!(c.stamp(2_020_000), 96_960);
    // A gap whose clock is behind the stream (drift): never backwards.
    c.gap();
    assert_eq!(c.stamp(2_000_000), 97_920);
}

#[test]
fn levels_of_silence_and_a_full_scale_signal() {
    let (p, r, c) = levels(&[0; 100]);
    assert!(p.is_infinite() && r.is_infinite());
    assert_eq!(c, 0);
    let (p, r, c) = levels(&[i16::MAX, i16::MIN, 16384, -16384]);
    assert!(p > -0.01, "{p}");
    assert!(r > -3.0 && r < 0.0, "{r}");
    assert_eq!(c, 2);
}

/// A service whose opener hands out scripted sources, one per open.
fn scripted(scripts: Vec<Option<Vec<Step>>>) -> (Audio, Arc<Mutex<usize>>) {
    let queue = Arc::new(Mutex::new(VecDeque::from(scripts)));
    let opens = Arc::new(Mutex::new(0usize));
    let o = opens.clone();
    let opener: Opener = Arc::new(move |_| {
        *o.lock().unwrap() += 1;
        match queue.lock().unwrap().pop_front() {
            Some(Some(steps)) => Ok(Box::new(Scripted {
                steps: steps.into(),
                period: 480,
                channels: 2,
            }) as Box<dyn PcmSource>),
            Some(None) => Err(OpenFail::NoDevice("unplugged".into())),
            None => Err(OpenFail::Error("no more scripts".into())),
        }
    });
    (
        Audio::with(
            AudioConfig::default(),
            "auto",
            "/nonexistent".into(),
            opener,
        ),
        opens,
    )
}

fn data(n: usize, at_us: u64) -> Vec<Step> {
    (0..n)
        .map(|k| Step::Data {
            value: 1000,
            captured_us: at_us + k as u64 * 10_000,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn packets_flow_across_an_overrun_and_an_unplug() {
    // Open 1: 20 periods, an overrun, 10 more, then the device vanishes.
    let mut first = data(20, 1_000_000);
    first.push(Step::Xrun);
    first.extend(data(10, 2_000_000));
    first.push(Step::Gone);
    // Then it is missing once, then back with 10 periods.
    let (a, opens) = scripted(vec![Some(first), None, Some(data(10, 9_000_000))]);
    assert_eq!(a.status().listeners, 0);
    let mut sub = a.subscribe();
    let mut ts = Vec::new();
    let mut captured = Vec::new();
    while ts.len() < 20 {
        let p = tokio::time::timeout(Duration::from_secs(10), sub.recv())
            .await
            .expect("packets keep coming")
            .unwrap();
        assert!(!p.data.is_empty());
        ts.push(p.ts48);
        captured.push(p.captured_us);
    }
    // 10 frames, then the overrun's gap, 5 frames, then the reopen, 5 frames.
    let base = 48_000u64;
    assert_eq!(
        &ts[..10],
        (0..10).map(|k| base + k * 960).collect::<Vec<_>>()
    );
    assert_eq!(
        ts[10], 96_000,
        "resynced to the capture clock after the overrun"
    );
    assert_eq!(ts[15], 9 * 48_000, "resynced after the reopen");
    assert!(ts.windows(2).all(|w| w[1] > w[0]));
    assert_eq!(captured[15], 9_000_000);
    let st = a.status();
    assert_eq!(st.xruns, 1);
    assert_eq!(st.reopens, 1);
    assert_eq!(st.listeners, 1);
    assert!(st.packets >= 20);
    assert!(*opens.lock().unwrap() >= 3);
    drop(sub);
    assert_eq!(a.status().listeners, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn capture_runs_only_while_someone_listens() {
    // Endless data: every open gets a long script.
    let scripts = (0..5).map(|_| Some(data(100_000, 0))).collect();
    let (a, opens) = scripted(scripts);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        *opens.lock().unwrap(),
        0,
        "nothing opened without a listener"
    );
    let mut s1 = a.subscribe();
    let mut s2 = a.subscribe();
    assert!(s1.recv().await.is_some());
    assert!(s2.recv().await.is_some());
    assert_eq!(a.status().listeners, 2);
    drop(s1);
    assert!(
        s2.recv().await.is_some(),
        "one listener left keeps capture running"
    );
    drop(s2);
    // The thread stops and closes the device.
    let t = Instant::now();
    while lock(&a.s.status).state != "idle" {
        assert!(t.elapsed() < Duration::from_secs(5), "capture did not stop");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(*opens.lock().unwrap(), 1);
    // Listening again opens it again.
    let mut s3 = a.subscribe();
    assert!(s3.recv().await.is_some());
    assert_eq!(*opens.lock().unwrap(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_device_is_a_state_not_an_error() {
    let (a, _) = scripted(vec![None, None, None, None]);
    let _s = a.subscribe();
    let t = Instant::now();
    while lock(&a.s.status).state != "no_device" {
        assert!(t.elapsed() < Duration::from_secs(5));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(a.status().error.as_deref(), Some("unplugged"));
}

#[test]
fn status_without_listeners_resolves_the_device() {
    // No sysfs under the fake root: no device.
    let (a, _) = scripted(vec![]);
    let st = a.status();
    assert_eq!(st.state, "no_device");
    assert!(st.enabled);
    assert_eq!((st.codec, st.frame_ms, st.bitrate_kbps), ("opus", 20, 64));
    assert!(st.error.unwrap().contains("auto:"));
}

#[test]
fn test_tone_is_real_time_and_not_silent() {
    let mut t = source::TestTone::new(RATE);
    let mut buf = Vec::new();
    let start = Instant::now();
    let mut chunks = Vec::new();
    while chunks.len() < 5 {
        if let Some(c) = t.read(&mut buf, Duration::from_millis(100)).unwrap() {
            assert_eq!(buf.len(), 960);
            chunks.push(c.captured_us);
        }
    }
    assert!(start.elapsed() >= Duration::from_millis(40));
    assert_eq!(chunks[1] - chunks[0], 10_000);
    let (peak, _, clipped) = levels(&buf);
    assert!(peak > -13.0 && peak < -11.0, "{peak}");
    assert_eq!(clipped, 0);
}

#[test]
fn dump_and_decode_round_trip_with_the_test_tone() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = AudioConfig {
        device: "test".into(),
        ..Default::default()
    };
    let opus = dir.path().join("t.opus");
    let wav = dir.path().join("t.wav");
    dump(&cfg, "auto", 1, &opus, Some(&wav)).unwrap();
    let o = ogg::read(&std::fs::read(&opus).unwrap()).unwrap();
    assert_eq!((o.channels, o.pre_skip), (2, 120));
    assert!(
        (45..=52).contains(&o.packets.len()),
        "{} packets",
        o.packets.len()
    );
    let raw = std::fs::read(&wav).unwrap();
    assert_eq!(raw.len(), 44 + o.packets.len() * 960 * 4);
    let out = dir.path().join("d.wav");
    decode(&opus, &out).unwrap();
    let d = std::fs::read(&out).unwrap();
    let pcm: Vec<i16> = d[44..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b))
        .collect();
    let (peak, rms, clipped) = levels(&pcm[9600..]);
    assert!(peak > -14.0 && peak < -10.0, "peak {peak}");
    assert!(rms > -18.0 && rms < -13.0, "rms {rms}");
    assert_eq!(clipped, 0);
}

#[test]
fn doctor_lists_the_source() {
    let cfg = AudioConfig {
        device: "test".into(),
        ..Default::default()
    };
    let l = doctor(&cfg, "auto", Path::new("/nonexistent"));
    assert!(l[0].contains("audio.enabled = \"auto\""), "{l:?}");
    assert!(l.iter().any(|x| x.contains("test tone")), "{l:?}");
    let l = doctor(&AudioConfig::default(), "auto", Path::new("/nonexistent"));
    assert!(l.iter().any(|x| x.starts_with("no source: auto:")), "{l:?}");
    assert!(l.iter().any(|x| x.contains("libopus")), "{l:?}");
}
