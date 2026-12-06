use crate::serial_terminal::{FleaTerminalError, IdleFleaTerminal, StatelessFleaTerminal};
use std::thread;
use std::time::Duration;

/// Handshake attempts of the port-less connect; all but the last one end in a
/// `reset` when the device does not answer in time.
const CONNECT_ATTEMPTS: usize = 3;

#[derive(Debug, Clone)]
pub struct FleaDevice {
    pub name: String,
    pub port: String,
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FleaConnectorError {
    #[error("Serial terminal error: {0}")]
    SerialTerminal(#[from] FleaTerminalError),

    #[error("Serial port error: {0}")]
    SerialPort(#[from] serialport::Error),

    #[error("Port {port} is not the FleaScope device you're looking for")]
    InvalidPort { port: String },

    #[error(
        "No FleaScope device {name} found. Please connect a FleaScope or specify the port manually"
    )]
    DeviceNotFound { name: String },

    #[error("Firmware version {found} is not supported; this driver requires {supported}")]
    UnsupportedFirmware { found: String, supported: String },

    #[error("Could not parse firmware version string: {raw:?}")]
    FirmwareVersionUnparseable { raw: String },
}

/// Which `FleaScope` [`FleaConnector::connect`] opens.
///
/// Device name (the USB product string) and port path are both strings; naming
/// each variant keeps one from being passed as the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeviceSelector<'a> {
    /// The first `FleaScope` device, whatever its name.
    #[default]
    Default,
    /// The first device whose USB product string is this name.
    ByName(&'a str),
    /// The `FleaScope` device on this serial port, e.g. `/dev/ttyUSB0`.
    ByPort(&'a str),
    /// The device on `port`, which must be named `name`.
    ByNameOnPort { name: &'a str, port: &'a str },
}

pub struct FleaConnector;

impl FleaConnector {
    /// Connect to the `FleaScope` device `selector` picks
    pub fn connect(selector: DeviceSelector<'_>) -> Result<IdleFleaTerminal, FleaConnectorError> {
        match selector {
            DeviceSelector::Default => Self::get_working_serial(None),
            DeviceSelector::ByName(name) => Self::get_working_serial(Some(name)),
            DeviceSelector::ByPort(port) => Self::connect_port(None, port),
            DeviceSelector::ByNameOnPort { name, port } => Self::connect_port(Some(name), port),
        }
    }

    /// Open `port` after checking it belongs to a `FleaScope` (named `name`, if given)
    fn connect_port(
        name: Option<&str>,
        port: &str,
    ) -> Result<IdleFleaTerminal, FleaConnectorError> {
        log::debug!("Connecting to FleaScope on port {port}");
        Self::validate_port(name, port)?;
        Self::open_port(port)
    }

    /// Validate that a given port corresponds to a `FleaScope` device
    fn validate_port(name: Option<&str>, port: &str) -> Result<(), FleaConnectorError> {
        let mut devices = Self::get_available_devices(name)?;

        if !devices.any(|d| d.port == port) {
            return Err(FleaConnectorError::InvalidPort {
                port: port.to_string(),
            });
        }

        Ok(())
    }

    /// Open `port` and bring it to an idle, prompt-enabled terminal
    fn open_port(port: &str) -> Result<IdleFleaTerminal, FleaConnectorError> {
        StatelessFleaTerminal::new(port)?
            .try_into()
            .map_err(|(_serial, e): (_, FleaTerminalError)| e.into())
    }

    /// Validate that a serial port info represents a `FleaScope` device
    fn validate_device(name: Option<&str>, port_info: &serialport::SerialPortInfo) -> bool {
        // Valid vendor/product ID combinations for FleaScope devices
        let valid_vendor_product_variants = [
            (0x0403, 0xa660), // FTDI vendor, FleaScope product
            (0x1b4f, 0xa660), // SparkFun vendor, FleaScope product
            (0x1b4f, 0xe66e), // SparkFun vendor, alternative product
            (0x04d8, 0xe66e), // Microchip vendor, alternative product
        ];

        // Only check USB devices
        let usb_info = match &port_info.port_type {
            serialport::SerialPortType::UsbPort(usb_info) => usb_info,
            _ => return false,
        };

        // Check if vendor/product combination is valid
        let is_valid_variant = valid_vendor_product_variants
            .iter()
            .any(|(vid, pid)| usb_info.vid == *vid && usb_info.pid == *pid);

        if !is_valid_variant {
            return false;
        }

        // Check if name matches (if specified)
        if let Some(expected_name) = name
            && usb_info.product.as_deref() != Some(expected_name)
        {
            return false;
        }

        true
    }

    /// Get all available `FleaScope` devices as an iterator
    pub fn get_available_devices(
        name: Option<&str>,
    ) -> Result<impl Iterator<Item = FleaDevice> + use<>, FleaConnectorError> {
        Ok(Self::devices_among(serialport::available_ports()?, name))
    }

    /// The `FleaScope` devices among `ports`, only those named `name` if given
    fn devices_among(
        ports: Vec<serialport::SerialPortInfo>,
        name: Option<&str>,
    ) -> impl Iterator<Item = FleaDevice> + use<> {
        let name_owned = name.map(std::string::ToString::to_string);

        ports.into_iter().filter_map(move |port_info| {
            // Only consider USB devices
            if let serialport::SerialPortType::UsbPort(usb_info) = &port_info.port_type
                && let Some(device_name) = usb_info.product.clone()
                && Self::validate_device(name_owned.as_deref(), &port_info)
            {
                return Some(FleaDevice {
                    name: device_name,
                    port: port_info.port_name,
                });
            }
            None
        })
    }

    /// Get all available `FleaScope` devices as a Vec (convenience method)
    pub fn get_available_devices_vec(
        name: Option<&str>,
    ) -> Result<Vec<FleaDevice>, FleaConnectorError> {
        Ok(Self::get_available_devices(name)?.collect())
    }

    /// Get the port for a device with the given name, or for any device if `None`
    fn get_device_port(name: Option<&str>) -> Result<String, FleaConnectorError> {
        Self::find_device_port(name, serialport::available_ports()?)
    }

    /// Find the port of the first `FleaScope` device among `ports` with the given
    /// name, or of the first one with any name if `None`
    fn find_device_port(
        name: Option<&str>,
        ports: Vec<serialport::SerialPortInfo>,
    ) -> Result<String, FleaConnectorError> {
        log::debug!("Searching for FleaScope device with name {name:?}");

        Self::devices_among(ports, name)
            .next()
            .map(|device| device.port)
            .ok_or_else(|| FleaConnectorError::DeviceNotFound {
                name: name.unwrap_or("FleaScope").to_string(),
            })
    }

    /// Get a working serial connection, retrying if necessary
    fn get_working_serial(name: Option<&str>) -> Result<IdleFleaTerminal, FleaConnectorError> {
        Self::get_working_serial_on(|| Self::get_device_port(name))
    }

    /// Open the port `find_port` yields; after a handshake timeout, reset the
    /// device and look its port up again, for up to `CONNECT_ATTEMPTS` attempts
    fn get_working_serial_on(
        mut find_port: impl FnMut() -> Result<String, FleaConnectorError>,
    ) -> Result<IdleFleaTerminal, FleaConnectorError> {
        let mut attempt = 1;
        loop {
            let port_candidate = find_port()?;
            let serial = StatelessFleaTerminal::new(&port_candidate)?;

            match serial.try_into() {
                Ok(s) => break Ok(s),
                Err((mut serial, FleaTerminalError::Timeout { .. }))
                    if attempt < CONNECT_ATTEMPTS =>
                {
                    log::debug!("Timeout during initialization, sending reset and retrying");
                    if let Err(e) = serial.send_reset() {
                        log::warn!("Sending reset to {port_candidate} failed: {e}");
                    }
                    thread::sleep(Duration::from_secs(2));
                    attempt += 1;
                    continue;
                }
                Err((_serial, e)) => return Err(e.into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_available_devices() {
        // This test will depend on what devices are actually connected
        let result = FleaConnector::get_available_devices_vec(None);

        match result {
            Ok(devices) => {
                // If we find devices, make sure they have valid names and ports
                for device in devices {
                    assert!(!device.name.is_empty());
                    assert!(!device.port.is_empty());
                    // Port should be a valid path (Unix) or COM port (Windows)
                    assert!(device.port.starts_with('/') || device.port.starts_with("COM"));
                }
            }
            Err(FleaConnectorError::SerialPort(_)) => {
                // Expected if serial port enumeration fails
            }
            Err(e) => {
                panic!("Unexpected error: {:?}", e);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "macOS ptys reject the IOSSIOSPEED ioctl serialport uses to set the baud rate on open"
    )]
    fn open_port_returns_error_when_device_never_answers() {
        // The master end stays open but never answers, like a stalled device.
        let (_master, slave) = serialport::TTYPort::pair().unwrap();
        let slave_path = serialport::SerialPort::name(&slave).unwrap();
        drop(slave);

        let result = FleaConnector::open_port(&slave_path);

        assert!(matches!(
            result,
            Err(FleaConnectorError::SerialTerminal(
                FleaTerminalError::Timeout { .. }
            ))
        ));
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "macOS ptys reject the IOSSIOSPEED ioctl serialport uses to set the baud rate on open"
    )]
    fn get_working_serial_gives_up_when_device_never_answers() {
        // The device stays enumerated but ignores both "prompt on" and "reset".
        let (_master, slave) = serialport::TTYPort::pair().unwrap();
        let slave_path = serialport::SerialPort::name(&slave).unwrap();
        drop(slave);

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut lookups = 0;
            let result = FleaConnector::get_working_serial_on(|| {
                lookups += 1;
                Ok(slave_path.clone())
            });
            let _ = tx.send((result.err(), lookups));
        });
        // Each attempt takes about 1s ("prompt on" timeout), each reset 2s.
        match rx.recv_timeout(Duration::from_secs(30)) {
            Ok((
                Some(FleaConnectorError::SerialTerminal(FleaTerminalError::Timeout { .. })),
                lookups,
            )) => assert_eq!(lookups, CONNECT_ATTEMPTS),
            Ok((other, _)) => panic!("expected Timeout error, got {other:?}"),
            Err(_) => panic!("get_working_serial did not return within 30s on a silent device"),
        }
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "macOS ptys reject the IOSSIOSPEED ioctl serialport uses to set the baud rate on open"
    )]
    fn get_working_serial_stops_a_stream_left_running() {
        use serialport::SerialPort;
        use std::io::{Read, Write};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        // The master end plays a device still streaming from an earlier
        // session. It sends a packet every 20ms and only reads its input
        // between packets, so a CTRL-C still waits in the line when the host
        // clears its buffers right after writing it. CTRL-C stops the stream;
        // `prompt on` answers with a prompt.
        let (mut master, slave) = serialport::TTYPort::pair().unwrap();
        let slave_path = SerialPort::name(&slave).unwrap();
        drop(slave);
        master.set_timeout(Duration::from_millis(1)).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let device_done = Arc::clone(&done);
        let device = std::thread::spawn(move || {
            let mut streaming = true;
            let mut received = Vec::new();
            let mut buf = [0u8; 64];
            while !device_done.load(Ordering::Relaxed) {
                if streaming {
                    // A full line buffer stalls the write; the host drains it.
                    let _ = master.write(b"2048,1ff\r\n");
                }
                std::thread::sleep(Duration::from_millis(20));
                // An error means nothing sent yet, or the host has not opened
                // the port yet or closed it already (EIO).
                if let Ok(n) = master.read(&mut buf) {
                    received.extend_from_slice(&buf[..n]);
                }
                if received.contains(&0x03) {
                    streaming = false;
                }
                if received.ends_with(b"prompt on\n") {
                    master.write_all(b"> ").unwrap();
                    received.clear();
                }
            }
        });

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(
                FleaConnector::get_working_serial_on(|| Ok(slave_path.clone()))
                    .err()
                    .map(|e| e.to_string()),
            );
        });
        let result = rx.recv_timeout(Duration::from_secs(30));
        done.store(true, Ordering::Relaxed);
        device.join().unwrap();
        match result {
            Ok(None) => {}
            Ok(Some(e)) => panic!("connecting to a streaming device failed: {e}"),
            Err(_) => panic!("get_working_serial did not return within 30s on a streaming device"),
        }
    }

    #[test]
    fn test_device_validation_logic() {
        // Test the validation logic with some example data
        let valid_usb_info = serialport::UsbPortInfo {
            vid: 0x0403,
            pid: 0xa660,
            serial_number: Some("12345".to_string()),
            manufacturer: Some("FTDI".to_string()),
            product: Some("FleaScope".to_string()),
        };

        let valid_port_info = serialport::SerialPortInfo {
            port_name: "/dev/ttyUSB0".to_string(),
            port_type: serialport::SerialPortType::UsbPort(valid_usb_info),
        };

        assert!(FleaConnector::validate_device(None, &valid_port_info));
        assert!(FleaConnector::validate_device(
            Some("FleaScope"),
            &valid_port_info
        ));
        assert!(!FleaConnector::validate_device(
            Some("OtherDevice"),
            &valid_port_info
        ));

        // Test with invalid VID/PID
        let invalid_usb_info = serialport::UsbPortInfo {
            vid: 0x1234,
            pid: 0x5678,
            serial_number: None,
            manufacturer: None,
            product: None,
        };

        let invalid_port_info = serialport::SerialPortInfo {
            port_name: "/dev/ttyUSB1".to_string(),
            port_type: serialport::SerialPortType::UsbPort(invalid_usb_info),
        };

        assert!(!FleaConnector::validate_device(None, &invalid_port_info));
    }

    /// A USB serial port as `serialport` enumerates it
    fn usb_port(port_name: &str, vid: u16, pid: u16, product: &str) -> serialport::SerialPortInfo {
        serialport::SerialPortInfo {
            port_name: port_name.to_string(),
            port_type: serialport::SerialPortType::UsbPort(serialport::UsbPortInfo {
                vid,
                pid,
                serial_number: None,
                manufacturer: None,
                product: Some(product.to_string()),
            }),
        }
    }

    #[test]
    fn find_device_port_without_name_accepts_any_fleascope_hostname() {
        // Firmware 4.x reports its hostname as the USB product; the factory
        // hostname, which every `upgrade` restores, is `Flea-Scope`.
        let ports = vec![
            usb_port("/dev/ttyUSB0", 0x0403, 0x6001, "FT232R USB UART"),
            usb_port("/dev/ttyACM0", 0x04d8, 0xe66e, "Flea-Scope"),
        ];

        assert_eq!(
            FleaConnector::find_device_port(None, ports.clone()).unwrap(),
            "/dev/ttyACM0"
        );
        assert!(matches!(
            FleaConnector::find_device_port(Some("FleaScope"), ports),
            Err(FleaConnectorError::DeviceNotFound { name }) if name == "FleaScope"
        ));
    }

    #[test]
    fn test_iterator_benefits() {
        // Test that we can use iterator methods directly
        let result = FleaConnector::get_available_devices(None);

        match result {
            Ok(mut devices) => {
                // Example: Take only the first device (lazy evaluation)
                let _first_device = devices.next();
                // This is more efficient than collecting all devices into a Vec first

                // Example: Count without allocating a Vec
                let device_count = FleaConnector::get_available_devices(None)
                    .map(|iter| iter.count())
                    .unwrap_or(0);

                println!("Found {} FleaScope devices", device_count);
            }
            Err(_) => {
                // Expected if no devices or enumeration fails
            }
        }
    }
}
