//! # `FleaScope` RS
//!
//! A Rust library for configuring triggers and communicating with `FleaScope` oscilloscope devices.
//!
//! This library provides types and builders for creating digital and analog triggers
//! that can be used to control data capture timing in `FleaScope` oscilloscope devices,
//! as well as a serial terminal interface for communication and complete device control.
//!
//! ## Features
//!
//! - **Cross-platform device discovery**: Uses `serialport` for finding `FleaScope` devices
//! - **Trigger configuration**: Digital and analog triggers with builder patterns
//! - **Data acquisition**: Raw oscilloscope data reading with automatic time indexing
//! - **Calibration management**: Measure probe calibrations with [`FleaProbe::calibrate_0`]/[`FleaProbe::calibrate_3v3`] and restore host-saved ones with [`FleaProbe::set_calibration`] (the device stores none)
//! - **Plain data output**: Captures arrive as a parsed [`ScopeReading`] of typed slices; no dataframe dependency
//! - **Type safety**: Strong typing and error handling throughout
//!
//! ## Examples
//!
//! ### Device Connection and Basic Usage
//!
//! ```rust,no_run
//! use fleascope_rs::{
//!     Calibration, CalibrationLevels, DeviceSelector, DigitalTrigger, FleaProbe, IdleFleaScope,
//!     Waveform,
//! };
//! use std::time::Duration;
//!
//! // Connect to any available FleaScope device (firmware 4.x)
//! let mut scope = IdleFleaScope::connect(DeviceSelector::Default)?;
//! // The device stores no calibration: restore the one the host saved
//! let mut x1_probe = FleaProbe::new();
//! x1_probe.set_calibration(Calibration::new(CalibrationLevels {
//!     zero: 2048.0,
//!     span_3v3: 1000.0,
//! })?);
//!
//! // Set up signal generator
//! scope.set_waveform(Waveform::Sine, 1000)?; // 1kHz sine wave
//!
//! // Read data using default auto trigger
//! let trigger = DigitalTrigger::start_capturing_when().is_matching().into_trigger_fields();
//! let reading = scope.read_sync(Duration::from_millis(10), trigger, None)?;
//! let volts: Vec<f64> = x1_probe.voltages(reading.raw_bnc())?.collect();
//! println!("Captured {} samples, first at {} V", reading.len(), volts[0]);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! ### Digital Trigger
//!
//! ```rust
//! use fleascope_rs::trigger_config::{DigitalTrigger, BitState};
//!
//! let trigger = DigitalTrigger::start_capturing_when()
//!     .bit0(BitState::High)
//!     .bit1(BitState::Low)
//!     .starts_matching();
//!
//! let trigger_fields = trigger.into_trigger_fields();
//! println!("Digital trigger: {}", trigger_fields.into_string());
//! ```
//!
//! ### Analog Trigger
//!
//! ```rust
//! use fleascope_rs::{trigger_config::{AnalogTrigger, AnalogTriggerBehavior}};
//!
//! // Create analog trigger directly with a raw 10-bit ADC value (0..=1023)
//! let trigger = AnalogTrigger::new(500, AnalogTriggerBehavior::Rising)?;
//! let trigger_fields = trigger.into_trigger_fields();
//! println!("Analog trigger: {}", trigger_fields.into_string());
//! # Ok::<(), fleascope_rs::flea_scope::CaptureConfigError>(())
//! ```
//!
//! ### Data Acquisition with Triggers
//!
//! ```rust,no_run
//! use fleascope_rs::{DeviceSelector, IdleFleaScope, DigitalTrigger, AnalogTrigger, BitState};
//! use fleascope_rs::trigger_config::AnalogTriggerBehavior;
//! use std::time::Duration;
//!
//! let mut scope = IdleFleaScope::connect(DeviceSelector::Default)?;
//!
//! // Read with digital trigger
//! let digital_trigger = DigitalTrigger::start_capturing_when()
//!     .bit0(BitState::High)
//!     .starts_matching()
//!     .into_trigger_fields();
//! let reading = scope.read_sync(Duration::from_millis(5), digital_trigger, None)?;
//! let bit0_high = reading.bit(0).filter(|&high| high).count();
//!
//! // Read with analog trigger (using raw ADC value)
//! let analog_trigger = AnalogTrigger::new(500, AnalogTriggerBehavior::Rising)?
//!     .into_trigger_fields();
//! let reading = scope.read_sync(
//!     Duration::from_millis(10),
//!     analog_trigger,
//!     Some(Duration::from_micros(500))
//! )?;
//!
//! // You can also read without specific bit patterns (auto trigger)
//! let auto_trigger = DigitalTrigger::start_capturing_when()
//!     .is_matching()
//!     .into_trigger_fields();
//! let reading = scope.read_sync(Duration::from_millis(5), auto_trigger, None)?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! ### Device Discovery
//!
//! ```rust,no_run
//! use fleascope_rs::{DeviceSelector, FleaConnector};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! // Connect to any available FleaScope device
//! let terminal = FleaConnector::connect(DeviceSelector::Default)?;
//!
//! // Or connect to a specific port
//! let terminal = FleaConnector::connect(DeviceSelector::ByPort("/dev/ttyUSB0"))?;
//!
//! // List available devices (iterator - memory efficient)
//! let devices = FleaConnector::get_available_devices(None)?;
//! for device in devices.take(3) { // Only process first 3 devices
//!     println!("Found device: {} at {}", device.name, device.port);
//! }
//!
//! // Or get all devices as a Vec (if you need to access multiple times)
//! let devices_vec = FleaConnector::get_available_devices_vec(None)?;
//! println!("Total devices: {}", devices_vec.len());
//! # Ok(())
//! # }
//! ```

pub mod flea_connector;
pub mod flea_scope;
pub mod serial_terminal;
pub mod trigger_config;

// Re-export the main types for convenience
pub use trigger_config::{
    AnalogTrigger, AnalogTriggerBehavior, AnalogTriggerBuilder, BitIndexOutOfRange, BitState,
    BitTriggerBuilder, DigitalTrigger, DigitalTriggerBehavior,
};

pub use serial_terminal::{
    FlashProgress, FlashUpgradeError, FleaTerminalError, IdleFleaTerminal, StatelessFleaTerminal,
};

pub use flea_connector::{DeviceSelector, FleaConnector, FleaConnectorError, FleaDevice};

pub use flea_scope::{
    Calibration, CalibrationLevels, DigitalStreamingScope, FleaProbe, HostnameConfigError,
    IdleFleaScope, ParseError, ReadStatus, ReadingFleaScope, ScopeReading, StreamConfig,
    StreamingScope, Waveform, WaveformConfigError,
};
