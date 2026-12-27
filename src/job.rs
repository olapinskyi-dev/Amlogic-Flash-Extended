//! Background jobs shared by the GUI and the CLI: image verification, probing and flashing.

use crate::adnl::{self, Adnl};
use crate::image::{AmlImage, Item, Protocol, SPARSE_MAGIC, human};
use crate::optimus::{self, Optimus, Platform, SocId, Stage};
use anyhow::{Context, Result, anyhow, bail};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const OPTIMUS_STAGE_TIMEOUT: Duration = Duration::from_secs(60);
const OPTIMUS_ERASE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const OPTIMUS_VERIFY_TIMEOUT: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Ok,
    Warn,
    Error,
}

#[derive(Debug, Clone)]
pub enum Event {
    Log(Level, String),
    /// `total == 0` means indeterminate. `bytes` tells the UI to show speed / ETA.
    Progress { phase: String, done: u64, total: u64, bytes: bool },
    /// Result of a SHA-1 check for one partition (name, ok).
    PartCheck(String, bool),
    CrcCheck(bool),
    Identified(String),
    Done(Result<(), String>),
}

#[derive(Debug, Clone)]
pub struct FlashOptions {
    /// ADNL: the partitions to write. Optimus images are always burned whole.
    pub partitions: Vec<String>,
    pub precheck: bool,
    pub reboot: bool,
    pub wait_for_device: Duration,
    pub probe_only: bool,
    /// Optimus: erase user data while preparing storage (`disk_initial 1` instead of 0).
    pub wipe: bool,
    /// ADNL: full burn. Erase the box and write every partition, boot loader included.
    pub full: bool,
}

pub type Sink = dyn Fn(Event) + Send + Sync;

fn log(s: &Sink, l: Level, m: impl Into<String>) {
    s(Event::Log(l, m.into()));
}

fn spinner(s: &Sink, phase: String) {
    s(Event::Progress { phase, done: 0, total: 0, bytes: false });
}

fn check_sparse(img: &AmlImage, item: &Item) -> Result<()> {
    if item.is_sparse() {
        let mut head = [0u8; 4];
        img.reader(item)?.read_at(0, &mut head)?;
        if head != SPARSE_MAGIC {
            bail!("{:?} is marked sparse but does not start with the Android sparse magic", item.sub_type);
        }
    }
    Ok(())
}

/// Validate that a set of partitions can be flashed over ADNL from this image.
pub fn plan(img: &AmlImage, parts: &[String]) -> Result<()> {
    if parts.is_empty() {
        bail!("no partitions selected");
    }
    for p in parts {
        let Some(item) = img.partition(p) else { bail!("partition {p:?} is not in the image") };
        if item.is_protected() {
            bail!("refusing to write {p:?}: boot loader partitions need the full ROM-stage burn (use Amlogic USB Burning Tool)");
        }
        check_sparse(img, item)?;
        if img.expected_sha1(p)?.is_none() {
            bail!("{p:?} has no VERIFY (sha1) entry in the image, refusing to flash unverifiable data");
        }
    }
    Ok(())
}

/// Partitions of an ADNL full burn, in image order, boot loader included.
pub fn plan_adnl_full(img: &AmlImage) -> Result<Vec<String>> {
    if img.partition("bootloader").is_none() {
        bail!("the image has no bootloader partition; a full burn would leave the box without a boot loader");
    }
    let parts: Vec<String> = img.partitions().map(|i| i.sub_type.clone()).collect();
    for p in &parts {
        check_sparse(img, img.partition(p).unwrap())?;
        if img.expected_sha1(p)?.is_none() {
            bail!("{p:?} has no VERIFY (sha1) entry in the image, refusing to flash unverifiable data");
        }
    }
    Ok(parts)
}

/// Everything an Optimus burn needs, resolved from the image before the box is touched.
pub struct OptimusPlan {
    pub platform: Platform,
    pub ddr: Item,
    pub ddr_enc: Option<Item>,
    pub uboot: Item,
    pub uboot_enc: Option<Item>,
    pub dtb: Item,
    pub dtb_enc: Option<Item>,
    /// Burn order: `_aml_dtb`, `bootloader`, then the rest in image order.
    pub parts: Vec<Item>,
}

pub fn plan_optimus(img: &AmlImage) -> Result<OptimusPlan> {
    let conf = img.platform_conf()?.ok_or_else(|| anyhow!("the image has no platform config (conf/platform)"))?;
    let platform = Platform::parse(&conf).context("reading the image's platform config")?;
    if platform.platform != optimus::PLATFORM_GX {
        bail!("image platform {:#06x} is not supported: only {:#06x} (S905 / S905X / S905W / S905L / S912 / A113)", platform.platform, optimus::PLATFORM_GX);
    }
    let item = |main: &str, sub: &str| img.find(main, sub).filter(|i| i.size > 0).cloned();
    let need = |main: &str, sub: &str, what: &str| item(main, sub).ok_or_else(|| anyhow!("the image has no {what} ({main}/{sub})"));
    if img.partition("bootloader").is_none() {
        bail!("the image has no bootloader partition; burning it would leave the box without a boot loader");
    }
    let mut parts: Vec<Item> = ["_aml_dtb", "bootloader"].iter().filter_map(|n| img.partition(n).cloned()).collect();
    parts.extend(img.partitions().filter(|i| !matches!(i.sub_type.as_str(), "_aml_dtb" | "bootloader")).cloned());
    for p in &parts {
        check_sparse(img, p)?;
    }
    Ok(OptimusPlan {
        ddr: need("USB", "DDR", "DDR init")?,
        ddr_enc: item("USB", "DDR_ENC"),
        uboot: need("USB", "UBOOT", "USB U-Boot")?,
        uboot_enc: item("USB", "UBOOT_ENC"),
        dtb: need("dtb", "meson1", "device tree")?,
        dtb_enc: item("dtb", "meson1_ENC"),
        platform,
        parts,
    })
}

/// Check header CRC and the SHA-1 of the given partitions on this Mac.
pub fn verify_image(img: &AmlImage, parts: &[String], cancel: &AtomicBool, sink: &Sink) -> Result<()> {
    let crc_ok = img.check_crc(|d, t| sink(Event::Progress { phase: "Checking image CRC".into(), done: d, total: t, bytes: true }))?;
    sink(Event::CrcCheck(crc_ok));
    if !crc_ok {
        bail!("image header CRC/size mismatch: the file is corrupt or was modified without repacking");
    }
    log(sink, Level::Ok, "Image CRC OK");
    let mut bad = vec![];
    for p in parts {
        if cancel.load(Ordering::SeqCst) {
            bail!("cancelled");
        }
        let Some(item) = img.partition(p) else { continue };
        let Some(want) = img.expected_sha1(p)? else {
            log(sink, Level::Warn, format!("{p}: no checksum in image"));
            continue;
        };
        let phase = format!("Checking {p} SHA-1");
        let got = img.sha1_of(item, |d, t| sink(Event::Progress { phase: phase.clone(), done: d, total: t, bytes: true }))?;
        let ok = got == want;
        sink(Event::PartCheck(p.clone(), ok));
        if ok {
            log(sink, Level::Ok, format!("{p}: SHA-1 OK"));
        } else {
            log(sink, Level::Error, format!("{p}: SHA-1 MISMATCH (image says {want}, data is {got})"));
            bad.push(p.clone());
        }
    }
    if !bad.is_empty() {
        bail!("checksum mismatch in: {}", bad.join(", "));
    }
    Ok(())
}

/// Which burning protocol is on the bus right now (ADNL wins if both are).
fn box_on_bus() -> Option<Protocol> {
    let list = rusb::devices().ok()?;
    let mut found = None;
    for d in list.iter() {
        let Ok(dd) = d.device_descriptor() else { continue };
        if dd.vendor_id() != adnl::VID {
            continue;
        }
        match dd.product_id() {
            adnl::PID => return Some(Protocol::Adnl),
            optimus::PID => found = Some(Protocol::Optimus),
            _ => {}
        }
    }
    found
}

fn wait_for_box(want: Option<Protocol>, opts: &FlashOptions, cancel: &AtomicBool, sink: &Sink) -> Result<Protocol> {
    if box_on_bus().is_none() {
        match want {
            Some(Protocol::Optimus) => {
                log(sink, Level::Info, "Waiting for the box in USB burning mode (1b8e:c003)…");
                log(sink, Level::Info, "→ Plug the USB cable into the box now. If it was already in, unplug the cable and the power first. Boxes that do not enter burning mode this way: hold the reset button (often inside the AV jack) while plugging in.");
            }
            _ => {
                log(sink, Level::Info, "Waiting for the box in USB burning mode…");
                log(sink, Level::Info, "→ With the USB cable connected, unplug and re-plug the box's POWER. Older boxes (S905 / S905X / S905W / S912): hold the reset button while plugging it in.");
            }
        }
    }
    let start = Instant::now();
    loop {
        if let Some(p) = box_on_bus() {
            return Ok(p);
        }
        if cancel.load(Ordering::SeqCst) {
            bail!("cancelled before anything was written");
        }
        if start.elapsed() > opts.wait_for_device {
            bail!("no box appeared within {} min", opts.wait_for_device.as_secs() / 60);
        }
        spinner(sink, format!("Waiting for box… {}s", start.elapsed().as_secs()));
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub fn run(img: Arc<AmlImage>, opts: FlashOptions, cancel: Arc<AtomicBool>, sink: &Sink) -> Result<()> {
    let want = (!opts.probe_only).then(|| img.protocol());
    let mut optimus_plan = None;
    let mut adnl_parts = opts.partitions.clone();
    if let Some(proto) = want {
        log(sink, Level::Info, format!("Image: {} (v{}, {} items, {}, {} protocol)", img.path.display(), img.version, img.items.len(), human(img.file_size), proto.label()));
        let check_parts = match proto {
            Protocol::Adnl if opts.full => {
                adnl_parts = plan_adnl_full(&img)?;
                log(sink, Level::Info, format!("Full burn: the box is erased, then all {} partitions are written, boot loader included", adnl_parts.len()));
                adnl_parts.clone()
            }
            Protocol::Adnl => {
                plan(&img, &opts.partitions)?;
                opts.partitions.clone()
            }
            Protocol::Optimus => {
                let p = plan_optimus(&img)?;
                log(sink, Level::Info, format!("Platform {:#06x}: DDR at {:#x}, U-Boot at {:#x}; {} partitions", p.platform.platform, p.platform.ddr_load, p.platform.uboot_load, p.parts.len()));
                let names = p.parts.iter().map(|i| i.sub_type.clone()).collect();
                optimus_plan = Some(p);
                names
            }
        };
        if opts.precheck {
            verify_image(&img, &check_parts, &cancel, sink)?;
        }
    }

    match (wait_for_box(want, &opts, &cancel, sink)?, want) {
        (Protocol::Optimus, Some(Protocol::Adnl)) => bail!(
            "this box uses the older Optimus protocol (1b8e:c003: S905 / S905X / S905W / S912-era chip), but the image is packaged for newer chips (ADNL). The image does not fit this box. Nothing was written."
        ),
        (Protocol::Adnl, Some(Protocol::Optimus)) => bail!(
            "this box uses ADNL (1b8e:c004: an Android 11+ chip), but the image is an older Optimus image. The image does not fit this box. Nothing was written."
        ),
        (Protocol::Adnl, _) => run_adnl(&img, &adnl_parts, &opts, &cancel, sink),
        (Protocol::Optimus, _) => run_optimus(&img, optimus_plan.as_ref(), &opts, &cancel, sink),
    }
}

fn run_adnl(img: &AmlImage, parts: &[String], opts: &FlashOptions, cancel: &AtomicBool, sink: &Sink) -> Result<()> {
    let dev = Adnl::open()?;
    let id = dev.identify()?;
    let desc = format!("ADNL protocol {}.{} · stage {}", id.protocol, id.minor, id.stage_name());
    sink(Event::Identified(desc.clone()));
    log(sink, Level::Info, format!("Device: {desc} [{:02x?}]", &id.raw[..id.raw.len().min(12)]));
    if !id.is_supported() {
        bail!("unsupported device state: need ADNL protocol 5/6 in U-Boot stage, got protocol {} stage {}. Nothing was written.", id.protocol, id.stage_name());
    }
    if opts.probe_only {
        log(sink, Level::Ok, "Probe OK: box is ready. No changes were made.");
        return Ok(());
    }
    if cancel.load(Ordering::SeqCst) {
        bail!("cancelled before anything was written");
    }

    if opts.full {
        dev.prepare(1, |e| spinner(sink, format!("Erasing the box… {}s", e.as_secs())))?;
        log(sink, Level::Ok, "Box erased except the key area (disk_initial 1)");
    } else {
        dev.prepare(0, |_| {})?;
        log(sink, Level::Info, "Burn session started (disk_initial 0 — nothing erased)");
    }
    log(sink, Level::Warn, "Do not unplug the box or the cable until it finishes.");

    for p in parts {
        let item = img.partition(p).unwrap().clone();
        let want = img.expected_sha1(p)?.unwrap();
        let mut reader = img.reader(&item)?;
        log(sink, Level::Info, format!("Writing {p}: {} as {}", human(item.size), item.format()));
        let t0 = Instant::now();
        let phase = format!("Writing {p}");
        dev.burn(&item, &mut reader, |d, t| sink(Event::Progress { phase: phase.clone(), done: d, total: t, bytes: true }))?;
        log(sink, Level::Info, format!("{p}: transfer complete in {:.0}s", t0.elapsed().as_secs_f32()));
        let vphase = format!("Box is verifying {p}");
        dev.verify_sha1(&want, |e| spinner(sink, format!("{vphase}… {}s", e.as_secs())))?;
        log(sink, Level::Ok, format!("{p}: verified on the box"));
    }

    if opts.full {
        match dev.save_setting() {
            Ok(()) => log(sink, Level::Ok, "Boot loader settings reset to defaults (save_setting)"),
            Err(e) => log(sink, Level::Warn, format!("save_setting failed: {e:#}")),
        }
    }
    if opts.reboot {
        log(sink, Level::Info, "Rebooting the box");
        dev.reboot()?;
    }
    log(sink, Level::Info, "If Android shows \"Can't load Android system\", choose Factory data reset in recovery.");
    Ok(())
}

fn report(sink: &Sink, id: &SocId) {
    sink(Event::Identified(id.describe()));
    log(sink, Level::Info, format!("Device: {}", id.describe()));
}

/// Wait for the box to come back on USB in a given stage, showing `label` meanwhile.
fn wait_stage(sink: &Sink, stage: Stage, label: &str) -> Result<(Optimus, SocId)> {
    let r = Optimus::wait_for(OPTIMUS_STAGE_TIMEOUT, None, |s| s == stage, |e| spinner(sink, format!("{label}… {}s", e.as_secs())))?;
    report(sink, &r.1);
    Ok(r)
}

/// Open the box and get its first identify answer. A box that stays on the bus but does not answer
/// has left burning mode (U-Boot listens only about a second after power-on): ask for a power cycle
/// and keep waiting for it to come back.
fn catch_optimus(opts: &FlashOptions, cancel: &AtomicBool, sink: &Sink) -> Result<(Optimus, SocId)> {
    let start = Instant::now();
    let mut told = false;
    loop {
        if cancel.load(Ordering::SeqCst) {
            bail!("cancelled before anything was written");
        }
        if optimus::device_present() {
            let attempt = Optimus::open().and_then(|d| match d.identify_within(optimus::QUICK_TIMEOUT) {
                Ok(id) => Ok((d, id)),
                Err(e) => Err(e.context(d.diagnose())),
            });
            match attempt {
                Ok(found) => {
                    log(sink, Level::Info, format!("USB: {}", found.0.config_note));
                    return Ok(found);
                }
                Err(e) if !told => {
                    let detail: Vec<String> = e.chain().map(|c| c.to_string()).collect();
                    log(sink, Level::Warn, format!("The box is on USB (1b8e:c003) but does not answer: {}", detail.join(": ")));
                    log(sink, Level::Info, "Its burning mode answers only if the Mac asks within moments of it appearing.");
                    log(sink, Level::Info, "→ Keep this running. Unplug the USB cable and the power, then plug in the USB cable again.");
                    told = true;
                }
                Err(_) => {}
            }
        }
        if start.elapsed() > opts.wait_for_device {
            bail!("no answering box within {} min. Nothing was written.", opts.wait_for_device.as_secs() / 60);
        }
        spinner(sink, format!("Waiting for box… {}s", start.elapsed().as_secs()));
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn run_optimus(img: &AmlImage, plan: Option<&OptimusPlan>, opts: &FlashOptions, cancel: &AtomicBool, sink: &Sink) -> Result<()> {
    let (mut dev, mut id) = catch_optimus(opts, cancel, sink)?;
    report(sink, &id);
    if id.locked() {
        bail!("USB burning on this box is locked with a password. Nothing was written.");
    }
    if opts.probe_only {
        log(sink, Level::Ok, format!("Probe OK: box is in Optimus burning mode ({}). No changes were made.", id.stage().name()));
        return Ok(());
    }
    let plan = plan.ok_or_else(|| anyhow!("internal error: no Optimus plan"))?;
    if id.stage() == Stage::Unknown {
        bail!("unexpected device state {}. Nothing was written.", id.describe());
    }
    if cancel.load(Ordering::SeqCst) {
        bail!("cancelled before anything was written");
    }
    let info = |m: &str| log(sink, Level::Info, m);

    if id.stage() == Stage::Tpl {
        info("The box is running its installed U-Boot in burning mode");
        if optimus::leave_installed_uboot(&dev, &info)? {
            log(sink, Level::Warn, "Boot loader erased. Until this burn completes, the box starts only in USB burning mode.");
            drop(dev);
            (dev, id) = wait_stage(sink, Stage::Rom, "Box is restarting into its ROM")?;
        }
    }

    let mut secure = false;
    if matches!(id.stage(), Stage::Rom | Stage::Spl) {
        if id.stage() == Stage::Rom {
            match optimus::read_secure(&dev, &plan.platform)? {
                Some(true) => {
                    if plan.ddr_enc.is_none() || plan.uboot_enc.is_none() {
                        bail!("this box has secure boot enabled, but the image has no signed boot loader (DDR_ENC / UBOOT_ENC). Nothing was written to storage.");
                    }
                    info("Secure boot is enabled: using the signed boot loader");
                    secure = true;
                }
                Some(false) => info("Secure boot: off"),
                None => info("Secure boot: unknown (the image names no register), assuming off"),
            }
        }
        let (ddr_item, uboot_item) = match (secure, &plan.ddr_enc, &plan.uboot_enc) {
            (true, Some(d), Some(u)) => (d, u),
            _ => (&plan.ddr, &plan.uboot),
        };
        let ddr = img.reader(ddr_item)?.read_all()?;
        let uboot = img.reader(uboot_item)?.read_all()?;
        spinner(sink, "Loading U-Boot into the box".into());
        optimus::start_uboot(dev, &plan.platform, &ddr, &uboot, &info)?;
        (dev, _) = wait_stage(sink, Stage::Tpl, "U-Boot is starting")?;
    }

    burn_optimus(&dev, img, plan, secure, opts, sink)
}

fn burn_optimus(dev: &Optimus, img: &AmlImage, plan: &OptimusPlan, secure: bool, opts: &FlashOptions, sink: &Sink) -> Result<()> {
    // The first command after U-Boot starts can lose its first 4 bytes; the leading spaces absorb that.
    let _ = dev.tpl_cmd("    echo 1234");
    match dev.bulk_cmd("    low_power", Duration::from_secs(5), |_| {}) {
        Ok(r) if r == "success" => {}
        Ok(r) => log(sink, Level::Info, format!("low_power not accepted ({r}), continuing")),
        Err(e) => log(sink, Level::Info, format!("low_power failed ({e:#}), continuing")),
    }

    let dtb = if secure { plan.dtb_enc.as_ref().unwrap_or(&plan.dtb) } else { &plan.dtb };
    log(sink, Level::Info, format!("Sending the device tree ({}) to U-Boot", dtb.sub_type));
    spinner(sink, "Sending device tree".into());
    dev.download("mem", "dtb", "normal", &mut img.reader(dtb)?, dtb.size, |_, _| {})?;

    let erase = u8::from(opts.wipe);
    let phase = if opts.wipe { "Preparing storage (erasing data)" } else { "Preparing storage" };
    dev.bulk_ok(&format!("disk_initial {erase}"), OPTIMUS_ERASE_TIMEOUT, |e| spinner(sink, format!("{phase}… {}s", e.as_secs())))?;
    log(sink, Level::Ok, if opts.wipe { "Storage prepared, user data erased (disk_initial 1)" } else { "Storage prepared, nothing erased (disk_initial 0)" });
    log(sink, Level::Warn, "Do not unplug the box or the cable until it finishes.");

    for item in &plan.parts {
        let p = &item.sub_type;
        log(sink, Level::Info, format!("Writing {p}: {} as {}", human(item.size), item.format()));
        let t0 = Instant::now();
        let phase = format!("Writing {p}");
        dev.download("store", p, item.format(), &mut img.reader(item)?, item.size, |d, t| sink(Event::Progress { phase: phase.clone(), done: d, total: t, bytes: true }))?;
        log(sink, Level::Info, format!("{p}: transfer complete in {:.0}s", t0.elapsed().as_secs_f32()));
        match img.expected_sha1(p)? {
            Some(want) => {
                let vphase = format!("Box is verifying {p}");
                dev.bulk_ok(&format!("verify sha1sum {want}"), OPTIMUS_VERIFY_TIMEOUT, |e| spinner(sink, format!("{vphase}… {}s", e.as_secs())))
                    .with_context(|| format!("{p}: verification failed"))?;
                log(sink, Level::Ok, format!("{p}: verified on the box"));
            }
            None => log(sink, Level::Warn, format!("{p}: the image has no checksum for it, so the box cannot verify it")),
        }
    }

    match dev.bulk_cmd("save_setting", Duration::from_secs(10), |_| {}) {
        Ok(r) if r == "success" => {}
        Ok(r) => log(sink, Level::Info, format!("save_setting not accepted ({r})")),
        Err(e) => log(sink, Level::Info, format!("save_setting failed ({e:#})")),
    }
    if opts.reboot {
        log(sink, Level::Info, "Rebooting the box. The first boot after a burn takes several minutes.");
    } else {
        log(sink, Level::Info, "Burn complete. The box powers off when the USB cable is unplugged.");
    }
    // The box may drop off the bus before it answers.
    let _ = dev.bulk_cmd(&format!("burn_complete {}", if opts.reboot { 1 } else { 3 }), Duration::from_secs(5), |_| {});
    Ok(())
}
