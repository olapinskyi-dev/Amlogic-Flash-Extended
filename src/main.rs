mod adnl;
mod image;
mod job;
mod optimus;
mod settings;
mod theme;
mod ui;
mod usb;

use eframe::egui;
use image::{AmlImage, Protocol, human};
use job::{Event, FlashOptions, Level};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(cmd) = args.first().map(String::as_str) {
        if matches!(cmd, "info" | "probe" | "flash" | "devices" | "diag" | "help" | "--help" | "-h") {
            std::process::exit(cli(&args));
        }
    }
    let initial = args.iter().map(PathBuf::from).find(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("img")) && p.is_file());
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Amlogic Flasher")
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([1060.0, 640.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    if let Err(e) = eframe::run_native("Amlogic Flasher", options, Box::new(move |cc| Ok(Box::new(ui::App::new(cc, initial))))) {
        eprintln!("failed to start GUI: {e}");
        std::process::exit(1);
    }
}

fn cli(args: &[String]) -> i32 {
    let usage = "usage:
  amlogic-flash                         launch the GUI
  amlogic-flash info  <image.img>       list items and validate CRC / SHA-1
  amlogic-flash devices                 list Amlogic / fastboot / adb USB devices
  amlogic-flash probe                   wait for a box in USB burning mode and identify it
  amlogic-flash diag                    wait for a 1b8e:c003 box and report how it answers (read-only)
  amlogic-flash flash <image.img> [--part NAME]... [--full] [--no-reboot] [--skip-check] [--keep-data]
                                        ADNL image: write the given partitions (default: super);
                                        --full erases the box and writes every partition
                                        Optimus image: burn the whole image; user data is erased
                                        unless --keep-data is given";
    let last = Mutex::new((String::new(), -1i32));
    let sink: Box<job::Sink> = Box::new(move |e| {
        let mut last = last.lock().unwrap();
        match e {
            Event::Log(l, m) => {
                if last.1 >= 0 {
                    eprintln!();
                }
                *last = (String::new(), -1);
                let tag = match l {
                    Level::Info => "",
                    Level::Ok => "✓ ",
                    Level::Warn => "! ",
                    Level::Error => "✗ ",
                };
                eprintln!("{tag}{m}");
            }
            Event::Progress { phase, done, total, .. } => {
                let pct = if total > 0 { (done * 100 / total) as i32 } else { 0 };
                let key: String = phase.chars().filter(|c| !c.is_ascii_digit()).collect();
                if key != last.0 || pct != last.1 {
                    if total > 0 {
                        eprint!("\r\x1b[K{phase}: {pct}% ({} / {})", human(done), human(total));
                    } else {
                        eprint!("\r\x1b[K{phase}");
                    }
                    *last = (key, pct);
                }
            }
            _ => {}
        }
    });
    let res = match args[0].as_str() {
        "info" if args.len() == 2 => info(&PathBuf::from(&args[1])),
        "diag" => diag(Duration::from_secs(300)),
        "devices" => {
            let devs = usb::scan(args.iter().any(|a| a == "--all"));
            if devs.is_empty() {
                println!("no Amlogic / fastboot / adb devices found");
            }
            for d in devs {
                println!("{}", d.describe());
            }
            Ok(())
        }
        "probe" => job::run(
            Arc::new(AmlImage::empty()),
            FlashOptions { partitions: vec![], precheck: false, reboot: false, wait_for_device: Duration::from_secs(300), probe_only: true, wipe: false, full: false },
            Arc::new(AtomicBool::new(false)),
            &*sink,
        ),
        "flash" if args.len() >= 2 => (|| {
            let img = Arc::new(AmlImage::open(&PathBuf::from(&args[1]))?);
            let mut parts = vec![];
            let mut reboot = true;
            let mut precheck = true;
            let mut wipe = true;
            let mut full = false;
            let mut it = args[2..].iter();
            while let Some(a) = it.next() {
                match a.as_str() {
                    "--part" => parts.push(it.next().ok_or_else(|| anyhow::anyhow!("--part needs a name"))?.clone()),
                    "--no-reboot" => reboot = false,
                    "--skip-check" => precheck = false,
                    "--keep-data" => wipe = false,
                    "--full" => full = true,
                    o => anyhow::bail!("unknown option {o}"),
                }
            }
            match img.protocol() {
                Protocol::Optimus if !parts.is_empty() => anyhow::bail!("--part does not apply to Optimus images: they are burned whole"),
                Protocol::Optimus => parts = img.partitions().map(|p| p.sub_type.clone()).collect(),
                Protocol::Adnl if full && !parts.is_empty() => anyhow::bail!("--part and --full exclude each other"),
                Protocol::Adnl if full => {}
                Protocol::Adnl if parts.is_empty() => parts = vec!["super".to_string()],
                Protocol::Adnl => {}
            }
            let opts = FlashOptions { partitions: parts, precheck, reboot, wait_for_device: Duration::from_secs(600), probe_only: false, wipe, full };
            job::run(img, opts, Arc::new(AtomicBool::new(false)), &*sink)
        })(),
        _ => {
            println!("{usage}");
            return 2;
        }
    };
    eprintln!();
    match res {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {e:#}");
            1
        }
    }
}

/// Wait for a 1b8e:c003 box and report how it answers a set of read-only requests.
fn diag(wait: Duration) -> anyhow::Result<()> {
    use rusb::UsbContext;
    let quick = Duration::from_millis(400);
    let start = std::time::Instant::now();
    eprintln!("waiting up to {}s for 1b8e:c003…", wait.as_secs());
    let dev = loop {
        if let Some(d) = rusb::GlobalContext::default().devices()?.iter().find(|d| d.device_descriptor().is_ok_and(|dd| dd.vendor_id() == optimus::VID && dd.product_id() == optimus::PID)) {
            break d;
        }
        if start.elapsed() > wait {
            anyhow::bail!("no 1b8e:c003 device appeared");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let t0 = std::time::Instant::now();
    let dd = dev.device_descriptor()?;
    println!("found: bus {} addr {} speed {:?} bcdDevice {} bcdUSB {} class {:#04x}", dev.bus_number(), dev.address(), dev.speed(), dd.device_version(), dd.usb_version(), dd.class_code());
    let h = dev.open()?;
    println!("configuration: {:?}", h.active_configuration());
    let ctrl = |name: &str, rt: u8, req: u8, value: u16, index: u16, len: usize| {
        let mut buf = vec![0u8; len];
        let at = t0.elapsed().as_millis();
        match h.read_control(rt, req, value, index, &mut buf, quick) {
            Ok(n) => println!("{at:>5} ms  {name:<34} OK {n} bytes {:02x?}", &buf[..n]),
            Err(e) => println!("{at:>5} ms  {name:<34} {e}"),
        }
    };
    ctrl("identify", 0xC0, 0x20, 0, 0, 8);
    // Does the box stay in burning mode once identified?
    for _ in 0..15 {
        std::thread::sleep(Duration::from_millis(200));
        ctrl("identify again", 0xC0, 0x20, 0, 0, 8);
    }
    let at = t0.elapsed().as_millis();
    match h.write_control(0x40, 0x30, 0, 1, b"    echo 1234\0", quick) {
        Ok(n) => println!("{at:>5} ms  tplcmd echo                        sent {n} bytes"),
        Err(e) => println!("{at:>5} ms  tplcmd echo                        {e}"),
    }
    ctrl("tpl status", 0xC0, 0x31, 0, 0, 64);
    for (name, idx) in [("manufacturer", dd.manufacturer_string_index()), ("product", dd.product_string_index()), ("serial", dd.serial_number_string_index())] {
        match idx {
            Some(i) => println!("{:>5} ms  string {name:<27} {:?}", t0.elapsed().as_millis(), h.read_string_descriptor_ascii(i)),
            None => println!("{:>5} ms  string {name:<27} (none)", t0.elapsed().as_millis()),
        }
    }
    match h.claim_interface(0) {
        Ok(()) => {
            let mut buf = vec![0u8; 512];
            println!("{:>5} ms  bulk read 0x81                     {:?}", t0.elapsed().as_millis(), h.read_bulk(0x81, &mut buf, quick).map(|n| String::from_utf8_lossy(&buf[..n]).to_string()));
            ctrl("identify after claim", 0xC0, 0x20, 0, 0, 8);
            let _ = h.release_interface(0);
        }
        Err(e) => println!("claim interface 0: {e}"),
    }
    Ok(())
}

fn info(path: &PathBuf) -> anyhow::Result<()> {
    let img = AmlImage::open(path)?;
    println!("{}: Amlogic image v{}, {} items, {}", path.display(), img.version, img.items.len(), human(img.file_size));
    println!("header CRC: {}", if img.check_crc(|_, _| {})? { "OK" } else { "MISMATCH" });
    match img.protocol() {
        Protocol::Adnl => match job::plan_adnl_full(&img) {
            Ok(p) => println!("protocol: ADNL (1b8e:c004, Android 11+ chips); full burn possible: {} partitions", p.len()),
            Err(e) => println!("protocol: ADNL (1b8e:c004, Android 11+ chips); no full burn: {e:#}"),
        },
        Protocol::Optimus => match job::plan_optimus(&img) {
            Ok(p) => println!("protocol: Optimus (1b8e:c003), platform {:#06x}, burned whole: {} partitions", p.platform.platform, p.parts.len()),
            Err(e) => println!("protocol: Optimus (1b8e:c003), cannot be burned: {e:#}"),
        },
    }
    println!("{:<10} {:<22} {:>12} {:<7} SHA-1", "TYPE", "NAME", "SIZE", "FORMAT");
    for it in &img.items {
        if it.main_type == "VERIFY" {
            continue;
        }
        let sha = if it.is_partition() {
            match img.expected_sha1(&it.sub_type)? {
                Some(want) => {
                    let got = img.sha1_of(it, |_, _| {})?;
                    if got == want { "OK".to_string() } else { format!("MISMATCH (image says {want}, data is {got})") }
                }
                None => "-".into(),
            }
        } else {
            String::new()
        };
        println!("{:<10} {:<22} {:>12} {:<7} {}", it.main_type, it.sub_type, human(it.size), it.format(), sha);
    }
    Ok(())
}
