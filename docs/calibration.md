# Calibrating the RuiDeng Riden RD60xx DC Power Supply

Before using an RD60xx device, verify the output voltage at a low point (e.g. 1 V) and near the device maximum, and check current limiting at a low current (e.g. 0.1 A / 5 V) with a multimeter.

If you observe a significant difference between the target or display values and your actual measurements, calibration is required.

## Introduction

The RD60xx has four independent calibration channels:
* PSU voltage output (TARGET V)
* PSU current output (TARGET I)
* Front-panel voltage display (DISPLAY V)
* Front-panel current display (DISPLAY I)

Each channel has two coefficients: **SCALE** (gain) and **OFFSET** (zero correction).

RuiDeng's firmware uses the terms "OUTPUT" for the PSU path and "BACK" for the display path, with coefficients named SCALE and ZERO. This tool uses clearer names: **TARGET** (instead of "OUTPUT"), **DISPLAY** (instead of "BACK"), and **OFFSET** (instead of "ZERO").

All four channels are calibrated independently. TARGET calibration requires an external precision voltmeter and ammeter. The DISPLAY channels are less accurate by design; once the TARGET path is calibrated, the DISPLAY can be aligned automatically using the trusted DAC as a reference — no external instruments needed.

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

`input` is the PSU-displayed value. The SCALE register amplifies the raw ADC reading before display. The firmware computes:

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



## Registers

Information about registers was taken from here - https://github.com/Baldanos/rd6006/blob/master/registers.md

| Register | Meaning                               | Name in this tool  |
| -------- | ------------------------------------- | ------------------ |
| 54       | Commit calibration registers to NVRAM |                    |
| 55       | Output Voltage Zero                   | TARGET  V OFFSET   |
| 56       | Output Voltage Scale                  | TARGET  V SCALE    |
| 57       | Back Voltage Zero                     | DISPLAY V OFFSET   |
| 58       | Back Voltage Scale                    | DISPLAY V SCALE    |
| 59       | Output Current Zero                   | TARGET  I OFFSET   |
| 60       | Output Current Scale                  | TARGET  I SCALE    |
| 61       | Back Current Zero                     | DISPLAY I OFFSET   |
| 62       | Back Current Scale                    | DISPLAY I SCALE    |

The software provides commands cal-export and cal-import for reading and writing calibration coefficients.
Before any changes, always save a backup with existing coefficients.
```
./riden-flashtool cal-export /dev/tty.usbserial-XXXX --file ./backups/
./riden-flashtool cal-export /dev/tty.usbserial-XXXX --file calibration.json
./riden-flashtool cal-import /dev/tty.usbserial-XXXX calibration.json
```

Also, you can do direct manipulation of coefficients with the command `calibrate` by default:
```
./riden-flashtool calibrate /dev/tty.usbserial-XXXX
```

This is described here — https://fdi.sk/posts/riden-cal/ — but is not recommended due to its complexity.

## Wizard Mode

The software provides a semi-automated calibration flow based on two measurement points per channel.
When you run `--wizard`, the tool prompts you to measure voltage and current at two setpoints with an external instrument and computes new calibration registers automatically.

Basic usage:
```bash
./riden-flashtool calibrate /dev/tty.usbserial-XXXX --wizard
```
Default points:
- Voltage: `1.0 V` and `min(30 V, 50 % of device max voltage)`.
- Current: `clamp(5 % of device max, 0.1 A, 0.3 A)` and `50 % of device max`.

You can specify custom calibration points by this way:

```bash
./riden-flashtool calibrate /dev/tty.usbserial-XXXX --wizard \
  --voltage-min 0.5 --voltage-max 20 \
  --current-min 0.05 --current-max 2
```

Also, while measuring current, you can use the keyboard buttons on the RD60xx device to adjust the voltage.
This may be needed when you don't have a shunt or resistor of a suitable value.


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

Calibration is an iterative process that refines the previous result with each run.
Repeat until the PSU output matches the commanded values.

> **Note:** When using the wizard, focus on calibrating the TARGET voltage and current accurately.
> The DISPLAY readings can be calibrated automatically afterwards — see the section below.


## Automatic calibration of display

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

| Mode    | Setpoints                               | Default threshold (per point)      | Max iterations |
| ------- | --------------------------------------- | ---------------------------------- | -------------- |
| voltage | 0.5, 1, 3, 3.3, 5, 9, 12, 24, `MAX_V`  | `max(1% × \|target\|, 0.01 V)`     | 10             |
| current | 0.1, 0.5, 1, 2, 5, 10, `MAX_I/2`       | `max(1% × \|target\|, 0.01 A)`     | 10             |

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

## Calibration Mode: Incremental vs Absolute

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
significant calibration drift. If the measurement was not accurate, this way can
break the device. Prefer to use **incremental** mode.

```bash
./riden-flashtool calibrate /dev/tty.usbserial-XXXX --wizard --mode absolute
```

## Known issues
* The device shows "Output fuse is damaged" at low voltage or current when you try to enable output, but the actual output measured by an external meter is not zero. This happens because the firmware uses the displayed value to detect current presence: if the DISPLAY calibration is wrong, the display reads zero while the actual output is not. Fix this by ensuring the DISPLAY calibration coefficients produce a non-zero reading at low values, then re-run the automatic DISPLAY calibration.

Example of values for a calibrated RD6024:
```
  TARGET  V OFFSET 29
  TARGET  V SCALE  24723
  DISPLAY V OFFSET 19
  DISPLAY V SCALE  16226
  TARGET  I OFFSET 384
  TARGET  I SCALE  6226
  DISPLAY I OFFSET 85
  DISPLAY I SCALE  6590
```
