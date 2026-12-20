//! RGB keyboard control for System76 laptops. See README.md for how to use it.
//!
//! This library contains the code of two programs:
//!
//! - `kbd-rgb-daemon` runs in the background as root and controls the keyboard's lights. Its code
//!   is in [`daemon`].
//! - `kbdrgb` is the command that sets colors and effects. Its code is in [`cli`].

mod action;
pub mod cli;
mod color;
pub mod daemon;
mod ease;
mod leds;
mod request;
mod seconds;
mod setting;
#[cfg(test)]
mod testing;
mod text;
mod zone;
