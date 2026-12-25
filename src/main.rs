// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

mod audio;
mod auth;
mod camera;
mod config;
mod control;
mod doctor;
mod hid;
mod install;
mod link;
mod mcp;
mod media;
mod mic;
mod nat;
mod remote;
mod resolve;
mod state;
mod video;
mod web;
mod webrtc;

use clap::{Parser, Subcommand};
use config::Config;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "unkvm", version, about)]
struct Cli {
    /// Path to the config file (default: /etc/unkvm/config.toml, optional)
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Debug: limit outgoing WebRTC UDP to this many kbit/s (a simulated slow
    /// link with a 300 ms drop-tail buffer and 20 ms delay), to test
    /// bandwidth adaptation. 0 = off.
    #[arg(long, default_value_t = 0)]
    throttle_kbps: u32,
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the server (default)
    Serve,
    /// Config file helpers
    Config {
        /// Print the full default config file and exit
        #[arg(long)]
        print_default: bool,
    },
    /// Run the video pipeline for a while and write the H.264 stream to a file
    VideoDump {
        /// "test", "v4l2", "uvc" or "auto" (default: video.source from the config)
        #[arg(long)]
        source: Option<String>,
        /// Capture device node or "auto" (default: video.device)
        #[arg(long)]
        device: Option<String>,
        #[arg(long, default_value_t = 3)]
        seconds: u64,
        #[arg(long)]
        width: Option<u32>,
        #[arg(long)]
        height: Option<u32>,
        #[arg(long)]
        fps: Option<u32>,
        #[arg(long)]
        bitrate_kbps: Option<u32>,
        /// "auto", "m2m" or "software" (default: video.encoder)
        #[arg(long)]
        encoder: Option<String>,
        /// Switch the bitrate between --bitrate-kbps and this every 5 seconds
        #[arg(long)]
        bitrate_alt: Option<u32>,
        /// Ask for a keyframe every this many seconds (as a new viewer or a
        /// lost packet does)
        #[arg(long)]
        keyframe_every: Option<u64>,
        /// Output file: Annex-B H.264 (hardware encoder) or IVF VP8 (software encoder)
        out: PathBuf,
    },
    /// Capture and encode target sound for a while and write it as Ogg/Opus (and optionally the
    /// raw PCM as WAV); prints levels, encode time and delay once a second
    AudioDump {
        /// "auto", a PCM node, "hw:N[,D]", a card id/name or "test" (default: audio.device)
        #[arg(long)]
        device: Option<String>,
        #[arg(long, default_value_t = 5)]
        seconds: u64,
        #[arg(long)]
        bitrate_kbps: Option<u32>,
        /// Opus complexity 0-10 (default: audio.complexity)
        #[arg(long)]
        complexity: Option<u32>,
        /// Also write the captured PCM to this WAV file
        #[arg(long)]
        wav: Option<PathBuf>,
        /// Output file (Ogg/Opus)
        out: PathBuf,
    },
    /// Play a short quiet tone into the microphone's playback device (the USB gadget's sound
    /// card) and report whether the host takes the samples. Do not run it while a viewer's
    /// microphone is on: the device can be opened only once
    MicTest {
        /// "auto" (the gadget's card), a PCM node, "hw:N[,D]", a card id (default:
        /// microphone.device)
        #[arg(long)]
        device: Option<String>,
        /// 0.2 to 3
        #[arg(long, default_value_t = 2.0)]
        seconds: f64,
        /// Tone level, -60 to -30 dBFS
        #[arg(long, default_value_t = -36.0, allow_hyphen_values = true)]
        dbfs: f64,
    },
    /// Decode an Ogg/Opus file (from audio-dump) to WAV and print its levels
    #[command(hide = true)]
    AudioDecode { input: PathBuf, out: PathBuf },
    /// Check the host for what the configured backends need, and whether PiKVM is in the way
    Doctor,
    /// Print the licences of the third-party code in this binary (libjpeg-turbo)
    Licenses,
    /// Open the configured MCU HID link and print its state (online, LEDs); sends no key or
    /// mouse event unless --allow-input
    HidProbe {
        #[arg(long, default_value_t = 10)]
        seconds: u64,
        /// Tap Scroll Lock twice on the target PC to see the LED round trip
        #[arg(long)]
        allow_input: bool,
    },
    /// Write the default config, copy this binary to /usr/local/bin and create the service.
    /// Changes nothing in /boot: prints the lines to add.
    Install(install::InstallOpts),
    /// List the video devices and, for each capture device, the formats, sizes and rates it offers
    VideoFormats {
        /// Only this device node
        device: Option<PathBuf>,
    },
    /// Time the software MJPEG decoder on JPEG files (decode and 4:2:0 conversion, per frame)
    #[command(hide = true)]
    JpegBench {
        /// Frames to decode per file (after 30 warm-up frames)
        #[arg(long, default_value_t = 200)]
        iterations: usize,
        files: Vec<PathBuf>,
    },
    /// Test the hardware JPEG decoder (/dev/video10) with JPEG files; reads no config
    #[command(hide = true)]
    HwJpegTest(video::hw_jpeg::probe::TestArgs),
    /// Local certificate authority for the HTTPS certificate (see docs/tls.md)
    #[command(subcommand)]
    Tls(TlsCmd),
    /// The link to a helper instance (docs/link.md)
    #[command(subcommand)]
    Link(LinkCmd),
    /// Access tokens for MCP clients such as Claude Code (docs/mcp.md)
    #[command(subcommand)]
    McpToken(McpTokenCmd),
    /// Set the login password (stored as an argon2 hash in the config file)
    Passwd {
        /// Read the password from one line of stdin instead of prompting
        #[arg(long)]
        stdin: bool,
    },
}

#[derive(Subcommand)]
enum McpTokenCmd {
    /// Make a token and add its hash to the config file as a [[mcp.token]] entry. The token is
    /// printed once and stored nowhere; restart unkvm to use it
    Add {
        /// A name for it (letters, digits, '.', '_', '-'), e.g. claude-laptop
        name: String,
        /// What it may do: view, control, media (comma separated)
        #[arg(long, value_delimiter = ',', default_value = "view,control")]
        scopes: Vec<String>,
    },
    /// List the tokens of the config file (names and scopes)
    List,
    /// Remove a token from the config file (revoked at the next start)
    Remove { name: String },
}

fn mcp_token_cmd(cmd: &McpTokenCmd, config_path: &std::path::Path) -> anyhow::Result<()> {
    match cmd {
        McpTokenCmd::Add { name, scopes } => {
            let mut sc = Vec::new();
            for s in scopes {
                sc.push(mcp::Scope::parse(s).ok_or_else(|| {
                    anyhow::anyhow!("unknown scope {s:?}: use view, control, media")
                })?);
            }
            let token = mcp::token::add(config_path, name, &sc)?;
            let cfg = Config::load(Some(config_path))?;
            println!("token for {name:?} ({}):", mcp::Scopes::new(sc).text());
            println!();
            println!("  {token}");
            println!();
            println!(
                "It is shown only now; {} holds only its hash.",
                config_path.display()
            );
            if !cfg.mcp.enabled {
                println!("MCP is off: set [mcp] enabled = true in the config file.");
            }
            println!("Restart unkvm, then on the AI client's computer (docs/mcp.md):");
            println!(
                "  claude mcp add --transport http unkvm {}://<device>:{}/mcp --header \"Authorization: Bearer {token}\"",
                if cfg.mcp.http_listen.is_empty() && cfg.tls.enabled { "https" } else { "http" },
                if cfg.mcp.http_listen.is_empty() {
                    cfg.server.listen.rsplit(':').next().unwrap_or("8080").to_string()
                } else {
                    cfg.mcp.http_listen.rsplit(':').next().unwrap_or("8081").to_string()
                }
            );
        }
        McpTokenCmd::List => {
            let cfg = Config::load(Some(config_path))?;
            for l in mcp::token::list_lines(&cfg.mcp.tokens) {
                println!("{l}");
            }
        }
        McpTokenCmd::Remove { name } => {
            if mcp::token::remove(config_path, name)? {
                println!("removed {name:?}; restart unkvm for it to take effect");
            } else {
                anyhow::bail!("no token named {name:?}");
            }
        }
    }
    Ok(())
}

#[derive(Subcommand)]
enum LinkCmd {
    /// Print the link key for the helper's `link.key` (a secret: derived from the TLS key and
    /// `link.generation`, nothing is stored)
    Key,
}

#[derive(Subcommand)]
enum TlsCmd {
    /// Create the CA and sign the HTTPS certificate with it (needs a writable disk). An existing
    /// TLS private key is kept
    InitCa {
        /// Extra DNS name or IP address (repeatable); added to the defaults and `tls.names`
        #[arg(long = "name")]
        names: Vec<String>,
        /// Validity of the HTTPS certificate in days (Apple allows at most 825)
        #[arg(long, default_value_t = web::localca::DEFAULT_LEAF_DAYS)]
        days: u32,
        /// Validity of the CA certificate in days
        #[arg(long, default_value_t = web::localca::DEFAULT_CA_DAYS)]
        ca_days: u32,
        /// Do not limit the CA to the certificate's names (anyone with the CA key could then
        /// impersonate any site for the devices that trust it)
        #[arg(long)]
        no_name_constraints: bool,
        /// Make a new CA although one exists (it must be installed again on every device)
        #[arg(long)]
        replace: bool,
    },
    /// Sign the HTTPS certificate again with the same key and CA (needs a writable disk)
    Renew {
        /// Names for the certificate; default: those of the current one
        #[arg(long = "name")]
        names: Vec<String>,
        #[arg(long, default_value_t = web::localca::DEFAULT_LEAF_DAYS)]
        days: u32,
    },
    /// Show the CA and the HTTPS certificate
    Status,
}

fn tls_cmd(cmd: &TlsCmd, cfg: &Config, config_path: &std::path::Path) -> anyhow::Result<()> {
    use web::localca as ca;
    anyhow::ensure!(
        cfg.tls.cert.is_empty() && cfg.tls.key.is_empty(),
        "tls.cert and tls.key are set: the local CA only manages the generated certificate beside the config file"
    );
    let dir = config_path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    let writable = |dir: &std::path::Path| {
        anyhow::ensure!(
            !state::fs_readonly(&dir.join(ca::CA_CERT)),
            "cannot write in {}: {}",
            dir.display(),
            state::READ_ONLY_ADVICE
        );
        Ok(())
    };
    let show = |d: &ca::Done| {
        println!("names: {}", d.names.join(", "));
        println!(
            "TLS private key: {}",
            if d.key_reused {
                "kept (the remote dial-in identity is unchanged)"
            } else {
                "new"
            }
        );
        println!("HTTPS certificate valid until {}", d.leaf_not_after);
        println!("CA SHA-256 {}", d.ca_fingerprint);
        println!(
            "restart unkvm to use it; install {} on your devices (docs/tls.md)",
            dir.join(ca::CA_CERT).display()
        );
    };
    match cmd {
        TlsCmd::InitCa {
            names,
            days,
            ca_days,
            no_name_constraints,
            replace,
        } => {
            writable(dir)?;
            let mut all = ca::default_names(&cfg.server.listen, &cfg.tls.names);
            all.extend(names.iter().cloned());
            let o = ca::Opts {
                names: all,
                leaf_days: *days,
                ca_days: *ca_days,
                name_constraints: !*no_name_constraints,
            };
            show(&ca::init_ca(dir, &o, *replace)?);
        }
        TlsCmd::Renew { names, days } => {
            writable(dir)?;
            let mut all = names.clone();
            if !all.is_empty() {
                all.extend(cfg.tls.names.iter().cloned());
            }
            show(&ca::renew(dir, all, *days)?);
        }
        TlsCmd::Status => {
            for l in ca::report(&ca::status(dir, ca::now_unix())) {
                println!("{l}");
            }
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    if let Some(Cmd::Config { print_default }) = &cli.command {
        if *print_default {
            print!("{}", Config::default().to_toml());
            return Ok(());
        }
        anyhow::bail!("nothing to do; try `unkvm config --print-default`");
    }

    let config_path = cli
        .config
        .clone()
        .unwrap_or_else(|| config::DEFAULT_PATH.into());
    if let Some(Cmd::Passwd { stdin }) = &cli.command {
        return passwd(&config_path, *stdin);
    }
    if let Some(Cmd::McpToken(c)) = &cli.command {
        return mcp_token_cmd(c, &config_path);
    }

    if let Some(Cmd::Install(o)) = &cli.command {
        for l in install::install(o, &std::env::current_exe()?)? {
            println!("{l}");
        }
        return Ok(());
    }

    if let Some(Cmd::Licenses) = &cli.command {
        // A closed pipe (`unkvm licenses | head`) is not an error.
        let text = include_str!("../THIRD-PARTY-NOTICES");
        match std::io::Write::write_all(&mut std::io::stdout().lock(), text.as_bytes()) {
            Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => return Err(e.into()),
            _ => {}
        }
        return Ok(());
    }

    if let Some(Cmd::JpegBench { iterations, files }) = &cli.command {
        return video::jpeg::bench(files, *iterations);
    }

    if let Some(Cmd::HwJpegTest(args)) = &cli.command {
        return video::hw_jpeg::probe::run(args);
    }

    if let Some(Cmd::AudioDecode { input, out }) = &cli.command {
        return audio::decode(input, out);
    }

    if let Some(Cmd::VideoFormats { device }) = &cli.command {
        return video::print_formats(device.as_deref());
    }

    let mut cfg = Config::load(cli.config.as_deref())?;
    cfg.webrtc.throttle_kbps = cli.throttle_kbps;
    resolve::init(&cfg.net);
    if let Some(Cmd::Tls(t)) = &cli.command {
        return tls_cmd(t, &cfg, &config_path);
    }
    if let Some(Cmd::Link(LinkCmd::Key)) = &cli.command {
        return link::print_key(&cfg, &config_path);
    }
    if let Some(Cmd::Doctor) = &cli.command {
        doctor::run(&cfg, &config_path);
        return Ok(());
    }
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(&cfg.log.level));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
    if let Some(Cmd::VideoDump {
        source,
        device,
        seconds,
        width,
        height,
        fps,
        bitrate_kbps,
        encoder,
        bitrate_alt,
        keyframe_every,
        out,
    }) = cli.command
    {
        let mut v = cfg.video.clone();
        v.width = width.unwrap_or(v.width);
        v.height = height.unwrap_or(v.height);
        v.fps = fps.unwrap_or(v.fps);
        v.bitrate_kbps = bitrate_kbps.unwrap_or(v.bitrate_kbps);
        v.device = device.unwrap_or(v.device);
        v.encoder = encoder.unwrap_or(v.encoder);
        let source = source.unwrap_or_else(|| v.source.clone());
        return video::dump(&source, seconds, &v, &out, bitrate_alt, keyframe_every).await;
    }

    if let Some(Cmd::AudioDump {
        device,
        seconds,
        bitrate_kbps,
        complexity,
        wav,
        out,
    }) = cli.command
    {
        let mut a = cfg.audio.clone();
        a.device = device.unwrap_or(a.device);
        a.bitrate_kbps = bitrate_kbps.unwrap_or(a.bitrate_kbps);
        a.complexity = complexity.unwrap_or(a.complexity);
        return audio::dump(&a, &cfg.video.device, seconds, &out, wav.as_deref());
    }

    if let Some(Cmd::MicTest {
        device,
        seconds,
        dbfs,
    }) = &cli.command
    {
        let d = device.clone().unwrap_or(cfg.microphone.device.clone());
        return mic::tone_test(&d, *seconds, *dbfs);
    }

    if let Some(Cmd::HidProbe {
        seconds,
        allow_input,
    }) = cli.command
    {
        return hid::probe(&cfg.hid, seconds, allow_input).await;
    }

    cfg.link.check()?;
    let plan = cfg.functions.resolve_all(&cfg);
    for l in plan.lines() {
        tracing::info!("functions: {l}");
    }
    let mic_local = plan.microphone.source == link::Source::Local;
    let gadget = cfg.hid.backend == hid::HidBackendKind::Otg;
    // The gadget gets its UAC2 function only when asked for ([hid.otg] microphone = true) and
    // the microphone is played here into it.
    cfg.hid.otg.microphone =
        cfg.hid.otg.microphone && mic_local && gadget && !cfg.microphone.explicit_device();
    // The same for the camera's UVC function ([hid.otg] camera = true); its sizes and rates
    // come from [camera] (a bad list refuses the start, like any bad config).
    let cam_local = plan.camera.source == link::Source::Local;
    cfg.hid.otg.camera = cfg.hid.otg.camera && cam_local && gadget && !cfg.camera.is_null();
    if cfg.hid.otg.camera {
        cfg.hid.otg.camera_frames = cfg.camera.frames()?;
    }
    let helper = cfg.link.is_helper();
    // The virtual media drive only with [media] isodir set and usable, on the gadget that is
    // plugged into the target: a helper's (the primary's page drives it over the link), or a
    // single host's. Unset: the gadget is exactly as without the feature.
    let media_dir = media::prepare_dir(&cfg.media);
    let media_remote = !helper && !plan.hid_local();
    cfg.hid.otg.mass_storage = gadget && matches!(media_dir, Some(Ok(_))) && !media_remote;
    // The primary's side of the link: helper tunnels, and the backend of helper functions.
    let link = (!helper && cfg.link.accept).then(|| {
        let (l, rx) = link::primary::LinkPrimary::new(&cfg.link, &plan);
        tokio::spawn(l.clone().run(rx));
        l
    });
    let local = if helper || plan.hid_local() || cfg.hid.otg.microphone || cfg.hid.otg.camera {
        Some(hid::create(&cfg.hid)?)
    } else {
        None
    };
    let hid: std::sync::Arc<dyn hid::HidBackend> = if helper {
        local.clone().expect("built above")
    } else {
        let source = |s: link::Source| -> Option<std::sync::Arc<dyn hid::HidBackend>> {
            match s {
                link::Source::Local => local.clone(),
                link::Source::Helper => link
                    .as_ref()
                    .map(|l| l.hid() as std::sync::Arc<dyn hid::HidBackend>),
                _ => None,
            }
        };
        let (k, p) = (source(plan.keyboard.source), source(plan.pointer.source));
        match (&k, &p) {
            (Some(a), Some(b)) if std::sync::Arc::ptr_eq(a, b) => a.clone(),
            _ => std::sync::Arc::new(hid::RoutedHid::new(k, p)),
        }
    };
    // The microphone's player on this host: into the gadget's UAC2 card, or an explicit
    // microphone.device.
    let mut mic_player = if !mic_local {
        None
    } else {
        let usable = if cfg.microphone.explicit_device() {
            Ok(())
        } else {
            match local.as_ref().and_then(|h| h.usb_microphone()) {
                Some(r) => r,
                None => Err(
                    "the USB gadget has no microphone function ([hid.otg] microphone = true \
                     with hid.backend = \"otg\") and no microphone.device is set"
                        .into(),
                ),
            }
        };
        match usable {
            Ok(()) => Some(cfg.microphone.player()?),
            Err(e) => {
                tracing::warn!("mic: not offered: {e}");
                None
            }
        }
    };
    // The camera's sink on this host: the gadget's UVC function, or the emulated host.
    let cam_sink: Result<std::sync::Arc<camera::uvc::Sink>, String> = if !cam_local {
        Err(plan.camera.why.clone())
    } else if cfg.camera.is_null() {
        cfg.camera.null_sink().map_err(|e| format!("{e:#}"))
    } else {
        match local.as_ref().and_then(|h| h.usb_camera()) {
            Some(r) => r,
            None => Err(
                "the USB gadget has no camera function ([hid.otg] camera = true with \
                         hid.backend = \"otg\")"
                    .into(),
            ),
        }
    };
    if cam_local {
        if let Err(e) = &cam_sink {
            tracing::warn!("camera: not offered: {e}");
        }
    }
    let pointer = hid::PointerSettings {
        mode: cfg.hid.pointer,
        area: hid::pointer::Area::from_percent(cfg.hid.pointer_area).ok_or_else(|| {
            anyhow::anyhow!(
                "hid.pointer_area must be [x, y, width, height] in percent: 0 to 100, at least 1 \
                 a side, x + width and y + height at most 100"
            )
        })?,
        bars: cfg.hid.pointer_bars,
        content: None,
    };
    cfg.hid
        .keep_awake
        .check()
        .map_err(|e| anyhow::anyhow!("hid.keep_awake: {e}"))?;
    // Keep-awake runs where the pointer is: here, or on the helper (this primary forwards the
    // settings). A helper takes its settings from the primary, never from its own file.
    let forward = !helper && plan.pointer.source == link::Source::Helper;
    let keep_awake = if helper {
        hid::keep_awake::Settings::default()
    } else {
        cfg.hid.keep_awake
    };
    let ctrl = control::Control::new(hid.clone(), cfg.control.clone())
        .with_pointer(pointer)
        .with_keep_awake(keep_awake, forward);
    if forward {
        if let Some(l) = &link {
            l.attach_keep_awake(ctrl.keep_awake());
        }
    }
    ctrl.start_keep_awake(!helper);
    if let Some(l) = &link {
        let (ctrl, mut rx) = (ctrl.clone(), l.status());
        tokio::spawn(async move {
            loop {
                ctrl.set_helper(rx.borrow_and_update().clone());
                if rx.changed().await.is_err() {
                    break;
                }
            }
        });
    }
    let media = if helper && media_dir.is_none() {
        media::Media::off(
            "not_configured",
            "virtual media is off on the USB helper: set [media] isodir in the helper's config \
             (docs/virtual-media.md)",
        )
    } else if media_remote && link.is_some() {
        if media_dir.is_some() {
            tracing::info!(
                "media: [media] isodir is not used here: the drive is the USB helper's (set \
                 [media] isodir there)"
            );
        }
        media::Media::off("helper_offline", link::media::HELPER_OFFLINE)
    } else {
        media::Media::at_start(
            &cfg.media,
            media_dir,
            local.as_ref().and_then(|h| h.usb_media()),
            gadget,
            media_remote,
        )
    };
    if helper {
        let h = link::helper::Helper::from_config(
            &cfg,
            ctrl.clone(),
            mic_player.take(),
            cam_sink.as_ref().ok().cloned(),
            media.clone(),
        )?;
        let h = link::helper::Helper {
            config_path: Some(config_path.clone()),
            ..h
        };
        let task = tokio::spawn(link::helper::run(h));
        if !cfg.server.listen_set {
            tracing::info!(
                "link: helper mode: no web server (set server.listen in the config file to run \
                 one)"
            );
            shutdown_signal().await;
            task.abort();
            hid.shutdown();
            return Ok(());
        }
    }
    let mic = match plan.microphone.source {
        link::Source::Local => match mic_player {
            Some(p) => mic::Mic::new(
                mic::Route::Local(p),
                link::Source::Local,
                &plan.microphone.why,
            ),
            None => mic::Mic::new(
                mic::Route::Off,
                link::Source::Local,
                "the USB gadget has no microphone function (see the log)",
            ),
        },
        link::Source::Helper => match &link {
            Some(l) => mic::Mic::new(
                mic::Route::Helper(l.clone()),
                link::Source::Helper,
                &plan.microphone.why,
            ),
            None => mic::Mic::new(
                mic::Route::Off,
                link::Source::Helper,
                "link.accept = false: no helper can connect",
            ),
        },
        _ => mic::Mic::new(mic::Route::Off, link::Source::Off, &plan.microphone.why),
    };
    let sizes: Vec<[u16; 2]> = cfg
        .camera
        .frames()
        .unwrap_or_default()
        .iter()
        .map(|f| [f.width, f.height])
        .collect();
    let cam = match plan.camera.source {
        link::Source::Local => match &cam_sink {
            Ok(s) => camera::Camera::new(
                camera::Route::Local(s.clone()),
                link::Source::Local,
                &plan.camera.why,
                sizes,
            ),
            Err(e) => camera::Camera::new(camera::Route::Off, link::Source::Local, e, sizes),
        },
        link::Source::Helper => match &link {
            Some(l) => {
                let c = camera::Camera::new(
                    camera::Route::Helper(l.clone()),
                    link::Source::Helper,
                    &plan.camera.why,
                    vec![],
                );
                c.set_link_kbps(cfg.camera.link_kbps);
                c
            }
            None => camera::Camera::new(
                camera::Route::Off,
                link::Source::Helper,
                "link.accept = false: no helper can connect",
                vec![],
            ),
        },
        _ => camera::Camera::new(
            camera::Route::Off,
            link::Source::Off,
            &plan.camera.why,
            vec![],
        ),
    };
    let mut state = web::AppState::start(&cfg, &ctrl, Some(mic))?;
    state.helper = helper;
    // The drive is the helper's: `/api/media` goes over the link.
    state.media_forward = link.as_ref().filter(|_| media_remote).map(|l| l.media());
    state.link = link;
    state.camera = Some(cam);
    state.media = Some(media);
    // Ports as the engine bound them (udp_port 0 picks one). STUN leaves from the engine's
    // own UDP socket through its raw seam; without an engine, a separate socket.
    let (udp, tcp) = match &state.webrtc {
        Some(w) => (w.udp_port(), w.tcp_port().unwrap_or(0)),
        None => (cfg.webrtc.udp_port, cfg.webrtc.tcp_port),
    };
    // A new link for every start of the NAT module (remote access switched on at run time).
    let w = state.webrtc.clone();
    let links: nat::control::LinkFn = Box::new(move || {
        w.as_ref()
            .and_then(|w| w.raw_udp())
            .map(nat::link_from_raw_udp)
    });
    // Runs when `[nat] enabled`; `[remote] enabled` turns it on with remote access (at start, or
    // later from the web UI).
    let nat = nat::NatControl::start(
        cfg.nat.clone(),
        false,
        udp,
        tcp,
        links,
        Some(state.public_addrs.clone()),
        None,
    )
    .await;
    state.nat = Some(nat.handle());
    state.nat_control = Some(nat.clone());
    web::run(&cfg, &config_path, ctrl, state, shutdown_signal()).await?;
    nat.shutdown().await;
    // Releases everything; the USB gadget backend also removes its gadget, even if a task
    // still holds the backend.
    hid.shutdown();
    drop(hid);
    Ok(())
}

/// Ctrl-C or SIGTERM (service stop).
async fn shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    match signal(SignalKind::terminate()) {
        Ok(mut term) => {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
        }
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

fn passwd(config_path: &std::path::Path, from_stdin: bool) -> anyhow::Result<()> {
    // Refuse before asking for a password that could not be stored.
    state::ensure_writable(config_path)?;
    let pw = if from_stdin {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        line.trim_end_matches(['\r', '\n']).to_owned()
    } else {
        let a = rpassword::prompt_password("New password: ")?;
        let b = rpassword::prompt_password("Repeat password: ")?;
        anyhow::ensure!(a == b, "passwords differ");
        a
    };
    auth::password::check_policy(&pw).map_err(anyhow::Error::msg)?;
    // Fail before hashing if the existing file is unreadable or invalid.
    Config::load(Some(config_path))?;
    let hash = auth::password::hash(&pw, &auth::password::params())?;
    state::store_password(config_path, &hash)?;
    println!(
        "password set in {}; restart unkvm for it to take effect",
        config_path.display()
    );
    Ok(())
}
