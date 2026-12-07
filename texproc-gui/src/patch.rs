//! T-019 patch (channel routing) model behind the node window: which source
//! nodes and ports a group shows, and what each target port is wired to.
//! Pure data, no egui, so it is unit-testable; `patch_window.rs` draws it.

use texproc::{
    process_stage1, process_stage2, Channel, ChannelRef, IntermediateSlot, OutputResolution,
    PlanarImage, Pool, Route, Routing, ScanGroup, SourceSlot, SourceTextures, TargetSlot,
    TextureGroup, TextureSettings,
};

/// Preview resolution of the node window (longest side, never enlarged).
pub const PREVIEW_SIZE: u32 = 256;

/// A node the preview pane can show.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PreviewNode {
    Source(SourceSlot),
    Intermediate(IntermediateSlot),
    Output(OutputKind),
}

/// The six fixed preview views.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PreviewView {
    Rgb,
    Rgba,
    R,
    G,
    B,
    A,
}

impl PreviewView {
    pub const ALL: [PreviewView; 6] = [
        PreviewView::Rgb,
        PreviewView::Rgba,
        PreviewView::R,
        PreviewView::G,
        PreviewView::B,
        PreviewView::A,
    ];

    pub fn label(self) -> &'static str {
        match self {
            PreviewView::Rgb => "RGB",
            PreviewView::Rgba => "RGBA",
            PreviewView::R => "R",
            PreviewView::G => "G",
            PreviewView::B => "B",
            PreviewView::A => "A",
        }
    }
}

/// Run Stage 1 + Stage 2 in memory on (already downscaled) preview sources
/// with the draft patch laid over the global one. Nothing is written.
pub fn compute_preview(
    base_name: &str,
    sources: &SourceTextures,
    settings: &TextureSettings,
    draft: &Routing,
) -> Result<TextureGroup, String> {
    let settings = TextureSettings {
        routing: settings.routing.overlaid(draft),
        // Sources are already at preview size; keep them as they are.
        output_resolution: OutputResolution::Original,
        ..settings.clone()
    };
    let mut group = TextureGroup {
        base_name: base_name.to_owned(),
        sources: sources.clone(),
        ..TextureGroup::default()
    };
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        process_stage1(&mut group, &settings.intermediate_settings())?;
        process_stage2(&mut group, &settings)
    }))
    .map_err(|_| "preview processing panicked".to_owned())?
    .map_err(|error| error.to_string())?;
    Ok(group)
}

/// The image a preview node shows in a computed preview group.
pub fn node_image(group: &TextureGroup, node: PreviewNode) -> Option<&PlanarImage> {
    match node {
        PreviewNode::Source(slot) => ChannelRef::source(slot, None).image(group),
        PreviewNode::Intermediate(slot) => ChannelRef::intermediate(slot, None).image(group),
        PreviewNode::Output(kind) => {
            let output = &group.output;
            match kind {
                OutputKind::Diff => output.diff.as_ref(),
                OutputKind::Spec => output.spec.as_ref(),
                OutputKind::Ddna => output.ddna.as_ref(),
                OutputKind::Displ => output.displ.as_ref(),
                OutputKind::Emissive => output.emissive.as_ref(),
                OutputKind::Sss => output.sss.as_ref(),
            }
            .map(|item| &item.image)
        }
    }
}

/// Opaque RGBA8 pixels of one view, or `None` when the image has no such
/// channel (e.g. `A` of an RGB image). `RGBA` is composited over a
/// checkerboard so transparency is visible; without alpha it equals `RGB`.
pub fn view_pixels(image: &PlanarImage, view: PreviewView) -> Option<Vec<u8>> {
    let channels = image.channels();
    let byte = |value: f32| (value.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    let plane = |channel: Channel| {
        channel
            .plane_index(channels)
            .map(|index| &image.planes[index])
    };
    let width = image.width as usize;
    let mut pixels = Vec::with_capacity(image.pixel_count() * 4);
    match view {
        PreviewView::Rgb | PreviewView::Rgba => {
            let (r, g, b) = (plane(Channel::R)?, plane(Channel::G)?, plane(Channel::B)?);
            let alpha = if view == PreviewView::Rgba {
                plane(Channel::A)
            } else {
                None
            };
            for index in 0..image.pixel_count() {
                let (x, y) = (index % width, index / width);
                let checker = if (x / 16 + y / 16) % 2 == 0 {
                    0.8
                } else {
                    0.55
                };
                let mix = |value: f32| match alpha {
                    Some(alpha) => value * alpha[index] + checker * (1.0 - alpha[index]),
                    None => value,
                };
                pixels.extend([
                    byte(mix(r[index])),
                    byte(mix(g[index])),
                    byte(mix(b[index])),
                    255,
                ]);
            }
        }
        PreviewView::R | PreviewView::G | PreviewView::B | PreviewView::A => {
            let channel = match view {
                PreviewView::R => Channel::R,
                PreviewView::G => Channel::G,
                PreviewView::B => Channel::B,
                _ => Channel::A,
            };
            for &value in plane(channel)? {
                let value = byte(value);
                pixels.extend([value, value, value, 255]);
            }
        }
    }
    Some(pixels)
}

/// One connectable output port on a source node.
#[derive(Clone, Debug, PartialEq)]
pub struct SourcePort {
    /// Technical label (`RGB`, `R`, `Gray`…), never translated.
    pub label: &'static str,
    pub reference: ChannelRef,
}

/// A node in the left (source) column.
#[derive(Clone, Debug, PartialEq)]
pub struct SourceNode {
    pub title: String,
    /// What clicking the node previews.
    pub node: PreviewNode,
    /// Stage 1 intermediate (drawn with a dashed outline, listed last).
    pub intermediate: bool,
    pub ports: Vec<SourcePort>,
}

/// A node in the right (target) column: one CE output with its slots.
pub struct TargetNode {
    /// ce-schema suffix shown as the title (`_diff`, `_spec`…).
    pub title: &'static str,
    /// Which `texture_types` output this node belongs to.
    pub output: OutputKind,
    pub slots: &'static [(TargetSlot, &'static str)],
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum OutputKind {
    Diff,
    Spec,
    Ddna,
    Displ,
    Emissive,
    Sss,
}

pub const TARGET_NODES: [TargetNode; 6] = [
    TargetNode {
        title: "_diff",
        output: OutputKind::Diff,
        slots: &[(TargetSlot::DiffRgb, "RGB"), (TargetSlot::DiffA, "A")],
    },
    TargetNode {
        title: "_spec",
        output: OutputKind::Spec,
        slots: &[(TargetSlot::SpecRgb, "RGB")],
    },
    TargetNode {
        title: "_ddna",
        output: OutputKind::Ddna,
        slots: &[(TargetSlot::DdnaRgb, "RGB"), (TargetSlot::DdnaA, "A")],
    },
    TargetNode {
        title: "_displ",
        output: OutputKind::Displ,
        slots: &[(TargetSlot::Displ, "Gray")],
    },
    TargetNode {
        title: "_em",
        output: OutputKind::Emissive,
        slots: &[(TargetSlot::EmissiveRgb, "RGB")],
    },
    TargetNode {
        title: "_sss",
        output: OutputKind::Sss,
        slots: &[(TargetSlot::SssRgb, "RGB")],
    },
];

/// What a target port shows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Wire {
    /// Default patch, source present.
    Default(ChannelRef),
    /// Override. `group` = this group's own override (else the global one).
    User { reference: ChannelRef, group: bool },
    /// Override whose source this group does not have.
    UserMissing { reference: ChannelRef, group: bool },
    /// Explicit `none`.
    Disabled { group: bool },
    /// No default source in this group; carries the first default for the hint.
    DefaultMissing(ChannelRef),
}

impl Wire {
    /// The source port the wire is drawn from, if any.
    pub fn connected(self) -> Option<ChannelRef> {
        match self {
            Wire::Default(reference) | Wire::User { reference, .. } => Some(reference),
            _ => None,
        }
    }
}

/// Source and intermediate nodes for `group`, in display order: source files
/// (scan slot order), then the intermediates Stage 1 can produce from them.
pub fn source_nodes(group: &ScanGroup, process_metallic: bool) -> Vec<SourceNode> {
    let mut nodes = Vec::new();
    for slot in SourceSlot::ALL {
        let Some(entry) = group.slots.get(slot.key()) else {
            continue;
        };
        // The loader reduces an alpha source to one plane; expose only that.
        let channels = if slot == SourceSlot::Alpha {
            1
        } else {
            entry
                .header
                .as_ref()
                .map_or(3, |header| header.channels.max(1))
        };
        let whole = match channels {
            1 => "Gray",
            2 => "Gray+A",
            3 => "RGB",
            _ => "RGBA",
        };
        let mut ports = vec![SourcePort {
            label: whole,
            reference: ChannelRef::source(slot, None),
        }];
        let singles: &[Channel] = match channels {
            1 => &[],
            2 => &[Channel::A],
            3 => &[Channel::R, Channel::G, Channel::B],
            _ => &Channel::ALL,
        };
        ports.extend(singles.iter().map(|&channel| SourcePort {
            label: channel_label(channel),
            reference: ChannelRef::source(slot, Some(channel)),
        }));
        nodes.push(SourceNode {
            title: entry.filename.clone(),
            node: PreviewNode::Source(slot),
            intermediate: false,
            ports,
        });
    }
    for slot in IntermediateSlot::ALL {
        if !intermediate_available(group, slot, process_metallic) {
            continue;
        }
        let label = match slot {
            IntermediateSlot::Albedo | IntermediateSlot::Reflection | IntermediateSlot::Normal => {
                "RGB"
            }
            _ => "Gray",
        };
        nodes.push(SourceNode {
            title: slot.key().to_owned(),
            node: PreviewNode::Intermediate(slot),
            intermediate: true,
            ports: vec![SourcePort {
                label,
                reference: ChannelRef::intermediate(slot, None),
            }],
        });
    }
    nodes
}

fn channel_label(channel: Channel) -> &'static str {
    match channel {
        Channel::R => "R",
        Channel::G => "G",
        Channel::B => "B",
        Channel::A => "A",
    }
}

fn has(group: &ScanGroup, slot: SourceSlot) -> bool {
    group.slots.contains_key(slot.key())
}

/// Whether Stage 1 will (predictably) produce `slot` from this group's
/// sources. Predicted from which files exist, so opening the window never
/// decodes an image.
pub fn intermediate_available(
    group: &ScanGroup,
    slot: IntermediateSlot,
    process_metallic: bool,
) -> bool {
    use SourceSlot as S;
    let arm = has(group, S::Arm);
    match slot {
        IntermediateSlot::Albedo => has(group, S::Albedo) || has(group, S::Diffuse),
        IntermediateSlot::Reflection => {
            has(group, S::Specular)
                || (process_metallic && has(group, S::Diffuse) && (has(group, S::Metallic) || arm))
        }
        IntermediateSlot::Normal => {
            has(group, S::Normal) || has(group, S::Displacement) || has(group, S::Height)
        }
        IntermediateSlot::Glossiness => {
            has(group, S::Glossiness) || has(group, S::Roughness) || arm
        }
        IntermediateSlot::Height => has(group, S::Displacement) || has(group, S::Height),
        IntermediateSlot::Ao => has(group, S::Ao) || arm,
        IntermediateSlot::Roughness | IntermediateSlot::Metallic => arm,
    }
}

/// Whether `reference` can resolve in this group (file / predicted
/// intermediate present, channel within the file's channel count).
pub fn reference_available(
    group: &ScanGroup,
    reference: &ChannelRef,
    process_metallic: bool,
) -> bool {
    match reference.pool {
        Pool::Intermediate(slot) => {
            reference.channel.is_none() && intermediate_available(group, slot, process_metallic)
        }
        Pool::Source(slot) => {
            source_nodes(group, process_metallic)
                .iter()
                .flat_map(|node| &node.ports)
                .any(|port| port.reference == *reference)
                || (has(group, slot) && reference.channel.is_none())
        }
    }
}

/// What target `slot` is wired to, given the global routing and this group's
/// own overrides (group wins).
pub fn wire(
    group: &ScanGroup,
    global: &Routing,
    group_routing: &Routing,
    slot: TargetSlot,
    process_metallic: bool,
) -> Wire {
    let (route, is_group) = match group_routing.get(slot) {
        Some(route) => (Some(route), true),
        None => (global.get(slot), false),
    };
    match route {
        Some(Route::Disabled) => Wire::Disabled { group: is_group },
        Some(Route::From(reference)) => {
            if reference_available(group, &reference, process_metallic) {
                Wire::User {
                    reference,
                    group: is_group,
                }
            } else {
                Wire::UserMissing {
                    reference,
                    group: is_group,
                }
            }
        }
        None => slot
            .default_chain()
            .iter()
            .find(|reference| reference_available(group, reference, process_metallic))
            .map_or_else(
                || Wire::DefaultMissing(slot.default_chain()[0]),
                |reference| Wire::Default(*reference),
            ),
    }
}

/// True when a data map (normal/roughness/ARM…) is patched into a colour slot.
/// Routing copies samples verbatim, so the window shows a hint.
pub fn is_data_into_color(slot: TargetSlot, reference: &ChannelRef) -> bool {
    let color_slot = matches!(
        slot,
        TargetSlot::DiffRgb | TargetSlot::SpecRgb | TargetSlot::EmissiveRgb | TargetSlot::SssRgb
    );
    let data_source = match reference.pool {
        Pool::Source(source) => !matches!(
            source,
            SourceSlot::Diffuse
                | SourceSlot::Albedo
                | SourceSlot::Specular
                | SourceSlot::Emissive
                | SourceSlot::Sss
        ),
        Pool::Intermediate(intermediate) => !matches!(
            intermediate,
            IntermediateSlot::Albedo | IntermediateSlot::Reflection
        ),
    };
    color_slot && data_source
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use texproc::{grouping::HeaderRecord, ScanEntry};

    use super::*;

    fn entry(source_type: &str, channels: u8) -> ScanEntry {
        ScanEntry {
            path: format!("C:\\t\\Atlas_{source_type}.png"),
            filename: format!("Atlas_{source_type}.png"),
            source_type: source_type.to_owned(),
            base_name: "Atlas".to_owned(),
            header: Some(HeaderRecord {
                channels,
                bit_depth: 8,
                width: 4,
                height: 4,
            }),
            arm_order: None,
        }
    }

    fn group(slots: &[(&str, u8)]) -> ScanGroup {
        ScanGroup {
            key: "atlas".to_owned(),
            base_name: "Atlas".to_owned(),
            slots: slots
                .iter()
                .map(|(kind, channels)| ((*kind).to_owned(), entry(kind, *channels)))
                .collect::<BTreeMap<_, _>>(),
            unknown: Vec::new(),
            diagnostics: Vec::new(),
            routing: Routing::default(),
        }
    }

    fn reference(text: &str) -> ChannelRef {
        text.parse().unwrap()
    }

    #[test]
    fn source_nodes_list_files_then_predicted_intermediates() {
        let nodes = source_nodes(&group(&[("diffuse", 4), ("arm", 3), ("normal", 3)]), true);
        let titles = nodes
            .iter()
            .map(|node| node.title.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            titles,
            [
                "Atlas_diffuse.png",
                "Atlas_normal.png",
                "Atlas_arm.png",
                "albedo",
                "reflection",
                "normal",
                "glossiness",
                "ao",
                "roughness",
                "metallic",
            ]
        );
        let arm = &nodes[2];
        assert_eq!(
            arm.ports.iter().map(|port| port.label).collect::<Vec<_>>(),
            ["RGB", "R", "G", "B"]
        );
        assert!(nodes[3..]
            .iter()
            .all(|node| node.intermediate && node.ports.len() == 1));
    }

    #[test]
    fn opening_shows_the_default_patch_and_missing_defaults() {
        let atlas = group(&[("diffuse", 3), ("arm", 3), ("normal", 3)]);
        let none = Routing::default();
        let at = |slot| wire(&atlas, &none, &none, slot, true);
        assert_eq!(
            at(TargetSlot::DiffRgb),
            Wire::Default(reference("int.albedo"))
        );
        assert_eq!(
            at(TargetSlot::SpecRgb),
            Wire::Default(reference("int.reflection"))
        );
        assert_eq!(
            at(TargetSlot::DdnaA),
            Wire::Default(reference("int.glossiness"))
        );
        assert_eq!(
            at(TargetSlot::DiffA),
            Wire::DefaultMissing(reference("src.alpha"))
        );
        assert_eq!(
            at(TargetSlot::SssRgb),
            Wire::DefaultMissing(reference("src.sss"))
        );
        // Without metal conversion there is no reflection to wire.
        assert_eq!(
            wire(&atlas, &none, &none, TargetSlot::SpecRgb, false),
            Wire::DefaultMissing(reference("int.reflection"))
        );
    }

    #[test]
    fn group_override_wins_over_global_and_missing_sources_are_flagged() {
        let atlas = group(&[("diffuse", 3), ("arm", 3)]);
        let global =
            Routing::from_string_map([("diff.a", "src.arm.b"), ("sss.rgb", "src.emissive")])
                .unwrap();
        let own = Routing::from_string_map([("diff.a", "none")]).unwrap();
        assert_eq!(
            wire(&atlas, &global, &own, TargetSlot::DiffA, true),
            Wire::Disabled { group: true }
        );
        assert_eq!(
            wire(
                &atlas,
                &global,
                &Routing::default(),
                TargetSlot::DiffA,
                true
            ),
            Wire::User {
                reference: reference("src.arm.b"),
                group: false
            }
        );
        assert_eq!(
            wire(&atlas, &global, &own, TargetSlot::SssRgb, true),
            Wire::UserMissing {
                reference: reference("src.emissive"),
                group: false
            }
        );
        // ARM is 3-channel: its alpha port does not exist.
        assert!(!reference_available(&atlas, &reference("src.arm.a"), true));
    }

    #[test]
    fn preview_runs_the_pipeline_with_the_draft_patch() {
        let image = |planes: Vec<Vec<f32>>| PlanarImage::new(2, 1, planes).unwrap();
        let sources = SourceTextures {
            diffuse: Some(texproc::SourceImage::new(
                "Atlas_diffuse.png",
                image(vec![vec![0.8, 0.6], vec![0.4, 0.3], vec![0.2, 0.1]]),
            )),
            arm: Some(texproc::SourceImage::new(
                "Atlas_arm.png",
                image(vec![vec![1.0, 1.0], vec![0.5, 0.5], vec![0.25, 0.75]]),
            )),
            ..SourceTextures::default()
        };
        let settings = TextureSettings::default();
        let plain = compute_preview("Atlas", &sources, &settings, &Routing::default()).unwrap();
        assert_eq!(
            node_image(&plain, PreviewNode::Output(OutputKind::Diff))
                .unwrap()
                .channels(),
            3
        );

        let draft = Routing::from_string_map([("diff.a", "src.arm.b")]).unwrap();
        let patched = compute_preview("Atlas", &sources, &settings, &draft).unwrap();
        let diff = node_image(&patched, PreviewNode::Output(OutputKind::Diff)).unwrap();
        assert_eq!(diff.planes[3], vec![0.25, 0.75]);
        assert!(node_image(&patched, PreviewNode::Intermediate(IntermediateSlot::Ao)).is_some());
        assert!(node_image(&patched, PreviewNode::Output(OutputKind::Sss)).is_none());
    }

    #[test]
    fn view_pixels_split_channels_and_report_missing_ones() {
        let rgb = PlanarImage::new(1, 1, vec![vec![1.0], vec![0.5], vec![0.0]]).unwrap();
        assert_eq!(
            view_pixels(&rgb, PreviewView::Rgb).unwrap(),
            vec![255, 128, 0, 255]
        );
        assert_eq!(
            view_pixels(&rgb, PreviewView::Rgba).unwrap(),
            vec![255, 128, 0, 255]
        );
        assert_eq!(
            view_pixels(&rgb, PreviewView::G).unwrap(),
            vec![128, 128, 128, 255]
        );
        assert!(view_pixels(&rgb, PreviewView::A).is_none());

        let gray = PlanarImage::new(1, 1, vec![vec![0.2]]).unwrap();
        assert_eq!(
            view_pixels(&gray, PreviewView::Rgb).unwrap(),
            vec![51, 51, 51, 255]
        );

        // Fully transparent pixel shows the checkerboard, not the colour.
        let rgba =
            PlanarImage::new(1, 1, vec![vec![1.0], vec![0.0], vec![0.0], vec![0.0]]).unwrap();
        assert_eq!(
            view_pixels(&rgba, PreviewView::Rgba).unwrap(),
            vec![204, 204, 204, 255]
        );
        assert_eq!(
            view_pixels(&rgba, PreviewView::A).unwrap(),
            vec![0, 0, 0, 255]
        );
    }

    #[test]
    fn data_into_color_hint() {
        assert!(is_data_into_color(
            TargetSlot::DiffRgb,
            &reference("src.arm.r")
        ));
        assert!(!is_data_into_color(
            TargetSlot::DiffA,
            &reference("src.arm.b")
        ));
        assert!(!is_data_into_color(
            TargetSlot::SssRgb,
            &reference("int.reflection")
        ));
    }
}
