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
    /// The `FleaScope` device on this serial port, e.g. `/dev/ttyUSB0` or a
    /// symlink to it such as `/dev/serial/by-id/...`.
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
        Self::validate_port(name, port, Self::available_ports()?)?;
        Self::open_port(port)
    }

    /// Validate that `port` is the port of a `FleaScope` device among `ports`
    fn validate_port(
        name: Option<&str>,
        port: &str,
        ports: Vec<serialport::SerialPortInfo>,
    ) -> Result<(), FleaConnectorError> {
        let mut devices = Self::devices_among(ports, name);
        // Enumeration yields device nodes, never the udev symlinks to them.
        // Unix only: on Windows canonicalize opens the port, which may belong
        // to another device, and never yields an enumerated `COMn` name.
        #[cfg(unix)]
        let target = std::fs::canonicalize(port).ok();
        #[cfg(not(unix))]
        let target: Option<std::path::PathBuf> = None;

        if !devices.any(|d| d.port == port || target.as_deref() == Some(d.port.as_ref())) {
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
        Ok(Self::devices_among(Self::available_ports()?, name))
    }

    /// The system's serial ports.
    ///
    /// On Linux serialport scans `/sys/class/tty` and panics if it cannot
    /// list it. Without sysfs (a chroot) there are no ports to find, as with
    /// libudev, so report none; any other listing error (a sandbox denying
    /// it) is returned as an error.
    fn available_ports() -> serialport::Result<Vec<serialport::SerialPortInfo>> {
        #[cfg(target_os = "linux")]
        return Self::available_ports_in(std::path::Path::new("/sys/class/tty"));
        #[cfg(not(target_os = "linux"))]
        return serialport::available_ports();
    }

    /// [`Self::available_ports`] with serialport's Linux scan directory as
    /// `tty_class`, so the missing-sysfs case is testable.
    #[cfg(target_os = "linux")]
    fn available_ports_in(
        tty_class: &std::path::Path,
    ) -> serialport::Result<Vec<serialport::SerialPortInfo>> {
        // Probe with the same open serialport's scanner does, not a stat, and
        // close it again before the scan so the probe cannot take the last
        // free descriptor from serialport's own open.
        match std::fs::read_dir(tty_class).map(drop) {
            Ok(()) => {
                let mut ports = serialport::available_ports()?;
                Self::sort_by_sysfs_path(&mut ports, tty_class);
                Self::name_unnamed_usb_ports(&mut ports);
                Ok(ports)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e.into()),
        }
    }

    /// Order `ports` by their sysfs device path, i.e. by USB topology, as
    /// libudev's enumerator did. serialport's sysfs scan returns them in
    /// directory hash order, which would make "the first" device (for
    /// [`DeviceSelector::Default`] or a name shared by several) depend on
    /// tty numbering instead of the port each device is plugged into.
    #[cfg(target_os = "linux")]
    fn sort_by_sysfs_path(ports: &mut [serialport::SerialPortInfo], tty_class: &std::path::Path) {
        ports.sort_by_cached_key(|port| {
            let class_link = std::path::Path::new(&port.port_name)
                .file_name()
                .map(|tty| tty_class.join(tty));
            class_link.map(|link| link.canonicalize().unwrap_or(link))
        });
    }

    /// Name USB ports without a product string by their product ID in hex,
    /// as udev's `ID_MODEL_ENC` (which libudev-based discovery read) did:
    /// serialport's sysfs scan leaves `product` unset, and
    /// [`Self::devices_among`] would then drop the device.
    #[cfg(target_os = "linux")]
    fn name_unnamed_usb_ports(ports: &mut [serialport::SerialPortInfo]) {
        for port in ports {
            if let serialport::SerialPortType::UsbPort(usb_info) = &mut port.port_type
                && usb_info.product.is_none()
            {
                usb_info.product = Some(format!("{:04x}", usb_info.pid));
            }
        }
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
        Self::find_device_port(name, Self::available_ports()?)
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

    #[cfg(target_os = "linux")]
    #[test]
    fn ports_are_ordered_by_sysfs_device_path_like_libudev() {
        // A fake /sys: ttyACM0 sits on USB port 1-2, ttyACM1 on 1-1.
        let root = std::env::temp_dir().join(format!("fleascope-sysfs-{}", std::process::id()));
        let tty_class = root.join("class/tty");
        std::fs::create_dir_all(&tty_class).unwrap();
        for (tty, usb_port) in [("ttyACM0", "1-2"), ("ttyACM1", "1-1")] {
            let dev = root.join(format!("devices/usb1/{usb_port}/{usb_port}:1.0/tty/{tty}"));
            std::fs::create_dir_all(&dev).unwrap();
            std::os::unix::fs::symlink(&dev, tty_class.join(tty)).unwrap();
        }
        let mut ports = vec![
            usb_port("/dev/ttyACM0", 0x0403, 0xa660, "Flea-Scope"),
            usb_port("/dev/ttyACM1", 0x0403, 0xa660, "Flea-Scope"),
        ];
        FleaConnector::sort_by_sysfs_path(&mut ports, &tty_class);
        std::fs::remove_dir_all(&root).unwrap();

        let names: Vec<_> = ports.iter().map(|p| p.port_name.as_str()).collect();
        assert_eq!(names, ["/dev/ttyACM1", "/dev/ttyACM0"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn usb_port_without_product_string_is_named_by_hex_product_id_like_udev() {
        let mut ports = vec![serialport::SerialPortInfo {
            port_name: "/dev/ttyACM0".to_string(),
            port_type: serialport::SerialPortType::UsbPort(serialport::UsbPortInfo {
                vid: 0x1b4f,
                pid: 0xe66e,
                serial_number: None,
                manufacturer: None,
                product: None,
            }),
        }];
        FleaConnector::name_unnamed_usb_ports(&mut ports);

        let devices: Vec<_> = FleaConnector::devices_among(ports, None).collect();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].name, "e66e");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn enumeration_without_sysfs_finds_no_ports_instead_of_panicking() {
        let ports =
            FleaConnector::available_ports_in(std::path::Path::new("/nonexistent/sys/class/tty"))
                .unwrap();
        assert!(ports.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn enumeration_with_unlistable_sysfs_returns_error_instead_of_panicking() {
        use std::os::unix::fs::PermissionsExt;
        // Exists (so a stat succeeds) but cannot be listed, as under a
        // sandbox that denies reading /sys/class/tty.
        let dir = std::env::temp_dir().join(format!("fleascope-tty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let listable = std::fs::read_dir(&dir).is_ok(); // root ignores permissions
        let result = FleaConnector::available_ports_in(&dir);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        if listable {
            return;
        }
        let err = result.unwrap_err();
        assert_eq!(
            err.kind(),
            serialport::ErrorKind::Io(std::io::ErrorKind::PermissionDenied)
        );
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
    fn validate_port_accepts_only_the_enumerated_port_of_a_matching_device() {
        let ports = vec![
            usb_port("/dev/ttyUSB0", 0x0403, 0x6001, "FT232R USB UART"),
            usb_port("/dev/ttyACM0", 0x04d8, 0xe66e, "Flea-Scope"),
        ];
        let accepts = |name, port| FleaConnector::validate_port(name, port, ports.clone()).is_ok();

        assert!(accepts(None, "/dev/ttyACM0"));
        assert!(accepts(Some("Flea-Scope"), "/dev/ttyACM0"));
        assert!(!accepts(Some("bench"), "/dev/ttyACM0"));
        assert!(!accepts(None, "/dev/ttyUSB0"));
        assert!(!accepts(None, "/dev/fleascope-no-such-port"));
    }

    /// udev names a port with links such as `/dev/serial/by-id/...`, which
    /// serialport does not enumerate.
    #[cfg(unix)]
    #[test]
    fn validate_port_accepts_a_symlink_to_the_port_of_a_matching_device() {
        let dir = std::env::temp_dir().join(format!("fleascope-by-id-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // The temporary directory may itself be behind a symlink (macOS).
        let dir = dir.canonicalize().unwrap();
        let path = |file: &str| dir.join(file).to_str().unwrap().to_string();
        for (tty, link) in [("ttyACM0", "usb-flea-if00"), ("ttyUSB0", "usb-other-if00")] {
            std::fs::write(path(tty), "").unwrap();
            std::os::unix::fs::symlink(tty, path(link)).unwrap();
        }
        let ports = vec![
            usb_port(&path("ttyUSB0"), 0x0403, 0x6001, "FT232R USB UART"),
            usb_port(&path("ttyACM0"), 0x04d8, 0xe66e, "Flea-Scope"),
        ];
        let validate = |name, link| FleaConnector::validate_port(name, &path(link), ports.clone());

        let by_port = validate(None, "usb-flea-if00");
        let by_name_on_port = validate(Some("Flea-Scope"), "usb-flea-if00");
        let wrong_name = validate(Some("bench"), "usb-flea-if00");
        let other_device = validate(None, "usb-other-if00");
        std::fs::remove_dir_all(&dir).unwrap();

        assert!(by_port.is_ok(), "{by_port:?}");
        assert!(by_name_on_port.is_ok(), "{by_name_on_port:?}");
        assert!(matches!(
            wrong_name,
            Err(FleaConnectorError::InvalidPort { port }) if port == path("usb-flea-if00")
        ));
        assert!(matches!(
            other_device,
            Err(FleaConnectorError::InvalidPort { port }) if port == path("usb-other-if00")
        ));
    }

    /// The (name, port) of each device `devices_among` finds in `ports`
    fn found(ports: Vec<serialport::SerialPortInfo>, name: Option<&str>) -> Vec<(String, String)> {
        FleaConnector::devices_among(ports, name)
            .map(|device| (device.name, device.port))
            .collect()
    }

    fn pair(name: &str, port: &str) -> (String, String) {
        (name.to_string(), port.to_string())
    }

    #[test]
    fn devices_among_accepts_every_fleascope_vid_pid_pair() {
        let ports = vec![
            usb_port("/dev/ttyUSB0", 0x0403, 0xa660, "A"),
            usb_port("/dev/ttyUSB1", 0x1b4f, 0xa660, "B"),
            usb_port("/dev/ttyACM0", 0x1b4f, 0xe66e, "C"),
            usb_port("/dev/ttyACM1", 0x04d8, 0xe66e, "D"),
        ];

        assert_eq!(
            found(ports, None),
            vec![
                pair("A", "/dev/ttyUSB0"),
                pair("B", "/dev/ttyUSB1"),
                pair("C", "/dev/ttyACM0"),
                pair("D", "/dev/ttyACM1"),
            ]
        );
    }

    #[test]
    fn devices_among_rejects_other_usb_devices_including_mixed_vid_pid() {
        // Each VID and PID is a FleaScope one, but not in a valid combination.
        let ports = vec![
            usb_port("/dev/ttyUSB0", 0x0403, 0x6001, "FT232R USB UART"),
            usb_port("/dev/ttyUSB1", 0x0403, 0xe66e, "Flea-Scope"),
            usb_port("/dev/ttyACM0", 0x04d8, 0xa660, "Flea-Scope"),
            usb_port("/dev/ttyACM1", 0xa660, 0x0403, "Flea-Scope"),
        ];

        assert_eq!(found(ports, None), Vec::new());
    }

    #[test]
    fn devices_among_skips_non_usb_ports() {
        let ports = vec![
            serialport::SerialPortInfo {
                port_name: "/dev/ttyS0".to_string(),
                port_type: serialport::SerialPortType::Unknown,
            },
            serialport::SerialPortInfo {
                port_name: "/dev/rfcomm0".to_string(),
                port_type: serialport::SerialPortType::BluetoothPort,
            },
            serialport::SerialPortInfo {
                port_name: "/dev/ttyPCI0".to_string(),
                port_type: serialport::SerialPortType::PciPort,
            },
            usb_port("/dev/ttyACM0", 0x04d8, 0xe66e, "Flea-Scope"),
        ];

        assert_eq!(found(ports, None), vec![pair("Flea-Scope", "/dev/ttyACM0")]);
    }

    #[test]
    fn devices_among_skips_fleascope_without_product_string() {
        let mut unnamed = usb_port("/dev/ttyACM0", 0x04d8, 0xe66e, "unused");
        if let serialport::SerialPortType::UsbPort(usb_info) = &mut unnamed.port_type {
            usb_info.product = None;
        }
        let ports = vec![
            unnamed,
            usb_port("/dev/ttyACM1", 0x04d8, 0xe66e, "Flea-Scope"),
        ];

        assert_eq!(found(ports, None), vec![pair("Flea-Scope", "/dev/ttyACM1")]);
    }

    #[test]
    fn devices_among_with_name_keeps_only_exact_matches_in_order() {
        let ports = vec![
            usb_port("/dev/ttyACM2", 0x04d8, 0xe66e, "bench"),
            usb_port("/dev/ttyACM0", 0x04d8, 0xe66e, "Flea-Scope"),
            usb_port("/dev/ttyACM3", 0x04d8, 0xe66e, "bench-2"),
            usb_port("/dev/ttyACM1", 0x0403, 0xa660, "bench"),
            usb_port("/dev/ttyUSB0", 0x0403, 0x6001, "bench"),
        ];

        assert_eq!(
            found(ports.clone(), Some("bench")),
            vec![pair("bench", "/dev/ttyACM2"), pair("bench", "/dev/ttyACM1")]
        );
        assert_eq!(found(ports, Some("Bench")), Vec::new());
    }

    #[test]
    fn devices_among_preserves_port_order() {
        // Order comes from enumeration (sysfs path order on Linux); the first
        // device is the one `DeviceSelector::Default` connects to.
        let ports = vec![
            usb_port("/dev/ttyACM9", 0x04d8, 0xe66e, "z"),
            usb_port("/dev/ttyACM1", 0x04d8, 0xe66e, "a"),
            usb_port("/dev/ttyACM5", 0x04d8, 0xe66e, "m"),
        ];

        assert_eq!(
            found(ports, None),
            vec![
                pair("z", "/dev/ttyACM9"),
                pair("a", "/dev/ttyACM1"),
                pair("m", "/dev/ttyACM5"),
            ]
        );
        assert_eq!(
            FleaConnector::find_device_port(
                None,
                vec![
                    usb_port("/dev/ttyACM9", 0x04d8, 0xe66e, "z"),
                    usb_port("/dev/ttyACM1", 0x04d8, 0xe66e, "a"),
                ]
            )
            .unwrap(),
            "/dev/ttyACM9"
        );
    }

    #[test]
    fn devices_among_empty_ports_finds_nothing() {
        assert_eq!(found(Vec::new(), None), Vec::new());
        assert!(matches!(
            FleaConnector::find_device_port(None, Vec::new()),
            Err(FleaConnectorError::DeviceNotFound { name }) if name == "FleaScope"
        ));
    }
}
