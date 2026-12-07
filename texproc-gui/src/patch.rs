//! T-019 patch (channel routing) model behind the node window: which source
//! nodes and ports a group shows, and what each target port is wired to.
//! Pure data, no egui, so it is unit-testable; `patch_window.rs` draws it.

use texproc::{
    Channel, ChannelRef, IntermediateSlot, Pool, Route, Routing, ScanGroup, SourceSlot, TargetSlot,
};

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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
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
