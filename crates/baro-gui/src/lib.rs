//! Native GPUI desktop application and view-model state for `baro`.

use std::borrow::Cow;

pub mod actions;
pub mod backup_modal;
mod diagnostics_modal;
pub mod fleet_view;
pub mod handoff;
pub mod hud;
pub mod manage;
pub mod mcp_modal;
mod overlay_sys;
pub mod personalize;
mod prefs_worker;
pub mod quick_glance;
mod report_modal;
pub mod ribbon;
pub mod settings;
pub mod sizing_modal;
pub mod state;
pub mod theme;
pub mod tray;
pub mod view;

/// Returns all bundled desktop font faces (`Geist Sans` static weights and `Paper Mono`).
#[must_use]
pub fn embedded_fonts() -> Vec<Cow<'static, [u8]>> {
    vec![
        Cow::Borrowed(include_bytes!("../fonts/Geist/Geist-Regular.ttf")),
        Cow::Borrowed(include_bytes!("../fonts/Geist/Geist-Medium.ttf")),
        Cow::Borrowed(include_bytes!("../fonts/Geist/Geist-SemiBold.ttf")),
        Cow::Borrowed(include_bytes!("../fonts/Geist/Geist-Bold.ttf")),
        Cow::Borrowed(include_bytes!("../fonts/PaperMono/PaperMono-Regular.ttf")),
        Cow::Borrowed(include_bytes!("../fonts/PaperMono/PaperMono-Medium.ttf")),
    ]
}

/// Records startup display environment variables before GPUI initializes platform sockets.
pub fn init_overlay_platform_env() {
    overlay_sys::record_startup_display_env();
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub use overlay_sys::release_startup_memory;

#[cfg(target_os = "linux")]
pub use overlay_sys::inherited_wayland_socket;

#[cfg(windows)]
pub use overlay_sys::show_startup_error;

#[cfg(test)]
mod tests {
    use super::embedded_fonts;
    use crate::view::{MONO_FONT, SANS_FONT};

    fn read_u16_be(bytes: &[u8], offset: usize) -> Option<u16> {
        let slice = bytes.get(offset..offset.checked_add(2)?)?;
        let pair: [u8; 2] = slice.try_into().ok()?;
        Some(u16::from_be_bytes(pair))
    }

    fn read_u32_be(bytes: &[u8], offset: usize) -> Option<u32> {
        let slice = bytes.get(offset..offset.checked_add(4)?)?;
        let quad: [u8; 4] = slice.try_into().ok()?;
        Some(u32::from_be_bytes(quad))
    }

    fn ttf_weight_class(bytes: &[u8]) -> Option<u16> {
        let sfnt = read_u32_be(bytes, 0)?;
        if sfnt != 0x0001_0000 {
            return None;
        }
        let num_tables = usize::from(read_u16_be(bytes, 4)?);
        for index in 0..num_tables {
            let record = 12_usize.checked_add(index.checked_mul(16)?)?;
            if bytes.get(record..record.checked_add(4)?)? == b"OS/2" {
                let table_offset = usize::try_from(read_u32_be(bytes, record + 8)?).ok()?;
                return read_u16_be(bytes, table_offset.checked_add(4)?);
            }
        }
        None
    }

    #[test]
    fn embedded_fonts_are_valid_ttf_with_expected_weights_and_ofl_notices() {
        let fonts = embedded_fonts();
        let weights: Vec<Option<u16>> = fonts.iter().map(|bytes| ttf_weight_class(bytes)).collect();
        assert_eq!(
            weights,
            vec![
                Some(400),
                Some(500),
                Some(600),
                Some(700),
                Some(400),
                Some(500),
            ]
        );
        assert_eq!(SANS_FONT, "Geist");
        assert_eq!(MONO_FONT, "Paper Mono");

        let geist_ofl = include_str!("../fonts/Geist/OFL.txt");
        let paper_ofl = include_str!("../fonts/PaperMono/OFL.txt");
        assert!(geist_ofl.contains("The Geist Project Authors"));
        assert!(geist_ofl.contains("SIL OPEN FONT LICENSE Version 1.1"));
        assert!(paper_ofl.contains("The Paper-Mono.Git Project Authors"));
        assert!(paper_ofl.contains("SIL OPEN FONT LICENSE Version 1.1"));
    }
}
