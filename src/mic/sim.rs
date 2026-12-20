// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Simulated time for the null sound card (tests): the USB host reads the microphone only as
//! fast as the stream comes in, however late the threads run.
//!
//! With the real clock a test's player thread descheduled for longer than the card's 20 ms
//! (or a sender running late by more than the 30 ms jitter buffer) counts an xrun (an
//! underrun), and the test fails under CPU load. Here the host's time is a [`SimClock`]: the
//! card plays only when the [`Host`] advances it, one 10 ms period at a time, and only after
//! the player has topped it up again. The host stays one packet behind the packets the player
//! took, so the jitter buffer holds one to two packets when it is read. An xrun or underrun is
//! then the player's fault (it did not refill the card, or lost samples), never the
//! scheduler's. (A burst more than 100 ms above the jitter buffer's target is still cut back
//! by the player; the host, reading by the packet count, would then find the buffer dry.)

use super::player::{CardClock, NullSink, Opener, PcmSink, Player};
use super::playout::RATE;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// One period of the null card (`NullSink::period`), as time.
const PERIOD: Duration = Duration::from_millis(10);
/// Frames per period.
const PERIOD_FRAMES: f64 = (RATE / 100) as f64;
/// Audio in one packet of the tests' streams.
const PACKET: Duration = Duration::from_millis(20);
/// A player that has not topped the card up this long after the host read a period is stuck:
/// the host reads on (as a real one would) and the card runs dry, so the test sees an xrun.
/// Far above any scheduling delay (the player looks every 2.5 to 10 ms).
const STUCK: Duration = Duration::from_secs(1);

#[derive(Default)]
struct State {
    /// The host's time.
    now: Duration,
    /// Frames in the card as the player last saw it; `None` after the host read a period
    /// (until the player looks again) and before the card opens.
    filled: Option<f64>,
}

/// The host's time, shared by the cards it opens and the host thread.
#[derive(Clone, Default)]
pub struct SimClock(Arc<Mutex<State>>);

impl SimClock {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// The host's time.
    pub fn now(&self) -> Duration {
        self.lock().now
    }
    /// The host reads one period.
    fn advance(&self) {
        let mut s = self.lock();
        s.now += PERIOD;
        s.filled = None;
    }
    /// The player has topped the card up after the last read (it holds more than one
    /// period: the player writes until it holds two).
    fn topped_up(&self) -> bool {
        self.lock().filled.is_some_and(|f| f > PERIOD_FRAMES)
    }
    /// A null card playing by this clock (a new one for each stream).
    pub fn card(&self) -> NullSink<Card> {
        self.lock().filled = None;
        NullSink::with_clock(
            0.0,
            Card {
                clock: self.clone(),
                start: None,
            },
        )
    }
    /// Opens a null card playing by this clock.
    pub fn opener(&self) -> Opener {
        let c = self.clone();
        Box::new(move || Ok(Box::new(c.card()) as Box<dyn PcmSink>))
    }
}

/// One card's view of the [`SimClock`].
pub struct Card {
    clock: SimClock,
    /// The host's time at the first write.
    start: Option<Duration>,
}

impl CardClock for Card {
    fn start(&mut self) {
        let now = self.clock.now();
        self.start.get_or_insert(now);
    }
    fn elapsed(&self) -> Option<f64> {
        self.start
            .map(|s| self.clock.now().saturating_sub(s).as_secs_f64())
    }
    fn filled(&mut self, frames: f64) {
        self.clock.lock().filled = Some(frames);
    }
}

/// A player into a null card on simulated time (latency target 50 ms, the default), and
/// its clock for [`Host::start`].
pub fn player() -> (Player, SimClock) {
    let clock = SimClock::default();
    let p = Player::start(clock.opener(), super::MicConfig::default().latency()).unwrap();
    (p, clock)
}

/// The host reading the microphone: a thread that advances the [`SimClock`] to one packet
/// behind the packets the player took. Dropping it stops the thread.
pub struct Host {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Host {
    /// `packets`: how many packets the player has taken (`PlayoutStatus::packets`).
    pub fn start(clock: SimClock, packets: impl Fn() -> u64 + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut read_at = Instant::now();
            while !s.load(Ordering::Acquire) {
                let due = PACKET * u32::try_from(packets().saturating_sub(1)).unwrap();
                let ready = clock.topped_up() || read_at.elapsed() >= STUCK;
                if clock.now() < due && ready {
                    clock.advance();
                    read_at = Instant::now();
                } else {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mic::player::{MicPacket, SinkError};

    /// The card plays only when the host reads, and runs dry like a real one when the host
    /// reads more than was written.
    #[test]
    fn the_card_plays_by_the_hosts_time() {
        let clock = SimClock::default();
        let mut card = clock.card();
        assert_eq!(card.queued().unwrap(), 0);
        card.write(&[0; 960]).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(card.queued().unwrap(), 960, "real time does not play it");
        assert!(clock.topped_up());
        clock.advance();
        assert!(!clock.topped_up());
        assert_eq!(card.queued().unwrap(), 480);
        assert!(!clock.topped_up(), "one period is not topped up");
        card.write(&[0; 480]).unwrap();
        assert!(clock.topped_up());
        for _ in 0..3 {
            clock.advance();
        }
        assert!(matches!(card.queued(), Err(SinkError::Xrun)));
        assert_eq!(card.xruns, 1);
    }

    /// However late the packets come (pauses longer than the jitter buffer, then a burst),
    /// the player on simulated time plays them all without an underrun or xrun.
    #[test]
    fn late_packets_do_not_starve_a_simulated_host() {
        let (pl, clock) = player();
        let pl = Arc::new(pl);
        let host = {
            let pl = pl.clone();
            Host::start(clock.clone(), move || pl.status().packets)
        };
        let mut enc = crate::audio::opus::Encoder::new(1, 32, 5).unwrap();
        let mut buf = vec![0u8; 1500];
        for i in 0..60u32 {
            let pcm: Vec<i16> = (0..960u32)
                .map(|k| {
                    let t = f64::from(i * 960 + k) / 48_000.0;
                    (3277.0 * (2.0 * std::f64::consts::PI * 440.0 * t).sin()) as i16
                })
                .collect();
            let n = enc.encode(&pcm, &mut buf).unwrap();
            // Bursts of three, 120 ms apart (a real card would run dry after 50 ms).
            if i % 3 == 0 {
                std::thread::sleep(Duration::from_millis(120));
            }
            pl.push(MicPacket {
                seq: i as u16,
                ts: i * 960,
                data: buf[..n].to_vec(),
            });
        }
        let t = Instant::now();
        while clock.now() < PACKET * 59 {
            assert!(t.elapsed() < Duration::from_secs(10), "the host is stuck");
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(host);
        let s = pl.status();
        assert_eq!(s.packets, 60);
        assert_eq!(
            (s.late, s.concealed, s.underruns, s.xruns),
            (0, 0, 0, 0),
            "{s:?}"
        );
    }

    /// A player that stops topping the card up is not waited for: the card runs dry and the
    /// xrun is counted.
    #[test]
    fn a_stuck_player_is_an_xrun() {
        let clock = SimClock::default();
        let mut card = clock.card();
        card.write(&[0; 960]).unwrap();
        let host = Host::start(clock.clone(), || 10);
        let t = Instant::now();
        while clock.now() < PERIOD * 3 {
            assert!(t.elapsed() < STUCK * 4, "the host waits for ever");
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(host);
        assert!(matches!(card.queued(), Err(SinkError::Xrun)));
    }
}
