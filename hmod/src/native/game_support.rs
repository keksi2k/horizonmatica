// Horizonmatica's support module in the game's `game` module (`crate::game::horizonmatica_game`,
// declared in horizon-mod.toml): what the overlay needs of the game beyond the mod API. It runs
// the overlay's tick with the game's block models and world sections (`horizonmatica::overlay`).
// `super` is `crate::game`.

struct Ops<'a, 'g>(&'a super::Game<'g>);

/// The game's numeric state for an API state.
fn engine(state: mod_api::BlockState) -> Option<horizon_world::registry::BlockStateId> {
    horizon_gameplay::api_values::TryIntoEngine::<()>::try_into_engine(&state, &()).ok()
}

fn ours(v: &horizon_client::mesher::Vertex) -> horizonmatica::overlay::Vertex {
    horizonmatica::overlay::Vertex {
        pos: v.pos,
        uv: v.uv,
        layer: v.layer,
        color: v.color,
        light: v.light,
        normal: v.normal,
        glint_uv: v.glint_uv,
    }
}

impl horizonmatica::overlay::GameOps for Ops<'_, '_> {
    fn white_uv(&self) -> [f32; 2] {
        horizon_client::gfx::lightning::white_uv(&self.0.gui.atlas.font.white())
    }

    fn section(&self, k: [i32; 3]) -> Option<std::sync::Arc<dyn std::any::Any + Send + Sync>> {
        let chunk = self.0.world.chunks.get(&(k[0], k[2]))?;
        let i = chunk.section_index(k[1] * 16)?;
        let section = chunk.sections.get(i)?.clone();
        Some(section as std::sync::Arc<dyn std::any::Any + Send + Sync>)
    }

    fn block_model(&self, state: mod_api::BlockState, at: [f32; 3], light: u32, out: &mut Vec<horizonmatica::overlay::Vertex>) {
        let Some(id) = engine(state) else { return };
        let mut quads = Vec::new();
        self.0.block_model_vertices(id, 0, glam::Mat4::from_translation(glam::Vec3::from_array(at)), light, true, &mut quads);
        out.extend(quads.iter().map(ours));
    }

    fn special_model(&self, state: mod_api::BlockState, at: [f32; 3], out: &mut Vec<horizonmatica::overlay::Vertex>) {
        let Some(id) = engine(state) else { return };
        let mut quads = Vec::new();
        self.0.special_block_model(id, glam::Mat4::from_translation(glam::Vec3::from_array(at)), 0xFF, &mut quads);
        out.extend(quads.iter().map(ours));
    }
}

// ---------------------------------------------------------------- the hands (printer, easy place)

/// The player's hands, for `horizonmatica::hands`.
struct Hands<'a, 'g>(&'a mut super::Game<'g>);

fn face_dir(f: [i32; 3]) -> horizon_core::geometry::Direction {
    match f {
        [0, 1, 0] => horizon_core::geometry::Direction::Up,
        [0, -1, 0] => horizon_core::geometry::Direction::Down,
        [0, 0, -1] => horizon_core::geometry::Direction::North,
        [0, 0, 1] => horizon_core::geometry::Direction::South,
        [-1, 0, 0] => horizon_core::geometry::Direction::West,
        _ => horizon_core::geometry::Direction::East,
    }
}

impl Hands<'_, '_> {
    /// Tells the server the player looks along `yaw`/`pitch` (`ServerboundMovePlayerPacket.Rot`).
    fn send_look(&self, yaw: f32, pitch: f32) {
        let (on_ground, collision) = self.0.player.as_ref().map_or((false, false), |p| (p.ground.on_ground, p.collision.horizontal));
        self.0.send(horizon_protocol::packets::play::Serverbound::MovePlayerRot(horizon_protocol::packets::play::MovePlayerRot {
            yaw,
            pitch,
            flags: u8::from(on_ground) | u8::from(collision) << 1,
        }));
    }
}

impl horizonmatica::hands::Hands for Hands<'_, '_> {
    fn host(&self) -> &dyn mod_api::ClientHost {
        &*self.0
    }

    fn host_mut(&mut self) -> &mut dyn mod_api::ClientHost {
        &mut *self.0
    }

    fn placement(&mut self, hit: &horizonmatica::world::Hit, yaw: f32, pitch: f32, sneak: bool, item: &str) -> Option<([i32; 3], mod_api::BlockState)> {
        let ctx = horizon_world::level::PlaceContext {
            clicked_pos: horizon_core::position::BlockPos::new(hit.pos[0], hit.pos[1], hit.pos[2]),
            face: face_dir(hit.face),
            hit: horizon_core::geometry::Vec3::new(hit.point[0], hit.point[1], hit.point[2]),
            inside: false,
            source: horizon_world::level::PlacementSource::Player { yaw, pitch, sneaking: sneak },
            item: item.to_string(),
            can_use_game_master_blocks: self.0.can_use_game_master_blocks(),
        };
        let preview = self.0.with_level(|b, level, ticks| b.placement_preview(level, ticks, &ctx))?;
        let state = horizon_gameplay::api_values::TryIntoApi::try_into_api(&preview.state).ok()?;
        Some(([preview.pos.x, preview.pos.y, preview.pos.z], state))
    }

    fn look_at(&mut self, yaw: f32, pitch: f32, hit: &horizonmatica::world::Hit) {
        self.send_look(yaw, pitch);
        self.0.forced_hit = Some(super::Hit { pos: hit.pos, face: hit.face, point: hit.point, inside: false });
    }

    fn restore_look(&mut self) {
        self.0.forced_hit = None;
        let (yaw, pitch) = (self.0.yaw, self.0.pitch);
        self.send_look(yaw, pitch);
    }

    fn creative_set(&mut self, slot: usize, item: &str) {
        if let Some(s) = self.0.inventory.get_mut(slot) {
            *s = Some(horizon_client::items::ItemStack::new(item, 1));
        }
    }

    fn creative_pick(&mut self, item: &str) {
        let game = &mut *self.0;
        horizon_client::pick_item::pick(&mut game.inventory[..36], &mut game.selected, &horizon_client::items::ItemStack::new(item, 1), true);
    }
}

/// Once a client tick (the `tick_pre` mixin).
pub fn tick(game: &mut super::Game<'_>) {
    horizonmatica::memory::install(total_ram);
    {
        let game = &*game;
        horizonmatica::overlay::tick(game, &Ops(game));
    }
    horizonmatica::hands::tick(&mut Hands(game));
}

/// The computer's RAM, as the game's debug screen reads it.
fn total_ram() -> Option<u64> {
    horizon_threads::process_memory::usage().map(|[_, _, ram]| ram)
}
