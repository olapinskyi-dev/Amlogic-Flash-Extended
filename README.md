# Amlogic-Flash-Extended

A native macOS app (Rust) that flashes Amlogic Android TV boxes over USB, with no Windows PC, no USB Burning Tool and no drivers.

This is a fork of [srkraut/Amlogic-Flash](https://github.com/srkraut/Amlogic-Flash). It adds older Amlogic chips and full burns. See [Differences from upstream](#differences-from-upstream).

![Amlogic Flasher flashing a Tanix X4](docs/screenshot-flashing.png)

*Flashing `super` on a real Tanix X4: 13.8 MiB/s over USB 2.0, checked on the Mac before writing and verified by the box after.*

<details><summary>Idle screens: dark and light</summary>

![Amlogic Flasher — dark](docs/screenshot.png)
![Amlogic Flasher — light](docs/screenshot-light.png)

</details>

It speaks both Amlogic USB burning protocols, the same ones as the vendor's USB Burning Tool, and reads standard `aml_upgrade_package` `.img` files:

| Protocol | Boxes | USB ID | What the app writes |
|---|---|---|---|
| **ADNL** | Android 11+ chips (S905X4, S905W2, S905Y4, …) | `1b8e:c004` | Only the partitions you select |
| **Optimus** | Older chips (S905, S905X, S905W, S905L, S912, A113) | `1b8e:c003` | The whole image, like USB Burning Tool |

The app picks the protocol from the image (an `aml/usb_flow` item means ADNL; only `conf/platform` means Optimus). It refuses to flash when the box on the bus speaks the other protocol, because the image then does not fit the box.

ADNL is tested on a **Tanix X4 (S905X4 / SC2, Android 11)**, flashing a modified `super` partition (1.5 GiB in about 2.5 minutes). It should work on other Android 11+ Amlogic boxes whose U-Boot answers ADNL (protocol 5 or 6), but only the Tanix X4 has been tested.

Optimus is tested on an **X96 (S905W)**: a full burn of an Android image (11 partitions, 1.2 GiB) in 3.5 minutes, starting from the box's installed U-Boot. The sequence follows pyamlboot's `optimus.py` and Khadas' `aml-flash-tool`.

On macOS the box must be caught the moment it appears: its U-Boot answers only if the first request arrives within milliseconds. Press Probe or Flash first, then plug in the USB cable.

## Differences from upstream

| Area | Upstream (v0.2.0) | This fork |
|---|---|---|
| Older chips (S905, S905X, S905W, S905L, S912, A113) | Detected, then refused | Burned over the **Optimus** protocol (`1b8e:c003`), from the box's U-Boot or its BootROM |
| Image / box check | ADNL images only | The protocol is read from the image; a box on the other protocol is refused before anything is written |
| ADNL writes | Selected partitions, nothing erased | The same, plus an optional **full burn**: erase, every partition including the boot loader, `save_setting` |
| Recovery of A/B boxes after an Android update | Not possible from the app | Full burn resets the box to slot A |
| User data | Never erased | Erased on Optimus burns and ADNL full burns (Optimus can keep it with `--keep-data`) |
| Diagnostics | `probe` | `diag` reports how a `1b8e:c003` box answers; errors carry the USB state |
| macOS timing | — | Optimus boxes are identified within milliseconds of appearing, which their U-Boot requires |

Test status:

- Optimus burn: tested on an X96 (S905W), full burn of an 11-partition Android image in 3.5 minutes.
- ADNL partial writes: tested upstream on a Tanix X4 (S905X4).
- ADNL full burn: not yet tested on hardware.

New source file: `src/optimus.rs` (Optimus transport, boot loader loading, platform config parser). Changed: `job.rs` (both burn flows, image/box matching), `adnl.rs` (`disk_initial` code, `save_setting`), `image.rs` (protocol detection), `ui.rs`, `usb.rs`, `settings.rs`, `main.rs` (`diag`, `--full`, `--keep-data`).

## Why

On many Android 11+ Amlogic boxes the usual Mac routes are blocked:

| Route | Typical result |
|---|---|
| `fastboot flash super` (boot loader) | `FAILED (remote: '0ffff110')`, because dynamic partitions are meant for fastbootd |
| fastbootd (recovery) | The box's USB port runs in host mode under Linux, so it never appears on the Mac |
| SD burn card + reset button | The reset button cycles fastboot → update → recovery and never runs `sdc_burn` |
| **ADNL (this app)** | ✅ U-Boot runs `adnl` on every cold boot (`try_auto_burn`) |

## Features

- Opens Amlogic burn images (v1 and v2) and lists every partition with its size, format (normal/sparse) and SHA-1.
- **Pre-flight checks on the Mac**: header CRC, the SHA-1 of each selected partition against its `VERIFY` entry, and the Android sparse magic. A corrupt or wrongly repacked image is refused before USB is touched.
- Sends sparse partitions (`super`, `odm_ext`) as **sparse**. Writing them as `normal` would corrupt the partition.
- ADNL: **nothing is erased** (`disk_initial 0`). Only the selected partitions are written.
- ADNL: `bootloader` and `_aml_dtb` are **protected** in a partial write.
- ADNL **full burn** (option, `--full`): like USB Burning Tool, the box is erased except its keys (`disk_initial 1`), every partition is written including the boot loader, and the boot loader settings are reset (`save_setting`). Use it when the box no longer boots after partial writes. A/B boxes are the usual case: an Android update installs into slot B and makes it active, while burn images only contain slot A partitions. The erase resets the box to slot A.
- Optimus: the **whole image is burned** from the ROM stage. The app loads the image's DDR init and U-Boot into the box, sends the device tree, prepares storage, then writes every partition. User data is erased by default (`disk_initial 1`), since changing Android version needs it; untick the option or pass `--keep-data` to keep it.
- The **box verifies** each partition (SHA-1) after writing, and the app reboots it only if that passes.
- **Landscape UI** with light, dark and auto (follows macOS) themes, remembered between launches.
- **Smart USB detection**: recognises the box in each mode it can be in (burning mode (ADNL), old Optimus burning mode, fastboot, adb) and tells you what to do next. It logs plug and unplug events with bus, port and link speed.
- **Reboot to burning mode** button (`adb reboot update`) when the box is running Android with USB debugging on.
- **Verify image** button: checks the CRC and every partition's SHA-1, with ✓ / ✗ per partition.
- Quick partition selection (super only / all writable / none), recent images, drag and drop, ⌘O.
- Progress with transfer speed and ETA, a macOS notification and sound when done, a configurable wait time.
- Activity log with timestamps and levels; copy, save or clear it.
- libusb is linked statically, so the app needs no Homebrew or drivers.
- A CLI for scripting.

## Install

Download the `.dmg` from Releases, or build it yourself:

```bash
brew install rust            # or use rustup
./scripts/bundle-macos.sh    # creates dist/Amlogic Flasher.app and dist/Amlogic-Flasher-<ver>.dmg
```

The app is ad-hoc signed. On first launch, right-click it and choose **Open** (or allow it in System Settings → Privacy & Security).

## How to flash

1. Connect a **USB-A ↔ USB-C** cable from the box's USB port (usually the USB 2.0 / OTG one) to the Mac.
2. Open the `.img` (drag and drop works), check the partitions to write (default: `super`), and press **⚡ Flash**.
3. **Unplug and re-plug the box's power.** Don't press the reset button. The box listens for about one second while booting, and the app catches it.
4. Wait for "verified on device ✓". The box reboots by itself.
5. After writing `super`, if Android shows *"Can't load Android system"*, choose **Factory data reset** in recovery.

Use **Probe box** first to confirm the connection without writing anything.

### Older boxes (Optimus: S905, S905X, S905W, S912)

1. Connect the USB cable as above.
2. Open an image **built for this box** (chip, RAM and board revision). An image for a similarly named box with another chip, such as an S905W2 image for an S905W box, is refused.
3. Unplug the box, press **Probe** or **Burn whole image**, then plug in the USB cable. Many boxes enter burning mode as soon as the cable powers them; others need the reset button (often inside the AV jack) held while plugging in. A box without a boot loader shows up by itself.
4. For the burn, wait until the checks on the Mac finish and "Waiting for box…" appears before plugging in.
5. If the box is running its installed U-Boot, the app asks it whether that U-Boot must be replaced. If so, it erases it and the box restarts into its ROM. From then on the box starts only in USB burning mode until a burn completes, so it can always be flashed again.
6. The first boot after the burn takes several minutes.

> ⚠️ Only flash images built for your exact box model. Keep the stock firmware: flashing its `super` the same way restores the box.

## CLI

```bash
amlogic-flash info  firmware.img                   # list items, check CRC and every partition's SHA-1
amlogic-flash devices [--all]                      # list Amlogic / fastboot / adb USB devices
amlogic-flash probe                                # wait for a box in burning mode and identify it
amlogic-flash diag                                 # report how a 1b8e:c003 box answers (read-only)
amlogic-flash flash firmware.img --part super      # ADNL: write partitions (repeat --part), then reboot
amlogic-flash flash firmware.img --full            # ADNL: erase the box, write every partition
amlogic-flash flash old-box.img                    # Optimus: burn the whole image, erasing user data
           [--no-reboot] [--skip-check] [--keep-data]
```

## Protocol summary

```
getvar:identify                         -> OKAY + [proto(5|6), minor, ?, stage(0x10 = U-Boot)]
oem setvar burnsteps 0xc0041030 / …31
oem disk_initial <0|1>                  (0 = do not erase, 1 = full burn: erase all but keys)
oem setvar burnsteps 0xc0041032
oem mwrite 0x<size> <normal|sparse> store <partition>
  loop: mwrite:verify=addsum -> DATAOUT0x<len>:0x<offset>
        <len bytes>, then a 4-byte LE additive checksum -> OKAY
  until the reply is OKAY
oem verify sha1sum <hex>                -> INFO … OKAY
oem save_setting                        (full burn only)
reboot
```

Optimus (`1b8e:c003`), all requests are vendor control transfers plus bulk data:

```
ROM:    identify (0x20) -> major, minor, stage (0 ROM, 8 BL2, 16 U-Boot)
        write Control0/1, load DDR.USB at DDRLoad (0x11 + bulk), BL2 parameters, run DDRRun (0x05)
        load UBOOT.USB at UbootLoad, BL2 parameters, run -> box re-enumerates in U-Boot
U-Boot: download mem dtb normal 0x<size>    (tplcmd 0x30/0x31) + media blocks
        disk_initial <0|1>                  (bulkcmd 0x34, "Continue:34" while busy)
        per partition: download store <part> <normal|sparse> 0x<size>
          blocks of 64 KiB: 0x32 {retry, len, seq, addsum, 0xef, 0x200} + data -> "OK!!"
          download get_status; verify sha1sum <hex>
        save_setting; burn_complete <1 reboot | 3 power off on unplug>
```

## Credits

The protocol details come from [pyamlboot](https://github.com/superna9999/pyamlboot) (GPL-2.0 OR MIT, used here under MIT) and from reading the device's U-Boot. The Optimus burn sequence also follows Khadas' `aml-flash-tool`. The original app is [srkraut/Amlogic-Flash](https://github.com/srkraut/Amlogic-Flash). Amlogic and the Amlogic burning tools are trademarks and software of Amlogic, Inc. This project is not affiliated with Amlogic.

## License

MIT. Use at your own risk: flashing firmware can brick devices.
