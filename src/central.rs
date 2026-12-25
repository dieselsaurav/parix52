#![no_main]
#![no_std]

use rmk::macros::rmk_central;

mod rgb;
mod rgb_map;

// The RIGHT half: it talks to the host and reads the trackpad. The screen is
// on the left half, the peripheral (see src/peripheral.rs).
#[rmk_central]
mod keyboard_central {
    use crate::rgb::RgbProcessor;
    use crate::rgb_map::Side;

    /// SK6812MINI-E chain on the right half (26 LEDs, data on P0.08).
    #[register_processor]
    fn rgb_underglow() -> RgbProcessor {
        let mut rgb = RgbProcessor::new(p.PWM0, p.P0_08, p.P0_13, Side::Right);
        rgb.show().await; // paint the BASE colors at boot
        rgb
    }
}
