//! T-019 node window: patch one group's output slots by wiring source ports
//! (left) to output ports (right). Only wiring — no operation nodes. Two fixed
//! columns drawn with the painter; no node-graph dependency.

use std::collections::BTreeMap;

use eframe::egui::{
    self, epaint::CubicBezierShape, Align2, Color32, CursorIcon, FontId, Id, Pos2, Rect, Sense,
    Shape, Stroke, StrokeKind, Vec2,
};
use texproc::{ChannelRef, Route, Routing, ScanGroup, TargetSlot, TextureSettings};
use texproc_gui::patch::{self, OutputKind, Wire, TARGET_NODES};

use crate::i18n::{fill, Strings};

const LEFT_W: f32 = 230.0;
const RIGHT_W: f32 = 300.0;
const HEADER_H: f32 = 22.0;
const PORT_H: f32 = 20.0;
const NODE_GAP: f32 = 10.0;
const SECTION_H: f32 = 22.0;
const PORT_R: f32 = 5.0;
const MIN_CANVAS_W: f32 = 720.0;

const USER_COLOR: Color32 = Color32::from_rgb(230, 190, 60);
const GLOBAL_COLOR: Color32 = Color32::from_rgb(110, 160, 235);
const MISSING_COLOR: Color32 = Color32::from_rgb(220, 95, 80);

/// What the caller must do after a frame of the window.
pub enum PatchAction {
    /// Commit this routing to the group and close.
    Commit(Routing),
    /// Close without committing.
    Cancel,
    /// Give every group this routing (the window stays open).
    ApplyAll(Routing),
    SavePreset(String, Routing),
    DeletePreset(String),
}

pub struct PatchWindow {
    /// The group being patched, found again by key each frame (a re-scan
    /// may reorder groups).
    pub group_key: String,
    draft: Routing,
    drag_from: Option<ChannelRef>,
    preset_name: String,
}

impl PatchWindow {
    pub fn open(group: &ScanGroup) -> Self {
        Self {
            group_key: group.key.clone(),
            draft: group.routing.clone(),
            drag_from: None,
            preset_name: String::new(),
        }
    }

    pub fn show(
        &mut self,
        context: &egui::Context,
        t: &Strings,
        group: &ScanGroup,
        settings: &TextureSettings,
        presets: &BTreeMap<String, Routing>,
    ) -> Vec<PatchAction> {
        let mut actions = Vec::new();
        let mut open = true;
        egui::Window::new(fill(t.patch_window_title, &[&group.base_name]))
            .id(Id::new("t019_patch_window"))
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_size([MIN_CANVAS_W + 40.0, 560.0])
            .show(context, |ui| {
                ui.weak(t.patch_help);
                ui.add_space(4.0);
                egui::ScrollArea::both()
                    .id_salt("t019_patch_canvas")
                    .max_height(ui.available_height() - 64.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| self.canvas(ui, t, group, settings));
                ui.separator();
                self.footer(ui, t, presets, &mut actions);
            });
        if !open {
            actions.push(PatchAction::Cancel);
        }
        actions
    }

    fn footer(
        &mut self,
        ui: &mut egui::Ui,
        t: &Strings,
        presets: &BTreeMap<String, Routing>,
        actions: &mut Vec<PatchAction>,
    ) {
        ui.horizontal(|ui| {
            if ui.button(t.patch_reset_all).clicked() {
                self.draft = Routing::default();
            }
            egui::ComboBox::from_id_salt("t019_preset_apply")
                .selected_text(t.patch_preset_apply)
                .show_ui(ui, |ui| {
                    for (name, routing) in presets {
                        if ui.selectable_label(false, name).clicked() {
                            self.draft = routing.clone();
                            self.preset_name = name.clone();
                        }
                    }
                });
            ui.add(
                egui::TextEdit::singleline(&mut self.preset_name)
                    .desired_width(120.0)
                    .hint_text(t.patch_preset_name_hint),
            );
            let name = self.preset_name.trim().to_owned();
            if ui
                .add_enabled(!name.is_empty(), egui::Button::new(t.patch_preset_save))
                .clicked()
            {
                actions.push(PatchAction::SavePreset(name.clone(), self.draft.clone()));
            }
            if ui
                .add_enabled(
                    presets.contains_key(&name),
                    egui::Button::new(t.patch_preset_delete),
                )
                .clicked()
            {
                actions.push(PatchAction::DeletePreset(name));
            }
        });
        ui.horizontal(|ui| {
            if ui.button(t.patch_apply_all).clicked() {
                actions.push(PatchAction::ApplyAll(self.draft.clone()));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button(t.patch_cancel).clicked() {
                    actions.push(PatchAction::Cancel);
                }
                if ui.button(t.patch_ok).clicked() {
                    actions.push(PatchAction::Commit(self.draft.clone()));
                }
            });
        });
    }

    fn canvas(
        &mut self,
        ui: &mut egui::Ui,
        t: &Strings,
        group: &ScanGroup,
        settings: &TextureSettings,
    ) {
        let process_metallic = settings.process_metallic;
        let nodes = patch::source_nodes(group, process_metallic);
        let text_color = ui.visuals().text_color();
        let weak = ui.visuals().weak_text_color();
        let node_fill = ui.visuals().extreme_bg_color;
        let node_stroke = Stroke::new(1.0_f32, weak);
        let default_wire = Stroke::new(1.8_f32, text_color.gamma_multiply(0.75));
        let body = FontId::proportional(13.0);
        let small = FontId::proportional(11.0);

        // Heights first, so the painter area is known before drawing.
        let left_h = SECTION_H
            + nodes
                .iter()
                .map(|node| HEADER_H + PORT_H * node.ports.len() as f32 + NODE_GAP)
                .sum::<f32>()
            + if nodes.iter().any(|node| node.intermediate) {
                SECTION_H
            } else {
                0.0
            };
        let right_h = SECTION_H
            + TARGET_NODES
                .iter()
                .map(|node| HEADER_H + PORT_H * node.slots.len() as f32 + NODE_GAP)
                .sum::<f32>();
        let width = ui.available_width().max(MIN_CANVAS_W);
        let (response, painter) =
            ui.allocate_painter(Vec2::new(width, left_h.max(right_h)), Sense::hover());
        let origin = response.rect.min;
        let left_x = origin.x + 4.0;
        let right_x = origin.x + width - RIGHT_W - 4.0;

        painter.text(
            Pos2::new(left_x, origin.y + 4.0),
            Align2::LEFT_TOP,
            t.patch_sources_heading,
            body.clone(),
            weak,
        );
        painter.text(
            Pos2::new(right_x, origin.y + 4.0),
            Align2::LEFT_TOP,
            t.patch_targets_heading,
            body.clone(),
            weak,
        );

        // Left column: source nodes and their port centres.
        let mut source_ports: Vec<(ChannelRef, Pos2)> = Vec::new();
        let mut y = origin.y + SECTION_H;
        let mut intermediate_heading_drawn = false;
        for node in &nodes {
            if node.intermediate && !intermediate_heading_drawn {
                intermediate_heading_drawn = true;
                painter.text(
                    Pos2::new(left_x, y + 4.0),
                    Align2::LEFT_TOP,
                    t.patch_intermediate_heading,
                    small.clone(),
                    weak,
                );
                y += SECTION_H;
            }
            let height = HEADER_H + PORT_H * node.ports.len() as f32;
            let rect = Rect::from_min_size(Pos2::new(left_x, y), Vec2::new(LEFT_W, height));
            painter.rect_filled(rect, 5.0, node_fill);
            if node.intermediate {
                dashed_rect(&painter, rect, node_stroke);
            } else {
                painter.rect_stroke(rect, 5.0, node_stroke, StrokeKind::Inside);
            }
            painter.text(
                Pos2::new(rect.left() + 8.0, y + 4.0),
                Align2::LEFT_TOP,
                truncate(&node.title, 30),
                body.clone(),
                text_color,
            );
            for (index, port) in node.ports.iter().enumerate() {
                let center = Pos2::new(rect.right(), y + HEADER_H + PORT_H * (index as f32 + 0.5));
                painter.text(
                    Pos2::new(center.x - 12.0, center.y),
                    Align2::RIGHT_CENTER,
                    port.label,
                    small.clone(),
                    text_color,
                );
                source_ports.push((port.reference, center));
            }
            y += height + NODE_GAP;
        }

        // Right column: output nodes; resolve every slot's wire.
        let mut target_ports: Vec<(TargetSlot, Pos2, Wire)> = Vec::new();
        let mut y = origin.y + SECTION_H;
        for node in &TARGET_NODES {
            let enabled = output_enabled(settings, node.output);
            let height = HEADER_H + PORT_H * node.slots.len() as f32;
            let rect = Rect::from_min_size(Pos2::new(right_x, y), Vec2::new(RIGHT_W, height));
            painter.rect_filled(rect, 5.0, node_fill);
            painter.rect_stroke(rect, 5.0, node_stroke, StrokeKind::Inside);
            painter.text(
                Pos2::new(rect.left() + 14.0, y + 4.0),
                Align2::LEFT_TOP,
                node.title,
                body.clone(),
                text_color,
            );
            if !enabled {
                painter.text(
                    Pos2::new(rect.right() - 8.0, y + 5.0),
                    Align2::RIGHT_TOP,
                    t.patch_output_off,
                    small.clone(),
                    weak,
                );
            }
            for (index, (slot, label)) in node.slots.iter().enumerate() {
                let center = Pos2::new(rect.left(), y + HEADER_H + PORT_H * (index as f32 + 0.5));
                painter.text(
                    Pos2::new(center.x + 14.0, center.y),
                    Align2::LEFT_CENTER,
                    *label,
                    small.clone(),
                    text_color,
                );
                let wire = patch::wire(
                    group,
                    &settings.routing,
                    &self.draft,
                    *slot,
                    process_metallic,
                );
                if let Some((hint, color)) = slot_hint(t, *slot, wire, weak) {
                    painter.text(
                        Pos2::new(center.x + 52.0, center.y),
                        Align2::LEFT_CENTER,
                        truncate(&hint, 40),
                        small.clone(),
                        color,
                    );
                }
                target_ports.push((*slot, center, wire));
            }
            y += height + NODE_GAP;
        }

        // Wires behind the ports.
        for (_, target, wire) in &target_ports {
            let Some(reference) = wire.connected() else {
                continue;
            };
            let Some((_, source)) = source_ports.iter().find(|(port, _)| *port == reference) else {
                continue;
            };
            let stroke = match wire {
                Wire::User { group: true, .. } => Stroke::new(2.5_f32, USER_COLOR),
                Wire::User { group: false, .. } => Stroke::new(2.2_f32, GLOBAL_COLOR),
                _ => default_wire,
            };
            painter.add(bezier(*source, *target, stroke));
        }

        // Source ports: drag to start a wire.
        for (reference, center) in &source_ports {
            let rect = Rect::from_center_size(*center, Vec2::splat(PORT_R * 3.0));
            let port = ui
                .interact(rect, ui.id().with(("t019_src", *reference)), Sense::drag())
                .on_hover_cursor(CursorIcon::Grab)
                .on_hover_text(reference.to_string());
            if port.drag_started() {
                self.drag_from = Some(*reference);
            }
            let hovered = port.hovered() || self.drag_from == Some(*reference);
            painter.circle_filled(
                *center,
                if hovered { PORT_R + 1.5 } else { PORT_R },
                text_color,
            );
        }

        // Target ports: drop target + right-click menu.
        for (slot, center, wire) in &target_ports {
            let rect = Rect::from_center_size(*center, Vec2::splat(PORT_R * 3.0));
            let port = ui.interact(rect, ui.id().with(("t019_dst", *slot)), Sense::click());
            port.context_menu(|ui| {
                if ui.button(t.patch_menu_restore).clicked() {
                    self.draft.reset(*slot);
                    ui.close();
                }
                if ui.button(t.patch_menu_disable).clicked() {
                    self.draft.set(*slot, Route::Disabled);
                    ui.close();
                }
            });
            let color = match wire {
                Wire::UserMissing { .. } => MISSING_COLOR,
                Wire::User { group: true, .. } | Wire::Disabled { group: true } => USER_COLOR,
                _ => text_color,
            };
            let hot = self.drag_from.is_some() && port.hovered();
            painter.circle_filled(*center, if hot { PORT_R + 2.0 } else { PORT_R }, color);
        }

        // Live wire while dragging; drop onto a target port to connect.
        if let Some(reference) = self.drag_from {
            let pointer = ui.input(|input| input.pointer.latest_pos());
            if let (Some(pointer), Some((_, source))) = (
                pointer,
                source_ports.iter().find(|(port, _)| *port == reference),
            ) {
                painter.add(bezier(*source, pointer, Stroke::new(2.5_f32, USER_COLOR)));
            }
            if ui.input(|input| input.pointer.any_released()) {
                if let Some(pointer) = pointer {
                    if let Some((slot, _, _)) = target_ports.iter().find(|(_, center, _)| {
                        Rect::from_center_size(*center, Vec2::splat(PORT_R * 5.0)).contains(pointer)
                    }) {
                        self.draft.set(*slot, Route::From(reference));
                    }
                }
                self.drag_from = None;
            }
        }
    }
}

/// The grey/red note beside an output port, if any.
fn slot_hint(
    t: &Strings,
    slot: TargetSlot,
    wire: Wire,
    weak: Color32,
) -> Option<(String, Color32)> {
    match wire {
        Wire::Default(_) => None,
        Wire::DefaultMissing(first) => {
            Some((fill(t.patch_default_missing, &[&first.to_string()]), weak))
        }
        Wire::UserMissing { reference, .. } => Some((
            fill(t.patch_user_missing, &[&reference.to_string()]),
            MISSING_COLOR,
        )),
        Wire::Disabled { group } => Some((
            if group {
                t.patch_disabled.to_owned()
            } else {
                format!("{} · {}", t.patch_disabled, t.patch_global_hint)
            },
            weak,
        )),
        Wire::User { reference, group } => {
            if patch::is_data_into_color(slot, &reference) {
                Some(("⚠ ".to_owned() + t.patch_data_color_hint, USER_COLOR))
            } else if !group {
                Some((t.patch_global_hint.to_owned(), GLOBAL_COLOR))
            } else {
                None
            }
        }
    }
}

fn output_enabled(settings: &TextureSettings, output: OutputKind) -> bool {
    let types = settings.texture_types;
    match output {
        OutputKind::Diff => types.diff,
        OutputKind::Spec => types.spec,
        OutputKind::Ddna => types.ddna,
        OutputKind::Displ => types.displ,
        OutputKind::Emissive => types.emissive,
        OutputKind::Sss => types.sss,
    }
}

fn bezier(from: Pos2, to: Pos2, stroke: Stroke) -> CubicBezierShape {
    let pull = ((to.x - from.x).abs() * 0.5).max(40.0);
    CubicBezierShape::from_points_stroke(
        [
            from,
            Pos2::new(from.x + pull, from.y),
            Pos2::new(to.x - pull, to.y),
            to,
        ],
        false,
        Color32::TRANSPARENT,
        stroke,
    )
}

fn dashed_rect(painter: &egui::Painter, rect: Rect, stroke: Stroke) {
    let corners = [
        rect.left_top(),
        rect.right_top(),
        rect.right_bottom(),
        rect.left_bottom(),
        rect.left_top(),
    ];
    painter.extend(Shape::dashed_line(&corners, stroke, 4.0, 3.0));
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_owned()
    } else {
        text.chars()
            .take(max_chars.saturating_sub(1))
            .collect::<String>()
            + "…"
    }
}
