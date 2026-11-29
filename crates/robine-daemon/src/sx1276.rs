//! SX1276 / RFM95 LoRa modem over Linux spidev (port of
//! `RobineWake.LoRa.Driver.SX1276`).
//!
//! Register-level, like v1: the modem is put in continuous receive and its
//! IRQ flags are polled, so DIO0 is not wired. 868.1 MHz, 125 kHz, SF9,
//! CR 4/5, 8-symbol preamble, explicit header, payload CRC, sync word 0x12.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use crate::lora::{Metadata, Radio};

const REG_FIFO: u8 = 0x00;
const REG_OP_MODE: u8 = 0x01;
const REG_FREQUENCY_MSB: u8 = 0x06;
const REG_PA_CONFIG: u8 = 0x09;
const REG_LNA: u8 = 0x0C;
const REG_FIFO_ADDRESS_POINTER: u8 = 0x0D;
const REG_FIFO_TX_BASE: u8 = 0x0E;
const REG_FIFO_RX_BASE: u8 = 0x0F;
const REG_FIFO_RX_CURRENT: u8 = 0x10;
const REG_IRQ_FLAGS: u8 = 0x12;
const REG_RX_BYTES: u8 = 0x13;
const REG_PACKET_SNR: u8 = 0x19;
const REG_PACKET_RSSI: u8 = 0x1A;
const REG_MODEM_CONFIG_1: u8 = 0x1D;
const REG_MODEM_CONFIG_2: u8 = 0x1E;
const REG_PREAMBLE_MSB: u8 = 0x20;
const REG_PAYLOAD_LENGTH: u8 = 0x22;
const REG_MAX_PAYLOAD_LENGTH: u8 = 0x23;
const REG_MODEM_CONFIG_3: u8 = 0x26;
const REG_SYNC_WORD: u8 = 0x39;
const REG_VERSION: u8 = 0x42;

const MODE_LORA_SLEEP: u8 = 0x80;
const MODE_LORA_STANDBY: u8 = 0x81;
const MODE_LORA_TRANSMIT: u8 = 0x83;
const MODE_LORA_RECEIVE_CONTINUOUS: u8 = 0x85;

const IRQ_RX_DONE: u8 = 0x40;
const IRQ_PAYLOAD_CRC_ERROR: u8 = 0x20;
const IRQ_TX_DONE: u8 = 0x08;
const EXPECTED_VERSION: u8 = 0x12;
const OSCILLATOR_HZ: u64 = 32_000_000;
const MAXIMUM_PACKET_BYTES: usize = 255;
const TRANSMIT_TIMEOUT: Duration = Duration::from_millis(3_000);
const SPI_SPEED_HZ: u32 = 4_000_000;

/// `lora_options` of `config/target.exs`.
#[derive(Clone, Debug)]
pub struct Options {
    pub frequency_hz: u64,
    pub bandwidth_hz: u32,
    pub spreading_factor: u8,
    pub coding_rate: u8,
    pub sync_word: u8,
    pub tx_power_dbm: i32,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            frequency_hz: 868_100_000,
            bandwidth_hz: 125_000,
            spreading_factor: 9,
            coding_rate: 5,
            sync_word: 0x12,
            tx_power_dbm: 14,
        }
    }
}

/// One full-duplex SPI transfer: the bytes clocked in while `tx` goes out.
pub trait Spi: Send {
    fn transfer(&mut self, tx: &[u8]) -> io::Result<Vec<u8>>;
}

/// `/dev/spidevB.C`, mode 0, 4 MHz, 8-bit words.
pub struct Spidev(File);

// <linux/spi/spidev.h>: _IOW('k', nr, size).
const fn iow(nr: u64, size: u64) -> u64 {
    (1 << 30) | (size << 16) | ((b'k' as u64) << 8) | nr
}
const SPI_IOC_WR_MODE: u64 = iow(1, 1);
const SPI_IOC_WR_MAX_SPEED_HZ: u64 = iow(4, 4);
const SPI_IOC_MESSAGE_1: u64 = iow(0, std::mem::size_of::<SpiIocTransfer>() as u64);

/// `struct spi_ioc_transfer`.
#[repr(C)]
#[derive(Default)]
struct SpiIocTransfer {
    tx_buf: u64,
    rx_buf: u64,
    len: u32,
    speed_hz: u32,
    delay_usecs: u16,
    bits_per_word: u8,
    cs_change: u8,
    tx_nbits: u8,
    rx_nbits: u8,
    word_delay_usecs: u8,
    pad: u8,
}

impl Spidev {
    pub fn open(path: &str) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let mode: u8 = 0;
        let speed: u32 = SPI_SPEED_HZ;
        // SAFETY: both ioctls read one value of the size encoded in the request.
        unsafe {
            if libc::ioctl(file.as_raw_fd(), SPI_IOC_WR_MODE as _, &mode) < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::ioctl(file.as_raw_fd(), SPI_IOC_WR_MAX_SPEED_HZ as _, &speed) < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(Self(file))
    }
}

impl Spi for Spidev {
    fn transfer(&mut self, tx: &[u8]) -> io::Result<Vec<u8>> {
        let mut rx = vec![0u8; tx.len()];
        let transfer = SpiIocTransfer {
            tx_buf: tx.as_ptr() as u64,
            rx_buf: rx.as_mut_ptr() as u64,
            len: tx.len() as u32,
            speed_hz: SPI_SPEED_HZ,
            ..SpiIocTransfer::default()
        };
        // SAFETY: the buffers outlive the call and are `len` bytes long.
        let result = unsafe { libc::ioctl(self.0.as_raw_fd(), SPI_IOC_MESSAGE_1 as _, &transfer) };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(rx)
    }
}

pub struct Sx1276<S: Spi> {
    spi: S,
}

impl Sx1276<Spidev> {
    /// `open/1`: `bus` is the spidev path, e.g. `/dev/spidev0.0`.
    pub fn open(bus: &str, options: &Options) -> Result<Self, String> {
        let spi = Spidev::open(bus).map_err(|error| format!("{bus}: {error}"))?;
        Self::initialize(spi, options)
    }
}

impl<S: Spi> Sx1276<S> {
    /// Checks `RegVersion` then configures the modem and starts receiving.
    pub fn initialize(spi: S, options: &Options) -> Result<Self, String> {
        let mut radio = Self { spi };
        let version = radio.read(REG_VERSION)?;
        if version != EXPECTED_VERSION {
            return Err(format!("{{:unexpected_sx1276_version, {version}}}"));
        }
        radio.configure(options)?;
        Ok(radio)
    }

    fn configure(&mut self, options: &Options) -> Result<(), String> {
        if options.bandwidth_hz != 125_000 {
            return Err(format!(
                "{{:unsupported_lora_bandwidth, {}}}",
                options.bandwidth_hz
            ));
        }
        let bandwidth_bits: u8 = 7;
        if !(7..=12).contains(&options.spreading_factor)
            || !(5..=8).contains(&options.coding_rate)
            || !(2..=17).contains(&options.tx_power_dbm)
        {
            return Err(":invalid_lora_options".into());
        }
        let frequency = (options.frequency_hz * 524_288 + OSCILLATOR_HZ / 2) / OSCILLATOR_HZ;
        let modem_config_1 = (bandwidth_bits << 4) | ((options.coding_rate - 4) << 1);
        let modem_config_2 = (options.spreading_factor << 4) | 0x04;
        let symbol_ms =
            f64::from(1u32 << options.spreading_factor) / f64::from(options.bandwidth_hz) * 1_000.0;
        let low_data_rate_optimization = if symbol_ms > 16.0 { 0x08 } else { 0 };
        let modem_config_3 = 0x04 | low_data_rate_optimization;
        let pa_config = 0x80 | (options.tx_power_dbm - 2).clamp(0, 15) as u8;

        for (register, value) in [
            (REG_OP_MODE, MODE_LORA_SLEEP),
            (REG_FREQUENCY_MSB, (frequency >> 16) as u8),
            (REG_FREQUENCY_MSB + 1, (frequency >> 8) as u8),
            (REG_FREQUENCY_MSB + 2, frequency as u8),
            (REG_FIFO_TX_BASE, 0),
            (REG_FIFO_RX_BASE, 0),
            (REG_LNA, 0x23),
            (REG_MODEM_CONFIG_1, modem_config_1),
            (REG_MODEM_CONFIG_2, modem_config_2),
            (REG_MODEM_CONFIG_3, modem_config_3),
            (REG_PREAMBLE_MSB, 0),
            (REG_PREAMBLE_MSB + 1, 8),
            (REG_MAX_PAYLOAD_LENGTH, MAXIMUM_PACKET_BYTES as u8),
            (REG_SYNC_WORD, options.sync_word),
            (REG_PA_CONFIG, pa_config),
            (REG_IRQ_FLAGS, 0xFF),
        ] {
            self.write(register, value)?;
        }
        self.resume_receive()
    }

    fn receive_ready_packet(&mut self, flags: u8) -> Result<(Vec<u8>, Metadata), String> {
        let count = self.read(REG_RX_BYTES)?;
        let current = self.read(REG_FIFO_RX_CURRENT)?;
        self.write(REG_FIFO_ADDRESS_POINTER, current)?;
        let payload = self.read_burst(REG_FIFO, count as usize)?;
        let raw_snr = self.read(REG_PACKET_SNR)?;
        let raw_rssi = self.read(REG_PACKET_RSSI)?;
        self.write(REG_IRQ_FLAGS, flags)?;
        Ok((
            payload,
            Metadata {
                snr_db: f64::from(raw_snr as i8) / 4.0,
                rssi_dbm: -157 + i32::from(raw_rssi),
            },
        ))
    }

    fn resume_receive(&mut self) -> Result<(), String> {
        self.write(REG_FIFO_ADDRESS_POINTER, 0)?;
        self.write(REG_IRQ_FLAGS, 0xFF)?;
        self.write(REG_OP_MODE, MODE_LORA_RECEIVE_CONTINUOUS)
    }

    fn send(&mut self, payload: &[u8]) -> Result<(), String> {
        self.write(REG_OP_MODE, MODE_LORA_STANDBY)?;
        self.write(REG_FIFO_ADDRESS_POINTER, 0)?;
        self.write_burst(REG_FIFO, payload)?;
        self.write(REG_PAYLOAD_LENGTH, payload.len() as u8)?;
        self.write(REG_IRQ_FLAGS, 0xFF)?;
        self.write(REG_OP_MODE, MODE_LORA_TRANSMIT)?;
        let started = Instant::now();
        loop {
            if self.read(REG_IRQ_FLAGS)? & IRQ_TX_DONE != 0 {
                return self.write(REG_IRQ_FLAGS, IRQ_TX_DONE);
            }
            if started.elapsed() >= TRANSMIT_TIMEOUT {
                return Err(":lora_transmit_timeout".into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn exchange(&mut self, tx: &[u8]) -> Result<Vec<u8>, String> {
        let rx = self.spi.transfer(tx).map_err(|error| error.to_string())?;
        if rx.len() != tx.len() {
            return Err(format!("{{:invalid_spi_response, {rx:?}}}"));
        }
        Ok(rx)
    }

    fn read(&mut self, address: u8) -> Result<u8, String> {
        Ok(self.exchange(&[address & 0x7F, 0])?[1])
    }

    fn write(&mut self, address: u8, value: u8) -> Result<(), String> {
        self.exchange(&[address | 0x80, value]).map(|_| ())
    }

    fn read_burst(&mut self, address: u8, count: usize) -> Result<Vec<u8>, String> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let mut tx = vec![0u8; count + 1];
        tx[0] = address & 0x7F;
        Ok(self.exchange(&tx)?.split_off(1))
    }

    fn write_burst(&mut self, address: u8, payload: &[u8]) -> Result<(), String> {
        let mut tx = Vec::with_capacity(payload.len() + 1);
        tx.push(address | 0x80);
        tx.extend_from_slice(payload);
        self.exchange(&tx).map(|_| ())
    }
}

impl<S: Spi> Radio for Sx1276<S> {
    fn receive(&mut self) -> Result<Option<(Vec<u8>, Metadata)>, String> {
        let flags = self.read(REG_IRQ_FLAGS)?;
        if flags & IRQ_RX_DONE == 0 {
            return Ok(None);
        }
        if flags & IRQ_PAYLOAD_CRC_ERROR != 0 {
            self.write(REG_IRQ_FLAGS, flags)?;
            return Ok(None);
        }
        self.receive_ready_packet(flags).map(Some)
    }

    fn transmit(&mut self, payload: &[u8]) -> Result<(), String> {
        if payload.len() > MAXIMUM_PACKET_BYTES {
            return Err(":lora_packet_too_large".into());
        }
        let result = self.send(payload);
        let _ = self.resume_receive();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// The SX1276 register file and its FIFO, as seen over SPI.
    #[derive(Default)]
    struct Chip {
        registers: Vec<u8>,
        fifo: Vec<u8>,
        writes: Vec<(u8, u8)>,
        /// TX_DONE is raised as soon as the modem enters transmit.
        transmitted: Vec<Vec<u8>>,
    }

    #[derive(Clone)]
    struct FakeSpi(Arc<Mutex<Chip>>);

    impl FakeSpi {
        fn new(version: u8) -> Self {
            let mut chip = Chip {
                registers: vec![0; 0x80],
                fifo: vec![0; 256],
                ..Chip::default()
            };
            chip.registers[REG_VERSION as usize] = version;
            Self(Arc::new(Mutex::new(chip)))
        }
    }

    impl Spi for FakeSpi {
        fn transfer(&mut self, tx: &[u8]) -> io::Result<Vec<u8>> {
            let mut chip = self.0.lock().unwrap();
            let address = tx[0] & 0x7F;
            let mut rx = vec![0u8; tx.len()];
            for (index, byte) in tx.iter().enumerate().skip(1) {
                let pointer = chip.registers[REG_FIFO_ADDRESS_POINTER as usize] as usize;
                if tx[0] & 0x80 != 0 {
                    if address == REG_FIFO {
                        chip.fifo[pointer] = *byte;
                        chip.registers[REG_FIFO_ADDRESS_POINTER as usize] = (pointer + 1) as u8;
                    } else {
                        chip.writes.push((address, *byte));
                        if address == REG_IRQ_FLAGS {
                            // Writing 1 clears a flag.
                            chip.registers[address as usize] &= !*byte;
                        } else {
                            chip.registers[address as usize] = *byte;
                        }
                        if address == REG_OP_MODE && *byte == MODE_LORA_TRANSMIT {
                            let length = chip.registers[REG_PAYLOAD_LENGTH as usize] as usize;
                            let sent = chip.fifo[..length].to_vec();
                            chip.transmitted.push(sent);
                            chip.registers[REG_IRQ_FLAGS as usize] |= IRQ_TX_DONE;
                        }
                    }
                } else if address == REG_FIFO {
                    rx[index] = chip.fifo[pointer];
                    chip.registers[REG_FIFO_ADDRESS_POINTER as usize] = (pointer + 1) as u8;
                } else {
                    rx[index] = chip.registers[address as usize];
                }
            }
            Ok(rx)
        }
    }

    fn register(spi: &FakeSpi, address: u8) -> u8 {
        spi.0.lock().unwrap().registers[address as usize]
    }

    #[test]
    fn configures_the_v1_radio_parameters() {
        let spi = FakeSpi::new(0x12);
        Sx1276::initialize(spi.clone(), &Options::default()).unwrap();
        // 868.1 MHz with the 32 MHz crystal: Frf = 0xD90666.
        assert_eq!(
            [
                register(&spi, 0x06),
                register(&spi, 0x07),
                register(&spi, 0x08)
            ],
            [0xD9, 0x06, 0x66]
        );
        assert_eq!(register(&spi, REG_MODEM_CONFIG_1), 0x72); // BW 125 kHz, CR 4/5, explicit header
        assert_eq!(register(&spi, REG_MODEM_CONFIG_2), 0x94); // SF9, payload CRC
        assert_eq!(register(&spi, REG_MODEM_CONFIG_3), 0x04); // AGC, no LDRO at SF9
        assert_eq!(register(&spi, REG_SYNC_WORD), 0x12);
        assert_eq!(register(&spi, REG_PA_CONFIG), 0x8C); // PA_BOOST, 14 dBm
        assert_eq!(register(&spi, REG_PREAMBLE_MSB + 1), 8);
        assert_eq!(register(&spi, REG_MAX_PAYLOAD_LENGTH), 255);
        assert_eq!(register(&spi, REG_LNA), 0x23);
        assert_eq!(register(&spi, REG_OP_MODE), MODE_LORA_RECEIVE_CONTINUOUS);
        // Sleep is entered before anything else.
        assert_eq!(
            spi.0.lock().unwrap().writes[0],
            (REG_OP_MODE, MODE_LORA_SLEEP)
        );
    }

    #[test]
    fn refuses_a_miswired_or_misconfigured_radio() {
        let error = Sx1276::initialize(FakeSpi::new(0x00), &Options::default())
            .err()
            .unwrap();
        assert_eq!(error, "{:unexpected_sx1276_version, 0}");
        let wide = Options {
            bandwidth_hz: 250_000,
            ..Options::default()
        };
        let error = Sx1276::initialize(FakeSpi::new(0x12), &wide).err().unwrap();
        assert_eq!(error, "{:unsupported_lora_bandwidth, 250000}");
        let loud = Options {
            tx_power_dbm: 20,
            ..Options::default()
        };
        let error = Sx1276::initialize(FakeSpi::new(0x12), &loud).err().unwrap();
        assert_eq!(error, ":invalid_lora_options");
    }

    #[test]
    fn receives_a_packet_then_answers_and_listens_again() {
        let spi = FakeSpi::new(0x12);
        let mut radio = Sx1276::initialize(spi.clone(), &Options::default()).unwrap();
        assert_eq!(radio.receive().unwrap(), None);

        {
            let mut chip = spi.0.lock().unwrap();
            chip.fifo[16..21].copy_from_slice(b"hello");
            chip.registers[REG_FIFO_RX_CURRENT as usize] = 16;
            chip.registers[REG_RX_BYTES as usize] = 5;
            chip.registers[REG_PACKET_SNR as usize] = (-8i8) as u8;
            chip.registers[REG_PACKET_RSSI as usize] = 60;
            chip.registers[REG_IRQ_FLAGS as usize] = IRQ_RX_DONE;
        }
        let (payload, metadata) = radio.receive().unwrap().unwrap();
        assert_eq!(payload, b"hello");
        assert_eq!(
            metadata,
            Metadata {
                snr_db: -2.0,
                rssi_dbm: -97
            }
        );
        assert_eq!(register(&spi, REG_IRQ_FLAGS), 0);

        radio.transmit(b"ack").unwrap();
        assert_eq!(spi.0.lock().unwrap().transmitted, vec![b"ack".to_vec()]);
        assert_eq!(register(&spi, REG_OP_MODE), MODE_LORA_RECEIVE_CONTINUOUS);
        assert_eq!(
            radio.transmit(&[0; 256]).err().unwrap(),
            ":lora_packet_too_large"
        );
    }

    #[test]
    fn drops_a_packet_with_a_bad_crc() {
        let spi = FakeSpi::new(0x12);
        let mut radio = Sx1276::initialize(spi.clone(), &Options::default()).unwrap();
        spi.0.lock().unwrap().registers[REG_IRQ_FLAGS as usize] =
            IRQ_RX_DONE | IRQ_PAYLOAD_CRC_ERROR;
        assert_eq!(radio.receive().unwrap(), None);
        assert_eq!(register(&spi, REG_IRQ_FLAGS), 0);
    }

    #[test]
    fn spidev_ioctl_numbers_match_the_kernel_header() {
        assert_eq!(std::mem::size_of::<SpiIocTransfer>(), 32);
        assert_eq!(SPI_IOC_MESSAGE_1, 0x4020_6B00);
        assert_eq!(SPI_IOC_WR_MODE, 0x4001_6B01);
        assert_eq!(SPI_IOC_WR_MAX_SPEED_HZ, 0x4004_6B04);
    }
}
