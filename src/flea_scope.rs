use crate::flea_connector::{DeviceSelector, FleaConnector, FleaConnectorError};
use crate::serial_terminal::{
    BusyFleaTerminal, ConnectionLostError, FleaTerminalError, IdleFleaTerminal, TerminalStatus,
};
use crate::trigger_config::{DigitalTrigger, StringifiedTriggerConfig};
use std::io::Read;
use std::time::{Duration, Instant};

/// How long a command other than a capture may take to return the prompt.
/// These answer right away; only a capture waits for its trigger.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq, Copy)]
pub enum Waveform {
    Sine,
    Square,
    Triangle,
    Ekg,
}

impl Waveform {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Sine => "sine",
            Self::Square => "square",
            Self::Triangle => "triangle",
            Self::Ekg => "ekg",
        }
    }

    /// Frequencies (Hz) the firmware's `wave()` generates for this waveform.
    /// It multiplies non-square frequencies by its 100 samples per period.
    fn frequency_range(self) -> std::ops::RangeInclusive<i32> {
        match self {
            Self::Square => 10..=4_000_000,
            Self::Sine | Self::Triangle | Self::Ekg => 2..=40_000,
        }
    }
}

/// Error from [`IdleFleaScope::set_waveform`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum WaveformConfigError {
    /// `hz` is neither `0` nor within `waveform`'s `min..=max`. Nothing was
    /// sent, so the previous waveform keeps running.
    #[error("{hz} Hz is outside the {} wave range {min}..={max} Hz", waveform.as_str())]
    FrequencyOutOfRange {
        waveform: Waveform,
        hz: i32,
        min: i32,
        max: i32,
    },

    #[error("Serial terminal error: {0}")]
    SerialTerminal(#[from] FleaTerminalError),
}

/// Error from [`IdleFleaScope::set_hostname`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum HostnameConfigError {
    /// The device could not store or report this name as given. Nothing was
    /// sent, so the previous hostname stays set.
    #[error(
        "Invalid hostname {0:?}: need 1 to 31 printable ASCII characters without leading or trailing spaces"
    )]
    InvalidHostname(Box<str>),

    #[error("Serial terminal error: {0}")]
    SerialTerminal(#[from] FleaTerminalError),
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CaptureConfigError {
    #[error("Time frame too large (max 3.49 seconds)")]
    TimeFrameTooLarge,

    #[error("Time frame too small (min 112 microseconds)")]
    TimeFrameTooSmall,

    /// The delay exceeds `max`: 1 second or 1 000 000 delay samples at the time
    /// frame's sample rate, whichever is shorter. Time frames under 2 ms sample
    /// above 1 MSPS, so their maximum is below 1 second (55 ms at 112 µs).
    #[error("Delay too large (max {max:?} for this time frame)")]
    DelayTooLarge { max: Duration },

    #[error("Voltage out of range")]
    VoltageOutOfRange,

    #[error("Invalid digital channel mask {0:#x} (must be non-zero and within 0x1ff)")]
    InvalidChannelMask(u16),

    #[error("Invalid samples per packet {requested} (must be 1..={max} for this channel mask)")]
    InvalidSamplesPerPacket { requested: u32, max: u32 },

    /// The digital-stream sample period is not a whole number of
    /// microseconds, or exceeds `max` (139 808 µs).
    #[error("Invalid digital sample period {requested:?} (whole microseconds, max {max:?})")]
    InvalidSamplePeriod { requested: Duration, max: Duration },

    #[error(
        "Invalid stream sample rate {0} Hz (must round to a period of 2..=65535 ticks of the 120 MHz bus clock, about 1.83 kHz to 60 MHz)"
    )]
    InvalidStreamSampleRate(f64),

    #[error("Serial terminal error: {0}")]
    SerialTerminal(#[from] FleaTerminalError),

    #[error("Calibration error: {0}")]
    Calibration(#[from] CalibrationError),

    #[error("Malformed capture: {0}")]
    MalformedCapture(#[from] ParseError),
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CalibrationError {
    #[error("No zero calibration available for this probe")]
    NoZeroCalibrarion,

    #[error("No calibrarion available for this probe")]
    NoCalibrationPresent,

    #[error("Signal to unstable")]
    UnstableSignal,

    /// The 0 V level is NaN or infinite.
    #[error("Calibration zero level {zero} is not finite")]
    NonFiniteZero { zero: f64 },

    /// The 0 V → 3.3 V span is not finite or not more than
    /// [`Calibration::MIN_SPAN_3V3`] ADC counts, e.g. because the probe was
    /// still on ground during [`FleaProbe::calibrate_3v3`] (span ≈ 0) or the
    /// signals were swapped (span < 0).
    #[error(
        "Calibration span {span_3v3} (0 V at {zero}) is not a finite span above {} ADC counts",
        Calibration::MIN_SPAN_3V3
    )]
    DegenerateSpan { zero: f64, span_3v3: f64 },

    #[error("Failure while processing calibration data")]
    CalibrationDataError(#[from] ParseError),

    #[error("Serial terminal error: {0}")]
    SerialTerminal(#[from] FleaTerminalError),

    /// The fixed calibration capture was rejected by `read_sync`'s own validation.
    #[error("Calibration capture rejected: {0}")]
    CaptureRejected(Box<CaptureConfigError>),
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ParseError {
    #[error("Capture contained no samples")]
    Empty,

    #[error("Malformed capture line {line}: {content:?}")]
    MalformedLine {
        /// 0-based line index within the capture response.
        line: usize,
        content: String,
    },
}

/// One parsed capture: uniformly sampled analog ADC counts plus the digital bitmap.
#[derive(Debug, Clone, PartialEq)]
pub struct ScopeReading {
    /// Effective sample rate in million samples per second.
    msps: f64,
    /// Uncalibrated ADC counts of the BNC input; convert with [`FleaProbe::voltages`].
    raw_bnc: Vec<u16>,
    /// Digital inputs, bit `n` = channel `n`. Same length as `raw_bnc`.
    bitmap: Vec<u16>,
}

impl ScopeReading {
    pub fn len(&self) -> usize {
        self.raw_bnc.len()
    }

    pub fn is_empty(&self) -> bool {
        self.raw_bnc.is_empty()
    }

    /// Uncalibrated ADC counts of the BNC input, one per sample.
    pub fn raw_bnc(&self) -> &[u16] {
        &self.raw_bnc
    }

    /// Digital inputs, one bitmap per sample; bit `n` = channel `n`.
    pub fn bitmap(&self) -> &[u16] {
        &self.bitmap
    }

    /// Time of sample `index` in seconds from the start of the capture.
    pub fn time(&self, index: usize) -> f64 {
        index as f64 / (self.msps * 1_000_000.0)
    }

    /// Time of every sample in seconds from the start of the capture.
    pub fn times(&self) -> impl ExactSizeIterator<Item = f64> + '_ {
        (0..self.len()).map(|i| self.time(i))
    }

    /// State of digital `channel` for every sample. Channels beyond the
    /// bitmap width (16 and up) read as low.
    pub fn bit(&self, channel: u8) -> impl ExactSizeIterator<Item = bool> + '_ {
        self.bitmap.iter().map(move |b| {
            b.checked_shr(u32::from(channel))
                .is_some_and(|v| v & 1 == 1)
        })
    }

    /// Parse the device's `<adc>,<hex bitmap>` lines.
    fn from_wire_bytes(msps: f64, bytes: &[u8]) -> Result<Self, ParseError> {
        profiling::scope!("ScopeReading::from_wire_bytes");

        let mut raw = Vec::with_capacity(IdleFleaScope::TOTAL_SAMPLES as usize);
        let mut bitmap = Vec::with_capacity(IdleFleaScope::TOTAL_SAMPLES as usize);
        for (line, content) in bytes.split(|&b| b == b'\n').enumerate() {
            let content = content.trim_ascii();
            if content.is_empty() {
                continue;
            }
            let (adc, bits) =
                Self::parse_line(content).ok_or_else(|| ParseError::MalformedLine {
                    line,
                    content: String::from_utf8_lossy(content).into_owned(),
                })?;
            raw.push(adc);
            bitmap.push(bits);
        }
        if raw.is_empty() {
            return Err(ParseError::Empty);
        }
        Ok(Self {
            msps,
            raw_bnc: raw,
            bitmap,
        })
    }

    fn parse_line(line: &[u8]) -> Option<(u16, u16)> {
        let line = std::str::from_utf8(line).ok()?;
        let (adc, bits) = line.split_once(',')?;
        let bits = bits.trim();
        let bits = bits.strip_prefix("0x").unwrap_or(bits);
        Some((
            adc.trim().parse().ok()?,
            u16::from_str_radix(bits, 16).ok()?,
        ))
    }
}

/// Outcome of polling a [`ReadingFleaScope`].
#[must_use]
pub enum ReadStatus {
    /// Still capturing; poll again later.
    Pending(ReadingFleaScope),
    /// Capture finished; the scope is idle again whether or not the data parsed.
    Done(IdleFleaScope, Result<ScopeReading, ParseError>),
}

pub struct ReadingFleaScope {
    hostname: String,
    serial: BusyFleaTerminal,
    effective_msps: f64,
}

impl ReadingFleaScope {
    pub fn try_get_result(mut self) -> Result<ReadStatus, ConnectionLostError> {
        profiling::scope!("try_get_result");

        match self.serial.try_get_result()? {
            TerminalStatus::Done(data, idle_terminal) => Ok(ReadStatus::Done(
                IdleFleaScope {
                    serial: idle_terminal,
                    hostname: self.hostname,
                },
                ScopeReading::from_wire_bytes(self.effective_msps, &data),
            )),
            TerminalStatus::Pending(busy_terminal) => {
                self.serial = busy_terminal;
                Ok(ReadStatus::Pending(self))
            }
        }
    }
    pub fn cancel(self) -> Result<IdleFleaScope, FleaTerminalError> {
        let idle_serial = self.serial.cancel()?;
        Ok(IdleFleaScope {
            serial: idle_serial,
            hostname: self.hostname,
        })
    }
}

pub struct IdleFleaScope {
    serial: IdleFleaTerminal,
    hostname: String,
}

impl IdleFleaScope {
    // Constants
    const MSPS: u32 = 18; // Million samples per second. target sample rate
    const MCU_MHZ: f64 = 120.0; // MCU clock frequency in MHz, used for calculations
    const INTERLEAVE: u32 = 5; // number of ADCs interleaved
    const TOTAL_SAMPLES: u32 = 2000;
    /// Bits in one digital-stream packet: the firmware's 63-byte USB FS buffer.
    const DIGITAL_PACKET_BITS: u32 = 63 * 8;

    /// Supported firmware versions: `MIN_FIRMWARE_VERSION <= v < MAX_FIRMWARE_VERSION`.
    ///
    /// The firmware follows Semantic Versioning: MAJOR bumps on breaking wire-protocol
    /// changes, MINOR on backwards-compatible additions, PATCH on bug fixes. The driver
    /// therefore accepts one major version, from the minor it relies on upwards:
    /// 4.0.0 changed the `stream` command to take explicit parameters and to send
    /// samples scaled to the requested bit width.
    pub const MIN_FIRMWARE_VERSION: (u32, u32, u32) = (4, 0, 0);
    /// First firmware version that is no longer supported (next major).
    pub const MAX_FIRMWARE_VERSION: (u32, u32, u32) = (5, 0, 0);

    fn check_firmware_version(version: (u32, u32, u32)) -> Result<(), FleaConnectorError> {
        if (Self::MIN_FIRMWARE_VERSION..Self::MAX_FIRMWARE_VERSION).contains(&version) {
            return Ok(());
        }
        let fmt = |(maj, min, pat): (u32, u32, u32)| format!("{maj}.{min}.{pat}");
        Err(FleaConnectorError::UnsupportedFirmware {
            found: fmt(version),
            supported: format!(
                ">={}, <{}",
                fmt(Self::MIN_FIRMWARE_VERSION),
                fmt(Self::MAX_FIRMWARE_VERSION)
            ),
        })
    }

    /// Parse the `ver` command output into a `(major, minor, patch)` triple.
    ///
    /// Current firmware emits `"MAJOR.MINOR.PATCH (checksum 0x…)\n"`. The
    /// hand-tracked 2.x releases printed `2.27` or `2.27a`…`2.27k`; those parse
    /// as `(2, 27, 0)` (a letter suffix and a missing patch are ignored) so they
    /// are reported as unsupported rather than unparseable.
    fn parse_firmware_version(ver_output: &str) -> Option<(u32, u32, u32)> {
        fn leading_number(part: &str) -> Option<u32> {
            let end = part
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(part.len());
            part.get(..end)?.parse().ok()
        }
        let version_str = ver_output.split_whitespace().next()?;
        let mut parts = version_str.split('.');
        let major: u32 = parts.next()?.parse().ok()?;
        let minor = leading_number(parts.next()?)?;
        let patch = parts.next().map_or(Some(0), leading_number)?;
        Some((major, minor, patch))
    }

    /// Longest `digital_stream` sample period the firmware accepts.
    const DIGITAL_STREAM_MAX_SAMPLE_PERIOD: Duration = Duration::from_micros(139_808);

    /// Connect to the `FleaScope` device `selector` picks. Firmware 4 does not
    /// store probe calibration: create a [`FleaProbe`] per probe and restore a
    /// calibration the host kept with [`FleaProbe::set_calibration`] or measure one.
    pub fn connect(selector: DeviceSelector<'_>) -> Result<Self, FleaConnectorError> {
        Self::new(FleaConnector::connect(selector)?)
    }

    /// Create a new `FleaScope` from an existing terminal connection.
    ///
    /// Returns `Err` if a terminal command fails, if the firmware version reported by
    /// the device cannot be parsed, or if it is outside
    /// [`Self::MIN_FIRMWARE_VERSION`]`..`[`Self::MAX_FIRMWARE_VERSION`].
    pub fn new(mut serial: IdleFleaTerminal) -> Result<Self, FleaConnectorError> {
        log::debug!("Turning off echo");
        serial.exec_sync("echo off", Some(COMMAND_TIMEOUT))?;

        let ver =
            String::from_utf8_lossy(&serial.exec_sync("ver", Some(COMMAND_TIMEOUT))?).into_owned();
        log::debug!("FleaScope version: {ver}");

        let version = Self::parse_firmware_version(&ver).ok_or_else(|| {
            FleaConnectorError::FirmwareVersionUnparseable {
                raw: ver.trim().to_string(),
            }
        })?;

        Self::check_firmware_version(version)?;

        let hostname =
            String::from_utf8_lossy(&serial.exec_sync("hostname", Some(COMMAND_TIMEOUT))?)
                .into_owned();
        log::debug!("FleaScope hostname: {hostname}");

        Ok(Self { serial, hostname })
    }

    /// Set the waveform generator
    ///
    /// `hz` must be `0` or within the waveform's range: `10..=4_000_000` for
    /// [`Waveform::Square`], `2..=40_000` for the others. `0` stops the
    /// generator. Any other `hz` returns
    /// [`WaveformConfigError::FrequencyOutOfRange`] without contacting the
    /// device, so the previous waveform keeps running; the firmware would stop
    /// the generator without reporting an error.
    ///
    /// Returns [`WaveformConfigError::SerialTerminal`] with
    /// [`FleaTerminalError::UnexpectedResponse`] if the firmware prints
    /// anything in reply.
    pub fn set_waveform(&mut self, waveform: Waveform, hz: i32) -> Result<(), WaveformConfigError> {
        let range = waveform.frequency_range();
        if hz != 0 && !range.contains(&hz) {
            return Err(WaveformConfigError::FrequencyOutOfRange {
                waveform,
                hz,
                min: *range.start(),
                max: *range.end(),
            });
        }
        let command = format!("wave {} {}", waveform.as_str(), hz);
        let reply = self.serial.exec_sync(&command, Some(COMMAND_TIMEOUT))?;
        let reply = String::from_utf8_lossy(&reply);
        let reply = reply.trim();
        if !reply.is_empty() {
            return Err(FleaTerminalError::UnexpectedResponse {
                command: command.into(),
                response: reply.into(),
            }
            .into());
        }
        Ok(())
    }

    /// Convert number1 to prescaler value
    fn number1_to_prescaler(number1: u32) -> Result<u32, CaptureConfigError> {
        let ps = if number1 > 1000 { 16 } else { 1 };
        let t = ((Self::MCU_MHZ * f64::from(number1 * Self::INTERLEAVE)
            / f64::from(ps)
            / f64::from(Self::MSPS))
            + 0.5) as u32;

        if t == 0 {
            return Err(CaptureConfigError::TimeFrameTooSmall);
        }
        if t > 65535 {
            return Err(CaptureConfigError::TimeFrameTooLarge);
        }

        Ok(ps * t)
    }

    /// Convert prescaler to effective MSPS
    fn prescaler_to_effective_msps(prescaler: u32) -> f64 {
        Self::MCU_MHZ * f64::from(Self::INTERLEAVE) / f64::from(prescaler)
    }

    fn prepare_read_command(
        time_frame: Duration,
        trigger_fields: StringifiedTriggerConfig,
        delay: Option<Duration>,
    ) -> Result<(f64, String), CaptureConfigError> {
        profiling::scope!("prepare_read_command");

        let delay = delay.unwrap_or(Duration::from_millis(0));

        // Validate time frame
        if time_frame.as_secs_f64() > 3.49 {
            return Err(CaptureConfigError::TimeFrameTooLarge);
        }
        if time_frame.as_secs() == 0 && time_frame.as_micros() < 112 {
            return Err(CaptureConfigError::TimeFrameTooSmall);
        }

        let number1 = Self::MSPS * (time_frame.as_micros() as u32) / Self::TOTAL_SAMPLES;
        if number1 == 0 {
            return Err(CaptureConfigError::TimeFrameTooSmall);
        }

        let prescaler = Self::number1_to_prescaler(number1)?;
        let effective_msps = Self::prescaler_to_effective_msps(prescaler);

        // Validate delay: at most 1 second and at most 1M delay samples, which
        // is shorter at the above-1-MSPS rates of time frames under 2 ms.
        let delay_samples = (delay.as_micros() as f64 * effective_msps) as u32;
        if delay.as_secs_f64() > 1.0 || delay_samples > 1_000_000 {
            // Longest whole-µs delay whose samples still truncate to at most 1M.
            let max_samples_delay =
                Duration::from_micros((1_000_001.0 / effective_msps).ceil() as u64 - 1);
            return Err(CaptureConfigError::DelayTooLarge {
                max: max_samples_delay.min(Duration::from_secs(1)),
            });
        }
        Ok((
            effective_msps,
            format!(
                "scope {} {} {}",
                number1,
                trigger_fields.into_string(),
                delay_samples
            ),
        ))
    }

    /// Raw data read from the oscilloscope
    pub fn read_async(
        self,
        time_frame: Duration,
        trigger_fields: StringifiedTriggerConfig,
        delay: Option<Duration>,
    ) -> Result<ReadingFleaScope, (Self, CaptureConfigError)> {
        profiling::scope!("read_async");

        match Self::prepare_read_command(time_frame, trigger_fields, delay) {
            Ok((effective_msps, command)) => match self.serial.exec_async(&command) {
                Ok(data) => Ok(ReadingFleaScope {
                    hostname: self.hostname,
                    serial: data,
                    effective_msps,
                }),
                Err((serial, e)) => Err((
                    Self {
                        serial,
                        hostname: self.hostname,
                    },
                    e.into(),
                )),
            },
            Err(e) => Err((self, e)),
        }
    }

    pub fn read_sync(
        &mut self,
        time_frame: Duration,
        trigger_fields: StringifiedTriggerConfig,
        delay: Option<Duration>,
    ) -> Result<ScopeReading, CaptureConfigError> {
        profiling::scope!("read_sync");

        // No timeout: the capture waits for its trigger, which may take arbitrarily long.
        self.capture(time_frame, trigger_fields, delay, None)
    }

    /// [`Self::read_sync`] that gives up after `timeout`, for captures whose
    /// trigger fires right away.
    fn capture(
        &mut self,
        time_frame: Duration,
        trigger_fields: StringifiedTriggerConfig,
        delay: Option<Duration>,
        timeout: Option<Duration>,
    ) -> Result<ScopeReading, CaptureConfigError> {
        let (effective_msps, command) =
            Self::prepare_read_command(time_frame, trigger_fields, delay)?;

        let data = self.serial.exec_sync(&command, timeout)?;
        Ok(ScopeReading::from_wire_bytes(effective_msps, &data)?)
    }

    /// Stream the analog input at `config`'s sample rate until
    /// [`StreamingScope::stop`]; read the samples with [`StreamingScope::read`].
    pub fn stream(self, config: StreamConfig) -> Result<StreamingScope, (Self, FleaTerminalError)> {
        match self.serial.exec_async(&config.command()) {
            Ok(serial) => Ok(StreamingScope {
                hostname: self.hostname,
                serial,
                received: Vec::new(),
                carry: None,
            }),
            Err((serial, e)) => Err((
                Self {
                    serial,
                    hostname: self.hostname,
                },
                e,
            )),
        }
    }

    /// Start a digital bit-banging stream.
    /// `sample_period`: `Duration::ZERO` for as fast as possible, otherwise a
    /// whole number of microseconds, at most 139 808 µs; anything else is
    /// rejected with [`CaptureConfigError::InvalidSamplePeriod`].
    /// `n_samples_per_packet`: pre-agreed number of samples per packet; the
    /// firmware packs exactly this many samples into each flush with no inline
    /// header.  Use [`Self::compute_n_samples_per_packet`] to derive the value;
    /// it must be in `1..=504 / popcount(channel_mask)` so a packet fits the
    /// firmware's 63-byte buffer.
    ///
    /// The period is a [`Duration`] so it cannot be swapped with the sample
    /// count:
    ///
    /// ```no_run
    /// # use fleascope_rs::IdleFleaScope;
    /// # use std::time::Duration;
    /// # fn start(scope: IdleFleaScope) {
    /// let period = Duration::from_micros(50);
    /// let n = IdleFleaScope::compute_n_samples_per_packet(0x1, period);
    /// let _ = scope.digital_stream(0x1, period, n);
    /// # }
    /// ```
    ///
    /// ```compile_fail
    /// # use fleascope_rs::IdleFleaScope;
    /// # use std::time::Duration;
    /// # fn start(scope: IdleFleaScope) {
    /// let period = Duration::from_micros(50);
    /// let n = IdleFleaScope::compute_n_samples_per_packet(0x1, period);
    /// let _ = scope.digital_stream(0x1, n, period);
    /// # }
    /// ```
    pub fn digital_stream(
        self,
        channel_mask: u16,
        sample_period: Duration,
        n_samples_per_packet: u32,
    ) -> Result<DigitalStreamingScope, (Self, CaptureConfigError)> {
        if sample_period > Self::DIGITAL_STREAM_MAX_SAMPLE_PERIOD
            || !sample_period.subsec_nanos().is_multiple_of(1_000)
        {
            return Err((
                self,
                CaptureConfigError::InvalidSamplePeriod {
                    requested: sample_period,
                    max: Self::DIGITAL_STREAM_MAX_SAMPLE_PERIOD,
                },
            ));
        }
        let packet_bytes = match Self::digital_packet_bytes(channel_mask, n_samples_per_packet) {
            Ok(packet_bytes) => packet_bytes,
            Err(e) => return Err((self, e)),
        };
        let us_per_sample = sample_period.as_micros();
        let command =
            format!("digital_stream 0x{channel_mask:x} {us_per_sample} {n_samples_per_packet}");
        match self.serial.exec_async(&command) {
            Ok(serial) => Ok(DigitalStreamingScope {
                hostname: self.hostname,
                channel_mask,
                n_samples_per_packet: n_samples_per_packet as usize,
                packet_bytes,
                packet_period: sample_period * n_samples_per_packet,
                received: Vec::with_capacity(packet_bytes),
                serial,
            }),
            Err((serial, e)) => Err((
                Self {
                    serial,
                    hostname: self.hostname,
                },
                e.into(),
            )),
        }
    }

    /// Bytes per digital-stream packet, after checking the parameters against
    /// the firmware limits (9 channels, one 63-byte USB FS packet).
    fn digital_packet_bytes(
        channel_mask: u16,
        n_samples_per_packet: u32,
    ) -> Result<usize, CaptureConfigError> {
        if channel_mask == 0 || channel_mask > 0x1ff {
            return Err(CaptureConfigError::InvalidChannelMask(channel_mask));
        }
        let n_channels = channel_mask.count_ones();
        let max = Self::DIGITAL_PACKET_BITS / n_channels;
        if n_samples_per_packet == 0 || n_samples_per_packet > max {
            return Err(CaptureConfigError::InvalidSamplesPerPacket {
                requested: n_samples_per_packet,
                max,
            });
        }
        Ok((n_samples_per_packet * n_channels).div_ceil(8) as usize)
    }

    /// Compute the packet sample count that balances throughput vs host latency.
    /// - Free-run (`sample_period` zero): fill a full 63-byte USB FS packet.
    /// - Configured rate: target ~50 ms per packet.
    pub fn compute_n_samples_per_packet(channel_mask: u16, sample_period: Duration) -> u32 {
        let n_channels = channel_mask.count_ones().max(1);
        let max_samples = Self::DIGITAL_PACKET_BITS / n_channels;
        if sample_period.is_zero() {
            return max_samples;
        }
        let samples_50ms = (Duration::from_millis(50).as_nanos() / sample_period.as_nanos()).max(1);
        u32::try_from(samples_50ms).map_or(max_samples, |n| n.min(max_samples))
    }

    /// Set the hostname
    ///
    /// The device reports the hostname as its USB product name, which
    /// [`DeviceSelector::ByName`] matches exactly. `hostname` must therefore
    /// be 1 to 31 printable ASCII characters without leading or trailing
    /// spaces; anything else returns
    /// [`HostnameConfigError::InvalidHostname`] without contacting the device.
    /// The firmware would keep only the first 31 bytes, print the current
    /// name instead of setting an empty one, mangle non-ASCII bytes in the
    /// USB product name, and run the text after a line break as a command.
    pub fn set_hostname(&mut self, hostname: &str) -> Result<(), HostnameConfigError> {
        if hostname.is_empty()
            || hostname.len() > 31
            || hostname.starts_with(' ')
            || hostname.ends_with(' ')
            || !hostname.bytes().all(|b| (b' '..=b'~').contains(&b))
        {
            return Err(HostnameConfigError::InvalidHostname(hostname.into()));
        }
        self.serial
            .exec_sync(&format!("hostname {hostname}"), Some(COMMAND_TIMEOUT))?;
        self.hostname = hostname.to_string();
        Ok(())
    }

    /// Restore the interactive terminal (`echo on`, `prompt on`). Fails if
    /// the device does not acknowledge either within `COMMAND_TIMEOUT`.
    pub fn teardown(mut self) -> Result<(), FleaTerminalError> {
        self.serial.exec_sync("echo on", Some(COMMAND_TIMEOUT))?;
        self.serial.exec_sync("prompt on", Some(COMMAND_TIMEOUT))?;
        Ok(())
    }
}

/// Sample rate of an analog [`IdleFleaScope::stream`].
///
/// Each sample is the rounded mean of 4 of the 5 interleaved ADC readings the
/// firmware takes per sample period, a 12-bit ADC count like
/// [`ScopeReading::raw_bnc`]. The firmware sends it as 12 bits, so the stream
/// needs 1.5 bytes per sample on the wire.
///
/// The firmware does not notice when USB cannot carry the stream: it overwrites
/// samples before sending them, with no marker in the data. fleascope-fw's
/// `docs/commands.md` measured 1152 kB/s on a Linux host, which at 1.5 bytes per
/// sample is about 764 ksps; faster rates lose samples there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamConfig {
    /// Sample period in bus-clock ticks, the firmware's `stream` argument.
    period_ticks: u16,
}

impl StreamConfig {
    const BUS_CLOCK_HZ: f64 = IdleFleaScope::MCU_MHZ * 1e6;
    /// Shortest sample period the firmware accepts.
    const MIN_PERIOD_TICKS: u16 = 2;
    /// Readings summed per sample. The firmware scales the 14-bit sum of 4
    /// readings to 12 bits as `(sum + 2) >> 2`, their rounded mean.
    const AVERAGING: u32 = 4;
    /// Bits per sample on the wire.
    const BITWIDTH: u32 = 12;

    /// The sample period closest to `hz`: a whole number of 120 MHz bus-clock
    /// ticks, 2..=65535, so about 1.83 kHz to 60 MHz. [`Self::sample_rate`]
    /// gives the rate the device will use.
    pub fn from_sample_rate(hz: f64) -> Result<Self, CaptureConfigError> {
        // NaN casts to 0 and infinity to i64::MAX; both fail the range check.
        u16::try_from((Self::BUS_CLOCK_HZ / hz).round() as i64)
            .ok()
            .filter(|&ticks| ticks >= Self::MIN_PERIOD_TICKS)
            .map(|period_ticks| Self { period_ticks })
            .ok_or(CaptureConfigError::InvalidStreamSampleRate(hz))
    }

    /// Samples per second the device streams.
    pub fn sample_rate(&self) -> f64 {
        Self::BUS_CLOCK_HZ / f64::from(self.period_ticks)
    }

    fn command(self) -> String {
        format!(
            "stream {} {} {}",
            self.period_ticks,
            Self::AVERAGING,
            Self::BITWIDTH
        )
    }
}

impl Default for StreamConfig {
    /// About 51.4 ksps (2333 ticks), the rate of the firmware's plain `stream`.
    fn default() -> Self {
        Self { period_ticks: 2333 }
    }
}

pub struct StreamingScope {
    hostname: String,
    serial: BusyFleaTerminal,
    /// Bytes received but not yet returned: what a failed [`Self::read`] got.
    received: Vec<u8>,
    /// The second sample of the last 3-byte group read, when the caller asked
    /// for only the first; the next [`Self::read`] returns it first.
    carry: Option<u16>,
}

impl StreamingScope {
    pub fn stop(self) -> Result<IdleFleaScope, FleaTerminalError> {
        let serial = self.serial.cancel()?;
        Ok(IdleFleaScope {
            serial,
            hostname: self.hostname,
        })
    }

    /// Read the next `n` samples as 12-bit ADC counts.
    ///
    /// The firmware packs two samples into three bytes and sends them together,
    /// so an odd `n` reads one sample ahead and returns it from the next call.
    /// A failed read, e.g. `TimedOut` when the stream pauses longer than the
    /// port's read timeout, loses nothing: the next call continues with the
    /// carried sample and the bytes the failed call received.
    pub fn read(&mut self, n: usize) -> Result<Vec<u16>, std::io::Error> {
        profiling::scope!("StreamingScope::read");
        if n == 0 {
            return Ok(Vec::new());
        }
        let len = (n - usize::from(self.carry.is_some())).div_ceil(2) * 3;
        let missing = len.saturating_sub(self.received.len());
        self.received.reserve(missing);
        // Unlike `read_exact`, `read_to_end` keeps the bytes it read before an
        // error, so the next call does not start in the middle of a group.
        self.serial
            .by_ref()
            .take(missing as u64)
            .read_to_end(&mut self.received)?;
        if self.received.len() < len {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        let mut samples = Vec::with_capacity(n + 1);
        samples.extend(self.carry.take());
        Self::unpack_samples(self.received.drain(..len).as_slice(), &mut samples);
        if samples.len() > n {
            self.carry = samples.pop();
        }
        Ok(samples)
    }

    /// Unpack the firmware's LSB-first 12-bit stream: bytes `b0 b1 b2` hold
    /// sample 0 in `b0` and the low nibble of `b1`, sample 1 in the high
    /// nibble of `b1` and `b2`.
    fn unpack_samples(bytes: &[u8], samples: &mut Vec<u16>) {
        let (groups, _) = bytes.as_chunks::<3>();
        for &[b0, b1, b2] in groups {
            let group = u32::from(b0) | u32::from(b1) << 8 | u32::from(b2) << 16;
            samples.extend([(group & 0xfff) as u16, (group >> 12) as u16]);
        }
    }
}

/// A running digital stream, started by [`IdleFleaScope::digital_stream`].
///
/// The device keeps the channel mask and packet size it was started with, and
/// packets carry no header, so neither can be changed while streaming:
///
/// ```compile_fail
/// # fn change(stream: &mut fleascope_rs::DigitalStreamingScope) {
/// stream.channel_mask = 0x3;
/// # }
/// ```
///
/// ```compile_fail
/// # fn change(stream: &mut fleascope_rs::DigitalStreamingScope) {
/// stream.n_samples_per_packet = 64;
/// # }
/// ```
///
/// To change them, [`stop`](Self::stop) the stream and start a new one.
pub struct DigitalStreamingScope {
    hostname: String,
    channel_mask: u16,
    /// Pre-agreed samples per packet — no inline header in the wire format.
    n_samples_per_packet: usize,
    /// Bytes per packet = `ceil(n_samples_per_packet * popcount(channel_mask) / 8)`.
    packet_bytes: usize,
    /// How long the firmware takes to fill a packet: `n_samples_per_packet`
    /// sample periods, up to 139.8 ms per sample.
    packet_period: Duration,
    /// Bytes of the current packet received so far: what a failed
    /// [`Self::read_packet`] got.
    received: Vec<u8>,
    serial: BusyFleaTerminal,
}

impl DigitalStreamingScope {
    /// The digital inputs being streamed: bit `n` = channel `n`.
    pub fn channel_mask(&self) -> u16 {
        self.channel_mask
    }

    /// Samples in each packet, and so in each [`Self::read_packet`] result.
    pub fn n_samples_per_packet(&self) -> usize {
        self.n_samples_per_packet
    }

    pub fn stop(self) -> Result<IdleFleaScope, FleaTerminalError> {
        let serial = self.serial.cancel()?;
        Ok(IdleFleaScope {
            serial,
            hostname: self.hostname,
        })
    }

    /// Read one packet and decode it into per-sample bitmasks.
    /// Reads exactly `packet_bytes` bytes (no header) and decodes
    /// exactly `n_samples_per_packet` samples — zero-padded trailing bits
    /// in the last byte are never decoded.
    ///
    /// Waits as long as the firmware takes to fill a packet
    /// (`n_samples_per_packet` × `us_per_sample`), even when that is longer
    /// than the port's 70 ms read timeout. Fails with `TimedOut` only when
    /// the stream stays silent for a read timeout after the packet is due.
    /// A failed read loses nothing: the next call continues the packet with
    /// the bytes the failed call received.
    pub fn read_packet(&mut self) -> Result<Vec<u16>, std::io::Error> {
        profiling::scope!("DigitalStreamingScope::read_packet");
        let due = Instant::now() + self.packet_period;
        loop {
            let read_start = Instant::now();
            let missing = self.packet_bytes.saturating_sub(self.received.len());
            // `read_to_end` keeps the bytes it read before an error, so a
            // retry, or the next call after a failure, continues the packet.
            match self
                .serial
                .by_ref()
                .take(missing as u64)
                .read_to_end(&mut self.received)
            {
                Ok(_) => break,
                // A read that began before the packet was due has not waited
                // a full read timeout past it: at slow rates the port times
                // out while the firmware is still filling the packet.
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut && read_start < due => {}
                Err(e) => return Err(e),
            }
        }
        if self.received.len() < self.packet_bytes {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        let samples =
            Self::decode_packet(&self.received, self.channel_mask, self.n_samples_per_packet);
        self.received.clear();
        Ok(samples)
    }

    /// Unpack the firmware's LSB-first bit stream: sample `s`, active channel
    /// `k` (in ascending channel order) is bit `s * popcount(mask) + k`.
    fn decode_packet(buffer: &[u8], channel_mask: u16, n_samples: usize) -> Vec<u16> {
        let n_channels = channel_mask.count_ones() as usize;
        let active: Vec<usize> = (0..9).filter(|&i| channel_mask & (1 << i) != 0).collect();
        let bit_set = |bit_idx: usize| {
            buffer
                .get(bit_idx / 8)
                .is_some_and(|byte| (byte >> (bit_idx % 8)) & 1 != 0)
        };
        (0..n_samples)
            .map(|s| {
                active
                    .iter()
                    .enumerate()
                    .filter(|&(ch_idx, _)| bit_set(s * n_channels + ch_idx))
                    .fold(0u16, |mask, (_, &virt_ch)| mask | (1 << virt_ch))
            })
            .collect()
    }
}

/// Spread in ADC counts within which a calibration capture counts as stable.
const STABLE_SIGNAL_MAX_SPREAD: f64 = 14.0;

/// Unvalidated calibration levels, named so the two `f64`s cannot be swapped;
/// validate them into a [`Calibration`] with [`Calibration::new`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CalibrationLevels {
    /// ADC reading at 0 V.
    pub zero: f64,
    /// Rise in ADC counts from 0 V to 3.3 V.
    pub span_3v3: f64,
}

/// A validated probe calibration that converts ADC counts to volts: the ADC
/// reading at 0 V and the rise in counts from 0 V to 3.3 V.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Calibration {
    zero: f64,
    span_3v3: f64,
}

impl Calibration {
    /// Smallest accepted 0 V → 3.3 V span in ADC counts: the noise a single
    /// stable calibration reading may have, so a smaller span is no step at all.
    pub const MIN_SPAN_3V3: f64 = STABLE_SIGNAL_MAX_SPREAD;

    /// Validate `levels` into a calibration.
    ///
    /// Rejects a non-finite `zero` with [`CalibrationError::NonFiniteZero`] and
    /// a non-finite span or one not above [`Self::MIN_SPAN_3V3`] with
    /// [`CalibrationError::DegenerateSpan`].
    pub fn new(levels: CalibrationLevels) -> Result<Self, CalibrationError> {
        let CalibrationLevels { zero, span_3v3 } = levels;
        if !zero.is_finite() {
            return Err(CalibrationError::NonFiniteZero { zero });
        }
        if !span_3v3.is_finite() || span_3v3 <= Self::MIN_SPAN_3V3 {
            return Err(CalibrationError::DegenerateSpan { zero, span_3v3 });
        }
        Ok(Self { zero, span_3v3 })
    }

    /// The validated levels, e.g. for the host to save and later restore.
    pub fn levels(&self) -> CalibrationLevels {
        CalibrationLevels {
            zero: self.zero,
            span_3v3: self.span_3v3,
        }
    }

    fn to_voltage(self, raw_value: f64) -> f64 {
        (raw_value - self.zero) / self.span_3v3 * 3.3
    }

    fn to_raw(self, voltage: f64) -> f64 {
        (voltage / 3.3).mul_add(self.span_3v3, self.zero)
    }
}

#[derive(Debug, Clone, Copy, Default)]
enum ProbeCalibration {
    #[default]
    Uncalibrated,
    /// [`FleaProbe::calibrate_0`] ran, [`FleaProbe::calibrate_3v3`] has not.
    ZeroOnly(f64),
    Calibrated(Calibration),
}

#[derive(Debug, Clone, Default)]
pub struct FleaProbe {
    calibration: ProbeCalibration,
}

impl FleaProbe {
    /// Create a new, uncalibrated probe
    pub fn new() -> Self {
        Self::default()
    }

    /// Restore a calibration, e.g. one the host saved from [`Self::calibration`].
    pub fn set_calibration(&mut self, calibration: Calibration) {
        self.calibration = ProbeCalibration::Calibrated(calibration);
    }

    /// Calibrated BNC voltages for `raw` ADC counts, e.g. [`ScopeReading::raw_bnc`]
    /// or a batch from [`StreamingScope::read`].
    pub fn voltages<'a>(
        &self,
        raw: &'a [u16],
    ) -> Result<impl ExactSizeIterator<Item = f64> + 'a, CalibrationError> {
        let calibration = self.require_calibration()?;
        Ok(raw
            .iter()
            .map(move |&r| calibration.to_voltage(f64::from(r))))
    }

    /// Read a stable value for calibration purposes
    pub fn read_stable_value_for_calibration(
        &self,
        scope: &mut IdleFleaScope,
    ) -> Result<f64, CalibrationError> {
        let trigger_fields = DigitalTrigger::start_capturing_when()
            .is_matching()
            .into_trigger_fields();

        // The auto trigger fires at once, so a silent device is bounded like
        // any other non-capture command.
        let capture = match scope.capture(
            Duration::from_millis(20),
            trigger_fields,
            None,
            Some(COMMAND_TIMEOUT),
        ) {
            Ok(reading) => reading,
            Err(CaptureConfigError::SerialTerminal(e)) => return Err(e.into()),
            Err(CaptureConfigError::MalformedCapture(e)) => return Err(e.into()),
            Err(e) => return Err(CalibrationError::CaptureRejected(Box::new(e))),
        };

        let min_val = capture
            .raw_bnc
            .iter()
            .min()
            .map_or(f64::INFINITY, |&v| f64::from(v));
        let max_val = capture
            .raw_bnc
            .iter()
            .max()
            .map_or(f64::NEG_INFINITY, |&v| f64::from(v));

        if max_val - min_val > STABLE_SIGNAL_MAX_SPREAD {
            return Err(CalibrationError::UnstableSignal);
        }

        let sum: f64 = capture.raw_bnc.iter().map(|&v| f64::from(v)).sum();
        Ok(sum / capture.len() as f64)
    }

    /// Convert raw ADC value to voltage
    pub fn raw_to_voltage(&self, raw_value: f64) -> Result<f64, CalibrationError> {
        Ok(self.require_calibration()?.to_voltage(raw_value))
    }

    fn require_calibration(&self) -> Result<Calibration, CalibrationError> {
        self.calibration()
            .ok_or(CalibrationError::NoCalibrationPresent)
    }

    /// Convert voltage to raw ADC value
    pub fn voltage_to_raw(&self, voltage: f64) -> Result<f64, CalibrationError> {
        Ok(self.require_calibration()?.to_raw(voltage))
    }

    /// Measure the 0 V level with the probe on ground and return it.
    ///
    /// A complete calibration keeps its 3.3 V level. If that level is not
    /// above the new zero by more than [`Calibration::MIN_SPAN_3V3`], it is
    /// dropped: the probe keeps only the new zero and is uncalibrated until
    /// [`Self::calibrate_3v3`] measures 3.3 V again.
    pub fn calibrate_0(&mut self, scope: &mut IdleFleaScope) -> Result<f64, CalibrationError> {
        let cal_zero = self.read_stable_value_for_calibration(scope)?;
        let kept_3v3 = match self.calibration {
            ProbeCalibration::Calibrated(previous) => Calibration::new(CalibrationLevels {
                zero: cal_zero,
                span_3v3: previous.to_raw(3.3) - cal_zero,
            })
            .ok(),
            ProbeCalibration::Uncalibrated | ProbeCalibration::ZeroOnly(_) => None,
        };
        self.calibration = kept_3v3.map_or(
            ProbeCalibration::ZeroOnly(cal_zero),
            ProbeCalibration::Calibrated,
        );
        Ok(cal_zero)
    }

    /// Measure the 3.3 V level with the probe on 3.3 V, after [`Self::calibrate_0`].
    ///
    /// Returns [`CalibrationError::DegenerateSpan`] and leaves the probe
    /// unchanged if the level is not above the 0 V level by more than
    /// [`Calibration::MIN_SPAN_3V3`], e.g. because the probe is still on ground.
    pub fn calibrate_3v3(
        &mut self,
        scope: &mut IdleFleaScope,
    ) -> Result<Calibration, CalibrationError> {
        let cal_zero = match self.calibration {
            ProbeCalibration::Uncalibrated => return Err(CalibrationError::NoZeroCalibrarion),
            ProbeCalibration::ZeroOnly(zero) => zero,
            ProbeCalibration::Calibrated(calibration) => calibration.zero,
        };

        let raw_3v3 = self.read_stable_value_for_calibration(scope)?;
        let calibration = Calibration::new(CalibrationLevels {
            zero: cal_zero,
            span_3v3: raw_3v3 - cal_zero,
        })?;
        self.calibration = ProbeCalibration::Calibrated(calibration);

        Ok(calibration)
    }

    /// The complete calibration, or `None` before both 0 V and 3.3 V are known.
    pub fn calibration(&self) -> Option<Calibration> {
        match self.calibration {
            ProbeCalibration::Calibrated(calibration) => Some(calibration),
            ProbeCalibration::Uncalibrated | ProbeCalibration::ZeroOnly(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AnalogTrigger;

    #[test]
    fn digital_packet_bytes_enforces_firmware_limits() {
        use CaptureConfigError::{InvalidChannelMask, InvalidSamplesPerPacket};
        let bytes = IdleFleaScope::digital_packet_bytes;
        assert!(matches!(bytes(0, 1), Err(InvalidChannelMask(0))));
        assert!(matches!(bytes(0x200, 1), Err(InvalidChannelMask(0x200))));
        // 9 channels: at most 504 / 9 = 56 samples fit 63 bytes.
        assert_eq!(bytes(0x1ff, 56).unwrap(), 63);
        assert!(matches!(
            bytes(0x1ff, 57),
            Err(InvalidSamplesPerPacket {
                requested: 57,
                max: 56
            })
        ));
        assert!(matches!(
            bytes(0x1, 0),
            Err(InvalidSamplesPerPacket {
                requested: 0,
                max: 504
            })
        ));
        // 3 channels × 5 samples = 15 bits → 2 bytes.
        assert_eq!(bytes(0b101_0001, 5).unwrap(), 2);
    }

    #[test]
    fn compute_n_samples_per_packet_stays_within_limits() {
        let n =
            |mask, us| IdleFleaScope::compute_n_samples_per_packet(mask, Duration::from_micros(us));
        // Free-run fills the packet.
        assert_eq!(n(0x1ff, 0), 56);
        assert_eq!(n(0x1, 0), 504);
        // 1 kHz → 50 samples in 50 ms.
        assert_eq!(n(0x1, 1000), 50);
        // Capped by the packet size.
        assert_eq!(n(0x1ff, 10), 56);
        // 10 Hz → 0.5 samples in 50 ms, rounded up to 1.
        assert_eq!(n(0x1, 100_000), 1);
        // 50 Hz → 2 samples.
        assert_eq!(n(0x1, 20_000), 2);
        // Never 0, and always accepted by digital_stream.
        for (mask, us) in [(0x1, 139_808), (0x1ff, 0), (0x1ff, 8738), (0x3, 1)] {
            assert!(IdleFleaScope::digital_packet_bytes(mask, n(mask, us)).is_ok());
        }
    }

    #[test]
    fn decode_packet_maps_lsb_first_bits_to_sparse_channels() {
        // Channels 0, 4 and 8 active; firmware packs (ch0, ch4, ch8) per
        // sample, LSB first. Samples: {ch0}, {ch4, ch8}, {all}, {}.
        // Bit stream (index 0 first): 1 0 0 | 0 1 1 | 1 1 1 | 0 0 0
        // → byte 0 = bits 0..=7 = 0b1111_0001, byte 1 = bit 8 = 0b0000_0001.
        let decoded = DigitalStreamingScope::decode_packet(&[0b1111_0001, 0b0000_0001], 0x111, 4);
        assert_eq!(decoded, [0x001, 0x110, 0x111, 0x000]);
    }

    #[test]
    fn test_waveform_as_str() {
        assert_eq!(Waveform::Sine.as_str(), "sine");
        assert_eq!(Waveform::Square.as_str(), "square");
        assert_eq!(Waveform::Triangle.as_str(), "triangle");
        assert_eq!(Waveform::Ekg.as_str(), "ekg");
    }

    #[test]
    fn test_number1_to_prescaler() {
        assert!(IdleFleaScope::number1_to_prescaler(100).is_ok());
        assert!(IdleFleaScope::number1_to_prescaler(0).is_err());
    }

    #[test]
    fn test_prepare_read_command_accepts_advertised_min_time_frame() {
        let read = |micros| {
            let trigger = DigitalTrigger::start_capturing_when()
                .is_matching()
                .into_trigger_fields();
            IdleFleaScope::prepare_read_command(Duration::from_micros(micros), trigger, None)
        };
        // The error message is what callers see; the minimum it names must be accepted.
        let message = CaptureConfigError::TimeFrameTooSmall.to_string();
        let min: u64 = message
            .split(|c: char| !c.is_ascii_digit())
            .find(|s| !s.is_empty())
            .and_then(|s| s.parse().ok())
            .expect("message names a minimum");
        assert!(read(min).is_ok(), "{min}us rejected: {:?}", read(min));
        assert!(matches!(
            read(min - 1),
            Err(CaptureConfigError::TimeFrameTooSmall)
        ));
    }

    #[test]
    fn test_prepare_read_command_delay_error_names_the_real_max() {
        let read = |time_frame, delay| {
            let trigger = DigitalTrigger::start_capturing_when()
                .is_matching()
                .into_trigger_fields();
            IdleFleaScope::prepare_read_command(time_frame, trigger, Some(delay))
        };
        // Every time frame under 2 ms has its own above-1-MSPS rate; the rest share 1 second.
        let time_frames = (112..=2_100).chain([10_000, 1_000_000, 3_490_000]);
        for time_frame in time_frames.map(Duration::from_micros) {
            // The max the error names is what callers see: it must be accepted, and
            // anything above it refused with the same max.
            let max = match read(time_frame, Duration::from_secs(2)) {
                Err(CaptureConfigError::DelayTooLarge { max }) => max,
                other => panic!("{time_frame:?}: {other:?}"),
            };
            if time_frame >= Duration::from_millis(2) {
                assert_eq!(max, Duration::from_secs(1), "{time_frame:?}");
            }
            let at_max = read(time_frame, max);
            assert!(
                at_max.is_ok(),
                "{time_frame:?}: max {max:?} rejected: {at_max:?}"
            );
            let above = read(time_frame, max + Duration::from_micros(1));
            assert!(
                matches!(above, Err(CaptureConfigError::DelayTooLarge { max: m }) if m == max),
                "{time_frame:?}: 1us above max {max:?}: {above:?}"
            );
        }
        // 1 ms frames sample at 2 MSPS and 112 µs ones at 600/33 MSPS.
        for (time_frame, max) in [(1_000, 500), (112, 55)] {
            let time_frame = Duration::from_micros(time_frame);
            let max = Duration::from_millis(max);
            let result = read(time_frame, Duration::from_millis(600));
            assert!(
                matches!(result, Err(CaptureConfigError::DelayTooLarge { max: m }) if m == max),
                "{time_frame:?}: {result:?}"
            );
        }
        let (_, command) = read(Duration::from_millis(1), Duration::from_millis(500)).unwrap();
        assert!(command.ends_with(" 1000000"), "{command}");
    }

    /// Samples 0x123, 0x456, 0x789, 0xabc, 0xfff, 0x000, 0x800, 0x000 packed
    /// as fleascope-fw's `stream_pack_sample` sends them at bitwidth 12: LSB
    /// first, two samples per three bytes.
    const PACKED_STREAM: &[u8] = &[
        0x23, 0x61, 0x45, 0x89, 0xc7, 0xab, 0xff, 0x0f, 0x00, 0x00, 0x08, 0x00,
    ];

    fn streaming_scope(config: StreamConfig) -> StreamingScope {
        streaming_scope_sending(config, PACKED_STREAM)
    }

    fn streaming_scope_sending(config: StreamConfig, bytes: &'static [u8]) -> StreamingScope {
        use crate::serial_terminal::tests::{FakeDevice, idle_fake_device};
        use std::collections::VecDeque;
        let mut device = FakeDevice::new(0, None, 0);
        device.ver_reply = "4.0.0 (checksum 0x1a2b)";
        device.stream_command = Some(config.command());
        device.stream_bursts = VecDeque::from([bytes]);
        let scope = IdleFleaScope::new(idle_fake_device(device)).expect("4.0.0 accepted");
        scope
            .stream(config)
            .map_err(|(_, e)| e)
            .expect("stream starts")
    }

    #[test]
    fn stream_reads_odd_and_even_batches_in_order() {
        let mut stream = streaming_scope(StreamConfig::default());
        assert_eq!(stream.read(1).unwrap(), [0x123]);
        assert_eq!(stream.read(0).unwrap(), []);
        assert_eq!(stream.read(2).unwrap(), [0x456, 0x789]);
        assert_eq!(stream.read(3).unwrap(), [0xabc, 0xfff, 0x000]);
        assert_eq!(stream.read(1).unwrap(), [0x800]);
        assert_eq!(stream.read(1).unwrap(), [0x000]);
        // Nothing left: the device has not sent the next sample yet.
        assert!(stream.read(1).is_err());
    }

    #[test]
    fn stream_keeps_carried_sample_when_read_times_out() {
        // The device has sent only the first group: 0x123 and 0x456.
        let mut stream = streaming_scope_sending(StreamConfig::default(), &PACKED_STREAM[..3]);
        assert_eq!(stream.read(1).unwrap(), [0x123]);
        // 0x456 is carried; the second sample needs a group that has not arrived.
        assert!(stream.read(2).is_err());
        // A retry still gets 0x456, without a gap.
        assert_eq!(stream.read(1).unwrap(), [0x456]);
    }

    #[test]
    fn stream_reads_even_batches_without_carry() {
        let mut stream = streaming_scope(StreamConfig::default());
        assert_eq!(stream.read(4).unwrap(), [0x123, 0x456, 0x789, 0xabc]);
        assert_eq!(stream.read(4).unwrap(), [0xfff, 0x000, 0x800, 0x000]);
    }

    #[test]
    fn stream_config_requests_12_bit_rounded_mean_at_nearest_period() {
        // Default keeps the firmware's ~51.4 ksps.
        assert_eq!(StreamConfig::default().command(), "stream 2333 4 12");
        let config = StreamConfig::from_sample_rate(51_429.0).unwrap();
        assert_eq!(config, StreamConfig::default());
        assert!((config.sample_rate() - 120e6 / 2333.0).abs() < 1e-6);
        assert_eq!(
            StreamConfig::from_sample_rate(500_000.0).unwrap().command(),
            "stream 240 4 12"
        );
        // Firmware limits: 2..=65535 ticks.
        assert_eq!(
            StreamConfig::from_sample_rate(60e6).unwrap().command(),
            "stream 2 4 12"
        );
        assert_eq!(
            StreamConfig::from_sample_rate(120e6 / 65535.0)
                .unwrap()
                .command(),
            "stream 65535 4 12"
        );
        for hz in [
            120e6 / 65536.0,
            100e6,
            0.0,
            -51_429.0,
            f64::NAN,
            f64::INFINITY,
        ] {
            assert!(
                matches!(
                    StreamConfig::from_sample_rate(hz),
                    Err(CaptureConfigError::InvalidStreamSampleRate(r)) if r.to_bits() == hz.to_bits()
                ),
                "{hz} Hz accepted"
            );
        }
    }

    /// A stream pause longer than the port's 70ms read timeout fails the read
    /// that hits it. The bytes that read already received must not be lost:
    /// the next read continues with them, so groups stay aligned.
    #[test]
    fn stream_read_keeps_received_bytes_across_a_read_timeout() {
        use crate::serial_terminal::tests::{FakeDevice, idle_fake_device};
        use std::collections::VecDeque;
        let config = StreamConfig::default();
        let mut device = FakeDevice::new(0, None, 0);
        device.ver_reply = "4.0.0 (checksum 0x1a2b)";
        device.stream_command = Some(config.command());
        // The device pauses after the first byte of the second group.
        device.stream_bursts = VecDeque::from([&PACKED_STREAM[..4], &PACKED_STREAM[4..]]);
        let mut stream = IdleFleaScope::new(idle_fake_device(device))
            .expect("4.0.0 accepted")
            .stream(config)
            .map_err(|(_, e)| e)
            .expect("stream started");

        let err = stream.read(4).expect_err("the pause times the read out");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        // Fewer samples than the failed read asked for are served from the
        // bytes it received; the rest picks up after them.
        assert_eq!(stream.read(1).expect("stream resumed"), [0x123]);
        assert_eq!(
            stream.read(3).expect("stream resumed"),
            [0x456, 0x789, 0xabc]
        );
        assert_eq!(
            stream.read(4).expect("stream resumed"),
            [0xfff, 0x000, 0x800, 0x000]
        );
    }

    /// At the longest period, `compute_n_samples_per_packet` gives 1 sample
    /// per packet, so a packet comes every 139.8 ms: the port's 70 ms read
    /// timeout fires twice before it is due. `read_packet` must wait for it,
    /// and only report `TimedOut` once the stream stays silent past that.
    #[test]
    fn digital_read_packet_waits_for_a_packet_slower_than_the_read_timeout() {
        use crate::serial_terminal::tests::{FakeDevice, idle_fake_device};
        use std::collections::VecDeque;
        let mut device = FakeDevice::new(0, None, 0);
        device.ver_reply = "4.0.0 (checksum 0x1a2b)";
        // Channel 0 high, then low; the empty burst is a second timed-out read.
        device.stream_bursts = VecDeque::from([&[0x01][..], &[][..], &[0x00][..]]);
        let period = IdleFleaScope::DIGITAL_STREAM_MAX_SAMPLE_PERIOD;
        let n = IdleFleaScope::compute_n_samples_per_packet(0x1, period);
        assert_eq!(n, 1);
        device.stream_command = Some(format!("digital_stream 0x1 139808 {n}"));
        let mut stream = IdleFleaScope::new(idle_fake_device(device))
            .expect("4.0.0 accepted")
            .digital_stream(0x1, period, n)
            .map_err(|(_, e)| e)
            .expect("digital stream started");

        assert_eq!(stream.read_packet().expect("first packet"), [0x1]);
        assert_eq!(stream.read_packet().expect("packet not due yet"), [0x0]);
        let err = stream
            .read_packet()
            .expect_err("the stream stays silent past the next packet");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    }

    /// `read_packet` waits for a packet as long as the firmware takes to fill
    /// it: one sample period per sample in the packet.
    #[test]
    fn digital_stream_packet_period_spans_every_sample_in_the_packet() {
        use crate::serial_terminal::tests::{FakeDevice, idle_fake_device};
        let mut device = FakeDevice::new(0, None, 0);
        device.ver_reply = "4.0.0 (checksum 0x1a2b)";
        device.stream_command = Some("digital_stream 0x1 1000 50".into());
        let stream = IdleFleaScope::new(idle_fake_device(device))
            .expect("4.0.0 accepted")
            .digital_stream(0x1, Duration::from_millis(1), 50)
            .map_err(|(_, e)| e)
            .expect("digital stream started");
        assert_eq!(stream.packet_period, Duration::from_millis(50));
    }

    /// The accessors report the parameters the device was started with, the
    /// ones `read_packet` decodes by.
    #[test]
    fn digital_stream_reports_the_parameters_it_was_started_with() {
        use crate::serial_terminal::tests::{FakeDevice, idle_fake_device};
        let mut device = FakeDevice::new(0, None, 0);
        device.ver_reply = "4.0.0 (checksum 0x1a2b)";
        device.stream_command = Some("digital_stream 0x5 1000 8".into());
        let stream = IdleFleaScope::new(idle_fake_device(device))
            .expect("4.0.0 accepted")
            .digital_stream(0x5, Duration::from_millis(1), 8)
            .map_err(|(_, e)| e)
            .expect("digital stream started");
        assert_eq!(stream.channel_mask(), 0x5);
        assert_eq!(stream.n_samples_per_packet(), 8);
    }

    /// The firmware takes whole microseconds: a sub-microsecond remainder or a
    /// period above the maximum is rejected before anything is sent.
    #[test]
    fn digital_stream_rejects_periods_the_firmware_cannot_take() {
        use crate::serial_terminal::tests::{FakeDevice, idle_fake_device};
        let mut device = FakeDevice::new(0, None, 0);
        device.ver_reply = "4.0.0 (checksum 0x1a2b)";
        let mut scope = IdleFleaScope::new(idle_fake_device(device)).expect("4.0.0 accepted");
        let max = IdleFleaScope::DIGITAL_STREAM_MAX_SAMPLE_PERIOD;
        for period in [Duration::from_nanos(1_500), max + Duration::from_micros(1)] {
            let Err((returned, err)) = scope.digital_stream(0x1, period, 1) else {
                panic!("{period:?} accepted");
            };
            assert!(
                matches!(err, CaptureConfigError::InvalidSamplePeriod { requested, max: m }
                    if requested == period && m == max),
                "{period:?}: {err:?}"
            );
            scope = returned;
        }
    }

    /// A stream pause longer than the port's read timeout once the packet is
    /// due fails the `read_packet` that hits it. The bytes it already received
    /// must not be lost: packets carry no header, so the next call has to
    /// continue the packet or every later one is decoded misaligned.
    #[test]
    fn digital_read_packet_keeps_received_bytes_across_a_read_timeout() {
        use crate::serial_terminal::tests::{FakeDevice, idle_fake_device};
        use std::collections::VecDeque;
        let mut device = FakeDevice::new(0, None, 0);
        device.ver_reply = "4.0.0 (checksum 0x1a2b)";
        // 8 channels, 2 samples: each packet is 2 bytes, one per sample. The
        // device pauses after the first byte of the first packet.
        device.stream_bursts = VecDeque::from([&[0xaa][..], &[0x55, 0x0f, 0xf0][..]]);
        device.stream_command = Some("digital_stream 0xff 0 2".to_string());
        let mut stream = IdleFleaScope::new(idle_fake_device(device))
            .expect("4.0.0 accepted")
            .digital_stream(0xff, Duration::ZERO, 2)
            .map_err(|(_, e)| e)
            .expect("digital stream started");

        let err = stream
            .read_packet()
            .expect_err("the pause past the due packet times the read out");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert_eq!(stream.read_packet().expect("stream resumed"), [0xaa, 0x55]);
        assert_eq!(stream.read_packet().expect("stream resumed"), [0x0f, 0xf0]);
    }

    /// A stream that ends partway through a packet fails with `UnexpectedEof`
    /// rather than decoding the partial packet.
    #[test]
    fn digital_read_packet_reports_a_stream_ending_mid_packet() {
        use crate::serial_terminal::tests::{FakeDevice, idle_fake_device};
        use std::collections::VecDeque;
        let mut device = FakeDevice::new(0, None, 0);
        device.ver_reply = "4.0.0 (checksum 0x1a2b)";
        // 8 channels, 2 samples: 2 bytes per packet, of which only 1 arrives.
        device.stream_bursts = VecDeque::from([&[0xaa][..]]);
        device.stream_ends = true;
        device.stream_command = Some("digital_stream 0xff 0 2".to_string());
        let mut stream = IdleFleaScope::new(idle_fake_device(device))
            .expect("4.0.0 accepted")
            .digital_stream(0xff, Duration::ZERO, 2)
            .map_err(|(_, e)| e)
            .expect("digital stream started");

        let err = stream
            .read_packet()
            .expect_err("half a packet is not a packet");
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
    }

    /// Four samples as the firmware prints them: `printf("%d,%x\n", adc, bits)`
    /// (fleascope-fw cpustick/scope-command.c), i.e. unprefixed hex bitmaps,
    /// with the CRLF line endings of the serial terminal.
    const CAPTURE: &[u8] = b"2048,0\r\n2100,3ff\r\n1996,205\r\n2500,0\r\n";

    fn reading_of(data: &[u8]) -> ScopeReading {
        ScopeReading::from_wire_bytes(2.0, data).unwrap()
    }

    fn reading() -> ScopeReading {
        reading_of(CAPTURE)
    }

    fn assert_close(got: &[f64], want: &[f64]) {
        assert_eq!(got.len(), want.len(), "{got:?} != {want:?}");
        for (g, w) in got.iter().zip(want) {
            assert!((g - w).abs() < 1e-12, "{got:?} != {want:?}");
        }
    }

    #[test]
    fn parse_yields_time_raw_and_bitmap() {
        let capture = reading();

        // 2 MSPS → 0.5 µs per sample.
        assert_close(
            &capture.times().collect::<Vec<_>>(),
            &[0.0, 0.5e-6, 1.0e-6, 1.5e-6],
        );
        assert_eq!(capture.raw_bnc(), [2048, 2100, 1996, 2500]);
        assert_eq!(capture.bitmap(), [0x0, 0x3ff, 0x205, 0x0]);
    }

    #[test]
    fn parse_reads_all_digit_bitmaps_as_hex() {
        let capture = reading_of(b"2048,0\r\n2049,10\r\n2047,205\r\n");

        // 0x10 = bit 4; 0x205 = bits 0, 2 and 9.
        assert_eq!(capture.bit(0).collect::<Vec<_>>(), [false, false, true]);
        assert_eq!(capture.bit(2).collect::<Vec<_>>(), [false, false, true]);
        assert_eq!(capture.bit(4).collect::<Vec<_>>(), [false, true, false]);
        assert_eq!(capture.bit(9).collect::<Vec<_>>(), [false, false, true]);
    }

    #[test]
    fn bit_splits_hex_bitmap_into_channels() {
        let capture = reading();

        // 0x205 = bits 0, 2 and 9.
        let expected: [[bool; 4]; 10] = [
            [false, true, true, false],
            [false, true, false, false],
            [false, true, true, false],
            [false, true, false, false],
            [false, true, false, false],
            [false, true, false, false],
            [false, true, false, false],
            [false, true, false, false],
            [false, true, false, false],
            [false, true, true, false],
        ];
        for (bit, want) in (0u8..).zip(&expected) {
            assert_eq!(&capture.bit(bit).collect::<Vec<_>>(), want, "bit_{bit}");
        }
    }

    #[test]
    fn voltages_maps_raw_to_volts() {
        let mut probe = FleaProbe::new();
        // 2048 → 0 V, 2048 + 1000 → 3.3 V.
        probe.set_calibration(
            Calibration::new(CalibrationLevels {
                zero: 2048.0,
                span_3v3: 1000.0,
            })
            .unwrap(),
        );

        let volts: Vec<f64> = probe.voltages(reading().raw_bnc()).unwrap().collect();

        assert_close(&volts, &[0.0, 0.1716, -0.1716, 1.4916]);
    }

    #[test]
    fn test_uncalibrated_probe_conversions_return_error() {
        let probe = FleaProbe::new();
        assert!(matches!(
            probe.voltage_to_raw(1.0),
            Err(CalibrationError::NoCalibrationPresent)
        ));
        assert!(matches!(
            probe.raw_to_voltage(2048.0),
            Err(CalibrationError::NoCalibrationPresent)
        ));
        assert!(matches!(
            probe.voltages(&[2048]).map(Iterator::count),
            Err(CalibrationError::NoCalibrationPresent)
        ));
        assert!(matches!(
            AnalogTrigger::start_capturing_when(1.0)
                .rising_edge()
                .into_trigger(&probe),
            Err(CaptureConfigError::Calibration(
                CalibrationError::NoCalibrationPresent
            ))
        ));
    }

    #[test]
    fn test_calibrated_probe_converts_voltage() {
        let mut probe = FleaProbe::new();
        probe.set_calibration(
            Calibration::new(CalibrationLevels {
                zero: 2048.0,
                span_3v3: 1000.0,
            })
            .unwrap(),
        );
        assert!(matches!(
            probe.voltage_to_raw(3.3),
            Ok(raw) if (raw - 3048.0).abs() < 1e-9
        ));
        assert!(matches!(probe.raw_to_voltage(2048.0), Ok(v) if v.abs() < 1e-12));
    }

    #[test]
    fn calibration_rejects_degenerate_span_and_non_finite_zero() {
        for span_3v3 in [
            0.0,
            -1000.0,
            Calibration::MIN_SPAN_3V3,
            f64::NAN,
            f64::INFINITY,
        ] {
            assert!(
                matches!(
                    Calibration::new(CalibrationLevels {
                        zero: 2048.0,
                        span_3v3
                    }),
                    Err(CalibrationError::DegenerateSpan { .. })
                ),
                "span {span_3v3} accepted"
            );
        }
        assert!(matches!(
            Calibration::new(CalibrationLevels {
                zero: f64::NAN,
                span_3v3: 1000.0
            }),
            Err(CalibrationError::NonFiniteZero { .. })
        ));
    }

    /// A scope whose successive auto-trigger calibration captures reply `captures`.
    fn calibration_scope(captures: &[&'static [u8]]) -> IdleFleaScope {
        use crate::serial_terminal::tests::{FakeDevice, idle_fake_device};

        let trigger = DigitalTrigger::start_capturing_when()
            .is_matching()
            .into_trigger_fields();
        let (_, command) =
            IdleFleaScope::prepare_read_command(Duration::from_millis(20), trigger, None).unwrap();
        let mut device = FakeDevice::new(0, None, 0);
        device.stream_command = Some(command);
        device.stream_bursts = captures.iter().copied().collect();
        IdleFleaScope {
            serial: idle_fake_device(device),
            hostname: "smoke".into(),
        }
    }

    #[test]
    fn calibrate_3v3_rejects_probe_still_on_ground() {
        let ground: &[u8] = b"2048,0\r\n2048,0\r\n2049,0\r\n> ";
        let mut scope = calibration_scope(&[ground, ground]);
        let mut probe = FleaProbe::new();

        probe.calibrate_0(&mut scope).unwrap();
        assert!(matches!(
            probe.calibrate_3v3(&mut scope),
            Err(CalibrationError::DegenerateSpan { .. })
        ));
        assert_eq!(probe.calibration(), None);
        assert!(matches!(
            probe.raw_to_voltage(2048.0),
            Err(CalibrationError::NoCalibrationPresent)
        ));
    }

    #[test]
    fn calibrate_0_drops_stale_3v3_level_that_is_degenerate_against_new_zero() {
        // Restored calibration puts 3.3 V at raw 2100, but the device's real
        // 0 V is 2110 and 3.3 V is 2210.
        let mut scope = calibration_scope(&[b"2110,0\r\n2110,0\r\n> ", b"2210,0\r\n2210,0\r\n> "]);
        let mut probe = FleaProbe::new();
        probe.set_calibration(
            Calibration::new(CalibrationLevels {
                zero: 2000.0,
                span_3v3: 100.0,
            })
            .unwrap(),
        );

        assert!(matches!(probe.calibrate_0(&mut scope), Ok(z) if (z - 2110.0).abs() < 1e-9));
        assert_eq!(probe.calibration(), None);
        assert!(matches!(
            probe.raw_to_voltage(2110.0),
            Err(CalibrationError::NoCalibrationPresent)
        ));

        let calibration = probe.calibrate_3v3(&mut scope).unwrap();
        assert_eq!(
            calibration.levels(),
            CalibrationLevels {
                zero: 2110.0,
                span_3v3: 100.0
            }
        );
    }

    #[test]
    fn calibrate_0_keeps_previous_3v3_level_against_new_zero() {
        // Restored calibration puts 3.3 V at raw 3048; the zero drifted to 2058.
        let mut scope = calibration_scope(&[b"2058,0\r\n2058,0\r\n> "]);
        let mut probe = FleaProbe::new();
        probe.set_calibration(
            Calibration::new(CalibrationLevels {
                zero: 2048.0,
                span_3v3: 1000.0,
            })
            .unwrap(),
        );

        probe.calibrate_0(&mut scope).unwrap();
        assert_eq!(
            probe.calibration().map(|c| c.levels()),
            Some(CalibrationLevels {
                zero: 2058.0,
                span_3v3: 990.0
            })
        );
    }

    #[test]
    fn read_stable_value_accepts_max_spread_and_rejects_more() {
        let mut scope = calibration_scope(&[b"2048,0\r\n2062,0\r\n> ", b"2048,0\r\n2063,0\r\n> "]);
        let probe = FleaProbe::new();

        assert!(matches!(
            probe.read_stable_value_for_calibration(&mut scope),
            Ok(v) if (v - 2055.0).abs() < 1e-9
        ));
        assert!(matches!(
            probe.read_stable_value_for_calibration(&mut scope),
            Err(CalibrationError::UnstableSignal)
        ));
    }

    #[test]
    fn calibrate_0_then_3v3_yields_calibration() {
        let mut scope = calibration_scope(&[b"2048,0\r\n2048,0\r\n> ", b"3048,0\r\n3048,0\r\n> "]);
        let mut probe = FleaProbe::new();

        probe.calibrate_0(&mut scope).unwrap();
        let calibration = probe.calibrate_3v3(&mut scope).unwrap();

        assert_eq!(
            calibration,
            Calibration::new(CalibrationLevels {
                zero: 2048.0,
                span_3v3: 1000.0,
            })
            .unwrap()
        );
        assert_eq!(probe.calibration(), Some(calibration));
        assert_eq!(
            Calibration::new(calibration.levels()).unwrap(),
            calibration,
            "saved levels restore the same calibration"
        );
    }

    #[test]
    fn test_parse_capture() {
        // Firmware prints "%d,%x"; older builds prefixed the bitmap with "0x".
        let capture = reading_of(b"2048,1ff\r\n100,0x3\n\n4095,0\r\n");
        assert_eq!(capture.raw_bnc(), [2048, 100, 4095]);
        assert_eq!(capture.bitmap(), [0x1ff, 0x3, 0]);
        assert_eq!(capture.times().collect::<Vec<_>>(), [0.0, 0.5e-6, 1.0e-6]);
        assert_eq!(capture.bit(1).collect::<Vec<_>>(), [true, true, false]);
        assert_eq!(capture.bit(8).collect::<Vec<_>>(), [true, false, false]);
    }

    #[test]
    fn test_parse_capture_rejects_malformed_line() {
        let err = ScopeReading::from_wire_bytes(1.0, b"1,0\nnot a sample\n").unwrap_err();
        assert!(
            matches!(&err, ParseError::MalformedLine { line: 1, content } if content == "not a sample"),
            "{err:?}"
        );
    }

    #[test]
    fn test_parse_capture_rejects_empty_response() {
        for data in [&b""[..], b"\r\n\r\n"] {
            assert!(matches!(
                ScopeReading::from_wire_bytes(1.0, data),
                Err(ParseError::Empty)
            ));
        }
    }

    #[test]
    fn bit_beyond_bitmap_width_reads_low() {
        let capture = reading_of(b"1,ffff\n");
        assert_eq!(capture.bit(15).collect::<Vec<_>>(), [true]);
        assert_eq!(capture.bit(16).collect::<Vec<_>>(), [false]);
        assert_eq!(capture.bit(255).collect::<Vec<_>>(), [false]);
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "macOS ptys reject the IOSSIOSPEED ioctl serialport uses to set the baud rate on open"
    )]
    fn new_times_out_when_device_stops_answering() {
        use crate::serial_terminal::StatelessFleaTerminal;
        use std::io::{ErrorKind, Write};

        // The master end plays a device that answers the `prompt on` of the
        // terminal init, then stays silent but connected.
        let (mut master, slave) = serialport::TTYPort::pair().unwrap();
        let slave_path = serialport::SerialPort::name(&slave).unwrap();
        drop(slave);
        let stateless = StatelessFleaTerminal::new(&slave_path).unwrap();
        let device = std::thread::spawn(move || {
            let mut received = Vec::new();
            let mut buf = [0u8; 64];
            while !received.ends_with(b"prompt on\n") {
                match master.read(&mut buf) {
                    Ok(n) => received.extend_from_slice(&buf[..n]),
                    Err(e) if e.kind() == ErrorKind::TimedOut => {}
                    Err(e) => panic!("device read failed: {e}"),
                }
            }
            master.write_all(b"> ").unwrap();
            master
        });
        let idle = IdleFleaTerminal::try_from(stateless)
            .map_err(|(_, e)| e)
            .unwrap();
        let _master = device.join().unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(IdleFleaScope::new(idle).err());
        });
        // `echo off` must give up after COMMAND_TIMEOUT; allow generous slack.
        match rx.recv_timeout(Duration::from_secs(15)) {
            Ok(Some(FleaConnectorError::SerialTerminal(FleaTerminalError::Timeout {
                timeout,
            }))) => {
                assert_eq!(timeout, COMMAND_TIMEOUT);
            }
            Ok(other) => panic!("expected Timeout error, got {other:?}"),
            Err(_) => panic!("IdleFleaScope::new() did not return within 15s on a silent device"),
        }
    }

    #[test]
    fn read_stable_value_for_calibration_times_out_when_device_stops_answering() {
        use crate::serial_terminal::tests::{SilentPort, idle_fake_device};

        // A connected scope whose device then goes silent: the auto-trigger
        // capture must give up instead of waiting for a reply forever.
        let mut scope = IdleFleaScope {
            serial: idle_fake_device(SilentPort),
            hostname: "smoke".into(),
        };
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(
                FleaProbe::new()
                    .read_stable_value_for_calibration(&mut scope)
                    .err(),
            );
        });
        // Must give up after COMMAND_TIMEOUT; allow generous slack.
        match rx.recv_timeout(Duration::from_secs(15)) {
            Ok(Some(CalibrationError::SerialTerminal(FleaTerminalError::Timeout { timeout }))) => {
                assert_eq!(timeout, COMMAND_TIMEOUT);
            }
            Ok(other) => panic!("expected Timeout error, got {other:?}"),
            Err(_) => panic!(
                "read_stable_value_for_calibration() did not return within 15s on a silent device"
            ),
        }
    }

    #[test]
    fn test_parse_firmware_version() {
        let parse = IdleFleaScope::parse_firmware_version;
        // Current firmware: `VERSION " (checksum 0x%x)"` (cpustick/basic0.c).
        assert_eq!(parse("3.1.0 (checksum 0x1a2b)\n"), Some((3, 1, 0)));
        // Hand-tracked 2.x releases (fleascope-fw CHANGELOG).
        assert_eq!(parse("2.27g (checksum 0x7c8e)\n"), Some((2, 27, 0)));
        assert_eq!(parse("2.27 (checksum 0x0)\n"), Some((2, 27, 0)));
        assert_eq!(parse("invalid"), None);
        assert_eq!(parse(""), None);
        assert_eq!(parse("3"), None);
        assert_eq!(parse("3.x.0"), None);
    }

    fn connect_with_version(ver: &'static str) -> Result<IdleFleaScope, FleaConnectorError> {
        use crate::serial_terminal::tests::{FakeDevice, idle_fake_device};
        let mut device = FakeDevice::new(0, None, 0);
        device.ver_reply = ver;
        IdleFleaScope::new(idle_fake_device(device))
    }

    #[test]
    fn new_accepts_supported_firmware() {
        let scope = connect_with_version("4.0.0 (checksum 0x1a2b)").expect("4.0.0 accepted");
        assert_eq!(scope.hostname, "smoke");
    }

    #[test]
    fn new_rejects_unsupported_firmware() {
        for (ver, found) in [
            ("2.27g (checksum 0x7c8e)", "2.27.0"),
            ("2.27k (checksum 0x1)", "2.27.0"),
            ("3.1.0 (checksum 0x1)", "3.1.0"),
            ("5.0.0 (checksum 0x1)", "5.0.0"),
        ] {
            match connect_with_version(ver) {
                Err(FleaConnectorError::UnsupportedFirmware { found: f, .. }) => {
                    assert_eq!(f, found, "{ver}");
                }
                Err(e) => panic!("{ver}: unexpected error {e}"),
                Ok(_) => panic!("{ver}: accepted"),
            }
        }
    }

    #[test]
    fn new_reports_unparseable_firmware() {
        assert!(matches!(
            connect_with_version("garbage"),
            Err(FleaConnectorError::FirmwareVersionUnparseable { raw }) if raw == "garbage"
        ));
    }

    #[test]
    fn set_waveform_reports_rejected_frequency() {
        let mut scope = connect_with_version("4.0.0 (checksum 0x1a2b)").expect("4.0.0 accepted");
        for (waveform, hz) in [
            (Waveform::Sine, 0),
            (Waveform::Sine, 2),
            (Waveform::Sine, 40_000),
            (Waveform::Square, 10),
            (Waveform::Square, 4_000_000),
        ] {
            scope
                .set_waveform(waveform, hz)
                .unwrap_or_else(|e| panic!("{waveform:?} {hz}: {e}"));
        }
        for hz in [-1, 10_000_001] {
            assert!(
                matches!(
                    scope.set_waveform(Waveform::Square, hz),
                    Err(WaveformConfigError::FrequencyOutOfRange {
                        waveform: Waveform::Square,
                        hz: h,
                        ..
                    }) if h == hz
                ),
                "{hz}"
            );
        }
    }

    #[test]
    fn set_waveform_rejects_frequency_outside_waveform_range() {
        // fleascope-hal.c wave(): square needs 10..=4_000_000 Hz, sine,
        // triangle and ekg need 2..=40_000 Hz. Anything else passes run2.c's
        // gate, stops the generator and prints nothing.
        let mut scope = connect_with_version("4.0.0 (checksum 0x1a2b)").expect("4.0.0 accepted");
        for (waveform, hz) in [
            (Waveform::Sine, 1),
            (Waveform::Sine, 40_001),
            (Waveform::Sine, 10_000_000),
            (Waveform::Triangle, 50_000),
            (Waveform::Ekg, 1),
            (Waveform::Square, 9),
            (Waveform::Square, 4_000_001),
        ] {
            assert!(
                matches!(
                    scope.set_waveform(waveform, hz),
                    Err(WaveformConfigError::FrequencyOutOfRange { waveform: w, hz: h, .. })
                        if w == waveform && h == hz
                ),
                "{waveform:?} {hz}"
            );
        }
    }

    #[test]
    fn set_hostname_rejects_names_the_device_would_not_report() {
        // fleascope-fw src/app/commands.c: `hostname` with no (or only
        // blank) argument prints the name instead of setting it;
        // src/platform/params.c params_set_name() keeps only 31 bytes; the
        // USB product string (src/platform/usb.c) is one byte per UTF-16
        // unit; and exec_sync() sends a '\n' in the name as a second command.
        let mut scope = connect_with_version("4.0.0 (checksum 0x1a2b)").expect("4.0.0 accepted");
        for name in [
            String::new(),
            "   ".into(),
            "x".repeat(32),
            "lab\nreset".into(),
            "lab\r".into(),
            "Flöh".into(),
            " lab".into(),
            "lab ".into(),
        ] {
            assert!(
                matches!(
                    scope.set_hostname(&name),
                    Err(HostnameConfigError::InvalidHostname(n)) if *n == *name
                ),
                "{name:?}"
            );
            assert_eq!(scope.hostname, "smoke", "{name:?}");
        }
        let longest = "x".repeat(31);
        scope.set_hostname(&longest).expect("31 bytes accepted");
        assert_eq!(scope.hostname, longest);
        scope
            .set_hostname("lab scope_1")
            .expect("printable ASCII accepted");
    }

    #[test]
    fn teardown_restores_interactive_terminal() {
        let scope = connect_with_version("4.0.0 (checksum 0x1a2b)").expect("4.0.0 accepted");
        scope
            .teardown()
            .expect("device acknowledges echo on / prompt on");
    }

    #[test]
    fn teardown_reports_failure_to_restore() {
        use crate::serial_terminal::tests::{FakeDevice, idle_fake_device};
        // Every write to the device fails, so `echo on` never reaches it.
        let scope = IdleFleaScope {
            serial: idle_fake_device(FakeDevice::new(0, Some(0), usize::MAX)),
            hostname: "smoke".to_string(),
        };
        assert!(matches!(
            scope.teardown(),
            Err(FleaTerminalError::Io(e)) if e.kind() == std::io::ErrorKind::TimedOut
        ));
    }

    #[test]
    fn firmware_version_must_be_major_4() {
        let ok = |v| IdleFleaScope::check_firmware_version(v).is_ok();
        assert!(ok((4, 0, 0)));
        assert!(ok((4, 7, 2)));
        assert!(ok((4, 99, 99)));
        assert!(!ok((3, 99, 99)));
        assert!(!ok((5, 0, 0)));
        assert!(matches!(
            IdleFleaScope::check_firmware_version((3, 1, 0)),
            Err(FleaConnectorError::UnsupportedFirmware { found, supported })
                if found == "3.1.0" && supported == ">=4.0.0, <5.0.0"
        ));
    }
}
