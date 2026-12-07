//! T-019 node window: patch one group's output slots by wiring source ports
//! (left) to output ports (right). Only wiring, no operation nodes. Two fixed
//! columns drawn with the painter (zoomable); no node-graph dependency.
//!
//! The right-hand pane previews the clicked node at 256 px: the group's
//! sources are decoded and shrunk once in the background, then Stage 1 + 2
//! re-run in memory whenever the draft patch or the settings change.

use std::{
    collections::BTreeMap,
    sync::mpsc::{self, Receiver, TryRecvError},
};

use eframe::egui::{
    self, epaint::CubicBezierShape, Align2, Color32, ColorImage, CursorIcon, FontId, Id, Pos2,
    Rect, Sense, Shape, Stroke, StrokeKind, TextureHandle, TextureOptions, Vec2,
};
use texproc::{
    ChannelRef, Route, Routing, ScanGroup, SourceTextures, TargetSlot, TextureGroup,
    TextureSettings,
};
use texproc_gui::patch::{
    self, OutputKind, PreviewNode, PreviewView, Wire, PREVIEW_SIZE, TARGET_NODES,
};

use crate::i18n::{fill, Strings};

// Canvas geometry at zoom 1.0; everything is multiplied by the zoom.
const LEFT_W: f32 = 230.0;
const RIGHT_W: f32 = 300.0;
const HEADER_H: f32 = 22.0;
const PORT_H: f32 = 20.0;
const NODE_GAP: f32 = 10.0;
const SECTION_H: f32 = 22.0;
const PORT_R: f32 = 5.0;
const COLUMN_GAP: f32 = 110.0;
const ZOOM_MIN: f32 = 0.5;
const ZOOM_MAX: f32 = 2.0;

const PREVIEW_PANE_W: f32 = 290.0;
const PREVIEW_BIG: f32 = 256.0;
const THUMB: f32 = 40.0;

const USER_COLOR: Color32 = Color32::from_rgb(230, 190, 60);
const GLOBAL_COLOR: Color32 = Color32::from_rgb(110, 160, 235);
const MISSING_COLOR: Color32 = Color32::from_rgb(220, 95, 80);
const SELECTED_COLOR: Color32 = Color32::from_rgb(90, 200, 140);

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

type LoadResult = (SourceTextures, Vec<String>);

pub struct PatchWindow {
    /// The group being patched, found again by key each frame (a re-scan
    /// may reorder groups).
    pub group_key: String,
    draft: Routing,
    drag_from: Option<ChannelRef>,
    preset_name: String,
    zoom: f32,
    // Preview state.
    selected: Option<PreviewNode>,
    view: PreviewView,
    loader: Option<Receiver<LoadResult>>,
    sources: Option<SourceTextures>,
    load_failures: Vec<String>,
    /// Inputs of the current `preview`; recomputed when they change.
    preview_inputs: Option<(Routing, TextureSettings)>,
    preview: Option<Result<TextureGroup, String>>,
    preview_revision: u64,
    textures: Vec<(PreviewView, Option<TextureHandle>)>,
    textures_key: Option<(PreviewNode, u64)>,
}

impl PatchWindow {
    pub fn open(context: &egui::Context, group: &ScanGroup) -> Self {
        let (sender, receiver) = mpsc::channel();
        let scan_group = group.clone();
        let repaint = context.clone();
        std::thread::spawn(move || {
            let loaded = texproc::load_preview_sources(&scan_group, PREVIEW_SIZE);
            let _ = sender.send(loaded);
            repaint.request_repaint();
        });
        Self {
            group_key: group.key.clone(),
            draft: group.routing.clone(),
            drag_from: None,
            preset_name: String::new(),
            zoom: 1.0,
            selected: None,
            view: PreviewView::Rgb,
            loader: Some(receiver),
            sources: None,
            load_failures: Vec::new(),
            preview_inputs: None,
            preview: None,
            preview_revision: 0,
            textures: Vec::new(),
            textures_key: None,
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
        self.poll_loader();
        self.refresh_preview(context, group, settings);

        let mut actions = Vec::new();
        let mut open = true;
        let title = fill(t.patch_window_title, &[&group.base_name]);
        // A real OS window (its own viewport): movable outside the main
        // window, resizable and maximizable, so it also fits small desktops.
        let builder = egui::ViewportBuilder::default()
            .with_title(title.clone())
            .with_inner_size([1000.0, 620.0])
            .with_min_inner_size([560.0, 360.0]);
        context.show_viewport_immediate(
            egui::ViewportId::from_hash_of("t019_patch_viewport"),
            builder,
            |viewport, class| {
                if class == egui::ViewportClass::Embedded {
                    // Backend without multi-window support: in-app window.
                    egui::Window::new(title.clone())
                        .id(Id::new("t019_patch_window"))
                        .open(&mut open)
                        .collapsible(false)
                        .resizable(true)
                        .default_size([1000.0, 620.0])
                        .show(viewport, |ui| {
                            self.contents(ui, t, group, settings, presets, &mut actions)
                        });
                } else {
                    egui::CentralPanel::default().show(viewport, |ui| {
                        self.contents(ui, t, group, settings, presets, &mut actions)
                    });
                    if viewport.input(|input| input.viewport().close_requested()) {
                        open = false;
                    }
                }
            },
        );
        if !open {
            actions.push(PatchAction::Cancel);
        }
        actions
    }

    fn contents(
        &mut self,
        ui: &mut egui::Ui,
        t: &Strings,
        group: &ScanGroup,
        settings: &TextureSettings,
        presets: &BTreeMap<String, Routing>,
        actions: &mut Vec<PatchAction>,
    ) {
        egui::TopBottomPanel::bottom("t019_patch_footer")
            .show_inside(ui, |ui| self.footer(ui, t, presets, actions));
        egui::SidePanel::right("t019_patch_preview")
            .resizable(false)
            .exact_width(PREVIEW_PANE_W)
            .show_inside(ui, |ui| {
                // Scrolls on short windows instead of clipping the thumbnails.
                egui::ScrollArea::vertical()
                    .id_salt("t019_patch_preview_scroll")
                    .show(ui, |ui| self.preview_pane(ui, t, group));
            });
        egui::CentralPanel::default().show_inside(ui, |ui| {
            ui.weak(t.patch_help);
            ui.add_space(4.0);
            egui::ScrollArea::both()
                .id_salt("t019_patch_canvas")
                .auto_shrink([false, false])
                .show(ui, |ui| self.canvas(ui, t, group, settings));
        });
    }

    fn poll_loader(&mut self) {
        let Some(receiver) = &self.loader else { return };
        match receiver.try_recv() {
            Ok((sources, failures)) => {
                self.sources = Some(sources);
                self.load_failures = failures;
                self.loader = None;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.load_failures = vec!["preview loader stopped".to_owned()];
                self.sources = Some(SourceTextures::default());
                self.loader = None;
            }
        }
    }

    /// Re-run the 256 px pipeline when the draft or settings changed, and
    /// rebuild the six view textures when the selection or result changed.
    fn refresh_preview(
        &mut self,
        context: &egui::Context,
        group: &ScanGroup,
        settings: &TextureSettings,
    ) {
        let Some(sources) = &self.sources else { return };
        let inputs = (self.draft.clone(), settings.clone());
        if self.preview_inputs.as_ref() != Some(&inputs) {
            self.preview = Some(patch::compute_preview(
                &group.base_name,
                sources,
                settings,
                &self.draft,
            ));
            self.preview_inputs = Some(inputs);
            self.preview_revision += 1;
        }
        let Some(node) = self.selected else {
            self.textures.clear();
            self.textures_key = None;
            return;
        };
        if self.textures_key == Some((node, self.preview_revision)) {
            return;
        }
        self.textures_key = Some((node, self.preview_revision));
        let image = match &self.preview {
            Some(Ok(preview)) => patch::node_image(preview, node),
            _ => None,
        };
        self.textures = PreviewView::ALL
            .iter()
            .map(|&view| {
                let texture = image.and_then(|image| {
                    patch::view_pixels(image, view).map(|pixels| {
                        context.load_texture(
                            format!("t019_preview_{}", view.label()),
                            ColorImage::from_rgba_unmultiplied(
                                [image.width as usize, image.height as usize],
                                &pixels,
                            ),
                            TextureOptions::LINEAR,
                        )
                    })
                });
                (view, texture)
            })
            .collect();
    }

    fn preview_pane(&mut self, ui: &mut egui::Ui, t: &Strings, group: &ScanGroup) {
        ui.strong(t.patch_preview_heading);
        let Some(node) = self.selected else {
            ui.weak(t.patch_preview_hint);
            return;
        };
        ui.label(node_title(group, node));
        ui.add_space(4.0);

        // Big image: the chosen view, fitted into a fixed square.
        let (big_rect, _) = ui.allocate_exact_size(Vec2::splat(PREVIEW_BIG), Sense::hover());
        ui.painter()
            .rect_filled(big_rect, 4.0, ui.visuals().extreme_bg_color);
        let message = if self.sources.is_none() {
            Some(t.patch_preview_loading.to_owned())
        } else if let Some(Err(error)) = &self.preview {
            Some(fill(t.patch_preview_failed, &[error]))
        } else {
            None
        };
        let current = self
            .textures
            .iter()
            .find(|(view, _)| *view == self.view)
            .and_then(|(_, texture)| texture.as_ref());
        let weak = ui.visuals().weak_text_color();
        match (message, current) {
            (Some(message), _) => {
                ui.painter().text(
                    big_rect.center(),
                    Align2::CENTER_CENTER,
                    message,
                    FontId::proportional(12.0),
                    weak,
                );
            }
            (None, Some(texture)) => paint_fitted(ui, texture, big_rect),
            (None, None) => {
                ui.painter().text(
                    big_rect.center(),
                    Align2::CENTER_CENTER,
                    t.patch_preview_empty,
                    FontId::proportional(12.0),
                    weak,
                );
            }
        }
        if let Some(texture) = current {
            let [width, height] = texture.size();
            ui.weak(format!("{} · {width}×{height}", self.view.label()));
        }
        ui.add_space(6.0);

        // Six thumbnails; click to show that view in the big image.
        let mut clicked_view = None;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for (view, texture) in &self.textures {
                ui.vertical(|ui| {
                    let (rect, response) =
                        ui.allocate_exact_size(Vec2::splat(THUMB), Sense::click());
                    ui.painter()
                        .rect_filled(rect, 3.0, ui.visuals().extreme_bg_color);
                    match texture {
                        Some(texture) => paint_fitted(ui, texture, rect),
                        None => {
                            ui.painter().text(
                                rect.center(),
                                Align2::CENTER_CENTER,
                                "—",
                                FontId::proportional(12.0),
                                weak,
                            );
                        }
                    }
                    let stroke = if *view == self.view {
                        Stroke::new(2.0_f32, SELECTED_COLOR)
                    } else {
                        Stroke::new(1.0_f32, weak)
                    };
                    ui.painter()
                        .rect_stroke(rect, 3.0, stroke, StrokeKind::Outside);
                    if response.clicked() {
                        clicked_view = Some(*view);
                    }
                    ui.add_sized(
                        [THUMB, 14.0],
                        egui::Label::new(egui::RichText::new(view.label()).small()),
                    );
                });
            }
        });
        if let Some(view) = clicked_view {
            self.view = view;
        }
        if !self.load_failures.is_empty() {
            ui.add_space(6.0);
            for failure in &self.load_failures {
                ui.colored_label(MISSING_COLOR, egui::RichText::new(failure).small());
            }
        }
    }

    fn footer(
        &mut self,
        ui: &mut egui::Ui,
        t: &Strings,
        presets: &BTreeMap<String, Routing>,
        actions: &mut Vec<PatchAction>,
    ) {
        ui.add_space(4.0);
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
            ui.separator();
            if ui.small_button("−").clicked() {
                self.zoom = (self.zoom / 1.25).clamp(ZOOM_MIN, ZOOM_MAX);
            }
            if ui
                .small_button(format!("{:.0}%", self.zoom * 100.0))
                .on_hover_text(t.patch_zoom_hover)
                .clicked()
            {
                self.zoom = 1.0;
            }
            if ui.small_button("+").clicked() {
                self.zoom = (self.zoom * 1.25).clamp(ZOOM_MIN, ZOOM_MAX);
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
        ui.add_space(2.0);
    }

    fn canvas(
        &mut self,
        ui: &mut egui::Ui,
        t: &Strings,
        group: &ScanGroup,
        settings: &TextureSettings,
    ) {
        let z = self.zoom;
        let (left_w, right_w, header_h, port_h, node_gap, section_h, port_r) = (
            LEFT_W * z,
            RIGHT_W * z,
            HEADER_H * z,
            PORT_H * z,
            NODE_GAP * z,
            SECTION_H * z,
            PORT_R * z,
        );
        let process_metallic = settings.process_metallic;
        let nodes = patch::source_nodes(group, process_metallic);
        let text_color = ui.visuals().text_color();
        let weak = ui.visuals().weak_text_color();
        let node_fill = ui.visuals().extreme_bg_color;
        let node_stroke = Stroke::new(1.0_f32, weak);
        let selected_stroke = Stroke::new(2.0_f32, SELECTED_COLOR);
        let default_wire = Stroke::new(1.8 * z, text_color.gamma_multiply(0.75));
        let body = FontId::proportional(13.0 * z);
        let small = FontId::proportional(11.0 * z);

        // Heights first, so the painter area is known before drawing.
        let left_h = section_h
            + nodes
                .iter()
                .map(|node| header_h + port_h * node.ports.len() as f32 + node_gap)
                .sum::<f32>()
            + if nodes.iter().any(|node| node.intermediate) {
                section_h
            } else {
                0.0
            };
        let right_h = section_h
            + TARGET_NODES
                .iter()
                .map(|node| header_h + port_h * node.slots.len() as f32 + node_gap)
                .sum::<f32>();
        let min_w = left_w + right_w + COLUMN_GAP * z + 8.0;
        let width = ui.available_width().max(min_w);
        let (response, painter) =
            ui.allocate_painter(Vec2::new(width, left_h.max(right_h)), Sense::hover());
        // Ctrl + mouse wheel zooms (applied from the next frame).
        if response.hovered() {
            let delta = ui.input(|input| input.zoom_delta());
            if delta != 1.0 {
                self.zoom = (self.zoom * delta).clamp(ZOOM_MIN, ZOOM_MAX);
            }
        }
        let origin = response.rect.min;
        let left_x = origin.x + 4.0;
        let right_x = origin.x + width - right_w - 4.0;

        painter.text(
            Pos2::new(left_x, origin.y + 4.0 * z),
            Align2::LEFT_TOP,
            t.patch_sources_heading,
            body.clone(),
            weak,
        );
        painter.text(
            Pos2::new(right_x, origin.y + 4.0 * z),
            Align2::LEFT_TOP,
            t.patch_targets_heading,
            body.clone(),
            weak,
        );

        // Left column: source nodes and their port centres.
        let mut source_ports: Vec<(ChannelRef, Pos2)> = Vec::new();
        let mut y = origin.y + section_h;
        let mut intermediate_heading_drawn = false;
        for node in &nodes {
            if node.intermediate && !intermediate_heading_drawn {
                intermediate_heading_drawn = true;
                painter.text(
                    Pos2::new(left_x, y + 4.0 * z),
                    Align2::LEFT_TOP,
                    t.patch_intermediate_heading,
                    small.clone(),
                    weak,
                );
                y += section_h;
            }
            let height = header_h + port_h * node.ports.len() as f32;
            let rect = Rect::from_min_size(Pos2::new(left_x, y), Vec2::new(left_w, height));
            self.node_click(ui, rect, node.node);
            let stroke = if self.selected == Some(node.node) {
                selected_stroke
            } else {
                node_stroke
            };
            painter.rect_filled(rect, 5.0 * z, node_fill);
            if node.intermediate {
                dashed_rect(&painter, rect, stroke);
            } else {
                painter.rect_stroke(rect, 5.0 * z, stroke, StrokeKind::Inside);
            }
            painter.text(
                Pos2::new(rect.left() + 8.0 * z, y + 4.0 * z),
                Align2::LEFT_TOP,
                truncate(&node.title, 30),
                body.clone(),
                text_color,
            );
            for (index, port) in node.ports.iter().enumerate() {
                let center = Pos2::new(rect.right(), y + header_h + port_h * (index as f32 + 0.5));
                painter.text(
                    Pos2::new(center.x - 12.0 * z, center.y),
                    Align2::RIGHT_CENTER,
                    port.label,
                    small.clone(),
                    text_color,
                );
                source_ports.push((port.reference, center));
            }
            y += height + node_gap;
        }

        // Right column: output nodes; resolve every slot's wire.
        let mut target_ports: Vec<(TargetSlot, Pos2, Wire)> = Vec::new();
        let mut y = origin.y + section_h;
        for node in &TARGET_NODES {
            let enabled = output_enabled(settings, node.output);
            let height = header_h + port_h * node.slots.len() as f32;
            let rect = Rect::from_min_size(Pos2::new(right_x, y), Vec2::new(right_w, height));
            let preview_node = PreviewNode::Output(node.output);
            self.node_click(ui, rect, preview_node);
            let stroke = if self.selected == Some(preview_node) {
                selected_stroke
            } else {
                node_stroke
            };
            painter.rect_filled(rect, 5.0 * z, node_fill);
            painter.rect_stroke(rect, 5.0 * z, stroke, StrokeKind::Inside);
            painter.text(
                Pos2::new(rect.left() + 14.0 * z, y + 4.0 * z),
                Align2::LEFT_TOP,
                node.title,
                body.clone(),
                text_color,
            );
            if !enabled {
                painter.text(
                    Pos2::new(rect.right() - 8.0 * z, y + 5.0 * z),
                    Align2::RIGHT_TOP,
                    t.patch_output_off,
                    small.clone(),
                    weak,
                );
            }
            for (index, (slot, label)) in node.slots.iter().enumerate() {
                let center = Pos2::new(rect.left(), y + header_h + port_h * (index as f32 + 0.5));
                painter.text(
                    Pos2::new(center.x + 14.0 * z, center.y),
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
                        Pos2::new(center.x + 52.0 * z, center.y),
                        Align2::LEFT_CENTER,
                        truncate(&hint, 40),
                        small.clone(),
                        color,
                    );
                }
                target_ports.push((*slot, center, wire));
            }
            y += height + node_gap;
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
                Wire::User { group: true, .. } => Stroke::new(2.5 * z, USER_COLOR),
                Wire::User { group: false, .. } => Stroke::new(2.2 * z, GLOBAL_COLOR),
                _ => default_wire,
            };
            painter.add(bezier(*source, *target, stroke, z));
        }

        // Source ports: drag to start a wire (on top of the node's click area).
        for (reference, center) in &source_ports {
            let rect = Rect::from_center_size(*center, Vec2::splat(port_r * 3.0));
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
                if hovered { port_r * 1.3 } else { port_r },
                text_color,
            );
        }

        // Target ports: drop target + right-click menu.
        for (slot, center, wire) in &target_ports {
            let rect = Rect::from_center_size(*center, Vec2::splat(port_r * 3.0));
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
            painter.circle_filled(*center, if hot { port_r * 1.4 } else { port_r }, color);
        }

        // Live wire while dragging; drop onto a target port to connect.
        if let Some(reference) = self.drag_from {
            let pointer = ui.input(|input| input.pointer.latest_pos());
            if let (Some(pointer), Some((_, source))) = (
                pointer,
                source_ports.iter().find(|(port, _)| *port == reference),
            ) {
                painter.add(bezier(
                    *source,
                    pointer,
                    Stroke::new(2.5 * z, USER_COLOR),
                    z,
                ));
            }
            if ui.input(|input| input.pointer.any_released()) {
                if let Some(pointer) = pointer {
                    if let Some((slot, _, _)) = target_ports.iter().find(|(_, center, _)| {
                        Rect::from_center_size(*center, Vec2::splat(port_r * 5.0)).contains(pointer)
                    }) {
                        self.draft.set(*slot, Route::From(reference));
                    }
                }
                self.drag_from = None;
            }
        }
    }

    /// Clicking a node's body selects it for the preview pane.
    fn node_click(&mut self, ui: &egui::Ui, rect: Rect, node: PreviewNode) {
        let response = ui.interact(rect, ui.id().with(("t019_node", node)), Sense::click());
        if response.clicked() {
            self.selected = Some(node);
        }
    }
}

/// Display name of a preview node.
fn node_title(group: &ScanGroup, node: PreviewNode) -> String {
    match node {
        PreviewNode::Source(slot) => group
            .slots
            .get(slot.key())
            .map_or_else(|| slot.key().to_owned(), |entry| entry.filename.clone()),
        PreviewNode::Intermediate(slot) => format!("int.{}", slot.key()),
        PreviewNode::Output(kind) => TARGET_NODES
            .iter()
            .find(|node| node.output == kind)
            .map_or_else(String::new, |node| {
                format!("{}{}", group.base_name, node.title)
            }),
    }
}

/// Paint `texture` inside `rect`, keeping its aspect ratio.
fn paint_fitted(ui: &egui::Ui, texture: &TextureHandle, rect: Rect) {
    let [width, height] = texture.size();
    let scale = (rect.width() / width as f32).min(rect.height() / height as f32);
    let size = Vec2::new(width as f32 * scale, height as f32 * scale);
    let target = Rect::from_center_size(rect.center(), size);
    ui.painter().image(
        texture.id(),
        target,
        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
        Color32::WHITE,
    );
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

fn bezier(from: Pos2, to: Pos2, stroke: Stroke, zoom: f32) -> CubicBezierShape {
    let pull = ((to.x - from.x).abs() * 0.5).max(40.0 * zoom);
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
