// Riden RD60xx Firmware & Calibration Tool
//
// Originally based on https://github.com/tjko/riden-flashtool/blob/main/flash-rd.py
//
// Licensed under the MIT License. See LICENSE.txt for the full text.

mod calibrate;
mod common;
mod flash;

use anyhow::{anyhow, Context, Result};
use clap::{Parser, Subcommand};
use serialport::SerialPortType;
use std::path::PathBuf;
use tabled::settings::Style;
use tabled::{Table, Tabled};

use crate::calibrate::CalibrationMode;
use crate::common::{supported_models_csv, RidenDevice, DEFAULT_BAUD_RATE, DEVICE_TABLE};

fn version_blurb() -> &'static str {
    let s = format!(
        "{}\n\nSupported models: {}",
        env!("CARGO_PKG_VERSION"),
        supported_models_csv()
    );
    Box::leak(s.into_boxed_str())
}

#[derive(Parser, Debug)]
#[command(
    name = "riden-flashtool",
    about = "Firmware flasher and calibration tool for Riden RD60xx power supplies",
    version = version_blurb(),
    after_help = concat!(
        "Examples:\n",
        "  # Identify device\n",
        "  riden-flashtool info /dev/ttyUSB0\n\n",
        "  # Flash firmware\n",
        "  riden-flashtool flash /dev/ttyUSB0 firmware.bin\n\n",
        "  # Export calibration to a JSON file\n",
        "  riden-flashtool cal-export /dev/ttyUSB0 --file calibration.json\n\n",
        "  # Export calibration to a directory (auto-named by date/time)\n",
        "  riden-flashtool cal-export /dev/ttyUSB0 --file ./backups/\n\n",
        "  # Restore calibration from JSON (non-interactive)\n",
        "  riden-flashtool cal-import /dev/ttyUSB0 calibration.json --yes\n\n",
        "  # Export memory presets M0..M9 to JSON\n",
        "  riden-flashtool memory-export /dev/ttyUSB0 --file presets.json\n\n",
        "  # Upload memory presets from JSON\n",
        "  riden-flashtool memory-import /dev/ttyUSB0 presets.json --yes\n\n",
        "  # Wizard calibration with custom points\n",
        "  riden-flashtool calibrate /dev/ttyUSB0 --wizard --voltage-min 0.5 --voltage-max 20 --current-min 0.05 --current-max 2\n\n",
        "  # Sync device RTC to host clock\n",
        "  riden-flashtool sync-time /dev/ttyUSB0\n\n",
        "Repository: https://github.com/rssdev10/riden-flashtool"
    )
)]
struct Cli {
    /// Enable verbose protocol output
    #[arg(short, long, global = true)]
    verbose: bool,

    /// Serial baud rate
    #[arg(short, long, global = true, default_value_t = DEFAULT_BAUD_RATE)]
    speed: u32,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// List candidate serial ports.
    List,

    /// Show identification of the connected device.
    Info {
        /// Serial port (e.g. /dev/ttyUSB0 or COM3)
        port: String,
    },

    /// Flash firmware to the device.
    Flash {
        /// Serial port (e.g. /dev/ttyUSB0 or COM3)
        port: String,
        /// Firmware file
        firmware: String,
        /// Bypass model compatibility checks (DANGEROUS)
        #[arg(long)]
        force: bool,
    },

    /// Run the interactive calibration wizard or an automatic
    /// display-only calibration.
    Calibrate {
        /// Serial port (e.g. /dev/ttyUSB0 or COM3)
        port: String,
        /// Use the two-point measurement assistant instead of the
        /// raw register editor.
        #[arg(long, conflicts_with_all = ["auto_display_voltage", "auto_display_current"])]
        wizard: bool,
        /// Run an automatic iterative DISPLAY VOLTAGE calibration using
        /// the (already accurate) DAC as the reference. Touches only the
        /// DISPLAY V registers (57, 58).
        #[arg(long, conflicts_with_all = ["wizard", "auto_display_current"])]
        auto_display_voltage: bool,
        /// Run an automatic iterative DISPLAY CURRENT calibration using
        /// a hardware short and the DAC as the reference. Touches only
        /// the DISPLAY I registers (61, 62).
        #[arg(long, conflicts_with_all = ["wizard", "auto_display_voltage"])]
        auto_display_current: bool,
        /// Maximum iterations for the automatic display modes (default 10).
        #[arg(long, value_name = "N", default_value_t = 10)]
        max_iterations: usize,
        /// Absolute per-point error floor (V or A) at which the
        /// auto-calibration loop is considered converged. Default 0.01.
        /// Convergence requires |display - target| <=
        ///   max(target_relative_error * |target|, target_error)
        /// for every sample.
        #[arg(long, value_name = "E", default_value_t = 0.01)]
        target_error: f64,
        /// Relative per-point error threshold (fraction of |target|) at which
        /// the auto-calibration loop is considered converged. Default 0.01
        /// (i.e. 1%).
        #[arg(long, value_name = "R", default_value_t = 0.01)]
        target_relative_error: f64,
        /// Low voltage calibration point in volts.
        #[arg(long, requires = "wizard", value_name = "VOLT")]
        voltage_min: Option<f64>,
        /// High voltage calibration point in volts.
        #[arg(long, requires = "wizard", value_name = "VOLT")]
        voltage_max: Option<f64>,
        /// Low current calibration point in amps.
        #[arg(long, requires = "wizard", value_name = "AMP")]
        current_min: Option<f64>,
        /// High current calibration point in amps.
        #[arg(long, requires = "wizard", value_name = "AMP")]
        current_max: Option<f64>,
        /// Calibration mode: incremental (default) or absolute (fresh start).
        /// incremental: refine existing calibration coefficients.
        /// absolute: calculate fresh coefficients from scratch.
        #[arg(long, requires = "wizard", value_name = "MODE",
              value_parser = ["incremental", "absolute"])]
        mode: Option<String>,
        /// Directory used for the automatic timestamped backup of the
        /// existing calibration before any change is written.
        #[arg(long)]
        backup_dir: Option<PathBuf>,
    },

    /// Export the current calibration registers to JSON.
    ///
    /// Prints the registers to stdout. If --path is given the registers
    /// are also saved to a JSON file that can later be restored with
    /// `cal-import`.
    CalExport {
        /// Serial port (e.g. /dev/ttyUSB0 or COM3)
        port: String,
        /// JSON output file or directory.
        /// If a directory is given a timestamped name is generated:
        ///   calibration-<MODEL>-<YYYYMMDD-HHMMSS>.json
        #[arg(long, value_name = "FILE",
              long_help = "Path to a JSON file to write, or a directory.\n\
                           When a directory is given the tool creates a file\n\
                           named calibration-<MODEL>-<YYYYMMDD-HHMMSS>.json\n\
                           inside it.")]
        file: Option<PathBuf>,
    },

    /// Restore calibration registers from a JSON file (non-interactive
    /// when --yes is given).
    CalImport {
        /// Serial port (e.g. /dev/ttyUSB0 or COM3)
        port: String,
        /// JSON file produced by `cal-export` or `calibrate`.
        file: PathBuf,
        /// Skip all confirmations.
        #[arg(short = 'y', long)]
        yes: bool,
    },

    /// Synchronise the device real-time clock with the host clock.
    SyncTime {
        /// Serial port (e.g. /dev/ttyUSB0 or COM3)
        port: String,
    },

    /// Read M0..M9 memory presets and optionally export them to a JSON file.
    ///
    /// Prints all ten presets (V, I, OVP, OCP) to stdout. If --file is given
    /// they are also saved so they can be restored later with `memory-import`.
    MemoryExport {
        /// Serial port (e.g. /dev/ttyUSB0 or COM3)
        port: String,
        /// JSON output file or directory.
        /// When a directory is given a timestamped name is generated:
        ///   memory-<MODEL>-<YYYYMMDD-HHMMSS>.json
        #[arg(long, value_name = "FILE",
              long_help = "Path to a JSON file to write, or a directory.\n\
                           When a directory is given the tool creates a file\n\
                           named memory-<MODEL>-<YYYYMMDD-HHMMSS>.json\n\
                           inside it.")]
        file: Option<PathBuf>,
    },

    /// Upload M0..M9 memory presets from a JSON file.
    MemoryImport {
        /// Serial port (e.g. /dev/ttyUSB0 or COM3)
        port: String,
        /// JSON file produced by `memory-export`.
        file: PathBuf,
        #[arg(short = 'y', long)]
        yes: bool,
    },

    /// Dump a range of holding registers (debugging aid).
    DumpRegs {
        /// Serial port (e.g. /dev/ttyUSB0 or COM3)
        port: String,
        /// First register address.
        #[arg(long, default_value_t = 0)]
        start: u16,
        /// Number of registers to read.
        #[arg(long, default_value_t = 64)]
        count: u16,
    },

    /// Print the documented Riden register map.
    RegisterMap,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    println!(
        "Riden RD60xx Tool v{}",
        env!("CARGO_PKG_VERSION")
    );

    match cli.command {
        Command::List => list_serial_ports(),
        Command::Info { port } => cmd_info(&port, cli.speed, cli.verbose),
        Command::Flash { port, firmware, force } => {
            flash::run_flash(&port, &firmware, cli.speed, force, cli.verbose)
        }
        Command::Calibrate {
            port,
            wizard,
            auto_display_voltage,
            auto_display_current,
            max_iterations,
            target_error,
            target_relative_error,
            voltage_min,
            voltage_max,
            current_min,
            current_max,
            mode,
            backup_dir,
        } => {
            let cal_mode = match mode.as_deref() {
                Some("incremental") | None => CalibrationMode::Incremental,
                Some("absolute") => CalibrationMode::Absolute,
                Some(m) => return Err(anyhow!("Unknown calibration mode: {}", m)),
            };
            with_device(&port, cli.speed, cli.verbose, |dev, info| {
                if auto_display_voltage {
                    calibrate::cmd_auto_display_voltage(
                        dev,
                        info,
                        max_iterations,
                        target_error,
                        target_relative_error,
                        backup_dir.as_deref(),
                    )
                } else if auto_display_current {
                    calibrate::cmd_auto_display_current(
                        dev,
                        info,
                        max_iterations,
                        target_error,
                        target_relative_error,
                        backup_dir.as_deref(),
                    )
                } else {
                    calibrate::cmd_calibrate(
                        dev,
                        info,
                        wizard,
                        calibrate::WizardPointOverrides {
                            voltage_min,
                            voltage_max,
                            current_min,
                            current_max,
                            mode: Some(cal_mode),
                        },
                        backup_dir.as_deref(),
                    )
                }
            })
        }
        Command::CalExport { port, file } => {
            with_device(&port, cli.speed, cli.verbose, |dev, info| {
                calibrate::cmd_show(dev, info, file.as_deref())
            })
        }
        Command::CalImport { port, file, yes } => {
            with_device(&port, cli.speed, cli.verbose, |dev, info| {
                calibrate::cmd_import(dev, info, &file, yes)
            })
        }
        Command::SyncTime { port } => {
            with_device(&port, cli.speed, cli.verbose, |dev, _| {
                calibrate::cmd_sync_time(dev)
            })
        }
        Command::MemoryExport { port, file } => {
            with_device(&port, cli.speed, cli.verbose, |dev, info| {
                calibrate::cmd_memory_export(dev, info, file.as_deref())
            })
        }
        Command::MemoryImport { port, file, yes } => {
            with_device(&port, cli.speed, cli.verbose, |dev, info| {
                calibrate::cmd_memory_import(dev, info, &file, yes)
            })
        }
        Command::DumpRegs { port, start, count } => {
            with_device(&port, cli.speed, cli.verbose, |dev, _| {
                calibrate::cmd_dump_registers(dev, start, count)
            })
        }
        Command::RegisterMap => { print_register_map(); Ok(()) }
    }
}

fn with_device<F>(port: &str, baud: u32, verbose: bool, f: F) -> Result<()>
where
    F: FnOnce(&mut RidenDevice, &common::DeviceInfo) -> Result<()>,
{
    println!("Serial port: {} ({} bps)", port, baud);
    let mut dev = RidenDevice::open(port, baud, verbose)?;
    let info = dev.identify().context("failed to identify device via Modbus")?;
    println!(
        "Connected to {} ({}) S/N {} firmware v{:.2}",
        info.name(), info.model, info.serial, info.fw_version
    );
    if info.spec.is_none() {
        eprintln!(
            "⚠️  Device model {} ({}) is not in the supported list ({}).",
            info.name(), info.model, supported_models_csv()
        );
    }
    f(&mut dev, &info)
}

fn cmd_info(port: &str, baud: u32, verbose: bool) -> Result<()> {
    with_device(port, baud, verbose, |_dev, _info| Ok(()))
}

fn list_serial_ports() -> Result<()> {
    println!("Available serial ports:");
    let ports = serialport::available_ports()
        .map_err(|e| anyhow!("listing serial ports failed: {e}"))?;
    let filtered: Vec<_> = ports
        .into_iter()
        .filter(|port| {
            #[cfg(not(windows))]
            { port.port_name.contains("/tty.")
                || port.port_name.contains("/cu.")
                || port.port_name.contains("/ttyUSB")
                || port.port_name.contains("/ttyACM") }
            #[cfg(windows)]
            { true }
        })
        .collect();

    if filtered.is_empty() {
        println!("  No ports found");
        return Ok(());
    }

    #[derive(Tabled)]
    struct Row {
        #[tabled(rename = "Port")]
        port: String,
        #[tabled(rename = "Type")]
        kind: String,
        #[tabled(rename = "Info")]
        info: String,
    }

    let rows: Vec<Row> = filtered.iter().map(|port| match &port.port_type {
        SerialPortType::UsbPort(info) => Row {
            port: port.port_name.clone(),
            kind: "USB".into(),
            info: format!(
                "{} ({:04x}:{:04x})",
                info.product.clone().unwrap_or_else(|| "Unknown".into()),
                info.vid, info.pid
            ),
        },
        SerialPortType::BluetoothPort => Row {
            port: port.port_name.clone(), kind: "Bluetooth".into(), info: String::new(),
        },
        SerialPortType::PciPort => Row {
            port: port.port_name.clone(), kind: "PCI".into(), info: String::new(),
        },
        SerialPortType::Unknown => Row {
            port: port.port_name.clone(), kind: "Unknown".into(), info: String::new(),
        },
    }).collect();

    let mut table = Table::new(rows);
    table.with(Style::psql());
    println!("{table}");
    Ok(())
}

fn print_register_map() {
    println!("Riden RD60xx Modbus holding register map");
    println!("(source: https://github.com/Baldanos/rd6006/blob/master/registers.md)");
    println!();

    #[derive(Tabled)]
    struct Row<'a> { #[tabled(rename = "Reg")] reg: u16, #[tabled(rename = "Name")] name: &'a str, #[tabled(rename = "Notes")] notes: &'a str }

    let rows = [
        Row { reg: 0,  name: "ID",                 notes: "Device model identifier" },
        Row { reg: 1,  name: "Serial number high", notes: "S/N high 16 bits" },
        Row { reg: 2,  name: "Serial number low",  notes: "S/N low 16 bits" },
        Row { reg: 3,  name: "Firmware version",   notes: "value/100 = version" },
        Row { reg: 4,  name: "Temp °C sign",       notes: "0=+, 1=-" },
        Row { reg: 5,  name: "Temp °C",            notes: "" },
        Row { reg: 8,  name: "Voltage set",        notes: "scaled by device decimals" },
        Row { reg: 9,  name: "Current set",        notes: "scaled by device decimals" },
        Row { reg: 10, name: "Voltage display",    notes: "actual output voltage" },
        Row { reg: 11, name: "Current display",    notes: "actual output current" },
        Row { reg: 12, name: "Power high",         notes: "high 16 bits of power" },
        Row { reg: 13, name: "Power low",          notes: "low 16 bits" },
        Row { reg: 14, name: "Voltage input",      notes: "PSU input rail" },
        Row { reg: 15, name: "Keypad lock",        notes: "1=locked" },
        Row { reg: 16, name: "Protection status",  notes: "1=OVP, 2=OCP" },
        Row { reg: 17, name: "CV/CC",              notes: "0=CV, 1=CC" },
        Row { reg: 18, name: "Output enable",      notes: "1=on" },
        Row { reg: 19, name: "Change preset",      notes: "Active memory slot" },
        Row { reg: 32, name: "Battery mode",       notes: "1=active" },
        Row { reg: 33, name: "Battery voltage",    notes: "" },
        Row { reg: 38, name: "Ah high",            notes: "" },
        Row { reg: 39, name: "Ah low",             notes: "" },
        Row { reg: 40, name: "Wh high",            notes: "" },
        Row { reg: 41, name: "Wh low",             notes: "" },
        Row { reg: 48, name: "Year",               notes: "RTC" },
        Row { reg: 49, name: "Month",              notes: "RTC" },
        Row { reg: 50, name: "Day",                notes: "RTC" },
        Row { reg: 51, name: "Hour",               notes: "RTC" },
        Row { reg: 52, name: "Minute",             notes: "RTC" },
        Row { reg: 53, name: "Second",             notes: "RTC" },
        Row { reg: 54, name: "Cal commit",         notes: "Write 0x1501 to persist 55..62 to NVRAM" },
        Row { reg: 55, name: "Target V Offset",   notes: "Calibration" },
        Row { reg: 56, name: "Target V Scale",    notes: "Calibration" },
        Row { reg: 57, name: "Display V Offset",  notes: "Calibration" },
        Row { reg: 58, name: "Display V Scale",   notes: "Calibration" },
        Row { reg: 59, name: "Target I Offset",   notes: "Calibration" },
        Row { reg: 60, name: "Target I Scale",    notes: "Calibration" },
        Row { reg: 61, name: "Display I Offset",  notes: "Calibration" },
        Row { reg: 62, name: "Display I Scale",   notes: "Calibration" },
        Row { reg: 66, name: "Settings Take ok",   notes: "" },
        Row { reg: 67, name: "Settings Take out",  notes: "" },
        Row { reg: 68, name: "Settings Boot pow",  notes: "" },
        Row { reg: 69, name: "Settings Buzzer",    notes: "" },
        Row { reg: 70, name: "Settings Logo",      notes: "" },
        Row { reg: 71, name: "Settings Language",  notes: "" },
        Row { reg: 72, name: "Settings Backlight", notes: "" },
        Row { reg: 80, name: "M0..M9 base",        notes: "4 regs each: V, A, OVP, OCP" },
    ];

    let mut t = Table::new(rows);
    t.with(Style::psql());
    println!("{t}");
    println!();
    println!("Known device variants:");
    for d in DEVICE_TABLE {
        println!(
            "  {:<8} id={}  {:>4.1} V max  {:>5.1} A max  Vdec={}  Idec={}",
            d.name, d.id, d.max_voltage, d.max_current, d.voltage_decimals, d.current_decimals
        );
    }
}
