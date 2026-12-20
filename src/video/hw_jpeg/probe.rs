// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! `unkvm hw-jpeg-test`: decode JPEG files on the hardware decoder, print
//! every step, the capture format, timings and the difference to the
//! software decoder; optionally feed the pictures to the H.264 encoder.
//! Reads no config file. Every wait is bounded; the device is released on
//! every path (the decoder and encoder close on drop).

use super::device::RealJpegM2m;
use super::{gpu_mem_mb, HwConfig, HwJpegDecoder, HwResult};
use crate::video::jpeg::MjpegDecoder;
use crate::video::m2m::{M2mConfig, M2mEncoder};
use crate::video::types::{Encoder, PixelFormat, RawFrame};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// utime + stime of this process in clock ticks.
fn cpu_ticks() -> u64 {
    let s = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let rest = s.rsplit_once(')').map_or("", |(_, r)| r);
    let f: Vec<&str> = rest.split_whitespace().collect();
    // After the ")": state is field 3, utime 14, stime 15 (1-based in proc(5)).
    let get = |i: usize| {
        f.get(i - 3)
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
    };
    get(14) + get(15)
}

fn ticks_per_sec() -> f64 {
    // SAFETY: plain sysconf.
    let t = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if t > 0 {
        t as f64
    } else {
        100.0
    }
}

fn pct(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let i = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[i]
}

/// `UNKVM_HWJPEG_CAPTURE=mmap` forces the driver's buffers.
fn capture_mem() -> super::device::CaptureMem {
    match std::env::var("UNKVM_HWJPEG_CAPTURE").as_deref() {
        Ok("mmap") => super::device::CaptureMem::Mmap,
        _ => super::device::CaptureMem::best(),
    }
}

/// `UNKVM_HWJPEG_NOSIZE=1`: do not tell the driver the size;
/// `UNKVM_HWJPEG_FMT=NC12` etc.: another capture format.
fn experiment(d: &mut RealJpegM2m) {
    let fmt = std::env::var("UNKVM_HWJPEG_FMT")
        .ok()
        .and_then(|f| <[u8; 4]>::try_from(f.as_bytes()).ok())
        .map(|b| crate::video::v4l2::FourCc(u32::from_le_bytes(b)))
        .unwrap_or(crate::video::v4l2::FourCc::YUV420);
    d.set_experiment(std::env::var_os("UNKVM_HWJPEG_NOSIZE").is_none(), fmt);
}

fn opener(device: PathBuf) -> super::Opener {
    Box::new(move || {
        RealJpegM2m::open_with(&device, capture_mem()).map(|mut d| {
            experiment(&mut d);
            Box::new(d) as Box<dyn super::JpegM2m>
        })
    })
}

/// Mean and max absolute difference per plane of two I420 pictures.
fn diff(a: &[u8], b: &[u8], w: usize, h: usize) -> String {
    if a.len() != b.len() {
        return format!("sizes differ ({} vs {})", a.len(), b.len());
    }
    let ys = w * h;
    let cs = (w / 2) * (h / 2);
    let planes = [("Y", 0, ys), ("U", ys, cs), ("V", ys + cs, cs)];
    let mut parts = Vec::new();
    for (n, off, len) in planes {
        let (mut sum, mut max, mut signed) = (0u64, 0u8, 0i64);
        for (x, y) in a[off..off + len].iter().zip(&b[off..off + len]) {
            let d = x.abs_diff(*y);
            sum += u64::from(d);
            max = max.max(d);
            signed += i64::from(*x) - i64::from(*y);
        }
        parts.push(format!(
            "{n} mean |d| {:.2} (mean hw-sw {:+.2}) max {max}",
            sum as f64 / len as f64,
            signed as f64 / len as f64
        ));
    }
    parts.join(", ")
}

/// Keep the decoder fed: queue a frame whenever an input buffer is free,
/// take pictures as they come; print when each picture arrives.
fn pipelined(device: &Path, jpeg: &[u8], count: u32, timeout_ms: u64) -> anyhow::Result<()> {
    use super::{JpegM2m, Wait};
    let (w, h) = crate::video::jpeg::dimensions(jpeg).ok_or_else(|| anyhow::anyhow!("no size"))?;
    let data = crate::video::jpeg::with_tables(jpeg);
    let mut d = RealJpegM2m::open_with(device, capture_mem())?;
    experiment(&mut d);
    println!("pipelined: start {w}x{h}");
    let r = (|| -> anyhow::Result<()> {
        let l = d.start(w, h, super::input_size(data.len()))?;
        println!("capture format {l:?}");
        let start = Instant::now();
        let deadline = start + Duration::from_millis(timeout_ms * 10);
        let (mut queued, mut got) = (0u32, 0u32);
        let mut sent = std::collections::HashMap::new();
        while got < count && Instant::now() < deadline {
            if queued < count && d.queue_jpeg(&data, u64::from(queued) + 1, Duration::ZERO)? {
                queued += 1;
                sent.insert(u64::from(queued), Instant::now());
                println!(
                    "{:8.2} ms: queued #{queued}",
                    start.elapsed().as_secs_f64() * 1000.0
                );
            }
            let mut n = 0usize;
            match d.wait_frame(Duration::from_millis(20), &mut |b| n = b.len())? {
                Wait::Frame { token, error } => {
                    got += 1;
                    let lat = sent.get(&token).map(|t| t.elapsed().as_secs_f64() * 1000.0);
                    println!(
                        "{:8.2} ms: picture token {token} ({n} bytes{}), {lat:.2?} ms after queueing",
                        start.elapsed().as_secs_f64() * 1000.0,
                        if error { ", ERROR flag" } else { "" }
                    );
                }
                Wait::SourceChange => {
                    println!(
                        "{:8.2} ms: SOURCE_CHANGE",
                        start.elapsed().as_secs_f64() * 1000.0
                    );
                    let l = d.restart_capture()?;
                    println!("capture format now {l:?}");
                }
                Wait::Timeout => {}
            }
        }
        println!("queued {queued}, pictures {got}; {}", d.debug_state());
        Ok(())
    })();
    d.stop();
    drop(d);
    println!("pipelined: stopped and closed");
    r
}

/// `unkvm hw-jpeg-test` arguments.
#[derive(clap::Args, Debug)]
pub struct TestArgs {
    #[arg(long, default_value = "/dev/video10")]
    pub device: PathBuf,
    /// Decodes per file
    #[arg(long, default_value_t = 50)]
    pub count: u32,
    /// Longest wait per frame in milliseconds (5x for the first frame)
    #[arg(long, default_value_t = 500)]
    pub timeout_ms: u64,
    /// Afterwards, decode and H.264-encode the last file together for this many seconds
    #[arg(long, default_value_t = 0)]
    pub encode_seconds: u64,
    #[arg(long, default_value = "/dev/video11")]
    pub encoder: PathBuf,
    /// Keep frames queued instead of one at a time (prints each arrival)
    #[arg(long)]
    pub pipeline: bool,
    /// Write the last hardware and software pictures (I420) of each file here
    #[arg(long)]
    pub dump: Option<PathBuf>,
    pub files: Vec<PathBuf>,
}

pub fn run(a: &TestArgs) -> anyhow::Result<()> {
    let (device, files, count, timeout_ms) = (a.device.as_path(), &a.files, a.count, a.timeout_ms);
    let (encode_seconds, encoder, pipeline, dump) = (
        a.encode_seconds,
        a.encoder.as_path(),
        a.pipeline,
        a.dump.as_deref(),
    );
    if pipeline {
        for f in files {
            println!("\n== {}", f.display());
            pipelined(device, &std::fs::read(f)?, count, timeout_ms)?;
        }
        return Ok(());
    }
    match gpu_mem_mb() {
        Some(m) => {
            println!("GPU memory (RAM in revision code - ARM memory in device tree): {m} MB")
        }
        None => println!("GPU memory: cannot tell"),
    }
    let cfg = HwConfig {
        first_timeout: Duration::from_millis(timeout_ms.max(100) * 5),
        timeout: Duration::from_millis(timeout_ms.max(10)),
        max_flagged: 3,
        trace: true,
    };
    {
        println!("open {} and query it", device.display());
        let d = RealJpegM2m::open(device)?;
        let c = d.capability();
        let (ins, outs) = d.formats()?;
        let list = |v: &[crate::video::v4l2::FourCc]| {
            v.iter()
                .map(|f| f.to_string())
                .collect::<Vec<_>>()
                .join(" ")
        };
        println!(
            "driver {} card {:?}; takes: {}; gives: {}",
            c.driver,
            c.card,
            list(&ins),
            list(&outs)
        );
        // Closed here, before anything is configured.
    }
    let mut last_ok: Option<(Vec<u8>, Vec<u8>, u32, u32)> = None;
    for file in files {
        let jpeg = std::fs::read(file)?;
        println!("\n== {} ({} bytes)", file.display(), jpeg.len());
        let mut sw_out = Vec::new();
        let mut sw = MjpegDecoder::new();
        let t = Instant::now();
        let sw_info = sw.decode_i420(&jpeg, &mut sw_out);
        println!(
            "software decode: {:?} in {:.1} ms",
            sw_info.as_ref().map(|d| (d.width, d.height)),
            t.elapsed().as_secs_f64() * 1000.0
        );
        let mut dec = HwJpegDecoder::new(cfg, opener(device.to_path_buf()));
        let mut out = Vec::new();
        let mut times = Vec::new();
        let (mut ready, mut copy) = (Vec::new(), Vec::new());
        let (mut flagged, mut failed) = (0u32, None);
        let cpu0 = cpu_ticks();
        let wall0 = Instant::now();
        for i in 0..count {
            if i == 2 {
                dec.set_trace(false);
                println!("(steps of later frames not printed)");
            }
            let t = Instant::now();
            match dec.decode_i420(&jpeg, &mut out) {
                HwResult::Ok(d) => {
                    times.push(t.elapsed().as_secs_f64() * 1000.0);
                    if i > 0 {
                        ready.push(f64::from(d.decode_us) / 1000.0);
                        copy.push(f64::from(d.convert_us) / 1000.0);
                    }
                }
                HwResult::Flagged => flagged += 1,
                HwResult::Bad(e) => {
                    println!("frame {i}: rejected as broken: {e}");
                    break;
                }
                HwResult::Failed(e) => {
                    println!("frame {i}: decoder FAILED: {e}");
                    failed = Some(e);
                    break;
                }
            }
        }
        let wall = wall0.elapsed().as_secs_f64();
        let cpu = (cpu_ticks() - cpu0) as f64 / ticks_per_sec();
        println!(
            "capture layout: {:?}; capture buffers: {}; device configurations: {}",
            dec.last_layout,
            dec.capture_mem(),
            dec.configures
        );
        dec.set_trace(true);
        dec.close();
        drop(dec);
        let n = times.len();
        let first = times.first().copied().unwrap_or(0.0);
        let mut later: Vec<f64> = times.iter().skip(1).copied().collect();
        later.sort_by(f64::total_cmp);
        println!(
            "decoded {n} of {count}, {flagged} flagged; first {first:.2} ms; later frames median {:.2} ms, \
             p95 {:.2} ms, max {:.2} ms; CPU {:.0}% of one core over {:.2} s",
            pct(&later, 0.5),
            pct(&later, 0.95),
            later.last().copied().unwrap_or(0.0),
            if wall > 0.0 { cpu / wall * 100.0 } else { 0.0 },
            wall
        );
        ready.sort_by(f64::total_cmp);
        copy.sort_by(f64::total_cmp);
        println!(
            "of which: until the picture was ready median {:.2} ms, copy out of the driver's buffer \
             median {:.2} ms (p95 {:.2})",
            pct(&ready, 0.5),
            pct(&copy, 0.5),
            pct(&copy, 0.95)
        );
        if n > 0 {
            if let Some(dir) = dump {
                let name = file
                    .file_name()
                    .map_or("x".into(), |n| n.to_string_lossy().to_string());
                std::fs::write(dir.join(format!("{name}.hw.i420")), &out)?;
                std::fs::write(dir.join(format!("{name}.sw.i420")), &sw_out)?;
            }
            if let Ok(d) = &sw_info {
                println!(
                    "hardware vs software: {}",
                    diff(&out, &sw_out, d.width as usize, d.height as usize)
                );
                last_ok = Some((jpeg.clone(), out.clone(), d.width, d.height));
            }
        }
        if failed.is_some() {
            anyhow::bail!("hardware decode failed; stopping");
        }
    }
    if encode_seconds > 0 {
        let Some((jpeg, _, w, h)) = last_ok else {
            anyhow::bail!("no picture decoded; not testing the encoder");
        };
        combined(device, encoder, &jpeg, w, h, encode_seconds, cfg)?;
    }
    Ok(())
}

/// Decoder and encoder at the same time: decode `jpeg`, encode the picture,
/// at up to 30 fps for `secs` seconds.
fn combined(
    device: &Path,
    encoder: &Path,
    jpeg: &[u8],
    w: u32,
    h: u32,
    secs: u64,
    mut cfg: HwConfig,
) -> anyhow::Result<()> {
    println!("\n== decoder and encoder together for {secs} s ({w}x{h}, 30 fps)");
    cfg.trace = false;
    let mut dec = HwJpegDecoder::new(cfg, opener(device.to_path_buf()));
    let mut ecfg = M2mConfig::new(encoder, 4000, 60);
    ecfg.timeout = Duration::from_millis(1000);
    let mut enc = M2mEncoder::new(ecfg);
    let (mut dts, mut ets) = (Vec::new(), Vec::new());
    let (mut bytes, mut frames) = (0usize, 0u32);
    let start = Instant::now();
    let cpu0 = cpu_ticks();
    let mut next = start;
    let mut out = Vec::new();
    let mut result = Ok(());
    while start.elapsed() < Duration::from_secs(secs) {
        let now = Instant::now();
        if now < next {
            std::thread::sleep(next - now);
        }
        next += Duration::from_micros(33_333);
        let t = Instant::now();
        match dec.decode_i420(jpeg, &mut out) {
            HwResult::Ok(_) => dts.push(t.elapsed().as_secs_f64() * 1000.0),
            other => {
                result = Err(anyhow::anyhow!("decode: {other:?}"));
                break;
            }
        }
        let f = RawFrame {
            format: PixelFormat::I420,
            width: w & !1,
            height: h & !1,
            captured_us: crate::video::types::now_us(),
            data: bytes::Bytes::copy_from_slice(&out),
        };
        let t = Instant::now();
        match enc.encode(&f) {
            Ok(Some(e)) => {
                ets.push(t.elapsed().as_secs_f64() * 1000.0);
                bytes += e.data.len();
                frames += 1;
            }
            Ok(None) => {}
            Err(e) => {
                result = Err(anyhow::anyhow!("encode: {e:#}"));
                break;
            }
        }
    }
    let wall = start.elapsed().as_secs_f64();
    let cpu = (cpu_ticks() - cpu0) as f64 / ticks_per_sec();
    dec.close();
    drop(dec);
    drop(enc);
    dts.sort_by(f64::total_cmp);
    ets.sort_by(f64::total_cmp);
    println!(
        "{frames} frames encoded in {wall:.1} s ({:.1} fps), {} KB; decode median {:.2} p95 {:.2} ms; \
         encode median {:.2} p95 {:.2} ms; CPU {:.0}% of one core",
        f64::from(frames) / wall,
        bytes / 1024,
        pct(&dts, 0.5),
        pct(&dts, 0.95),
        pct(&ets, 0.5),
        pct(&ets, 0.95),
        cpu / wall * 100.0
    );
    result
}
