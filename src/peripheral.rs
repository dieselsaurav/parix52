#![no_main]
#![no_std]

use rmk::macros::rmk_peripheral;

mod bitmaps;
mod layer_names;
// The Parix logo screen of the old right half; this half shows the status
// screen instead.
#[allow(dead_code)]
mod parix;
mod rgb;
mod rgb_map;
mod status;
mod status_view;

// The LEFT half: its keys and the screen. What the screen shows of the
// central (the right half) comes over the link between them.
#[rmk_peripheral(id = 0)]
mod keyboard_peripheral {
    use crate::rgb::RgbProcessor;
    use crate::rgb_map::Side;

    /// SK6812MINI-E chain on the left half (26 LEDs, data on P0.08).
    #[register_processor]
    fn rgb_underglow() -> RgbProcessor {
        let mut rgb = RgbProcessor::new(p.PWM0, p.P0_08, p.P0_13, Side::Left);
        rgb.show().await; // paint the BASE colors at boot
        rgb
    }
}
