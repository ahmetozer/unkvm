// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2018-2024 Maxim Devaev <mdevaev@gmail.com>
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Parts derived from PiKVM kvmd (https://github.com/pikvm/kvmd),
// Copyright (C) 2018-2024 Maxim Devaev <mdevaev@gmail.com>, GPL-3.0-or-later
// (the serial request/response exchange; kvmd plugins/hid/serial.py). See THIRD-PARTY-NOTICES.

//! Byte transport under the MCU protocol: send one 8-byte request, return the response bytes.
//! Serial is the first implementation; an SPI one implements the same traits.

use std::io;

/// An open link to the MCU.
pub trait Transport: Send {
    /// Send one 8-byte request and return the response: 8 bytes (new protocol), 4 bytes
    /// (legacy firmware) or an empty vector when nothing (complete) arrived in time.
    /// `Err` means the link itself is broken; the caller reconnects.
    fn send(&mut self, req: &[u8; 8]) -> io::Result<Vec<u8>>;
}

/// Something that can be (re)connected.
pub trait Phy: Send + 'static {
    /// Does the device exist right now?
    fn has_device(&self) -> bool;
    fn connect(&self) -> io::Result<Box<dyn Transport>>;
    fn describe(&self) -> String;
}

pub struct SerialPhy {
    pub path: String,
    pub speed: u32,
    pub read_timeout: std::time::Duration,
}

impl Phy for SerialPhy {
    fn has_device(&self) -> bool {
        std::path::Path::new(&self.path).exists()
    }
    fn connect(&self) -> io::Result<Box<dyn Transport>> {
        let port = serialport::new(&self.path, self.speed)
            .timeout(self.read_timeout)
            .open()
            .map_err(io::Error::other)?;
        Ok(Box::new(SerialTransport { port }))
    }
    fn describe(&self) -> String {
        format!("Serial(path={})", self.path)
    }
}

struct SerialTransport {
    port: Box<dyn serialport::SerialPort>,
}

impl SerialTransport {
    /// Read exactly `n` bytes unless the timeout hits first; returns what arrived.
    fn read_n(&mut self, n: usize) -> io::Result<Vec<u8>> {
        let mut buf = vec![0u8; n];
        let mut got = 0;
        while got < n {
            match io::Read::read(&mut self.port, &mut buf[got..]) {
                Ok(0) => break,
                Ok(k) => got += k,
                Err(e) if e.kind() == io::ErrorKind::TimedOut => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        buf.truncate(got);
        Ok(buf)
    }
}

impl Transport for SerialTransport {
    fn send(&mut self, req: &[u8; 8]) -> io::Result<Vec<u8>> {
        // Drop stale bytes from earlier timed-out exchanges.
        self.port
            .clear(serialport::ClearBuffer::Input)
            .map_err(io::Error::other)?;
        io::Write::write_all(&mut self.port, req)?;
        io::Write::flush(&mut self.port)?;
        let mut data = self.read_n(4)?;
        if data.len() != 4 {
            return Ok(Vec::new());
        }
        if data[0] == super::proto::RESPONSE_MAGIC {
            data.extend(self.read_n(4)?);
            if data.len() != 8 {
                return Ok(Vec::new());
            }
        }
        Ok(data)
    }
}
