//! T-019 output channel routing ("patch").
//!
//! Every Stage 2 output slot pulls its image from a [`ChannelRef`]: a source
//! file (`src.*`) or a Stage 1 intermediate (`int.*`), optionally narrowed to
//! one channel. Slots without an override follow [`TargetSlot::default_chain`],
//! which is exactly the priority order the exporters had hard-coded before
//! T-019, so an empty [`Routing`] is byte-identical to the old behaviour.
//!
//! Routing only copies: no transfer function, no arithmetic. The only shape
//! adaptations are a single plane broadcast into an RGB slot and `gray()` for
//! single-channel slots (the latter already done by the exporters).

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    fmt,
    str::FromStr,
};

use serde::{de::Error as _, Deserialize, Deserializer, Serialize, Serializer};

use crate::{
    error::{Result, TexprocError},
    pipeline::TextureGroup,
    planar::PlanarImage,
};

/// A Stage 2 output slot that can be patched.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum TargetSlot {
    DiffRgb,
    DiffA,
    SpecRgb,
    DdnaRgb,
    DdnaA,
    Displ,
    EmissiveRgb,
    SssRgb,
}

impl TargetSlot {
    pub const ALL: [TargetSlot; 8] = [
        TargetSlot::DiffRgb,
        TargetSlot::DiffA,
        TargetSlot::SpecRgb,
        TargetSlot::DdnaRgb,
        TargetSlot::DdnaA,
        TargetSlot::Displ,
        TargetSlot::EmissiveRgb,
        TargetSlot::SssRgb,
    ];

    pub fn key(self) -> &'static str {
        match self {
            TargetSlot::DiffRgb => "diff.rgb",
            TargetSlot::DiffA => "diff.a",
            TargetSlot::SpecRgb => "spec.rgb",
            TargetSlot::DdnaRgb => "ddna.rgb",
            TargetSlot::DdnaA => "ddna.a",
            TargetSlot::Displ => "displ",
            TargetSlot::EmissiveRgb => "emissive.rgb",
            TargetSlot::SssRgb => "sss.rgb",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|slot| slot.key() == key)
    }

    /// Slots that end up as one grayscale plane (alpha, gloss, height).
    pub fn is_single_channel(self) -> bool {
        matches!(
            self,
            TargetSlot::DiffA | TargetSlot::DdnaA | TargetSlot::Displ
        )
    }

    /// The pre-T-019 source priority of this slot: the first present wins.
    pub fn default_chain(self) -> &'static [ChannelRef] {
        use IntermediateSlot as I;
        use SourceSlot as S;
        const fn src(slot: SourceSlot) -> ChannelRef {
            ChannelRef {
                pool: Pool::Source(slot),
                channel: None,
            }
        }
        const fn int(slot: IntermediateSlot) -> ChannelRef {
            ChannelRef {
                pool: Pool::Intermediate(slot),
                channel: None,
            }
        }
        const DIFF_RGB: [ChannelRef; 2] = [int(I::Albedo), src(S::Diffuse)];
        const DIFF_A: [ChannelRef; 1] = [src(S::Alpha)];
        const SPEC_RGB: [ChannelRef; 2] = [int(I::Reflection), src(S::Specular)];
        const DDNA_RGB: [ChannelRef; 2] = [int(I::Normal), src(S::Normal)];
        const DDNA_A: [ChannelRef; 1] = [int(I::Glossiness)];
        const DISPL: [ChannelRef; 3] = [int(I::Height), src(S::Displacement), src(S::Height)];
        const EMISSIVE_RGB: [ChannelRef; 1] = [src(S::Emissive)];
        const SSS_RGB: [ChannelRef; 1] = [src(S::Sss)];
        match self {
            TargetSlot::DiffRgb => &DIFF_RGB,
            TargetSlot::DiffA => &DIFF_A,
            TargetSlot::SpecRgb => &SPEC_RGB,
            TargetSlot::DdnaRgb => &DDNA_RGB,
            TargetSlot::DdnaA => &DDNA_A,
            TargetSlot::Displ => &DISPL,
            TargetSlot::EmissiveRgb => &EMISSIVE_RGB,
            TargetSlot::SssRgb => &SSS_RGB,
        }
    }
}

/// A source-file slot of [`crate::SourceTextures`]. Keys match the scan's
/// source types (`groups.json` slot names).
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum SourceSlot {
    Diffuse,
    Albedo,
    Normal,
    Specular,
    Glossiness,
    Roughness,
    Displacement,
    Height,
    Metallic,
    Ao,
    Alpha,
    Emissive,
    Sss,
    Arm,
}

impl SourceSlot {
    pub const ALL: [SourceSlot; 14] = [
        SourceSlot::Diffuse,
        SourceSlot::Albedo,
        SourceSlot::Normal,
        SourceSlot::Specular,
        SourceSlot::Glossiness,
        SourceSlot::Roughness,
        SourceSlot::Displacement,
        SourceSlot::Height,
        SourceSlot::Metallic,
        SourceSlot::Ao,
        SourceSlot::Alpha,
        SourceSlot::Emissive,
        SourceSlot::Sss,
        SourceSlot::Arm,
    ];

    pub fn key(self) -> &'static str {
        match self {
            SourceSlot::Diffuse => "diffuse",
            SourceSlot::Albedo => "albedo",
            SourceSlot::Normal => "normal",
            SourceSlot::Specular => "specular",
            SourceSlot::Glossiness => "glossiness",
            SourceSlot::Roughness => "roughness",
            SourceSlot::Displacement => "displacement",
            SourceSlot::Height => "height",
            SourceSlot::Metallic => "metallic",
            SourceSlot::Ao => "ao",
            SourceSlot::Alpha => "alpha",
            SourceSlot::Emissive => "emissive",
            SourceSlot::Sss => "sss",
            SourceSlot::Arm => "arm",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|slot| slot.key() == key)
    }

    fn image(self, group: &TextureGroup) -> Option<&PlanarImage> {
        let sources = &group.sources;
        match self {
            SourceSlot::Diffuse => sources.diffuse.as_ref(),
            SourceSlot::Albedo => sources.albedo.as_ref(),
            SourceSlot::Normal => sources.normal.as_ref(),
            SourceSlot::Specular => sources.specular.as_ref(),
            SourceSlot::Glossiness => sources.glossiness.as_ref(),
            SourceSlot::Roughness => sources.roughness.as_ref(),
            SourceSlot::Displacement => sources.displacement.as_ref(),
            SourceSlot::Height => sources.height.as_ref(),
            SourceSlot::Metallic => sources.metallic.as_ref(),
            SourceSlot::Ao => sources.ao.as_ref(),
            SourceSlot::Alpha => sources.alpha.as_ref(),
            SourceSlot::Emissive => sources.emissive.as_ref(),
            SourceSlot::Sss => sources.sss.as_ref(),
            SourceSlot::Arm => sources.arm.as_ref(),
        }
        .map(|source| &source.image)
    }
}

/// A Stage 1 product of [`crate::IntermediateTextures`].
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum IntermediateSlot {
    Albedo,
    Reflection,
    Normal,
    Glossiness,
    Height,
    Ao,
    Roughness,
    Metallic,
}

impl IntermediateSlot {
    pub const ALL: [IntermediateSlot; 8] = [
        IntermediateSlot::Albedo,
        IntermediateSlot::Reflection,
        IntermediateSlot::Normal,
        IntermediateSlot::Glossiness,
        IntermediateSlot::Height,
        IntermediateSlot::Ao,
        IntermediateSlot::Roughness,
        IntermediateSlot::Metallic,
    ];

    pub fn key(self) -> &'static str {
        match self {
            IntermediateSlot::Albedo => "albedo",
            IntermediateSlot::Reflection => "reflection",
            IntermediateSlot::Normal => "normal",
            IntermediateSlot::Glossiness => "glossiness",
            IntermediateSlot::Height => "height",
            IntermediateSlot::Ao => "ao",
            IntermediateSlot::Roughness => "roughness",
            IntermediateSlot::Metallic => "metallic",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|slot| slot.key() == key)
    }

    /// Source files Stage 1 may read to produce this intermediate. Used to make
    /// the batch loader decode them even when no enabled output needs them.
    pub fn source_dependencies(self) -> &'static [SourceSlot] {
        use SourceSlot as S;
        match self {
            IntermediateSlot::Albedo => &[
                S::Albedo,
                S::Diffuse,
                S::Metallic,
                S::Arm,
                S::Glossiness,
                S::Roughness,
            ],
            IntermediateSlot::Reflection => &[
                S::Specular,
                S::Diffuse,
                S::Metallic,
                S::Arm,
                S::Glossiness,
                S::Roughness,
            ],
            IntermediateSlot::Normal => &[S::Normal, S::Displacement, S::Height],
            IntermediateSlot::Glossiness => &[S::Glossiness, S::Roughness, S::Arm],
            IntermediateSlot::Height => &[S::Displacement, S::Height],
            IntermediateSlot::Ao => &[S::Ao, S::Arm],
            IntermediateSlot::Roughness | IntermediateSlot::Metallic => &[S::Arm],
        }
    }

    fn image(self, group: &TextureGroup) -> Option<&PlanarImage> {
        let intermediate = &group.intermediate;
        match self {
            IntermediateSlot::Albedo => intermediate.albedo.as_ref(),
            IntermediateSlot::Reflection => intermediate.reflection.as_ref(),
            IntermediateSlot::Normal => intermediate.normal.as_ref(),
            IntermediateSlot::Glossiness => intermediate.glossiness.as_ref(),
            IntermediateSlot::Height => intermediate.height.as_ref(),
            IntermediateSlot::Ao => intermediate.ao.as_ref(),
            IntermediateSlot::Roughness => intermediate.roughness.as_ref(),
            IntermediateSlot::Metallic => intermediate.metallic.as_ref(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Pool {
    Source(SourceSlot),
    Intermediate(IntermediateSlot),
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Channel {
    R,
    G,
    B,
    A,
}

impl Channel {
    pub const ALL: [Channel; 4] = [Channel::R, Channel::G, Channel::B, Channel::A];

    pub fn key(self) -> &'static str {
        match self {
            Channel::R => "r",
            Channel::G => "g",
            Channel::B => "b",
            Channel::A => "a",
        }
    }

    /// Plane index of this channel in an image with `channels` planes, or
    /// `None` when the image has no such channel. Gray (1) and gray+alpha (2)
    /// images answer R/G/B with their single gray plane.
    pub fn plane_index(self, channels: usize) -> Option<usize> {
        match (self, channels) {
            (Channel::A, 2) => Some(1),
            (Channel::A, 4) => Some(3),
            (Channel::A, _) => None,
            (_, 1 | 2) => Some(0),
            (Channel::R, 3 | 4) => Some(0),
            (Channel::G, 3 | 4) => Some(1),
            (Channel::B, 3 | 4) => Some(2),
            _ => None,
        }
    }
}

/// `src.<slot>[.<ch>]` or `int.<slot>[.<ch>]`.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ChannelRef {
    pub pool: Pool,
    /// `None` = the whole image.
    pub channel: Option<Channel>,
}

impl ChannelRef {
    pub fn source(slot: SourceSlot, channel: Option<Channel>) -> Self {
        Self {
            pool: Pool::Source(slot),
            channel,
        }
    }

    pub fn intermediate(slot: IntermediateSlot, channel: Option<Channel>) -> Self {
        Self {
            pool: Pool::Intermediate(slot),
            channel,
        }
    }

    /// The whole referenced image, ignoring `channel`.
    pub fn image<'a>(&self, group: &'a TextureGroup) -> Option<&'a PlanarImage> {
        match self.pool {
            Pool::Source(slot) => slot.image(group),
            Pool::Intermediate(slot) => slot.image(group),
        }
    }

    /// The referenced image narrowed to `channel`, or `None` when the image or
    /// the channel does not exist.
    pub fn fetch<'a>(&self, group: &'a TextureGroup) -> Option<Cow<'a, PlanarImage>> {
        let image = self.image(group)?;
        let Some(channel) = self.channel else {
            return Some(Cow::Borrowed(image));
        };
        let index = channel.plane_index(image.channels())?;
        let plane = PlanarImage::new(image.width, image.height, vec![image.planes[index].clone()])
            .expect("one plane of a valid image is a valid image");
        Some(Cow::Owned(plane))
    }

    /// Source files that must be decoded for this reference to resolve.
    pub fn source_dependencies(&self) -> Vec<SourceSlot> {
        match self.pool {
            Pool::Source(slot) => vec![slot],
            Pool::Intermediate(slot) => slot.source_dependencies().to_vec(),
        }
    }
}

impl fmt::Display for ChannelRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.pool {
            Pool::Source(slot) => write!(formatter, "src.{}", slot.key())?,
            Pool::Intermediate(slot) => write!(formatter, "int.{}", slot.key())?,
        }
        if let Some(channel) = self.channel {
            write!(formatter, ".{}", channel.key())?;
        }
        Ok(())
    }
}

impl FromStr for ChannelRef {
    type Err = TexprocError;

    fn from_str(text: &str) -> Result<Self> {
        let invalid =
            |why: &str| TexprocError::new(format!("invalid routing source `{text}`: {why}"));
        let normalized = text.trim().to_ascii_lowercase();
        let mut parts = normalized.split('.');
        let pool = parts.next().unwrap_or_default();
        let slot = parts
            .next()
            .ok_or_else(|| invalid("expected `src.<slot>` or `int.<slot>`"))?;
        let channel = match parts.next() {
            None => None,
            Some(key) => Some(
                Channel::ALL
                    .into_iter()
                    .find(|channel| channel.key() == key)
                    .ok_or_else(|| invalid("channel must be r, g, b or a"))?,
            ),
        };
        if parts.next().is_some() {
            return Err(invalid("too many `.` parts"));
        }
        let pool = match pool {
            "src" => Pool::Source(
                SourceSlot::from_key(slot).ok_or_else(|| invalid("unknown source slot"))?,
            ),
            "int" => Pool::Intermediate(
                IntermediateSlot::from_key(slot)
                    .ok_or_else(|| invalid("unknown intermediate slot"))?,
            ),
            _ => return Err(invalid("pool must be `src` or `int`")),
        };
        Ok(Self { pool, channel })
    }
}

/// What a patched slot is wired to.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Route {
    From(ChannelRef),
    /// `none`: the slot is deliberately left unconnected (no output for a
    /// primary slot, no alpha for an alpha slot; fallbacks do not apply).
    Disabled,
}

impl fmt::Display for Route {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Route::From(reference) => reference.fmt(formatter),
            Route::Disabled => formatter.write_str("none"),
        }
    }
}

impl FromStr for Route {
    type Err = TexprocError;

    fn from_str(text: &str) -> Result<Self> {
        if text.trim().eq_ignore_ascii_case("none") {
            Ok(Route::Disabled)
        } else {
            text.parse().map(Route::From)
        }
    }
}

/// Patch overrides keyed by target slot. Slots absent from the map follow the
/// default chain.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Routing {
    overrides: BTreeMap<TargetSlot, Route>,
}

impl Routing {
    pub fn is_empty(&self) -> bool {
        self.overrides.is_empty()
    }

    pub fn len(&self) -> usize {
        self.overrides.len()
    }

    pub fn get(&self, slot: TargetSlot) -> Option<Route> {
        self.overrides.get(&slot).copied()
    }

    pub fn set(&mut self, slot: TargetSlot, route: Route) {
        self.overrides.insert(slot, route);
    }

    /// Back to the default chain for `slot`.
    pub fn reset(&mut self, slot: TargetSlot) {
        self.overrides.remove(&slot);
    }

    pub fn iter(&self) -> impl Iterator<Item = (TargetSlot, Route)> + '_ {
        self.overrides.iter().map(|(slot, route)| (*slot, *route))
    }

    /// `self` with every override of `top` applied on top.
    pub fn overlaid(&self, top: &Routing) -> Routing {
        let mut merged = self.clone();
        merged.overrides.extend(top.iter());
        merged
    }

    /// Source types (scan slot keys) that overrides read, directly or through
    /// an intermediate.
    pub fn referenced_source_types(&self) -> BTreeSet<&'static str> {
        self.overrides
            .values()
            .filter_map(|route| match route {
                Route::From(reference) => Some(reference.source_dependencies()),
                Route::Disabled => None,
            })
            .flatten()
            .map(SourceSlot::key)
            .collect()
    }

    pub fn from_string_map<'a>(
        entries: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<Self> {
        let mut routing = Routing::default();
        for (slot, route) in entries {
            let target =
                TargetSlot::from_key(&slot.trim().to_ascii_lowercase()).ok_or_else(|| {
                    TexprocError::new(format!("unknown routing target slot `{slot}`"))
                })?;
            routing.set(target, route.parse()?);
        }
        Ok(routing)
    }

    pub fn to_string_map(&self) -> BTreeMap<String, String> {
        self.iter()
            .map(|(slot, route)| (slot.key().to_owned(), route.to_string()))
            .collect()
    }
}

impl Serialize for Routing {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        self.to_string_map().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Routing {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let map = BTreeMap::<String, String>::deserialize(deserializer)?;
        Routing::from_string_map(
            map.iter()
                .map(|(slot, route)| (slot.as_str(), route.as_str())),
        )
        .map_err(D::Error::custom)
    }
}

/// Result of resolving one target slot.
pub enum Resolved<'a> {
    Image(Cow<'a, PlanarImage>),
    /// Nothing connected (default chain empty, or an override whose source is
    /// absent); output fallbacks may still apply.
    Missing,
    /// Explicitly disconnected with `none`; fallbacks do not apply.
    Disabled,
}

impl<'a> Resolved<'a> {
    /// The image, treating `Disabled` like `Missing` (for alpha slots).
    pub fn image(self) -> Option<Cow<'a, PlanarImage>> {
        match self {
            Resolved::Image(image) => Some(image),
            Resolved::Missing | Resolved::Disabled => None,
        }
    }
}

/// Resolve `slot` for `group`. An override whose source is absent does not
/// fall back to the default chain: it pushes a warning and resolves `Missing`.
pub fn resolve<'a>(
    group: &'a TextureGroup,
    routing: &Routing,
    slot: TargetSlot,
    warnings: &mut Vec<String>,
) -> Resolved<'a> {
    match routing.get(slot) {
        None => slot
            .default_chain()
            .iter()
            .find_map(|reference| reference.fetch(group))
            .map_or(Resolved::Missing, Resolved::Image),
        Some(Route::Disabled) => Resolved::Disabled,
        Some(Route::From(reference)) => match reference.fetch(group) {
            Some(image) if !slot.is_single_channel() && image.channels() == 1 => {
                let plane = image.planes[0].clone();
                Resolved::Image(Cow::Owned(
                    PlanarImage::new(
                        image.width,
                        image.height,
                        vec![plane.clone(), plane.clone(), plane],
                    )
                    .expect("broadcasting a valid plane keeps the image valid"),
                ))
            }
            Some(image) => Resolved::Image(image),
            None => {
                let why = if reference.image(group).is_some() {
                    "has no such channel"
                } else {
                    "is not present in this group"
                };
                warnings.push(format!("routing {}: {reference} {why}", slot.key()));
                Resolved::Missing
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_refs_round_trip_and_reject_garbage() {
        for text in ["src.arm.b", "int.reflection", "src.diffuse.a", "int.ao.r"] {
            let reference: ChannelRef = text.parse().unwrap();
            assert_eq!(reference.to_string(), text);
        }
        assert_eq!(
            "SRC.Arm.B".parse::<ChannelRef>().unwrap().to_string(),
            "src.arm.b"
        );
        for bad in [
            "arm.b",
            "src",
            "src.nope",
            "int.diffuse",
            "src.arm.x",
            "src.arm.b.c",
            "out.spec",
        ] {
            assert!(bad.parse::<ChannelRef>().is_err(), "{bad} must be rejected");
        }
        assert_eq!("none".parse::<Route>().unwrap(), Route::Disabled);
    }

    #[test]
    fn routing_map_round_trips_and_rejects_unknown_slots() {
        let routing = Routing::from_string_map([
            ("diff.a", "src.arm.b"),
            ("sss.rgb", "int.reflection"),
            ("ddna.a", "none"),
        ])
        .unwrap();
        assert_eq!(routing.len(), 3);
        let json = serde_json::to_value(&routing).unwrap();
        let back: Routing = serde_json::from_value(json).unwrap();
        assert_eq!(back, routing);
        assert!(Routing::from_string_map([("diff.x", "src.arm")]).is_err());
    }

    #[test]
    fn overlay_replaces_per_slot_and_keeps_the_rest() {
        let global =
            Routing::from_string_map([("diff.a", "src.arm.b"), ("sss.rgb", "int.reflection")])
                .unwrap();
        let group = Routing::from_string_map([("diff.a", "none")]).unwrap();
        let merged = global.overlaid(&group);
        assert_eq!(merged.get(TargetSlot::DiffA), Some(Route::Disabled));
        assert_eq!(
            merged.get(TargetSlot::SssRgb),
            global.get(TargetSlot::SssRgb)
        );
    }

    #[test]
    fn referenced_sources_follow_intermediate_dependencies() {
        let routing =
            Routing::from_string_map([("diff.a", "src.arm.b"), ("sss.rgb", "int.reflection")])
                .unwrap();
        let types = routing.referenced_source_types();
        for expected in ["arm", "specular", "diffuse", "metallic"] {
            assert!(types.contains(expected), "{expected}");
        }
        assert!(!types.contains("emissive"));
    }

    #[test]
    fn plane_index_maps_gray_and_alpha_layouts() {
        assert_eq!(Channel::G.plane_index(1), Some(0));
        assert_eq!(Channel::A.plane_index(2), Some(1));
        assert_eq!(Channel::A.plane_index(3), None);
        assert_eq!(Channel::B.plane_index(4), Some(2));
    }
}
