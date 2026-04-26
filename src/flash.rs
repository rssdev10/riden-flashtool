// Riden RD60xx Firmware & Calibration Tool
// Licensed under the MIT License. See LICENSE.txt.
//
// Originally based on https://github.com/tjko/riden-flashtool/blob/main/flash-rd.py
//
// Firmware flashing logic. The bootloader speaks a custom ASCII protocol
// (queryd / upfirm / getinf) on the same serial line that the application
// uses for Modbus.

use anyhow::{anyhow, bail, Context, Result};
use serialport::SerialPort;
use std::io::{self, Read, Write};
use std::thread;
use std::time::Duration;

use crate::common::{lookup_device, model_name, supported_models_csv, DeviceInfo, ModbusClient};

pub struct FirmwareUpdater {
    pub port: Box<dyn SerialPort>,
    pub verbose: bool,
}

impl FirmwareUpdater {
    pub fn new(port: Box<dyn SerialPort>, verbose: bool) -> Self {
        Self { port, verbose }
    }

    fn write(&mut self, data: &[u8]) -> Result<()> {
        if self.verbose {
            println!("TX [{}]: {:02X?}", data.len(), data);
        }
        self.port.write_all(data).context("serial write failed")?;
        self.port.flush().ok();
        Ok(())
    }

    fn read(&mut self, count: usize) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; count];
        let n = self.port.read(&mut buf).context("serial read failed")?;
        buf.truncate(n);
        if self.verbose {
            println!("RX [{}]: {:02X?}", buf.len(), buf);
        }
        Ok(buf)
    }

    /// Make sure the device is in the bootloader. If it is not, switch from
    /// Modbus mode by writing the reboot register and wait for the bootloader
    /// to come up.
    pub fn ensure_bootloader(&mut self) -> Result<()> {
        println!("Checking if device is in bootloader mode...");
        self.write(b"queryd\r\n")?;
        let res = self.read(4)?;
        if res == b"boot" {
            println!("  yes, already in bootloader.");
            return Ok(());
        }
        println!("  no, switching from application mode.");

        self.port.set_timeout(Duration::from_secs(5)).ok();

        // Hand the port to a temporary Modbus client to query identity and
        // request a reboot into the bootloader.
        let mut probe_port = self
            .port
            .try_clone()
            .context("failed to clone serial port for Modbus probe")?;
        probe_port.set_timeout(Duration::from_secs(2)).ok();

        let mut modbus = ModbusClient::new(probe_port, self.verbose);
        let regs = modbus
            .read_registers(crate::common::reg::ID, 4)
            .context("failed to identify device via Modbus")?;
        let model = regs[0];
        let fw = regs[3] as f32 / 100.0;
        println!(
            "Found device via Modbus: {} ({}) v{:.2}",
            model_name(model),
            model,
            fw
        );

        println!("Rebooting into bootloader mode...");
        // Write 0x1601 to register 0x0100 to reboot.
        modbus
            .write_register(
                crate::common::reg::REBOOT_REGISTER,
                crate::common::reg::REBOOT_MAGIC,
            )
            .ok();
        thread::sleep(Duration::from_secs(3));
        Ok(())
    }

    /// Read device info from the bootloader (`getinf` command).
    pub fn bootloader_info(&mut self) -> Result<DeviceInfo> {
        self.write(b"getinf\r\n")?;
        let res = self.read(13)?;
        if res.len() != 13 || &res[0..3] != b"inf" {
            bail!("Invalid bootloader response: {:?}", res);
        }
        let serial = u32::from_be_bytes([res[6], res[5], res[4], res[3]]);
        let model = u16::from_be_bytes([res[8], res[7]]);
        let fw_version = res[11] as f32 / 100.0;
        Ok(DeviceInfo {
            model,
            serial,
            fw_version,
            spec: lookup_device(model),
        })
    }

    pub fn update_firmware(&mut self, firmware: &[u8]) -> Result<()> {
        self.port.set_timeout(Duration::from_secs(5)).ok();
        self.write(b"upfirm\r\n")?;
        let res = self.read(6)?;
        if res != b"upredy" {
            bail!("Failed to initiate flashing, got: {:?}", res);
        }

        print!("Updating firmware");
        io::stdout().flush().ok();

        for chunk in firmware.chunks(64) {
            self.write(chunk)?;
            let res = self.read(2)?;
            if res != b"OK" {
                bail!("Flash failed (chunk rejected): {:?}", res);
            }
            print!(".");
            io::stdout().flush().ok();
        }
        println!();
        Ok(())
    }
}

/// Top-level flash command. Mirrors the original behaviour from main.rs but
/// uses the new helpers.
pub fn run_flash(port_name: &str, firmware_path: &str, baud: u32, force: bool, verbose: bool) -> Result<()> {
    println!("Serial port: {} ({} bps)", port_name, baud);

    let firmware = std::fs::read(firmware_path)
        .with_context(|| format!("Failed to read firmware {firmware_path}"))?;
    println!("Firmware image size: {} bytes", firmware.len());

    let port = serialport::new(port_name, baud)
        .timeout(crate::common::DEFAULT_TIMEOUT)
        .open()
        .map_err(|e| anyhow!("Failed to open serial port: {e}"))?;

    let mut updater = FirmwareUpdater::new(port, verbose);
    updater.ensure_bootloader()?;
    let info = updater.bootloader_info()?;

    println!("Device information from bootloader:");
    println!("    Model: {} ({})", info.name(), info.model);
    println!(" Firmware: v{:.2}", info.fw_version);
    println!("      S/N: {:08}", info.serial);

    if info.spec.is_none() {
        if force {
            eprintln!("⚠️  Device model {} is not officially supported.", info.name());
            eprintln!("⚠️  Proceeding with --force. This may permanently damage your device!");
        } else {
            eprintln!(
                "❌ Device model {} ({}) is not supported.",
                info.name(), info.model
            );
            eprintln!("   Supported models: {}", supported_models_csv());
            eprintln!("   Use --force to bypass this check (DANGEROUS).");
            bail!("Unsupported device model");
        }
    }

    updater.update_firmware(&firmware)?;
    println!("Firmware update complete.");
    Ok(())
}
