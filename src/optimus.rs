//! Amlogic Optimus USB burning protocol (1b8e:c003), used by the GXBB / GXL / GXM / AXG
//! generation (S905, S905X, S905W, S905L, S912, A113) in the BootROM and in U-Boot.
//!
//! The BootROM (stage IPL) only takes vendor control requests: write memory, read memory and
//! run at an address. The host loads the image's DDR init blob (BL2) and U-Boot into the box.
//! U-Boot re-enumerates with the same USB ID (stage TPL) and writes the partitions:
//!
//!   tplcmd  download <store|mem> <part> <normal|sparse> 0x<size>   -> "success"
//!   loop:   REQ_WRITE_MEDIA {retry, len, seq, addsum, 0xef, 0x200}
//!           + up to 64 KiB of bulk data                           -> "OK!!" ("Continue:32" while busy)
//!   bulkcmd download get_status                                   -> "success"
//!   bulkcmd verify sha1sum <hex>                                  -> "success" ("Continue:34" while busy)
//!
//! The load sequence follows pyamlboot's optimus.py (github.com/superna9999/pyamlboot,
//! GPL-2.0 OR MIT, tested there on GXL and AXG) and Khadas' aml-flash-tool.

use crate::adnl::addsum;
use crate::image::ItemReader;
use anyhow::{Context, Result, anyhow, bail};
use rusb::{DeviceHandle, Direction, GlobalContext, TransferType};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub const VID: u16 = 0x1B8E;
pub const PID: u16 = 0xC003;

const REQ_WRITE_MEM: u8 = 0x01;
const REQ_READ_MEM: u8 = 0x02;
const REQ_RUN_IN_ADDR: u8 = 0x05;
const REQ_WR_LARGE_MEM: u8 = 0x11;
const REQ_RD_LARGE_MEM: u8 = 0x12;
const REQ_IDENTIFY_HOST: u8 = 0x20;
const REQ_TPL_CMD: u8 = 0x30;
const REQ_TPL_STAT: u8 = 0x31;
const REQ_WRITE_MEDIA: u8 = 0x32;
const REQ_BULKCMD: u8 = 0x34;

/// Vendor request to the device, host to device / device to host.
const CTRL_OUT: u8 = 0x40;
const CTRL_IN: u8 = 0xC0;

const FLAG_KEEP_POWER_ON: u32 = 0x10;
const CHECKSUM_ADDSUM: u16 = 0x00EF;
const MEDIA_ACK_LEN: u16 = 0x200;
const MEDIA_RETRIES: u32 = 3;
/// Bytes per REQ_WRITE_MEDIA transfer.
pub const MEDIA_BLOCK: usize = 0x10000;
/// Bytes per REQ_WR_LARGE_MEM transfer while loading BL2 / U-Boot.
const LOAD_BLOCK: usize = 0x1000;
/// Parameter block magic written by the host, and the one BL2 writes back when it accepted it.
const PARA_MAGIC_HOST: u32 = 0x3412_CDAB;
const PARA_MAGIC_BL2: u32 = 0x7856_EFAB;
const SECURE_BOOT_BIT: u32 = 0x10;

const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// U-Boot's burning mode answers identify at once, and leaves it after about a second without a
/// host request; a short timeout keeps the wait loops fast enough to catch that window.
pub const QUICK_TIMEOUT: Duration = Duration::from_millis(300);
const DATA_TIMEOUT: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_secs(5);
const READ_LEN: usize = 512;
const MAX_CMD: usize = 127;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// BootROM.
    Rom,
    /// BL2 (DDR init) answering USB.
    Spl,
    /// U-Boot in burning mode.
    Tpl,
    Unknown,
}

impl Stage {
    pub fn name(self) -> &'static str {
        match self {
            Stage::Rom => "BootROM",
            Stage::Spl => "BL2",
            Stage::Tpl => "U-Boot",
            Stage::Unknown => "unknown",
        }
    }
}

/// Reply to REQ_IDENTIFY_HOST: `major, minor, stage_major, stage_minor[, need_password, password_ok]`.
#[derive(Debug, Clone)]
pub struct SocId {
    pub raw: Vec<u8>,
}

impl SocId {
    pub fn parse(raw: Vec<u8>) -> Result<Self> {
        if raw.len() < 4 {
            bail!("identify reply too short: {raw:02x?}");
        }
        Ok(Self { raw })
    }
    pub fn stage(&self) -> Stage {
        match self.raw[3] {
            0 => Stage::Rom,
            8 => Stage::Spl,
            16 => Stage::Tpl,
            _ => Stage::Unknown,
        }
    }
    pub fn stage_major(&self) -> u8 {
        self.raw[2]
    }
    /// ROM versions from 0.9 on cut the box's power on `run` unless told to keep it.
    pub fn keep_power(&self) -> bool {
        (self.raw[0], self.raw[1], self.raw[2], self.raw[3]) >= (0, 9, 0, 0)
    }
    /// The ROM refuses USB burning until a password is sent.
    pub fn locked(&self) -> bool {
        self.stage() == Stage::Rom && self.raw[0] != 0 && self.raw.len() > 5 && self.raw[4] != 0 && self.raw[5] == 0
    }
    pub fn describe(&self) -> String {
        let dotted: Vec<String> = self.raw.iter().map(u8::to_string).collect();
        format!("Optimus {}.{} · stage {} [{}]", self.raw[0], self.raw[1], self.stage().name(), dotted.join("-"))
    }
}

/// The image's `conf/platform` item: load addresses for BL2 and U-Boot.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Platform {
    pub platform: u32,
    pub ddr_load: u32,
    pub ddr_run: u32,
    pub ddr_size: u32,
    pub uboot_load: u32,
    pub uboot_run: u32,
    pub bl2_para_addr: u32,
    pub encrypt_reg: u32,
    pub control0: (u32, u32),
    pub control1: (u32, u32),
}

/// The only platform family whose BL2 hand-off this module implements (GXBB / GXL / GXM / AXG).
pub const PLATFORM_GX: u32 = 0x0811;

fn parse_int(s: &str) -> Result<u32> {
    let s = s.trim();
    let v = match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(h) => u32::from_str_radix(h, 16),
        None => s.parse(),
    };
    v.map_err(|e| anyhow!("bad number {s:?}: {e}"))
}

impl Platform {
    pub fn parse(text: &str) -> Result<Self> {
        let mut p = Platform::default();
        let (mut have_platform, mut have_load, mut have_run, mut have_c0, mut have_c1) = (false, false, false, false, false);
        let (mut uboot_load, mut uboot_run) = (None, None);
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let Some(sep) = line.find([':', '=']) else { continue };
            let (key, val) = (&line[..sep], &line[sep + 1..]);
            let control = |v: &str| -> Result<(u32, u32)> {
                let (r, x) = v.split_once(':').ok_or_else(|| anyhow!("bad control entry {line:?}"))?;
                Ok((parse_int(r)?, parse_int(x)?))
            };
            match key {
                "Platform" => (p.platform, have_platform) = (parse_int(val)?, true),
                "DDRLoad" => (p.ddr_load, have_load) = (parse_int(val)?, true),
                "DDRRun" => (p.ddr_run, have_run) = (parse_int(val)?, true),
                "DDRSize" => p.ddr_size = parse_int(val)?,
                "UbootLoad" => uboot_load = Some(parse_int(val)?),
                "UbootRun" => uboot_run = Some(parse_int(val)?),
                "bl2ParaAddr" => p.bl2_para_addr = parse_int(val)?,
                "Encrypt_reg" => p.encrypt_reg = parse_int(val)?,
                "Control0" => (p.control0, have_c0) = (control(val)?, true),
                "Control1" => (p.control1, have_c1) = (control(val)?, true),
                _ => {}
            }
        }
        for (ok, name) in [(have_platform, "Platform"), (have_load, "DDRLoad"), (have_run, "DDRRun"), (have_c0, "Control0"), (have_c1, "Control1")] {
            if !ok {
                bail!("platform config has no {name} entry");
            }
        }
        p.uboot_load = uboot_load.unwrap_or(p.ddr_load);
        p.uboot_run = uboot_run.unwrap_or(p.ddr_run);
        Ok(p)
    }
}

fn reply_text(r: &[u8]) -> String {
    let n = r.iter().position(|&c| c == 0).unwrap_or(r.len());
    String::from_utf8_lossy(&r[..n]).trim().to_string()
}

fn is_timeout(e: &anyhow::Error) -> bool {
    e.downcast_ref::<rusb::Error>() == Some(&rusb::Error::Timeout)
}

fn le_words(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// Is a box in Optimus burning mode on the bus right now?
pub fn device_present() -> bool {
    rusb::devices()
        .map(|list| list.iter().any(|d| d.device_descriptor().is_ok_and(|dd| dd.vendor_id() == VID && dd.product_id() == PID)))
        .unwrap_or(false)
}

pub struct Optimus {
    h: DeviceHandle<GlobalContext>,
    ep_out: u8,
    ep_in: u8,
    iface: u8,
    /// The interface is claimed on the first bulk transfer, so identify can go out first:
    /// U-Boot's burning mode answers only if asked within moments of appearing.
    claimed: std::cell::Cell<bool>,
    /// How the USB configuration was found and set, for diagnostics.
    pub config_note: String,
}

impl Optimus {
    pub fn open() -> Result<Self> {
        let dev = rusb::devices()
            .context("listing USB devices")?
            .iter()
            .find(|d| d.device_descriptor().is_ok_and(|dd| dd.vendor_id() == VID && dd.product_id() == PID))
            .ok_or_else(|| anyhow!("no Amlogic device in Optimus burning mode (1b8e:c003) found"))?;
        let h = dev.open().context("opening the USB device")?;
        // macOS can leave a vendor-class device unconfigured; the ROM then answers nothing.
        let config_note = match h.active_configuration() {
            Ok(c) if c != 0 => format!("configuration {c} (set by macOS)"),
            found => {
                let value = dev.config_descriptor(0).map(|c| c.number()).unwrap_or(1);
                h.set_active_configuration(value).context("selecting the USB configuration")?;
                format!("configuration {} -> {value} (set by this app)", found.map(|c| c.to_string()).unwrap_or_else(|e| e.to_string()))
            }
        };
        let cfg = h.device().active_config_descriptor().or_else(|_| h.device().config_descriptor(0)).context("reading USB configuration")?;
        for iface in cfg.interfaces() {
            for alt in iface.descriptors() {
                let mut ep_out = None;
                let mut ep_in = None;
                for ep in alt.endpoint_descriptors() {
                    if ep.transfer_type() != TransferType::Bulk {
                        continue;
                    }
                    match ep.direction() {
                        Direction::Out if ep_out.is_none() => ep_out = Some(ep.address()),
                        Direction::In if ep_in.is_none() => ep_in = Some(ep.address()),
                        _ => {}
                    }
                }
                if let (Some(o), Some(i)) = (ep_out, ep_in) {
                    let n = alt.interface_number();
                    return Ok(Self { h, ep_out: o, ep_in: i, iface: n, claimed: std::cell::Cell::new(false), config_note });
                }
            }
        }
        bail!("device has no bulk IN/OUT endpoint pair")
    }

    /// Wait until a box answers on 1b8e:c003 and its stage satisfies `want`.
    /// The box drops off the bus while it changes stage, so this keeps reopening it.
    pub fn wait_for(timeout: Duration, cancel: Option<&AtomicBool>, want: impl Fn(Stage) -> bool, mut tick: impl FnMut(Duration)) -> Result<(Self, SocId)> {
        let start = Instant::now();
        let mut last = None;
        let mut last_err = None;
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
                bail!("cancelled");
            }
            if device_present() {
                match Self::open().and_then(|dev| dev.identify_within(QUICK_TIMEOUT).map(|id| (dev, id))) {
                    Ok((dev, id)) if want(id.stage()) => return Ok((dev, id)),
                    Ok((_, id)) => last = Some(id.stage()),
                    Err(e) => last_err = Some(format!("{e:#}")),
                }
            }
            if start.elapsed() > timeout {
                return Err(match (last, last_err) {
                    (Some(s), _) => anyhow!("the box stayed in stage {} for {}s", s.name(), timeout.as_secs()),
                    (None, Some(e)) => anyhow!("the box is on USB (1b8e:c003) but did not answer within {}s: {e}", timeout.as_secs()),
                    (None, None) => anyhow!("the box did not come back on USB within {}s", timeout.as_secs()),
                });
            }
            tick(start.elapsed());
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn ctrl_out(&self, req: u8, value: u16, index: u16, data: &[u8]) -> Result<()> {
        let n = self.h.write_control(CTRL_OUT, req, value, index, data, IO_TIMEOUT).with_context(|| format!("USB control request {req:#04x}"))?;
        if n != data.len() {
            bail!("USB control request {req:#04x} sent {n} of {} bytes", data.len());
        }
        Ok(())
    }

    fn ctrl_in(&self, req: u8, value: u16, index: u16, len: usize) -> Result<Vec<u8>> {
        self.ctrl_in_within(req, value, index, len, IO_TIMEOUT)
    }

    fn ctrl_in_within(&self, req: u8, value: u16, index: u16, len: usize, timeout: Duration) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; len];
        let n = self.h.read_control(CTRL_IN, req, value, index, &mut buf, timeout).with_context(|| format!("USB control request {req:#04x}"))?;
        buf.truncate(n);
        Ok(buf)
    }

    fn claim(&self) -> Result<()> {
        if !self.claimed.get() {
            self.h.claim_interface(self.iface).context("claiming USB interface (is another flasher running?)")?;
            self.claimed.set(true);
        }
        Ok(())
    }

    fn write_bulk(&self, data: &[u8], timeout: Duration) -> Result<()> {
        self.claim()?;
        let mut off = 0;
        while off < data.len() {
            let n = self.h.write_bulk(self.ep_out, &data[off..], timeout).context("USB write")?;
            if n == 0 {
                bail!("USB write stalled");
            }
            off += n;
        }
        Ok(())
    }

    fn read_bulk(&self, len: usize, timeout: Duration) -> Result<Vec<u8>> {
        self.claim()?;
        let mut buf = vec![0u8; len];
        let n = self.h.read_bulk(self.ep_in, &mut buf, timeout).context("USB read")?;
        buf.truncate(n);
        Ok(buf)
    }

    /// One line about the USB state, logged when the box does not answer.
    pub fn diagnose(&self) -> String {
        let mut buf = [0u8; 18];
        // Standard GET_DESCRIPTOR(device): answered by any USB stack that is still running.
        let std = match self.h.read_control(0x80, 0x06, 0x0100, 0, &mut buf, QUICK_TIMEOUT) {
            Ok(n) => format!("answered ({n} bytes)"),
            Err(e) => e.to_string(),
        };
        let speed = format!("{:?}", self.h.device().speed());
        format!("{}; standard descriptor request: {std}; endpoints out {:#04x} in {:#04x}; speed {speed}", self.config_note, self.ep_out, self.ep_in)
    }

    pub fn identify(&self) -> Result<SocId> {
        self.identify_within(IO_TIMEOUT)
    }

    pub fn identify_within(&self, timeout: Duration) -> Result<SocId> {
        SocId::parse(self.ctrl_in_within(REQ_IDENTIFY_HOST, 0, 0, 8, timeout).context("identify request")?)
    }

    /// Write up to 64 bytes at `addr` (ROM stage).
    pub fn write_simple(&self, addr: u32, data: &[u8]) -> Result<()> {
        if data.len() > 64 {
            bail!("simple memory write is limited to 64 bytes");
        }
        self.ctrl_out(REQ_WRITE_MEM, (addr >> 16) as u16, addr as u16, data)
    }

    /// Read up to 64 bytes at `addr` (ROM stage).
    pub fn read_simple(&self, addr: u32, len: usize) -> Result<Vec<u8>> {
        if len > 64 {
            bail!("simple memory read is limited to 64 bytes");
        }
        self.ctrl_in(REQ_READ_MEM, (addr >> 16) as u16, addr as u16, len)
    }

    /// Write `data` at `addr` as one block (ROM / BL2 stage).
    fn write_large_block(&self, addr: u32, data: &[u8]) -> Result<()> {
        self.ctrl_out(REQ_WR_LARGE_MEM, data.len() as u16, 1, &le_words(&[addr, data.len() as u32, 0, 0]))?;
        self.write_bulk(data, IO_TIMEOUT)
    }

    /// Read `len` bytes at `addr` as one block (ROM / BL2 stage).
    fn read_large_block(&self, addr: u32, len: usize) -> Result<Vec<u8>> {
        self.ctrl_out(REQ_RD_LARGE_MEM, len as u16, 1, &le_words(&[addr, len as u32, 0, 0]))?;
        let r = self.read_bulk(len, IO_TIMEOUT)?;
        if r.len() < 4 {
            bail!("memory read at {addr:#x} returned {} bytes", r.len());
        }
        Ok(r)
    }

    /// Copy `data` to the box's memory at `addr` in 4 KiB blocks.
    fn load(&self, addr: u32, data: &[u8]) -> Result<()> {
        for (i, chunk) in data.chunks(LOAD_BLOCK).enumerate() {
            self.write_large_block(addr + (i * LOAD_BLOCK) as u32, chunk)?;
        }
        Ok(())
    }

    fn run(&self, addr: u32, keep_power: bool) -> Result<()> {
        let arg = if keep_power { addr | FLAG_KEEP_POWER_ON } else { addr };
        self.ctrl_out(REQ_RUN_IN_ADDR, (addr >> 16) as u16, addr as u16, &arg.to_le_bytes())
    }

    fn run_at(&self, addr: u32) -> Result<()> {
        let id = self.identify()?;
        self.run(addr, id.keep_power())
    }

    fn command_bytes(cmd: &str) -> Result<Vec<u8>> {
        if cmd.len() > MAX_CMD {
            bail!("command longer than {MAX_CMD} characters: {cmd:?}");
        }
        let mut v = cmd.as_bytes().to_vec();
        v.push(0);
        Ok(v)
    }

    /// Run a U-Boot command through the TPL control channel and return its status text.
    pub fn tpl_cmd(&self, cmd: &str) -> Result<String> {
        self.ctrl_out(REQ_TPL_CMD, 0, 1, &Self::command_bytes(cmd)?)?;
        Ok(reply_text(&self.ctrl_in(REQ_TPL_STAT, 0, 0, 0x40)?))
    }

    /// Run a U-Boot command and return its final status text ("success" on success).
    /// While the box is busy it answers "Continue:34"; `tick` is called meanwhile.
    pub fn bulk_cmd(&self, cmd: &str, timeout: Duration, mut tick: impl FnMut(Duration)) -> Result<String> {
        self.ctrl_out(REQ_BULKCMD, 0, 2, &Self::command_bytes(cmd)?)?;
        let start = Instant::now();
        loop {
            match self.read_bulk(READ_LEN, POLL.min(timeout)) {
                Ok(r) => {
                    let text = reply_text(&r);
                    if !text.starts_with("Continue:34") {
                        return Ok(text);
                    }
                    tick(start.elapsed());
                    std::thread::sleep(Duration::from_secs(1));
                }
                Err(e) if is_timeout(&e) => tick(start.elapsed()),
                Err(e) => return Err(e.context(format!("waiting for the reply to {:?}", cmd.trim()))),
            }
            if start.elapsed() > timeout {
                bail!("box did not finish {:?} within {}s", cmd.trim(), timeout.as_secs());
            }
        }
    }

    /// `bulk_cmd` that requires "success".
    pub fn bulk_ok(&self, cmd: &str, timeout: Duration, tick: impl FnMut(Duration)) -> Result<()> {
        let r = self.bulk_cmd(cmd, timeout, tick)?;
        if r != "success" {
            bail!("box rejected {:?}: {}", cmd.trim(), if r.is_empty() { "(empty reply)" } else { &r });
        }
        Ok(())
    }

    fn write_media(&self, data: &[u8], seq: u32) -> Result<()> {
        let sum = addsum(data);
        let mut last = String::new();
        for retry in 0..=MEDIA_RETRIES {
            let mut ctl = le_words(&[retry, data.len() as u32, seq, sum]);
            ctl.extend_from_slice(&CHECKSUM_ADDSUM.to_le_bytes());
            ctl.extend_from_slice(&MEDIA_ACK_LEN.to_le_bytes());
            ctl.resize(0x20, 0);
            self.ctrl_out(REQ_WRITE_MEDIA, 1, 0xFFFF, &ctl)?;
            self.write_bulk(data, DATA_TIMEOUT)?;
            let start = Instant::now();
            loop {
                match self.read_bulk(MEDIA_ACK_LEN as usize, POLL) {
                    Ok(r) if r.starts_with(b"Continue:32") => std::thread::sleep(Duration::from_millis(200)),
                    Ok(r) if r.starts_with(b"OK!!") => return Ok(()),
                    Ok(r) => {
                        last = reply_text(&r);
                        break;
                    }
                    Err(e) if is_timeout(&e) => {}
                    Err(e) => return Err(e),
                }
                if start.elapsed() > DATA_TIMEOUT {
                    bail!("box did not acknowledge block {seq} within {}s", DATA_TIMEOUT.as_secs());
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        bail!("box rejected block {seq} {} times: {last}", MEDIA_RETRIES + 1)
    }

    /// Send `size` bytes from `reader` to `<media> <part>` (media: `store` or `mem`).
    pub fn download(&self, media: &str, part: &str, kind: &str, reader: &mut ItemReader, size: u64, mut progress: impl FnMut(u64, u64)) -> Result<()> {
        let status = self.tpl_cmd(&format!("download {media} {part} {kind} 0x{size:X}"))?;
        if status != "success" {
            bail!("box refused to start writing {part}: {}", if status.is_empty() { "(empty reply)" } else { &status });
        }
        let mut buf = vec![0u8; MEDIA_BLOCK];
        let mut off = 0u64;
        let mut seq = 0u32;
        while off < size {
            let n = (size - off).min(MEDIA_BLOCK as u64) as usize;
            reader.read_at(off, &mut buf[..n])?;
            self.write_media(&buf[..n], seq).with_context(|| format!("writing {part} at offset {off:#x}"))?;
            off += n as u64;
            seq += 1;
            progress(off, size);
        }
        self.bulk_ok("download get_status", DATA_TIMEOUT, |_| {}).with_context(|| format!("finishing {part}"))
    }
}

impl Drop for Optimus {
    fn drop(&mut self) {
        if self.claimed.get() {
            let _ = self.h.release_interface(self.iface);
        }
    }
}

/// Read the secure-boot bit in the ROM stage. `None` when the image names no register.
pub fn read_secure(dev: &Optimus, plat: &Platform) -> Result<Option<bool>> {
    if plat.encrypt_reg == 0 || plat.encrypt_reg == u32::MAX {
        return Ok(None);
    }
    let r = dev.read_simple(plat.encrypt_reg, 4)?;
    if r.len() < 4 {
        bail!("reading the secure-boot register returned {} bytes", r.len());
    }
    Ok(Some(u32::from_le_bytes(r[..4].try_into().unwrap()) & SECURE_BOOT_BIT != 0))
}

/// In U-Boot (TPL): ask the box whether its own boot loader must be replaced, and if so erase it
/// and reset, so the box comes back in the ROM stage. Returns `true` when the box was reset.
pub fn leave_installed_uboot(dev: &Optimus, log: &dyn Fn(&str)) -> Result<bool> {
    // The first command after U-Boot starts can lose its first 4 bytes; the leading spaces absorb that.
    let _ = dev.tpl_cmd("    echo 1234");
    match dev.bulk_cmd("    low_power", IO_TIMEOUT, |_| {}) {
        Ok(r) if r == "success" => {}
        Ok(r) => log(&format!("low_power not accepted ({r}), continuing")),
        Err(e) => log(&format!("low_power failed ({e:#}), continuing")),
    }
    let old = dev.bulk_cmd("bootloader_is_old", Duration::from_secs(10), |_| {})?;
    if old != "success" {
        log("The box's U-Boot can burn this image directly");
        return Ok(false);
    }
    log("The box's U-Boot must be replaced: erasing it and restarting into the ROM");
    dev.bulk_ok("erase_bootloader", Duration::from_secs(60), |_| {})?;
    // The box resets before it can answer.
    let _ = dev.bulk_cmd("reset", Duration::from_secs(2), |_| {});
    Ok(true)
}

/// Load the image's BL2 (DDR init) and U-Boot into a box in the ROM stage and start U-Boot.
/// `dev` is consumed: the box drops off the bus when U-Boot starts.
pub fn start_uboot(dev: Optimus, plat: &Platform, ddr: &[u8], uboot: &[u8], log: &dyn Fn(&str)) -> Result<()> {
    if plat.platform != PLATFORM_GX {
        bail!("platform {:#06x} is not supported (only {PLATFORM_GX:#06x}: GXBB / GXL / GXM / AXG)", plat.platform);
    }
    let ddr_part = {
        let want = if plat.ddr_size == 0 { ddr.len() } else { (plat.ddr_size as usize).div_ceil(LOAD_BLOCK) * LOAD_BLOCK };
        &ddr[..want.min(ddr.len())]
    };
    let mut dev = dev;
    let id = dev.identify()?;

    // Stage 1: DDR init.
    match id.stage() {
        Stage::Rom => {
            for (reg, val) in [plat.control0, plat.control1] {
                dev.write_simple(reg, &val.to_le_bytes())?;
                std::thread::sleep(Duration::from_millis(500));
            }
            log(&format!("Loading DDR init ({} bytes) at {:#x}", ddr_part.len(), plat.ddr_load));
            dev.load(plat.ddr_load, ddr_part)?;
            write_para(&dev, plat, &le_words(&[PARA_MAGIC_HOST, 0x200, 0xC0DF, 0, 0, 0]))?;
            dev.run_at(plat.ddr_run)?;
            std::thread::sleep(Duration::from_secs(8));
            let id = reidentify(&mut dev)?;
            match (id.stage_major(), id.stage()) {
                (_, Stage::Rom) | (1, Stage::Spl) => {}
                (0, Stage::Spl) => {
                    if plat.bl2_para_addr != 0 {
                        dev.run_at(plat.bl2_para_addr)?;
                    }
                }
                _ => bail!("DDR init did not start (box reports {}). The image's boot loader does not fit this box", id.describe()),
            }
            check_para(&dev, plat).context("DDR init did not start. The image's boot loader does not fit this box")?;
            log("DDR initialised");
        }
        Stage::Spl => {}
        s => bail!("cannot load U-Boot from stage {}", s.name()),
    }

    // Stage 2: U-Boot.
    let id = reidentify(&mut dev)?;
    if id.stage() == Stage::Tpl {
        return Ok(());
    }
    if id.stage_major() == 1 && id.stage() == Stage::Spl {
        bail!("this box's BL2 expects the AMLC loader (G12A and newer), which is not supported");
    }
    log(&format!("Loading U-Boot ({} bytes) at {:#x}", uboot.len(), plat.uboot_load));
    dev.load(plat.uboot_load, uboot)?;
    std::thread::sleep(Duration::from_millis(200));
    if reidentify(&mut dev)?.stage() == Stage::Rom {
        dev.load(plat.ddr_load, ddr_part)?;
    }
    if plat.bl2_para_addr != 0 {
        let mut para = le_words(&[PARA_MAGIC_HOST, 0x200, 0xC0E0, 0, 0, 1, plat.uboot_load, uboot.len() as u32, addsum(uboot)]);
        para.resize(100, 0);
        write_para(&dev, plat, &para)?;
        run_next(&dev, plat)?;
        std::thread::sleep(Duration::from_secs(5));
        check_para(&dev, plat).context("BL2 did not accept U-Boot")?;
        if reidentify(&mut dev)?.stage() == Stage::Rom {
            dev.load(plat.ddr_load, ddr_part)?;
        }
        write_para(&dev, plat, &le_words(&[PARA_MAGIC_HOST, 0x200, 0xC0E1, 0, 0, 0, 1, plat.uboot_load, uboot.len() as u32]))?;
    }
    run_next(&dev, plat)?;
    log("U-Boot started");
    Ok(())
}

fn write_para(dev: &Optimus, plat: &Platform, para: &[u8]) -> Result<()> {
    if plat.bl2_para_addr != 0 {
        dev.write_large_block(plat.bl2_para_addr, para)?;
    }
    Ok(())
}

fn check_para(dev: &Optimus, plat: &Platform) -> Result<()> {
    if plat.bl2_para_addr == 0 {
        return Ok(());
    }
    let r = dev.read_large_block(plat.bl2_para_addr, 0x200)?;
    let magic = u32::from_le_bytes(r[..4].try_into().unwrap());
    if magic != PARA_MAGIC_BL2 {
        bail!("BL2 parameter block reads {magic:#010x}, expected {PARA_MAGIC_BL2:#010x}");
    }
    Ok(())
}

/// Hand control to the next loader: from the ROM jump to `UbootRun`, from BL2 to the parameter block.
fn run_next(dev: &Optimus, plat: &Platform) -> Result<()> {
    let id = dev.identify()?;
    match id.stage() {
        Stage::Rom => dev.run(plat.uboot_run, id.keep_power()),
        Stage::Spl if id.stage_major() == 0 => dev.run(plat.bl2_para_addr, id.keep_power()),
        _ => Ok(()),
    }
}

/// Identify, reopening the device if the box re-enumerated.
fn reidentify(dev: &mut Optimus) -> Result<SocId> {
    if let Ok(id) = dev.identify() {
        return Ok(id);
    }
    let (d, id) = Optimus::wait_for(Duration::from_secs(15), None, |_| true, |_| {})?;
    *dev = d;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GXL_CONF: &str = "Platform:0x0811\nDDRLoad:0xd9000000\nDDRRun:0xd9000000\nUbootLoad:0x200c000\nUbootRun:0xd9000000\n\
                            Control0=0xd9000000:0x000000b1\nControl1=0xd9000000:0x00005183\nEncrypt_reg:0xc8100228\n\
                            bl2ParaAddr=0xd900c000\nDDRSize:0xc000\n";

    #[test]
    fn parses_gxl_platform_conf() {
        let p = Platform::parse(GXL_CONF).unwrap();
        assert_eq!(p.platform, PLATFORM_GX);
        assert_eq!(p.ddr_load, 0xd900_0000);
        assert_eq!(p.uboot_load, 0x0200_c000);
        assert_eq!(p.uboot_run, 0xd900_0000);
        assert_eq!(p.bl2_para_addr, 0xd900_c000);
        assert_eq!(p.encrypt_reg, 0xc810_0228);
        assert_eq!(p.ddr_size, 0xc000);
        assert_eq!(p.control0, (0xd900_0000, 0xb1));
        assert_eq!(p.control1, (0xd900_0000, 0x5183));
    }

    #[test]
    fn uboot_addresses_default_to_ddr() {
        let p = Platform::parse("Platform:0x0811\nDDRLoad:0xd9000000\nDDRRun:0xd9000000\nControl0=0x1:0x2\nControl1=0x3:4\n").unwrap();
        assert_eq!((p.uboot_load, p.uboot_run, p.control1), (0xd900_0000, 0xd900_0000, (3, 4)));
    }

    #[test]
    fn rejects_incomplete_conf() {
        assert!(Platform::parse("Platform:0x0812\nsoctype:S4\n").is_err());
    }

    #[test]
    fn socid_stages() {
        let rom = SocId::parse(vec![0, 7, 0, 0]).unwrap();
        assert_eq!(rom.stage(), Stage::Rom);
        assert!(!rom.keep_power());
        assert!(!rom.locked());
        assert_eq!(SocId::parse(vec![0, 7, 0, 16]).unwrap().stage(), Stage::Tpl);
        assert!(SocId::parse(vec![0, 9, 0, 0]).unwrap().keep_power());
        assert!(SocId::parse(vec![1, 9, 0, 0, 1, 0]).unwrap().locked());
        assert!(SocId::parse(vec![0, 7]).is_err());
    }
}
