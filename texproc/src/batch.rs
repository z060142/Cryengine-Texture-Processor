use std::{
    collections::BTreeMap,
    panic::{catch_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

use rayon::prelude::*;

use crate::{
    decode_image, OutputTextures, Result, ScanEntry,
    ScanGroup, ScanResult, SourceImage, SourceTextures, TexprocError, TextureGroup,
    TextureSettings,
};

#[derive(Clone, Debug)]
pub struct ProcessedGroup {
    pub base_name: String,
    pub written: Vec<PathBuf>,
    pub elapsed_seconds: f64,
    /// Individual sources/outputs skipped; successful outputs remain usable.
    pub failures: Vec<String>,
}

/// A group that could not be processed (a Stage 1/2 error or a caught panic).
/// The batch records it and carries on instead of aborting the whole run.
#[derive(Clone, Debug)]
pub struct FailedGroup {
    pub base_name: String,
    pub message: String,
}

#[derive(Clone, Debug)]
pub struct BatchProcessReport {
    pub groups: Vec<ProcessedGroup>,
    pub failed: Vec<FailedGroup>,
    pub cancelled: bool,
    pub elapsed_seconds: f64,
    pub rayon_threads: usize,
    /// Smallest memory admission budget (bytes) any wave ran under: the lesser
    /// of 50% of physical RAM and 2/3 of the memory free when the wave started,
    /// or the `TEXPROC_MEM_BUDGET_MB` override.
    pub memory_budget_bytes: u64,
    /// Number of admission waves the groups were split into.
    pub waves: usize,
}

/// Conservative per-file working-set model for a source image that cannot be
/// probed: a 4096×4096 four-channel float buffer.
const DEFAULT_PIXELS: u64 = 4096 * 4096;
const DEFAULT_CHANNELS: u64 = 4;
const FLOAT_BYTES: u64 = 4;
/// Sources are decoded to planar f32, then intermediates and outputs are
/// derived from them; ×3 covers that live working set beyond the sources alone.
const WORKING_SET_FACTOR: u64 = 3;
/// Non-Windows fallback budget when physical RAM cannot be queried.
const FALLBACK_BUDGET_BYTES: u64 = 8 * 1024 * 1024 * 1024;

pub fn process_scan_parallel(
    scan: &ScanResult,
    settings: &TextureSettings,
    output_root: &Path,
    cancel: &AtomicBool,
    on_group: impl Fn(&ProcessedGroup) + Send + Sync,
) -> Result<BatchProcessReport> {
    let started = Instant::now();
    let estimates = scan
        .groups
        .iter()
        .map(|group| estimate_group_bytes(group, settings))
        .collect::<Vec<_>>();

    let mut groups = Vec::new();
    let mut failed = Vec::new();
    let mut wave_count = 0;
    let mut budget = u64::MAX;
    let mut next = 0;
    while next < estimates.len() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        // Re-read the budget before every wave: free memory changes during a
        // long batch (other programs, RAM disks), and a wave sized for memory
        // that is no longer there aborts the whole process.
        let wave_budget = memory_budget_bytes();
        budget = budget.min(wave_budget);
        let end = wave_end(&estimates, next, wave_budget);
        let wave = (next..end).collect::<Vec<_>>();
        next = end;
        wave_count += 1;
        // Every group in a wave sums to <= budget, and rayon runs at most
        // `current_num_threads` at once, so the live working set stays bounded.
        let outcomes = wave
            .par_iter()
            .map(|&index| {
                let group = &scan.groups[index];
                if cancel.load(Ordering::Relaxed) {
                    return GroupOutcome::Skipped;
                }
                match catch_unwind(AssertUnwindSafe(|| {
                    process_scan_group(group, settings, output_root)
                })) {
                    Ok(Ok(processed)) => {
                        on_group(&processed);
                        GroupOutcome::Done(processed)
                    }
                    Ok(Err(error)) => {
                        GroupOutcome::Failed(group.base_name.clone(), error.to_string())
                    }
                    Err(panic) => {
                        GroupOutcome::Failed(group.base_name.clone(), panic_message(panic))
                    }
                }
            })
            .collect::<Vec<_>>();
        for outcome in outcomes {
            match outcome {
                GroupOutcome::Done(group) => groups.push(group),
                GroupOutcome::Failed(base_name, message) => {
                    failed.push(FailedGroup { base_name, message })
                }
                GroupOutcome::Skipped => {}
            }
        }
    }

    Ok(BatchProcessReport {
        groups,
        failed,
        cancelled: cancel.load(Ordering::Relaxed),
        elapsed_seconds: started.elapsed().as_secs_f64(),
        rayon_threads: rayon::current_num_threads(),
        memory_budget_bytes: if wave_count == 0 { memory_budget_bytes() } else { budget },
        waves: wave_count,
    })
}

enum GroupOutcome {
    Done(ProcessedGroup),
    Failed(String, String),
    Skipped,
}

fn panic_message(panic: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = panic.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = panic.downcast_ref::<String>() {
        message.clone()
    } else {
        "panicked".to_owned()
    }
}

pub fn process_scan_group(
    scan_group: &ScanGroup,
    settings: &TextureSettings,
    output_root: &Path,
) -> Result<ProcessedGroup> {
    #[cfg(test)]
    if scan_group.base_name == "__panic_for_test__" {
        panic!("injected test panic");
    }
    let started = Instant::now();

    // Radiance `.hdr` environment maps skip the TIF pipeline and are copied into the
    // output directory for RC's cubemap-HDR path. They arrive as `unknown`
    // entries (env maps carry no type suffix); branch on extension. EXR is an
    // ordinary texture: an unclassified EXR is skipped like an unassigned PNG.
    let mut written = Vec::new();
    let mut failures = Vec::new();
    for entry in &scan_group.unknown {
        if crate::passthrough::is_passthrough_path(Path::new(&entry.path)) {
            match catch_unwind(AssertUnwindSafe(|| crate::passthrough::stage_passthrough(
                Path::new(&entry.path),
                output_root,
            ))) {
                Ok(Ok(path)) => written.push(path),
                Ok(Err(error)) => failures.push(format!("{}: {error}", entry.path)),
                Err(panic) => failures.push(format!("{}: {}", entry.path, panic_message(panic))),
            }
        } else {
            failures.push(format!("{}: skipped unassigned texture", entry.path));
        }
    }

    // Run Stage 1/2 unless the group is nothing but passthrough files — a pure
    // env-map group must not emit a fallback spec TIF.
    let pipeline_work = !scan_group.slots.is_empty();
    if pipeline_work {
        let settings = &*settings.for_group_routing(&scan_group.routing);
        let (sources, loaded) = load_sources(&scan_group.slots, settings, &mut failures)?;
        let mut group = TextureGroup {
            base_name: scan_group.base_name.clone(),
            sources,
            intermediate: Default::default(),
            output: OutputTextures::default(),
        };
        if loaded > 0 || failures.is_empty() {
            let stage1 = crate::pipeline::process_stage1_resilient(
                &mut group, &settings.intermediate_settings(),
            )?;
            failures.extend(stage1.diagnostics.into_iter()
                .filter(|diagnostic| diagnostic.code == "SOURCE_PROCESS_FAILED")
                .map(|diagnostic| diagnostic.message));
            // Stream each output and preserve successes if another output fails.
            written.extend(crate::output::process_and_write_stage2_resilient(
                &group, settings, output_root, &mut failures,
            )?);
        }
    }

    if written.is_empty() && !failures.is_empty() {
        return Err(TexprocError::new(failures.join("; ")));
    }

    Ok(ProcessedGroup {
        base_name: scan_group.base_name.clone(),
        written,
        elapsed_seconds: started.elapsed().as_secs_f64(),
        failures,
    })
}

/// End (exclusive) of the admission wave starting at `start`: as many groups,
/// in input order, as fit in `budget` by their memory estimates. The first
/// group is always admitted, so a group larger than the whole budget runs alone.
fn wave_end(estimates: &[u64], start: usize, budget: u64) -> usize {
    let mut bytes = 0_u64;
    let mut end = start;
    while end < estimates.len() {
        bytes = bytes.saturating_add(estimates[end]);
        if end > start && bytes > budget {
            break;
        }
        end += 1;
    }
    end
}

/// Estimate the live working set of a group: the sum over its required source
/// files of `width × height × channels × 4 bytes`, scaled by
/// [`WORKING_SET_FACTOR`] to cover intermediates and outputs.
fn estimate_group_bytes(group: &ScanGroup, settings: &TextureSettings) -> u64 {
    let settings = settings.for_group_routing(&group.routing);
    let routed = settings.routing.referenced_source_types();
    let mut bytes = 0_u64;
    for (source_type, entry) in &group.slots {
        if !source_is_required(source_type, &settings, &routed) {
            continue;
        }
        bytes = bytes.saturating_add(source_file_bytes(entry));
    }
    bytes.saturating_mul(WORKING_SET_FACTOR)
}

/// Decoded planar-f32 size of one source file, from its scan-time header (or a
/// fresh header probe), falling back to a conservative 4K RGBA estimate when the
/// file cannot be probed. No pixel decode happens here.
fn source_file_bytes(entry: &ScanEntry) -> u64 {
    let dimensions = entry
        .header
        .as_ref()
        .map(|header| {
            (
                u64::from(header.width),
                u64::from(header.height),
                u64::from(header.channels),
            )
        })
        .or_else(|| {
            crate::probe_header(&entry.path).ok().map(|header| {
                (
                    u64::from(header.width),
                    u64::from(header.height),
                    u64::from(header.channels),
                )
            })
        });
    match dimensions {
        Some((width, height, channels)) => width
            .saturating_mul(height)
            .saturating_mul(channels.max(1))
            .saturating_mul(FLOAT_BYTES),
        None => DEFAULT_PIXELS
            .saturating_mul(DEFAULT_CHANNELS)
            .saturating_mul(FLOAT_BYTES),
    }
}

fn memory_budget_bytes() -> u64 {
    if let Some(bytes) =
        budget_override_bytes(std::env::var("TEXPROC_MEM_BUDGET_MB").ok().as_deref())
    {
        return bytes;
    }
    system_memory()
        .map(|(total, available)| budget_from(total, available))
        .unwrap_or(FALLBACK_BUDGET_BYTES)
}

/// Half of physical RAM, but never more than 2/3 of what is free right now —
/// on a machine whose memory is already taken, half of the total is not there.
fn budget_from(total: u64, available: u64) -> u64 {
    (total / 2).min(available / 3 * 2)
}

/// Parse the `TEXPROC_MEM_BUDGET_MB` override into a byte budget. A missing,
/// empty, non-numeric, or zero value yields `None` (fall back to RAM query).
fn budget_override_bytes(raw: Option<&str>) -> Option<u64> {
    raw.map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|&megabytes| megabytes > 0)
        .map(|megabytes| megabytes.saturating_mul(1024 * 1024))
}

/// `(total physical, currently available)` bytes. Available is the lesser of
/// free physical RAM and free commit, since either one running out fails
/// allocations.
#[cfg(windows)]
fn system_memory() -> Option<(u64, u64)> {
    #[repr(C)]
    struct MemoryStatusEx {
        length: u32,
        memory_load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page_file: u64,
        avail_page_file: u64,
        total_virtual: u64,
        avail_virtual: u64,
        avail_extended_virtual: u64,
    }
    extern "system" {
        fn GlobalMemoryStatusEx(buffer: *mut MemoryStatusEx) -> i32;
    }
    let mut status: MemoryStatusEx = unsafe { std::mem::zeroed() };
    status.length = std::mem::size_of::<MemoryStatusEx>() as u32;
    // SAFETY: `status` is a correctly sized, zeroed MEMORYSTATUSEX with its
    // length field set, exactly as GlobalMemoryStatusEx requires.
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
    (ok != 0 && status.total_phys > 0).then_some((
        status.total_phys,
        status.avail_phys.min(status.avail_page_file),
    ))
}

#[cfg(not(windows))]
fn system_memory() -> Option<(u64, u64)> {
    None
}

/// Decode every source of `scan_group` for a live preview, each shrunk to at
/// most `max_dimension` (never enlarged). Same per-slot handling as the batch
/// (alpha-plane extraction, channel checks); failures are returned, not fatal.
pub fn load_preview_sources(
    scan_group: &ScanGroup,
    max_dimension: u32,
) -> (SourceTextures, Vec<String>) {
    let mut failures = Vec::new();
    match load_sources_with(&scan_group.slots, |_| true, Some(max_dimension), &mut failures) {
        Ok((sources, _)) => (sources, failures),
        Err(error) => {
            failures.push(error.to_string());
            (SourceTextures::default(), failures)
        }
    }
}

fn load_sources(
    slots: &BTreeMap<String, ScanEntry>,
    settings: &TextureSettings,
    failures: &mut Vec<String>,
) -> Result<(SourceTextures, usize)> {
    let routed = settings.routing.referenced_source_types();
    load_sources_with(
        slots,
        |source_type| source_is_required(source_type, settings, &routed),
        None,
        failures,
    )
}

fn load_sources_with(
    slots: &BTreeMap<String, ScanEntry>,
    required: impl Fn(&str) -> bool,
    max_dimension: Option<u32>,
    failures: &mut Vec<String>,
) -> Result<(SourceTextures, usize)> {
    let mut sources = SourceTextures::default();
    let mut loaded = 0;
    for (source_type, entry) in slots {
        if !required(source_type) {
            continue;
        }
        let decoded = catch_unwind(AssertUnwindSafe(|| decode_image(&entry.path)));
        let image = match decoded {
            Ok(Ok(image)) => image,
            Ok(Err(error)) => {
                failures.push(format!("{} ({source_type}): {error}", entry.path));
                continue;
            }
            Err(panic) => {
                failures.push(format!("{} ({source_type}): {}", entry.path, panic_message(panic)));
                continue;
            }
        };
        if matches!(source_type.as_str(), "normal" | "arm") && image.channels() < 3 {
            failures.push(format!("{} ({source_type}): requires at least 3 channels, got {}", entry.path, image.channels()));
            continue;
        }
        // The alpha slot filled from the color map (grouping::assign_color_alpha)
        // must use that map's alpha plane; export_diff would otherwise take its luma.
        // An explicit opacity map whose transparency lives in its alpha channel
        // (e.g. a white cut-out PNG) uses that plane too; an opaque alpha keeps
        // the luma of its colour channels.
        let image = if source_type == "alpha"
            && (is_color_map_alpha(slots, entry) || alpha_plane_is_transparent(&image))
        {
            match color_alpha_plane(image) {
                Ok(image) => image,
                Err(error) => {
                    failures.push(format!("{} ({source_type}): {error}", entry.path));
                    continue;
                }
            }
        } else {
            image
        };
        let image = match max_dimension {
            Some(maximum) => match crate::ops::resize(&image, maximum) {
                Ok(image) => image,
                Err(error) => {
                    failures.push(format!("{} ({source_type}): {error}", entry.path));
                    continue;
                }
            },
            None => image,
        };
        let source = SourceImage::new(&entry.filename, image);
        loaded += 1;
        match source_type.as_str() {
            "diffuse" => sources.diffuse = Some(source),
            "normal" => sources.normal = Some(source),
            "specular" => sources.specular = Some(source),
            "glossiness" => sources.glossiness = Some(source),
            "roughness" => sources.roughness = Some(source),
            "displacement" => sources.displacement = Some(source),
            "metallic" => sources.metallic = Some(source),
            "ao" => sources.ao = Some(source),
            "alpha" => sources.alpha = Some(source),
            "emissive" => sources.emissive = Some(source),
            "sss" => sources.sss = Some(source),
            "arm" => sources.arm = Some(source),
            other => {
                return Err(TexprocError::new(format!(
                    "groups JSON contains unsupported source type `{other}`"
                )));
            }
        }
    }
    Ok((sources, loaded))
}

/// True when the alpha slot entry is the group's color map itself.
fn is_color_map_alpha(slots: &BTreeMap<String, ScanEntry>, alpha: &ScanEntry) -> bool {
    slots
        .get("diffuse")
        .is_some_and(|diffuse| diffuse.path.eq_ignore_ascii_case(&alpha.path))
}

/// True when the image has an alpha channel with at least one non-opaque pixel.
fn alpha_plane_is_transparent(image: &crate::PlanarImage) -> bool {
    matches!(image.channels(), 2 | 4)
        && image.planes.last().is_some_and(|alpha| alpha.iter().any(|&value| value < 254.5 / 255.0))
}

/// Keep only the alpha plane of a gray+alpha or RGBA color map.
fn color_alpha_plane(image: crate::PlanarImage) -> Result<crate::PlanarImage> {
    if !matches!(image.channels(), 2 | 4) {
        return Err(TexprocError::new(format!(
            "color map has no alpha channel ({} channels)",
            image.channels()
        )));
    }
    let (width, height) = (image.width, image.height);
    let alpha = image.planes.into_iter().last().expect("2 or 4 planes");
    crate::PlanarImage::new(width, height, vec![alpha])
}

/// `routed` holds the source types the effective patch overrides read
/// (`Routing::referenced_source_types`); those are always decoded.
fn source_is_required(
    source_type: &str,
    settings: &TextureSettings,
    routed: &std::collections::BTreeSet<&'static str>,
) -> bool {
    if routed.contains(source_type) {
        return true;
    }
    let types = settings.texture_types;
    match source_type {
        "diffuse" => {
            types.diff
                || types.spec
                || (types.emissive && settings.generate_missing_emissive)
                || (types.sss
                    && (settings.generate_sss_from_diffuse || settings.generate_missing_sss))
        }
        "normal" | "glossiness" | "roughness" => types.ddna,
        "specular" | "metallic" => types.spec || types.diff,
        "displacement" => types.displ || types.ddna,
        "ao" | "alpha" => types.diff,
        "emissive" => types.emissive,
        "sss" => types.sss,
        "arm" => types.diff || types.spec || types.ddna,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grouping::HeaderRecord;

    #[test]
    fn partial_exr_group_keeps_outputs_after_source_and_output_failures() {
        use crate::exr_io::tests::write_channels;
        use exr::prelude::{Encoding, FlatSamples};
        let root = std::env::temp_dir().join(format!("texproc-partial-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let input = root.join("in");
        let output = root.join("out");
        std::fs::create_dir_all(&input).unwrap();
        std::fs::create_dir_all(output.join("Mat_diff.tif")).unwrap(); // One output cannot be written.
        image::RgbImage::from_pixel(2, 2, image::Rgb([100, 100, 100])).save(input.join("Mat_diff.png")).unwrap();
        image::RgbImage::new(2, 2).save(input.join("Other_diff.png")).unwrap();
        write_channels(&input.join("Mat_nor_gl_4k.exr"), &[
            ("R", FlatSamples::F32(vec![0.5; 4])), ("G", FlatSamples::F32(vec![0.2; 4])),
            ("B", FlatSamples::F32(vec![1.0; 4])),
        ], Encoding::default());
        write_channels(&input.join("Mat_rough_4k.exr"), &[("Y", FlatSamples::F32(vec![0.25; 4]))], Encoding::default());
        write_channels(&input.join("Mat_metal_4k.exr"), &[("R", FlatSamples::F32(vec![0.0; 4]))], Encoding::default());
        for name in ["Mat_ao.png", "Broken_normal.exr", "unassigned.png"] {
            std::fs::write(input.join(name), b"broken image").unwrap();
        }
        let scan = crate::scan_inputs(&[input], &crate::SuffixTable::default()).unwrap();
        let mat = scan.groups.iter().find(|group| group.base_name == "Mat").unwrap();
        assert!(mat.slots.contains_key("ao"), "corruption must not destroy suffix classification");
        let report = process_scan_parallel(&scan, &TextureSettings::default(), &output, &AtomicBool::new(false), |_| {}).unwrap();
        let partial = report.groups.iter().find(|group| group.base_name == "Mat").unwrap();
        assert_eq!(partial.failures.len(), 2, "{:?}", partial.failures);
        assert!(partial.failures.iter().any(|error| error.contains("Mat_ao.png")));
        assert!(partial.failures.iter().any(|error| error.contains("output diff")));
        assert!(partial.written.iter().all(|path| path.is_file()));
        assert!(partial.written.contains(&output.join("Mat_ddna.tif")));
        assert!(partial.written.contains(&output.join("Mat_spec.tif")));
        assert!(output.join("Other_diff.tif").is_file());
        assert_eq!(report.failed.len(), 2);
        assert!(!output.join("Broken_spec.tif").exists(), "all-broken group must not masquerade as fallback success");
        assert!(!output.join("unassigned_spec.tif").exists());
        let ddna = decode_image(output.join("Mat_ddna.tif")).unwrap();
        assert!((ddna.planes[1][0] - 0.8).abs() < 1.0 / 255.0, "OpenGL green must be converted once");
        assert!((ddna.planes[3][0] - 0.75).abs() < 1.0 / 255.0, "scalar roughness must drive gloss alpha");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// An RGBA color map with no dedicated alpha map: the diff output's alpha
    /// is the color map's alpha channel, not the luma of its RGB.
    #[test]
    fn color_map_alpha_channel_drives_diff_opacity() {
        let root = std::env::temp_dir().join(format!("texproc-color-alpha-batch-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let input = root.join("in");
        let output = root.join("out");
        std::fs::create_dir_all(&input).unwrap();
        image::RgbaImage::from_pixel(2, 2, image::Rgba([200, 200, 200, 64])).save(input.join("Leaf_diff.png")).unwrap();
        let scan = crate::scan_inputs(&[input], &crate::SuffixTable::default()).unwrap();
        assert!(scan.groups[0].slots.contains_key("alpha"));
        let report = process_scan_parallel(&scan, &TextureSettings::default(), &output, &AtomicBool::new(false), |_| {}).unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert!(report.groups[0].failures.is_empty(), "{:?}", report.groups[0].failures);
        let diff = decode_image(output.join("Leaf_diff.tif")).unwrap();
        assert_eq!(diff.channels(), 4);
        assert!((diff.planes[3][0] - 64.0 / 255.0).abs() < 1.5 / 255.0, "alpha {}", diff.planes[3][0]);
        std::fs::remove_dir_all(root).unwrap();
    }

    fn run_group(files: &[(&str, image::DynamicImage)]) -> (std::path::PathBuf, crate::PlanarImage) {
        let root = std::env::temp_dir().join(format!("texproc-opacity-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let input = root.join("in");
        std::fs::create_dir_all(&input).unwrap();
        for (name, image) in files {
            image.save(input.join(name)).unwrap();
        }
        let scan = crate::scan_inputs(&[input], &crate::SuffixTable::default()).unwrap();
        let report = process_scan_parallel(&scan, &TextureSettings::default(), &root.join("out"), &AtomicBool::new(false), |_| {}).unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert!(report.groups[0].failures.is_empty(), "{:?}", report.groups[0].failures);
        let diff = decode_image(root.join("out").join("Leaf_diff.tif")).unwrap();
        (root, diff)
    }

    #[test]
    fn opacity_map_with_transparency_in_its_alpha_uses_the_alpha_channel() {
        // White RGB everywhere; the cut-out lives only in alpha (left pixel clear).
        let mut mask = image::RgbaImage::from_pixel(2, 1, image::Rgba([255, 255, 255, 255]));
        mask.put_pixel(0, 0, image::Rgba([255, 255, 255, 0]));
        let color = image::RgbImage::from_pixel(2, 1, image::Rgb([120, 90, 60]));
        let (root, diff) = run_group(&[("Leaf_diff.png", color.into()), ("Leaf_opacity.png", mask.into())]);
        assert_eq!(diff.channels(), 4);
        assert!(diff.planes[3][0] < 1.5 / 255.0, "clear pixel alpha {}", diff.planes[3][0]);
        assert!(diff.planes[3][1] > 253.5 / 255.0, "solid pixel alpha {}", diff.planes[3][1]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn opaque_opacity_map_keeps_using_its_luminance() {
        // Black/white mask in RGB with a fully opaque alpha channel.
        let mut mask = image::RgbaImage::from_pixel(2, 1, image::Rgba([255, 255, 255, 255]));
        mask.put_pixel(0, 0, image::Rgba([0, 0, 0, 255]));
        let color = image::RgbImage::from_pixel(2, 1, image::Rgb([120, 90, 60]));
        let (root, diff) = run_group(&[("Leaf_diff.png", color.into()), ("Leaf_opacity.png", mask.into())]);
        assert!(diff.planes[3][0] < 1.5 / 255.0, "black pixel alpha {}", diff.planes[3][0]);
        assert!(diff.planes[3][1] > 253.5 / 255.0, "white pixel alpha {}", diff.planes[3][1]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn opaque_alpha_detection_ignores_rounding() {
        let opaque = crate::PlanarImage::new(1, 1, vec![vec![0.5], vec![0.999]]).unwrap();
        assert!(!alpha_plane_is_transparent(&opaque));
        let clear = crate::PlanarImage::new(1, 1, vec![vec![0.5], vec![0.5]]).unwrap();
        assert!(alpha_plane_is_transparent(&clear));
        let rgb = crate::PlanarImage::new(1, 1, vec![vec![0.5]; 3]).unwrap();
        assert!(!alpha_plane_is_transparent(&rgb));
    }

    #[test]
    fn color_alpha_plane_keeps_only_the_alpha_channel() {
        let rgba = crate::PlanarImage::new(1, 1, vec![vec![0.9], vec![0.8], vec![0.7], vec![0.25]]).unwrap();
        assert_eq!(color_alpha_plane(rgba).unwrap().planes, vec![vec![0.25]]);
        let rgb = crate::PlanarImage::new(1, 1, vec![vec![0.9]; 3]).unwrap();
        assert!(color_alpha_plane(rgb).is_err());
    }

    #[test]
    fn malformed_arm_does_not_abort_valid_sources() {
        let mut group = TextureGroup {
            base_name: "Mat".into(), sources: SourceTextures::default(),
            intermediate: Default::default(), output: Default::default(),
        };
        group.sources.arm = Some(SourceImage::new("Mat_arm.exr", crate::PlanarImage::new(1, 1, vec![vec![0.2]]).unwrap()));
        group.sources.diffuse = Some(SourceImage::new("Mat_diff.png", crate::PlanarImage::new(1, 1, vec![vec![0.5]; 3]).unwrap()));
        let report = crate::pipeline::process_stage1_resilient(&mut group, &TextureSettings::default().intermediate_settings()).unwrap();
        assert!(group.intermediate.albedo.is_some());
        assert!(report.diagnostics.iter().any(|entry| entry.code == "SOURCE_PROCESS_FAILED"));
    }

    fn entry(source_type: &str, width: u32, height: u32, channels: u8) -> ScanEntry {
        ScanEntry {
            path: format!("{source_type}.png"),
            filename: format!("sample_{source_type}.png"),
            source_type: source_type.to_owned(),
            base_name: "sample".to_owned(),
            header: Some(HeaderRecord {
                channels,
                bit_depth: 8,
                width,
                height,
            }),
            arm_order: None,
        }
    }

    fn group(base: &str, slots: Vec<(&str, ScanEntry)>) -> ScanGroup {
        ScanGroup {
            key: base.to_owned(),
            base_name: base.to_owned(),
            slots: slots
                .into_iter()
                .map(|(name, entry)| (name.to_owned(), entry))
                .collect(),
            unknown: Vec::new(),
            diagnostics: Vec::new(),
            routing: Default::default(),
        }
    }

    #[test]
    fn estimate_sums_required_sources_times_working_factor() {
        // diffuse 4096×4096×4ch + normal 2048×2048×3ch, ×3.
        let group = group(
            "sample",
            vec![
                ("diffuse", entry("diffuse", 4096, 4096, 4)),
                ("normal", entry("normal", 2048, 2048, 3)),
            ],
        );
        let diffuse = 4096u64 * 4096 * 4 * FLOAT_BYTES;
        let normal = 2048u64 * 2048 * 3 * FLOAT_BYTES;
        let expected = (diffuse + normal) * WORKING_SET_FACTOR;
        assert_eq!(
            estimate_group_bytes(&group, &TextureSettings::default()),
            expected
        );
    }

    #[test]
    fn t019_routed_sources_are_required_even_when_their_output_is_off() {
        // Only SSS is output, but it is patched from ARM: ARM must be decoded.
        let settings = TextureSettings {
            texture_types: crate::TextureTypeSettings {
                diff: false, spec: false, ddna: false, displ: false, emissive: false, sss: true,
            },
            ..TextureSettings::default()
        };
        let mut scan_group = group("sample", vec![("arm", entry("arm", 64, 64, 3))]);
        assert_eq!(estimate_group_bytes(&scan_group, &settings), 0);
        scan_group.routing = crate::Routing::from_string_map([("sss.rgb", "src.arm.g")]).unwrap();
        assert_eq!(
            estimate_group_bytes(&scan_group, &settings),
            64 * 64 * 3 * FLOAT_BYTES * WORKING_SET_FACTOR
        );
        let routed = scan_group.routing.referenced_source_types();
        assert!(source_is_required("arm", &settings, &routed));
        assert!(!source_is_required("normal", &settings, &routed));
    }

    #[test]
    fn t019_preview_sources_are_shrunk_to_the_preview_size() {
        let dir = std::env::temp_dir().join(format!("texproc-t019-preview-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample_diffuse.png");
        image::RgbImage::from_pixel(512, 128, image::Rgb([200, 100, 50])).save(&path).unwrap();
        let mut diffuse = entry("diffuse", 512, 128, 3);
        diffuse.path = path.to_string_lossy().into_owned();
        let missing = entry("normal", 64, 64, 3); // path does not exist
        let scan_group = group("sample", vec![("diffuse", diffuse), ("normal", missing)]);

        let (sources, failures) = load_preview_sources(&scan_group, 256);
        let image = &sources.diffuse.unwrap().image;
        assert_eq!((image.width, image.height), (256, 64));
        assert!(sources.normal.is_none());
        assert_eq!(failures.len(), 1, "{failures:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn t019_group_routing_round_trips_through_groups_json_and_is_omitted_when_empty() {
        let mut scan_group = group("sample", vec![]);
        assert!(!serde_json::to_string(&scan_group).unwrap().contains("routing"));
        scan_group.routing = crate::Routing::from_string_map([("diff.a", "src.arm.b")]).unwrap();
        let json = serde_json::to_string(&scan_group).unwrap();
        assert!(json.contains(r#""routing":{"diff.a":"src.arm.b"}"#), "{json}");
        assert_eq!(serde_json::from_str::<ScanGroup>(&json).unwrap(), scan_group);
    }

    #[test]
    fn estimate_falls_back_to_4k_rgba_when_header_missing_and_probe_fails() {
        let mut only = entry("diffuse", 1, 1, 1);
        only.header = None; // path "diffuse.png" does not exist -> probe fails
        let group = group("sample", vec![("diffuse", only)]);
        let expected = DEFAULT_PIXELS * DEFAULT_CHANNELS * FLOAT_BYTES * WORKING_SET_FACTOR;
        assert_eq!(
            estimate_group_bytes(&group, &TextureSettings::default()),
            expected
        );
    }

    #[test]
    fn waves_pack_up_to_budget_and_oversize_group_runs_alone() {
        let settings = TextureSettings::default();
        // Each group: one 1024×1024×4 source -> 1024*1024*4*4*3 bytes.
        let per_group = 1024u64 * 1024 * 4 * FLOAT_BYTES * WORKING_SET_FACTOR;
        let groups: Vec<ScanGroup> = (0..5)
            .map(|i| {
                group(
                    &format!("g{i}"),
                    vec![("diffuse", entry("diffuse", 1024, 1024, 4))],
                )
            })
            .collect();
        let estimates: Vec<u64> = groups
            .iter()
            .map(|group| estimate_group_bytes(group, &settings))
            .collect();
        let waves = |budget| {
            let mut ends = Vec::new();
            let mut next = 0;
            while next < estimates.len() {
                next = wave_end(&estimates, next, budget);
                ends.push(next);
            }
            ends
        };
        // Budget for exactly two groups per wave.
        assert_eq!(waves(per_group * 2), vec![2, 4, 5]);
        // A single group larger than the whole budget still runs, alone.
        assert_eq!(waves(per_group / 2), vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn budget_follows_free_memory_when_it_is_scarce() {
        const GIB: u64 = 1024 * 1024 * 1024;
        // Plenty free: half of physical RAM.
        assert_eq!(budget_from(96 * GIB, 80 * GIB), 48 * GIB);
        // Memory mostly taken (the v2.5.0 crash case): 2/3 of what is free.
        assert_eq!(budget_from(96 * GIB, 21 * GIB), 14 * GIB);
    }

    #[test]
    fn budget_override_parsing_rejects_junk_and_zero() {
        assert_eq!(budget_override_bytes(None), None);
        assert_eq!(budget_override_bytes(Some("")), None);
        assert_eq!(budget_override_bytes(Some("  ")), None);
        assert_eq!(budget_override_bytes(Some("nope")), None);
        assert_eq!(budget_override_bytes(Some("0")), None);
        assert_eq!(
            budget_override_bytes(Some(" 2048 ")),
            Some(2048 * 1024 * 1024)
        );
    }

    /// Anchor 3 (T-016): a single texture group whose four members carry
    /// different source suffixes — `.png` + `.tga` + `.bmp` + `.webp` — scans
    /// into ONE group with all four slots resolved and processes through the
    /// normal TIF pipeline into the full CE TIF set.
    #[test]
    fn mixed_suffix_source_formats_scan_into_one_group_and_process() {
        use image::codecs::webp::WebPEncoder;
        use image::{ExtendedColorType, ImageFormat, RgbImage};

        use crate::{scan_inputs, SuffixTable};

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("texproc-t016-mixed-{}-{nonce}", std::process::id()));
        let input = root.join("in");
        let output = root.join("out");
        std::fs::create_dir_all(&input).unwrap();

        let pixels: Vec<u8> = (0..4 * 4 * 3).map(|value| value as u8).collect();
        let rgb = RgbImage::from_raw(4, 4, pixels.clone()).unwrap();

        rgb.save_with_format(input.join("Mat_basecolor.png"), ImageFormat::Png)
            .unwrap();
        rgb.save_with_format(input.join("Mat_normal.tga"), ImageFormat::Tga)
            .unwrap();
        rgb.save_with_format(input.join("Mat_ao.bmp"), ImageFormat::Bmp)
            .unwrap();
        {
            let writer =
                std::io::BufWriter::new(std::fs::File::create(input.join("Mat_roughness.webp")).unwrap());
            WebPEncoder::new_lossless(writer)
                .encode(&pixels, 4, 4, ExtendedColorType::Rgb8)
                .unwrap();
        }

        let suffixes = SuffixTable::embedded().unwrap();
        let scan = scan_inputs(&[input.clone()], &suffixes).unwrap();
        assert_eq!(scan.groups.len(), 1, "mixed suffixes must form ONE group");
        let group = &scan.groups[0];
        let mut slots = group.slots.keys().cloned().collect::<Vec<_>>();
        slots.sort();
        assert_eq!(slots, vec!["ao", "diffuse", "normal", "roughness"]);

        let cancel = AtomicBool::new(false);
        let report =
            process_scan_parallel(&scan, &TextureSettings::default(), &output, &cancel, |_| {})
                .expect("processing succeeds");
        assert!(report.failed.is_empty(), "no group should fail: {:?}", report.failed);

        let produced = std::fs::read_dir(&output)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(
            produced.iter().any(|n| n.eq_ignore_ascii_case("Mat_diff.tif")),
            "diffuse TIF missing: {produced:?}"
        );
        assert!(
            produced.iter().any(|n| n.eq_ignore_ascii_case("Mat_ddna.tif")),
            "normal ddna TIF missing: {produced:?}"
        );

        std::fs::remove_dir_all(&root).ok();
    }

    /// Anchor 2 (T-015): a mixed input directory — a real PNG texture group, an
    /// EXR texture group and one `.hdr` env map. Only the `.hdr` is staged; the
    /// EXR textures go through the TIF pipeline like PNG and never become `.hdr`.
    #[test]
    fn mixed_png_hdr_exr_dir_stages_only_hdr_and_exr_uses_tif_pipeline() {
        use std::io::BufWriter;

        use image::codecs::{hdr::HdrEncoder, openexr::OpenExrEncoder};
        use image::{ColorType, ExtendedColorType, ImageEncoder, ImageFormat, Rgb};

        use crate::{scan_inputs, SuffixTable};

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir()
            .join(format!("texproc-t015-mixed-{}-{nonce}", std::process::id()));
        let input = root.join("in");
        let output = root.join("out");
        std::fs::create_dir_all(&input).unwrap();

        // A real PNG texture group (diffuse + normal).
        for name in ["Wall_diff.png", "Wall_normal.png"] {
            image::save_buffer_with_format(
                input.join(name),
                &[10, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120],
                2,
                2,
                ColorType::Rgb8,
                ImageFormat::Png,
            )
            .unwrap();
        }
        // One .hdr env map (Radiance).
        HdrEncoder::new(BufWriter::new(
            std::fs::File::create(input.join("Sky.hdr")).unwrap(),
        ))
        .encode(&vec![Rgb([2.0f32, 1.0, 0.5]); 4], 2, 2)
        .unwrap();
        // An EXR texture group (diffuse + normal) — ordinary textures, not env maps.
        let exr_bytes = [0.5f32, 1.0, 2.0]
            .iter()
            .cycle()
            .take(12)
            .flat_map(|s| s.to_ne_bytes())
            .collect::<Vec<_>>();
        for name in ["Env_diff.exr", "Env_normal.exr"] {
            OpenExrEncoder::new(BufWriter::new(std::fs::File::create(input.join(name)).unwrap()))
                .write_image(&exr_bytes, 2, 2, ExtendedColorType::Rgb32F)
                .unwrap();
        }

        let suffixes = SuffixTable::embedded().unwrap();
        let scan = scan_inputs(&[input.clone()], &suffixes).unwrap();
        // Exit-3 gate is clear: the hdr passthrough group does not block.
        assert_eq!(scan.unknown_only_groups().count(), 0, "passthrough must not block");

        let cancel = AtomicBool::new(false);
        let report =
            process_scan_parallel(&scan, &TextureSettings::default(), &output, &cancel, |_| {})
                .expect("processing succeeds");
        assert!(report.failed.is_empty(), "no group should fail: {:?}", report.failed);

        let names = |dir: &Path| {
            std::fs::read_dir(dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        let produced = names(&output);
        // Only the .hdr is staged; EXR never becomes a staged .hdr.
        assert!(produced.contains(&"Sky.hdr".to_owned()), "Sky.hdr missing: {produced:?}");
        assert!(
            !produced.iter().any(|n| n.starts_with("Env") && n.ends_with(".hdr")),
            "EXR must not be staged as .hdr: {produced:?}"
        );
        // The EXR group emits TIFs exactly like PNG.
        assert!(
            produced.iter().any(|n| n.eq_ignore_ascii_case("Env_diff.tif")),
            "Env_diff.tif missing: {produced:?}"
        );
        assert!(
            produced.iter().any(|n| n.eq_ignore_ascii_case("Env_ddn.tif")),
            "Env_ddn.tif missing: {produced:?}"
        );
        // The PNG group still emits TIFs.
        assert!(
            produced.iter().any(|n| n.eq_ignore_ascii_case("Wall_diff.tif")),
            "Wall_diff.tif missing: {produced:?}"
        );
        // No fallback spec TIF for the pure env-map groups.
        assert!(
            !produced.iter().any(|n| n.starts_with("Sky") && n.ends_with(".tif")),
            "env map must not emit a TIF: {produced:?}"
        );
        // Source files are untouched (both hdr and exr still present).
        assert!(input.join("Sky.hdr").is_file());
        assert!(input.join("Env_diff.exr").is_file());

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_panicking_group_is_recorded_as_failed_and_the_batch_continues() {
        // Two groups: the first decodes a nonexistent file (Err), the second is
        // empty (produces only a fallback spec). Neither aborts the batch, and
        // both outcomes are reported.
        let output = std::env::temp_dir().join(format!(
            "texproc-batch-fail-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let bad = group(
            "broken",
            vec![("diffuse", entry("does-not-exist", 8, 8, 3))],
        );
        let mut panicking = group("__panic_for_test__", Vec::new());
        panicking.key = "boom".to_owned();
        let ok = ScanGroup {
            key: "empty".to_owned(),
            base_name: "empty".to_owned(),
            slots: BTreeMap::new(),
            unknown: Vec::new(),
            diagnostics: Vec::new(),
            routing: Default::default(),
        };
        let scan = ScanResult {
            version: 1,
            groups: vec![bad, panicking, ok],
            diagnostics: Vec::new(),
        };
        let cancel = AtomicBool::new(false);
        let report =
            process_scan_parallel(&scan, &TextureSettings::default(), &output, &cancel, |_| {})
                .expect("batch itself does not error");
        // Both the erroring group and the panicking group are recorded; the
        // clean group still completes.
        assert_eq!(report.failed.len(), 2);
        assert!(report.failed.iter().any(|f| f.base_name == "broken"));
        let panicked = report
            .failed
            .iter()
            .find(|f| f.base_name == "__panic_for_test__")
            .expect("panicking group recorded");
        assert!(panicked.message.contains("injected test panic"));
        assert_eq!(report.groups.len(), 1);
        assert_eq!(report.groups[0].base_name, "empty");
        let _ = std::fs::remove_dir_all(&output);
    }
}
