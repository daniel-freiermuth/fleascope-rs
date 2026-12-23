use crate::{FleaProbe, flea_scope::CaptureConfigError};

pub struct StringifiedTriggerConfig {
    trigger_fields: String,
}

impl StringifiedTriggerConfig {
    pub fn into_string(self) -> String {
        self.trigger_fields
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitState {
    High,
    Low,
    DontCare,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DigitalTriggerBehavior {
    Auto,
    While,
    Start,
    Stop,
}

impl DigitalTriggerBehavior {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "~",
            Self::While => "",
            Self::Start => "+",
            Self::Stop => "-",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnalogTriggerBehavior {
    Auto,
    Level,
    Rising,
    Falling,
}

impl AnalogTriggerBehavior {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "~",
            Self::Level => "",
            Self::Rising => "+",
            Self::Falling => "-",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("Bit index {bit} out of range, must be between 0 and 8")]
pub struct BitIndexOutOfRange {
    pub bit: usize,
}

/// Generates fixed-index builder setters (`bit0`..`bit8`) on `BitTriggerBuilder`.
macro_rules! bit_setters {
    ($($name:ident => $idx:literal),* $(,)?) => {
        $(
            pub fn $name(mut self, state: BitState) -> Self {
                self.bit_states[$idx] = state;
                self
            }
        )*
    };
}

#[derive(Debug)]
#[must_use]
pub struct BitTriggerBuilder {
    bit_states: [BitState; 9],
}

impl BitTriggerBuilder {
    pub fn new() -> Self {
        Self {
            bit_states: [BitState::DontCare; 9],
        }
    }

    pub fn set_bit(mut self, bit: usize, state: BitState) -> Result<Self, BitIndexOutOfRange> {
        let slot = self
            .bit_states
            .get_mut(bit)
            .ok_or(BitIndexOutOfRange { bit })?;
        *slot = state;
        Ok(self)
    }

    bit_setters!(
        bit0 => 0,
        bit1 => 1,
        bit2 => 2,
        bit3 => 3,
        bit4 => 4,
        bit5 => 5,
        bit6 => 6,
        bit7 => 7,
        bit8 => 8,
    );

    pub fn is_matching(self) -> DigitalTrigger {
        DigitalTrigger::new(self.bit_states, DigitalTriggerBehavior::While)
    }

    pub fn starts_matching(self) -> DigitalTrigger {
        DigitalTrigger::new(self.bit_states, DigitalTriggerBehavior::Start)
    }

    pub fn stops_matching(self) -> DigitalTrigger {
        DigitalTrigger::new(self.bit_states, DigitalTriggerBehavior::Stop)
    }

    /// Same as `is_matching`, but will also trigger when the bits did not match within 100ms.
    pub fn auto(self) -> DigitalTrigger {
        DigitalTrigger::new(self.bit_states, DigitalTriggerBehavior::Auto)
    }
}

impl Default for BitTriggerBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct DigitalTrigger {
    pub bit_states: [BitState; 9],
    pub behavior: DigitalTriggerBehavior,
}

impl DigitalTrigger {
    pub fn new(bit_states: [BitState; 9], behavior: DigitalTriggerBehavior) -> Self {
        Self {
            bit_states,
            behavior,
        }
    }

    pub fn start_capturing_when() -> BitTriggerBuilder {
        BitTriggerBuilder::new()
    }

    pub fn into_trigger_fields(self) -> StringifiedTriggerConfig {
        let mut relevant_bits = 0u32;
        for (i, state) in self.bit_states.iter().enumerate() {
            if *state != BitState::DontCare {
                relevant_bits |= 1 << i;
            }
        }

        let mut active_bits = 0u32;
        for (i, state) in self.bit_states.iter().enumerate() {
            if *state == BitState::High {
                active_bits |= 1 << i;
            }
        }

        let trigger_behavior_flag = self.behavior.as_str();
        StringifiedTriggerConfig {
            trigger_fields: format!(
                "{trigger_behavior_flag}0x{active_bits:02x} 0x{relevant_bits:02x}"
            ),
        }
    }
}

#[derive(Debug, Clone)]
#[must_use]
pub struct AnalogTriggerBuilder {
    pub volts: f64,
    pub behavior: AnalogTriggerBehavior,
}

impl AnalogTriggerBuilder {
    pub fn rising_edge(mut self) -> Self {
        self.behavior = AnalogTriggerBehavior::Rising;
        self
    }

    pub fn falling_edge(mut self) -> Self {
        self.behavior = AnalogTriggerBehavior::Falling;
        self
    }

    pub fn level(mut self) -> Self {
        self.behavior = AnalogTriggerBehavior::Level;
        self
    }

    /// Same as level, but will also trigger when the voltage did not match within 100ms.
    pub fn auto(mut self) -> Self {
        self.behavior = AnalogTriggerBehavior::Auto;
        self
    }

    pub fn into_trigger(self, flea_probe: &FleaProbe) -> Result<AnalogTrigger, CaptureConfigError> {
        let raw_level = (flea_probe.voltage_to_raw(self.volts)? / 4.0 + 0.5).trunc();

        // Range-check the float before casting: `as i16` maps NaN to 0, which would pass.
        if !(0.0..=1023.0).contains(&raw_level) {
            return Err(CaptureConfigError::VoltageOutOfRange);
        }
        AnalogTrigger::new(raw_level as i16, self.behavior)
    }
}

#[derive(Debug, Clone)]
pub struct AnalogTrigger {
    level: i16,
    pub behavior: AnalogTriggerBehavior,
}

impl AnalogTrigger {
    /// Raw trigger level in 10-bit ADC counts. The firmware only accepts `0..=1023`.
    pub const MAX_RAW_LEVEL: i16 = 1023;

    /// Creates a trigger at a raw 10-bit ADC level.
    ///
    /// Returns `CaptureConfigError::VoltageOutOfRange` unless `raw_value` is in
    /// `0..=MAX_RAW_LEVEL`: the firmware would read a leading `-` as the falling-edge flag.
    pub fn new(
        raw_value: i16,
        behavior: AnalogTriggerBehavior,
    ) -> Result<Self, CaptureConfigError> {
        if !(0..=Self::MAX_RAW_LEVEL).contains(&raw_value) {
            return Err(CaptureConfigError::VoltageOutOfRange);
        }
        Ok(Self {
            level: raw_value,
            behavior,
        })
    }

    /// Raw trigger level in 10-bit ADC counts, always within `0..=MAX_RAW_LEVEL`.
    pub fn level(&self) -> i16 {
        self.level
    }

    pub fn start_capturing_when(volts: f64) -> AnalogTriggerBuilder {
        AnalogTriggerBuilder {
            volts,
            behavior: AnalogTriggerBehavior::Auto,
        }
    }

    pub fn into_trigger_fields(self) -> StringifiedTriggerConfig {
        let trigger_behavior_flag = self.behavior.as_str();

        StringifiedTriggerConfig {
            trigger_fields: format!("{}{} 0", trigger_behavior_flag, self.level),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Calibration, CalibrationLevels};

    #[test]
    fn set_bit_accepts_last_bit_and_rejects_out_of_range() {
        let trigger = BitTriggerBuilder::new()
            .set_bit(8, BitState::High)
            .unwrap()
            .is_matching();
        assert_eq!(trigger.bit_states[8], BitState::High);

        let err = BitTriggerBuilder::new()
            .set_bit(9, BitState::High)
            .unwrap_err();
        assert_eq!(err, BitIndexOutOfRange { bit: 9 });
    }

    #[test]
    fn into_trigger_rejects_levels_below_zero_raw() {
        let mut probe = FleaProbe::new();
        probe.set_calibration(
            Calibration::new(CalibrationLevels {
                zero: 2048.0,
                span_3v3: 1000.0,
            })
            .unwrap(),
        );

        let err = AnalogTrigger::start_capturing_when(-10.0)
            .level()
            .into_trigger(&probe)
            .unwrap_err();
        assert!(matches!(err, CaptureConfigError::VoltageOutOfRange));

        let trigger = AnalogTrigger::start_capturing_when(0.0)
            .level()
            .into_trigger(&probe)
            .unwrap();
        assert_eq!(trigger.into_trigger_fields().trigger_fields, "512 0");
    }

    #[test]
    fn analog_trigger_rejects_nan_voltage() {
        let mut probe = FleaProbe::new();
        probe.set_calibration(
            Calibration::new(CalibrationLevels {
                zero: 2048.0,
                span_3v3: 1000.0,
            })
            .unwrap(),
        );

        let result = AnalogTrigger::start_capturing_when(f64::NAN)
            .level()
            .into_trigger(&probe);
        assert!(matches!(result, Err(CaptureConfigError::VoltageOutOfRange)));
    }

    #[test]
    fn new_rejects_raw_levels_outside_firmware_range() {
        // A negative level would be sent as "-5 0": the firmware reads the '-' as the
        // falling-edge flag and arms at +5.
        for raw in [-5, -1, 1024, i16::MAX, i16::MIN] {
            assert!(
                matches!(
                    AnalogTrigger::new(raw, AnalogTriggerBehavior::Level),
                    Err(CaptureConfigError::VoltageOutOfRange)
                ),
                "raw level {raw} accepted"
            );
        }

        for (raw, expected) in [(0, "+0 0"), (1023, "+1023 0")] {
            let trigger = AnalogTrigger::new(raw, AnalogTriggerBehavior::Rising).unwrap();
            assert_eq!(trigger.level(), raw);
            assert_eq!(trigger.into_trigger_fields().into_string(), expected);
        }
    }
}
