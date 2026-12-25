//! The color files of System76's `system76` driver, which set the keyboard's colors.

use std::path::{Path, PathBuf};
use std::{fs, io};

use crate::color::Color;
use crate::zone::Zone;

pub(crate) const DEFAULT_DIRECTORY: &str = "/sys/class/leds/system76::kbd_backlight";

pub(crate) trait LedWriter {
    fn write(&mut self, zone: Zone, color: Color) -> io::Result<()>;
}

/// The driver's LED directory. The files `color_left`, `color_center`, `color_right`, and
/// `color_extra` each contain a color as `RRGGBB`. The `brightness` file contains a number from 0
/// to 255.
#[derive(Debug, Clone)]
pub(crate) struct LedFiles {
    directory: PathBuf,
}

impl LedFiles {
    pub(crate) fn new(directory: impl Into<PathBuf>) -> Self {
        LedFiles {
            directory: directory.into(),
        }
    }

    pub(crate) fn directory(&self) -> &Path {
        &self.directory
    }

    pub(crate) fn color_file(&self, zone: Zone) -> PathBuf {
        self.directory.join(format!("color_{zone}"))
    }

    pub(crate) fn color(&self, zone: Zone) -> io::Result<Color> {
        fs::read_to_string(self.color_file(zone))?
            .trim()
            .parse()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }

    pub(crate) fn brightness(&self) -> io::Result<String> {
        Ok(fs::read_to_string(self.directory.join("brightness"))?
            .trim()
            .to_owned())
    }

    pub(crate) fn set_brightness(&self, level: u8) -> io::Result<()> {
        fs::write(self.directory.join("brightness"), level.to_string())
    }
}

impl LedWriter for LedFiles {
    fn write(&mut self, zone: Zone, color: Color) -> io::Result<()> {
        fs::write(self.color_file(zone), color.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn directory() -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        for zone in Zone::ALL {
            fs::write(directory.path().join(format!("color_{zone}")), "FFFFFF\n").unwrap();
        }
        fs::write(directory.path().join("brightness"), "255\n").unwrap();
        directory
    }

    #[test]
    fn a_color_is_written_to_its_zones_file_as_hex() {
        let directory = directory();
        let mut leds = LedFiles::new(directory.path());
        leds.write(Zone::Extra, "ff8800".parse().unwrap()).unwrap();
        assert_eq!(
            fs::read_to_string(directory.path().join("color_extra")).unwrap(),
            "FF8800"
        );
        assert_eq!(leds.color(Zone::Extra).unwrap(), Color::new(0xFF, 0x88, 0));
        assert_eq!(leds.color(Zone::Left).unwrap(), Color::WHITE);
    }

    #[test]
    fn a_color_file_that_does_not_contain_a_color_is_an_error() {
        let directory = directory();
        fs::write(directory.path().join("color_left"), "FF\08800\n").unwrap();
        let error = LedFiles::new(directory.path())
            .color(Zone::Left)
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn brightness_is_read_and_written_as_a_number() {
        let directory = directory();
        let leds = LedFiles::new(directory.path());
        assert_eq!(leds.brightness().unwrap(), "255");
        leds.set_brightness(100).unwrap();
        assert_eq!(
            fs::read_to_string(directory.path().join("brightness")).unwrap(),
            "100"
        );
    }

    #[test]
    fn a_missing_directory_is_an_error() {
        let mut leds = LedFiles::new("/no/such/directory");
        assert!(leds.write(Zone::Left, Color::WHITE).is_err());
        assert!(leds.brightness().is_err());
    }
}
