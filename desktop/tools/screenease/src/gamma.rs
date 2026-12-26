//! Gamma ramp math shared by Windows (`SetDeviceGammaRamp`) and macOS
//! (`CGSetDisplayTransferByTable`) drivers. Mirrors `ScreenEaseGammaRampMath.cs`.

use crate::shared::{MAX_BRIGHTNESS, MAX_KELVIN, MIN_BRIGHTNESS, MIN_KELVIN};

pub const RAMP_LENGTH: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GammaRamp {
    pub red: [u16; RAMP_LENGTH],
    pub green: [u16; RAMP_LENGTH],
    pub blue: [u16; RAMP_LENGTH],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RgbChannels {
    pub red: i32,
    pub green: i32,
    pub blue: i32,
}

/// Derives the 256-entry 16-bit gamma ramp for the requested color temperature and brightness.
/// `terminal_offset` (clamped `0..=2`) subtly varies the last entry so drivers that skip
/// identical ramps accept repeated updates.
pub fn build_gamma_ramp(kelvin: i32, brightness_percent: i32, terminal_offset: i32) -> GammaRamp {
    let color = to_rgb_channels(kelvin);
    let brightness = brightness_percent.clamp(MIN_BRIGHTNESS, MAX_BRIGHTNESS);
    build_ramp(
        scale_step(color.red, brightness),
        scale_step(color.green, brightness),
        scale_step(color.blue, brightness),
        terminal_offset,
    )
}

/// Linear identity gamma ramp (`0, 257, 514, ..., 65535`).
pub fn build_identity_ramp() -> GammaRamp {
    build_ramp(257, 257, 257, 0)
}

/// Converts color temperature (K) to 0..=255 RGB multipliers using the exact Tanner Helland
/// curve from `ScreenEaseGammaRampMath.ToRgbChannels`.
pub fn to_rgb_channels(kelvin: i32) -> RgbChannels {
    let temperature = f64::from(kelvin.clamp(MIN_KELVIN, MAX_KELVIN)) / 100.0;
    let red = if temperature <= 66.0 {
        255.0
    } else {
        329.698_727_466 * (temperature - 60.0).powf(-0.133_204_759_2)
    };
    let green = if temperature <= 66.0 {
        99.470_802_586_1 * temperature.ln() - 161.119_568_166_1
    } else {
        288.122_169_528_3 * (temperature - 60.0).powf(-0.075_514_849_2)
    };
    let blue = if temperature >= 66.0 {
        255.0
    } else if temperature <= 19.0 {
        0.0
    } else {
        138.517_731_223_1 * (temperature - 10.0).ln() - 305.044_792_730_7
    };
    RgbChannels {
        red: to_channel(red),
        green: to_channel(green),
        blue: to_channel(blue),
    }
}

/// Normalizes a 16-bit channel ramp to CoreGraphics `0.0..=1.0` transfer table entries.
pub fn to_transfer_table(channel: &[u16; RAMP_LENGTH], table_size: usize) -> Vec<f32> {
    if table_size == 0 {
        return Vec::new();
    }
    let last_table_index = table_size.saturating_sub(1).max(1) as u64;
    let max_source = (RAMP_LENGTH - 1) as u64;
    let mut table = Vec::with_capacity(table_size);
    for index in 0..table_size {
        let source = if table_size == RAMP_LENGTH {
            index
        } else {
            ((index as u64 * max_source) / last_table_index) as usize
        };
        table.push(f32::from(channel[source]) / f32::from(u16::MAX));
    }
    table
}

fn build_ramp(red_step: i32, green_step: i32, blue_step: i32, terminal_offset: i32) -> GammaRamp {
    GammaRamp {
        red: build_channel_ramp(red_step, terminal_offset),
        green: build_channel_ramp(green_step, terminal_offset),
        blue: build_channel_ramp(blue_step, terminal_offset),
    }
}

fn build_channel_ramp(step: i32, terminal_offset: i32) -> [u16; RAMP_LENGTH] {
    let mut values = [0_u16; RAMP_LENGTH];
    let mut accumulated: i64 = 0;
    for slot in &mut values {
        *slot = accumulated.clamp(i64::from(u16::MIN), i64::from(u16::MAX)) as u16;
        accumulated += i64::from(step);
    }
    let offset = i64::from(terminal_offset.clamp(0, 2));
    let last = i64::from(values[RAMP_LENGTH - 1]) + offset;
    values[RAMP_LENGTH - 1] = last.clamp(i64::from(u16::MIN), i64::from(u16::MAX)) as u16;
    values
}

fn scale_step(channel: i32, brightness_percent: i32) -> i32 {
    let factor = f64::from(brightness_percent.clamp(MIN_BRIGHTNESS, MAX_BRIGHTNESS)) / 100.0;
    (f64::from(channel) * factor + 0.5).floor() as i32
}

fn to_channel(value: f64) -> i32 {
    (value.clamp(0.0, 255.0) + 0.5).floor() as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gamma_ramp_terminal_offset_and_saturation_match_legacy() {
        let full = build_gamma_ramp(6500, 100, 0);
        let full_offset_2 = build_gamma_ramp(6500, 100, 2);
        let half = build_gamma_ramp(6500, 50, 0);
        let warm = build_gamma_ramp(3700, 100, 0);
        let identity = build_identity_ramp();
        let boosted = build_gamma_ramp(6500, 150, 2);

        // Matches ScreenEaseGammaRampMath.cs and RuntimeAcceptanceTests.ScreenEaseParity.Tests.cs:
        // 6500 K at 100% yields step 255, so index 255 is 255 * 255 = 65_025 (+ offset 0..=2).
        assert_eq!(full.red[RAMP_LENGTH - 1], 255 * 255);
        assert_eq!(full_offset_2.red[0], 0);
        assert_eq!(full_offset_2.red[RAMP_LENGTH - 1], 255 * 255 + 2);
        assert_eq!(build_gamma_ramp(6500, 100, -5), full);
        assert_eq!(build_gamma_ramp(6500, 100, 5), full_offset_2);

        assert_eq!(half.red[RAMP_LENGTH - 1], 128 * 255);
        assert!(warm.blue[RAMP_LENGTH - 1] < full.blue[RAMP_LENGTH - 1]);
        assert_eq!(identity.red[0], 0);
        assert_eq!(identity.red[128], 257 * 128);
        assert_eq!(identity.red[RAMP_LENGTH - 1], u16::MAX);

        // Clamping to u16::MAX happens when the accumulated ramp plus offset exceeds 65_535.
        assert_eq!(boosted.red[RAMP_LENGTH - 1], u16::MAX);
        assert_eq!(build_channel_ramp(257, 2)[RAMP_LENGTH - 1], u16::MAX);
    }
}
