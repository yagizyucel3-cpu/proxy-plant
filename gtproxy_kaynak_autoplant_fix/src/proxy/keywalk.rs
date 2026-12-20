//! Walking with the real keyboard instead of teleporting.
//!
//! The proxy presses `A` / `D` (walk) and `W` (jump) in the Growtopia window
//! with `PostMessage`, the way a player would, so the client moves the
//! character itself and sends its own `State` packets. Nothing is faked on the
//! wire: the position we steer by is the one the client reports.
//!
//! It is closed loop: every time the character enters a new tile the route to
//! the goal is worked out again from where it really is, so a slide, a missed
//! jump or the player's own keys only cost a re-plan. Physics is a small model:
//! walk on the ground, step up one block, jump straight up (through platforms)
//! onto a ledge up to `MAX_JUMP` tiles higher, walk off an edge and fall.
//!
//! On by `/tp human`. Used by auto plant and by `/pvend`, `/pfind`, `/tpto`.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use super::commands::warn;
use super::effect::Effect;
use super::interceptor::Interceptor;
use super::teleport::{passable, tile_of};
use super::world::WorldMap;
use crate::items::ItemNames;

const VK_A: u16 = 0x41;
const VK_D: u16 = 0x44;
const VK_W: u16 = 0x57;

/// Collision types that hold the player up (`items.rs`: 1 solid, 2 platform).
const SOLID: u8 = 1;
const PLATFORM: u8 = 2;
/// Highest ledge a straight jump reaches. Rows of a farm are joined by platforms
/// two tiles apart (one block row + one air row), so this must be at least 2.
const MAX_JUMP: i32 = 2;
/// Deepest fall the planner counts on.
const MAX_FALL: i32 = 60;
/// Tiles looked at by one search.
const MAX_NODES: usize = 40_000;
/// A held key is repeated like the keyboard does.
const REPEAT: Duration = Duration::from_millis(250);
/// How long `W` stays down for one jump, and the time before the next jump.
const JUMP_HOLD: Duration = Duration::from_millis(130);
/// A jump over two or more tiles holds `W` longer.
const HIGH_JUMP_HOLD: Duration = Duration::from_millis(320);
const JUMP_GAP: Duration = Duration::from_millis(700);
/// No new tile for this long counts as stuck; a jump is tried again.
const STUCK_AFTER: Duration = Duration::from_millis(2500);
const MAX_STUCK: u8 = 4;
/// One walk never lasts longer than this.
const MAX_WALK: Duration = Duration::from_secs(90);

#[derive(Debug, Clone, Copy, PartialEq)]
struct Goal {
    target: (i32, i32),
    /// Done when we stand on the ground at most this many tiles from `target`.
    within: i32,
}

#[derive(Debug, Default)]
pub struct KeyWalk {
    goal: Option<Goal>,
    left: bool,
    right: bool,
    last_repeat: Option<Instant>,
    jump_release: Option<Instant>,
    last_jump: Option<Instant>,
    last_tile: Option<(i32, i32)>,
    last_progress: Option<Instant>,
    started: Option<Instant>,
    stuck: u8,
    /// Next tile of the route and the tile it was worked out from.
    plan: Option<((i32, i32), (i32, i32))>,
    /// Printed when the walk ends well; set when a command started it.
    announce: Option<String>,
    /// How the last walk ended, until the caller reads it.
    result: Option<Result<(), String>>,
}

// ── Physics model ────────────────────────────────────────────────────────────

fn supported(map: &WorldMap, items: &ItemNames, x: i32, y: i32) -> bool {
    map.tile(x, y + 1).is_some_and(|t| t.fg != 0 && matches!(items.collision(t.fg as u32), Some(SOLID | PLATFORM)))
}

/// A tile the character can stand in: free, with something under it.
pub fn standing(map: &WorldMap, items: &ItemNames, user: u32, x: i32, y: i32) -> bool {
    passable(map, items, user, x, y, (0, 0)) && supported(map, items, x, y)
}

/// Where one key press can take the character from a standing tile.
fn moves(map: &WorldMap, items: &ItemNames, user: u32, (x, y): (i32, i32)) -> Vec<(i32, i32)> {
    let mut out = Vec::new();
    // Straight up (through platforms or open air) onto the first ledge in reach:
    // this is how the character gets from one farm row to the one above.
    for h in 1..=MAX_JUMP {
        if !passable(map, items, user, x, y - h, (0, -1)) {
            break;
        }
        if standing(map, items, user, x, y - h) {
            out.push((x, y - h));
            break;
        }
    }
    for dx in [-1, 1] {
        let nx = x + dx;
        if !passable(map, items, user, nx, y, (dx, 0)) {
            // A one-block wall: jump onto it.
            if passable(map, items, user, x, y - 1, (0, -1))
                && passable(map, items, user, nx, y - 1, (dx, 0))
                && standing(map, items, user, nx, y - 1)
            {
                out.push((nx, y - 1));
            }
            continue;
        }
        if standing(map, items, user, nx, y) {
            out.push((nx, y));
            continue;
        }
        // Walk off the edge and fall to the first ground.
        for yy in y + 1..=y + MAX_FALL {
            if !passable(map, items, user, nx, yy, (0, 1)) {
                break;
            }
            if standing(map, items, user, nx, yy) {
                out.push((nx, yy));
                break;
            }
        }
    }
    out
}

fn distance(a: (i32, i32), b: (i32, i32)) -> i32 {
    (a.0 - b.0).abs().max((a.1 - b.1).abs())
}

/// Shortest key route from the standing tile `from` to any standing tile at most
/// `within` tiles from `near`, excluding `from`. Empty when we are there already.
pub fn route(map: &WorldMap, items: &ItemNames, user: u32, from: (i32, i32), near: (i32, i32), within: i32) -> Option<Vec<(i32, i32)>> {
    if !standing(map, items, user, from.0, from.1) {
        return None;
    }
    if distance(from, near) <= within {
        return Some(Vec::new());
    }
    let mut came: HashMap<(i32, i32), (i32, i32)> = HashMap::from([(from, from)]);
    let mut queue = VecDeque::from([from]);
    while let Some(cur) = queue.pop_front() {
        for next in moves(map, items, user, cur) {
            if came.contains_key(&next) {
                continue;
            }
            came.insert(next, cur);
            if distance(next, near) <= within {
                let mut path = vec![next];
                let mut at = next;
                while came[&at] != from {
                    at = came[&at];
                    path.push(at);
                }
                path.reverse();
                return Some(path);
            }
            if came.len() < MAX_NODES {
                queue.push_back(next);
            }
        }
    }
    None
}

/// Every standing tile the character can get to from the standing tile `from`,
/// with the number of key moves it takes. Empty when `from` is not a standing tile.
pub fn reach(map: &WorldMap, items: &ItemNames, user: u32, from: (i32, i32)) -> HashMap<(i32, i32), usize> {
    let mut cost: HashMap<(i32, i32), usize> = HashMap::new();
    if !standing(map, items, user, from.0, from.1) {
        return cost;
    }
    cost.insert(from, 0);
    let mut queue = VecDeque::from([from]);
    while let Some(cur) = queue.pop_front() {
        let here = cost[&cur];
        for next in moves(map, items, user, cur) {
            if cost.len() >= MAX_NODES || cost.contains_key(&next) {
                continue;
            }
            cost.insert(next, here + 1);
            queue.push_back(next);
        }
    }
    cost
}

// ── Keys ─────────────────────────────────────────────────────────────────────

fn press(vk: u16, down: bool, repeat: bool) -> bool {
    crate::embed::post_key(vk, down, repeat)
}

fn set_dir(kw: &mut KeyWalk, left: bool, right: bool, now: Instant) {
    if kw.left != left {
        press(VK_A, left, false);
        kw.left = left;
        kw.last_repeat = Some(now);
    }
    if kw.right != right {
        press(VK_D, right, false);
        kw.right = right;
        kw.last_repeat = Some(now);
    }
}

fn release_all(kw: &mut KeyWalk) {
    if kw.left {
        press(VK_A, false, false);
    }
    if kw.right {
        press(VK_D, false, false);
    }
    if kw.jump_release.is_some() {
        press(VK_W, false, false);
    }
    kw.left = false;
    kw.right = false;
    kw.jump_release = None;
}

// ── Public API ───────────────────────────────────────────────────────────────

/// Is a keyboard walk going on?
pub fn active(ic: &Interceptor) -> bool {
    ic.keywalk.goal.is_some()
}

/// How the last walk ended; read once.
pub fn take_result(ic: &mut Interceptor) -> Option<Result<(), String>> {
    if active(ic) {
        return None;
    }
    ic.keywalk.result.take()
}

/// Stops walking and lets go of the keys.
pub fn cancel(ic: &mut Interceptor) {
    release_all(&mut ic.keywalk);
    ic.keywalk.goal = None;
    ic.keywalk.plan = None;
    ic.keywalk.announce = None;
    ic.keywalk.result = None;
}

/// Starts walking to a standing tile at most `within` tiles from `target`.
/// `announce`: text to print when we arrive (a command's own walk); otherwise
/// the caller reads the end with [`take_result`].
pub fn start(ic: &mut Interceptor, target: (i32, i32), within: i32, announce: Option<String>) -> Result<(), String> {
    cancel(ic);
    let (Some(map), Some(pos)) = (ic.world.as_ref(), ic.session.pos) else {
        return Err("world map or position not known yet, move a little first".into());
    };
    let user = ic.session.user_id.unwrap_or(0) as u32;
    let me = tile_of(pos);
    if !standing(map, &ic.items, user, me.0, me.1) {
        return Err("not standing on the ground, wait until you land".into());
    }
    if route(map, &ic.items, user, me, target, within).is_none() {
        return Err(format!("no way to ({}, {}) by walking and jumping", target.0, target.1));
    }
    if !press(VK_W, false, false) {
        return Err("Growtopia window not found: keyboard walk needs the game open".into());
    }
    let now = Instant::now();
    let kw = &mut ic.keywalk;
    kw.goal = Some(Goal { target, within });
    kw.started = Some(now);
    kw.last_progress = Some(now);
    kw.last_tile = Some(me);
    kw.stuck = 0;
    kw.announce = announce;
    Ok(())
}

fn finish(ic: &mut Interceptor, res: Result<(), String>) {
    release_all(&mut ic.keywalk);
    ic.keywalk.goal = None;
    ic.keywalk.plan = None;
    match ic.keywalk.announce.take() {
        Some(done) => match res {
            Ok(()) => ic.emit(Effect::console(format!("`9[proxy]`` {done}"))),
            Err(why) => warn(ic, format!("Walk stopped: {why}")),
        },
        None => ic.keywalk.result = Some(res),
    }
}

/// Called every bridge loop.
pub fn tick(ic: &mut Interceptor, now: Instant) {
    let Some(goal) = ic.keywalk.goal else { return };
    // A jump key is let go after a moment, a held walking key is repeated.
    if ic.keywalk.jump_release.is_some_and(|t| now >= t) {
        press(VK_W, false, false);
        ic.keywalk.jump_release = None;
    }
    if ic.keywalk.last_repeat.is_none_or(|t| now.duration_since(t) >= REPEAT) {
        if ic.keywalk.left {
            press(VK_A, true, true);
        }
        if ic.keywalk.right {
            press(VK_D, true, true);
        }
        ic.keywalk.last_repeat = Some(now);
    }
    if ic.session.world.is_none() || ic.world.is_none() {
        return finish(ic, Err("left the world".into()));
    }
    if ic.keywalk.started.is_some_and(|s| now.duration_since(s) > MAX_WALK) {
        return finish(ic, Err("it took too long".into()));
    }
    let Some(pos) = ic.session.pos else { return };
    let me = tile_of(pos);
    let user = ic.session.user_id.unwrap_or(0) as u32;
    let on_ground = ic.world.as_ref().is_some_and(|m| standing(m, &ic.items, user, me.0, me.1));
    if on_ground && distance(me, goal.target) <= goal.within {
        return finish(ic, Ok(()));
    }

    // Progress: a new tile, or stuck for too long.
    if ic.keywalk.last_tile != Some(me) {
        ic.keywalk.last_tile = Some(me);
        ic.keywalk.last_progress = Some(now);
        ic.keywalk.stuck = 0;
    } else if ic.keywalk.last_progress.is_some_and(|t| now.duration_since(t) > STUCK_AFTER) {
        ic.keywalk.stuck += 1;
        ic.keywalk.last_progress = Some(now);
        ic.keywalk.last_jump = None;
        ic.keywalk.plan = None;
        if ic.keywalk.stuck >= MAX_STUCK {
            return finish(ic, Err(format!("stuck at ({}, {})", me.0, me.1)));
        }
    }
    if !on_ground {
        return; // in the air: keep the keys as they are until we land
    }

    let next = match ic.keywalk.plan {
        Some((from, next)) if from == me => next,
        _ => {
            let path = ic.world.as_ref().and_then(|m| route(m, &ic.items, user, me, goal.target, goal.within));
            let Some(&next) = path.as_ref().and_then(|p| p.first()) else {
                return finish(ic, Err(format!("no way on from ({}, {})", me.0, me.1)));
            };
            ic.keywalk.plan = Some((me, next));
            next
        }
    };
    set_dir(&mut ic.keywalk, next.0 < me.0, next.0 > me.0, now);
    let may_jump = ic.keywalk.last_jump.is_none_or(|t| now.duration_since(t) >= JUMP_GAP);
    if next.1 < me.1 && may_jump {
        press(VK_W, true, false);
        let hold = if me.1 - next.1 >= 2 { HIGH_JUMP_HOLD } else { JUMP_HOLD };
        ic.keywalk.jump_release = Some(now + hold);
        ic.keywalk.last_jump = Some(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::proxy::world::{Tile, WorldMap};
    use std::sync::Arc;

    const DIRT: u16 = 2;
    const PLAT: u16 = 4;

    /// Builds a map from rows of text: `#` dirt, `=` platform, anything else empty.
    fn map(rows: &[&str]) -> (WorldMap, ItemNames) {
        let h = rows.len();
        let w = rows[0].len();
        let mut tiles = vec![Tile::default(); w * h];
        for (y, row) in rows.iter().enumerate() {
            for (x, c) in row.chars().enumerate() {
                if c == '#' {
                    tiles[y * w + x].fg = DIRT;
                } else if c == '=' {
                    tiles[y * w + x].fg = PLAT;
                }
            }
        }
        let items = ItemNames::with_collision(&[(DIRT as u32, SOLID), (PLAT as u32, PLATFORM)]);
        (WorldMap { name: "T".into(), width: w as u32, height: h as u32, tiles, last_object_uid: Some(0), objects: Vec::new() }, items)
    }

    #[test]
    fn walks_along_the_ground() {
        let (m, i) = map(&["......", "......", "######"]);
        assert_eq!(route(&m, &i, 0, (0, 1), (4, 1), 0), Some(vec![(1, 1), (2, 1), (3, 1), (4, 1)]));
        // Within reach counts as arrived.
        assert_eq!(route(&m, &i, 0, (0, 1), (4, 1), 2).map(|p| p.len()), Some(2));
        assert_eq!(route(&m, &i, 0, (0, 1), (1, 1), 1), Some(Vec::new()));
    }

    #[test]
    fn steps_up_one_block_but_not_two() {
        let (m, i) = map(&["......", "...#..", "######"]);
        // (3,1) is a one-block step: jump onto it, ground at row 0.
        assert_eq!(route(&m, &i, 0, (0, 1), (5, 1), 0).map(|p| p[2]), Some((3, 0)));
        let (m, i) = map(&["...#..", "...#..", "######"]);
        assert_eq!(route(&m, &i, 0, (0, 1), (5, 1), 0), None);
    }

    #[test]
    fn climbs_through_platforms_to_the_row_above() {
        // Rows of air above dirt, joined by a shaft of platforms two tiles apart.
        let (m, i) = map(&[
            "............",
            "............",
            "==##########",
            "............",
            "==##########",
            "............",
            "############",
        ]);
        let path = route(&m, &i, 0, (11, 5), (11, 1), 0).expect("a way up");
        assert!(path.contains(&(1, 3)) && path.contains(&(1, 1)), "{path:?}");
        assert_eq!(path.last(), Some(&(11, 1)));
        // Every free tile of every row is reachable from the bottom row.
        let r = reach(&m, &i, 0, (11, 5));
        assert!(r.contains_key(&(11, 3)) && r.contains_key(&(5, 1)));
        // The same shaft of plain dirt is no way up.
        let (m, i) = map(&["............", "############", "............", "############", "............", "############"]);
        assert_eq!(route(&m, &i, 0, (11, 4), (11, 0), 0), None);
    }

    #[test]
    fn walks_off_an_edge_and_falls() {
        let (m, i) = map(&["......", "###...", "......", "######"]);
        // From the upper ledge (2,0) to the floor (5,2): off the edge at x=3, fall.
        assert_eq!(route(&m, &i, 0, (2, 0), (5, 2), 0), Some(vec![(3, 2), (4, 2), (5, 2)]));
        // The floor cannot climb back onto the 2-high ledge.
        assert_eq!(route(&m, &i, 0, (5, 2), (0, 0), 0), None);
    }

    #[test]
    fn nothing_from_the_air() {
        let (m, i) = map(&["......", "......", "######"]);
        assert_eq!(route(&m, &i, 0, (2, 0), (4, 1), 0), None);
    }

    #[test]
    fn start_needs_the_world_and_ends_when_there() {
        let (m, i) = map(&["......", "......", "######"]);
        let mut ic = Interceptor::with_items(Arc::new(Config::default()), Arc::new(i));
        ic.world = Some(m);
        ic.session.enter_world("T".into());
        ic.session.pos = Some((0.0, 32.0));
        // Not on Windows (or without the game open) the keys cannot be sent.
        assert!(start(&mut ic, (4, 1), 0, None).is_err());
        // Already there: the walk ends at the first tick.
        ic.keywalk.goal = Some(Goal { target: (0, 1), within: 0 });
        tick(&mut ic, Instant::now());
        assert!(!active(&ic));
        assert_eq!(take_result(&mut ic), Some(Ok(())));
    }
}
