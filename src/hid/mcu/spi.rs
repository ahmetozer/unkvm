// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2018-2024 Maxim Devaev <mdevaev@gmail.com>
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Parts derived from PiKVM kvmd (https://github.com/pikvm/kvmd),
// Copyright (C) 2018-2024 Maxim Devaev <mdevaev@gmail.com>, GPL-3.0-or-later
// (the SPI link and its config defaults; kvmd plugins/hid/spi.py). See THIRD-PARTY-NOTICES.

//! SPI link to the MCU HID (Pico HID, Arduino SPI firmware), a port of kvmd's
//! `kvmd/plugins/hid/spi.py`. The 8-byte frames are the ones in [`super::proto`]; this
//! module only moves them: drain stale bytes, clock the request out, then clock zeros in
//! until the response shows up.

use super::transport::{Phy, Transport};
use serde::{Deserialize, Serialize};
use std::io;
use std::time::{Duration, Instant};

/// `[hid.spi]` config. Key names and defaults follow kvmd's SPI plugin, so values can be
/// copied across from a PiKVM `override.yaml`. (Reset and power-detect lines are in `[hid]`.)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SpiConfig {
    /// `/dev/spidev<bus>.<chip>`.
    pub bus: u32,
    pub chip: u32,
    /// Use the SPI controller's own chip select line (otherwise it is disabled).
    pub hw_cs: bool,
    /// GPIO line used as a software chip select; negative (or 0, as in kvmd) = none.
    pub sw_cs_pin: i32,
    /// Raise chip select around every single byte (Pico firmware) instead of every transfer.
    pub sw_cs_per_byte: bool,
    /// Clock, Hz.
    pub max_freq: u32,
    /// Delay after each transfer, microseconds.
    pub block_usec: u32,
    /// Give up waiting for the stale-data drain or for a response after this many seconds.
    pub read_timeout: f64,
}

impl Default for SpiConfig {
    fn default() -> Self {
        Self {
            bus: 0,
            chip: 0,
            hw_cs: false,
            sw_cs_pin: -1,
            sw_cs_per_byte: false,
            max_freq: 100_000,
            block_usec: 1,
            read_timeout: 0.5,
        }
    }
}

impl SpiConfig {
    pub fn device_path(&self) -> String {
        format!("/dev/spidev{}.{}", self.bus, self.chip)
    }
}

/// One full-duplex transfer: clocks `tx` out and returns as many bytes as were clocked in.
pub trait SpiBus: Send {
    fn xfer(&mut self, tx: &[u8]) -> io::Result<Vec<u8>>;
}

/// A chip select line. `set(true)` asserts it (drives it low).
pub trait ChipSelect: Send {
    fn set(&mut self, asserted: bool) -> io::Result<()>;
}

pub struct SpiTransport {
    bus: Box<dyn SpiBus>,
    cs: Option<Box<dyn ChipSelect>>,
    per_byte: bool,
    read_timeout: Duration,
}

impl SpiTransport {
    pub fn new(
        bus: Box<dyn SpiBus>,
        cs: Option<Box<dyn ChipSelect>>,
        per_byte: bool,
        read_timeout: Duration,
    ) -> Self {
        Self {
            bus,
            cs,
            per_byte,
            read_timeout,
        }
    }

    /// One transfer with the chip select asserted around it (released even on error).
    fn xfer_cs(&mut self, tx: &[u8]) -> io::Result<Vec<u8>> {
        if let Some(cs) = &mut self.cs {
            cs.set(true)?;
        }
        let r = self.bus.xfer(tx);
        if let Some(cs) = &mut self.cs {
            cs.set(false)?;
        }
        r
    }

    fn xfer(&mut self, tx: &[u8]) -> io::Result<Vec<u8>> {
        if !self.per_byte {
            return self.xfer_cs(tx);
        }
        let mut rx = Vec::with_capacity(tx.len());
        for b in tx {
            rx.extend(self.xfer_cs(&[*b])?);
        }
        Ok(rx)
    }
}

impl Transport for SpiTransport {
    fn send(&mut self, req: &[u8; 8]) -> io::Result<Vec<u8>> {
        // Drain: clock zeros until the device answers with nothing but zeros.
        let dummy = [0u8; 10];
        let deadline = Instant::now() + self.read_timeout;
        loop {
            if self.xfer(&dummy)? == dummy {
                break;
            }
            if Instant::now() >= deadline {
                tracing::error!("hid: SPI timeout reached while draining garbage");
                return Ok(Vec::new());
            }
        }

        self.xfer(req)?;

        // Poll: skip leading zeros, then collect 8 bytes.
        let mut resp: Vec<u8> = Vec::with_capacity(8);
        let deadline = Instant::now() + self.read_timeout;
        while Instant::now() < deadline {
            let zeros = vec![0u8; 9 - resp.len()];
            for byte in self.xfer(&zeros)? {
                if resp.is_empty() && byte == 0 {
                    continue;
                }
                resp.push(byte);
                if resp.len() == 8 {
                    return Ok(resp);
                }
            }
        }
        tracing::error!("hid: SPI timeout reached while waiting for the response");
        Ok(Vec::new())
    }
}

// ---------------------------------------------------------------------------------------
// Real hardware: spidev + gpiocdev

pub struct SpiPhy {
    pub cfg: SpiConfig,
    pub gpio_device: String,
}

struct SpidevBus {
    dev: spidev::Spidev,
    speed: u32,
    delay_usec: u16,
}

impl SpiBus for SpidevBus {
    fn xfer(&mut self, tx: &[u8]) -> io::Result<Vec<u8>> {
        let mut rx = vec![0u8; tx.len()];
        let mut t = spidev::SpidevTransfer::read_write(tx, &mut rx);
        t.speed_hz = self.speed;
        t.delay_usecs = self.delay_usec;
        self.dev.transfer(&mut t)?;
        Ok(rx)
    }
}

struct GpioCs {
    req: gpiocdev::Request,
    pin: u32,
}

impl ChipSelect for GpioCs {
    fn set(&mut self, asserted: bool) -> io::Result<()> {
        use gpiocdev::line::Value;
        // Active low: asserted = low = Inactive in raw terms (line is not configured active-low).
        let v = if asserted {
            Value::Inactive
        } else {
            Value::Active
        };
        self.req.set_value(self.pin, v).map_err(io::Error::other)
    }
}

impl Phy for SpiPhy {
    fn has_device(&self) -> bool {
        std::path::Path::new(&self.cfg.device_path()).exists()
    }

    fn connect(&self) -> io::Result<Box<dyn Transport>> {
        use spidev::{SpiModeFlags, SpidevOptions};
        let c = &self.cfg;
        let cs: Option<Box<dyn ChipSelect>> = if c.sw_cs_pin > 0 {
            let pin = c.sw_cs_pin as u32;
            let req = gpiocdev::Request::builder()
                .on_chip(&self.gpio_device)
                .with_consumer("unkvm::hid")
                .with_line(pin)
                .as_output(gpiocdev::line::Value::Active)
                .request()
                .map_err(io::Error::other)?;
            Some(Box::new(GpioCs { req, pin }))
        } else {
            None
        };
        let mut dev = spidev::Spidev::open(c.device_path())?;
        let mut mode = SpiModeFlags::SPI_MODE_0;
        if !c.hw_cs {
            mode |= SpiModeFlags::SPI_NO_CS;
        }
        dev.configure(
            &SpidevOptions::new()
                .mode(mode)
                .max_speed_hz(c.max_freq)
                .build(),
        )?;
        let bus = SpidevBus {
            dev,
            speed: c.max_freq,
            delay_usec: c.block_usec.min(u16::MAX as u32) as u16,
        };
        Ok(Box::new(SpiTransport::new(
            Box::new(bus),
            cs,
            c.sw_cs_per_byte,
            Duration::try_from_secs_f64(c.read_timeout.max(0.01))
                .unwrap_or(Duration::from_millis(500)),
        )))
    }

    fn describe(&self) -> String {
        format!("SPI(bus={}, chip={})", self.cfg.bus, self.cfg.chip)
    }
}

// ---------------------------------------------------------------------------------------
// `unkvm doctor`

/// Human-readable lines about the SPI device for `unkvm doctor`.
pub fn doctor(cfg: &SpiConfig) -> Vec<String> {
    let path = cfg.device_path();
    if std::path::Path::new(&path).exists() {
        vec![format!("ok: {path} exists")]
    } else {
        vec![
            format!("missing: {path} does not exist"),
            "  enable SPI by adding this line to /boot/config.txt (or /boot/firmware/config.txt) and rebooting:".into(),
            "    dtoverlay=spi0-1cs".into(),
        ]
    }
}

#[cfg(test)]
mod tests;
