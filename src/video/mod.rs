// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Video core: frame types, source/encoder traits, the pipeline that connects
//! them, a test-pattern source and an optional software H.264 encoder.
//!
//! Nothing here assumes a 64-bit target: sizes are `u32`, counters that must
//! not wrap are `u64` but are only touched under a mutex (no `AtomicU64`).

// Public API consumed by later tasks (capture, transport); not all used yet.
#![allow(dead_code, unused_imports)]

pub mod bars;
pub mod capture;
mod encoder_select;
pub mod h264;
pub mod hw_jpeg;
pub(crate) mod jpeg;
pub(crate) mod jpeg_enc;
mod jpeg_pool;
pub mod jpeg_tap;
pub mod m2m;
mod pattern;
mod pipeline;
pub mod quality;
mod types;
pub mod v4l2;
#[cfg(feature = "sw-encoder")]
mod vp8_encoder;

pub use encoder_select::{
    open_encoder, open_switchable, probe_m2m, process_switch as encoder_process_switch,
    EncoderKind, EncoderSwitch, Switchable,
};
pub use jpeg_tap::{Availability, JpegFrame, JpegTap};
pub use m2m::{M2mConfig, M2mEncoder};
pub use pattern::TestPatternSource;
pub use pipeline::{
    JpegSubscription, Pipeline, PipelineConfig, PipelineHandle, Stats, Subscription,
};
pub use types::{
    now_us, Codec, EncodedFrame, Encoder, PixelFormat, RawFrame, Signal, SourceEvent, VideoSource,
};
#[cfg(feature = "sw-encoder")]
pub use vp8_encoder::Vp8Encoder;

/// Build the frame source named `kind` from the config:
///
/// - `"test"`: moving test pattern;
/// - `"test-still"`: the same bars without motion or clock (an idle screen);
/// - `"v4l2"`: HDMI-CSI bridge (TC358743, DV timings, UYVY);
/// - `"uvc"`: USB HDMI dongle (MJPEG decoded to I420, or YUYV);
/// - `"auto"`: whichever of the two `video.device` is; with `device = "auto"`
///   the CSI bridge if there is one, else a USB dongle.
///
/// `video.device = "auto"` makes `v4l2` and `uvc` look for their kind of
/// device by `VIDIOC_QUERYCAP` on every open attempt, so a replugged dongle
/// is found again under its new number. A missing capture device is not an
/// error: the sources report it as a state and send a placeholder picture.
pub fn open_source(kind: &str, v: &crate::config::Video) -> anyhow::Result<Box<dyn VideoSource>> {
    let kind = if kind == "auto" {
        let k = auto_kind(&v.device);
        tracing::info!("video: source \"auto\" resolved to \"{k}\"");
        k
    } else {
        kind
    };
    match kind {
        "test" => Ok(Box::new(TestPatternSource::new(v.width, v.height, v.fps)?)),
        "test-still" => Ok(Box::new(TestPatternSource::still(v.width, v.height, v.fps)?)),
        "v4l2" => Ok(Box::new(v4l2::V4l2Source::new(v4l2::V4l2Config {
            device: v.device.clone().into(),
            edid: v4l2::edid::from_setting(&v.edid)?,
            buffers: v.buffers.clamp(1, 32),
            width: v.width,
            height: v.height,
            timing: v4l2::Timing::default(),
        }))),
        "uvc" => {
            let source = v4l2::UvcSource::new(v4l2::UvcConfig {
            device: v.device.clone().into(),
            buffers: v.buffers.clamp(1, 32),
            width: v.width,
            height: v.height,
            fps: v.fps,
            decode_threads: match v.decode_threads {
                0 => v4l2::uvc::auto_decode_threads(),
                n => n as usize,
            },
            jpeg_decoder: hw_jpeg::DecoderChoice::parse(&v.jpeg_decoder)?,
            decoder_switch: Some(hw_jpeg::process_switch(hw_jpeg::DecoderChoice::parse(
                &v.jpeg_decoder,
            )?)),
            jpeg_decoder_device: v.jpeg_decoder_device.clone().into(),
            timing: v4l2::Timing {
                // A dongle that stops sending for a second is reopened.
                frame_timeout: std::time::Duration::from_secs(2),
                ..Default::default()
            },
        });
            source
                .quality()
                .set_initial(v.jpeg_quality.min(u32::from(quality::MAX)) as u8);
            Ok(Box::new(source))
        }
        other => anyhow::bail!(
            "unknown video source {other:?} (expected \"test\", \"test-still\", \"v4l2\", \"uvc\" or \"auto\")"
        ),
    }
}

/// `"v4l2"` or `"uvc"` for `source = "auto"`: ask the device if one is
/// named, else scan. Nothing found means a dongle may still be plugged in
/// later, so `"uvc"`.
fn auto_kind(device: &str) -> &'static str {
    use v4l2::detect;
    if detect::is_auto(device) {
        let found = detect::scan();
        let chosen = detect::choose(&found, detect::Want::Any);
        tracing::info!("{}", detect::describe(&found, chosen));
        return match chosen.map(|c| c.kind()) {
            Some(v4l2::DeviceKind::CsiBridge) => "v4l2",
            _ => "uvc",
        };
    }
    let kind = v4l2::Device::open(std::path::Path::new(device))
        .and_then(|d| d.query_cap())
        .map(|c| c.kind());
    match kind {
        Ok(v4l2::DeviceKind::CsiBridge) => "v4l2",
        _ => "uvc",
    }
}

/// `unkvm video-dump`: run a pipeline for `seconds` and write Annex-B H.264 (or IVF VP8) to
/// `out`. Prints one line per second (frames, output kbps, capture-to-encoded
/// delay) and a summary. With `bitrate_alt`, the bitrate switches between
/// `video.bitrate_kbps` and `bitrate_alt` every 5 seconds while streaming.
pub async fn dump(
    source: &str,
    seconds: u64,
    v: &crate::config::Video,
    out: &std::path::Path,
    bitrate_alt: Option<u32>,
    keyframe_every: Option<u64>,
) -> anyhow::Result<()> {
    use std::io::Write;
    use std::time::Duration;
    let src = open_source(source, v)?;
    let pipeline = Pipeline::new(
        src,
        open_encoder(v)?,
        PipelineConfig {
            bitrate_kbps: v.bitrate_kbps,
            gop: v.gop,
            ..Default::default()
        },
    );
    let handle = pipeline.handle();
    let mut file = std::io::BufWriter::new(std::fs::File::create(out)?);
    let mut sub = pipeline.subscribe()?;
    let start = tokio::time::Instant::now();
    let deadline = start + Duration::from_secs(seconds);
    let (mut frames, mut bytes, mut keys) = (0u64, 0u64, 0u64);
    let mut sizes = std::collections::BTreeSet::new();
    let mut lat_all: Vec<u64> = Vec::new();
    let (mut sec, mut sec_frames, mut sec_bytes, mut sec_lat) = (0u64, 0u64, 0u64, Vec::new());
    let mut rate = v.bitrate_kbps;
    let report = |sec: u64, n: u64, b: u64, lat: &mut Vec<u64>, rate: u32| {
        lat.sort_unstable();
        let med = lat.get(lat.len() / 2).copied().unwrap_or(0);
        let max = lat.last().copied().unwrap_or(0);
        eprintln!(
            "t={sec}s frames={n} out_kbps={} set_kbps={rate} delay_ms median={:.1} max={:.1}",
            b * 8 / 1000,
            med as f64 / 1000.0,
            max as f64 / 1000.0
        );
    };
    while let Ok(Ok(f)) = tokio::time::timeout_at(deadline, sub.recv()).await {
        let lat = now_us().saturating_sub(f.captured_us);
        let t = start.elapsed().as_secs();
        if t != sec {
            report(sec, sec_frames, sec_bytes, &mut sec_lat, rate);
            (sec, sec_frames, sec_bytes) = (t, 0, 0);
            sec_lat.clear();
            if let Some(alt) = bitrate_alt {
                if t.is_multiple_of(5) {
                    rate = if (t / 5) % 2 == 1 {
                        alt
                    } else {
                        v.bitrate_kbps
                    };
                    handle.set_bitrate(rate);
                    eprintln!("t={t}s bitrate set to {rate} kbps");
                }
            }
            if keyframe_every.is_some_and(|n| n > 0 && t.is_multiple_of(n)) {
                handle.request_keyframe();
                eprintln!("t={t}s keyframe requested");
            }
        }
        if f.key && frames > 0 {
            eprintln!(
                "t={:.3}s keyframe (frame {frames}, {} bytes)",
                start.elapsed().as_secs_f64(),
                f.data.len()
            );
        }
        if f.codec == Codec::Vp8 {
            // IVF container (what ffmpeg/ffplay read for raw VP8): file header
            // once, then 12 bytes per frame. Timestamps in microseconds.
            if frames == 0 {
                let mut h = Vec::with_capacity(32);
                h.extend_from_slice(b"DKIF");
                h.extend_from_slice(&0u16.to_le_bytes());
                h.extend_from_slice(&32u16.to_le_bytes());
                h.extend_from_slice(b"VP80");
                h.extend_from_slice(&(f.width as u16).to_le_bytes());
                h.extend_from_slice(&(f.height as u16).to_le_bytes());
                h.extend_from_slice(&1_000_000u32.to_le_bytes());
                h.extend_from_slice(&1u32.to_le_bytes());
                h.extend_from_slice(&0u32.to_le_bytes());
                h.extend_from_slice(&0u32.to_le_bytes());
                file.write_all(&h)?;
            }
            file.write_all(&(f.data.len() as u32).to_le_bytes())?;
            file.write_all(&f.captured_us.to_le_bytes())?;
        }
        file.write_all(&f.data)?;
        frames += 1;
        keys += u64::from(f.key);
        bytes += f.data.len() as u64;
        sec_frames += 1;
        sec_bytes += f.data.len() as u64;
        sec_lat.push(lat);
        lat_all.push(lat);
        sizes.insert((f.width, f.height));
    }
    file.flush()?;
    drop(sub);
    let s = handle.stats();
    lat_all.sort_unstable();
    let sizes: Vec<String> = sizes.iter().map(|(w, h)| format!("{w}x{h}")).collect();
    eprintln!(
        "wrote {frames} frames ({keys} key, {}), {bytes} bytes to {} (encode avg {:.1} ms, \
         capture-to-encoded median {:.1} ms max {:.1} ms, dropped {}, signal {:?})",
        sizes.join(", "),
        out.display(),
        s.encode_ms_avg,
        lat_all.get(lat_all.len() / 2).copied().unwrap_or(0) as f64 / 1000.0,
        lat_all.last().copied().unwrap_or(0) as f64 / 1000.0,
        s.dropped,
        s.signal
    );
    Ok(())
}

/// The pipeline the server runs, from `[video]`: the configured source and
/// encoder (switchable from the web API, see [`EncoderSwitch`]). `None` (video off, the rest of the server still runs) when no
/// encoder can be opened, e.g. built without `sw-encoder` and no hardware one.
pub fn from_config(v: &crate::config::Video) -> anyhow::Result<Option<Pipeline>> {
    let encoder = match open_switchable(v) {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!("video off: {e:#}");
            return Ok(None);
        }
    };
    Ok(Some(Pipeline::new(
        open_source(&v.source, v)?,
        encoder,
        PipelineConfig {
            bitrate_kbps: v.bitrate_kbps,
            gop: v.gop,
            drop_same_frames: v.drop_same_frames,
            ..Default::default()
        },
    )))
}

/// `unkvm video-formats`: what every video node (or just `only`) is and offers.
pub fn print_formats(only: Option<&std::path::Path>) -> anyhow::Result<()> {
    use v4l2::{detect, uvc};
    let paths: Vec<std::path::PathBuf> = match only {
        Some(p) => vec![p.to_owned()],
        None => detect::scan().into_iter().map(|c| c.path).collect(),
    };
    if paths.is_empty() {
        println!("no video devices found");
    }
    for p in paths {
        match uvc::list_formats(&p) {
            Ok(lines) => lines.iter().for_each(|l| println!("{l}")),
            Err(e) => println!("{}: {e}", p.display()),
        }
        // Encoders and decoders: what the codec node accepts (only when asked
        // for by name, so a plain listing stays short).
        if only.is_some() {
            if let Ok(lines) = m2m::device::describe(&p) {
                lines.iter().for_each(|l| println!("{l}"));
            }
        }
    }
    Ok(())
}
