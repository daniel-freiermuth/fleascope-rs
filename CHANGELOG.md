# Changelog

All notable changes to fleascope-rs are documented here. Each release states
the FleaScope firmware versions it supports.

## [Unreleased]

Supports firmware `>= 4.0.0, < 5.0.0`.

### Breaking
- **Firmware 4.0 required.** Connecting refuses 3.x with
  `FleaConnectorError::UnsupportedFirmware`. Flashing with
  `IdleFleaTerminal::flash_upgrade` still works on any firmware, so 3.x
  devices can be upgraded.
- **Calibration is kept by the host.** Firmware 4.0 no longer stores probe
  calibration. `FleaProbe::read_calibration_from_flash` and
  `write_calibration_to_flash` are removed, and `IdleFleaScope::connect` no
  longer takes `read_calibrations`: probes start uncalibrated; restore a saved
  calibration with `FleaProbe::set_calibration` or measure one with
  `calibrate_0`/`calibrate_3v3`.
- **Probe calibration is validated.** `FleaProbe::set_calibration` takes a
  `Calibration` validated from named fields with
  `Calibration::new(CalibrationLevels { zero, span_3v3 })` instead of two
  positional `f64`s that could be swapped, and `calibrate_3v3` and
  `calibration()` return it (`Calibration::levels()` gives the fields back to
  save). A non-finite zero
  (`CalibrationError::NonFiniteZero`) or a 0 V → 3.3 V span that is not finite
  and above `Calibration::MIN_SPAN_3V3` ADC counts
  (`CalibrationError::DegenerateSpan`) is refused instead of making
  `voltages`/`raw_to_voltage` return ±inf, NaN or inverted volts, e.g. when
  `calibrate_3v3` runs with the probe still on ground.
- `IdleFleaScope::connect` returns `Result<IdleFleaScope, FleaConnectorError>`
  instead of a `(scope, probe, probe)` tuple: the two probes were always
  identical uncalibrated `FleaProbe::new()` values. Create the probes you need
  with `FleaProbe::new()`.
- `ProbeType` and `ProbeType::to_multiplier` are removed, and `FleaProbe::new`
  takes no argument (`FleaProbe` also implements `Default`). The multiplier
  only chose the flash calibration variables removed above; conversion uses
  the probe's own calibration, which already includes the x10 attenuation.
- `ConnectionLostError` (returned by `BusyFleaTerminal::try_get_result` and
  `ReadingFleaScope::try_get_result`) is now a `std::error::Error` with a
  `cause: FleaTerminalError` field holding the read error that ended the
  connection, instead of a unit struct. Match it as `ConnectionLostError { .. }`.
  The library no longer logs a warning for non-unplug read errors; inspect
  `cause` instead.
- `CaptureConfigError::DigitalStreamUnsupported` is removed: every supported
  firmware has digital stream.
- `IdleFleaScope::teardown` returns `Result<(), FleaTerminalError>` instead of
  `()`: a device that does not acknowledge `echo on` / `prompt on` within 5 s
  is reported instead of silently ignored.
- `IdleFleaScope::set_waveform` returns `Result<(), WaveformConfigError>`
  instead of `Result<(), FleaTerminalError>`. A frequency outside the
  waveform's range is `WaveformConfigError::FrequencyOutOfRange` (see Fixed);
  terminal failures, including `FleaTerminalError::UnexpectedResponse` when the
  firmware replies, now arrive wrapped in `WaveformConfigError::SerialTerminal`.
  Callers that propagated the error with `?` into `FleaTerminalError`,
  `FleaConnectorError` or `CaptureConfigError` must convert or handle it.
- `IdleFleaScope::set_hostname` returns `Result<(), HostnameConfigError>`
  instead of `Result<(), FleaTerminalError>`. A name the device could not
  report is `HostnameConfigError::InvalidHostname` (see Fixed); terminal
  failures now arrive wrapped in `HostnameConfigError::SerialTerminal`.
  Callers that propagated the error with `?` into `FleaTerminalError`,
  `FleaConnectorError` or `CaptureConfigError` must convert or handle it.
- `FleaConnector::connect` and `IdleFleaScope::connect` take a
  `DeviceSelector` (`Default`, `ByName`, `ByPort`, `ByNameOnPort`) instead of
  two `Option<&str>` arguments for device name and port, which could be
  swapped without a compile error. `connect(None, Some(port))` becomes
  `connect(DeviceSelector::ByPort(port))`.
- `AnalogTrigger::new` returns `Result<AnalogTrigger, CaptureConfigError>` and
  rejects raw levels outside `0..=1023` with `VoltageOutOfRange`. A negative
  level was sent as e.g. `-5 0`, which the firmware armed as a falling-edge
  trigger at +5. The `level` field is now private; read it with
  `AnalogTrigger::level()`.
- `IdleFleaScope::stream` takes a `StreamConfig` that sets the sample rate.
  `scope.stream()` becomes `scope.stream(StreamConfig::default())` for the
  previous ~51.4 ksps, or `StreamConfig::from_sample_rate(hz)?` for another
  rate (about 1.83 kHz to 60 MHz, rounded to whole 120 MHz bus-clock ticks;
  `sample_rate()` gives the rate used). Rates out of range are rejected with
  `CaptureConfigError::InvalidStreamSampleRate`. Above about 764 ksps USB
  cannot carry the stream and the firmware silently drops samples.
- `CaptureConfigError::DelayTooLarge` is `DelayTooLarge { max: Duration }`
  and names the longest delay accepted for the requested time frame. Time
  frames under 2 ms sample above 1 MSPS and allow at most 1 000 000 delay
  samples, so their maximum is below 1 second (500 ms at 1 ms, 55 ms at
  112 µs); the error said "max 1 second" for them.
- `IdleFleaScope::digital_stream` and `compute_n_samples_per_packet` take the
  sample period as a `Duration` instead of a `u32` of microseconds, so it can
  no longer be swapped with the `u32` sample count without a compile error.
  `digital_stream(mask, us, n)` becomes
  `digital_stream(mask, Duration::from_micros(us), n)`. A period that is not
  a whole number of microseconds is rejected with
  `CaptureConfigError::InvalidSamplePeriod`, whose `requested` and `max` are
  now `Duration`s.
- `DigitalStreamingScope`'s `channel_mask` and `n_samples_per_packet` fields
  are now private; read them with `channel_mask()` and
  `n_samples_per_packet()`. Writing them never reached the device, so
  `read_packet` returned made-up all-zero samples or bits on the wrong
  channels as `Ok`. To change them, `stop()` the stream and start a new one.

### Changed
- `stream` asks the firmware for 12-bit samples packed two per three bytes
  (`stream <ticks> 4 12`) instead of 3.x's 16-bit words, so the stream needs
  25% fewer bytes. Firmware 4.0's plain `stream` would send single unaveraged
  readings; the averaging argument keeps 3.x's, and `StreamingScope::read`
  still returns the rounded mean of 4 readings as 12-bit ADC counts.
- `digital_stream` periods above ~8.7 ms are no longer clamped by the
  firmware: `compute_n_samples_per_packet` uses the real rate, and periods
  above 139 808 µs are rejected with `CaptureConfigError::InvalidSamplePeriod`.
- A failed `reset` write during a connect retry is logged at warn level
  instead of being discarded.
- `CaptureConfigError::TimeFrameTooSmall` now names the real minimum time
  frame, 112 µs. It said 111 µs, but a 111 µs read was always rejected.
- Building on Linux no longer needs `libudev-dev` or `pkg-config`: device
  discovery reads `/sys/class/tty` instead of linking the system libudev.
  Devices are found by the same USB vendor/product IDs.
- On Linux, `FleaDevice::name` is now the USB product string (the device
  hostname) exactly as the device sends it, trimmed. libudev turned every `_`
  into a space, so a FleaScope named `lab_scope_1` was reported as
  `lab scope 1`. It is now reported as `lab_scope_1`. A
  `DeviceSelector::ByName`/`ByNameOnPort` name saved from the old report
  must be updated.
- On Linux without sysfs at `/sys/class/tty` (some chroots and sandboxes),
  device discovery finds no devices, as it did with libudev.
- The minimum supported Rust version is lowered from 1.95 to 1.88. 1.95 was
  only required by a dependency that has since been removed; 1.88 is the
  oldest rustc that builds the crate, and CI now builds and tests on it.

### Fixed
- Connecting, `cancel()` and the resync after a failed command no longer hang
  on a device that keeps sending: draining the port gives up after 1 s with
  `FleaTerminalError::Timeout`.
- Connecting to a device still streaming from an earlier session (a
  `StreamingScope` or `DigitalStreamingScope` dropped without `stop()`, or a
  killed process) no longer fails with `FleaTerminalError::Timeout`: opening
  the port sends CTRL-C before draining it, which stops the stream.
- `IdleFleaTerminal::flash_upgrade` reports a record the device rejects
  (bad checksum, record, count or type) as `FlashUpgradeError::UpgradeFailed`
  with the device's output instead of `Terminal(Io(TimedOut))`: the device
  stops reading records after rejecting one, so the next write stalled and its
  timeout was returned. Blank lines after the end-of-file record no longer
  turn a flash that is proceeding into a write timeout either.
- `IdleFleaTerminal::flash_upgrade` refuses an image with records after its
  end-of-file record with the new `FlashUpgradeError::RecordsAfterEof` before
  sending anything. The device commits at the first end-of-file record and
  ignores the rest, so such an image was flashed truncated (after `upgrade`
  had erased the parameter pages) and only then reported as `UpgradeFailed`.
- `IdleFleaTerminal::flash_upgrade` refuses an image without an end-of-file
  record with the new `FlashUpgradeError::MissingEof` before sending anything.
  The device only commits at that record, so it erased the parameter pages,
  took every record, and kept waiting for more until the flash timed out with
  `Terminal(Timeout)` after 120 s.
- `IdleFleaScope::set_waveform` rejects a frequency outside the waveform's
  range (square `10..=4_000_000` Hz, sine/triangle/ekg `2..=40_000` Hz) with
  the new `WaveformConfigError::FrequencyOutOfRange` before sending it. The
  firmware stopped the generator for such a frequency and printed nothing, so
  `Ok(())` was returned for a dead output. `0` still stops the generator.
- `IdleFleaScope::set_hostname` rejects a name that is empty, longer than 31
  bytes, not printable ASCII, or starts or ends with a space with the new
  `HostnameConfigError::InvalidHostname` before sending it. The firmware kept
  only the first 31 bytes (so `DeviceSelector::ByName` with the full name no
  longer found the device), ignored an empty name, and ran the text after a
  line break as a second command, all while `Ok(())` was returned.
- `FleaConnector::connect(DeviceSelector::Default)` (and so
  `IdleFleaScope::connect(DeviceSelector::Default)`, formerly
  `connect(None, None)`) connects to any FleaScope. It only
  accepted the USB product name `FleaScope`, while firmware 4 reports its
  hostname, `Flea-Scope` by default and after every `upgrade`, so it failed
  with `DeviceNotFound`.
- After `flash_upgrade` fails while the device is still reading HEX records
  (a write error mid-stream, or a file without its end-of-file record), the
  next command gets the device out of upgrade mode instead of timing out
  forever: the resync now sends `prompt on` after CTRL-C instead of an empty
  line, which the upgrade loop ignored.
- `StreamingScope::read` no longer drops the bytes a read received before it
  failed, e.g. with `TimedOut` when the stream paused longer than the port's
  70 ms read timeout. Those bytes were lost, and after an odd number of them
  every later sample was decoded from the halves of two neighbouring samples.
  The next `read` now continues with them.
- `DigitalStreamingScope::read_packet` waits as long as the firmware takes to
  fill a packet. With a sample period above the port's 70 ms read timeout
  (the periods up to 139 808 µs that firmware 4 allows, where
  `compute_n_samples_per_packet` gives one sample per packet), it failed with
  `TimedOut` on a healthy stream whenever it was called before the next
  packet arrived. It now fails only when the stream stays silent for 70 ms
  after the packet is due.
- `DigitalStreamingScope::read_packet` no longer drops the bytes a read
  received before it failed, e.g. with `TimedOut` when the stream stayed
  silent for 70 ms after the packet was due. Packets carry no header, so
  those bytes were lost and every later packet was decoded from the tail of
  one packet and the head of the next. The next `read_packet` now continues
  the packet with them.
- `FleaProbe::calibrate_0` and `calibrate_3v3` (and
  `read_stable_value_for_calibration`) no longer hang on a device that stops
  answering: their auto-trigger capture gives up after 5 s with
  `CalibrationError::SerialTerminal(FleaTerminalError::Timeout)`. Captures
  started with `read_sync` still wait for their trigger without a limit.
- `DeviceSelector::ByPort` and `ByNameOnPort` accept a symlink to the
  FleaScope's port, such as `/dev/serial/by-id/...` or a custom udev alias.
  They failed with `FleaConnectorError::InvalidPort`, because only the device
  node itself (e.g. `/dev/ttyACM0`) was compared.

## [1.1.0] — 2026-11-23

Supports firmware `>= 3.0.0, < 4.0.0`; digital stream needs `>= 3.1.0`.

### Added
- **Digital stream:** `IdleFleaScope::digital_stream(mask, us_per_sample,
  n_samples_per_packet)` streams the selected digital inputs as packets,
  decoded by `DigitalStreamingScope::read_packet` into one bitmap per sample;
  `IdleFleaScope::compute_n_samples_per_packet` picks a packet size for a
  ~50 ms latency. Parameters outside the firmware's limits are rejected before
  anything is sent (`CaptureConfigError::InvalidChannelMask`,
  `InvalidSamplesPerPacket`), and on firmware older than 3.1.0 with
  `CaptureConfigError::DigitalStreamUnsupported`.

## [1.0.0] — 2026-11-23

Supports firmware `>= 3.0.0, < 4.0.0`.

### Breaking
- **polars removed.** A capture is parsed when the read completes into a
  `ScopeReading` with `raw_bnc()`, `bitmap()`, `len()`, `time(i)`, `times()`
  and `bit(channel)`. `parse_csv`, `extract_bits`, the `*_COLUMN_NAME`
  constants and `apply_calibration` are gone; `FleaProbe::voltages(&[u16])`
  converts ADC counts (captures or stream batches) to volts and
  `raw_to_voltage` takes and returns `f64`. Malformed or empty captures are a
  `ParseError` instead of silently becoming `false` bits.
- **Polling a read:** `ReadingFleaScope::try_get_result()` returns
  `Result<ReadStatus, ConnectionLostError>` with `ReadStatus::Pending(_)` or
  `ReadStatus::Done(IdleFleaScope, Result<ScopeReading, ParseError>)`; the idle
  scope comes back even for a malformed capture.
- **Errors instead of panics.** Terminal commands
  (`IdleFleaTerminal::exec_sync`/`exec_async`, `cancel`), connecting, serial
  reads, probe conversions and malformed device replies return errors.
  `IdleFleaScope::new` returns `FleaConnectorError`.
- **Firmware check on connect.** `IdleFleaScope::new`/`connect` read `ver` and
  refuse firmware outside `>= 3.0.0, < 4.0.0` with
  `FleaConnectorError::UnsupportedFirmware`, or
  `FirmwareVersionUnparseable`. The 2.27x releases are reported as
  unsupported.
- `BitTriggerBuilder::set_bit` is fallible.
- The error enums (`FleaConnectorError`, `CaptureConfigError`,
  `CalibrationError`, `ParseError`, `FlashUpgradeError`, `FleaTerminalError`)
  are `#[non_exhaustive]`: matches need a wildcard arm, and later minor
  releases may add variants.
- Removed: the unused `Trigger` enum, the `TriggerConfig` trait (its
  `into_trigger_fields` is an inherent method now),
  `FleaConnectorError::DeviceValidationFailed`, the `read_calibrations` flag
  of `FleaConnector::connect` and the `puffin` feature (profiling uses the
  `profiling` crate).
- Rust 2024 edition; minimum Rust 1.95.

### Added
- **Firmware upgrade:** `IdleFleaTerminal::flash_upgrade` streams an Intel HEX
  file with progress callbacks (`FlashProgress`, `FlashUpgradeError`). It works
  on any firmware version, including ones this crate no longer supports.

### Fixed
- Commands other than captures time out after 5 s instead of hanging on a
  silent device; the port-less `connect` gives up after 3 handshake attempts.
- After a failed or timed-out command, the terminal resyncs before the next
  one instead of reading the previous reply or appending to a half-written
  line.
- `cancel()`: correct prompt detection across reads, a reachable 5 s timeout,
  and broken-pipe handling.
- Serial reads interrupted by a signal are retried instead of dropping the
  connection.
- Capture bitmaps are parsed as hex even when they contain only digits.
- Calibration integers from flash are converted without overflow.
- Response bytes are trimmed of the command echo and line endings.
