//! Old schematics brought up to date: block states saved by an older game (1.12's numeric-era
//! names, renamed blocks, changed properties) go through the game's own data fixer, and so do the
//! numeric block ids of 1.12 that MCEdit `.schematic` files hold.

use crate::DATA_VERSION;
use crate::world::World;
use horizonmatica_core::{BlockState, Schematic};
use mod_api::{Compound, DataKind, Host, Tag};

/// 1.12.2, the last version with numeric block ids.
const NUMERIC_DATA_VERSION: i32 = 1343;

fn data_fix(w: &World<'_>, kind: DataKind, tag: Tag, from: i32) -> Option<Compound> {
    let Tag::Compound(nbt) = tag else { return None };
    let host: &dyn Host = w.host;
    host.data_fix(kind, nbt, from, DATA_VERSION).ok()
}

/// A block state tag as a state. The fixer's newest format names the fields `id` and `properties`.
fn state_of(tag: &Tag) -> Option<BlockState> {
    let Some(Tag::String(name)) = tag.get("id").or_else(|| tag.get("Name")) else { return None };
    let mut state = BlockState { name: name.to_string_lossy(), properties: Default::default() };
    if let Some(Tag::Compound(props)) = tag.get("properties").or_else(|| tag.get("Properties")) {
        for (k, v) in props {
            if let Tag::String(v) = v {
                state.properties.insert(k.to_string_lossy(), v.to_string_lossy());
            }
        }
    }
    Some(state)
}

/// Today's states of 1.12's `blockId << 4 | data`, `None` for an unknown id: the data fixer turns
/// an old falling block's `TileID`/`Data` into its `BlockState` with vanilla's `BlockStateData`
/// table, and brings that up to date.
pub fn legacy(w: &World<'_>, ids: &[u32]) -> Vec<Option<BlockState>> {
    let state = |&id: &u32| {
        let tag = Tag::compound([
            ("id", Tag::String("minecraft:falling_block".into())),
            ("TileID", Tag::Int((id >> 4) as i32)),
            ("Data", Tag::Byte((id & 0x0F) as i8)),
        ]);
        let fixed = Tag::Compound(data_fix(w, DataKind::Entity, tag, NUMERIC_DATA_VERSION)?);
        state_of(fixed.get("BlockState")?)
    };
    ids.iter().map(state).collect()
}

/// One block state saved in data version `from` as today's game has it.
fn fix_state(w: &World<'_>, state: &BlockState, from: i32) -> Option<BlockState> {
    let mut fields = vec![("Name", Tag::String(state.name.as_str().into()))];
    if !state.properties.is_empty() {
        let props = state.properties.iter().map(|(k, v)| (k.as_str(), Tag::String(v.as_str().into())));
        fields.push(("Properties", Tag::compound(props)));
    }
    state_of(&Tag::Compound(data_fix(w, DataKind::BlockState, Tag::compound(fields), from)?))
}

/// Brings the palettes of a schematic saved by an older game up to date. How many states changed.
pub fn upgrade(w: &World<'_>, schematic: &mut Schematic) -> usize {
    let from = i32::try_from(schematic.data_version).unwrap_or(0);
    if from <= 0 || from >= DATA_VERSION {
        return 0;
    }
    let mut changed = 0;
    for state in schematic.regions.iter_mut().flat_map(|r| &mut r.palette).filter(|s| !s.is_air()) {
        let Some(new) = fix_state(w, state, from) else { continue };
        if new != *state {
            *state = new;
            changed += 1;
        }
    }
    schematic.data_version = i64::from(DATA_VERSION);
    changed
}
