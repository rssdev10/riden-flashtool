// Riden RD60xx Firmware & Calibration Tool
// Licensed under the MIT License. See LICENSE.txt.
//
// Common protocol layer: Modbus RTU client and device table.
//
// Documentation references:
//   * https://github.com/Baldanos/rd6006/blob/master/registers.md
//   * https://fdi.sk/posts/riden-cal/
//   * https://github.com/simeonmiteff/cal-riden-psu

use anyhow::{anyhow, bail, Context, Result};
use serialport::{ClearBuffer, SerialPort};
use std::io::{Read, Write};
use std::time::Duration;

pub const DEFAULT_BAUD_RATE: u32 = 115_200;
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(2);
pub const MODBUS_UNIT: u8 = 0x01;

// ---------------------------------------------------------------------------
// Device table
// ---------------------------------------------------------------------------

/// Static description of a Riden device variant.
///
/// `current_decimals` is the number of decimals used in the protocol for the
/// current registers (e.g. 3 means register value 1500 represents 1.500 A).
/// `voltage_decimals` is the same for voltage.
#[derive(Debug, Clone, Copy)]
pub struct DeviceSpec {
    pub id: u16,
    pub name: &'static str,
    pub max_voltage: f64,
    pub max_current: f64,
    pub voltage_decimals: u8,
    pub current_decimals: u8,
}

pub const DEVICE_TABLE: &[DeviceSpec] = &[
    DeviceSpec { id: 60062, name: "RD6006",  max_voltage: 60.0, max_current: 6.0,  voltage_decimals: 2, current_decimals: 3 },
    DeviceSpec { id: 60065, name: "RD6006P", max_voltage: 60.0, max_current: 6.0,  voltage_decimals: 3, current_decimals: 4 },
    DeviceSpec { id: 60066, name: "RD6006W", max_voltage: 60.0, max_current: 6.0,  voltage_decimals: 2, current_decimals: 3 },
    DeviceSpec { id: 60121, name: "RD6012",  max_voltage: 60.0, max_current: 12.0, voltage_decimals: 2, current_decimals: 2 },
    DeviceSpec { id: 60125, name: "RD6012P", max_voltage: 60.0, max_current: 12.0, voltage_decimals: 3, current_decimals: 3 },
    DeviceSpec { id: 60181, name: "RD6018",  max_voltage: 60.0, max_current: 18.0, voltage_decimals: 2, current_decimals: 2 },
    DeviceSpec { id: 60241, name: "RD6024",  max_voltage: 60.0, max_current: 24.0, voltage_decimals: 2, current_decimals: 2 },
    DeviceSpec { id: 60301, name: "RD6030",  max_voltage: 60.0, max_current: 30.0, voltage_decimals: 2, current_decimals: 2 },
];

pub fn lookup_device(model: u16) -> Option<&'static DeviceSpec> {
    DEVICE_TABLE.iter().find(|d| d.id == model)
}

pub fn model_name(model: u16) -> String {
    lookup_device(model)
        .map(|d| d.name.to_string())
        .unwrap_or_else(|| format!("RD{}", model / 10))
}

pub fn supported_models_csv() -> String {
    DEVICE_TABLE
        .iter()
        .map(|d| d.name)
        .collect::<Vec<_>>()
        .join(", ")
}

// ---------------------------------------------------------------------------
// Modbus register map (Riden RD60xx)
// ---------------------------------------------------------------------------
// Source: https://github.com/Baldanos/rd6006/blob/master/registers.md

#[allow(dead_code)]
pub mod reg {
    pub const ID: u16 = 0;
    pub const SN_HIGH: u16 = 1;
    pub const SN_LOW: u16 = 2;
    pub const FW_VERSION: u16 = 3;
    pub const TEMP_C_SIGN: u16 = 4;
    pub const TEMP_C: u16 = 5;
    pub const VOLTAGE_SET: u16 = 8;
    pub const CURRENT_SET: u16 = 9;
    pub const VOLTAGE_DISPLAY: u16 = 10;
    pub const CURRENT_DISPLAY: u16 = 11;
    pub const VOLTAGE_INPUT: u16 = 14;
    pub const KEYPAD_LOCK: u16 = 15;
    pub const PROTECTION_STATUS: u16 = 16;
    pub const CV_CC: u16 = 17;
    pub const OUTPUT_ENABLE: u16 = 18;

    pub const RTC_YEAR: u16 = 48;
    pub const RTC_MONTH: u16 = 49;
    pub const RTC_DAY: u16 = 50;
    pub const RTC_HOUR: u16 = 51;
    pub const RTC_MINUTE: u16 = 52;
    pub const RTC_SECOND: u16 = 53;

    pub const CAL_COMMIT: u16 = 54;
    pub const CAL_FIRST: u16 = 55; // TARGET_V_OFFSET
    pub const CAL_LAST: u16 = 62;  // DISPLAY_I_SCALE
    pub const CAL_COMMIT_MAGIC: u16 = 0x1501; // 5377

    pub const OVP: u16 = 82; // M0 registers
    pub const OCP: u16 = 83;

    // Memory presets M0..M9 occupy 4 registers each starting at 80:
    // V, A, OVP, OCP.
    pub const MEMORY_BASE: u16 = 80;
    pub const MEMORY_COUNT: u16 = 9;
    pub const MEMORY_STRIDE: u16 = 4;

    // Bootloader trigger
    pub const REBOOT_REGISTER: u16 = 0x0100;
    pub const REBOOT_MAGIC: u16 = 0x1601;
}

// ---------------------------------------------------------------------------
// Modbus RTU helpers
// ---------------------------------------------------------------------------

/// Standard Modbus RTU CRC-16 (polynomial 0xA001, init 0xFFFF, no reflection).
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &b in data {
        crc ^= b as u16;
        for _ in 0..8 {
            if crc & 0x0001 != 0 {
                crc = (crc >> 1) ^ 0xA001;
            } else {
                crc >>= 1;
            }
        }
    }
    crc
}

fn append_crc(buf: &mut Vec<u8>) {
    let crc = crc16(buf);
    buf.push((crc & 0xFF) as u8);
    buf.push((crc >> 8) as u8);
}

fn verify_crc(data: &[u8]) -> Result<()> {
    if data.len() < 4 {
        bail!("Response too short ({} bytes)", data.len());
    }
    let payload_len = data.len() - 2;
    let received = u16::from_le_bytes([data[payload_len], data[payload_len + 1]]);
    let expected = crc16(&data[..payload_len]);
    if received != expected {
        bail!("CRC mismatch (expected {:04X}, got {:04X})", expected, received);
    }
    Ok(())
}

/// Thin Modbus RTU client built on top of a serial port.
pub struct ModbusClient {
    pub port: Box<dyn SerialPort>,
    pub verbose: bool,
    pub unit: u8,
}

impl ModbusClient {
    pub fn new(port: Box<dyn SerialPort>, verbose: bool) -> Self {
        Self { port, verbose, unit: MODBUS_UNIT }
    }

    /// Discard any bytes sitting in the OS receive buffer.
    /// Call this before sending a new Modbus request that follows an
    /// interactive prompt, to prevent stale bytes from confusing framing.
    pub fn flush_input(&mut self) {
        self.port.clear(ClearBuffer::Input).ok();
    }

    fn write_frame(&mut self, frame: &[u8]) -> Result<()> {
        if self.verbose {
            println!("TX [{}]: {:02X?}", frame.len(), frame);
        }
        self.port.write_all(frame).context("serial write failed")?;
        self.port.flush().ok();
        Ok(())
    }

    fn read_exact(&mut self, expected: usize) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; expected];
        let mut filled = 0;
        while filled < expected {
            match self.port.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                    if filled == 0 {
                        return Err(anyhow!("Modbus read timed out"));
                    }
                    break;
                }
                Err(e) => return Err(anyhow!("Modbus read error: {e}")),
            }
        }
        buf.truncate(filled);
        if self.verbose {
            println!("RX [{}]: {:02X?}", buf.len(), buf);
        }
        Ok(buf)
    }

    /// Modbus function 0x03: read holding registers.
    pub fn read_registers(&mut self, address: u16, count: u16) -> Result<Vec<u16>> {
        // Flush stale input bytes before every request. This is especially
        // important after interactive prompts where the port has been idle.
        self.port.clear(ClearBuffer::Input).ok();
        let mut req = vec![
            self.unit, 0x03,
            (address >> 8) as u8, (address & 0xFF) as u8,
            (count >> 8) as u8,   (count & 0xFF) as u8,
        ];
        append_crc(&mut req);
        self.write_frame(&req)?;

        let expected = 5 + 2 * count as usize;
        let resp = self.read_exact(expected)?;
        if resp.len() < expected {
            bail!("Short read: got {} of {} bytes", resp.len(), expected);
        }
        verify_crc(&resp)?;
        if resp[0] != self.unit || resp[1] != 0x03 {
            bail!("Unexpected response header: {:02X?}", &resp[..2.min(resp.len())]);
        }
        let bytes = resp[2] as usize;
        if bytes != 2 * count as usize {
            bail!("Unexpected payload length {bytes}");
        }
        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count as usize {
            out.push(u16::from_be_bytes([resp[3 + 2 * i], resp[4 + 2 * i]]));
        }
        Ok(out)
    }

    /// Modbus function 0x06: write single holding register.
    pub fn write_register(&mut self, address: u16, value: u16) -> Result<()> {
        self.port.clear(ClearBuffer::Input).ok();
        let mut req = vec![
            self.unit, 0x06,
            (address >> 8) as u8, (address & 0xFF) as u8,
            (value >> 8) as u8,   (value & 0xFF) as u8,
        ];
        append_crc(&mut req);
        self.write_frame(&req)?;

        let resp = self.read_exact(8)?;
        // RD60xx may answer 1-byte ACK (0xFC) for the bootloader-trigger
        // write. For ordinary register writes a full echo is returned.
        if resp.len() == 1 {
            return Ok(());
        }
        if resp.len() < 8 {
            bail!("Short response writing register {address}: {resp:02X?}");
        }
        verify_crc(&resp)?;
        if resp[..6] != req[..6] {
            bail!("Echo mismatch on write to register {address}");
        }
        Ok(())
    }

    /// Modbus function 0x10: write multiple holding registers.
    pub fn write_registers(&mut self, address: u16, values: &[u16]) -> Result<()> {
        let count = values.len() as u16;
        let byte_count = (values.len() * 2) as u8;
        let mut req = vec![
            self.unit, 0x10,
            (address >> 8) as u8, (address & 0xFF) as u8,
            (count >> 8) as u8,   (count & 0xFF) as u8,
            byte_count,
        ];
        for v in values {
            req.push((v >> 8) as u8);
            req.push((v & 0xFF) as u8);
        }
        append_crc(&mut req);
        self.write_frame(&req)?;

        let resp = self.read_exact(8)?;
        if resp.len() < 8 {
            bail!("Short response writing block at {address}");
        }
        verify_crc(&resp)?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// High-level Riden device wrapper
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub model: u16,
    pub serial: u32,
    pub fw_version: f32,
    pub spec: Option<&'static DeviceSpec>,
}

impl DeviceInfo {
    pub fn name(&self) -> String {
        model_name(self.model)
    }
}

pub struct RidenDevice {
    pub modbus: ModbusClient,
    pub port_name: String,
    pub baud: u32,
}

impl RidenDevice {
    pub fn open(port_name: &str, baud: u32, verbose: bool) -> Result<Self> {
        let port = serialport::new(port_name, baud)
            .timeout(DEFAULT_TIMEOUT)
            .open()
            .with_context(|| format!("Failed to open serial port {port_name}"))?;
        Ok(Self {
            modbus: ModbusClient::new(port, verbose),
            port_name: port_name.to_string(),
            baud,
        })
    }

    /// Reopen the serial port. Use this when a Modbus call fails after
    /// a long interactive pause (OS may have dropped the port state).
    pub fn reopen(&mut self) -> Result<()> {
        let port = serialport::new(&self.port_name, self.baud)
            .timeout(DEFAULT_TIMEOUT)
            .open()
            .with_context(|| format!("Failed to reopen serial port {}", self.port_name))?;
        self.modbus.port = port;
        Ok(())
    }

    /// Flush the input buffer. Does not reconnect.
    pub fn flush_input(&mut self) {
        self.modbus.flush_input();
    }

    pub fn identify(&mut self) -> Result<DeviceInfo> {
        let regs = self.modbus.read_registers(reg::ID, 4)?;
        let model = regs[0];
        let serial = ((regs[1] as u32) << 16) | (regs[2] as u32);
        let fw_version = regs[3] as f32 / 100.0;
        Ok(DeviceInfo { model, serial, fw_version, spec: lookup_device(model) })
    }

    pub fn set_keypad_lock(&mut self, locked: bool) -> Result<()> {
        self.modbus.write_register(reg::KEYPAD_LOCK, if locked { 1 } else { 0 })
    }

    pub fn set_output(&mut self, on: bool) -> Result<()> {
        self.modbus.write_register(reg::OUTPUT_ENABLE, if on { 1 } else { 0 })
    }

    pub fn set_voltage(&mut self, v: f64, spec: &DeviceSpec) -> Result<()> {
        let scaled = (v * 10f64.powi(spec.voltage_decimals as i32)).round() as i64;
        if !(0..=u16::MAX as i64).contains(&scaled) {
            bail!("Voltage {v} out of range");
        }
        self.modbus.write_register(reg::VOLTAGE_SET, scaled as u16)
    }

    pub fn set_current(&mut self, a: f64, spec: &DeviceSpec) -> Result<()> {
        let scaled = (a * 10f64.powi(spec.current_decimals as i32)).round() as i64;
        if !(0..=u16::MAX as i64).contains(&scaled) {
            bail!("Current {a} out of range");
        }
        self.modbus.write_register(reg::CURRENT_SET, scaled as u16)
    }

    pub fn set_over_voltage_protection(&mut self, v: f64, spec: &DeviceSpec) -> Result<()> {
        let scaled = (v * 10f64.powi(spec.voltage_decimals as i32)).round() as i64;
        if !(0..=u16::MAX as i64).contains(&scaled) || v > spec.max_voltage {
            bail!("Voltage {v} out of range");
        }
        self.modbus.write_register(reg::OVP, scaled as u16)
    }

    pub fn set_over_current_protection(&mut self, a: f64, spec: &DeviceSpec) -> Result<()> {
        let scaled = (a * 10f64.powi(spec.current_decimals as i32)).round() as i64;
        if !(0..=u16::MAX as i64).contains(&scaled) || a > spec.max_current {
            bail!("Current {a} out of range");
        }
        self.modbus.write_register(reg::OCP, scaled as u16)
    }

    pub fn read_voltage_display(&mut self, spec: &DeviceSpec) -> Result<f64> {
        let v = self.modbus.read_registers(reg::VOLTAGE_DISPLAY, 1)?[0];
        Ok(v as f64 / 10f64.powi(spec.voltage_decimals as i32))
    }

    pub fn read_current_display(&mut self, spec: &DeviceSpec) -> Result<f64> {
        let v = self.modbus.read_registers(reg::CURRENT_DISPLAY, 1)?[0];
        Ok(v as f64 / 10f64.powi(spec.current_decimals as i32))
    }
}
