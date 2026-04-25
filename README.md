# 🔧 Riden Flash & Calibration Tool

Rust CLI for Riden RD60xx power supplies: firmware flashing, calibration,
RTC sync, and memory-preset import/export.

Cross-platform tool for flashing firmware on Riden power supply units.  

Originally derived from [tjko/riden-flashtool](https://github.com/tjko/riden-flashtool/).
Calibration workflow inspired by [simeonmiteff/cal-riden-psu](https://github.com/simeonmiteff/cal-riden-psu)
and [fdi.sk/posts/riden-cal](https://fdi.sk/posts/riden-cal/).

## 📋 Supported Models
RD6006, RD6006P, RD6006W, RD6012, RD6012P, RD6018, RD6024, RD6030.

The tool keeps a device table with model-specific voltage/current limits and
register decimal scaling so calibration and memory preset JSON files use real
units instead of raw register values.

## ✨ Features
- Firmware flashing with bootloader auto-switch.
- Calibration register export/import as JSON.
- Interactive calibration register editor.
- Guided `calibrate --wizard` flow for target and display calibration.
- Automatic iterative DISPLAY-only calibration via `calibrate --auto-display-voltage`
  and `calibrate --auto-display-current` (no external instrument required, uses
  the trusted DAC as reference).
- Custom wizard points via `--voltage-min`, `--voltage-max`, `--current-min`, `--current-max`.
- Configurable number of measurement points per quantity via `--points` (default: 4).
- RTC sync with `sync-time`.
- Memory preset export/import for M0..M9.
- Register-map and raw register dumping tools.

## 📦 Download Pre-built Binaries

**Ready-to-use binaries** for Windows, Linux, and macOS are available in the [**Releases**](https://github.com/rssdev10/riden-flashtool/releases) section.

### 💻 Supported Platforms:
- 🪟 **Windows** (x64): `riden-flashtool-windows-amd64.exe.zip`
- 🐧 **Linux** (x64): `riden-flashtool-linux-amd64.zip`  
- 🐧 **Linux** (ARM64): `riden-flashtool-linux-arm64.zip`
- 🍎 **macOS** (Intel): `riden-flashtool-darwin-amd64.zip`
- 🍎 **macOS** (Apple Silicon): `riden-flashtool-darwin-arm64.zip`

Each release includes SHA-256 checksums for verification. Simply download, extract, and run!


## macOS unsigned binaries
If you run a release binary downloaded from GitHub Releases, macOS may block it
because it is not signed with an Apple developer certificate.

```bash
xattr -d com.apple.quarantine ./riden-flashtool
```

If needed, also allow it once from System Settings → Privacy & Security.

## 🛠️ Build from Source
1. Install [Rust toolchain](https://www.rust-lang.org/tools/install)
2. Build from source:
```bash
cargo build --release
# Binary appears at: ./target/release/riden-flashtool
```

## ⚡ Quick Start
```bash
# List serial ports
./riden-flashtool list

# Identify the connected PSU
./riden-flashtool info /dev/tty.usbserial-XXXX

# Flash firmware
./riden-flashtool flash /dev/tty.usbserial-XXXX firmware.bin
```

## Commands
```text
list           List candidate serial ports
info           Identify the connected device
flash          Flash firmware
calibrate      Interactive calibration (register editor, --wizard, --auto-display-voltage, --auto-display-current)
cal-export     Export calibration registers to JSON
cal-import     Restore calibration registers from JSON
sync-time      Set device RTC from host clock
memory-export  Export M0..M9 memory presets to JSON
memory-import  Restore M0..M9 memory presets from JSON
dump-regs      Read a range of holding registers
register-map   Print the documented Riden Modbus register map
```

## Calibration Terminology
The calibration model is:

```text
real_value = raw_value × scale + offset
```

The tool uses these names consistently:

| Register pair | Meaning |
| --- | --- |
| `TARGET V OFFSET` | Corrects low-end voltage error on the target/setpoint path |
| `TARGET V SCALE` | Corrects high-end voltage slope on the target/setpoint path |
| `DISPLAY V OFFSET` | Corrects low-end voltage error on the display/readback path |
| `DISPLAY V SCALE` | Corrects high-end voltage slope on the display/readback path |
| `TARGET I OFFSET` | Corrects low-end current error on the target/setpoint path |
| `TARGET I SCALE` | Corrects high-end current slope on the target/setpoint path |
| `DISPLAY I OFFSET` | Corrects low-end current error on the display/readback path |
| `DISPLAY I SCALE` | Corrects high-end current slope on the display/readback path |

Internally these still map to holding registers 55..62.

## Calibration JSON
Export the current calibration:

```bash
./riden-flashtool cal-export /dev/tty.usbserial-XXXX --file ./backups/
./riden-flashtool cal-export /dev/tty.usbserial-XXXX --file calibration.json
```

Restore a saved calibration:

```bash
./riden-flashtool cal-import /dev/tty.usbserial-XXXX calibration.json --yes
```

The JSON file stores the device model, serial number, firmware version, and the
8 calibration registers using the new target/display and scale/offset names.

## Calibration Wizard
Warning: disconnect any load before starting the voltage steps. Wrong values can
damage the PSU, the load, or the DUT.

## Automatic display calibration

Once the TARGET (DAC) path has been calibrated against a reference DMM/ammeter
via the wizard, the DISPLAY (ADC) path can be calibrated **without any external
instrument** by sweeping the (now-trusted) DAC and fitting new DISPLAY registers
in the raw-ADC domain. Two iterative modes are provided:

- `--auto-display-voltage`: open-circuit voltage sweep. Touches **only** the
  DISPLAY V registers (57, 58). Disconnect everything from the output terminals
  before starting; the PSU may reach its full rated voltage.
- `--auto-display-current`: short-circuit current sweep at 5 V. Touches **only**
  the DISPLAY I registers (61, 62). Short the output terminals with a conductor
  rated for at least the highest setpoint; the PSU runs in CC mode.

Both modes:

1. Save a timestamped JSON backup of the current calibration before any write.
2. Sweep a fixed set of setpoints (plus a zero anchor with output OFF after a
   3 s settle so the bulk capacitor bleeds; the anchor is rejected from the fit
   if it has not discharged).
3. Compute a least-squares linear fit in the raw-ADC domain.
4. Write only the two relevant DISPLAY registers and commit (`reg 54 = 0x1501`).
5. Re-measure and stop when `max |display − target|` is below the threshold,
   or when `--max-iterations` is reached. Do not bail on non-convergence —
   the final coefficients and stats are reported either way.
6. Leave the device in a safe state at the end: V=5 V, I=1 A, output OFF.

Defaults:

| Mode | Setpoints | Threshold | Iterations |
|---|---|---|---|
| voltage | 0.5, 1, 3, 3.3, 5, 9, 12, 24, `MAX_V` | 0.05 V | 10 |
| current | 0.1, 0.5, 1, 2, 5, 10, `MAX_I/2` | 0.10 A | 10 |

```bash
# DISPLAY voltage (output disconnected!)
./riden-flashtool calibrate --auto-display-voltage /dev/tty.usbserial-XXXX

# DISPLAY current (output shorted!)
./riden-flashtool calibrate --auto-display-current /dev/tty.usbserial-XXXX

# Override threshold and iteration cap
./riden-flashtool calibrate --auto-display-voltage /dev/tty.usbserial-XXXX \
    --target-error 0.02 --max-iterations 15
```

Transient PSU alarms (e.g. "Fuse damaged") are recovered automatically with
short backoff + serial reopen.

## Wizard flow

Basic usage:

```bash
./riden-flashtool calibrate /dev/tty.usbserial-XXXX --wizard
```

Custom calibration points and number of steps:

```bash
./riden-flashtool calibrate /dev/tty.usbserial-XXXX --wizard \
  --voltage-min 0.5 --voltage-max 20 \
  --current-min 0.05 --current-max 2

# Use only 2 points (faster, less accurate)
./riden-flashtool calibrate /dev/tty.usbserial-XXXX --wizard --points 2

# Use 6 points per quantity (12 steps total, better regression coverage)
./riden-flashtool calibrate /dev/tty.usbserial-XXXX --wizard --points 6
```

Defaults when custom points are not given:
- Voltage: `1.0 V` to `min(30 V, 50 % of device max voltage)`, 4 points.
- Current: `clamp(5 % of device max, 0.1 A, 0.3 A)` to `max(0.5 A, 50 % of device max)`, 4 points.

With N points the wizard takes 2N steps total (N voltage + N current). The points are
spaced evenly between the min and max. The fit is a least-squares linear regression
over all N samples plus a zero anchor for the DISPLAY path, which makes it more
robust against a single noisy sample than the old two-point approach.

Wizard flow for each point:
1. The tool configures the PSU setpoint while keeping output off.
2. You press the physical ON button.
3. You measure the actual target value with an external reference instrument.
4. You press Enter and the tool reads the PSU display value over Modbus.
5. You can accept that display value or type a corrected one manually.
6. If your typed TARGET value is far from the commanded point, the wizard asks for confirmation before using it.
7. The tool turns the output off and moves to the next point.

All voltage steps share one setup pause (connect DMM) before the loop begins.
All current steps share one setup pause (connect load + ammeter) before their loop.

This means both paths are calibrated:
- Target path: commanded setpoint versus actual measured output.
- Display path: PSU displayed value versus actual measured output.

## Calibration Formulas

For two calibration points the wizard fits a linear mapping:

```text
actual = slope × input + intercept

slope     = (actual_high - actual_low) / (input_high - input_low)
intercept = actual_low - slope × input_low
```

where `actual` is the external reference measurement (DMM / ammeter).

The correction direction **differs** between the TARGET and DISPLAY paths
because the SCALE register sits on opposite sides of the signal chain.

### TARGET (DAC) path

`input` is the commanded setpoint. The SCALE register amplifies the setpoint
before the DAC. If `slope > 1` the output overshoots, so we need less gain:

```text
new_scale  = old_scale / slope
Δoffset    = −intercept × new_scale / full_scale
new_offset = old_offset + Δoffset
```

### DISPLAY (ADC) path

displayed value smaller. To raise the display we must *reduce* OFFSET.
The firmware computes:

```text
displayed = (raw_adc − OFFSET) × SCALE / full_scale
```

The wizard does not have direct access to `raw_adc`, only to the displayed
values. To stabilise the DISPLAY fit it first records an explicit zero point
with the output OFF, then uses the current DISPLAY coefficients to reconstruct
approximate raw ADC values, and finally fits:

```text
actual = raw_adc × slope + intercept
```

The fitted line is converted back to register form as:

```text
new_scale  = slope × full_scale
new_offset = −intercept / slope
```

This avoids unstable feedback from fitting directly in displayed-volts space,
which is especially noisy near zero.

`full_scale` is the device channel maximum (max voltage or max current).
After writing registers 55..62, the tool writes `0x1501` to register `54` to
commit calibration to NVRAM, then reads back the values for verification.

## Memory Presets
Export all memory presets:

```bash
./riden-flashtool memory-export /dev/tty.usbserial-XXXX --file presets.json
./riden-flashtool memory-export /dev/tty.usbserial-XXXX --file ./presets/
```

Restore them later:

```bash
./riden-flashtool memory-import /dev/tty.usbserial-XXXX presets.json --yes
```

The JSON file stores `V`, `I`, `OVP`, and `OCP` in real units plus the source
model id so cross-device restores are explicit.

## RTC Sync
```bash
./riden-flashtool sync-time /dev/tty.usbserial-XXXX
```

The tool reads RTC registers 48..53, writes host time, then verifies the result.

## Register Map
```bash
./riden-flashtool register-map
```

This prints the documented Riden holding-register map along with the internal
variant table used by the tool.

## Troubleshooting
- If the PSU does not respond, make sure its interface mode is set to USB.
- Use the `/dev/tty.usbserial-...` device on macOS rather than `/dev/cu....`.
- If interactive calibration pauses are long, the tool now flushes and, if
  needed, reopens the serial port before the next Modbus transaction.
- If calibration does not survive a power cycle, check that the commit write to
  register 54 succeeded. `--verbose` prints the raw Modbus traffic.

## Advanced Calibration

### Calibration Mode: Incremental vs Absolute

The wizard supports two calibration modes:

**Incremental (default):**
Refines existing calibration coefficients. Best for improving already-calibrated
devices or making adjustments.

```bash
./riden-flashtool calibrate /dev/tty.usbserial-XXXX --wizard
# or explicitly:
./riden-flashtool calibrate /dev/tty.usbserial-XXXX --wizard --mode incremental
```

**Absolute:**
Calculates fresh calibration coefficients from scratch, independent of previous
values. Useful for completely recalibrating a device or starting fresh after
significant calibration drift.

```bash
./riden-flashtool calibrate /dev/tty.usbserial-XXXX --wizard --mode absolute
```
Example of values for a calibrated RD6024:
```
Final calibration registers:
  TARGET  V OFFSET 29
  TARGET  V SCALE  24723
  DISPLAY V OFFSET 19
  DISPLAY V SCALE  16226
  TARGET  I OFFSET 384
  TARGET  I SCALE  6226
  DISPLAY I OFFSET 85
  DISPLAY I SCALE  6590
```


### Firmware Flashing

Flash a firmware file (requires device in bootloader or will auto-switch):

```bash
./riden-flashtool flash /dev/tty.usbserial-XXXX firmware.bin
```

** ⚠️ Force mode (DANGEROUS - bypasses model checks):**

```bash
./riden-flashtool flash /dev/tty.usbserial-XXXX firmware.bin --force
```

**⚠️ CRITICAL WARNINGS:**
- **May permanently brick your device** if firmware is incompatible
- **No warranty or support** provided for forced operations
- **Use at your own risk** - you may render your device unusable
- **Only for advanced users** who understand the consequences

**Safer alternatives:**
- Wait for official support for your device model
- Contact the developer to request support for new models
- Use only firmware specifically designed for your exact device model

### 📄 Example Output
```bash
Serial port: /dev/ttyUSB0 (115200bps)
Firmware size: 109888 bytes
Check if device in bootloader... No
Found device: RD6006 (60062) v1.40
Rebooting to bootloader...
Device info (bootloader):
    Model: RD6006 (60062)
    Firmware: v1.40
    S/N: 000xxxxx
Updating firmware...b'OK'
Firmware update complete.
```

## 🆘 Recovery Mode
If device fails to boot after flashing:
1. **Manual bootloader entry**: Press/hold `ENTER` while powering on unit
2. Re-run flashtool with firmware file

### Custom Baud Rate

Override the default 115200 baud rate:

```bash
./riden-flashtool --speed 9600 list
./riden-flashtool --speed 9600 info /dev/tty.usbserial-XXXX
./riden-flashtool --speed 9600 flash /dev/tty.usbserial-XXXX firmware.bin
```

## Troubleshooting

**Device not responding:**
- Verify "Interface" setting is **USB** in PSU menu
- Connect directly to computer (avoid USB hubs)
- On Linux, ensure serial port permissions: `sudo usermod -aG dialout $USER`
- Use `/dev/tty.usbserial-...` on macOS rather than `/dev/cu....`

**Calibration not persistent:**
- Check that register 54 write succeeded (commit magic `0x1501`)
- Use `--verbose` to see raw Modbus traffic for debugging

**Calibration taking too long:**
- The tool now flushes and reopens the port automatically between interactive
  prompts to prevent buffer stale issues

**Failed firmware flashing:**
- Try again in bootloader mode (press/hold ENTER while powering on)

## License
MIT. See `LICENSE.txt`.
