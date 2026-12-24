//! The icon of an exported Windows executable, and the picture of a game.

use std::path::Path;

/// Sets the icon of the PE executable at `exe` from a .png or .ico file.
/// Call before the package is appended. Other executable formats have no
/// place for an icon: nothing changes and the answer is a warning.
pub fn set_icon(exe: &Path, icon: &Path) -> Result<Option<String>, String> {
    let head = std::fs::read(exe).map_err(|e| format!("{}: {e}", exe.display()))?;
    if !head.starts_with(b"MZ") {
        return Ok(Some(format!(
            "{}: not a Windows executable, so the icon was not set",
            exe.display()
        )));
    }
    let bytes = std::fs::read(icon).map_err(|e| format!("{}: {e}", icon.display()))?;
    let mut image = editpe::Image::parse(head).map_err(|e| format!("{}: {e}", exe.display()))?;
    let mut resources = image.resource_directory().cloned().unwrap_or_default();
    // An .ico keeps its own sizes; a .png is scaled to the usual ones.
    let set = if bytes.starts_with(&[0, 0, 1, 0]) {
        resources.set_main_icon(bytes.as_slice())
    } else {
        let picture = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png)
            .map_err(|e| format!("{}: not a .png or .ico: {e}", icon.display()))?;
        resources.set_main_icon(&picture)
    };
    set.map_err(|e| format!("{}: {e}", icon.display()))?;
    image.set_resource_directory(resources).map_err(|e| format!("{}: {e}", exe.display()))?;
    image.write_file(exe).map_err(|e| format!("{}: {e}", exe.display()))?;
    Ok(None)
}

/// Largest game picture, as PNG bytes. It fits one chunk frame.
pub const MAX_ICON: usize = crate::manifest::CHUNK;
/// Largest side of a game picture.
pub const ICON_SIDE: u32 = 256;

/// Reads a game picture from a source that is not trusted: PNG only, bounded
/// in bytes, dimensions and memory.
pub fn decode_icon(bytes: &[u8]) -> Result<image::RgbaImage, String> {
    if bytes.len() > MAX_ICON {
        return Err("the game icon is too large".into());
    }
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(ICON_SIDE);
    limits.max_image_height = Some(ICON_SIDE);
    limits.max_alloc = Some(4 << 20);
    reader.limits(limits);
    reader.decode().map(|p| p.to_rgba8()).map_err(|e| format!("bad game icon: {e}"))
}

/// The picture a hub shows for a game: a .png or .ico as a PNG no larger
/// than 256 by 256.
pub fn game_icon(icon: &Path) -> Result<Vec<u8>, String> {
    let fail = |e: String| format!("{}: {e}", icon.display());
    let bytes = std::fs::read(icon).map_err(|e| fail(e.to_string()))?;
    let mut picture =
        image::load_from_memory(&bytes).map_err(|e| fail(format!("not a .png or .ico: {e}")))?;
    if picture.width() > 256 || picture.height() > 256 {
        picture = picture.thumbnail(256, 256);
    }
    let png = |picture: &image::DynamicImage| {
        let mut out = std::io::Cursor::new(Vec::new());
        picture.write_to(&mut out, image::ImageFormat::Png).map_err(|e| fail(e.to_string()))?;
        Ok::<_, String>(out.into_inner())
    };
    let out = png(&picture)?;
    // A noisy picture may not fit at full size.
    if out.len() > MAX_ICON {
        return png(&picture.thumbnail(128, 128).to_rgba8().into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn png_icon_goes_into_a_pe() {
        let dir = std::env::temp_dir().join(format!("rustudio-icon-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (exe, png) = (dir.join("a.exe"), dir.join("i.png"));
        std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        image::RgbaImage::from_pixel(64, 64, image::Rgba([255, 0, 0, 255])).save(&png).unwrap();
        assert_eq!(set_icon(&exe, &png), Ok(None));
        let image = editpe::Image::parse_file(&exe).unwrap();
        assert!(image.resource_directory().is_some());
        std::fs::write(&exe, b"\x7fELF").unwrap();
        assert!(set_icon(&exe, &png).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hostile_icons_are_refused() {
        let png = |w, h| {
            let mut out = std::io::Cursor::new(Vec::new());
            image::RgbaImage::new(w, h).write_to(&mut out, image::ImageFormat::Png).unwrap();
            out.into_inner()
        };
        assert_eq!(decode_icon(&png(256, 256)).unwrap().dimensions(), (256, 256));
        assert!(decode_icon(&png(257, 1)).is_err());
        assert!(decode_icon(&png(8000, 8000)).is_err());
        assert!(decode_icon(&vec![0; MAX_ICON + 1]).is_err());
        assert!(decode_icon(b"GIF89a").is_err());
    }

    #[test]
    fn game_icons_are_small_pngs() {
        let dir = std::env::temp_dir().join(format!("rustudio-gameicon-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("i.png");
        image::RgbaImage::from_pixel(600, 300, image::Rgba([0, 0, 255, 255])).save(&png).unwrap();
        let out = image::load_from_memory(&game_icon(&png).unwrap()).unwrap();
        assert_eq!((out.width(), out.height()), (256, 128));
        std::fs::write(&png, b"not a picture").unwrap();
        assert!(game_icon(&png).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
