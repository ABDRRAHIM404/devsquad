//! Built-in 3D profile pictures for the squad's named bots
//! (v0.5.3). Generated artwork, resized to 256x256 WebP and
//! embedded in the binary (~20 KB total). Mapping is by agent
//! name, case-insensitive; every other agent keeps the gradient
//! initial avatar.

pub const ASTRO: &[u8] = include_bytes!("../static/avatars/astro.webp");
pub const INSTINCT: &[u8] = include_bytes!("../static/avatars/instinct.webp");
pub const NOVA: &[u8] = include_bytes!("../static/avatars/nova.webp");

/// Avatar slug for an agent name, if it has a built-in picture.
pub fn slug_for_name(name: &str) -> Option<&'static str> {
    match name.trim().to_ascii_lowercase().as_str() {
        "astro" => Some("astro"),
        "instinct" => Some("instinct"),
        "nova" => Some("nova"),
        _ => None,
    }
}

/// Embedded WebP bytes for a slug (`astro` / `instinct` / `nova`).
pub fn bytes_for_slug(slug: &str) -> Option<&'static [u8]> {
    match slug {
        "astro" => Some(ASTRO),
        "instinct" => Some(INSTINCT),
        "nova" => Some(NOVA),
        _ => None,
    }
}

/// Public path the admin UI and portal use for an agent's picture.
pub fn path_for_name(name: &str) -> Option<String> {
    slug_for_name(name).map(|slug| format!("/avatars/{slug}.webp"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapping_is_case_insensitive_with_fallback() {
        assert_eq!(slug_for_name("Astro"), Some("astro"));
        assert_eq!(slug_for_name(" instinct "), Some("instinct"));
        assert_eq!(slug_for_name("NOVA"), Some("nova"));
        assert_eq!(slug_for_name("Echo"), None);
        assert_eq!(path_for_name("Nova").as_deref(), Some("/avatars/nova.webp"));
        for slug in ["astro", "instinct", "nova"] {
            let bytes = bytes_for_slug(slug).unwrap();
            assert!(bytes.len() < 32 * 1024, "{slug} avatar stays light");
            assert_eq!(&bytes[0..4], b"RIFF");
            assert_eq!(&bytes[8..12], b"WEBP");
        }
        assert!(bytes_for_slug("echo").is_none());
    }
}
