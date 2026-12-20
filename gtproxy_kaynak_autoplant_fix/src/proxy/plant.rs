//! `/plant` window and auto plant.
//!
//! Planting is what the client does when you click an empty tile with a seed
//! selected: a `TileChangeRequest` with `value` = seed id, `int_x/int_y` = the
//! tile and `vec_x/vec_y` = your position (the same shape as the wrench in
//! `surgery.rs`). We send one request per pass, only on tiles the real game
//! would accept: empty, inside your build range, with a solid block below.
//!
//! World mode (default): when nothing is left to plant in reach, it walks to the
//! nearest empty tile that has a solid block below, so the whole world gets
//! planted. At the end it checks the map: every free tile must hold a seed, and
//! the ones the server refused are retried once and then listed.
//!
//! When the seeds run out, auto plant respawns (back to the door, where the
//! seeds you dropped usually lie), walks to the seeds lying in the world, picks
//! them up and walks back to where it started.
//!
//! The next free tile is the one with the shortest real walking route (one
//! flood over the whole map), so a free tile on another row is found even when
//! everything around the character is planted. A tile with no route is only
//! left alone for a while, not for good; when nothing is reachable at all, or a
//! walk gets stuck, auto plant respawns and tries again from the door.
//!
//! Not checked in the real game yet: run `/plant now` once and watch the log
//! before leaving auto plant on.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::protocol::{GamePacketType, GameUpdatePacket, Message};

use super::commands::{say, warn};
use super::dialog::{Dialog, DialogReturn};
use super::effect::Effect;
use super::interceptor::Interceptor;
use super::keywalk;
use super::teleport::{find_path, tile_of, walk, walk_start};
use super::world::{WorldMap, WorldObject};
use crate::items::ItemNames;

pub const MAX_RANGE: u32 = 5;
const DEFAULT_RANGE: u32 = 3;
const MIN_INTERVAL_MS: u64 = 150;
const DEFAULT_INTERVAL_MS: u64 = 300;
/// A tile we asked for is not asked for again this soon.
const RETRY_AFTER: Duration = Duration::from_secs(2);
/// Tiles the server did not accept after this many tries are left alone.
const MAX_TRIES: u8 = 2;
/// Collision type of a full block (`items.rs`: 0 empty, 1 solid, 2 platform).
const SOLID: u8 = 1;
/// Dirt icon, when the seed has none.
const FALLBACK_ICON: u32 = 2;
/// Seeds lying this close to where we stand are asked for in one go.
const PICKUP_RANGE: u32 = 2;
/// Pickup requests sent for one pile of seeds.
const MAX_PILES: usize = 20;
/// After arriving, wait before asking, and wait between asks.
const ARRIVE_WAIT: Duration = Duration::from_millis(400);
const PICK_GAP: Duration = Duration::from_millis(150);
/// After the last ask, wait for the server to answer before looking at the backpack.
const SETTLE: Duration = Duration::from_millis(1500);
/// Walks to pick up seeds that brought nothing, before giving up.
const MAX_FETCH_TRIES: u8 = 3;
/// A free tile with no route is left alone this long, then looked at again.
const SKIP_FOR: Duration = Duration::from_secs(20);
/// After a respawn, wait for the server to move us to the door.
const RESPAWN_WAIT: Duration = Duration::from_millis(2500);
/// Respawns in a row (stuck walks) before auto plant gives up.
const MAX_STUCK_RESPAWNS: u8 = 3;

/// What auto plant is doing now.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
enum Phase {
    #[default]
    Planting,
    /// Walking to the seeds and picking them up, until this moment.
    Fetching(Instant),
    /// Walking (back to where we left off, or to the next free tile), until this moment.
    Moving(Instant),
    /// Respawn sent; waiting for the server to put us at the door, until this moment.
    Respawning(Instant),
    /// Walking with the keyboard (`/tp human`); goes on when the walk is over.
    Walking(After),
}

/// What follows a keyboard walk.
#[derive(Debug, Clone, Copy, PartialEq)]
enum After {
    /// Plant on from here.
    Plant,
    /// Back at the tile where the seeds were fetched from: forget what was asked.
    Home,
    /// Next to the seeds: pick them up.
    Pickup,
}

#[derive(Debug, Clone)]
pub struct Plant {
    pub auto: bool,
    pub seed: Option<u32>,
    pub range: u32,
    pub interval: Duration,
    /// Pick seeds up from the ground when the backpack has none left.
    pub restock: bool,
    /// Respawn (to the door) when the seeds run out, nothing is reachable or a walk is stuck.
    pub respawn: bool,
    /// Plant the whole world, walking from free tile to free tile.
    pub world_mode: bool,
    /// Only rows `min_y..=max_y` (tile rows, 0 = top) are planted.
    pub min_y: i32,
    pub max_y: i32,
    /// Tile where we left off to pick seeds up; we walk back there after.
    home: Option<(i32, i32)>,
    /// Free tiles we cannot use for now (no access, no way there), and since when.
    skipped: HashMap<(i32, i32), Instant>,
    /// We respawned for the current seed pick-up already.
    respawned: bool,
    /// We respawned because no free tile was reachable, and nothing was planted since.
    respawned_unreachable: bool,
    /// Respawns after stuck walks, since the last planted seed.
    stuck_respawns: u8,
    /// Tiles asked for in this run.
    requested: usize,
    /// The refused tiles were already tried a second time.
    rechecked: bool,
    phase: Phase,
    fetch_tries: u8,
    last_pass: Option<Instant>,
    /// Tile -> (last request, tries).
    asked: HashMap<(i32, i32), (Instant, u8)>,
}

impl Default for Plant {
    fn default() -> Self {
        Self {
            auto: false,
            seed: None,
            range: DEFAULT_RANGE,
            interval: Duration::from_millis(DEFAULT_INTERVAL_MS),
            restock: true,
            respawn: true,
            world_mode: true,
            min_y: 0,
            max_y: i32::MAX,
            home: None,
            skipped: HashMap::new(),
            respawned: false,
            respawned_unreachable: false,
            stuck_respawns: 0,
            requested: 0,
            rechecked: false,
            phase: Phase::Planting,
            fetch_tries: 0,
            last_pass: None,
            asked: HashMap::new(),
        }
    }
}

fn distance(a: (i32, i32), b: (i32, i32)) -> u32 {
    (a.0 - b.0).unsigned_abs().max((a.1 - b.1).unsigned_abs())
}

/// Seeds are the only items named "... Seed".
fn is_seed(ic: &Interceptor, id: u32) -> bool {
    ic.items.name(id).to_ascii_lowercase().ends_with(" seed")
}

/// Range really used: ours, but never beyond what the server gave us.
fn effective_range(ic: &Interceptor) -> u32 {
    match ic.teleport.build_range {
        Some(r) => ic.plant.range.min(r as u32),
        None => ic.plant.range,
    }
}

/// Is the free tile (still) being left alone?
fn is_skipped(ic: &Interceptor, tile: (i32, i32), now: Instant) -> bool {
    ic.plant.skipped.get(&tile).is_some_and(|at| now.duration_since(*at) < SKIP_FOR)
}

/// An empty tile with a solid block below, inside the chosen rows.
fn is_open(ic: &Interceptor, map: &WorldMap, x: i32, y: i32) -> bool {
    if y < ic.plant.min_y || y > ic.plant.max_y {
        return false;
    }
    let (Some(tile), Some(below)) = (map.tile(x, y), map.tile(x, y + 1)) else { return false };
    tile.fg == 0 && below.fg != 0 && ic.items.collision(below.fg as u32) == Some(SOLID)
}

/// The tiles worth planting on now from where we stand, nearest first.
fn spots(ic: &Interceptor, now: Instant) -> Vec<(i32, i32)> {
    let (Some(map), Some(pos)) = (ic.world.as_ref(), ic.session.pos) else { return Vec::new() };
    let me = tile_of(pos);
    let range = effective_range(ic) as i32;
    let user = ic.session.user_id.and_then(|u| u32::try_from(u).ok());
    let mut out = Vec::new();
    for y in me.1 - range..=me.1 + range {
        for x in me.0 - range..=me.0 + range {
            if !is_open(ic, map, x, y) || is_skipped(ic, (x, y), now) {
                continue;
            }
            if user.is_some_and(|u| !map.has_access(x, y, u)) {
                continue;
            }
            if let Some((at, tries)) = ic.plant.asked.get(&(x, y)) {
                if *tries >= MAX_TRIES || now.duration_since(*at) < RETRY_AFTER {
                    continue;
                }
            }
            out.push((x, y));
        }
    }
    out.sort_by_key(|&(x, y)| (distance((x, y), me), y, x));
    out
}

/// What is left to plant in the whole world.
struct Scan {
    /// Free tiles that can be asked for now.
    open: Vec<(i32, i32)>,
    /// Some tile was asked for a moment ago and the answer may still come.
    pending: bool,
    /// Free tiles that stay empty: refused twice, no access, or unreachable.
    left: Vec<(i32, i32)>,
}

fn scan_world(ic: &Interceptor, now: Instant) -> Scan {
    let mut scan = Scan { open: Vec::new(), pending: false, left: Vec::new() };
    let Some(map) = ic.world.as_ref() else { return scan };
    for y in 0..map.height as i32 {
        for x in 0..map.width as i32 {
            if !is_open(ic, map, x, y) {
                continue;
            }
            if is_skipped(ic, (x, y), now) {
                scan.left.push((x, y));
                continue;
            }
            match ic.plant.asked.get(&(x, y)) {
                Some((_, tries)) if *tries >= MAX_TRIES => scan.left.push((x, y)),
                Some((at, _)) if now.duration_since(*at) < RETRY_AFTER => scan.pending = true,
                _ => scan.open.push((x, y)),
            }
        }
    }
    scan
}

/// Sends one planting request; returns whether there was something to plant.
pub fn plant_once(ic: &mut Interceptor, now: Instant) -> bool {
    let Some(seed) = ic.plant.seed else { return false };
    if ic.inventory.slots > 0 && ic.inventory.count(seed) == 0 {
        return false;
    }
    let Some(&(x, y)) = spots(ic, now).first() else { return false };
    let (px, py) = ic.session.pos.unwrap_or_default();
    let pkt = GameUpdatePacket {
        packet_type: GamePacketType::TileChangeRequest,
        value: seed,
        vec_x: px,
        vec_y: py,
        int_x: x,
        int_y: y,
        ..Default::default()
    };
    ic.emit(Effect::ToServer(Message::Game(pkt).encode()));
    tracing::info!("plant: seed {seed} at ({x}, {y}) from ({px:.0}, {py:.0}), try {}", ic.plant.asked.get(&(x, y)).map_or(1, |a| a.1 + 1));
    let tries = ic.plant.asked.get(&(x, y)).map_or(0, |a| a.1);
    if tries == 0 {
        ic.plant.requested += 1;
    }
    ic.plant.asked.insert((x, y), (now, tries + 1));
    ic.plant.stuck_respawns = 0;
    ic.plant.respawned_unreachable = false;
    true
}

/// Out of seeds: the backpack is known and holds none.
fn out_of_seeds(ic: &Interceptor, seed: u32) -> bool {
    ic.inventory.slots > 0 && ic.inventory.count(seed) == 0
}

fn stop(ic: &mut Interceptor, why: impl Into<String>) {
    keywalk::cancel(ic);
    ic.plant.auto = false;
    ic.plant.phase = Phase::Planting;
    ic.plant.fetch_tries = 0;
    ic.plant.respawned = false;
    warn(ic, why);
}

/// Respawns (back to the door) and waits for the server to move us.
fn respawn_now(ic: &mut Interceptor, now: Instant, why: impl Into<String>) {
    keywalk::cancel(ic);
    ic.plant.skipped.clear();
    ic.emit(Effect::respawn());
    ic.plant.phase = Phase::Respawning(now + RESPAWN_WAIT);
    tracing::info!("plant: respawn sent");
    say(ic, why);
}

/// A walk failed: respawn and go on from the door a few times, then give up.
fn recover(ic: &mut Interceptor, now: Instant, why: &str) {
    if ic.plant.respawn && ic.plant.stuck_respawns < MAX_STUCK_RESPAWNS {
        ic.plant.stuck_respawns += 1;
        return respawn_now(ic, now, format!("Walking failed ({why}): respawning to the door"));
    }
    stop(ic, format!("Auto plant stopped, walking failed: {why}"));
}

/// Tile an object lies on (its position is the top-left of a small sprite).
fn object_tile(o: &WorldObject) -> (i32, i32) {
    (((o.x + 8.0) / 32.0).floor() as i32, ((o.y + 8.0) / 32.0).floor() as i32)
}

/// A path to the tile itself or a reachable neighbour, the shortest one.
fn stand_at(map: &WorldMap, items: &ItemNames, user: u32, start: (i32, i32), target: (i32, i32)) -> Option<Vec<(i32, i32)>> {
    // Standing next to the tile is preferred to standing on it.
    [(-1, 0), (1, 0), (0, -1), (0, 1), (0, 0)]
        .into_iter()
        .filter_map(|(dx, dy)| {
            let path = find_path(map, items, user, start, (target.0 + dx, target.1 + dy))?;
            Some((path.len() * 2 + usize::from((dx, dy) == (0, 0)), path))
        })
        .min_by_key(|(cost, _)| *cost)
        .map(|(_, path)| path)
}

/// Called every bridge loop.
pub fn tick(ic: &mut Interceptor, now: Instant) {
    if !ic.plant.auto || ic.session.world.is_none() || ic.world.is_none() {
        return;
    }
    match ic.plant.phase {
        Phase::Fetching(until) => {
            if now >= until {
                finish_fetch(ic, now);
            }
            return;
        }
        Phase::Moving(until) | Phase::Respawning(until) => {
            if now >= until {
                ic.plant.phase = Phase::Planting;
            }
            return;
        }
        Phase::Walking(after) => {
            match keywalk::take_result(ic) {
                None => {}
                Some(Err(why)) => recover(ic, now, &why),
                Some(Ok(())) => match after {
                    After::Pickup => pickup(ic, now),
                    After::Home => {
                        ic.plant.asked.clear();
                        ic.plant.phase = Phase::Moving(now + ARRIVE_WAIT);
                    }
                    After::Plant => ic.plant.phase = Phase::Moving(now + ARRIVE_WAIT),
                },
            }
            return;
        }
        Phase::Planting => {}
    }
    if ic.plant.last_pass.is_some_and(|t| now < t + ic.plant.interval) {
        return;
    }
    ic.plant.last_pass = Some(now);
    let Some(seed) = ic.plant.seed else {
        return stop(ic, "Pick a seed first: /plant seed <name>");
    };
    if out_of_seeds(ic, seed) {
        if ic.plant.restock {
            return begin_fetch(ic, now, seed);
        }
        let name = ic.items.name(seed);
        return stop(ic, format!("Out of {name}: auto plant stopped"));
    }
    if plant_once(ic, now) {
        return;
    }
    if ic.plant.world_mode {
        next_spot(ic, now);
    }
}

/// Out of seeds: walks to the nearest reachable seeds on the ground and asks for them.
fn begin_fetch(ic: &mut Interceptor, now: Instant, seed: u32) {
    if ic.plant.fetch_tries >= MAX_FETCH_TRIES {
        return stop(ic, "Could not pick up seeds (backpack full?): auto plant stopped");
    }
    let Some(me) = ic.session.pos.map(tile_of) else { return };
    if ic.plant.respawn && !ic.plant.respawned {
        // The seeds lie near the door: respawn first, then walk from there.
        ic.plant.home = Some(me);
        ic.plant.respawned = true;
        return respawn_now(ic, now, "Out of seeds: respawning to the door to pick them up");
    }
    if !ic.plant.respawned {
        ic.plant.home = Some(me);
    }
    let user = ic.session.user_id.unwrap_or(0) as u32;
    if ic.teleport.human {
        return begin_fetch_keys(ic, seed, me, user);
    }
    let best = {
        let Some(map) = ic.world.as_ref() else { return };
        let mut best: Option<(Vec<(i32, i32)>, (i32, i32))> = None;
        for o in map.objects.iter().filter(|o| o.item as u32 == seed) {
            let at = object_tile(o);
            if let Some(path) = stand_at(map, &ic.items, user, me, at) {
                if best.as_ref().is_none_or(|b| path.len() < b.0.len()) {
                    best = Some((path, at));
                }
            }
        }
        best
    };
    let Some((path, at)) = best else {
        let name = ic.items.name(seed);
        let left = scan_world(ic, now).open.len();
        return stop(ic, format!("No {name} in your backpack or on the ground, {left} free tiles left: auto plant stopped"));
    };
    let Some((start, net_id)) = walk_start(ic) else { return };
    let total = walk(ic, start, &path, net_id);
    let end = path.last().copied().unwrap_or(start);
    let piles: Vec<WorldObject> = ic
        .world
        .as_ref()
        .map(|m| {
            m.objects
                .iter()
                .filter(|o| o.item as u32 == seed && distance(object_tile(o), end) <= PICKUP_RANGE)
                .take(MAX_PILES)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    for (i, o) in piles.iter().enumerate() {
        let pkt = GameUpdatePacket {
            packet_type: GamePacketType::ItemActivateObjectRequest,
            vec_x: o.x,
            vec_y: o.y,
            value: o.uid,
            ..Default::default()
        };
        ic.emit(Effect::ToServer(Message::Game(pkt).encode()).later(total + ARRIVE_WAIT + PICK_GAP * i as u32));
    }
    ic.plant.fetch_tries += 1;
    let wait = total + ARRIVE_WAIT + PICK_GAP * piles.len() as u32 + SETTLE;
    ic.plant.phase = Phase::Fetching(now + wait);
    let name = ic.items.name(seed);
    say(ic, format!("Out of seeds: picking up `w{name}`` at `s({}, {})``", at.0, at.1));
}

/// Keyboard version of [`begin_fetch`]: walk to the nearest reachable seeds, then pick them up.
fn begin_fetch_keys(ic: &mut Interceptor, seed: u32, me: (i32, i32), user: u32) {
    let best = {
        let Some(map) = ic.world.as_ref() else { return };
        let mut best: Option<(usize, (i32, i32))> = None;
        for o in map.objects.iter().filter(|o| o.item as u32 == seed) {
            let at = object_tile(o);
            if let Some(path) = keywalk::route(map, &ic.items, user, me, at, 1) {
                if best.is_none_or(|b| path.len() < b.0) {
                    best = Some((path.len(), at));
                }
            }
        }
        best
    };
    let name = ic.items.name(seed);
    let Some((_, at)) = best else {
        let left = scan_world(ic, Instant::now()).open.len();
        return stop(ic, format!("No {name} in your backpack or within walking reach, {left} free tiles left: auto plant stopped"));
    };
    match keywalk::start(ic, at, 1, None) {
        Ok(()) => {
            ic.plant.fetch_tries += 1;
            ic.plant.phase = Phase::Walking(After::Pickup);
            say(ic, format!("Out of seeds: walking to `w{name}`` at `s({}, {})``", at.0, at.1));
        }
        Err(why) => stop(ic, format!("Auto plant stopped: {why}")),
    }
}

/// We stand next to the seeds (keyboard walk): ask for the piles in reach, then wait for the answer.
fn pickup(ic: &mut Interceptor, now: Instant) {
    let (Some(seed), Some(me)) = (ic.plant.seed, ic.session.pos.map(tile_of)) else { return };
    let piles: Vec<WorldObject> = ic
        .world
        .as_ref()
        .map(|m| {
            m.objects.iter().filter(|o| o.item as u32 == seed && distance(object_tile(o), me) <= PICKUP_RANGE).take(MAX_PILES).cloned().collect()
        })
        .unwrap_or_default();
    for (i, o) in piles.iter().enumerate() {
        let pkt = GameUpdatePacket {
            packet_type: GamePacketType::ItemActivateObjectRequest,
            vec_x: o.x,
            vec_y: o.y,
            value: o.uid,
            ..Default::default()
        };
        ic.emit(Effect::ToServer(Message::Game(pkt).encode()).later(ARRIVE_WAIT + PICK_GAP * i as u32));
    }
    ic.plant.phase = Phase::Fetching(now + ARRIVE_WAIT + PICK_GAP * piles.len() as u32 + SETTLE);
}

/// Picking up is over: if seeds came, walk back and plant on.
fn finish_fetch(ic: &mut Interceptor, now: Instant) {
    ic.plant.phase = Phase::Planting;
    let Some(seed) = ic.plant.seed else { return };
    if out_of_seeds(ic, seed) {
        return; // the next pass tries again, up to MAX_FETCH_TRIES
    }
    ic.plant.fetch_tries = 0;
    ic.plant.respawned = false;
    let (Some(home), Some(me)) = (ic.plant.home, ic.session.pos.map(tile_of)) else { return };
    if home == me {
        return;
    }
    if ic.teleport.human {
        match keywalk::start(ic, home, 1, None) {
            Ok(()) => ic.plant.phase = Phase::Walking(After::Home),
            Err(why) => warn(ic, format!("Can't walk back to where planting started, planting from here ({why})")),
        }
        return;
    }
    let user = ic.session.user_id.unwrap_or(0) as u32;
    let path = ic.world.as_ref().and_then(|m| find_path(m, &ic.items, user, me, home));
    let Some(path) = path else {
        return warn(ic, "Can't walk back to where planting started, planting from here");
    };
    let Some((start, net_id)) = walk_start(ic) else { return };
    let total = walk(ic, start, &path, net_id);
    ic.plant.phase = Phase::Moving(now + total + ARRIVE_WAIT);
    ic.plant.asked.clear();
}

/// Cheapest way to stand next to the free tile `t`: its cost in `reach`, or `None`.
fn stand_cost(reach: &HashMap<(i32, i32), usize>, t: (i32, i32), human: bool) -> Option<usize> {
    let near: &[(i32, i32)] = if human {
        &[(0, 0), (-1, 0), (1, 0), (0, -1), (0, 1), (-1, -1), (1, -1), (-1, 1), (1, 1)]
    } else {
        &[(0, 0), (-1, 0), (1, 0), (0, -1), (0, 1)]
    };
    near.iter().filter_map(|&(dx, dy)| reach.get(&(t.0 + dx, t.1 + dy)).copied()).min()
}

/// Nothing left in reach: walk to the free tile with the shortest way (on any row), or finish.
fn next_spot(ic: &mut Interceptor, now: Instant) {
    let scan = scan_world(ic, now);
    if scan.open.is_empty() {
        if scan.pending {
            return; // answers of the last requests are still coming
        }
        if !scan.left.is_empty() && !ic.plant.rechecked {
            // One more try for the refused tiles before calling the job done.
            ic.plant.rechecked = true;
            ic.plant.asked.retain(|_, (_, tries)| *tries < MAX_TRIES);
            ic.plant.skipped.clear();
            say(ic, format!("Rechecking `w{}`` tiles the server did not accept", scan.left.len()));
            return;
        }
        return finish(ic, &scan.left);
    }
    let (Some(pos), Some(map)) = (ic.session.pos, ic.world.as_ref()) else { return };
    let me = tile_of(pos);
    let user = ic.session.user_id.unwrap_or(0) as u32;
    let human = ic.teleport.human;
    if human && !keywalk::standing(map, &ic.items, user, me.0, me.1) {
        return; // still in the air
    }
    // One flood from where we stand: every free tile on every row gets its real distance.
    let reach = if human { keywalk::reach(map, &ic.items, user, me) } else { super::teleport::reach(map, &ic.items, user, me) };
    let mut ranked: Vec<(usize, (i32, i32))> = Vec::new();
    let mut unreachable = Vec::new();
    for &t in &scan.open {
        let no_access = ic.session.user_id.is_some_and(|u| u32::try_from(u).is_ok_and(|u| !map.has_access(t.0, t.1, u)));
        match stand_cost(&reach, t, human) {
            Some(cost) if !no_access => ranked.push((cost, t)),
            _ => unreachable.push(t),
        }
    }
    ranked.sort_by_key(|&(cost, (x, y))| (cost, y, x));
    let mut go_to = None;
    for &(cost, t) in &ranked {
        if cost == 0 {
            // Already in reach but it was not planted: do not loop on it.
            ic.plant.asked.insert(t, (now, MAX_TRIES));
            continue;
        }
        go_to = Some(t);
        break;
    }
    let Some(t) = go_to else {
        if ranked.is_empty() && !unreachable.is_empty() {
            // Nothing is reachable from here: the door may be a better place to start from.
            if ic.plant.respawn && !ic.plant.respawned_unreachable {
                ic.plant.respawned_unreachable = true;
                return respawn_now(ic, now, format!("No way to the `w{}`` free tiles from here: respawning to the door", unreachable.len()));
            }
            for t in unreachable {
                ic.plant.skipped.insert(t, now);
            }
        }
        return;
    };
    for t in unreachable {
        ic.plant.skipped.insert(t, now);
    }
    if human {
        match keywalk::start(ic, t, 1, None) {
            Ok(()) => ic.plant.phase = Phase::Walking(After::Plant),
            Err(why) => recover(ic, now, &why),
        }
        return;
    }
    let Some(map) = ic.world.as_ref() else { return };
    let Some(path) = stand_at(map, &ic.items, user, me, t).filter(|p| !p.is_empty()) else {
        ic.plant.skipped.insert(t, now);
        return;
    };
    let Some((start, net_id)) = walk_start(ic) else { return };
    let total = walk(ic, start, &path, net_id);
    ic.plant.phase = Phase::Moving(now + total + ARRIVE_WAIT);
}

/// Every free tile is planted, or the rest is listed.
fn finish(ic: &mut Interceptor, left: &[(i32, i32)]) {
    ic.plant.auto = false;
    ic.plant.phase = Phase::Planting;
    let sent = ic.plant.requested;
    if left.is_empty() {
        say(ic, format!("Auto plant done: `w{sent}`` seeds planted, no free tile left"));
        return;
    }
    let list: Vec<String> = left.iter().take(8).map(|(x, y)| format!("({x}, {y})")).collect();
    let more = if left.len() > list.len() { ", ..." } else { "" };
    warn(ic, format!("Auto plant done, but {} tiles stay empty: {}{more}", left.len(), list.join(" ")));
    say(ic, format!("`w{sent}`` seeds planted. Empty tiles: {}{more}", list.join(" ")));
}

/// A world change forgets what we asked for and where we started.
pub fn reset(ic: &mut Interceptor) {
    ic.plant.asked.clear();
    ic.plant.skipped.clear();
    ic.plant.requested = 0;
    ic.plant.rechecked = false;
    ic.plant.home = None;
    ic.plant.phase = Phase::Planting;
    ic.plant.fetch_tries = 0;
    ic.plant.respawned = false;
    ic.plant.respawned_unreachable = false;
    ic.plant.stuck_respawns = 0;
}

fn onoff(b: bool) -> &'static str {
    if b { "`2on``" } else { "`4off``" }
}

fn set_seed(ic: &mut Interceptor, query: &str) {
    let q = match query.trim().to_ascii_lowercase().as_str() {
        "lgrid" | "l grid" | "lasergrid" => "Laser Grid",
        _ => query.trim(),
    };
    let id = q.parse::<u32>().ok().or_else(|| ic.items.find(q)).or_else(|| ic.items.search(q));
    let id = id.map(|id| if is_seed(ic, id) { id } else { ic.items.find(&format!("{} Seed", ic.items.name(id))).unwrap_or(id) });
    match id {
        Some(id) if is_seed(ic, id) => {
            ic.plant.seed = Some(id);
            say(ic, format!("Planting `w{}``", ic.items.name(id)));
        }
        Some(id) => warn(ic, format!("{} is not a seed", ic.items.name(id))),
        None => warn(ic, format!("No item called \"{q}\"")),
    }
}

fn page(ic: &mut Interceptor) {
    let p = ic.plant.clone();
    let seed = p.seed.map(|id| ic.items.name(id)).unwrap_or_default();
    let icon = p.seed.unwrap_or(FALLBACK_ICON);
    let here = spots(ic, Instant::now() + RETRY_AFTER).len();
    let d = Dialog::new("plant")
        .title("Plant", icon)
        .small(&format!("`w{here}`` tiles you can plant on from here."))
        .spacer()
        .checkbox("auto", "`2Enable`` auto plant", p.auto)
        .checkbox("world", "`9Plant the whole world`` (walk to the next free tile)", p.world_mode)
        .checkbox("restock", "`9Pick up`` seeds from the ground when they run out", p.restock)
        .checkbox("respawn", "`9Respawn`` to the door when seeds run out or the way is blocked", p.respawn)
        .small("Seed to plant (name or ID), for example Dirt Seed.")
        .text_input("seed", "Seed:", &seed, 40)
        .small(&format!("Range in tiles, 1 to {MAX_RANGE}. Never more than your build range."))
        .text_input("range", "Range:", &p.range.to_string(), 2)
        .small(&format!("Interval in ms (at least {MIN_INTERVAL_MS})."))
        .text_input("interval", "Interval:", &p.interval.as_millis().to_string(), 5)
        .spacer()
        .button("plant_now", "`wPlant one now``")
        .small(&format!("Auto plant is {}. Shortcuts: /pa, /plant now", onoff(p.auto)));
    super::tools::show(ic, d, "Close", "Save");
}

/// `/plant` opens the window, `/plant now` plants one seed,
/// `/plant seed <item>`, `/plant range <n>`, `/plant on|off`.
pub fn plant(ic: &mut Interceptor, args: &[&str]) {
    match args.first().map(|a| a.to_ascii_lowercase()).as_deref() {
        None => page(ic),
        Some("now") => now_once(ic),
        Some("on") => start(ic),
        Some("world") => {
            ic.plant.world_mode = !ic.plant.world_mode;
            say(ic, format!("Plant the whole world: {}", onoff(ic.plant.world_mode)));
        }
        Some("rows") => match (args.get(1), args.get(2)) {
            (Some(a), None) if a.eq_ignore_ascii_case("all") => {
                (ic.plant.min_y, ic.plant.max_y) = (0, i32::MAX);
                say(ic, "Planting every row");
            }
            (Some(a), Some(b)) => match (a.parse::<i32>(), b.parse::<i32>()) {
                (Ok(a), Ok(b)) if a >= 0 && a <= b => {
                    (ic.plant.min_y, ic.plant.max_y) = (a, b);
                    say(ic, format!("Planting only rows `w{a}`` to `w{b}``"));
                }
                _ => warn(ic, "Rows must be two numbers, the first not above the second"),
            },
            _ => warn(ic, format!("Usage: {0}plant rows <first> <last>, {0}plant rows all", ic.cfg.command.prefix)),
        },
        Some("respawn") => {
            ic.plant.respawn = !ic.plant.respawn;
            say(ic, format!("Respawn when seeds run out or the way is blocked: {}", onoff(ic.plant.respawn)));
        }
        Some("restock") => {
            ic.plant.restock = !ic.plant.restock;
            say(ic, format!("Pick up seeds when they run out: {}", onoff(ic.plant.restock)));
        }
        Some("off") => {
            keywalk::cancel(ic);
            ic.plant.auto = false;
            say(ic, "Auto plant `4off``");
        }
        Some("seed") if args.len() > 1 => set_seed(ic, &args[1..].join(" ")),
        Some("range") => match args.get(1).and_then(|a| a.parse::<u32>().ok()) {
            Some(r) if (1..=MAX_RANGE).contains(&r) => {
                ic.plant.range = r;
                say(ic, format!("Plant range `w{r}`` tiles"));
            }
            _ => warn(ic, format!("Range must be 1-{MAX_RANGE}")),
        },
        Some(_) => warn(ic, format!("Usage: {0}plant, {0}plant now, {0}plant seed <item>, {0}plant range <1-{MAX_RANGE}>, {0}plant on/off, {0}plant restock, {0}plant respawn, {0}plant world, {0}plant rows <first> <last>", ic.cfg.command.prefix)),
    }
}

fn ready(ic: &mut Interceptor) -> bool {
    if ic.world.is_none() {
        warn(ic, "Enter a world first");
    } else if ic.session.pos.is_none() {
        warn(ic, "Move a little first so the proxy knows where you are");
    } else if ic.plant.seed.is_none() {
        warn(ic, format!("Pick a seed first: {}plant seed <name>", ic.cfg.command.prefix));
    } else {
        return true;
    }
    false
}

fn start(ic: &mut Interceptor) {
    if ready(ic) {
        reset(ic);
        ic.plant.auto = true;
        say(ic, format!("Auto plant {} (range {} tiles)", onoff(true), effective_range(ic)));
    }
}

fn now_once(ic: &mut Interceptor) {
    if !ready(ic) {
        return;
    }
    if !plant_once(ic, Instant::now()) {
        warn(ic, "Nothing to plant here (no seed left, or no empty tile with a solid block below)");
    }
}

/// `/pa`: auto plant on/off.
pub fn pa(ic: &mut Interceptor, _: &[&str]) {
    if ic.plant.auto {
        keywalk::cancel(ic);
        ic.plant.auto = false;
        say(ic, "Auto plant `4off``");
    } else {
        start(ic);
    }
}

fn apply_fields(ic: &mut Interceptor, ret: &DialogReturn) {
    let mut problems = Vec::new();
    ic.plant.restock = ret.field("restock") == Some("1");
    ic.plant.respawn = ret.field("respawn") == Some("1");
    ic.plant.world_mode = ret.field("world") == Some("1");
    match ret.field("range").map(str::trim).map(str::parse::<u32>) {
        Some(Ok(r)) if (1..=MAX_RANGE).contains(&r) => ic.plant.range = r,
        None => {}
        _ => problems.push(format!("range must be 1-{MAX_RANGE}")),
    }
    match ret.field("interval").map(str::trim).map(str::parse::<u64>) {
        Some(Ok(ms)) if ms >= MIN_INTERVAL_MS => ic.plant.interval = Duration::from_millis(ms),
        None => {}
        _ => problems.push(format!("interval must be at least {MIN_INTERVAL_MS} ms")),
    }
    let seed = ret.field("seed").unwrap_or_default().trim().to_string();
    if !seed.is_empty() && ic.plant.seed.map(|id| ic.items.name(id)).as_deref() != Some(seed.as_str()) {
        set_seed(ic, &seed);
    }
    if !problems.is_empty() {
        warn(ic, problems.join(", "));
    }
    let want_auto = ret.field("auto") == Some("1");
    if want_auto && !ic.plant.auto {
        start(ic);
    } else if !want_auto {
        ic.plant.auto = false;
    }
}

pub fn on_dialog(ic: &mut Interceptor, ret: &DialogReturn) -> bool {
    if ret.name != "plant" {
        return false;
    }
    apply_fields(ic, ret);
    match ret.button {
        Some("plant_now") => {
            now_once(ic);
            page(ic);
        }
        _ => say(ic, format!("Plant settings saved, auto plant {}", onoff(ic.plant.auto))),
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::proxy::world::{Tile, WorldMap};
    use std::sync::Arc;

    const DIRT: u16 = 2;
    const DIRT_SEED: u32 = 3;

    /// 10x6 world: row 4 is dirt (solid), everything else empty. The player stands at (2, 3).
    fn ic() -> Interceptor {
        let mut cfg = Config::default();
        cfg.log.text = false;
        cfg.log.variant = false;
        let items = crate::items::ItemNames::with_collision(&[(DIRT as u32, SOLID), (DIRT_SEED, 0)]);
        let mut ic = Interceptor::with_items(Arc::new(cfg), Arc::new(items));
        let mut tiles = vec![Tile::default(); 60];
        for x in 0..10 {
            tiles[4 * 10 + x].fg = DIRT;
        }
        ic.world = Some(WorldMap { name: "T".into(), width: 10, height: 6, tiles, last_object_uid: Some(0), objects: Vec::new() });
        ic.session.enter_world("T".into());
        ic.session.pos = Some((2.0 * 32.0, 3.0 * 32.0));
        ic.plant.seed = Some(DIRT_SEED);
        ic.plant.respawn = false;
        ic
    }

    /// Text/action messages sent to the server, as strings.
    fn sent_text(ic: &mut Interceptor) -> Vec<String> {
        ic.take_effects()
            .iter()
            .filter_map(|e| match e {
                Effect::ToServer(b) if b.len() > 4 && b[0] != 4 => Some(String::from_utf8_lossy(&b[4..]).to_string()),
                _ => None,
            })
            .collect()
    }

    fn requests(ic: &mut Interceptor) -> Vec<(u32, i32, i32)> {
        ic.take_effects()
            .iter()
            .filter_map(|e| match e {
                Effect::ToServer(b) => match Message::decode(b) {
                    Some(Message::Game(p)) if p.packet_type == GamePacketType::TileChangeRequest => Some((p.value, p.int_x, p.int_y)),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    #[test]
    fn plants_only_above_solid_blocks_nearest_first() {
        let mut ic = ic();
        assert!(plant_once(&mut ic, Instant::now()));
        assert_eq!(requests(&mut ic), vec![(DIRT_SEED, 2, 3)]);
        // Same tile is not asked again at once; the next nearest follows.
        assert!(plant_once(&mut ic, Instant::now()));
        let r = requests(&mut ic);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].2, 3);
        assert_ne!((r[0].1, r[0].2), (2, 3));
        // Nothing is planted on the dirt row itself or above empty air.
        assert!(spots(&ic, Instant::now()).iter().all(|&(_, y)| y == 3));
    }

    #[test]
    fn stays_inside_the_build_range() {
        let mut ic = ic();
        ic.plant.range = 5;
        ic.teleport.build_range = Some(1);
        let now = Instant::now();
        assert!(spots(&ic, now).iter().all(|&(x, _)| (1..=3).contains(&x)));
    }

    #[test]
    fn gives_up_on_a_tile_the_server_never_accepts() {
        let mut ic = ic();
        ic.plant.range = 1;
        let mut seen = 0;
        for i in 0..20u64 {
            let later = Instant::now() + RETRY_AFTER * (i as u32 + 1);
            let list = spots(&ic, later);
            let Some(&t) = list.first() else { break };
            let tries = ic.plant.asked.get(&t).map_or(0, |a| a.1);
            ic.plant.asked.insert(t, (later, tries + 1));
            seen += 1;
        }
        // 3 tiles in range (x 1..=3 on row 3), 2 tries each.
        assert_eq!(seen, 3 * MAX_TRIES as usize);
    }

    #[test]
    fn auto_plant_stops_without_seeds() {
        let mut ic = ic();
        let mut d = vec![1u8];
        d.extend_from_slice(&36u32.to_le_bytes());
        d.extend_from_slice(&1u16.to_le_bytes());
        d.extend_from_slice(&[242, 0, 1, 0]);
        ic.inventory = crate::proxy::inventory::Inventory::parse(&d).unwrap();
        ic.plant.auto = true;
        tick(&mut ic, Instant::now());
        assert!(!ic.plant.auto);
        assert!(requests(&mut ic).is_empty());
    }

    fn backpack_without_seeds() -> crate::proxy::inventory::Inventory {
        let mut d = vec![1u8];
        d.extend_from_slice(&36u32.to_le_bytes());
        d.extend_from_slice(&1u16.to_le_bytes());
        d.extend_from_slice(&[242, 0, 1, 0]);
        crate::proxy::inventory::Inventory::parse(&d).unwrap()
    }

    /// Uids of the pickup requests queued by `walk` and `begin_fetch`.
    fn pickups(ic: &mut Interceptor) -> Vec<u32> {
        ic.take_effects()
            .iter()
            .filter_map(|e| match e {
                Effect::Later(_, inner) => match &**inner {
                    Effect::ToServer(b) => match Message::decode(b) {
                        Some(Message::Game(p)) if p.packet_type == GamePacketType::ItemActivateObjectRequest => Some(p.value),
                        _ => None,
                    },
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    #[test]
    fn picks_up_dropped_seeds_when_out_and_walks_back() {
        let mut ic = ic();
        ic.session.net_id = Some(1);
        ic.world.as_mut().unwrap().add_object(DIRT_SEED as u16, 8.0 * 32.0, 3.0 * 32.0, 50);
        let uid = ic.world.as_ref().unwrap().objects[0].uid;
        ic.inventory = backpack_without_seeds();
        ic.plant.auto = true;
        let now = Instant::now();
        tick(&mut ic, now);
        assert!(matches!(ic.plant.phase, Phase::Fetching(_)));
        // `stand_at` prefers the tile next to the seeds over the seeds' own tile.
        assert_eq!(tile_of(ic.session.pos.unwrap()), (7, 3));
        assert_eq!(pickups(&mut ic), vec![uid]);
        // Waiting: nothing happens before the pickup time is over.
        tick(&mut ic, now + Duration::from_millis(100));
        assert!(matches!(ic.plant.phase, Phase::Fetching(_)));
        // The seeds arrive; after the wait we walk back to where we started.
        ic.inventory.add(DIRT_SEED, 50);
        tick(&mut ic, now + Duration::from_secs(30));
        assert!(matches!(ic.plant.phase, Phase::Moving(_)));
        assert_eq!(tile_of(ic.session.pos.unwrap()), (2, 3));
        ic.take_effects();
        // Back home: planting goes on.
        let later = now + Duration::from_secs(60);
        tick(&mut ic, later);
        assert_eq!(ic.plant.phase, Phase::Planting);
        let step = ic.plant.interval;
        tick(&mut ic, later + step);
        assert_eq!(requests(&mut ic).len(), 1);
    }

    #[test]
    fn gives_up_when_the_pickup_brings_nothing() {
        let mut ic = ic();
        ic.session.net_id = Some(1);
        ic.world.as_mut().unwrap().add_object(DIRT_SEED as u16, 8.0 * 32.0, 3.0 * 32.0, 50);
        ic.inventory = backpack_without_seeds();
        ic.plant.auto = true;
        let mut t = Instant::now();
        for _ in 0..20 {
            tick(&mut ic, t);
            t += Duration::from_secs(30);
        }
        assert!(!ic.plant.auto);
    }

    #[test]
    fn restock_off_stops_at_once() {
        let mut ic = ic();
        ic.world.as_mut().unwrap().add_object(DIRT_SEED as u16, 8.0 * 32.0, 3.0 * 32.0, 50);
        ic.inventory = backpack_without_seeds();
        ic.plant.restock = false;
        ic.plant.auto = true;
        tick(&mut ic, Instant::now());
        assert!(!ic.plant.auto);
        assert_eq!(ic.plant.phase, Phase::Planting);
    }

    /// Plays the server: every planting request lands, except on the tiles in `refuse`.
    fn serve(ic: &mut Interceptor, refuse: &[(i32, i32)]) {
        for (item, x, y) in requests(ic) {
            if !refuse.contains(&(x, y)) {
                ic.world.as_mut().unwrap().change_tile(x, y, item);
            }
        }
    }

    #[test]
    fn world_mode_plants_every_free_tile_and_checks_for_gaps() {
        let mut ic = ic();
        ic.session.net_id = Some(1);
        ic.session.pos = Some((0.0, 3.0 * 32.0));
        ic.plant.auto = true;
        let mut t = Instant::now();
        for _ in 0..200 {
            tick(&mut ic, t);
            serve(&mut ic, &[]);
            t += Duration::from_millis(700);
            if !ic.plant.auto {
                break;
            }
        }
        assert!(!ic.plant.auto, "should have finished");
        let map = ic.world.as_ref().unwrap();
        for x in 0..10 {
            assert_eq!(map.tile(x, 3).unwrap().fg as u32, DIRT_SEED, "gap at {x}");
        }
        assert_eq!(ic.plant.requested, 10);
    }

    #[test]
    fn refused_tiles_are_retried_once_then_listed() {
        let mut ic = ic();
        ic.session.net_id = Some(1);
        ic.plant.auto = true;
        let mut t = Instant::now();
        for _ in 0..300 {
            tick(&mut ic, t);
            serve(&mut ic, &[(7, 3)]);
            t += Duration::from_secs(1);
            if !ic.plant.auto {
                break;
            }
        }
        assert!(!ic.plant.auto);
        assert!(ic.plant.rechecked);
        assert_eq!(ic.world.as_ref().unwrap().tile(7, 3).unwrap().fg, 0);
        assert_eq!(ic.world.as_ref().unwrap().tile(8, 3).unwrap().fg as u32, DIRT_SEED);
    }

    #[test]
    fn rows_limit_where_it_plants() {
        let mut ic = ic();
        ic.plant.min_y = 0;
        ic.plant.max_y = 2;
        assert!(scan_world(&ic, Instant::now()).open.is_empty());
        ic.plant.max_y = 3;
        assert_eq!(scan_world(&ic, Instant::now()).open.len(), 10);
    }

    #[test]
    fn world_mode_off_stays_where_it_is() {
        let mut ic = ic();
        ic.session.net_id = Some(1);
        ic.session.pos = Some((0.0, 3.0 * 32.0));
        ic.plant.world_mode = false;
        ic.plant.auto = true;
        let mut t = Instant::now();
        for _ in 0..20 {
            tick(&mut ic, t);
            serve(&mut ic, &[]);
            t += Duration::from_secs(1);
        }
        assert_eq!(ic.world.as_ref().unwrap().tile(9, 3).unwrap().fg, 0);
        assert_eq!(tile_of(ic.session.pos.unwrap()), (0, 3));
    }

    #[test]
    fn auto_plant_runs_on_tick() {
        let mut ic = ic();
        ic.plant.auto = true;
        let now = Instant::now();
        tick(&mut ic, now);
        assert_eq!(requests(&mut ic).len(), 1);
        tick(&mut ic, now); // too soon
        assert!(requests(&mut ic).is_empty());
        let step = ic.plant.interval;
        tick(&mut ic, now + step);
        assert_eq!(requests(&mut ic).len(), 1);
    }

    #[test]
    fn respawns_first_when_out_of_seeds() {
        let mut ic = ic();
        ic.session.net_id = Some(1);
        ic.plant.respawn = true;
        ic.world.as_mut().unwrap().add_object(DIRT_SEED as u16, 8.0 * 32.0, 3.0 * 32.0, 50);
        ic.inventory = backpack_without_seeds();
        ic.plant.auto = true;
        let now = Instant::now();
        tick(&mut ic, now);
        assert!(matches!(ic.plant.phase, Phase::Respawning(_)));
        assert!(sent_text(&mut ic).iter().any(|t| t.starts_with("action|respawn")));
        // The server puts us at the door; after the wait the seeds are fetched from there.
        ic.session.pos = Some((0.0, 3.0 * 32.0));
        let later = now + RESPAWN_WAIT + Duration::from_millis(10);
        tick(&mut ic, later);
        assert_eq!(ic.plant.phase, Phase::Planting);
        let step = ic.plant.interval;
        tick(&mut ic, later + step);
        assert!(matches!(ic.plant.phase, Phase::Fetching(_)));
        // Only one respawn per pick-up.
        assert!(!sent_text(&mut ic).iter().any(|t| t.starts_with("action|respawn")));
    }

    /// 12x7 farm: three rows of air above dirt, joined by a shaft (x 0..2) of
    /// platforms two tiles apart, like the real farm world.
    fn farm() -> Interceptor {
        const PLAT: u16 = 4;
        let mut cfg = Config::default();
        cfg.log.text = false;
        cfg.log.variant = false;
        let items = crate::items::ItemNames::with_collision(&[(DIRT as u32, SOLID), (DIRT_SEED, 0), (PLAT as u32, 2)]);
        let mut ic = Interceptor::with_items(Arc::new(cfg), Arc::new(items));
        let (w, h) = (12usize, 7usize);
        let mut tiles = vec![Tile::default(); w * h];
        for y in [2usize, 4, 6] {
            for x in 0..w {
                tiles[y * w + x].fg = if x < 2 && y != 6 { PLAT } else { DIRT };
            }
        }
        // Rows 3 and 5 are fully planted, row 1 (the top one) is free.
        for y in [3usize, 5] {
            for x in 0..w {
                tiles[y * w + x].fg = DIRT_SEED as u16;
            }
        }
        ic.world = Some(WorldMap { name: "F".into(), width: w as u32, height: h as u32, tiles, last_object_uid: Some(0), objects: Vec::new() });
        ic.session.enter_world("F".into());
        ic.session.net_id = Some(1);
        ic.session.pos = Some((10.0 * 32.0, 5.0 * 32.0)); // bottom row, far from the shaft
        ic.plant.seed = Some(DIRT_SEED);
        ic.plant.respawn = false;
        ic
    }

    #[test]
    fn finds_the_free_row_far_above() {
        let mut ic = farm();
        ic.plant.auto = true;
        let mut t = Instant::now();
        for _ in 0..300 {
            tick(&mut ic, t);
            serve(&mut ic, &[]);
            t += Duration::from_millis(700);
            if !ic.plant.auto {
                break;
            }
        }
        assert!(!ic.plant.auto, "should have finished");
        let map = ic.world.as_ref().unwrap();
        for x in 2..12 {
            assert_eq!(map.tile(x, 1).unwrap().fg as u32, DIRT_SEED, "top row gap at {x}");
        }
    }

    #[test]
    fn unreachable_tiles_are_retried_later_not_forgotten() {
        let mut ic = farm();
        ic.plant.auto = true;
        // Seal the shaft: the top row cannot be reached for now.
        let sealed = ic.world.as_ref().unwrap().tile(1, 2).unwrap().fg;
        ic.world.as_mut().unwrap().change_tile(1, 2, DIRT as u32);
        ic.world.as_mut().unwrap().change_tile(0, 2, DIRT as u32);
        let now = Instant::now();
        tick(&mut ic, now);
        assert!(!ic.plant.skipped.is_empty(), "tiles with no way are marked");
        // The way opens again: after the pause the tiles are looked at again.
        ic.world.as_mut().unwrap().change_tile(1, 2, sealed as u32);
        ic.world.as_mut().unwrap().change_tile(0, 2, sealed as u32);
        let t = now + SKIP_FOR + Duration::from_secs(1);
        assert!(!scan_world(&ic, t).open.is_empty());
        assert!(scan_world(&ic, now).open.is_empty(), "still paused right after");
    }

    #[test]
    fn respawns_once_when_nothing_is_reachable_then_lists_the_rest() {
        let mut ic = ic();
        ic.session.net_id = Some(1);
        ic.plant.respawn = true;
        // Planting reaches only the next tile, so the box cannot be planted from outside.
        ic.plant.range = 1;
        // (8, 3) sits in a pocket of dirt: no way in, and no tile next to it to plant from.
        {
            let m = ic.world.as_mut().unwrap();
            for (x, y) in [(7, 2), (8, 2), (9, 2), (7, 3), (9, 3)] {
                m.change_tile(x, y, DIRT as u32);
            }
        }
        ic.plant.auto = true;
        let mut t = Instant::now();
        let mut respawns = 0;
        for _ in 0..300 {
            tick(&mut ic, t);
            // One drain: count the respawns and play the server for the planting requests.
            for e in ic.take_effects() {
                let Effect::ToServer(b) = e else { continue };
                if b.len() > 4 && b[0] != 4 && String::from_utf8_lossy(&b[4..]).starts_with("action|respawn") {
                    respawns += 1;
                } else if let Some(Message::Game(p)) = Message::decode(&b) {
                    if p.packet_type == GamePacketType::TileChangeRequest {
                        ic.world.as_mut().unwrap().change_tile(p.int_x, p.int_y, p.value);
                    }
                }
            }
            t += Duration::from_secs(1);
            if !ic.plant.auto {
                break;
            }
        }
        assert!(!ic.plant.auto, "should have finished");
        assert_eq!(respawns, 1);
        assert_eq!(ic.world.as_ref().unwrap().tile(8, 3).unwrap().fg, 0);
    }
}
