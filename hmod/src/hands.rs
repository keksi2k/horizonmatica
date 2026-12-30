//! What the mod does with the player's hands: the printer (places what the schematic wants within
//! reach), easy place (right click places the block the schematic wants where the view meets it)
//! and the middle click on a wanted block (takes that block in hand).
//!
//! A click must carry its own look and land on a chosen face, and whether it gives the block
//! wanted is asked of the game's own placement; the mod API has neither, so the game side
//! (`src/native/game_support.rs`) gives them as `Hands` each tick. The player's own clicks come
//! through the API's hooks (`lib.rs`): the tick decides about them, `use_key` carries it out.

use crate::i18n::item_name;
use crate::runtime;
use crate::world::{Facts, Hit, StateId, World, view_vector};
use horizonmatica_core::verify::{self, Status};
use horizonmatica_core::{BlockState, materials, printer};
use mod_api::{ClientHost, InteractionAttempt, MenuClick, SwapWith};
use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Time the printer may take per tick.
const PRINT_BUDGET: Duration = Duration::from_millis(3);

/// What the hands need of the game beyond the mod API, as the game side gives it.
pub trait Hands {
    fn host(&self) -> &dyn ClientHost;
    fn host_mut(&mut self) -> &mut dyn ClientHost;
    /// What a click on `hit` with `item` in hand would place, and where.
    fn placement(&mut self, hit: &Hit, yaw: f32, pitch: f32, sneak: bool, item: &str) -> Option<([i32; 3], StateId)>;
    /// Until `restore_look`, the server is told the player looks along `yaw`/`pitch` and every
    /// click lands on `hit`. The camera doesn't move.
    fn look_at(&mut self, yaw: f32, pitch: f32, hit: &Hit);
    /// After a click: the player's real look sent back.
    fn restore_look(&mut self);
    /// Puts one `item` in hotbar slot `slot` (creative).
    fn creative_set(&mut self, slot: usize, item: &str);
    /// Takes `item` in hand as the game's pick block does in creative.
    fn creative_pick(&mut self, item: &str);
}

impl dyn Hands + '_ {
    fn world(&self) -> World<'_> {
        World::new(self.host())
    }

    fn clip(&self, origin: [f64; 3], dir: [f64; 3], reach: f64) -> Option<Hit> {
        self.world().clip(origin, dir, reach)
    }

    /// The facts of the block at `p`; those of air where the client holds no chunk.
    fn facts(&self, p: [i32; 3]) -> Arc<Facts> {
        let w = self.world();
        match w.block(p) {
            Some(id) => runtime::with(|s| s.blocks.facts(&w, id)),
            None => Arc::new(Facts { air: true, replaceable: true, no_outline: true, ..Facts::default() }),
        }
    }

    fn select(&mut self, slot: usize) {
        if let Ok(slot) = u8::try_from(slot) {
            let _ = self.host_mut().select_hotbar_slot(slot);
        }
    }

    /// Takes `item` in hand as the game's pick block does.
    fn take_in_hand(&mut self, item: &str) -> Result<(), String> {
        let w = self.world();
        let slots = w.slots();
        let has = |i: &usize| slots.get(*i).is_some_and(|s| s.as_deref() == Some(item));
        if let Some(slot) = (0..9).find(has) {
            self.select(slot);
            return Ok(());
        }
        if w.creative() {
            self.creative_pick(item);
            return Ok(());
        }
        let slot = (9..36).find(has).ok_or_else(|| tr!("hand.none"))?;
        // `getSuitableHotbarSlot`: from the selected slot on, an empty one, else one without enchantments.
        let stacks = w.host.local_inventory().unwrap_or_default();
        let from = w.selected();
        let order = || (0..9).map(|i| (from + i) % 9);
        let hotbar = order()
            .find(|&i| slots[i].is_none())
            .or_else(|| order().find(|&i| stacks[i].as_ref().is_some_and(|s| s.enchantments().is_empty())))
            .unwrap_or(from);
        let menu = w.player.and_then(|p| p.container_menu(w.host));
        // The inventory menu numbers the main inventory (9..36) as the inventory does.
        let swap = MenuClick::Swap { slot, with: SwapWith::Hotbar(hotbar as u8) };
        if !menu.is_some_and(|m| m.click(self.host_mut(), &[swap])) {
            return Err(tr!("hand.busy"));
        }
        self.select(hotbar);
        Ok(())
    }
}

/// What the hands remember between ticks.
#[derive(Default)]
struct Mind {
    /// The tick a click went out in: its look is given back once that tick is over.
    clicked: Option<u64>,
    next_print: u64,
    /// The tick each hotbar slot was last used by the printer.
    hotbar_used: [u64; 9],
    /// Easy place, as the tick left it for the clicks the game makes next: whether the game would
    /// place something of its own, and whether the hand holds the wanted block looked at.
    use_refused: bool,
    use_wanted: bool,
    /// A click was kept from the game: the next tick places the block, or makes the click after all.
    use_pressed: bool,
    /// The use button is held since a click.
    use_held: bool,
    /// Easy place has this click: the game makes nothing of it until the button is let go.
    use_taken: bool,
    /// The tick the next placement of a held button may come.
    easy_next: u64,
    /// The item last asked for and until when that waits.
    easy_pick: Option<(String, u64)>,
    /// The mod's own click waits for the game to make it, this tick: `use_key` lets it through.
    own_click: Option<u64>,
    /// The item a middle click asked for, taken in hand in the next tick.
    pick: Option<String>,
}

thread_local! {
    static MIND: RefCell<Mind> = RefCell::new(Mind::default());
}

fn mind<R>(f: impl FnOnce(&mut Mind) -> R) -> R {
    MIND.with_borrow_mut(f)
}

fn now() -> u64 {
    runtime::with(|s| s.ticks)
}

fn status_at(w: &World<'_>, p: [i32; 3]) -> Option<(Status, BlockState)> {
    runtime::with(|s| runtime::status_at(w, s, p))
}

fn item_for(w: &World<'_>, wanted: &BlockState) -> Option<String> {
    runtime::with(|s| runtime::item_for(w, s, wanted))
}

fn wanted_id(h: &dyn Hands, wanted: &BlockState) -> Option<StateId> {
    let w = h.world();
    runtime::with(|s| runtime::wanted_id(&w, s, wanted))
}

/// The block in the world at `p` with its properties.
fn actual(h: &dyn Hands, p: [i32; 3]) -> Option<BlockState> {
    Some(state_of(h, h.world().block(p)?))
}

fn state_of(h: &dyn Hands, id: StateId) -> BlockState {
    let w = h.world();
    runtime::with(|s| s.blocks.state(&w, id))
}

/// Minecraft's yaw and pitch facing from `eye` towards `at`.
fn yaw_pitch(eye: [f64; 3], at: [f64; 3]) -> (f32, f32) {
    let d = [at[0] - eye[0], at[1] - eye[1], at[2] - eye[2]];
    let horizontal = (d[0] * d[0] + d[2] * d[2]).sqrt();
    ((-d[0]).atan2(d[2]).to_degrees() as f32, (-d[1]).atan2(horizontal).to_degrees() as f32)
}

// ---------------------------------------------------------------- each tick

/// Once a client tick, from the game side.
pub fn tick(h: &mut dyn Hands) {
    if !h.world().in_world() || !runtime::with(|s| s.settings_ready()) {
        mind(|m| m.pick = None);
        return;
    }
    if let Some(item) = mind(|m| m.pick.take())
        && let Err(e) = h.take_in_hand(&item)
    {
        runtime::say(&format!("{}: {e}", item_name(&item)));
    }
    printer_step(h);
    easy_place_step(h);
}

/// Blocks whose use would open a screen or change them, which the printer must not click.
fn interactive(name: &str) -> bool {
    const EXACT: &[&str] = &[
        "minecraft:crafting_table", "minecraft:crafter", "minecraft:lever", "minecraft:repeater", "minecraft:comparator",
        "minecraft:note_block", "minecraft:daylight_detector", "minecraft:anvil", "minecraft:chipped_anvil",
        "minecraft:damaged_anvil", "minecraft:enchanting_table", "minecraft:grindstone", "minecraft:loom",
        "minecraft:cartography_table", "minecraft:smithing_table", "minecraft:stonecutter", "minecraft:cake",
        "minecraft:bell", "minecraft:respawn_anchor", "minecraft:composter", "minecraft:cauldron",
        "minecraft:water_cauldron", "minecraft:lava_cauldron", "minecraft:jukebox", "minecraft:lectern",
        "minecraft:redstone_wire", "minecraft:dragon_egg", "minecraft:beacon", "minecraft:flower_pot",
        "minecraft:chiseled_bookshelf", "minecraft:decorated_pot", "minecraft:vault", "minecraft:trial_spawner",
    ];
    EXACT.contains(&name)
        || [
            "_door", "_trapdoor", "_fence_gate", "_button", "_bed", "_sign", "_hanging_sign", "_shulker_box", "chest", "barrel", "furnace",
            "smoker", "hopper", "dispenser", "dropper", "potted_", "candle", "brewing_stand", "_cake",
        ]
        .iter()
        .any(|p| name.contains(p))
}

/// What the printer does at a spot.
#[derive(Clone, Debug)]
enum Job {
    /// Place the missing block.
    Place,
    /// Click the block that is there with more of its item (half slab to double, candles...).
    Stack,
    /// Click the placed block this many times to set it (repeater delay, comparator mode...).
    Adjust(u32),
}

/// A click: the look the server is told and where it lands.
struct Click {
    yaw: f32,
    pitch: f32,
    hit: Hit,
}

fn printer_step(h: &mut dyn Hands) {
    let now = now();
    // The click went out in an earlier tick: the server gets the player's real look back.
    if mind(|m| m.clicked.is_some_and(|t| t < now)) {
        mind(|m| m.clicked = None);
        h.restore_look();
    }
    let (on, settings) = runtime::with(|s| (s.settings.printer_on && s.slots.iter().any(|x| x.shown) && !s.moving, s.settings.printer));
    if !on || !h.world().playing() || now < mind(|m| m.next_print) {
        return;
    }
    let Some(eye) = h.world().eye() else { return };
    let reach = settings.reach.min(h.world().reach());
    let layer = runtime::with(|s| s.layer);
    let feet = [eye[0].floor() as i32, (eye[1] - 1.62).floor() as i32, eye[2].floor() as i32];

    // Everything there is to do in reach, bottom up and nearest first...
    let mut jobs: Vec<(u8, bool, i32, bool, usize, [i32; 3], BlockState, Job)> = Vec::new();
    let held = h.world().held();
    let mut waiting = None;
    let mut unsupported = 0usize;
    let mut pillar = None;
    let mut stuck = 0usize;
    for (order, p) in printer::positions_in_reach(eye, reach).into_iter().enumerate() {
        if !layer.contains(p[1]) || !h.world().loaded(p) || runtime::with(|s| s.recent.blocked(p, now, settings.retry_ticks)) {
            continue;
        }
        let Some((status, wanted)) = status_at(&h.world(), p) else { continue };
        if wanted.is_air() || matches!(wanted.name.as_str(), "minecraft:water" | "minecraft:lava" | "minecraft:bubble_column") {
            continue;
        }
        let mut needs_air = false;
        let job = match status {
            Status::Missing => {
                // The other half of a door or bed comes with its first half.
                if materials::items_for_state(&wanted) == 0 || p == feet || p == [feet[0], feet[1] + 1, feet[2]] {
                    continue;
                }
                // Sand, gravel, anvils...: only onto something, or they fall.
                if printer::falls(&wanted) {
                    let below = [p[0], p[1] - 1, p[2]];
                    let f = h.facts(below);
                    if f.air || f.replaceable || f.fluid {
                        let comes = status_at(&h.world(), below).is_some_and(|(_, w)| !w.is_air());
                        waiting = Some(if comes {
                            tr!("printer.waits_below", item_name(&wanted.name), p[0], p[1], p[2])
                        } else {
                            tr!("printer.would_fall", item_name(&wanted.name), p[0], p[1], p[2])
                        });
                        continue;
                    }
                }
                // An observer waits for the block it watches, or placing that would fire it;
                // not when that block couldn't be placed.
                if let Some(d) = printer::observed(&wanted) {
                    let watched = [p[0] + d[0], p[1] + d[1], p[2] + d[2]];
                    let stuck = runtime::with(|s| s.recent.blocked(watched, now, settings.retry_ticks));
                    if !stuck && status_at(&h.world(), watched).is_some_and(|(st, w)| st == Status::Missing && !w.is_air()) {
                        waiting = Some(tr!("printer.observer", p[0], p[1], p[2]));
                        continue;
                    }
                }
                // No real block with a face in view: without air place it can only wait for one.
                needs_air = !has_support(h, eye, reach, p, &wanted);
                if needs_air && !settings.air_place {
                    unsupported += 1;
                    if pillar.is_none()
                        && let Some(axis) = wanted.prop("axis")
                        && has_support(h, eye, reach, p, &BlockState::air())
                    {
                        pillar = Some(tr!("printer.axis", item_name(&wanted.name), p[0], p[1], p[2], axis));
                    }
                    continue;
                }
                Job::Place
            }
            Status::WrongState => {
                let Some(actual) = actual(h, p) else { continue };
                if verify::upgradable(&wanted, &actual) {
                    Job::Stack
                } else if let Some(n) = verify::config_clicks(&wanted, &actual) {
                    Job::Adjust(n)
                } else {
                    continue;
                }
            }
            _ => continue,
        };
        if !matches!(job, Job::Adjust(_)) {
            let key = stuck_key(h, eye, p, &wanted);
            if runtime::with(|s| s.stuck.holds(p, key, now)) {
                stuck += 1;
                continue;
            }
        }
        let other_item = item_for(&h.world(), &wanted) != held;
        jobs.push((printer::place_class(&wanted), needs_air, p[1], other_item, order, p, wanted, job));
    }
    // ...done in redstone's order: plain blocks, then what carries a signal, then what makes one;
    // within that, what has a real block to click against before what needs air place, bottom up,
    // and in each layer what the hand already holds (a change of hand costs a tick), nearest first.
    jobs.sort_by_key(|(class, needs_air, y, other_item, order, ..)| (*class, *needs_air, *y, *other_item, *order));

    let mut note = waiting.or(pillar).unwrap_or_else(|| {
        if unsupported > 0 {
            tr!("printer.unsupported", unsupported)
        } else if stuck > 0 {
            tr!("printer.stuck", stuck)
        } else {
            String::new()
        }
    });
    let deadline = Instant::now() + PRINT_BUDGET;
    for (.., p, wanted, job) in jobs {
        if Instant::now() > deadline {
            break;
        }
        let item = match &job {
            Job::Adjust(_) => None,
            _ => match item_for(&h.world(), &wanted) {
                Some(item) => Some(item),
                None => continue,
            },
        };
        if let Some(item) = &item
            && let Err(e) = can_take(&h.world(), item)
        {
            note = format!("{}: {e}", item_name(item));
            runtime::with(|s| s.recent.mark(p, now));
            continue;
        }
        // The aim first: it only asks what a click would place, with no need of the item in hand,
        // so a block that can't be placed yet doesn't cost a change of hand and a tick.
        let click = match (&job, &item) {
            (Job::Place, Some(item)) => aim_for(h, eye, reach, p, &wanted, item, settings.air_place, PlacementStage::PrinterFirst),
            (Job::Stack, Some(item)) => aim_stack(h, eye, reach, p, &wanted, item, settings.air_place),
            (Job::Adjust(_), _) => aim_block(h, eye, reach, p),
            _ => None,
        };
        let Some(click) = click else {
            let key = stuck_key(h, eye, p, &wanted);
            runtime::with(|s| s.stuck.mark(p, key, now));
            note = tr!("printer.no_way", item_name(&wanted.name), p[0], p[1], p[2]);
            continue;
        };
        if let Some(item) = &item {
            match select(h, item) {
                Err(e) => {
                    note = format!("{}: {e}", item_name(item));
                    runtime::with(|s| s.recent.mark(p, now));
                    continue;
                }
                // The click would go out before the slot change and place what was in hand before:
                // the change goes out this tick, the click the next.
                Ok(true) => {
                    runtime::with(|s| s.printer_note = tr!("printer.taking", item_name(item)));
                    return;
                }
                Ok(false) => {}
            }
        }
        if let Err(e) = do_click(h, &click) {
            runtime::with(|s| s.printer_note = tr!("printer.click_failed", e));
            return;
        }
        let what = match job {
            Job::Place => tr!("printer.placed", item_name(&wanted.name)),
            Job::Stack => tr!("printer.stacked", item_name(&wanted.name)),
            Job::Adjust(n) => tr!("printer.adjusted", item_name(&wanted.name), n),
        };
        runtime::with(|s| {
            if !matches!(job, Job::Adjust(_)) {
                s.placed += 1;
            }
            // Again once the server's answer is in.
            s.recent.mark(p, now);
            s.printer_note = tr!("printer.at", what, p[0], p[1], p[2]);
        });
        mind(|m| m.next_print = now + u64::from(settings.interval.max(1)));
        return;
    }
    if !note.is_empty() {
        runtime::with(|s| s.printer_note = note);
    }
}

// ---------------------------------------------------------------- easy place

/// Whether easy place has a say right now.
fn easy_active(w: &World<'_>) -> bool {
    let (on, shown, moving) = runtime::with(|s| (s.settings.easy_place, s.slots.iter().any(|x| x.shown), s.moving));
    on && shown && !moving && w.playing() && !w.spectator() && !runtime::tool_held(w)
}

/// The block the view asks for, for easy place: the player's own two cells can't take one.
fn easy_target(w: &World<'_>) -> Option<([i32; 3], BlockState)> {
    let eye = w.eye()?;
    let feet = [eye[0].floor() as i32, (eye[1] - 1.62).floor() as i32, eye[2].floor() as i32];
    let (cell, status, wanted) = first_wanted(w, &[feet, [feet[0], feet[1] + 1, feet[2]]])?;
    (status == Status::Missing && materials::items_for_state(&wanted) > 0).then_some((cell, wanted))
}

/// Each tick, before the game acts on its clicks: the block looked at is taken in hand, and after
/// a click, or with the button held, it goes in. What the game may do with the clicks to come is
/// worked out for `use_key`, which can't ask the game's placement.
fn easy_place_step(h: &mut dyn Hands) {
    let (active, held) = (easy_active(&h.world()), h.world().playing() && h.world().use_down());
    let pressed = mind(|m| {
        let pressed = std::mem::take(&mut m.use_pressed) && active;
        m.use_held &= held;
        if pressed || !m.use_held {
            m.use_taken = false;
        }
        (m.use_refused, m.use_wanted) = (false, false);
        pressed
    });
    if !active || h.world().using() {
        return;
    }
    let changing = easy_select(h);
    let refused = easy_place_refuses(h);
    let wanted = !changing && easy_in_hand(&h.world());
    mind(|m| (m.use_refused, m.use_wanted) = (refused, wanted));
    if !pressed && !mind(|m| m.use_held) {
        return;
    }
    let due = pressed || now() >= mind(|m| m.easy_next);
    let placed = !changing && due && easy_place_click(h);
    if placed || refused {
        mind(|m| m.use_taken = true);
    } else if pressed {
        // Not easy place's after all: the click it held back (a chest behind the wanted block...).
        mind(|m| m.own_click = Some(now()));
        let _ = h.host_mut().click_mapping("key.use");
    }
}

/// Whether the hand holds the wanted block looked at.
fn easy_in_hand(w: &World<'_>) -> bool {
    easy_target(w).and_then(|(_, wanted)| item_for(w, &wanted)).is_some_and(|item| w.held() == Some(item))
}

/// Takes the block looked at in hand. True when the hand is changing: the click waits a tick, so
/// it can't go out with what was held before.
fn easy_select(h: &mut dyn Hands) -> bool {
    if runtime::with(|s| s.settings.printer_on) {
        return false;
    }
    let Some((_, wanted)) = easy_target(&h.world()) else { return false };
    let Some(item) = item_for(&h.world(), &wanted) else { return false };
    if h.world().held().as_ref() == Some(&item) {
        mind(|m| m.easy_pick = None);
        return false;
    }
    let now = now();
    if mind(|m| m.easy_pick.as_ref().is_some_and(|(i, until)| *i == item && now < *until)) {
        return true;
    }
    let taken = h.take_in_hand(&item);
    match taken {
        Ok(()) => {
            mind(|m| m.easy_pick = Some((item, now + 5)));
            runtime::with(|s| s.easy_note.clear());
        }
        Err(e) => {
            runtime::with(|s| s.easy_note = format!("{}: {e}", item_name(&item)));
            mind(|m| m.easy_pick = Some((item, now + 20)));
        }
    }
    true
}

/// Places the block the schematic wants where the view first meets one, when it is the item in
/// hand and a click gives exactly that block. True when the click belongs to easy place.
fn easy_place_click(h: &mut dyn Hands) -> bool {
    let Some(eye) = h.world().eye() else { return false };
    let Some((p, wanted)) = easy_target(&h.world()) else { return false };
    let now = now();
    let (interval, air, retry) = runtime::with(|s| (s.settings.easy_interval, s.settings.easy_air, s.settings.printer.retry_ticks));
    // Just clicked and the world hasn't caught up: a second click could make a slab double.
    if runtime::with(|s| s.recent.blocked(p, now, retry)) {
        return true;
    }
    let held = h.world().held();
    if item_for(&h.world(), &wanted) != held {
        return false;
    }
    let Some(item) = held else { return false };
    let reach = h.world().reach();
    let Some(click) = aim_for(h, eye, reach, p, &wanted, &item, air, PlacementStage::Final) else {
        // With air place it would go: then nothing but the missing neighbour is in the way.
        let lonely = !air && aim_for(h, eye, reach, p, &wanted, &item, true, PlacementStage::Final).is_some();
        let name = item_name(&wanted.name);
        let why = if lonely { tr!("easy.lonely", name) } else { tr!("easy.cant", name) };
        runtime::with(|s| s.easy_note = why);
        return false;
    };
    if do_click(h, &click).is_err() {
        return false;
    }
    mind(|m| m.easy_next = now + u64::from(interval.max(1)));
    runtime::with(|s| {
        s.placed += 1;
        s.recent.mark(p, now);
        s.easy_note.clear();
    });
    true
}

/// With easy place active, whether this click would make the game place a block on its own
/// (asked of the game's placement, so food, buckets and an empty hand don't count). With nothing
/// to click yet a block in hand counts too: the aim can move before the game gets to the press.
/// Using a chest, door or lever stays possible; Shift places against them, so not then.
fn easy_place_refuses(h: &mut dyn Hands) -> bool {
    let w = h.world();
    let (Some(item), Some((origin, dir)), Some((yaw, pitch))) = (w.held(), w.aim(), w.look()) else { return false };
    let Some(hit) = w.clip(origin, dir, w.reach()) else {
        return w.places_block(&item);
    };
    let sneaking = w.sneaking();
    if !sneaking && interactive(&h.facts(hit.pos).name) {
        return false;
    }
    h.placement(&hit, yaw, pitch, sneaking, &item).is_some()
}

// ---------------------------------------------------------------- the player's clicks

/// Whether the vanilla mapping `mapping` is bound to mouse button `button` (0 left, 1 right,
/// 2 middle, 3...).
fn bound_to(w: &World<'_>, mapping: &str, button: i32) -> bool {
    let key = match button {
        0 => "key.mouse.left".to_string(),
        1 => "key.mouse.right".to_string(),
        2 => "key.mouse.middle".to_string(),
        n => format!("key.mouse.{}", n + 1),
    };
    w.host.all_keybinds().iter().any(|k| k.owner.is_empty() && k.id == mapping && k.key == key)
}

/// A mouse button pressed while playing, before the game handles it. Whether the mod took it.
pub fn button_pressed(w: &World<'_>, button: i32) -> bool {
    bound_to(w, "key.pickItem", button) && pick_wanted(w)
}

/// The game is about to use what is in the main hand, for a click or a held button. Whether easy
/// place keeps it from that; the mod's own click passes.
pub fn use_key(attempt: InteractionAttempt) -> bool {
    let now = now();
    mind(|m| {
        if attempt != InteractionAttempt::Press {
            m.use_taken |= m.use_refused;
            return m.use_taken;
        }
        if m.own_click.take() == Some(now) {
            return false;
        }
        m.use_held = true;
        m.use_pressed = m.use_taken || m.use_refused || m.use_wanted;
        m.use_pressed
    })
}

/// The first cell along the view (up to the block it hits) where the schematic wants something
/// that isn't there, skipping `skip`.
fn first_wanted(w: &World<'_>, skip: &[[i32; 3]]) -> Option<([i32; 3], Status, BlockState)> {
    let (origin, dir) = w.aim()?;
    let reach = w.reach();
    let limit = w.clip(origin, dir, reach).map_or(reach, |hit| (0..3).map(|i| (hit.point[i] - origin[i]).powi(2)).sum::<f64>().sqrt());
    let layer = runtime::with(|s| s.layer);
    let cell_at = |t: f64| [0, 1, 2].map(|i| (origin[i] + dir[i] * t).floor() as i32);
    let mut last = cell_at(0.0);
    let mut t = 0.0;
    while t < limit {
        t = (t + 0.02).min(limit);
        let cell = cell_at(t);
        if cell == last {
            continue;
        }
        last = cell;
        if !layer.contains(cell[1]) || skip.contains(&cell) {
            continue;
        }
        let Some((status, wanted)) = status_at(w, cell) else { continue };
        if status != Status::Correct
            && !wanted.is_air()
            && !matches!(wanted.name.as_str(), "minecraft:water" | "minecraft:lava" | "minecraft:bubble_column")
        {
            return Some((cell, status, wanted));
        }
    }
    None
}

/// Takes the block the schematic wants where the player looks (in the next tick), like the game's
/// own pick block. Whether the click was taken: not with the overlay off, nor when it isn't on
/// such a block.
pub fn pick_wanted(w: &World<'_>) -> bool {
    if !w.in_world()
        || !runtime::with(|s| s.settings_ready() && s.settings.render && s.slots.iter().any(|x| x.shown))
        || runtime::tool_held(w)
        || w.spectator()
        || w.entity_targeted()
    {
        return false;
    }
    let Some((.., wanted)) = first_wanted(w, &[]) else { return false };
    let Some(item) = item_for(w, &wanted) else { return false };
    mind(|m| m.pick = Some(item));
    true
}

// ---------------------------------------------------------------- clicks

/// Uses the item in hand on the click's block: the game makes the click with its own input, later
/// this tick.
fn do_click(h: &mut dyn Hands, click: &Click) -> Result<(), String> {
    let now = now();
    h.look_at(click.yaw, click.pitch, &click.hit);
    mind(|m| {
        m.clicked = Some(now);
        m.own_click = Some(now);
    });
    h.host_mut().click_mapping("key.use").map_err(|e| format!("{e:?}"))
}

/// Whether `item` can be put in hand: it is in the hotbar, or the player is in creative.
fn can_take(w: &World<'_>, item: &str) -> Result<(), String> {
    if w.creative() {
        return Ok(());
    }
    match w.slots().iter().position(|s| s.as_deref() == Some(item)) {
        Some(0..9) => Ok(()),
        Some(_) => Err(tr!("hand.not_hotbar")),
        None => Err(tr!("hand.none")),
    }
}

/// Whether the block at `support` can be clicked to place against it, and not to use it.
fn clickable(h: &dyn Hands, support: [i32; 3]) -> bool {
    let f = h.facts(support);
    !(f.air || f.replaceable || f.no_outline || interactive(&f.name))
}

/// Whether a real neighbour of `p` shows the eye a face to click.
fn has_support(h: &dyn Hands, eye: [f64; 3], reach: f64, p: [i32; 3], wanted: &BlockState) -> bool {
    let open = h.facts(p).air;
    printer::FACES.iter().any(|&f| {
        (!open || (printer::face_fits(wanted, f) && printer::face_in_view(eye, reach, p, f))) && clickable(h, [p[0] + f[0], p[1] + f[1], p[2] + f[2]])
    })
}

/// What decides whether a block can be placed from here: where the eye is (to a quarter block), the
/// spot and its neighbours, and what is wanted there.
fn stuck_key(h: &dyn Hands, eye: [f64; 3], p: [i32; 3], wanted: &BlockState) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hs = std::collections::hash_map::DefaultHasher::new();
    eye.map(|v| (v * 4.0).floor() as i64).hash(&mut hs);
    {
        let w = h.world();
        w.block(p).hash(&mut hs);
        for f in printer::FACES {
            w.block([p[0] + f[0], p[1] + f[1], p[2] + f[2]]).hash(&mut hs);
        }
    }
    wanted_id(h, wanted).hash(&mut hs);
    hs.finish()
}

/// Puts `item` in hand from the hotbar. In creative only the hotbar is used: an empty slot, or
/// one whose item the schematic doesn't need any more, or the one the printer used longest ago,
/// gets the item. Whether the hand changed.
fn select(h: &mut dyn Hands, item: &str) -> Result<bool, String> {
    let now = now();
    can_take(&h.world(), item)?;
    let items: Vec<Option<String>> = h.world().slots().into_iter().take(9).collect();
    if let Some(i) = items.iter().position(|s| s.as_deref() == Some(item)) {
        let changed = h.world().selected() != i;
        h.select(i);
        mind(|m| m.hotbar_used[i] = now);
        return Ok(changed);
    }
    let needed: HashSet<String> = runtime::with(|s| {
        let Some(slot) = s.sel() else { return HashSet::new() };
        let left = if s.tally().is_some() { &s.missing } else { &slot.totals };
        left.iter().filter(|(_, n)| **n > 0).map(|(k, _)| k.clone()).collect()
    });
    let used = mind(|m| m.hotbar_used);
    let slot = (0..items.len())
        .find(|&i| items[i].is_none())
        .or_else(|| (0..items.len()).filter(|&i| items[i].as_ref().is_some_and(|s| !needed.contains(s))).min_by_key(|&i| used[i]))
        .or_else(|| (0..9).min_by_key(|&i| used[i]))
        .unwrap_or(0);
    h.creative_set(slot, item);
    h.select(slot);
    mind(|m| m.hotbar_used[slot] = now);
    Ok(true)
}

/// What a click may place, for [`would_place`] to accept it.
#[derive(Clone, Copy)]
enum PlacementStage {
    /// The printer's first click into an empty cell: the wanted block, or the start of a stack
    /// that more clicks finish (half a double slab, one of three candles...).
    PrinterFirst,
    /// Another click on a stack with this many clicks left: it must leave fewer.
    Stack(u32),
    /// Easy place: the wanted block in one click.
    Final,
}

/// Asks the game's own placement what a click would place; whether that is (on the way to)
/// `wanted` at `p`.
#[allow(clippy::too_many_arguments)]
fn would_place(h: &mut dyn Hands, p: [i32; 3], wanted: &BlockState, wanted_id: StateId, item: &str, hit: &Hit, yaw: f32, pitch: f32, stage: PlacementStage) -> bool {
    let Some((pos, state)) = h.placement(hit, yaw, pitch, false, item) else { return false };
    if pos != p {
        return false;
    }
    if state == wanted_id {
        return true;
    }
    let got = state_of(h, state);
    match stage {
        PlacementStage::PrinterFirst => verify::placement_ok(wanted, &got) || verify::upgradable(wanted, &got),
        PlacementStage::Stack(remaining) => {
            verify::stack_remaining(wanted, &got).is_some_and(|after| after < remaining)
        }
        PlacementStage::Final => verify::placement_ok(wanted, &got),
    }
}

fn face_axes(f: [i32; 3]) -> (usize, usize, usize) {
    let axis = f.iter().position(|&v| v != 0).unwrap_or(1);
    let (u, v) = match axis {
        0 => (1, 2),
        1 => (0, 2),
        _ => (0, 1),
    };
    (axis, u, v)
}

/// A look and click that make vanilla's placement put `wanted` at `p` (or what `stage` lets
/// count as a step towards it): points on each face of the neighbours, asking the game's own
/// placement what each would place. With `air`, a spot no neighbour can be clicked for is clicked
/// itself ("air place": the clicked block is
/// replaceable, so the placement goes into it), with any look.
#[allow(clippy::too_many_arguments)]
fn aim_for(h: &mut dyn Hands, eye: [f64; 3], reach: f64, p: [i32; 3], wanted: &BlockState, item: &str, air: bool, stage: PlacementStage) -> Option<Click> {
    let wanted_id = wanted_id(h, wanted)?;
    const OFFSETS: [f64; 5] = [0.0, -0.3, 0.3, -0.42, 0.42];
    let open = h.facts(p).air;
    for f in printer::FACES {
        let support = [p[0] + f[0], p[1] + f[1], p[2] + f[2]];
        if (open && !(printer::face_fits(wanted, f) && printer::face_in_view(eye, reach, p, f))) || !clickable(h, support) {
            continue;
        }
        // The face of `support` that touches `p`.
        let centre = [0, 1, 2].map(|i| f64::from(p[i]) + 0.5 + f64::from(f[i]) * 0.5);
        let (_, u, v) = face_axes(f);
        for du in OFFSETS {
            for dv in OFFSETS {
                let mut point = centre;
                point[u] += du;
                point[v] += dv;
                let (yaw, pitch) = yaw_pitch(eye, point);
                let pitch = pitch.clamp(-90.0, 90.0);
                let dir = view_vector(yaw, pitch);
                let Some(hit) = h.clip(eye, dir, reach) else { continue };
                if hit.pos != support && hit.pos != p {
                    continue;
                }
                if would_place(h, p, wanted, wanted_id, item, &hit, yaw, pitch, stage) {
                    return Some(Click { yaw, pitch, hit });
                }
            }
        }
    }
    if !air {
        return None;
    }
    // Air place: a point on one of `p`'s own faces, looked at naturally first, then any look
    // (stairs, signs and the like take their facing from the look, not the face).
    for d in printer::FACES {
        let (axis, _, _) = face_axes(d);
        // Off-centre heights on the sides decide top/bottom halves.
        let heights: &[f64] = if axis == 1 { &[0.0] } else { &[0.0, 0.3, -0.3] };
        for &dy in heights {
            let mut point = [0, 1, 2].map(|i| f64::from(p[i]) + 0.5 + f64::from(d[i]) * 0.5);
            point[1] += dy;
            let dist = (0..3).map(|i| (point[i] - eye[i]).powi(2)).sum::<f64>().sqrt();
            if dist > reach {
                continue;
            }
            let hit = Hit { pos: p, face: d, point };
            let (ny, np) = yaw_pitch(eye, point);
            let natural = std::iter::once((ny, np.clamp(-90.0, 90.0)));
            let any = (0..16).flat_map(|i| [0.0f32, 50.0, -50.0, 90.0, -90.0].map(move |pitch| (i as f32 * 22.5 - 180.0, pitch)));
            for (yaw, pitch) in natural.chain(any) {
                if would_place(h, p, wanted, wanted_id, item, &hit, yaw, pitch, stage) {
                    return Some(Click { yaw, pitch, hit });
                }
            }
        }
    }
    None
}

/// A click with more of its item on the block at `p` that brings it closer to `wanted` (the top
/// half onto a bottom slab, another candle, another face of a vine...): on the block's own
/// outline, else on a neighbour it can grow onto, else (with `air`) straight at a face.
fn aim_stack(h: &mut dyn Hands, eye: [f64; 3], reach: f64, p: [i32; 3], wanted: &BlockState, item: &str, air: bool) -> Option<Click> {
    let wanted_id = wanted_id(h, wanted)?;
    let actual = actual(h, p)?;
    let stage = PlacementStage::Stack(verify::stack_remaining(wanted, &actual)?);
    let outline = h.world().outline(p);
    let cell = [0.0, 0.0, 0.0, 1.0, 1.0, 1.0];
    const OFFSETS: [f64; 3] = [0.0, -0.3, 0.3];
    // Short blocks (snow, candles, slabs) need a ray aimed at their actual outline. The
    // cell faces also give us rays to neighbouring supports for attaching another face.
    for bounds in outline.iter().copied().chain(std::iter::once(cell)) {
        for face in printer::FACES {
            let (axis, u, v) = face_axes(face);
            let mut centre = [0, 1, 2].map(|i| f64::from(p[i]) + (bounds[i] + bounds[i + 3]) * 0.5);
            centre[axis] = f64::from(p[axis]) + bounds[axis + if face[axis] > 0 { 3 } else { 0 }];
            for du in OFFSETS {
                for dv in OFFSETS {
                    let mut point = centre;
                    point[u] += du * (bounds[u + 3] - bounds[u]);
                    point[v] += dv * (bounds[v + 3] - bounds[v]);
                    let (yaw, pitch) = yaw_pitch(eye, point);
                    let pitch = pitch.clamp(-90.0, 90.0);
                    let dir = view_vector(yaw, pitch);
                    if let Some(hit) = h.clip(eye, dir, reach)
                        && would_place(h, p, wanted, wanted_id, item, &hit, yaw, pitch, stage)
                    {
                        return Some(Click { yaw, pitch, hit });
                    }
                    if air && (0..3).map(|i| (point[i] - eye[i]).powi(2)).sum::<f64>() <= reach * reach {
                        let hit = Hit { pos: p, face, point };
                        if would_place(h, p, wanted, wanted_id, item, &hit, yaw, pitch, stage) {
                            return Some(Click { yaw, pitch, hit });
                        }
                    }
                }
            }
        }
    }
    None
}

/// A plain click on the block at `p`, to use it: a repeater's delay, a
/// comparator's mode, a note block's note.
fn aim_block(h: &dyn Hands, eye: [f64; 3], reach: f64, p: [i32; 3]) -> Option<Click> {
    let centre = [f64::from(p[0]) + 0.5, f64::from(p[1]) + 0.1, f64::from(p[2]) + 0.5];
    let (yaw, pitch) = yaw_pitch(eye, centre);
    let pitch = pitch.clamp(-90.0, 90.0);
    let dir = view_vector(yaw, pitch);
    let hit = match h.clip(eye, dir, reach) {
        Some(hit) if hit.pos == p => hit,
        _ => Hit { pos: p, face: [0, 1, 0], point: centre },
    };
    Some(Click { yaw, pitch, hit })
}
