//! The game as the mod reads it, through `mod_api`'s client host: the local player, the view, the
//! client world's blocks and the inventory. Everything the rest of the mod knows of the world
//! comes through here.

use horizonmatica_core::BlockState;
use mod_api::{
    BlockFace, ClientHost, ClipBlock, ClipFluid, ClipOutcome, CollisionContext, CrosshairTarget, EntityRef, GameMode, HostBlockStates,
    LevelRef, PlayerRef,
};
use std::collections::HashMap;
use std::sync::Arc;

/// A game block state as the API names it (process-local; never saved).
pub type StateId = mod_api::BlockState;

/// The block a ray meets or a click lands on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hit {
    pub pos: [i32; 3],
    pub face: [i32; 3],
    pub point: [f64; 3],
}

/// The facts of a block that a click depends on.
#[derive(Clone, Debug, Default)]
pub struct Facts {
    pub air: bool,
    pub replaceable: bool,
    /// No outline: nothing to click (light, structure void...).
    pub no_outline: bool,
    /// Water or lava itself (not a waterlogged block).
    pub fluid: bool,
    pub name: String,
}

/// One hook call's view of the world.
pub struct World<'a> {
    pub host: &'a dyn ClientHost,
    pub player: Option<PlayerRef>,
    pub level: Option<LevelRef>,
}

impl<'a> World<'a> {
    pub fn new(host: &'a dyn ClientHost) -> Self {
        let player = host.local_player();
        let level = player.and_then(|p| p.level(host));
        Self { host, player, level }
    }

    /// In a world with a player.
    pub fn in_world(&self) -> bool {
        self.player.is_some() && self.level.is_some()
    }

    /// Playing in a world (no screen open).
    pub fn playing(&self) -> bool {
        self.host.playing()
    }

    fn entity(&self) -> Option<EntityRef> {
        self.player.map(EntityRef::from)
    }

    pub fn position(&self) -> Option<[f64; 3]> {
        self.entity()?.position(self.host)
    }

    /// The block the player stands in.
    pub fn feet(&self) -> Option<[i32; 3]> {
        let p = self.position()?;
        Some(p.map(|v| v.floor() as i32))
    }

    pub fn eye(&self) -> Option<[f64; 3]> {
        self.entity()?.eye_position(self.host)
    }

    /// Yaw and pitch in degrees, as the view is right now.
    pub fn look(&self) -> Option<(f32, f32)> {
        let [yaw, pitch] = self.host.local_rotation()?;
        Some((yaw, pitch))
    }

    /// The eye and the unit direction the player looks along.
    pub fn aim(&self) -> Option<([f64; 3], [f64; 3])> {
        let (yaw, pitch) = self.look()?;
        Some((self.eye()?, view_vector(yaw, pitch)))
    }

    /// The first block along the view within `distance` (at most 1024): the block and the point hit.
    pub fn ray(&self, distance: f64) -> Option<([i32; 3], [f64; 3])> {
        let hit = self.host.raycast(distance.min(1024.0) as f32)?;
        Some(([hit.block_x, hit.block_y, hit.block_z], [hit.x, hit.y, hit.z]))
    }

    /// The game state at `w`; None where the client holds no chunk (or outside the world).
    pub fn block(&self, w: [i32; 3]) -> Option<StateId> {
        self.level?.block_state(self.host, w)
    }

    pub fn loaded(&self, w: [i32; 3]) -> bool {
        self.block(w).is_some()
    }

    /// The first block outline along the unit `dir`, within `reach`.
    pub fn clip(&self, origin: [f64; 3], dir: [f64; 3], reach: f64) -> Option<Hit> {
        let to = [0, 1, 2].map(|i| origin[i] + dir[i] * reach);
        let context = self.entity().map_or(CollisionContext::Empty, CollisionContext::Entity);
        match self.level?.clip_typed(self.host, origin, to, ClipBlock::Outline, ClipFluid::None, context) {
            Ok(ClipOutcome::Hit(h)) if !h.world_border => Some(Hit { pos: h.block, face: normal(h.face), point: h.location }),
            _ => None,
        }
    }

    /// How far the player reaches for blocks.
    pub fn reach(&self) -> f64 {
        let range = self.entity().and_then(|e| self.host.living(e)?.attribute_value(self.host, "minecraft:block_interaction_range"));
        range.unwrap_or(if self.creative() { 5.0 } else { 4.5 })
    }

    fn mode(&self) -> Option<GameMode> {
        self.player?.game_mode(self.host)
    }

    pub fn creative(&self) -> bool {
        self.mode() == Some(GameMode::Creative)
    }

    pub fn spectator(&self) -> bool {
        self.mode() == Some(GameMode::Spectator)
    }

    /// An item is being used (eaten, drawn...).
    pub fn using(&self) -> bool {
        self.host.local_item_use().is_some()
    }

    pub fn sneaking(&self) -> bool {
        self.player.and_then(|p| p.is_secondary_use_active(self.host)).unwrap_or(false)
    }

    /// An entity is under the crosshair.
    pub fn entity_targeted(&self) -> bool {
        matches!(self.host.crosshair_target(), Some(CrosshairTarget::Entity { .. }))
    }

    /// The use button (whatever it is bound to) is held.
    pub fn use_down(&self) -> bool {
        self.host.mapping("key.use").ok().flatten().is_some_and(|m| m.down)
    }

    /// The selected hotbar slot.
    pub fn selected(&self) -> usize {
        self.host.local_selected_slot().map_or(0, usize::from)
    }

    /// The item in each main inventory slot (0..36, 0..9 the hotbar).
    pub fn slots(&self) -> Vec<Option<String>> {
        let stacks = self.host.local_inventory().unwrap_or_default();
        stacks.into_iter().map(|s| s.map(|s| s.item().id(self.host))).collect()
    }

    /// Whether `item` places a block.
    pub fn places_block(&self, item: &str) -> bool {
        let id = mod_api::Identifier::parse(item).ok();
        id.and_then(|id| self.host.item_key(&id)).and_then(|k| self.host.item_block(k)).is_some()
    }

    /// The outline boxes of the block at `p`, block-local (`[x0, y0, z0, x1, y1, z1]`).
    pub fn outline(&self, p: [i32; 3]) -> Vec<[f64; 6]> {
        self.block(p).and_then(|id| self.host.state_outline(id)).unwrap_or_default()
    }

    /// The name of the game's dimension (`minecraft:overworld`).
    pub fn dimension(&self) -> Option<String> {
        self.host.camera().map(|c| c.dimension)
    }

    /// The main inventory's stacks (their items and counts), for counting what is carried.
    pub fn inventory(&self) -> Vec<(String, u64)> {
        let Some(p) = self.player else { return Vec::new() };
        let Some(stacks) = p.inventory(self.host) else { return Vec::new() };
        stacks.into_iter().map(|st| (st.item().id(self.host), u64::from(st.count()))).collect()
    }

    /// The item in the main hand.
    pub fn held(&self) -> Option<String> {
        let living = self.host.living(EntityRef::from(self.player?))?;
        let stack = living.hand_item(self.host, mod_api::Hand::Main)?;
        Some(stack.item().id(self.host))
    }
}

fn normal(face: BlockFace) -> [i32; 3] {
    match face {
        BlockFace::Down => [0, -1, 0],
        BlockFace::Up => [0, 1, 0],
        BlockFace::North => [0, 0, -1],
        BlockFace::South => [0, 0, 1],
        BlockFace::West => [-1, 0, 0],
        _ => [1, 0, 0],
    }
}

/// The unit direction of a look (`Vec3.directionFromRotation`).
pub fn view_vector(yaw: f32, pitch: f32) -> [f64; 3] {
    let (yaw, pitch) = (f64::from(yaw).to_radians(), f64::from(pitch).to_radians());
    [-yaw.sin() * pitch.cos(), -pitch.sin(), yaw.cos() * pitch.cos()]
}

/// Lookups between the schematic's block states and the game's, cached for the session (the
/// API's state values are process-local, and the game's registry doesn't change in a session).
#[derive(Default)]
pub struct Blocks {
    /// Wanted state → game state (None: the game doesn't know the block).
    ids: HashMap<BlockState, Option<StateId>>,
    /// Game state → its name and properties.
    states: HashMap<StateId, BlockState>,
    /// Game state → whether a placement may go into it (air, grass, water...).
    replaceable: HashMap<StateId, bool>,
    /// Game state → its item ("" for none).
    items: HashMap<StateId, String>,
    /// Game state → what a click on it depends on.
    facts: HashMap<StateId, Arc<Facts>>,
}

impl Blocks {
    /// The game's state for a schematic state; properties the game doesn't know are left out.
    pub fn resolve(&mut self, w: &World<'_>, s: &BlockState) -> Option<StateId> {
        if let Some(id) = self.ids.get(s) {
            return *id;
        }
        let id = w.host.block_state_id(&s.to_string_full()).or_else(|| {
            // Unknown properties (an older file's): the default state with those that fit.
            let mut best = w.host.block_state_id(&s.name)?;
            for (k, v) in &s.properties {
                let mut probe = self.state(w, best);
                if probe.properties.contains_key(k) {
                    probe.properties.insert(k.clone(), v.clone());
                    if let Some(id) = w.host.block_state_id(&probe.to_string_full()) {
                        best = id;
                    }
                }
            }
            Some(best)
        });
        self.ids.insert(s.clone(), id);
        id
    }

    /// The name and properties of a game state.
    pub fn state(&mut self, w: &World<'_>, id: StateId) -> BlockState {
        self.states
            .entry(id)
            .or_insert_with(|| w.host.block_state_string(id).and_then(|t| BlockState::parse(&t)).unwrap_or_else(BlockState::air))
            .clone()
    }

    /// Whether a block placed there replaces what is there (air, grass, snow layers, fluids).
    pub fn replaceable(&mut self, w: &World<'_>, id: StateId) -> bool {
        *self.replaceable.entry(id).or_insert_with(|| w.host.block_states().replaceable(id).unwrap_or(false))
    }

    /// What a click on a game state depends on.
    pub fn facts(&mut self, w: &World<'_>, id: StateId) -> Arc<Facts> {
        if let Some(f) = self.facts.get(&id) {
            return f.clone();
        }
        let name = self.state(w, id).name;
        let f = Arc::new(Facts {
            air: w.host.block_states().is_air(id).unwrap_or(false),
            replaceable: self.replaceable(w, id),
            no_outline: w.host.state_outline(id).is_none_or(|o| o.is_empty()),
            fluid: matches!(name.as_str(), "minecraft:water" | "minecraft:lava" | "minecraft:bubble_column"),
            name,
        });
        self.facts.insert(id, f.clone());
        f
    }

    /// The item that places a game state (None for air, fire and the like).
    pub fn item(&mut self, w: &World<'_>, id: StateId) -> Option<String> {
        let item = self.items.entry(id).or_insert_with(|| {
            w.host
                .block_item(id.block())
                .map(|k| k.id(w.host))
                .filter(|i| !i.is_empty() && i != "minecraft:air")
                .unwrap_or_default()
        });
        (!item.is_empty()).then(|| item.clone())
    }
}
