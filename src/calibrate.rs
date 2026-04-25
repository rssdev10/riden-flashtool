// Riden RD60xx Firmware & Calibration Tool
// Licensed under the MIT License. See LICENSE.txt.
//
// Calibration, RTC sync and memory preset (M0..M9) management.
//
// References:
//   * https://fdi.sk/posts/riden-cal/
//   * https://github.com/simeonmiteff/cal-riden-psu/blob/master/calibrate.py
//   * https://github.com/Baldanos/rd6006/blob/master/registers.md
//
// The eight calibration registers (55..62) are presented here with user-facing
// terminology:
//
//   55  TARGET  V OFFSET  (DAC offset for the set-voltage path)
//   56  TARGET  V SCALE   (DAC slope  for the set-voltage path)
//   57  DISPLAY V OFFSET  (ADC offset for the display voltage path)
//   58  DISPLAY V SCALE   (ADC slope  for the display voltage path)
//   59  TARGET  I OFFSET  (DAC offset for the set-current path)
//   60  TARGET  I SCALE   (DAC slope  for the set-current path)
//   61  DISPLAY I OFFSET  (ADC offset for the display current path)
//   62  DISPLAY I SCALE   (ADC slope  for the display current path)
//
// Conceptually:  real_value = raw * scale + offset. OFFSET registers fix
// near-zero behaviour (V OFFSET around 0–1 V, I OFFSET at small currents),
// SCALE registers correct the slope at the high end of the range.
//
// Writing registers 55..62 alone changes the live calibration.  To make
// the change persistent across power cycles the magic value 0x1501 must
// be written to register 54.

use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Datelike, Local, TimeZone, Timelike};
use dialoguer::{theme::ColorfulTheme, Confirm, Input};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{self, BufReader, Write};
use std::path::Path;
use std::thread;
use std::time::Duration;

use crate::common::{reg, DeviceInfo, DeviceSpec, RidenDevice};

// ---------------------------------------------------------------------------
// Data model
// ---------------------------------------------------------------------------

pub const CAL_LABELS: [&str; 8] = [
    "TARGET  V OFFSET",
    "TARGET  V SCALE",
    "DISPLAY V OFFSET",
    "DISPLAY V SCALE",
    "TARGET  I OFFSET",
    "TARGET  I SCALE",
    "DISPLAY I OFFSET",
    "DISPLAY I SCALE",
];

/// Calibration mode: how new coefficients are calculated relative to existing values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalibrationMode {
    /// Incremental: apply corrections to existing calibration coefficients.
    /// This is the default, suitable for refinement.
    Incremental,
    /// Absolute: calculate fresh calibration coefficients from scratch,
    /// independent of previous values. Useful for starting over.
    Absolute,
}

impl Default for CalibrationMode {
    fn default() -> Self {
        CalibrationMode::Incremental
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct WizardPointOverrides {
    pub voltage_min: Option<f64>,
    pub voltage_max: Option<f64>,
    pub current_min: Option<f64>,
    pub current_max: Option<f64>,
    pub mode: Option<CalibrationMode>,
}

#[derive(Debug, Clone, Copy)]
struct WizardPoints {
    voltage_min: f64,
    voltage_max: f64,
    current_min: f64,
    current_max: f64,
}

#[derive(Debug, Clone, Copy)]
struct CalibrationSample {
    target_measured: f64,
    display_reported: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationFile {
    pub timestamp: DateTime<Local>,
    pub model: u16,
    pub model_name: String,
    pub serial: u32,
    pub firmware: f32,
    pub registers: CalibrationRegisters,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationRegisters {
    #[serde(alias = "output_v_zero")]
    pub target_v_offset: u16,
    #[serde(alias = "output_v_scale")]
    pub target_v_scale: u16,
    #[serde(alias = "back_v_zero")]
    pub display_v_offset: u16,
    #[serde(alias = "back_v_scale")]
    pub display_v_scale: u16,
    #[serde(alias = "output_i_zero")]
    pub target_i_offset: u16,
    #[serde(alias = "output_i_scale")]
    pub target_i_scale: u16,
    #[serde(alias = "back_i_zero")]
    pub display_i_offset: u16,
    #[serde(alias = "back_i_scale")]
    pub display_i_scale: u16,
}

impl CalibrationRegisters {
    pub fn from_slice(s: &[u16]) -> Result<Self> {
        if s.len() != 8 {
            bail!("Calibration block must be 8 registers, got {}", s.len());
        }
        Ok(Self {
            target_v_offset: s[0],
            target_v_scale: s[1],
            display_v_offset: s[2],
            display_v_scale: s[3],
            target_i_offset: s[4],
            target_i_scale: s[5],
            display_i_offset: s[6],
            display_i_scale: s[7],
        })
    }

    pub fn to_array(&self) -> [u16; 8] {
        [
            self.target_v_offset,
            self.target_v_scale,
            self.display_v_offset,
            self.display_v_scale,
            self.target_i_offset,
            self.target_i_scale,
            self.display_i_offset,
            self.display_i_scale,
        ]
    }
}

// ---------------------------------------------------------------------------
// Display & I/O helpers
// ---------------------------------------------------------------------------

fn print_registers(label: &str, regs: &[u16; 8]) {
    println!("{label}");
    for (name, value) in CAL_LABELS.iter().zip(regs.iter()) {
        println!("  {name:<16} {value}");
    }
}

fn read_cal(dev: &mut RidenDevice) -> Result<[u16; 8]> {
    let v = dev
        .modbus
        .read_registers(reg::CAL_FIRST, 8)
        .context("failed to read calibration registers")?;
    let arr: [u16; 8] = v.as_slice().try_into().expect("expected 8 registers");
    Ok(arr)
}

fn write_cal(dev: &mut RidenDevice, regs: &[u16; 8]) -> Result<()> {
    dev.set_keypad_lock(true).ok();
    // Write each register individually, like the vendor software does. Some
    // firmwares dislike the multi-write (0x10) for the calibration block.
    for (i, value) in regs.iter().enumerate() {
        let addr = reg::CAL_FIRST + i as u16;
        println!("  writing {addr} = {value}");
        dev.modbus.write_register(addr, *value)?;
    }
    println!(
        "  committing to NVRAM (reg 54 = 0x{:04X})",
        reg::CAL_COMMIT_MAGIC
    );
    dev.modbus
        .write_register(reg::CAL_COMMIT, reg::CAL_COMMIT_MAGIC)?;
    dev.set_keypad_lock(false).ok();
    Ok(())
}

fn dated_filename(model_name: &str, kind: &str) -> String {
    let now = Local::now();
    format!(
        "{}-{}-{}.json",
        kind,
        model_name,
        now.format("%Y%m%d-%H%M%S")
    )
}

fn save_calibration_json(path: &Path, info: &DeviceInfo, regs: &[u16; 8]) -> Result<()> {
    let file = CalibrationFile {
        timestamp: Local::now(),
        model: info.model,
        model_name: info.name(),
        serial: info.serial,
        firmware: info.fw_version,
        registers: CalibrationRegisters::from_slice(regs)?,
    };
    let mut f = File::create(path).with_context(|| format!("create {}", path.display()))?;
    serde_json::to_writer_pretty(&mut f, &file)?;
    writeln!(f).ok();
    println!("Saved calibration to {}", path.display());
    Ok(())
}

fn load_calibration_json(path: &Path) -> Result<CalibrationFile> {
    let f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let cal: CalibrationFile = serde_json::from_reader(BufReader::new(f))?;
    Ok(cal)
}

// ---------------------------------------------------------------------------
// Top-level command surface
// ---------------------------------------------------------------------------

/// Read and print the current calibration registers. Optionally export
/// them to a JSON file (the path may be a directory or a file name).
pub fn cmd_show(dev: &mut RidenDevice, info: &DeviceInfo, export: Option<&Path>) -> Result<()> {
    let regs = read_cal(dev)?;
    print_registers("Current calibration registers:", &regs);

    if let Some(path) = export {
        let target = if path.is_dir() {
            path.join(dated_filename(&info.name(), "calibration"))
        } else {
            path.to_path_buf()
        };
        save_calibration_json(&target, info, &regs)?;
    }
    Ok(())
}

/// Restore calibration registers from a JSON file (non-interactive).
pub fn cmd_import(
    dev: &mut RidenDevice,
    info: &DeviceInfo,
    path: &Path,
    assume_yes: bool,
) -> Result<()> {
    let cal = load_calibration_json(path)?;
    println!(
        "Loaded calibration snapshot taken {} for {} ({}) S/N {}",
        cal.timestamp.format("%Y-%m-%d %H:%M:%S"),
        cal.model_name,
        cal.model,
        cal.serial
    );
    if cal.model != info.model {
        eprintln!(
            "⚠️  Model mismatch: file is for {} ({}), connected device is {} ({}).",
            cal.model_name,
            cal.model,
            info.name(),
            info.model
        );
        if !assume_yes && !confirm("Continue anyway?", false)? {
            bail!("Aborted by user");
        }
    }
    let regs = cal.registers.to_array();
    print_registers("Registers to be written:", &regs);

    if !assume_yes
        && !confirm(
            "Write these calibration registers and commit to NVRAM?",
            false,
        )?
    {
        bail!("Aborted by user");
    }

    println!("Writing calibration registers:");
    write_cal(dev, &regs)?;

    let read_back = read_cal(dev)?;
    print_registers("Read-back:", &read_back);
    if read_back != regs {
        bail!("Read-back does not match what was written.");
    }
    println!("✅ Calibration restored successfully.");
    Ok(())
}

/// Interactive calibration. Two modes:
///   * `wizard = false` (default) — show each register, edit by hand
///     (matches the original cal-riden-psu Python flow with extended
///     warnings and explanations).
///   * `wizard = true` — two-point measurement assistant. The tool sets
///     V/I setpoints, asks the user for TARGET readings from a trusted
///     reference instrument, reads DISPLAY values from the PSU, and computes
///     corrected SCALE/OFFSET values.
pub fn cmd_calibrate(
    dev: &mut RidenDevice,
    info: &DeviceInfo,
    wizard: bool,
    wizard_points: WizardPointOverrides,
    backup_dir: Option<&Path>,
) -> Result<()> {
    let cal_mode = wizard_points.mode.unwrap_or_default();
    print_warning_banner();
    if !confirm(
        "Have you DISCONNECTED any load from the output and read the warning above?",
        false,
    )? {
        bail!("Aborted by user");
    }

    let regs = read_cal(dev)?;
    print_registers("Current calibration registers:", &regs);

    // Always make a timestamped backup before touching anything.
    let backup_dir = backup_dir.unwrap_or_else(|| Path::new("."));
    let backup_path = backup_dir.join(dated_filename(&info.name(), "calibration-backup"));
    save_calibration_json(&backup_path, info, &regs)?;

    let new_regs = if wizard {
        wizard_calibrate(dev, info, &regs, wizard_points, cal_mode)?
    } else {
        manual_edit(&regs)?
    };

    if new_regs == regs {
        println!("No changes; nothing to write.");
        return Ok(());
    }

    print_registers("\nNew calibration registers:", &new_regs);
    if !confirm("Write these values and commit to NVRAM?", false)? {
        bail!("Aborted by user");
    }

    println!("\nWriting new calibration registers:");
    write_cal(dev, &new_regs)?;

    println!("\nReading back new calibration registers:");
    let read_back = read_cal(dev)?;
    print_registers("Read-back:", &read_back);
    if read_back != new_regs {
        bail!("Read-back differs from written values.");
    }
    println!("✅ New registers were written successfully.");
    Ok(())
}

fn print_warning_banner() {
    println!();
    println!("=== Riden calibration ===");
    println!();
    println!("⚠️  Disconnect any load from the power supply before running this");
    println!("   procedure. The script will read the current calibration registers,");
    println!("   prompt you to enter new values (or press Enter to keep the current");
    println!("   values), then write them back and read them again to confirm.");
    println!();
    println!("Calibration model:  real_value = raw * SCALE + OFFSET");
    println!("  V OFFSET → corrects near-zero voltage (around 0–1 V).");
    println!("  V SCALE → corrects high voltage (e.g. 30–50 V).");
    println!("  I OFFSET → corrects near-zero current (around 0.1 A).");
    println!("  I SCALE → corrects high current (≈ 50 % of the device maximum).");
    println!();
    println!("⚠️  Wrong values can damage your DUTs. Have a trusted DMM (and an");
    println!("   ammeter or trusted electronic load) ready for reference.");
    println!();
}

fn manual_edit(current: &[u16; 8]) -> Result<[u16; 8]> {
    println!("\nEnter new calibration registers (press Enter to keep the current value):");
    let mut new_regs = *current;
    for (i, label) in CAL_LABELS.iter().enumerate() {
        let value: String = Input::with_theme(&ColorfulTheme::default())
            .with_prompt(format!("{label:<16} [{}]", current[i]))
            .allow_empty(true)
            .interact_text()?;
        let trimmed = value.trim();
        if trimmed.is_empty() {
            continue;
        }
        match trimmed.parse::<u16>() {
            Ok(v) => new_regs[i] = v,
            Err(_) => {
                eprintln!("  '{trimmed}' is not a valid u16, keeping {}.", current[i]);
            }
        }
    }
    Ok(new_regs)
}

/// Two-point interactive calibration wizard.
///
/// Four steps (low-V, high-V, low-I, high-I). At each step the tool:
///   1. Sets the PSU setpoints via Modbus (output stays OFF).
///   2. Instructs the user to press the physical ON button.
///   3. Collects both the externally measured target value and the PSU's own
///      display reading.
///   4. Turns the output OFF via software.
///
/// New SCALE and OFFSET register values are derived by two-point linear
/// regression:
///   * target path  : actual output vs commanded setpoint
///   * display path : actual output vs value shown on the PSU display
fn wizard_calibrate(
    dev: &mut RidenDevice,
    info: &DeviceInfo,
    current: &[u16; 8],
    overrides: WizardPointOverrides,
    mode: CalibrationMode,
) -> Result<[u16; 8]> {
    let spec = info.spec.ok_or_else(|| {
        anyhow!("The wizard requires a known device model. Use `calibrate` (without --wizard) to edit registers directly.")
    })?;

    dev.set_output(false).ok();
    dev.set_over_voltage_protection(spec.max_voltage, spec)?;
    dev.set_over_current_protection(spec.max_current, spec)?;

    let points = resolve_wizard_points(spec, overrides)?;

    println!();
    println!("The wizard takes 4 measurements (2 voltage, 2 current).");
    println!("Low points (steps 1 & 3): the DISPLAY value is captured automatically");
    println!("  with the output off — you only need to type the TARGET reading after");
    println!("  pressing ON.");
    println!("High points (steps 2 & 4): you enter both TARGET and DISPLAY as usual.");
    println!();
    println!("Required equipment:");
    println!("  • Trusted DMM for voltage steps (steps 1 & 2)");
    println!("  • Electronic load / resistor + ammeter for current steps (3 & 4)");
    println!();
    let mode_name = match mode {
        CalibrationMode::Incremental => "incremental (refine existing calibration)",
        CalibrationMode::Absolute => "absolute (fresh start)",
    };
    println!("Calibration mode: {}", mode_name);
    println!();
    println!("Calibration points:");
    println!(
        "  Voltage: {:.3} V and {:.3} V",
        points.voltage_min, points.voltage_max
    );
    println!(
        "  Current: {:.3} A and {:.3} A",
        points.current_min, points.current_max
    );

    // -----------------------------------------------------------------------
    // STEP 1 — Voltage low point
    // -----------------------------------------------------------------------
    step_header(
        1,
        4,
        &format!("Voltage low point  ({:.2} V)", points.voltage_min),
    );
    println!(" 1. Connect a trusted DMM directly across the OUTPUT terminals.");
    println!(" 2. Disconnect any load from the output terminals.");
    pause(" → Press Enter when ready... ")?;

    reconnect_after_prompt(dev)?;
    dev.set_keypad_lock(false).ok();
    dev.set_current(0.1, spec)
        .context("failed to set current limit")?;
    dev.set_voltage(points.voltage_min, spec)
        .context("failed to set voltage")?;
    dev.set_output(false).ok();
    println!();
    println!(
        "   PSU configured: {:.2} V / 0.10 A — output is OFF.",
        points.voltage_min
    );
    println!("   ▶ Press the ON button on the PSU front panel.");
    println!("     Allow ~2 s for the output to stabilise, then read your DMM.");
    let v1_target = ask_float(&format!(
        "   actual TARGET voltage from DMM (V)  [{:.2} V expected]",
        points.voltage_min
    ))?;
    confirm_target_sample_is_plausible("voltage", points.voltage_min, v1_target, "V")?;
    // Auto-capture DISPLAY V *now* (output ON, low setpoint), so the DISPLAY
    // anchor is at the lowest commanded voltage rather than at zero with the
    // output disabled. This matches the auto-display-voltage sweep, where
    // every sample is taken with the output active.
    reconnect_after_prompt(dev)?;
    let display_v_low = dev
        .read_voltage_display(spec)
        .context("failed to read DISPLAY voltage at low setpoint")?;
    println!(
        "   Auto-captured DISPLAY voltage (output ON, {:.2} V setpoint): {:.3} V",
        points.voltage_min, display_v_low
    );
    let v1 = CalibrationSample {
        target_measured: v1_target,
        display_reported: display_v_low,
    };

    reconnect_after_prompt(dev)?;
    dev.set_output(false).ok();
    println!("   Output OFF.");

    // -----------------------------------------------------------------------
    // STEP 2 — Voltage high point
    // -----------------------------------------------------------------------
    step_header(
        2,
        4,
        &format!(
            "Voltage high point ({:.2} V)  ⚠️  HIGH VOLTAGE",
            points.voltage_max
        ),
    );
    println!(
        " ⚠️  The output will be set to {:.1} V.",
        points.voltage_max
    );
    println!("    Ensure DMM probe leads are insulated and secure.");
    println!("    Keep clear of the terminals during measurement.");
    pause(" → Press Enter when ready... ")?;

    reconnect_after_prompt(dev)?;
    dev.set_voltage(points.voltage_max, spec)
        .context("failed to set voltage")?;
    println!();
    println!(
        "   PSU configured: {:.2} V / 0.10 A — output is OFF.",
        points.voltage_max
    );
    println!("   ▶ Press the ON button.");
    println!(
        "   ⚠️  {:.1} V is now live — keep hands away from the terminals!",
        points.voltage_max
    );
    println!("     Allow ~2 s to stabilise, then read your DMM.");
    let v2 = ask_voltage_sample(
        dev,
        spec,
        &format!(
            "actual TARGET voltage from DMM (V)  [{:.2} V expected]",
            points.voltage_max
        ),
    )?;

    reconnect_after_prompt(dev)?;
    dev.set_output(false).ok();
    dev.set_voltage(0.0, spec).ok();
    println!("   Output OFF.");

    // -----------------------------------------------------------------------
    // STEP 3 — Current low point
    // -----------------------------------------------------------------------
    step_header(
        3,
        4,
        &format!("Current low point  ({:.2} A)", points.current_min),
    );
    println!(" 1. Disconnect the DMM leads from the output terminals.");
    println!(" 2. Connect a load (electronic load or a suitable resistor)");
    println!("    rated for at least {:.1} A @ 12 V.", points.current_max);
    println!(" 3. Connect an external ammeter IN SERIES with the load,");
    println!("    or rely on a trusted electronic-load current read-back.");
    println!("    Note: resistor nominal value alone is not accurate enough.");
    pause(" → Press Enter when ready... ")?;

    reconnect_after_prompt(dev)?;
    dev.set_voltage(5.0, spec)
        .context("failed to set voltage")?;
    dev.set_current(points.current_min, spec)
        .context("failed to set current")?;
    dev.set_output(false).ok();
    println!();
    println!(
        "   PSU configured: 5.00 V / {:.2} A — output is OFF.",
        points.current_min
    );
    println!("   ▶ Press the ON button.");
    println!(
        "     Adjust the load to draw ≈ {:.2} A, allow stabilisation,",
        points.current_min
    );
    println!("     then read your ammeter.");
    let i1_target = ask_float(&format!(
        "   actual TARGET current from ammeter (A)  [{:.2} A expected]",
        points.current_min
    ))?;
    confirm_target_sample_is_plausible("current", points.current_min, i1_target, "A")?;
    // Auto-capture DISPLAY I *now* (output ON, low setpoint).
    reconnect_after_prompt(dev)?;
    let display_i_low = dev
        .read_current_display(spec)
        .context("failed to read DISPLAY current at low setpoint")?;
    println!(
        "   Auto-captured DISPLAY current (output ON, {:.2} A setpoint): {:.3} A",
        points.current_min, display_i_low
    );
    let i1 = CalibrationSample {
        target_measured: i1_target,
        display_reported: display_i_low,
    };

    reconnect_after_prompt(dev)?;
    dev.set_output(false).ok();
    println!("   Output OFF.");

    // -----------------------------------------------------------------------
    // STEP 4 — Current high point
    // -----------------------------------------------------------------------
    step_header(
        4,
        4,
        &format!("Current high point ({:.2} A)", points.current_max),
    );
    println!(
        " ⚠️  Load must be rated for {:.1} A continuously.",
        points.current_max
    );
    println!("    Verify that all wiring is adequately rated.");
    pause(" → Press Enter when ready... ")?;

    reconnect_after_prompt(dev)?;
    dev.set_voltage(12.0, spec)
        .context("failed to set voltage")?;
    dev.set_current(points.current_max, spec)
        .context("failed to set current")?;
    println!();
    println!(
        "   PSU configured: 12.00 V / {:.2} A — output is OFF.",
        points.current_max
    );
    println!("   ▶ Press the ON button.");
    println!(
        "     Adjust load to draw ≈ {:.2} A, allow stabilisation,",
        points.current_max
    );
    println!("     then read your ammeter.");
    let i2 = ask_current_sample(
        dev,
        spec,
        &format!(
            "actual TARGET current from ammeter (A)  [{:.2} A expected]",
            points.current_max
        ),
    )?;

    reconnect_after_prompt(dev)?;
    dev.set_output(false).ok();
    dev.set_voltage(5.0, spec).ok();
    dev.set_current(0.5, spec).ok();
    println!("   Output OFF.");

    // -----------------------------------------------------------------------
    // Validate inputs
    // -----------------------------------------------------------------------
    // TARGET values (user-typed from reference instrument) must be positive.
    // Low DISPLAY values are auto-captured at the low setpoint with output ON.
    for (val, name) in &[
        (v1.target_measured, "V target low"),
        (v2.target_measured, "V target high"),
        (v2.display_reported, "V display high"),
        (i1.target_measured, "I target low"),
        (i2.target_measured, "I target high"),
        (i2.display_reported, "I display high"),
    ] {
        if *val <= 0.0 {
            bail!("{name} measurement must be positive.");
        }
    }
    // Low display values can legally be 0 (output was off when captured).
    if v1.display_reported < 0.0 {
        bail!("V display low must be ≥ 0.");
    }
    if i1.display_reported < 0.0 {
        bail!("I display low must be ≥ 0.");
    }
    if (v2.target_measured - v1.target_measured).abs() < 0.01 {
        bail!(
            "The two TARGET voltage measurements are too close ({:.4} ≈ {:.4}). Check your setup.",
            v1.target_measured,
            v2.target_measured
        );
    }
    if (v2.display_reported - v1.display_reported).abs() < 0.01 {
        bail!("The two DISPLAY voltage readings are too close ({:.4} ≈ {:.4}). Check the display inputs.", v1.display_reported, v2.display_reported);
    }
    if (i2.target_measured - i1.target_measured).abs() < 0.005 {
        bail!(
            "The two TARGET current measurements are too close ({:.4} ≈ {:.4}). Check your setup.",
            i1.target_measured,
            i2.target_measured
        );
    }
    if (i2.display_reported - i1.display_reported).abs() < 0.005 {
        bail!("The two DISPLAY current readings are too close ({:.4} ≈ {:.4}). Check the display inputs.", i1.display_reported, i2.display_reported);
    }

    // -----------------------------------------------------------------------
    // Compute new registers
    //
    // TARGET path uses two_point_correction(), which assumes the firmware
    // applies SCALE_DAC to the *commanded* setpoint:
    //     dac_value = commanded * SCALE_DAC / D + OFFSET_DAC
    //     => actual_output ∝ SCALE_DAC for fixed commanded
    // so to compensate for `actual = slope * commanded + intercept` we DIVIDE:
    //     new_SCALE_DAC = old_SCALE_DAC / slope.
    //
    // DISPLAY path uses fit_display_registers(), which assumes the firmware
    // applies SCALE_ADC to the *raw ADC* reading:
    //     displayed = (raw - OFFSET_ADC) * SCALE_ADC / D
    //     => displayed ∝ SCALE_ADC for fixed raw
    // The wizard regression for DISPLAY fits `actual = slope * displayed +
    // intercept`, i.e. slope = actual/displayed. To make `displayed` move
    // toward `actual` we want displayed scaled by `slope`, which means SCALE
    // is MULTIPLIED, not divided:
    //     new_SCALE_ADC = slope * old_SCALE_ADC.
    // The OFFSET correction also differs: a 1-LSB OFFSET change shifts the
    // raw ADC by 1 LSB which is ~ 1 / scale_factor display-units (= 0.01 V
    // on a 2-decimal model), NOT ~ 1 / max_voltage. Using max_voltage in the
    // OFFSET formula — as two_point_correction does — makes one OFFSET LSB
    // = ~1 V, so the integer OFFSET essentially never changes and a constant
    // display offset never gets removed.
    let target_v_slope =
        (v2.target_measured - v1.target_measured) / (points.voltage_max - points.voltage_min);
    let target_v_intercept = v1.target_measured - target_v_slope * points.voltage_min;
    let display_v_slope =
        (v2.target_measured - v1.target_measured) / (v2.display_reported - v1.display_reported);
    let display_v_intercept = v1.target_measured - display_v_slope * v1.display_reported;
    let target_i_slope =
        (i2.target_measured - i1.target_measured) / (points.current_max - points.current_min);
    let target_i_intercept = i1.target_measured - target_i_slope * points.current_min;
    let display_i_slope =
        (i2.target_measured - i1.target_measured) / (i2.display_reported - i1.display_reported);
    let display_i_intercept = i1.target_measured - display_i_slope * i1.display_reported;

    // In absolute mode the starting point is a neutral identity transform
    // (scale = 10000, offset = 0) instead of the device's current registers.
    const NEUTRAL_SCALE: u16 = 10000;
    const NEUTRAL_OFFSET: u16 = 0;
    let base = |scale_idx: usize, offset_idx: usize| -> (u16, u16) {
        match mode {
            CalibrationMode::Incremental => (current[scale_idx], current[offset_idx]),
            CalibrationMode::Absolute => (NEUTRAL_SCALE, NEUTRAL_OFFSET),
        }
    };

    let (base_tv_scale, base_tv_offset) = base(1, 0);
    let (new_target_v_scale, new_target_v_offset) = two_point_correction(
        base_tv_scale, base_tv_offset,
        points.voltage_min, v1.target_measured,
        points.voltage_max, v2.target_measured,
        spec.max_voltage,
    );
    let (base_dv_scale, base_dv_offset) = base(3, 2);
    // DISPLAY uses the same iterative fit as `--auto-display-voltage` so the
    // SCALE direction and OFFSET resolution are correct. With only two points
    // the regression degenerates to an exact line through them.
    let dv_samples = [
        DisplayFitSample { actual: v1.target_measured, display: v1.display_reported },
        DisplayFitSample { actual: v2.target_measured, display: v2.display_reported },
    ];
    let (new_display_v_scale, new_display_v_offset) = fit_display_registers(
        &dv_samples, base_dv_offset, base_dv_scale, spec.voltage_decimals,
    )?;
    let (base_ti_scale, base_ti_offset) = base(5, 4);
    let (new_target_i_scale, new_target_i_offset) = two_point_correction(
        base_ti_scale, base_ti_offset,
        points.current_min, i1.target_measured,
        points.current_max, i2.target_measured,
        spec.max_current,
    );
    let (base_di_scale, base_di_offset) = base(7, 6);
    let di_samples = [
        DisplayFitSample { actual: i1.target_measured, display: i1.display_reported },
        DisplayFitSample { actual: i2.target_measured, display: i2.display_reported },
    ];
    let (new_display_i_scale, new_display_i_offset) = fit_display_registers(
        &di_samples, base_di_offset, base_di_scale, spec.current_decimals,
    )?;

    println!();
    println!("Computed linear corrections:");
    println!("  TARGET voltage : slope {target_v_slope:+.6}  intercept {target_v_intercept:+.4} V");
    println!(
        "                   TARGET  V SCALE : {} → {}   TARGET  V OFFSET : {} → {}",
        current[1], new_target_v_scale, current[0], new_target_v_offset
    );
    println!(
        "  DISPLAY voltage: slope {display_v_slope:+.6}  intercept {display_v_intercept:+.4} V"
    );
    println!(
        "                   DISPLAY V SCALE : {} → {}   DISPLAY V OFFSET : {} → {}",
        current[3], new_display_v_scale, current[2], new_display_v_offset
    );
    println!("  TARGET current : slope {target_i_slope:+.6}  intercept {target_i_intercept:+.4} A");
    println!(
        "                   TARGET  I SCALE : {} → {}   TARGET  I OFFSET : {} → {}",
        current[5], new_target_i_scale, current[4], new_target_i_offset
    );
    println!(
        "  DISPLAY current: slope {display_i_slope:+.6}  intercept {display_i_intercept:+.4} A"
    );
    println!(
        "                   DISPLAY I SCALE : {} → {}   DISPLAY I OFFSET : {} → {}",
        current[7], new_display_i_scale, current[6], new_display_i_offset
    );

    Ok([
        new_target_v_offset,
        new_target_v_scale,
        new_display_v_offset,
        new_display_v_scale,
        new_target_i_offset,
        new_target_i_scale,
        new_display_i_offset,
        new_display_i_scale,
    ])
}

fn pick_voltage_points(spec: &DeviceSpec) -> (f64, f64) {
    // Low: 1 V is well above zero but safe.
    // High: 50 % of full range, capped at 30 V (Riden factory recommendation).
    let high = (spec.max_voltage * 0.5).min(30.0);
    (1.0, high)
}

fn pick_current_points(spec: &DeviceSpec) -> (f64, f64) {
    // Low: 0.1 A — measurable but safe.
    // High: 50 % of device maximum (at least 0.5 A).
    let high = (spec.max_current * 0.5).max(0.5);
    (0.1, high)
}

fn resolve_wizard_points(
    spec: &DeviceSpec,
    overrides: WizardPointOverrides,
) -> Result<WizardPoints> {
    let (default_voltage_min, default_voltage_max) = pick_voltage_points(spec);
    let (default_current_min, default_current_max) = pick_current_points(spec);

    let points = WizardPoints {
        voltage_min: overrides.voltage_min.unwrap_or(default_voltage_min),
        voltage_max: overrides.voltage_max.unwrap_or(default_voltage_max),
        current_min: overrides.current_min.unwrap_or(default_current_min),
        current_max: overrides.current_max.unwrap_or(default_current_max),
    };

    if points.voltage_min <= 0.0 || points.voltage_max <= 0.0 {
        bail!("Voltage calibration points must be positive.");
    }
    if points.current_min <= 0.0 || points.current_max <= 0.0 {
        bail!("Current calibration points must be positive.");
    }
    if points.voltage_min >= points.voltage_max {
        bail!("Voltage min must be less than voltage max.");
    }
    if points.current_min >= points.current_max {
        bail!("Current min must be less than current max.");
    }
    if points.voltage_max > spec.max_voltage {
        bail!(
            "Voltage max {:.3} V exceeds the {} limit of {:.3} V.",
            points.voltage_max,
            spec.name,
            spec.max_voltage
        );
    }
    if points.current_max > spec.max_current {
        bail!(
            "Current max {:.3} A exceeds the {} limit of {:.3} A.",
            points.current_max,
            spec.name,
            spec.max_current
        );
    }

    Ok(points)
}

// ---------------------------------------------------------------------------
// Wizard UI helpers
// ---------------------------------------------------------------------------

/// Print a section separator with a step title.
fn step_header(n: u8, total: u8, title: &str) {
    println!();
    println!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
    println!(" STEP {n}/{total} — {title}");
    println!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
}

/// Wait for the user to press Enter (no Y/N, just acknowledgement).
fn pause(prompt: &str) -> Result<()> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut s = String::new();
    io::stdin().read_line(&mut s)?;
    Ok(())
}

/// Prompt for a positive floating-point measurement.
fn ask_float(prompt: &str) -> Result<f64> {
    loop {
        let s: String = Input::with_theme(&ColorfulTheme::default())
            .with_prompt(prompt)
            .interact_text()?;
        match s.trim().parse::<f64>() {
            Ok(v) if v > 0.0 => return Ok(v),
            Ok(_) => eprintln!("  Value must be positive, try again."),
            Err(_) => eprintln!("  '{}' is not a valid number, try again.", s.trim()),
        }
    }
}

fn ask_display_value(prompt: &str, auto_value: f64, unit: &str) -> Result<f64> {
    loop {
        let typed: String = Input::with_theme(&ColorfulTheme::default())
            .with_prompt(format!("{prompt} [Enter=keep {:.3} {unit}]", auto_value))
            .allow_empty(true)
            .interact_text()?;
        let trimmed = typed.trim();
        if trimmed.is_empty() {
            return Ok(auto_value);
        }
        match trimmed.parse::<f64>() {
            Ok(v) if v > 0.0 => return Ok(v),
            Ok(_) => eprintln!("  Value must be positive, try again."),
            Err(_) => eprintln!("  '{}' is not a valid number, try again.", trimmed),
        }
    }
}

fn ask_voltage_sample(
    dev: &mut RidenDevice,
    spec: &DeviceSpec,
    target_prompt: &str,
) -> Result<CalibrationSample> {
    let target_measured = ask_float(&format!("   {target_prompt}"))?;
    // pause(" → Press Enter to read the PSU DISPLAY voltage via Modbus... ")?;
    reconnect_after_prompt(dev)?;
    let auto_value = dev
        .read_voltage_display(spec)
        .context("failed to read DISPLAY voltage from PSU")?;
    println!(
        "   PSU DISPLAY voltage read via Modbus: {:.3} V",
        auto_value
    );
    let display_reported = ask_display_value(
        "   Confirm DISPLAY voltage or type a corrected value (V)",
        auto_value,
        "V",
    )?;
    Ok(CalibrationSample {
        target_measured,
        display_reported,
    })
}

fn ask_current_sample(
    dev: &mut RidenDevice,
    spec: &DeviceSpec,
    target_prompt: &str,
) -> Result<CalibrationSample> {
    let target_measured = ask_float(&format!("   {target_prompt}"))?;
    // pause(" → Press Enter to read the PSU DISPLAY current via Modbus... ")?;
    reconnect_after_prompt(dev)?;
    let auto_value = dev
        .read_current_display(spec)
        .context("failed to read DISPLAY current from PSU")?;
    println!(
        "   PSU DISPLAY current read via Modbus: {:.3} A",
        auto_value
    );
    let display_reported = ask_display_value(
        "   Confirm DISPLAY current or type a corrected value (A)",
        auto_value,
        "A",
    )?;
    Ok(CalibrationSample {
        target_measured,
        display_reported,
    })
}

/// Warn the user if a typed TARGET measurement is suspiciously far from the
/// commanded setpoint (ratio outside 0.5..1.5).  Requires confirmation to
/// continue.  A mismatch usually means the load was not adjusted, the
/// decimal point was misread, or the wiring is wrong.
fn confirm_target_sample_is_plausible(
    quantity: &str,
    expected: f64,
    measured: f64,
    unit: &str,
) -> Result<()> {
    let ratio = measured / expected;
    if (0.5..=1.5).contains(&ratio) {
        return Ok(());
    }
    eprintln!(
        "  Warning: measured TARGET {quantity} {:.3} {unit} is far from the commanded {:.3} {unit}.",
        measured, expected
    );
    eprintln!(
        "  This usually means the load is not adjusted yet, the decimal point was mistyped, or the setup is wrong."
    );
    if !confirm("  Continue with this sample anyway?", false)? {
        bail!("Re-run this calibration step after adjusting the setup to match the expected {quantity}.");
    }
    Ok(())
}

/// Flush the serial input buffer and, if a quick ping fails, reopen the port.
/// Call this after every interactive pause before any Modbus operation.
fn reconnect_after_prompt(dev: &mut RidenDevice) -> Result<()> {
    dev.flush_input();
    // Quick probe to verify the link is still up.
    if dev.modbus.read_registers(reg::ID, 1).is_err() {
        eprintln!("  Serial link appears stale — reconnecting...");
        dev.reopen()?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Two-point linear calibration — maths
// ---------------------------------------------------------------------------
//
// Given two (input, actual-output) pairs the transfer function is:
//
//   actual = slope × input + intercept
//
// We invert this so that after applying the new registers the device output
// matches the setpoint.
//
// SCALE register correction (gain):
//   new_scale = old_scale / slope
//
// OFFSET register correction:
//   The OFFSET register shifts the physical output by
//   delta_V = delta_OFFSET × V_max / SCALE.
//   Therefore: delta_OFFSET = −intercept × new_scale / V_max
//   new_offset = old_offset + delta_OFFSET
//
// Incremental mode: old_scale/old_offset are the current device registers.
// Absolute mode:    old_scale = 10000 (neutral 1.0x), old_offset = 0,
//                  so the result is independent of prior calibration.
//
// The same formula is used for both TARGET (DAC) and DISPLAY (ADC) pairs,
// but their input domains differ:
//   * TARGET  path uses commanded setpoints as the input axis.
//   * DISPLAY path uses displayed values as the input axis.
//
// IMPORTANT: this helper is **only correct for the TARGET (DAC) path**.
// The firmware applies SCALE_DAC to the *commanded setpoint*, so making the
// output smaller requires a smaller SCALE_DAC, hence `old / slope`. The
// DISPLAY path inverts the role of SCALE (it multiplies the *raw ADC* before
// reaching the user) and needs `slope * old`. For DISPLAY use
// `fit_display_registers()` instead. Using this function on a DISPLAY pair
// scales SCALE in the wrong direction and uses `full_scale = max_voltage`
// (instead of `10^decimals`) for OFFSET, which makes one OFFSET LSB worth
// ~1 V \u2014 too coarse to ever remove a constant display offset.

fn two_point_correction(
    old_scale: u16,
    old_offset: u16,
    input_low: f64,
    actual_low: f64,
    input_high: f64,
    actual_high: f64,
    full_scale: f64,
) -> (u16, u16) {
    let slope = (actual_high - actual_low) / (input_high - input_low);
    let intercept = actual_low - slope * input_low;

    let new_scale = scale_u16(old_scale as f64 / slope);
    let delta_offset = (-intercept * new_scale as f64 / full_scale).round() as i32;
    let new_offset = clamp_u16(old_offset as i32 + delta_offset);
    (new_scale, new_offset)
}

fn scale_u16(v: f64) -> u16 {
    if v < 0.0 {
        0
    } else if v > u16::MAX as f64 {
        u16::MAX
    } else {
        v.round() as u16
    }
}

fn clamp_u16(v: i32) -> u16 {
    v.clamp(0, u16::MAX as i32) as u16
}

fn confirm(prompt: &str, default: bool) -> Result<bool> {
    Ok(Confirm::with_theme(&ColorfulTheme::default())
        .with_prompt(prompt)
        .default(default)
        .interact()?)
}

// ---------------------------------------------------------------------------
// Automatic display-only calibration
// ---------------------------------------------------------------------------
//
// The TARGET (DAC) path can be calibrated against an external DMM very
// accurately. Once the DAC is trusted, the DISPLAY (ADC) path can be
// calibrated *without* any external instrument by sweeping a set of TARGET
// setpoints, recording what the PSU display reports, and fitting new DISPLAY
// SCALE / OFFSET registers in the raw-ADC domain.
//
// This module implements two iterative auto-calibration commands:
//   * cmd_auto_display_voltage — open-circuit voltage sweep
//   * cmd_auto_display_current — short-circuit current sweep (CC mode)
//
// Common iteration loop:
//   1. measure (target, display) pairs at output-off and at every setpoint;
//   2. fit new DISPLAY registers using a raw-domain least-squares model;
//   3. write only the two relevant DISPLAY registers + commit (0x1501);
//   4. re-measure and check max abs error;
//   5. repeat up to `max_iterations` until error < threshold.
//
// We never touch TARGET registers in these modes.
//
// The Riden firmware can transiently raise a "Fuse damaged" condition when
// the display reads an absurd low value during calibration. While the alarm
// is active the unit ignores Modbus traffic. modbus_retry() reopens the port
// and retries with a small back-off so the loop can continue.

const FUSE_RECOVERY_DELAY: Duration = Duration::from_millis(2000);
const MODBUS_RETRY_LIMIT: usize = 3;

#[derive(Debug, Clone, Copy)]
struct DisplayFitSample {
    actual: f64,   // trusted reference (DAC setpoint, or 0 when output off)
    display: f64,  // value read from PSU display register
}

/// Wrap a Modbus call with a small retry loop so transient PSU alarms
/// (e.g. "Fuse damaged") do not abort the calibration sweep.
fn modbus_retry<T, F>(label: &str, dev: &mut RidenDevice, mut op: F) -> Result<T>
where
    F: FnMut(&mut RidenDevice) -> Result<T>,
{
    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 1..=MODBUS_RETRY_LIMIT {
        match op(dev) {
            Ok(v) => return Ok(v),
            Err(e) => {
                eprintln!(
                    "  [retry {attempt}/{MODBUS_RETRY_LIMIT}] {label} failed: {e}. \
                     Waiting {} ms and retrying...",
                    FUSE_RECOVERY_DELAY.as_millis()
                );
                last_err = Some(e);
                thread::sleep(FUSE_RECOVERY_DELAY);
                // Reopen the serial port; the device may have dropped the link
                // while a "Fuse damaged" alarm was active.
                dev.flush_input();
                if dev.reopen().is_err() {
                    // ignore — next op() will surface its own error
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("{label} failed after {MODBUS_RETRY_LIMIT} retries")))
}

fn ordinary_least_squares<I>(pairs: I) -> Result<(f64, f64)>
where
    I: IntoIterator<Item = (f64, f64)>,
{
    let data: Vec<(f64, f64)> = pairs.into_iter().collect();
    if data.len() < 2 {
        bail!("Need at least 2 points for linear regression.");
    }
    let n = data.len() as f64;
    let mut sx = 0.0;
    let mut sy = 0.0;
    let mut sxx = 0.0;
    let mut sxy = 0.0;
    for (x, y) in &data {
        sx += *x;
        sy += *y;
        sxx += *x * *x;
        sxy += *x * *y;
    }
    let denom = n * sxx - sx * sx;
    if denom.abs() < 1e-12 {
        bail!("Regression points are degenerate (X spread is too small).");
    }
    let slope = (n * sxy - sx * sy) / denom;
    let intercept = (sy - slope * sx) / n;
    Ok((slope, intercept))
}

/// Weighted ordinary least squares fit `y = slope * x + intercept`.
///
/// We weight each (display, actual) DISPLAY sample by `|actual|` so that the
/// fit prioritises high-end samples — where the DAC is accurate — over
/// low-end samples, which often suffer from DAC nonlinearity (e.g. on this
/// RD6024 a commanded 0.5 V actually produces ~0.47 V at the terminals).
/// Without weighting the residual at the lowest setpoint dominates the
/// regression and pulls the whole line, breaking the high end.
///
/// The zero anchor (with output OFF) gets a small floor weight so it still
/// pins the intercept near zero without being able to dominate the slope.
fn weighted_least_squares<I>(triples: I) -> Result<(f64, f64)>
where
    I: IntoIterator<Item = (f64, f64, f64)>, // (x, y, w)
{
    let data: Vec<(f64, f64, f64)> = triples
        .into_iter()
        .filter(|(_, _, w)| *w > 0.0 && w.is_finite())
        .collect();
    if data.len() < 2 {
        bail!("Need at least 2 weighted points for regression.");
    }
    let mut sw = 0.0;
    let mut swx = 0.0;
    let mut swy = 0.0;
    let mut swxx = 0.0;
    let mut swxy = 0.0;
    for (x, y, w) in &data {
        sw   += *w;
        swx  += *w * *x;
        swy  += *w * *y;
        swxx += *w * *x * *x;
        swxy += *w * *x * *y;
    }
    let denom = sw * swxx - swx * swx;
    if denom.abs() < 1e-12 {
        bail!("Weighted regression points are degenerate.");
    }
    let slope = (sw * swxy - swx * swy) / denom;
    let intercept = (swy - slope * swx) / sw;
    Ok((slope, intercept))
}

/// Fit new DISPLAY (OFFSET, SCALE) registers from a list of
/// (actual, display) samples plus the *current* display registers.
///
/// Firmware DISPLAY model (empirical):
///
///     displayed_units = (raw − OFFSET) × SCALE / D
///
/// where `displayed_units` is the value reported on register VOLTAGE_DISPLAY /
/// CURRENT_DISPLAY (already scaled by `10^decimals` so 1 unit = 1 mV / 1 mA
/// for 3-decimal models, 10 mV / 10 mA for 2-decimal models, etc.) and `D`
/// is a firmware constant (≈16384 on RD60xx). `displayed_volts =
/// displayed_units / scale_factor` with `scale_factor = 10^decimals`.
///
/// We fit the user-domain linear correction
///
///     true = slope × displayed + intercept
///
/// and convert to register deltas. The exact algebra gives:
///
///     new_SCALE  = slope × old_SCALE
///     ΔOFFSET    = round(−intercept × D × scale_factor / new_SCALE)
///
/// Since at convergence `SCALE ≈ D`, we can drop `D / SCALE` (it equals 1
/// to within a few percent and is then absorbed by the next iteration). The
/// remaining factor `scale_factor = 10^decimals` is the **only** correct
/// number here — using `max_voltage` as we did before makes one OFFSET tick
/// equal to ~1 V, so the integer OFFSET can never move and the persistent
/// constant offset never gets removed.
///
/// Sign convention: SCALE goes in the numerator of the firmware formula
/// (verified empirically: writing a larger SCALE makes the display read
/// higher), so `new_scale = slope * old_scale`, NOT `old_scale / slope`.
fn fit_display_registers(
    samples: &[DisplayFitSample],
    old_offset: u16,
    old_scale: u16,
    decimals: u8,
) -> Result<(u16, u16)> {
    // Floor weight for the zero anchor so it still constrains the intercept
    // without dominating the slope. One LSB at the configured decimals.
    let floor_w = 10f64.powi(-(decimals as i32));
    let (slope, intercept) = weighted_least_squares(
        samples.iter().map(|s| {
            let w = s.actual.abs().max(floor_w);
            (s.display, s.actual, w)
        }),
    )?;
    if slope <= 0.0 {
        bail!("DISPLAY fit produced non-positive slope {slope:.6}");
    }
    let scale_factor = 10f64.powi(decimals as i32);
    let new_scale = scale_u16(slope * old_scale as f64);
    let delta_offset = (-intercept * scale_factor).round() as i32;
    let new_offset = clamp_u16(old_offset as i32 + delta_offset);
    Ok((new_scale, new_offset))
}

/// Per-sample threshold: `max(rel * |target|, abs)`.
fn convergence_threshold(target: f64, rel: f64, abs: f64) -> f64 {
    (rel * target.abs()).max(abs)
}

/// Clamp the user-requested absolute threshold so we never chase a
/// resolution we cannot read. The PSU display has `10^-decimals` resolution
/// (e.g. 0.01 V on RD6024); we set the floor to 2 LSB of that.
fn effective_abs_threshold(requested: f64, decimals: u8) -> f64 {
    let resolution = 10f64.powi(-(decimals as i32));
    requested.max(2.0 * resolution)
}

/// True iff every sample satisfies
/// `|display - actual| <= max(rel * |actual|, abs)`.
fn samples_meet_threshold(samples: &[DisplayFitSample], rel: f64, abs: f64) -> bool {
    samples.iter().all(|s| {
        (s.display - s.actual).abs() <= convergence_threshold(s.actual, rel, abs)
    })
}

/// Largest *relative* deviation (with absolute floor) across the sample set,
/// expressed as the worst over-threshold ratio. Used purely for reporting.
fn worst_threshold_ratio(samples: &[DisplayFitSample], rel: f64, abs: f64) -> f64 {
    samples
        .iter()
        .map(|s| {
            let err = (s.display - s.actual).abs();
            let thr = convergence_threshold(s.actual, rel, abs);
            if thr > 0.0 { err / thr } else { 0.0 }
        })
        .fold(0.0_f64, f64::max)
}

/// Largest absolute deviation `|display − actual|` across the sample set.
fn samples_max_abs_error(samples: &[DisplayFitSample]) -> f64 {
    samples
        .iter()
        .map(|s| (s.display - s.actual).abs())
        .fold(0.0_f64, f64::max)
}

/// Sample standard deviation of `(display − actual)`.
fn samples_std_dev(samples: &[DisplayFitSample]) -> f64 {
    if samples.len() < 2 {
        return 0.0;
    }
    let n = samples.len() as f64;
    let mean = samples.iter().map(|s| s.display - s.actual).sum::<f64>() / n;
    let var = samples
        .iter()
        .map(|s| {
            let d = (s.display - s.actual) - mean;
            d * d
        })
        .sum::<f64>()
        / (n - 1.0);
    var.sqrt()
}

/// Voltage setpoints used by the DISPLAY V auto-calibration.
fn voltage_sweep_setpoints(spec: &DeviceSpec) -> Vec<f64> {
    let mut pts: Vec<f64> = vec![0.5, 1.0, 3.0, 3.3, 5.0, 9.0, 12.0, 24.0]
        .into_iter()
        .filter(|v| *v <= spec.max_voltage - 0.1)
        .collect();
    pts.push(spec.max_voltage);
    pts
}

/// Current setpoints used by the DISPLAY I auto-calibration.
fn current_sweep_setpoints(spec: &DeviceSpec) -> Vec<f64> {
    let mut pts: Vec<f64> = vec![0.1, 0.5, 1.0, 2.0, 5.0, 10.0]
        .into_iter()
        .filter(|a| *a <= spec.max_current * 0.5 - 0.1)
        .collect();
    pts.push((spec.max_current / 2.0).round());
    pts
}

/// Threshold above which the output-OFF zero anchor is considered contaminated
/// by residual capacitor voltage and excluded from the regression fit.
const ZERO_ANCHOR_REJECT_V: f64 = 0.5;
const ZERO_ANCHOR_REJECT_A: f64 = 0.3;
const ZERO_SETTLE_MS: u64 = 3000;

/// Sweep voltage setpoints and capture (target, display) pairs.
/// Returns the zero anchor as the first sample (when trustworthy).
fn sweep_voltage(
    dev: &mut RidenDevice,
    spec: &DeviceSpec,
    setpoints: &[f64],
    settle_ms: u64,
) -> Result<Vec<DisplayFitSample>> {
    let mut samples = Vec::with_capacity(setpoints.len() + 1);

    // Zero anchor: command V=0 first so the regulator pulls the output rail down,
    // then turn the output OFF and wait long enough for the bulk capacitor to bleed.
    modbus_retry("set V=0",   dev, |d| d.set_voltage(0.0, spec))?;
    modbus_retry("set I=0.1", dev, |d| d.set_current(0.1, spec))?;
    modbus_retry("output off", dev, |d| d.set_output(false))?;
    thread::sleep(Duration::from_millis(ZERO_SETTLE_MS));
    let zero_disp = modbus_retry("read DISPLAY V (zero)", dev, |d| d.read_voltage_display(spec))?;
    if zero_disp.abs() <= ZERO_ANCHOR_REJECT_V {
        println!("  target=  0.000 V  display={:6.3} V (output OFF, anchor)", zero_disp);
        samples.push(DisplayFitSample { actual: 0.0, display: zero_disp });
    } else {
        println!(
            "  target=  0.000 V  display={:6.3} V (output OFF, REJECTED — residual cap voltage)",
            zero_disp
        );
    }

    // Sweep
    for &v in setpoints {
        modbus_retry("set voltage", dev, |d| d.set_voltage(v, spec))?;
        modbus_retry("output ON", dev, |d| d.set_output(true))?;
        thread::sleep(Duration::from_millis(settle_ms));
        let disp = modbus_retry("read DISPLAY V", dev, |d| d.read_voltage_display(spec))?;
        println!("  target={:6.3} V  display={:6.3} V", v, disp);
        samples.push(DisplayFitSample { actual: v, display: disp });
        modbus_retry("output OFF", dev, |d| d.set_output(false))?;
        // Brief pause so the output supervisor settles before the next step.
        thread::sleep(Duration::from_millis(150));
    }

    Ok(samples)
}

/// Sweep current setpoints (PSU into a hardware short, CC mode).
fn sweep_current(
    dev: &mut RidenDevice,
    spec: &DeviceSpec,
    setpoints: &[f64],
    settle_ms: u64,
) -> Result<Vec<DisplayFitSample>> {
    let mut samples = Vec::with_capacity(setpoints.len() + 1);

    // Zero anchor: V=5, I=0, output OFF; long settle so the cap bleeds.
    modbus_retry("set V=5",   dev, |d| d.set_voltage(5.0, spec))?;
    modbus_retry("set I=0",   dev, |d| d.set_current(0.0, spec))?;
    modbus_retry("output off", dev, |d| d.set_output(false))?;
    thread::sleep(Duration::from_millis(ZERO_SETTLE_MS));
    let zero_disp = modbus_retry("read DISPLAY I (zero)", dev, |d| d.read_current_display(spec))?;
    if zero_disp.abs() <= ZERO_ANCHOR_REJECT_A {
        println!("  target=  0.000 A  display={:6.3} A (output OFF, anchor)", zero_disp);
        samples.push(DisplayFitSample { actual: 0.0, display: zero_disp });
    } else {
        println!(
            "  target=  0.000 A  display={:6.3} A (output OFF, REJECTED — residual cap voltage)",
            zero_disp
        );
    }

    for &i in setpoints {
        modbus_retry("set current", dev, |d| d.set_current(i, spec))?;
        modbus_retry("output ON",   dev, |d| d.set_output(true))?;
        thread::sleep(Duration::from_millis(settle_ms));
        let disp = modbus_retry("read DISPLAY I", dev, |d| d.read_current_display(spec))?;
        println!("  target={:6.3} A  display={:6.3} A", i, disp);
        samples.push(DisplayFitSample { actual: i, display: disp });
        modbus_retry("output OFF",  dev, |d| d.set_output(false))?;
        thread::sleep(Duration::from_millis(150));
    }

    Ok(samples)
}

/// Write only the two DISPLAY VOLTAGE registers (57, 58) + commit.
fn write_display_voltage_regs(dev: &mut RidenDevice, offset: u16, scale: u16) -> Result<()> {
    dev.set_keypad_lock(true).ok();
    println!("  writing reg 57 (DISPLAY V OFFSET) = {offset}");
    modbus_retry("write reg 57", dev, |d| {
        d.modbus.write_register(reg::CAL_FIRST + 2, offset)
    })?;
    println!("  writing reg 58 (DISPLAY V SCALE)  = {scale}");
    modbus_retry("write reg 58", dev, |d| {
        d.modbus.write_register(reg::CAL_FIRST + 3, scale)
    })?;
    println!("  committing to NVRAM (reg 54 = 0x{:04X})", reg::CAL_COMMIT_MAGIC);
    modbus_retry("commit", dev, |d| {
        d.modbus.write_register(reg::CAL_COMMIT, reg::CAL_COMMIT_MAGIC)
    })?;
    dev.set_keypad_lock(false).ok();
    Ok(())
}

/// Write only the two DISPLAY CURRENT registers (61, 62) + commit.
fn write_display_current_regs(dev: &mut RidenDevice, offset: u16, scale: u16) -> Result<()> {
    dev.set_keypad_lock(true).ok();
    println!("  writing reg 61 (DISPLAY I OFFSET) = {offset}");
    modbus_retry("write reg 61", dev, |d| {
        d.modbus.write_register(reg::CAL_FIRST + 6, offset)
    })?;
    println!("  writing reg 62 (DISPLAY I SCALE)  = {scale}");
    modbus_retry("write reg 62", dev, |d| {
        d.modbus.write_register(reg::CAL_FIRST + 7, scale)
    })?;
    println!("  committing to NVRAM (reg 54 = 0x{:04X})", reg::CAL_COMMIT_MAGIC);
    modbus_retry("commit", dev, |d| {
        d.modbus.write_register(reg::CAL_COMMIT, reg::CAL_COMMIT_MAGIC)
    })?;
    dev.set_keypad_lock(false).ok();
    Ok(())
}

/// Print summary statistics for a sweep.
fn print_sweep_stats(
    label: &str,
    samples: &[DisplayFitSample],
    unit: &str,
    rel: f64,
    abs: f64,
) {
    let max_abs = samples_max_abs_error(samples);
    let std = samples_std_dev(samples);
    let ratio = worst_threshold_ratio(samples, rel, abs);
    println!(
        "  {label}: max |error| = {max_abs:.4} {unit}, std = {std:.4} {unit}, \
         worst/threshold = {ratio:.2}x, N = {}",
        samples.len()
    );
}

/// Restore safe operating state at end of an auto-calibration run.
fn restore_safe_state(dev: &mut RidenDevice, spec: &DeviceSpec) {
    let _ = dev.set_output(false);
    let _ = dev.set_voltage(5.0, spec);
    let _ = dev.set_current(1.0, spec);
}

/// Automatic iterative DISPLAY VOLTAGE calibration.
///
/// Uses the (already trusted) DAC as the reference. Sweeps a set of voltage
/// setpoints, fits new DISPLAY V registers in the raw-ADC domain, and
/// repeats until `max |display − target| < target_error` or `max_iterations`
/// is reached. Touches only DISPLAY V registers (57, 58).
pub fn cmd_auto_display_voltage(
    dev: &mut RidenDevice,
    info: &DeviceInfo,
    max_iterations: usize,
    target_error: f64,
    target_relative_error: f64,
    backup_dir: Option<&Path>,
) -> Result<()> {
    let spec = info.spec.ok_or_else(|| {
        anyhow!("Auto-calibration requires a recognised device model.")
    })?;

    println!();
    println!("=== Automatic DISPLAY VOLTAGE calibration ===");
    println!();
    println!("This procedure assumes the TARGET (DAC) path is already accurate.");
    println!("It iteratively adjusts ONLY the DISPLAY VOLTAGE registers (57, 58)");
    println!("by sweeping voltage setpoints and comparing the PSU display to the DAC.");
    println!();
    println!("⚠️  Disconnect EVERYTHING from the PSU output terminals before continuing.");
    println!("    The output will reach up to {:.1} V during this procedure.", spec.max_voltage);
    println!();
    println!(
        "Stopping criteria: per sample |display − target| ≤ max({:.3} × |target|, {:.3} V), or {} iterations.",
        target_relative_error, target_error, max_iterations
    );
    if !confirm("Output disconnected and ready to start?", false)? {
        bail!("Aborted by user.");
    }

    // Backup current calibration before any change.
    let regs0 = modbus_retry("read calibration regs", dev, |d| read_cal(d))?;
    print_registers("Current calibration registers:", &regs0);
    let backup_dir = backup_dir.unwrap_or_else(|| Path::new("."));
    let backup_path = backup_dir.join(dated_filename(&info.name(), "calibration-backup"));
    save_calibration_json(&backup_path, info, &regs0)?;

    // Safety: max OVP and a known-safe current limit.
    modbus_retry("set output off", dev, |d| d.set_output(false))?;
    modbus_retry("set OVP",        dev, |d| d.set_over_voltage_protection(spec.max_voltage, spec))?;
    modbus_retry("set OCP",        dev, |d| d.set_over_current_protection(spec.max_current, spec))?;

    let setpoints = voltage_sweep_setpoints(spec);
    let abs_thr = effective_abs_threshold(target_error, spec.voltage_decimals);
    if abs_thr > target_error {
        println!(
            "  (absolute threshold raised from {:.3} V to {:.3} V to match display resolution)",
            target_error, abs_thr
        );
    }
    println!();
    println!("Sweep setpoints (V): {:?}", setpoints);

    let mut converged = false;
    let mut stopped_stable = false;
    let mut prev_regs: Option<(u16, u16)> = None;
    for iter in 1..=max_iterations {
        println!();
        println!("--- Iteration {iter}/{max_iterations} ---");

        // 1. Measure
        let samples = sweep_voltage(dev, spec, &setpoints, 1500)?;
        print_sweep_stats("BEFORE fit", &samples, "V", target_relative_error, abs_thr);

        if samples_meet_threshold(&samples, target_relative_error, abs_thr) {
            println!(
                "✅ Converged: every sample meets max({:.3} × |target|, {:.3} V).",
                target_relative_error, abs_thr
            );
            converged = true;
            break;
        }

        // 2. Fit new registers
        let cal = modbus_retry("read calibration regs", dev, |d| read_cal(d))?;
        let old_offset = cal[2]; // DISPLAY V OFFSET
        let old_scale  = cal[3]; // DISPLAY V SCALE
        let (new_scale, new_offset) = match fit_display_registers(
            &samples,
            old_offset,
            old_scale,
            spec.voltage_decimals,
        ) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("⚠️  Fit failed: {e}. Aborting.");
                restore_safe_state(dev, spec);
                return Err(e);
            }
        };
        println!(
            "  DISPLAY V OFFSET: {old_offset} → {new_offset}    DISPLAY V SCALE: {old_scale} → {new_scale}"
        );

        if new_scale == old_scale && new_offset == old_offset {
            println!("⚠️  Fit suggests no register change — thresholds not met but unchangeable. Stopping.");
            break;
        }

        // Register-stability early exit: if SCALE moved by ≤2 LSB and OFFSET
        // didn't move at all between two iterations, the loop is just
        // chasing display quantization noise.
        if let Some((p_off, p_scl)) = prev_regs {
            let scale_jitter = (new_scale as i32 - p_scl as i32).abs();
            if new_offset == p_off && scale_jitter <= 2 {
                println!(
                    "⚠️  Registers stable within ±2 LSB across iterations \
                     (OFFSET={new_offset}, SCALE={new_scale}); thresholds not met \
                     but residual error is at the device display resolution. Stopping."
                );
                stopped_stable = true;
                break;
            }
        }
        prev_regs = Some((new_offset, new_scale));

        // 3. Write registers + commit
        write_display_voltage_regs(dev, new_offset, new_scale)?;
        // Allow the PSU to digest the calibration write before re-measuring.
        thread::sleep(Duration::from_millis(400));
    }

    if !converged && !stopped_stable {
        eprintln!(
            "⚠️  Auto-calibration did not converge within {} iterations.",
            max_iterations
        );
    }

    restore_safe_state(dev, spec);

    // Final read-back for the user.
    let final_regs = modbus_retry("read calibration regs", dev, |d| read_cal(d))?;
    print_registers("\nFinal calibration registers:", &final_regs);
    Ok(())
}

/// Automatic iterative DISPLAY CURRENT calibration.
///
/// User must short the PSU output terminals before running this.
/// Uses the (already trusted) DAC as the reference. Sweeps current setpoints
/// at 5 V (CC mode into the short), fits new DISPLAY I registers, and
/// repeats until `max |display − target| < target_error` or `max_iterations`
/// is reached. Touches only DISPLAY I registers (61, 62).
pub fn cmd_auto_display_current(
    dev: &mut RidenDevice,
    info: &DeviceInfo,
    max_iterations: usize,
    target_error: f64,
    target_relative_error: f64,
    backup_dir: Option<&Path>,
) -> Result<()> {
    let spec = info.spec.ok_or_else(|| {
        anyhow!("Auto-calibration requires a recognised device model.")
    })?;

    println!();
    println!("=== Automatic DISPLAY CURRENT calibration ===");
    println!();
    println!("This procedure assumes the TARGET (DAC) path is already accurate.");
    println!("It iteratively adjusts ONLY the DISPLAY CURRENT registers (61, 62)");
    println!("by sweeping current setpoints into a SHORT and comparing the PSU display");
    println!("to the DAC.");
    println!();
    println!(
        "⚠️  SHORT the PSU output terminals with a low-resistance conductor rated for"
    );
    println!(
        "    at least {:.1} A continuously. The PSU runs in CC mode at 5 V terminal.",
        spec.max_current / 2.0
    );
    println!();
    println!(
        "Stopping criteria: per sample |display − target| ≤ max({:.3} × |target|, {:.3} A), or {} iterations.",
        target_relative_error, target_error, max_iterations
    );
    if !confirm("Output is shorted and ready to start?", false)? {
        bail!("Aborted by user.");
    }

    let regs0 = modbus_retry("read calibration regs", dev, |d| read_cal(d))?;
    print_registers("Current calibration registers:", &regs0);
    let backup_dir = backup_dir.unwrap_or_else(|| Path::new("."));
    let backup_path = backup_dir.join(dated_filename(&info.name(), "calibration-backup"));
    save_calibration_json(&backup_path, info, &regs0)?;

    modbus_retry("set output off", dev, |d| d.set_output(false))?;
    modbus_retry("set OVP",        dev, |d| d.set_over_voltage_protection(spec.max_voltage, spec))?;
    modbus_retry("set OCP",        dev, |d| d.set_over_current_protection(spec.max_current, spec))?;

    let setpoints = current_sweep_setpoints(spec);
    let abs_thr = effective_abs_threshold(target_error, spec.current_decimals);
    if abs_thr > target_error {
        println!(
            "  (absolute threshold raised from {:.3} A to {:.3} A to match display resolution)",
            target_error, abs_thr
        );
    }
    println!();
    println!("Sweep setpoints (A): {:?}", setpoints);

    let mut converged = false;
    let mut stopped_stable = false;
    let mut prev_regs: Option<(u16, u16)> = None;
    for iter in 1..=max_iterations {
        println!();
        println!("--- Iteration {iter}/{max_iterations} ---");

        let samples = sweep_current(dev, spec, &setpoints, 1500)?;
        print_sweep_stats("BEFORE fit", &samples, "A", target_relative_error, abs_thr);

        if samples_meet_threshold(&samples, target_relative_error, abs_thr) {
            println!(
                "✅ Converged: every sample meets max({:.3} × |target|, {:.3} A).",
                target_relative_error, abs_thr
            );
            converged = true;
            break;
        }

        let cal = modbus_retry("read calibration regs", dev, |d| read_cal(d))?;
        let old_offset = cal[6]; // DISPLAY I OFFSET
        let old_scale  = cal[7]; // DISPLAY I SCALE
        let (new_scale, new_offset) = match fit_display_registers(
            &samples,
            old_offset,
            old_scale,
            spec.current_decimals,
        ) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("⚠️  Fit failed: {e}. Aborting.");
                restore_safe_state(dev, spec);
                return Err(e);
            }
        };
        println!(
            "  DISPLAY I OFFSET: {old_offset} → {new_offset}    DISPLAY I SCALE: {old_scale} → {new_scale}"
        );

        if new_scale == old_scale && new_offset == old_offset {
            println!("⚠️  Fit suggests no register change — thresholds not met but unchangeable. Stopping.");
            break;
        }

        if let Some((p_off, p_scl)) = prev_regs {
            let scale_jitter = (new_scale as i32 - p_scl as i32).abs();
            if new_offset == p_off && scale_jitter <= 2 {
                println!(
                    "⚠️  Registers stable within ±2 LSB across iterations \
                     (OFFSET={new_offset}, SCALE={new_scale}); thresholds not met \
                     but residual error is at the device display resolution. Stopping."
                );
                stopped_stable = true;
                break;
            }
        }
        prev_regs = Some((new_offset, new_scale));

        write_display_current_regs(dev, new_offset, new_scale)?;
        thread::sleep(Duration::from_millis(400));
    }

    if !converged && !stopped_stable {
        eprintln!(
            "⚠️  Auto-calibration did not converge within {} iterations.",
            max_iterations
        );
    }

    restore_safe_state(dev, spec);

    let final_regs = modbus_retry("read calibration regs", dev, |d| read_cal(d))?;
    print_registers("\nFinal calibration registers:", &final_regs);
    Ok(())
}

// ---------------------------------------------------------------------------
// RTC sync
// ---------------------------------------------------------------------------

/// Sync the device clock with the host time. The function first probes the
/// RTC registers to confirm they exist; if they read as 0xFFFF the firmware
/// likely does not implement the clock and the operation is aborted.
pub fn cmd_sync_time(dev: &mut RidenDevice) -> Result<()> {
    let probe = dev
        .modbus
        .read_registers(reg::RTC_YEAR, 6)
        .context("failed to read RTC registers")?;
    if probe.iter().all(|&r| r == 0xFFFF) || probe.iter().all(|&r| r == 0) {
        bail!("RTC registers look unimplemented (read {probe:?}).");
    }
    let original = Local
        .with_ymd_and_hms(
            probe[0] as i32,
            probe[1] as u32,
            probe[2] as u32,
            probe[3] as u32,
            probe[4] as u32,
            probe[5] as u32,
        )
        .single();
    if let Some(ts) = original {
        println!(
            "Device clock currently reads: {}",
            ts.format("%Y-%m-%d %H:%M:%S")
        );
    } else {
        println!("Device clock raw values: {probe:?}");
    }

    let now = Local::now();
    println!(
        "Setting device clock to {}",
        now.format("%Y-%m-%d %H:%M:%S")
    );

    let values = [
        now.year() as u16,
        now.month() as u16,
        now.day() as u16,
        now.hour() as u16,
        now.minute() as u16,
        now.second() as u16,
    ];
    // Write registers 48..53 individually for maximum compatibility.
    for (i, v) in values.iter().enumerate() {
        dev.modbus.write_register(reg::RTC_YEAR + i as u16, *v)?;
    }

    // Verify
    let after = dev.modbus.read_registers(reg::RTC_YEAR, 6)?;
    let after_ts = Local
        .with_ymd_and_hms(
            after[0] as i32,
            after[1] as u32,
            after[2] as u32,
            after[3] as u32,
            after[4] as u32,
            after[5] as u32,
        )
        .single();
    if let Some(t) = after_ts {
        println!(
            "Device clock now reads:        {}",
            t.format("%Y-%m-%d %H:%M:%S")
        );
        if (t - now).num_seconds().abs() > 5 {
            bail!("RTC verification failed: device retained {t}");
        }
    } else {
        bail!("RTC verification failed: invalid values {after:?}");
    }
    println!("✅ RTC synchronised.");
    Ok(())
}

// ---------------------------------------------------------------------------
// Memory presets M0..M9
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryPreset {
    pub index: u8,
    pub voltage: f64,
    pub current: f64,
    pub ovp: f64,
    pub ocp: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryFile {
    pub timestamp: DateTime<Local>,
    pub model: u16,
    pub model_name: String,
    pub serial: u32,
    pub presets: Vec<MemoryPreset>,
}

fn read_presets(dev: &mut RidenDevice, spec: &DeviceSpec) -> Result<Vec<MemoryPreset>> {
    let raw = dev
        .modbus
        .read_registers(reg::MEMORY_BASE, reg::MEMORY_COUNT * reg::MEMORY_STRIDE)?;
    let v_div = 10f64.powi(spec.voltage_decimals as i32);
    let i_div = 10f64.powi(spec.current_decimals as i32);
    let mut out = Vec::with_capacity(reg::MEMORY_COUNT as usize);
    for m in 0..reg::MEMORY_COUNT as usize {
        let base = m * reg::MEMORY_STRIDE as usize;
        out.push(MemoryPreset {
            index: m as u8,
            voltage: raw[base] as f64 / v_div,
            current: raw[base + 1] as f64 / i_div,
            ovp: raw[base + 2] as f64 / v_div,
            ocp: raw[base + 3] as f64 / i_div,
        });
    }
    Ok(out)
}

pub fn cmd_memory_export(
    dev: &mut RidenDevice,
    info: &DeviceInfo,
    path: Option<&Path>,
) -> Result<()> {
    let spec = info.spec.ok_or_else(|| anyhow!("Unknown device model"))?;
    let presets = read_presets(dev, spec)?;

    println!("Memory presets (M0 is a default value on power on):");
    for p in &presets {
        println!(
            "  M{}: V={:.3}  I={:.3}  OVP={:.3}  OCP={:.3}",
            p.index, p.voltage, p.current, p.ovp, p.ocp
        );
    }

    let target = match path {
        Some(p) if p.is_dir() => p.join(dated_filename(&info.name(), "memory")),
        Some(p) => p.to_path_buf(),
        None => return Ok(()),
    };

    let file = MemoryFile {
        timestamp: Local::now(),
        model: info.model,
        model_name: info.name(),
        serial: info.serial,
        presets,
    };
    let mut f = File::create(&target)?;
    serde_json::to_writer_pretty(&mut f, &file)?;
    writeln!(f).ok();
    println!("Saved memory presets to {}", target.display());
    Ok(())
}

pub fn cmd_memory_import(
    dev: &mut RidenDevice,
    info: &DeviceInfo,
    path: &Path,
    assume_yes: bool,
) -> Result<()> {
    let spec = info.spec.ok_or_else(|| anyhow!("Unknown device model"))?;
    let f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mem: MemoryFile = serde_json::from_reader(BufReader::new(f))?;

    if mem.model != info.model {
        eprintln!(
            "⚠️  Model mismatch: file is for {} ({}), device is {} ({}).",
            mem.model_name,
            mem.model,
            info.name(),
            info.model
        );
        if !assume_yes && !confirm("Continue?", false)? {
            bail!("Aborted by user");
        }
    }

    println!("Will write {} memory presets:", mem.presets.len());
    for p in &mem.presets {
        println!(
            "  M{}: V={:.3}  I={:.3}  OVP={:.3}  OCP={:.3}",
            p.index, p.voltage, p.current, p.ovp, p.ocp
        );
    }
    if !assume_yes && !confirm("Write these presets to the device?", false)? {
        bail!("Aborted by user");
    }

    let v_mul = 10f64.powi(spec.voltage_decimals as i32);
    let i_mul = 10f64.powi(spec.current_decimals as i32);
    for p in &mem.presets {
        if p.index >= reg::MEMORY_COUNT as u8 {
            continue;
        }
        let base = reg::MEMORY_BASE + p.index as u16 * reg::MEMORY_STRIDE;
        let words = [
            (p.voltage * v_mul).round() as u16,
            (p.current * i_mul).round() as u16,
            (p.ovp * v_mul).round() as u16,
            (p.ocp * i_mul).round() as u16,
        ];
        for (i, w) in words.iter().enumerate() {
            dev.modbus.write_register(base + i as u16, *w)?;
        }
        println!("  M{} written.", p.index);
    }
    println!("✅ Memory presets uploaded.");
    Ok(())
}

// ---------------------------------------------------------------------------
// Register map dump (for documentation / debugging)
// ---------------------------------------------------------------------------

pub fn cmd_dump_registers(dev: &mut RidenDevice, start: u16, count: u16) -> Result<()> {
    let regs = dev.modbus.read_registers(start, count)?;
    println!(
        "Holding registers {start}..{}:",
        start as u32 + count as u32 - 1
    );
    for (i, v) in regs.iter().enumerate() {
        let addr = start + i as u16;
        println!("  [{addr:>3}] 0x{v:04X}  {v}");
    }
    Ok(())
}
