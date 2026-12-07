//! HDR passthrough staging (T-015).
//!
//! Radiance `.hdr` environment maps are the only special case: they are copied
//! byte-for-byte into the output directory so RC can treat them as its
//! cubemap-HDR case in CryEngine. OpenEXR is an ordinary texture format and goes
//! through the normal suffix classification and TIF pipeline like PNG/TIFF.
//! The user's source file is never modified or deleted.

use std::path::{Path, PathBuf};

use crate::error::{Result, TexprocError};

/// True for input extensions that bypass the TIF pipeline (Radiance `.hdr`).
pub fn is_passthrough_ext(ext: &str) -> bool {
    ext.eq_ignore_ascii_case("hdr")
}

/// True when `path`'s extension is a passthrough format.
pub fn is_passthrough_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(is_passthrough_ext)
}

/// Stage one `.hdr` input into `output_dir` as a verbatim copy, returning the
/// written path. The source file is untouched.
pub fn stage_passthrough(src: &Path, output_dir: &Path) -> Result<PathBuf> {
    if !is_passthrough_path(src) {
        return Err(TexprocError::new(format!(
            "not a passthrough format (only .hdr): {}",
            src.display()
        )));
    }
    std::fs::create_dir_all(output_dir)?;
    let stem = src
        .file_stem()
        .and_then(|value| value.to_str())
        .ok_or_else(|| {
            TexprocError::new(format!("passthrough input has no file stem: {}", src.display()))
        })?;
    let dest = output_dir.join(format!("{stem}.hdr"));
    std::fs::copy(src, &dest).map_err(|error| {
        TexprocError::new(format!("failed to copy {}: {error}", src.display()))
    })?;
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::BufWriter;
    use std::sync::atomic::{AtomicU64, Ordering};

    use image::{codecs::hdr::HdrEncoder, Rgb};

    use super::*;

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn temp_dir() -> PathBuf {
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "texproc-t015-{}-{serial}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// EXR is an ordinary texture now: staging it as an env map is refused.
    #[test]
    fn exr_is_not_staged_as_passthrough() {
        let dir = temp_dir();
        let exr = dir.join("probe.exr");
        std::fs::write(&exr, b"not staged").unwrap();
        assert!(stage_passthrough(&exr, &dir).is_err());
        assert!(!dir.join("probe.hdr").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Anchor 1: `.hdr` passthrough is a byte-identical copy.
    #[test]
    fn hdr_passthrough_is_byte_identical_copy() {
        let dir = temp_dir();
        let src = dir.join("sky.hdr");
        // Encode a tiny valid Radiance HDR to copy.
        let pixels = vec![Rgb([1.5f32, 0.5, 3.0]); 4];
        HdrEncoder::new(BufWriter::new(File::create(&src).unwrap()))
            .encode(&pixels, 4, 1)
            .unwrap();

        let out = dir.join("out");
        let staged = stage_passthrough(&src, &out).unwrap();
        assert_eq!(staged, out.join("sky.hdr"));
        assert_eq!(
            std::fs::read(&src).unwrap(),
            std::fs::read(&staged).unwrap(),
            "hdr passthrough must be a byte-identical copy"
        );
        // Source untouched (still present and readable).
        assert!(src.is_file());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn passthrough_extension_predicate_is_case_insensitive() {
        assert!(is_passthrough_ext("hdr"));
        assert!(is_passthrough_ext("HDR"));
        assert!(!is_passthrough_ext("exr"));
        assert!(!is_passthrough_ext("Exr"));
        assert!(!is_passthrough_ext("png"));
        assert!(!is_passthrough_ext("tif"));
        assert!(is_passthrough_path(Path::new(r"C:\a\sky.HDR")));
        assert!(!is_passthrough_path(Path::new(r"C:\a\wall_diff.png")));
        assert!(!is_passthrough_path(Path::new(r"C:\a\studio_4k.exr")));
    }
}
