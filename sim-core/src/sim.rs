// The deterministic simulation core: everything that decides where the ship
// goes lives here, advanced exclusively in fixed PHYSICS_DT ticks driven by
// a quantized per-tick InputState. The renderer/main loop supplies inputs
// and reads state; it never touches forces, fuel, damage or colliders.
//
// Determinism contract: given the same initial Keyframe and the same
// sequence of InputState per tick, `Sim` reproduces the same trajectory
// bit-for-bit (same binary). Everything that feeds physics is tick-driven:
// - forces/torques are recomputed and applied every tick from the input
//   (previously they were set once per render frame and persisted across
//   substeps — the sim outcome depended on display refresh rate);
// - fuel burn, hull damage, landing timers and pad refuel/repair advance by
//   PHYSICS_DT, not frame time;
// - the collider sliding windows are keyed off the TRUE body position (the
//   render camera adds interpolation + screen shake) and are stored in
//   BTreeMaps so insertion/removal order — and therefore Rapier handle
//   assignment and solver iteration order — is identical across runs;
// - window syncs happen inside tick(), only when the ship's (segment,
//   layer) changes, so live play and resim perform the identical operation
//   sequence at the identical ticks.
// `resim()` re-runs a hybrid Recording through a fresh Sim, which is what
// makes recorded runs verifiable and shareable as pure input streams.

use glam::Vec2;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};

use crate::engine::{ColHandle, Engine, ShipSpec, World};
use crate::replay::{InputState, Keyframe, Recording, SimParams};
use crate::world::*;

pub const PHYSICS_DT: f32 = 1.0 / 120.0;
// Where every run starts AND where reset/respawn returns: a shared start
// line is what lets the last-run ghost race you (it stands on pad 0).
pub const SPAWN_X: f32 = 0.0;
// How many segments to keep loaded on each side of the ship.
pub const HALF_WINDOW: i64 = 80;
pub const GRAVITY_Y: f32 = -1.62;
pub const THRUST_FORCE: f32 = 8.0; // main engine at full throttle
pub const LINEAR_DAMPING: f32 = 0.2;
pub const ANGULAR_DAMPING: f32 = 3.0;
// Side RCS booster force, applied at the nozzle (x-lever ~0.30 → roughly
// ±1.0 of torque).
pub const RCS_FORCE: f32 = 3.3;
// Touch heading control: PD to the commanded nose direction (see
// docs/control-tuning.md). Now applied per physics tick (120 Hz).
pub const HEADING_KP: f32 = 14.0;
pub const HEADING_KD: f32 = 2.2;
pub const HEADING_TORQUE_MAX: f32 = 6.0;
// Impact grading (per-tick velocity change; a collision impulse lands
// within one tick, while gravity/thrust move v by < 0.05 m/s per tick).
pub const CRASH_DV_SOFT: f32 = 2.5;
pub const CRASH_DV_HARD: f32 = 6.0;
pub const HULL_MAX: f32 = 100.0;
pub const HULL_REPAIR_PER_S: f32 = 20.0;
pub const FUEL_MAX: f32 = 100.0;
pub const FUEL_BURN_MAIN: f32 = 3.5; // units/s at full throttle
pub const FUEL_BURN_RCS: f32 = 1.2;  // units/s while an RCS nozzle fires
// The run ends this long after the tank empties, moving or not
// (`TickReport::fuel_out`; main turns it into the game-over flow so the
// run reaches the submit dialog instead of stranding the player until a
// manual reset). A pad catch inside the window refuels (fuel > 0 resets
// the timer) and cancels it. Detection only: no force depends on it, so
// it isn't part of SimParams.
pub const FUEL_OUT_END_SECS: f32 = 2.5;
// The feet: the leg-pod capsule tips (±0.33, −0.64) plus their 0.09 radius,
// in scaled ship-local units — where the both-feet landing rule (ruleset 2)
// samples the ground, and the same −0.73 foot line the legacy rule uses.
pub const FOOT_X: f32 = 0.33;
pub const FOOT_Y: f32 = -0.73;
// How far above the deck a foot may sit and still count as TOUCHING it
// (ruleset 2): contact slop only — a foot in the air is not on the pad. The
// legacy rule's 0.3 m foot-line tolerance would let a ship tilted to the
// settle limit count with one foot 13 cm up (found on the first probe).
// THIS IS ALSO THE TILT LIMIT: with the feet 2·FOOT_X = 0.66 m apart, both
// within 10 cm of the deck caps the tilt at atan(0.10/0.66) ≈ 8.6°, which is
// why ruleset 2 has no separate upright check — loosen this and the
// allowed landing angle grows with it.
pub const FOOT_TOUCH_M: f32 = 0.10;

// The exact simulation constants this build runs with, serialized into every
// replay blob so a recording can be re-run under the rules it was flown with.
// Ruleset 1 — the LEGACY BASELINE: the values every v3–v5 recording was
// flown under, and what those formats' decoders fill the extension fields
// with. FROZEN forever: when live play moves to a new ruleset, a new
// ruleset_vN() joins the registry and `sim_params()` starts returning it —
// this function must keep returning exactly these numbers (the module
// consts stay their single source; a future ruleset overrides fields on
// top of this baseline rather than editing the consts).
pub fn ruleset_v1() -> SimParams {
    SimParams {
        dt: PHYSICS_DT,
        gravity_y: GRAVITY_Y,
        thrust_force: THRUST_FORCE,
        linear_damping: LINEAR_DAMPING,
        angular_damping: ANGULAR_DAMPING,
        rcs_force: RCS_FORCE,
        heading_kp: HEADING_KP,
        heading_kd: HEADING_KD,
        heading_torque_max: HEADING_TORQUE_MAX,
        fuel_max: FUEL_MAX,
        fuel_burn_main: FUEL_BURN_MAIN,
        fuel_burn_rcs: FUEL_BURN_RCS,
        crash_dv_soft: CRASH_DV_SOFT,
        crash_dv_hard: CRASH_DV_HARD,
        hull_max: HULL_MAX,
        pad_land_time: PAD_LAND_TIME,
        pad_refuel_per_s: PAD_REFUEL_PER_S,
        hull_repair_per_s: HULL_REPAIR_PER_S,
        fuel_out_end_secs: FUEL_OUT_END_SECS,
        land_rule: 0.0,
        ship_sleep: 1.0,
        engine: 0.0,
        min_logic: 1,
    }
}

// Ruleset 2 (pegasus#194 phase 4, 2026-09): the landing that grew out of
// the "my landing didn't register" report — a HALVED settle hold (0.4 s,
// the ring closes twice as fast) that only counts when BOTH FEET are on
// the deck (land_rule 1; the old rule accepted a ship hanging a foot over
// the edge as long as its centre was over the deck). The both-feet
// predicate is new tick logic, so min_logic is 2: clients on logic 1
// refuse these replays cleanly ("update to watch") instead of desyncing.
// And the ship NEVER SLEEPS (`ship_sleep` 0): Rapier's 2 s sleep timer
// used to freeze a crooked touchdown mid-rock on one leg — lunar gravity
// rights the ship slower than the sleep thresholds — so the both-feet
// rule could never be met without a nudge (see SimParams::ship_sleep).
// Everything else is the v1 baseline. FROZEN like every registry entry.
pub fn ruleset_v2() -> SimParams {
    SimParams {
        pad_land_time: 0.4,
        land_rule: 1.0,
        ship_sleep: 0.0,
        min_logic: 2,
        ..ruleset_v1()
    }
}

// Ruleset 3 (2026-09): ruleset 2's rules on the MODERN physics engine —
// rapier 0.35 instead of the 0.23 rulesets 1–2 were recorded with
// (`engine` 1; see engine.rs for why a Rapier bump is a new ruleset and
// not an in-place upgrade). Same numbers everywhere else, so scores stay
// comparable on the merged boards; the solver differs, so a logic-2
// client cannot re-sim these (min_logic 3 — "update to watch"). FROZEN.
pub fn ruleset_v3() -> SimParams {
    SimParams {
        engine: 1.0,
        min_logic: 3,
        ..ruleset_v2()
    }
}

// The ruleset LIVE PLAY runs — what the recorder stamps into new blobs and
// what the backend verifier's registry must contain. Currently ruleset 3;
// a tuning change means adding ruleset_vN() and pointing this at it (see
// issue #194 — never editing a shipped entry).
pub fn sim_params() -> SimParams {
    ruleset_v3()
}

// THE REGISTRY: every ruleset ever shipped, in order — index + 1 is the
// ruleset NUMBER stored on board rows and shown as the "vN" tag. The
// backend verifier boards a submission only if its header equals one of
// these exactly (predetermined tunings — owner rule, issue #194); the
// newest entry must be what `sim_params()` returns. Append-only.
pub fn rulesets() -> Vec<SimParams> {
    vec![ruleset_v1(), ruleset_v2(), ruleset_v3()]
}

// The registry number of a header ruleset (1-based), None if it matches
// no shipped ruleset.
pub fn ruleset_number(params: &SimParams) -> Option<u16> {
    rulesets().iter().position(|r| r == params).map(|i| i as u16 + 1)
}

// The ship's state at a spawn/reset point: standing on the floor (or pad 0
// at the origin), upright, still, tanks full. Fuel/hull are the BASELINE
// maxima; Sim's internal spawn path (`spawn_kf`) overlays its own ruleset's
// maxima on top, so a non-baseline ruleset spawns with the right tanks.
pub fn spawn_keyframe(level: &Level, x: f32) -> Keyframe {
    Keyframe {
        tick: 0,
        x,
        y: level.stand_y(x),
        rot_re: 1.0, // upright: unit complex for angle 0
        rot_im: 0.0,
        vx: 0.0,
        vy: 0.0,
        angvel: 0.0,
        fuel: FUEL_MAX,
        hull: HULL_MAX,
        glow: 0.0,
        land_timer: 0.0,
        visited: 0,
        run_ticks: 0,
    }
}

pub struct Shaft {
    pub handles: Vec<ColHandle>,
    pub walls: [Vec<Vec2>; 2], // left / right wall polylines, world space
}

pub struct Obstacle {
    pub handle: ColHandle,
    pub cx: f32,
    pub cy: f32,
    pub rot: f32,
    pub verts: Vec<Vec2>, // hull vertices (local space), read back from the collider
}

pub struct Pad {
    pub handle: ColHandle,
    pub cx: f32,
    pub y: f32, // deck top (collider line), layer offset applied
}

// What one tick did, for the frame loop's cosmetics (sparks, sounds, shake,
// score flash, RCS puffs). Nothing in here feeds back into the sim.
#[derive(Default)]
pub struct TickReport {
    pub impact: Option<Impact>,
    pub landed: bool,         // settled on a pad past PAD_LAND_TIME
    pub scored: bool,         // first visit registered this tick
    pub heading_torque: f32,  // PD torque applied (for nozzle puffs)
    pub fuel_out: bool,       // stranded dry past FUEL_OUT_END_SECS: run over
    // Run over this tick: a time level's LAST pad visited, or a
    // time-LIMITED level's clock reaching the limit (photo-finish park).
    pub completed: bool,
}

// An impact this tick (dv above CRASH_DV_SOFT). Carries the post-impact
// pose/velocity because a destroying impact parks the wreck immediately —
// by the time the frame loop sees the report, the body is zeroed. The
// heading is the exact unit-complex rotation so the terminal keyframe built
// from it stays bit-faithful.
#[derive(Clone, Copy)]
pub struct Impact {
    pub dv: f32,
    pub damage: f32,
    pub destroyed: bool,
    pub x: f32,
    pub y: f32,
    pub vx: f32,
    pub vy: f32,
    pub rot_re: f32,
    pub rot_im: f32,
    pub angvel: f32,
}

pub struct Sim {
    // The physics engine the header ruleset names (engine.rs) — owns the
    // ship body and every static collider.
    world: World,

    // Sliding collider windows. BTreeMap (not HashMap): iteration order in
    // the sync's retain/insert loops determines Rapier handle assignment,
    // which must be identical across runs for bit-exact resim.
    cave: BTreeMap<(i64, i64), Vec<ColHandle>>,
    pub shafts: BTreeMap<(i64, i64), Shaft>,
    pub obstacles: BTreeMap<(i64, i64), Obstacle>,
    pub pads: BTreeMap<(i64, i64), Pad>,
    synced_at: Option<(i64, i64)>, // (segment, layer) of the last window sync
    terrain_loaded: bool, // hand-drawn worlds load all colliders exactly once

    // The world this sim generates around the ship. Immutable for the sim's
    // lifetime — switching level means a fresh Sim (same rule as a new run).
    pub level: Level,

    // The RULESET this sim runs under — every behavioral constant `tick`
    // reads. Live play uses `sim_params()`; resim/playback build from a
    // recording's header (`Sim::with_rules`). Immutable like `level`.
    pub rules: SimParams,

    // Ship systems (all tick-driven).
    pub fuel: f32,
    pub hull: f32,
    pub score: u32,
    pub max_dist: f32, // farthest |x| this run (the Distance-scoring metric)
    pub run_ticks: u32, // ticks flown this run (the Time-scoring metric)
    pub visited_pads: BTreeSet<(i64, i64)>,
    pub crashed: bool,
    // Run over, controls dead: a time level with every pad visited, or a
    // time-limited level whose clock ran out.
    pub completed: bool,
    land_timer: f32,
    fuel_out_timer: f32,
    prev_vel: (f32, f32),
}

impl Sim {
    // Live play: the current ruleset (`sim_params()`).
    pub fn new(level: Level) -> Sim {
        Sim::with_rules(level, sim_params())
    }

    // Resim/playback/verification: build the sim FROM a recording's header
    // ruleset, so a run replays under the rules it was flown with — the
    // format-v6 contract (issue #194). Under ruleset 1 headers this is
    // bit-identical to `new` (same numbers, same op sequence).
    pub fn with_rules(level: Level, rules: SimParams) -> Sim {
        // The ship body + its three-capsule compound collider live in the
        // engine (engine.rs); the ruleset picks which Rapier builds them.
        let world = World::new(
            Engine::of(&rules),
            &ShipSpec {
                y0: level.stand_y(0.0),
                gravity_y: if level.gravity_y != 0.0 { level.gravity_y } else { rules.gravity_y },
                // A whisper of drag: imperceptible at landing speeds but it
                // caps how much momentum can pile up on a long burn or
                // free-fall.
                linear_damping: rules.linear_damping,
                angular_damping: rules.angular_damping,
                // Ruleset 2+: never sleep — see SimParams::ship_sleep.
                can_sleep: rules.ship_sleep > 0.0,
            },
        );

        let mut sim = Sim {
            world,
            cave: BTreeMap::new(),
            shafts: BTreeMap::new(),
            obstacles: BTreeMap::new(),
            pads: BTreeMap::new(),
            synced_at: None,
            terrain_loaded: false,
            fuel: 0.0, // set by spawn_kf/restore below
            hull: 0.0,
            level,
            rules,
            score: 0,
            max_dist: 0.0,
            run_ticks: 0,
            visited_pads: BTreeSet::new(),
            crashed: false,
            completed: false,
            land_timer: 0.0,
            fuel_out_timer: 0.0,
            prev_vel: (0.0, 0.0),
        };
        // Seed the collider window at the spawn so even the very first tick
        // has ground under the ship.
        let kf = sim.spawn_kf(SPAWN_X);
        sim.restore(&kf);
        sim
    }

    // The spawn keyframe under THIS sim's ruleset + level (tanks at their
    // maxima).
    fn spawn_kf(&self, x: f32) -> Keyframe {
        Keyframe {
            fuel: self.spawn_fuel(),
            hull: self.hull_cap(),
            ..spawn_keyframe(&self.level, x)
        }
    }

    // Effective per-level tunables: the level's own value when it sets one
    // (level file key in Level's doc), else the ruleset's. The HUD gauges
    // and banners read these too — never a const — so per-level tanks and
    // future rulesets render right, in live play and in replays alike.
    pub fn fuel_cap(&self) -> f32 {
        if self.level.fuel_max > 0.0 { self.level.fuel_max } else { self.rules.fuel_max }
    }
    pub fn hull_cap(&self) -> f32 {
        if self.level.hull_max > 0.0 { self.level.hull_max } else { self.rules.hull_max }
    }
    pub fn spawn_fuel(&self) -> f32 {
        if self.level.start_fuel > 0.0 {
            self.level.start_fuel.min(self.fuel_cap())
        } else {
            self.fuel_cap()
        }
    }
    fn thrust_force(&self) -> f32 {
        if self.level.thrust_force > 0.0 { self.level.thrust_force } else { self.rules.thrust_force }
    }
    fn refuel_per_s(&self) -> f32 {
        if self.level.refuel_per_s > 0.0 { self.level.refuel_per_s } else { self.rules.pad_refuel_per_s }
    }

    // Place the ship in the state a Keyframe describes. Used by reset (spawn
    // keyframe) and by resim (a recording's first keyframe). Score/visited
    // pads are session state, not run state — deliberately untouched.
    pub fn restore(&mut self, kf: &Keyframe) {
        self.world.set_gravity_scale(1.0);
        self.world.set_translation(kf.x, kf.y);
        // The keyframe holds the body's original unit complex verbatim, and
        // any re-normalisation or angle round-trip would change its bits
        // (= sub-mm restore drift) — the engine restores it unchecked.
        self.world.set_rotation_unchecked(kf.rot_re, kf.rot_im);
        self.world.set_linvel(kf.vx, kf.vy);
        self.world.set_angvel(kf.angvel);
        self.fuel = kf.fuel;
        self.hull = kf.hull;
        self.crashed = false;
        self.completed = false;
        // The run clock rides in v4 keyframes (it freezes at completion, so
        // it can lag the tick index); v3 reads seed it with the tick.
        self.run_ticks = kf.run_ticks;
        // Hand-drawn pad visits ride in the keyframe bitmask, so a replay
        // seek restores the x/5 counter, beacon colors and the completed
        // flag with the physical state. Procedural levels keep their
        // session-state semantics (mask is always 0 there).
        if let Some(t) = &self.level.terrain {
            let n = t.pads.len().min(64);
            self.visited_pads = (0..n)
                .filter(|i| kf.visited & (1u64 << i) != 0)
                .map(|i| (i as i64, 0))
                .collect();
            self.completed = self.level.scoring == Scoring::Time
                && !t.pads.is_empty()
                && self.visited_pads.len() == t.pads.len();
        } else if self.level.goal_distance > 0.0 {
            // Goal levels: mask bits 0/1 are the finish pads (restored on
            // layer 0 — which y-wrap copy was landed is cosmetic). A set
            // bit means the finish was reached: the run is complete, and
            // the ship sits parked on the deck like a Hollows finish.
            // Regular pad visits keep their session-state semantics.
            for (bit, slot) in [(1u64, GOAL_SLOT_POS), (2u64, GOAL_SLOT_NEG)] {
                if kf.visited & bit != 0 {
                    self.visited_pads.insert((slot, 0));
                } else {
                    self.visited_pads.retain(|&(s, _)| s != slot);
                }
            }
            self.completed =
                self.level.scoring == Scoring::Time && kf.visited & 3 != 0;
        }
        // Time-limited runs: the clock rides in the keyframe, so a restore
        // at or past the limit lands on the frozen finish — completed and
        // parked without gravity, exactly the state the live limit tick
        // left the ship in (see the park in tick()). Without the park a
        // replay seek onto the finish would drop the frozen ship.
        if self.level.time_limit_ticks > 0 && kf.run_ticks >= self.level.time_limit_ticks {
            self.completed = true;
            self.world.set_gravity_scale(0.0);
        }
        self.land_timer = kf.land_timer;
        self.fuel_out_timer = 0.0;
        self.max_dist = kf.x.abs();
        self.prev_vel = (kf.vx, kf.vy);
        self.sync_window(Self::window_key(kf.x, kf.y));
    }

    // Teleport this sim back to a spawn. WARNING: do NOT use this to start a
    // new RECORDED run — a reused sim's collider-handle space differs from
    // the fresh sim a replay uses, and Rapier's contact solve is sensitive
    // to handle numbering (see the fresh-sim regression test). The game
    // creates a fresh Sim per run instead; this is for tests/tools.
    pub fn reset(&mut self, x: f32) {
        let kf = self.spawn_kf(x);
        self.restore(&kf);
    }

    pub fn ship_pose(&self) -> (f32, f32, f32) {
        let (x, y) = self.world.translation();
        (x, y, self.world.angle())
    }

    pub fn ship_vel(&self) -> (f32, f32) {
        self.world.linvel()
    }

    pub fn ship_angvel(&self) -> f32 {
        self.world.angvel()
    }

    // Which physics engine this sim runs on (from its ruleset).
    pub fn engine(&self) -> Engine {
        self.world.engine()
    }

    // Whether the engine has put the ship body to sleep (diagnostics/tests;
    // nothing in tick() reads it — see SimParams::ship_sleep).
    pub fn ship_sleeping(&self) -> bool {
        self.world.is_sleeping()
    }

    // How far the landing settle timer has run toward registration, 0..1
    // (1.0 = registered/held — the timer keeps counting while parked).
    // Presentation-only read: the HUD draws a fill ring around the ship
    // while a landing is registering, so a pilot can SEE the 0.8 s hold
    // instead of guessing it (a field report missed a Hollows visit by two
    // ticks and read it as "the game didn't register my landing").
    pub fn land_progress(&self) -> f32 {
        (self.land_timer / self.rules.pad_land_time).min(1.0)
    }

    pub fn keyframe(&self, tick: u32, glow: f32) -> Keyframe {
        let (x, y) = self.world.translation();
        let (rot_re, rot_im) = self.world.rotation();
        let (vx, vy) = self.ship_vel();
        Keyframe {
            tick,
            x,
            y,
            rot_re, // exact unit-complex heading, not an angle —
            rot_im, // see the Keyframe doc comment in replay.rs
            vx, vy,
            angvel: self.ship_angvel(),
            fuel: self.fuel,
            hull: self.hull,
            glow,
            land_timer: self.land_timer,
            visited: self.visited_mask(),
            run_ticks: self.run_ticks,
        }
    }

    // The pad-visit bitmask for keyframes: bit i = terrain pad i visited on
    // hand-drawn levels; on goal levels bit 0 = the +x finish pad, bit 1 =
    // the −x one (any layer — the y-wrap copies are the same finish); 0 on
    // plain procedural levels — see the Keyframe doc in replay.rs.
    pub fn visited_mask(&self) -> u64 {
        if let Some(t) = &self.level.terrain {
            (0..t.pads.len().min(64))
                .filter(|&i| self.visited_pads.contains(&(i as i64, 0)))
                .fold(0u64, |m, i| m | (1 << i))
        } else if self.level.goal_distance > 0.0 {
            let bit = |slot: i64| self.visited_pads.iter().any(|&(s, _)| s == slot) as u64;
            bit(GOAL_SLOT_POS) | (bit(GOAL_SLOT_NEG) << 1)
        } else {
            0
        }
    }

    // Advance the world by one PHYSICS_DT under `input`.
    pub fn tick(&mut self, input: InputState) -> TickReport {
        // Slide the collider windows when the ship's (segment, layer)
        // changed — keyed off the true body position so live play and resim
        // perform identical window ops at identical ticks.
        {
            let (bx, by, _) = self.ship_pose();
            let key = Self::window_key(bx, by);
            if self.synced_at != Some(key) {
                self.sync_window(key);
            }
        }

        let mut report = TickReport::default();

        // The run clock (Time-scoring metric): counts every tick flown, and
        // freezes at the crash or the completing landing. Ticks only happen
        // once the armed-idle gate opens, so this matches the recorder's
        // tick count.
        if !self.crashed && !self.completed {
            self.run_ticks += 1;
        }

        if !self.crashed && !self.completed {
            // Inputs are COMMANDS (dead once the run is over — a completed
            // ship sits parked on its final pad); the fuel gate lives here
            // so an empty tank behaves identically in live play and resim.
            let rcs_ok = self.fuel > 0.0;
            let throttle = if rcs_ok { input.throttle_f32() } else { 0.0 };
            let rot = if rcs_ok { input.rot } else { 0 };
            let (steer_x, steer_y) = input.steer_f32();
            let steer_mag = (steer_x * steer_x + steer_y * steer_y).sqrt().min(1.0);

            let thrust_force = self.thrust_force();
            self.world.reset_forces();
            self.world.reset_torques();
            let a = self.world.angle();

            if throttle > 0.0 {
                let f = thrust_force * throttle;
                self.world.add_force(-a.sin() * f, a.cos() * f);
            }

            // Manual rate rotation: fire a side RCS booster at the nozzle
            // (off-center, gas out −Y local) so the ship pivots about where
            // the boosters actually push. Left nozzle (rot < 0) at scaled-
            // local (−0.30, −0.71), right mirrored.
            if rot != 0 {
                let side = rot.signum() as f32;
                let (lx, ly) = (0.30 * side, -0.71);
                let (tx, ty) = self.world.translation();
                let px = tx + lx * a.cos() - ly * a.sin();
                let py = ty + lx * a.sin() + ly * a.cos();
                let (fx, fy) = (-self.rules.rcs_force * a.sin(), self.rules.rcs_force * a.cos());
                self.world.add_force_at_point(fx, fy, px, py);
            }

            // Touch heading control: PD to the commanded nose direction,
            // shortest way around, authority scaled by deflection. Manual
            // rotation wins while held. Runs per tick (120 Hz), so damping
            // acts on the freshest angular velocity.
            let mut heading_torque = 0.0f32;
            if rcs_ok && steer_mag > 0.0 && rot == 0 {
                let target = (-steer_x).atan2(-steer_y);
                let mut err = target - a;
                if err > std::f32::consts::PI { err -= std::f32::consts::TAU; }
                if err < -std::f32::consts::PI { err += std::f32::consts::TAU; }
                heading_torque = (err * self.rules.heading_kp
                    - self.world.angvel() * self.rules.heading_kd)
                    .clamp(-self.rules.heading_torque_max, self.rules.heading_torque_max)
                    * steer_mag;
                self.world.add_torque(heading_torque);
            }
            report.heading_torque = heading_torque;

            // Fuel burn for whatever fired this tick.
            if throttle > 0.0 {
                self.fuel -= self.rules.fuel_burn_main * throttle * PHYSICS_DT;
            }
            if rot != 0 {
                self.fuel -= self.rules.fuel_burn_rcs * PHYSICS_DT;
            } else if heading_torque != 0.0 {
                self.fuel -=
                    self.rules.fuel_burn_rcs * (heading_torque.abs() / self.rules.heading_torque_max)
                        * PHYSICS_DT;
            }
            self.fuel = self.fuel.max(0.0);
        }

        self.world.step();

        let (x, y, _) = self.ship_pose();
        let (vx, vy) = self.ship_vel();

        if !self.crashed && !self.completed {
            // Distance-scoring metric (harmless to track on every level).
            // Frozen once the run is over — on a time-limited level the
            // post-completion grace must not keep earning distance (the
            // park below makes that moot, but the gate states the rule).
            self.max_dist = self.max_dist.max(x.abs());
        }

        if !self.crashed {
            // Impact = per-tick velocity jump (a collision impulse resolves
            // within one tick; gravity/thrust move v by < 0.05 m/s per tick).
            let (dvx, dvy) = (vx - self.prev_vel.0, vy - self.prev_vel.1);
            let dv = (dvx * dvx + dvy * dvy).sqrt();
            if dv > self.rules.crash_dv_soft {
                let damage = (dv - self.rules.crash_dv_soft)
                    / (self.rules.crash_dv_hard - self.rules.crash_dv_soft)
                    * self.hull_cap();
                self.hull -= damage;
                let destroyed = dv > self.rules.crash_dv_hard || self.hull <= 0.0;
                let (rot_re, rot_im) = self.world.rotation();
                report.impact = Some(Impact {
                    dv, damage, destroyed, x, y, vx, vy,
                    rot_re, rot_im,
                    angvel: self.ship_angvel(),
                });
                if destroyed {
                    self.hull = 0.0;
                    self.crashed = true;
                    // Park the wreck where it died so the camera holds still.
                    self.world.set_linvel(0.0, 0.0);
                    self.world.set_angvel(0.0);
                    self.world.set_gravity_scale(0.0);
                }
            }
        }

        if !self.crashed {
            // Landing: settled on a pad deck (slow, upright, feet on the
            // deck) for PAD_LAND_TIME. First visit scores; parked ships
            // refuel and repair.
            let settled = vx.abs() < 1.0
                && vy.abs() < 1.0
                && self.world.angvel().abs() < 0.5;
            let on_pad = settled
                .then(|| {
                    if self.rules.land_rule >= 1.0 {
                        // Ruleset 2: BOTH feet TOUCHING the deck. The feet
                        // are the leg-pod tips (scaled-local ±FOOT_X, FOOT_Y
                        // — the capsule endpoints plus their radius), rotated
                        // with the hull; each must sit inside the deck span
                        // and within FOOT_TOUCH_M of the deck top — a foot
                        // in the air (a one-foot tilted touchdown) does not
                        // start the timer. No separate upright check: the
                        // feet geometry caps the tilt at ~9° (FOOT_TOUCH_M).
                        let (c, s) = self.world.rotation();
                        let feet = [-FOOT_X, FOOT_X].map(|lx| {
                            (x + lx * c - FOOT_Y * s, y + lx * s + FOOT_Y * c)
                        });
                        self.pads.iter().find_map(|(&key, pad)| {
                            feet.iter()
                                .all(|&(fx, fy)| {
                                    (fx - pad.cx).abs() <= PAD_HALF_W
                                        && (fy - pad.y).abs() < FOOT_TOUCH_M
                                })
                                .then_some(key)
                        })
                    } else {
                        // Ruleset 1 (legacy): upright within 0.30 rad, the
                        // ship's CENTRE over the deck, the foot line near the
                        // deck top. Verbatim — old replays resim under it.
                        let feet = y - 0.73;
                        (self.world.angle().abs() < 0.30)
                            .then(|| {
                                self.pads.iter().find_map(|(&key, pad)| {
                                    ((x - pad.cx).abs() <= PAD_HALF_W && (feet - pad.y).abs() < 0.3)
                                        .then_some(key)
                                })
                            })
                            .flatten()
                    }
                })
                .flatten();
            if let Some(key) = on_pad {
                self.land_timer += PHYSICS_DT;
                if self.land_timer >= self.rules.pad_land_time {
                    // First visits always register (beacons turn blue), but
                    // they only pay points on Pads-scoring levels — on
                    // Distance levels the score IS max |x|.
                    if self.visited_pads.insert(key) {
                        match self.level.scoring {
                            Scoring::Pads => {
                                self.score += PAD_POINTS;
                                report.scored = true;
                            }
                            // Time level: the completing landing ends the
                            // run — run_ticks (frozen from the next tick)
                            // is the score. On a hand-drawn level that is
                            // the LAST unvisited pad (the visit flashes on
                            // the HUD); on a goal level it is the FINISH
                            // pad only — regular pads just register (beacon
                            // turns blue) and refuel, no flash.
                            Scoring::Time => {
                                if self.level.goal_distance > 0.0 {
                                    if key.0 == GOAL_SLOT_POS || key.0 == GOAL_SLOT_NEG {
                                        report.scored = true;
                                        self.completed = true;
                                        report.completed = true;
                                    }
                                } else {
                                    report.scored = true;
                                    if self.level.terrain.as_ref().is_some_and(|t| {
                                        !t.pads.is_empty()
                                            && self.visited_pads.len() == t.pads.len()
                                    }) {
                                        self.completed = true;
                                        report.completed = true;
                                    }
                                }
                            }
                            Scoring::Distance => {}
                        }
                    }
                    self.fuel =
                        (self.fuel + self.refuel_per_s() * PHYSICS_DT)
                            .min(self.fuel_cap());
                    self.hull =
                        (self.hull + self.rules.hull_repair_per_s * PHYSICS_DT)
                            .min(self.hull_cap());
                    report.landed = true;
                }
            } else {
                self.land_timer = 0.0;
            }

            // Out-of-fuel game over: the run ends FUEL_OUT_END_SECS after
            // the tank empties — moving or not (the final coast still earns
            // distance for that window). A pad catch refuels (the refuel
            // block above runs first, so fuel > 0 clears the timer this
            // same tick). Pure detection — nothing feeds back into the
            // physics, so replay determinism is untouched.
            if self.fuel <= 0.0 {
                self.fuel_out_timer += PHYSICS_DT;
            } else {
                self.fuel_out_timer = 0.0;
            }
            report.fuel_out = self.fuel_out_timer >= self.rules.fuel_out_end_secs;
        } else {
            self.land_timer = 0.0;
        }

        self.prev_vel = (vx, vy);

        // Time-limited levels (The Flux Sprint): the run ends the tick the
        // clock reaches the limit — `completed`, like a time level's last
        // pad. The check sits AFTER everything else so the final tick is a
        // full, controlled tick (its thrust, impacts and distance all
        // count; a destroying impact on the same tick wins via the
        // !crashed gate). The ship is parked mid-air — a photo finish —
        // because the run is over: without the park the controls-dead ship
        // would coast into rock during the game-over grace and fire a
        // phantom crash. Forces are reset too (Rapier user forces persist
        // until reset, and the input block that resets them is dead from
        // the next tick), and prev_vel is zeroed with the velocities so
        // the park itself can't read as an impact dv next tick. All inside
        // tick() → resim reproduces the identical ending.
        if !self.crashed
            && !self.completed
            && self.level.time_limit_ticks > 0
            && self.run_ticks >= self.level.time_limit_ticks
        {
            self.completed = true;
            report.completed = true;
            self.world.reset_forces();
            self.world.reset_torques();
            self.world.set_linvel(0.0, 0.0);
            self.world.set_angvel(0.0);
            self.world.set_gravity_scale(0.0);
            self.prev_vel = (0.0, 0.0);
        }
        report
    }

    fn window_key(x: f32, y: f32) -> (i64, i64) {
        ((x / SEG_LEN).floor() as i64, (y / V_PERIOD).round() as i64)
    }

    // Slide all four collider windows around (ship_seg, ship_layer). Every
    // loop below iterates in key order (BTreeMap / ordered ranges), so the
    // sequence of Rapier insert/remove ops is deterministic.
    fn sync_window(&mut self, key: (i64, i64)) {
        // Hand-drawn worlds are finite: every polygon edge and pad loads
        // exactly once (fixed file order → deterministic Rapier handle
        // numbering, same as the BTreeMap rule below) and nothing ever
        // slides or evicts. The procedural windows never run — shafts,
        // obstacles and pad slots are generator features.
        if let Some(t) = &self.level.terrain {
            if !self.terrain_loaded {
                self.terrain_loaded = true;
                for poly in &t.polys {
                    for i in 0..poly.len() {
                        let (a, b) = (poly[i], poly[(i + 1) % poly.len()]);
                        self.world.add_segment(a, b, 0.0);
                    }
                }
                // Neutral start platform: a plain high-friction deck, NOT
                // in self.pads — no landing/refuel/visit logic fires there.
                if let Some(sp) = &t.start {
                    self.world.add_segment(
                        Vec2::new(sp.x - PAD_HALF_W, sp.y),
                        Vec2::new(sp.x + PAD_HALF_W, sp.y),
                        0.9,
                    );
                }
                for (i, p) in t.pads.iter().enumerate() {
                    let handle = self.world.add_segment(
                        Vec2::new(p.x - PAD_HALF_W, p.y),
                        Vec2::new(p.x + PAD_HALF_W, p.y),
                        0.9,
                    );
                    self.pads.insert((i as i64, 0), Pad { handle, cx: p.x, y: p.y });
                }
            }
            self.synced_at = Some(key);
            return;
        }

        let (ship_seg, ship_layer) = key;
        let want_left = ship_seg - HALF_WINDOW;
        let want_right = ship_seg + HALF_WINDOW;
        let (lay_lo, lay_hi) = (ship_layer - 1, ship_layer + 1);

        // Cave wall segments (2D window: segments × layers).
        let level = &self.level;
        let world = &mut self.world;
        self.cave.retain(|&(layer, idx), handles| {
            if layer < lay_lo || layer > lay_hi || idx < want_left || idx > want_right {
                for h in handles.drain(..) {
                    world.remove(h);
                }
                false
            } else {
                true
            }
        });
        for layer in lay_lo..=lay_hi {
            for idx in want_left..=want_right {
                self.cave
                    .entry((layer, idx))
                    .or_insert_with(|| level.insert_seg(idx, layer, world));
            }
        }

        // Vertical shafts for the gaps below/above the ship's layer.
        let s_lo = want_left.div_euclid(SHAFT_SPACING_SEGS) - 1;
        let s_hi = want_right.div_euclid(SHAFT_SPACING_SEGS) + 1;
        self.shafts.retain(|&(s, gap), sh| {
            if s < s_lo || s > s_hi || gap < ship_layer - 1 || gap > ship_layer {
                for h in sh.handles.drain(..) {
                    world.remove(h);
                }
                false
            } else {
                true
            }
        });
        for s in s_lo..=s_hi {
            // Levels without shafts leave no openings in the cave walls, so
            // the shaft wall colliders (which would sit sealed inside solid
            // rock) are skipped entirely — the map just stays empty.
            if !level.shafts {
                break;
            }
            for gap in [ship_layer - 1, ship_layer] {
                let Entry::Vacant(e) = self.shafts.entry((s, gap)) else { continue };
                let walls = [level.shaft_wall_pts(s, gap, 0), level.shaft_wall_pts(s, gap, 1)];
                let mut handles = Vec::new();
                for pts in &walls {
                    for w in pts.windows(2) {
                        handles.push(world.add_segment(w[0], w[1], 0.0));
                    }
                }
                e.insert(Shaft { handles, walls });
            }
        }

        // Obstacles (slot window mirrors the wall window; ±3 m jitter pad).
        let win_left_x = want_left as f32 * SEG_LEN;
        let win_right_x = (want_right + 1) as f32 * SEG_LEN;
        let k_left = ((win_left_x - 3.0) / OBSTACLE_SPACING).floor() as i64;
        let k_right = ((win_right_x + 3.0) / OBSTACLE_SPACING).ceil() as i64;
        self.obstacles.retain(|&(k, layer), ob| {
            if k < k_left || k > k_right || layer < lay_lo || layer > lay_hi {
                world.remove(ob.handle);
                false
            } else {
                true
            }
        });
        for layer in lay_lo..=lay_hi {
            for k in k_left..=k_right {
                let Entry::Vacant(e) = self.obstacles.entry((k, layer)) else { continue };
                let Some(spec) = level.obstacle_spec(k) else { continue };
                let cy = spec.cy + layer as f32 * V_PERIOD;
                // The engine reads the hull back so rendering matches the
                // collider; a point set with no hull is skipped like before.
                let Some((handle, verts)) =
                    world.add_convex_hull(&spec.pts, spec.cx, cy, spec.rot, 0.6, 0.2)
                else { continue };
                e.insert(Obstacle { handle, cx: spec.cx, cy, rot: spec.rot, verts });
            }
        }

        // Landing pads (±20 m position jitter).
        let p_left = ((win_left_x - 20.0) / level.pad_spacing).floor() as i64;
        let p_right = ((win_right_x + 20.0) / level.pad_spacing).ceil() as i64;
        self.pads.retain(|&(p, layer), pad| {
            // Finish pads are keyed on the GOAL_SLOT_* sentinels (outside
            // any real slot range), so their window test uses the true x
            // position — with the same ±20 m margin as the slot window, so
            // retain and the insert below agree and never churn.
            let in_x = if p == GOAL_SLOT_POS || p == GOAL_SLOT_NEG {
                pad.cx >= win_left_x - 20.0 && pad.cx <= win_right_x + 20.0
            } else {
                p >= p_left && p <= p_right
            };
            if !in_x || layer < lay_lo || layer > lay_hi {
                world.remove(pad.handle);
                false
            } else {
                true
            }
        });
        for layer in lay_lo..=lay_hi {
            for p in p_left..=p_right {
                let Entry::Vacant(e) = self.pads.entry((p, layer)) else { continue };
                let Some(spec) = level.pad_spec(p) else { continue };
                let y = spec.y + layer as f32 * V_PERIOD;
                // High friction, no restitution: settle, don't skate.
                let handle = world.add_segment(
                    Vec2::new(spec.cx - PAD_HALF_W, y),
                    Vec2::new(spec.cx + PAD_HALF_W, y),
                    0.9,
                );
                e.insert(Pad { handle, cx: spec.cx, y });
            }
        }

        // Finish pads (goal levels): one deck at x = ±goal_distance per
        // layer, keyed on the GOAL_SLOT_* sentinels — never skipped (the
        // finish must exist) and replicated per layer like every pad (the
        // y-wrap). Inserted after the slot pads each sync, so the op
        // sequence stays a pure function of the window-key sequence
        // (deterministic handle numbering, same as everything above).
        for (slot, side) in [(GOAL_SLOT_POS, 1i8), (GOAL_SLOT_NEG, -1)] {
            let Some(spec) = level.goal_pad_spec(side) else { continue };
            if spec.cx < win_left_x - 20.0 || spec.cx > win_right_x + 20.0 {
                continue;
            }
            for layer in lay_lo..=lay_hi {
                let Entry::Vacant(e) = self.pads.entry((slot, layer)) else { continue };
                let y = spec.y + layer as f32 * V_PERIOD;
                let handle = world.add_segment(
                    Vec2::new(spec.cx - PAD_HALF_W, y),
                    Vec2::new(spec.cx + PAD_HALF_W, y),
                    0.9,
                );
                e.insert(Pad { handle, cx: spec.cx, y });
            }
        }

        self.synced_at = Some(key);
    }
}

// The batch form of what the game's ResimPlayer does incrementally for
// playback. Not called by the game loop — it's the verification entry point
// for when blobs leave the device (the backend's submit lambda re-runs
// submitted recordings through this crate), and the anchor of the
// determinism tests below.

// Re-run a hybrid Recording through a fresh Sim: restore its first keyframe,
// feed the input events tick by tick, and emit keyframes on the same cadence
// the recorder used. With an unchanged binary and params this reproduces the
// recorded keyframes bit-for-bit (glow excepted — it's a render-side
// smoothing; resim substitutes the commanded throttle).
pub fn resim(rec: &Recording) -> Vec<Keyframe> {
    // The v6 contract: the recording's header IS the ruleset — the run
    // replays under the rules it was flown with, whatever this build's
    // current ruleset is (ruleset-1 headers make this identical to new()).
    let mut sim = Sim::with_rules(Level::from_params(&rec.level), rec.params);
    let Some(&k0) = rec.keyframes.first() else { return Vec::new() };
    sim.restore(&k0);
    let mut out = vec![k0];
    let mut events = rec.events.iter().peekable();
    let mut input = InputState::default();
    for tick in k0.tick..rec.ticks() {
        while events.peek().is_some_and(|e| e.tick <= tick) {
            input = events.next().unwrap().input;
        }
        let rep = sim.tick(input);
        let done = tick + 1;
        if let Some(imp) = rep.impact.filter(|i| i.destroyed) {
            out.push(Keyframe {
                tick: done,
                x: imp.x, y: imp.y, rot_re: imp.rot_re, rot_im: imp.rot_im,
                vx: imp.vx, vy: imp.vy, angvel: imp.angvel,
                fuel: sim.fuel, hull: sim.hull,
                glow: input.throttle_f32(),
                land_timer: 0.0, // a destroying tick always zeroes it
                visited: sim.visited_mask(),
                run_ticks: sim.run_ticks,
            });
            break;
        }
        if done.is_multiple_of(crate::replay::KEYFRAME_EVERY) {
            out.push(sim.keyframe(done, input.throttle_f32()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::{Recording, KEYFRAME_EVERY};

    // A varied flight: full burn up, coast, catch, steer with the stick,
    // burn while rotating, then coast until (probably) meeting the rock.
    // The test makes no assumption about whether it survives — whatever
    // happens must resim identically.
    fn script(tick: u32) -> InputState {
        match tick {
            0..=119 => InputState::from_controls(1.0, 0, 0.0, 0.0, false),
            120..=359 => InputState::default(),
            360..=479 => InputState::from_controls(1.0, 0, 0.0, 0.0, false),
            480..=719 => InputState::from_controls(0.4, 0, 0.7, -0.4, true),
            720..=899 => InputState::from_controls(0.8, -1, 0.0, 0.0, false),
            _ => InputState::default(),
        }
    }

    fn record_scripted_flight(level: Level, ticks: u32) -> (Recording, Vec<Keyframe>) {
        record_scripted_flight_with(level, ticks, sim_params())
    }

    // The same scripted flight under an explicit ruleset — the fixture for
    // the header-ruleset resim tests (issue #194).
    fn record_scripted_flight_with(
        level: Level,
        ticks: u32,
        rules: SimParams,
    ) -> (Recording, Vec<Keyframe>) {
        let mut sim = Sim::with_rules(level.clone(), rules);
        let mut rec = Recording::new(rules, level.to_params(), u32::MAX);
        rec.push_keyframe(sim.keyframe(0, 0.0));
        for t in 0..ticks {
            let input = script(t);
            let rep = sim.tick(input);
            let due = rec.record_tick(input);
            if let Some(imp) = rep.impact.filter(|i| i.destroyed) {
                rec.finalize(Keyframe {
                    tick: rec.ticks(),
                    x: imp.x, y: imp.y, rot_re: imp.rot_re, rot_im: imp.rot_im,
                    vx: imp.vx, vy: imp.vy, angvel: imp.angvel,
                    fuel: sim.fuel, hull: sim.hull,
                    glow: input.throttle_f32(),
                    land_timer: 0.0,
                    visited: sim.visited_mask(),
                    run_ticks: sim.run_ticks,
                });
                break;
            }
            if due {
                rec.push_keyframe(sim.keyframe(rec.ticks(), input.throttle_f32()));
            }
        }
        let kfs = rec.keyframes.clone();
        (rec, kfs)
    }

    #[test]
    fn out_of_fuel_at_rest_ends_the_run_but_a_pad_refuels() {
        // Stranded dry away from any pad (RESET_X is the guaranteed
        // obstacle-free stand spot): fuel_out must fire, exactly at the
        // FUEL_OUT_END_SECS deadline (not sooner).
        let level = Level::demo();
        let mut sim = Sim::new(level.clone());
        sim.restore(&spawn_keyframe(&level, crate::world::RESET_X));
        sim.fuel = 0.0;
        let mut fired_at = None;
        for t in 0..(6.0 / PHYSICS_DT) as u32 {
            if sim.tick(InputState::default()).fuel_out {
                fired_at = Some(t);
                break;
            }
        }
        let fired_at = fired_at.expect("a dry ship must end the run");
        assert!(
            fired_at as f32 * PHYSICS_DT >= FUEL_OUT_END_SECS - 0.1,
            "fired after {} ticks — before the deadline",
            fired_at
        );

        // Parked dry ON a pad (the spawn stands on pad 0): the refuel wins
        // — fuel_out must never fire.
        let mut sim = Sim::new(level);
        sim.fuel = 0.0;
        for _ in 0..(6.0 / PHYSICS_DT) as u32 {
            assert!(!sim.tick(InputState::default()).fuel_out,
                "a pad-parked ship must refuel, not game-over");
        }
        assert!(sim.fuel > 0.0, "the pad must have refueled the parked ship");
    }

    #[test]
    fn a_recording_resims_bit_exactly_under_its_own_header_ruleset() {
        // The issue #194 contract: fly under a NON-baseline ruleset (the
        // planned ruleset-2 preview — halved settle hold), record with that
        // header, and resim() must rebuild the sim FROM the header and
        // reproduce every keyframe bit-for-bit — whatever ruleset this
        // build's live play uses.
        let rules = SimParams { pad_land_time: 0.4, ..sim_params() };
        let (rec, kfs) = record_scripted_flight_with(Level::demo(), 1200, rules);
        // Through the wire: serialize (must pick v6) → deserialize → resim.
        let blob = rec.serialize(0);
        assert_eq!(u16::from_le_bytes([blob[4], blob[5]]), 6, "non-baseline ⇒ v6");
        let (back, _) = Recording::deserialize(&blob).expect("v6 decodes");
        let out = resim(&back);
        assert_eq!(out.len(), kfs.len());
        for (a, b) in kfs.iter().zip(out.iter()) {
            assert_physics_eq(a, b);
        }

        // And the ruleset genuinely applies: parked on the spawn pad, the
        // visit registers after 0.4 s — before the baseline's 0.8 s hold.
        let mut sim = Sim::with_rules(Level::demo(), rules);
        let registered = (0..120)
            .position(|_| sim.tick(InputState::default()).landed)
            .expect("a parked ship must register");
        let secs = (registered + 1) as f32 * PHYSICS_DT;
        assert!(secs < 0.5, "registered after {secs} s — the header hold didn't apply");
    }

    #[test]
    fn a_level_fuel_override_sets_the_spawn_fill_and_the_refuel_cap() {
        // `fuel = 60` in a level file: the tank spawns at 60, refueling on a
        // pad stops at 60 (not the ruleset's 100), and the header carries it
        // (format v6) so resim reproduces the same tank bit-exactly.
        let lvl = Level::parse("fuel = 60\n");
        assert_eq!(lvl.fuel_max, 60.0);
        assert_eq!(Level::parse("fuel = 1\n").fuel_max, 5.0, "clamped floor");
        assert_eq!(Level::demo().fuel_max, 0.0, "no key = inherit the ruleset");

        let mut sim = Sim::new(lvl.clone());
        assert_eq!(sim.fuel, 60.0, "spawn fill is the level's tank");
        assert_eq!(sim.fuel_cap(), 60.0);
        sim.fuel = 40.0;
        for _ in 0..(4.0 / PHYSICS_DT) as u32 {
            sim.tick(InputState::default()); // parked on pad 0: refuels
        }
        assert_eq!(sim.fuel, 60.0, "refuel must cap at the level tank");
        assert_eq!(Sim::new(Level::demo()).fuel_cap(), FUEL_MAX, "inherit path");

        let (rec, kfs) = record_scripted_flight(lvl, 600);
        assert_eq!(kfs[0].fuel, 60.0);
        let blob = rec.serialize(0);
        assert_eq!(u16::from_le_bytes([blob[4], blob[5]]), 6, "level tunable ⇒ v6");
        let (back, _) = Recording::deserialize(&blob).expect("v6 decodes");
        assert_eq!(back.level.fuel_max, 60.0);
        for (a, b) in kfs.iter().zip(resim(&back).iter()) {
            assert_physics_eq(a, b);
        }
    }

    #[test]
    fn the_other_level_tunables_apply_and_resim_from_the_header() {
        // gravity / thrust / hull / refuel_rate / start_fuel: parsed with
        // their clamps, applied by the sim (each observable), carried in the
        // v6 header, and — since gravity/thrust change the trajectory — the
        // resim-from-header round trip must stay bit-exact.
        let lvl = Level::parse(
            "fuel = 80\nstart_fuel = 30\ngravity = 3.0\nthrust = 12\nhull = 40\nrefuel_rate = 5\n",
        );
        assert_eq!(lvl.gravity_y, -3.0, "file magnitude, stored signed");
        assert_eq!(lvl.thrust_force, 12.0);
        assert_eq!(lvl.hull_max, 40.0);
        assert_eq!(lvl.refuel_per_s, 5.0);
        assert_eq!(lvl.start_fuel, 30.0);
        assert_eq!(Level::parse("gravity = -100\n").gravity_y, -20.0, "clamped, sign-normalized");
        assert_eq!(Level::parse("start_fuel = 500\nfuel = 50\n").start_fuel, 500.0);
        assert_eq!(Sim::new(Level::parse("start_fuel = 500\nfuel = 50\n")).fuel, 50.0,
            "the spawn fill never exceeds the tank");

        let mut sim = Sim::new(lvl.clone());
        assert_eq!(sim.fuel, 30.0, "start_fuel is the spawn fill");
        assert_eq!(sim.fuel_cap(), 80.0);
        assert_eq!(sim.hull, 40.0, "hull spawns at the level's cap");
        assert_eq!(sim.hull_cap(), 40.0);
        // Parked on pad 0: refuel at 5/s (not 25) after the hold.
        for _ in 0..((sim.rules.pad_land_time + 2.0) / PHYSICS_DT) as u32 {
            sim.tick(InputState::default());
        }
        assert!((sim.fuel - 40.0).abs() < 0.5, "2 s at 5/s ⇒ ~40, got {}", sim.fuel);
        // Heavier gravity + stronger engine: a full burn from rest must still
        // climb, and faster than the baseline's net acceleration would.
        let mut heavy = Sim::new(lvl.clone());
        let mut base = Sim::new(Level::demo());
        for _ in 0..60 {
            heavy.tick(InputState::from_controls(1.0, 0, 0.0, 0.0, false));
            base.tick(InputState::from_controls(1.0, 0, 0.0, 0.0, false));
        }
        let (hy, by) = (heavy.ship_vel().1, base.ship_vel().1);
        assert!(hy > 0.0 && hy != by, "level thrust/gravity must change the climb ({hy} vs {by})");

        let (rec, kfs) = record_scripted_flight(lvl, 900);
        let blob = rec.serialize(0);
        assert_eq!(u16::from_le_bytes([blob[4], blob[5]]), 6);
        let (back, _) = Recording::deserialize(&blob).expect("v6 decodes");
        assert_eq!(back.level.gravity_y, -3.0);
        assert_eq!(back.level.start_fuel, 30.0);
        for (a, b) in kfs.iter().zip(resim(&back).iter()) {
            assert_physics_eq(a, b);
        }
    }

    // Park a fresh sim with its centre `dx` metres from pad 0's centre and
    // report whether a visit registered within 2 s.
    fn parks_and_registers(rules: SimParams, dx: f32) -> bool {
        let mut sim = Sim::with_rules(Level::demo(), rules);
        let cx = sim.pads.values().map(|p| p.cx).min_by(|a, b| a.abs().total_cmp(&b.abs())).unwrap();
        sim.reset(cx + dx);
        (0..(2.0 / PHYSICS_DT) as u32).any(|_| sim.tick(InputState::default()).landed)
    }

    #[test]
    fn ruleset_2_needs_both_feet_on_the_deck() {
        // A ship parked with its centre 2.85 m off the pad centre is still
        // "over the deck" for the legacy centre rule (≤ PAD_HALF_W), but its
        // outer foot (±0.33 m) hangs past the edge: ruleset 1 registers,
        // ruleset 2 does not. Fully on the deck both register — and
        // ruleset 2 does it in 0.4 s.
        assert!(parks_and_registers(ruleset_v1(), 2.85), "legacy rule: centre over the deck counts");
        assert!(!parks_and_registers(ruleset_v2(), 2.85), "both-feet rule: a foot over the edge doesn't");
        assert!(parks_and_registers(ruleset_v2(), 2.5), "both feet on the deck counts");
        let mut sim = Sim::with_rules(Level::demo(), ruleset_v2());
        let at = (0..120).position(|_| sim.tick(InputState::default()).landed).expect("registers");
        assert!(((at + 1) as f32 * PHYSICS_DT) < 0.5, "ruleset 2 holds for 0.4 s");
    }

    #[test]
    fn ruleset_2_does_not_start_the_timer_on_one_foot() {
        // A tilted touchdown resting on ONE foot (0.2 rad, the other foot
        // ~13 cm in the air — angular damping holds it there for a good
        // while): "both feet touch" means the timer must NOT run. The legacy
        // rule's 0.3 m foot-line tolerance would count it — the gap the
        // owner spotted on the first ruleset-2 preview.
        let mut sim = Sim::with_rules(Level::demo(), ruleset_v2());
        let cx = sim.pads.values().map(|p| p.cx).min_by(|a, b| a.abs().total_cmp(&b.abs())).unwrap();
        let pad_y = sim.pads.values().find(|p| p.cx == cx).unwrap().y;
        let a = 0.2f32;
        // The low (left) foot exactly on the deck: y + (−FOOT_X)·sin a + FOOT_Y·cos a = pad_y.
        let y = pad_y - (-FOOT_X * a.sin() + FOOT_Y * a.cos());
        let kf = Keyframe {
            tick: 0, x: cx, y, rot_re: a.cos(), rot_im: a.sin(), vx: 0.0, vy: 0.0, angvel: 0.0,
            fuel: 100.0, hull: 100.0, glow: 0.0, land_timer: 0.0, visited: 0, run_ticks: 0,
        };
        sim.restore(&kf);
        for _ in 0..30 {
            sim.tick(InputState::default());
            let (_, y, ang) = sim.ship_pose();
            let raised = y + FOOT_X * ang.sin() + FOOT_Y * ang.cos() - pad_y;
            assert!(raised > 0.1, "the probe must still be on one foot ({raised} m)");
            assert_eq!(sim.land_progress(), 0.0, "a foot in the air must not start the hold");
        }
        // The same pose under the legacy rule counts (the contrast the
        // ruleset exists for).
        let mut legacy = Sim::with_rules(Level::demo(), ruleset_v1());
        legacy.restore(&kf);
        legacy.tick(InputState::default());
        assert!(legacy.land_progress() > 0.0, "the legacy centre rule tolerates a raised foot");
    }

    #[test]
    fn the_registry_ships_three_rulesets_and_live_play_flies_the_newest() {
        assert_eq!(rulesets().len(), 3);
        assert_eq!(ruleset_number(&ruleset_v1()), Some(1));
        assert_eq!(ruleset_number(&ruleset_v2()), Some(2));
        assert_eq!(ruleset_number(&ruleset_v3()), Some(3));
        assert_eq!(sim_params(), ruleset_v3());
        assert_eq!(ruleset_v2().min_logic, 2, "a new predicate bumps the logic floor");
        assert_eq!(ruleset_v3().min_logic, 3, "a new physics engine bumps the logic floor");
        assert_eq!(ruleset_v1().min_logic, 1, "the baseline stays replayable by logic-1 clients");
        // The engine is the ONLY thing ruleset 3 changes over ruleset 2.
        assert_eq!(SimParams { engine: 0.0, min_logic: 2, ..ruleset_v3() }, ruleset_v2());
        assert_eq!(Engine::of(&ruleset_v1()), Engine::Legacy);
        assert_eq!(Engine::of(&ruleset_v2()), Engine::Legacy);
        assert_eq!(Engine::of(&ruleset_v3()), Engine::Modern);
        // Live recordings are therefore v6 with min_logic 3; a ruleset-1
        // recording keeps the legacy layout and still resims bit-exactly
        // under its own header (the legacy predicate is kept verbatim).
        let (rec, kfs) = record_scripted_flight(Level::demo(), 900);
        let blob = rec.serialize(0);
        assert_eq!(u16::from_le_bytes([blob[4], blob[5]]), 6);
        assert_eq!(Recording::deserialize(&blob).unwrap().0.params.min_logic, 3);
        for (a, b) in kfs.iter().zip(resim(&rec).iter()) {
            assert_physics_eq(a, b);
        }
        let (rec1, kfs1) = record_scripted_flight_with(Level::demo(), 900, ruleset_v1());
        let blob1 = rec1.serialize(0);
        assert_eq!(u16::from_le_bytes([blob1[4], blob1[5]]), 3, "ruleset-1 runs stay v3");
        let (back, _) = Recording::deserialize(&blob1).unwrap();
        for (a, b) in kfs1.iter().zip(resim(&back).iter()) {
            assert_physics_eq(a, b);
        }
    }

    #[test]
    fn land_progress_tracks_the_settle_timer_and_caps_at_one() {
        // The demo spawn stands the ship on pad 0, so neutral ticks settle
        // straight into the landing window: progress must climb strictly to
        // 1.0, the visit must register exactly when it gets there, and the
        // cap must hold while the ship stays parked.
        let mut sim = Sim::new(Level::demo());
        assert_eq!(sim.land_progress(), 0.0, "fresh sim must start at zero");
        let mut prev = 0.0f32;
        let mut registered_at = None;
        for t in 0..(2.0 / PHYSICS_DT) as u32 {
            let rep = sim.tick(InputState::default());
            let p = sim.land_progress();
            assert!(p >= prev, "progress must never move backwards while settled");
            assert!(p <= 1.0, "progress must cap at 1.0");
            if rep.landed && registered_at.is_none() {
                registered_at = Some(t);
                assert_eq!(p, 1.0, "the visit registers exactly at full progress");
            }
            prev = p;
        }
        assert!(registered_at.is_some(), "a parked ship must register the visit");
        assert_eq!(sim.land_progress(), 1.0, "still parked — the cap holds");

        // Leaving the pad resets the timer: progress snaps back to zero.
        let mut sim = Sim::new(Level::demo());
        for _ in 0..((sim.rules.pad_land_time * 0.6) / PHYSICS_DT) as u32 {
            sim.tick(InputState::default());
        }
        let mid = sim.land_progress();
        assert!(mid > 0.3 && mid < 1.0, "mid-settle progress expected, got {mid}");
        for _ in 0..60 {
            sim.tick(InputState::from_controls(1.0, 0, 0.0, 0.0, false));
        }
        assert_eq!(sim.land_progress(), 0.0, "lift-off must reset the settle progress");
    }

    fn assert_physics_eq(a: &Keyframe, b: &Keyframe) {
        // Bit-exact on every physics field; glow is render-side and excluded.
        assert_eq!(a.tick, b.tick);
        assert_eq!(a.x.to_bits(), b.x.to_bits(), "x differs at tick {}", a.tick);
        assert_eq!(a.y.to_bits(), b.y.to_bits(), "y differs at tick {}", a.tick);
        assert_eq!(a.rot_re.to_bits(), b.rot_re.to_bits(), "rot_re differs at tick {}", a.tick);
        assert_eq!(a.rot_im.to_bits(), b.rot_im.to_bits(), "rot_im differs at tick {}", a.tick);
        assert_eq!(a.vx.to_bits(), b.vx.to_bits(), "vx differs at tick {}", a.tick);
        assert_eq!(a.vy.to_bits(), b.vy.to_bits(), "vy differs at tick {}", a.tick);
        assert_eq!(a.angvel.to_bits(), b.angvel.to_bits(), "angvel differs at tick {}", a.tick);
        assert_eq!(a.fuel.to_bits(), b.fuel.to_bits(), "fuel differs at tick {}", a.tick);
        assert_eq!(a.hull.to_bits(), b.hull.to_bits(), "hull differs at tick {}", a.tick);
        assert_eq!(
            a.land_timer.to_bits(), b.land_timer.to_bits(),
            "land_timer differs at tick {}", a.tick
        );
        assert_eq!(a.visited, b.visited, "visited differs at tick {}", a.tick);
        assert_eq!(a.run_ticks, b.run_ticks, "run_ticks differs at tick {}", a.tick);
    }

    // Regression test for the replay-drift bug (2026-07). Rapier's contact
    // solve depends on collider HANDLE NUMBERING: a sim reused across runs
    // (reset instead of recreated) carries the previous run's handle space,
    // while resim always runs on a fresh sim — and under sustained pad
    // contact the differing float summation order diverged (reproduced:
    // max 1e-4 m creep, first at kf tick 840, amplified to metres by chaos
    // at later collisions). The game therefore creates a FRESH Sim per run;
    // this test mimics exactly that (prior run on a separate sim, recording
    // on a fresh one, sustained pad contact) and must stay bit-exact.
    #[test]
    fn fresh_sim_per_run_with_pad_contact_resims_exactly() {
        // Previous run happens on its own sim (dropped, like the fixed game).
        let mut prior = Sim::new(Level::demo());
        for _ in 0..1500 {
            prior.tick(InputState::from_controls(1.0, 1, 0.0, 0.0, false));
            if prior.crashed { break; }
        }
        drop(prior);
        let mut sim = Sim::new(Level::demo());
        // Recorded run: sit parked on pad 0 (multi-contact), hop, land, sit.
        let script = |t: u32| match t {
            0..=239 => InputState::default(),                                  // parked
            240..=299 => InputState::from_controls(0.5, 0, 0.0, 0.0, false),   // hop
            _ => InputState::default(),                                        // fall + land + sit
        };
        let mut rec = Recording::new(sim_params(), Level::demo().to_params(), u32::MAX);
        rec.push_keyframe(sim.keyframe(0, 0.0));
        for t in 0..(8 * KEYFRAME_EVERY) {
            let input = script(t);
            let rep = sim.tick(input);
            let due = rec.record_tick(input);
            if let Some(imp) = rep.impact.filter(|i| i.destroyed) {
                rec.finalize(Keyframe {
                    tick: rec.ticks(), x: imp.x, y: imp.y,
                    rot_re: imp.rot_re, rot_im: imp.rot_im,
                    vx: imp.vx, vy: imp.vy, angvel: imp.angvel,
                    fuel: sim.fuel, hull: sim.hull, glow: input.throttle_f32(),
                    land_timer: 0.0,
                    visited: sim.visited_mask(),
                    run_ticks: sim.run_ticks,
                });
                break;
            }
            if due {
                rec.push_keyframe(sim.keyframe(rec.ticks(), input.throttle_f32()));
            }
        }
        let live = rec.keyframes.clone();
        let resimmed = resim(&rec);
        let mut max_drift = 0.0f32;
        let mut first: Option<u32> = None;
        for (a, b) in live.iter().zip(&resimmed) {
            let d = ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt();
            if d > 1e-6 && first.is_none() { first = Some(a.tick); }
            if d > max_drift { max_drift = d; }
        }
        assert!(max_drift < 1e-6,
            "fresh-sim run vs resim diverges: max {max_drift} m, first at kf tick {first:?}");
    }

    #[test]
    fn resim_reproduces_a_scripted_flight_bit_exactly() {
        // 12 s of varied flight (or up to the crash). The recording's
        // keyframes and a fresh resim of its input events must agree on
        // every physics field, bit for bit — the determinism contract that
        // makes shared replays and verified ghosts possible.
        let (rec, live_kfs) = record_scripted_flight(Level::demo(), 12 * KEYFRAME_EVERY);
        assert!(live_kfs.len() >= 3, "flight too short to be a meaningful test");
        let resimmed = resim(&rec);
        assert_eq!(resimmed.len(), live_kfs.len());
        for (a, b) in live_kfs.iter().zip(&resimmed) {
            assert_physics_eq(a, b);
        }
    }

    #[test]
    fn resim_reproduces_on_a_custom_level_bit_exactly() {
        // The determinism contract must hold on NON-demo levels too: the
        // level params ride in the recording header, and resim rebuilds the
        // identical world from them (different seed, no shafts, tighter
        // pads) before replaying the inputs.
        let level = Level::parse(
            "name = T\nscoring = distance\nshafts = off\nobstacles = on\npad_spacing = 90\nseed = 3",
        );
        let (rec, live_kfs) = record_scripted_flight(level, 12 * KEYFRAME_EVERY);
        assert!(live_kfs.len() >= 3, "flight too short to be a meaningful test");
        let resimmed = resim(&rec);
        assert_eq!(resimmed.len(), live_kfs.len());
        for (a, b) in live_kfs.iter().zip(&resimmed) {
            assert_physics_eq(a, b);
        }
    }

    #[test]
    fn resim_reproduces_on_a_hand_drawn_level_bit_exactly() {
        // The determinism contract must hold for hand-drawn terrain too: the
        // whole Terrain rides in the recording header (format v4), so resim
        // rebuilds the identical polygon world — via a full serialize →
        // deserialize round trip, exactly like a blob arriving server-side.
        let level = Level::parse(include_str!("../../levels/hollows.level"));
        assert!(level.terrain.is_some(), "hollows must be a terrain level");
        let (rec, live_kfs) = record_scripted_flight(level, 12 * KEYFRAME_EVERY);
        assert!(live_kfs.len() >= 3, "flight too short to be a meaningful test");
        let blob = rec.serialize(0);
        let (back, _) = Recording::deserialize(&blob).expect("v4 blob decodes");
        let resimmed = resim(&back);
        assert_eq!(resimmed.len(), live_kfs.len());
        for (a, b) in live_kfs.iter().zip(&resimmed) {
            assert_physics_eq(a, b);
        }
    }

    #[test]
    fn resim_reproduces_on_an_endless_level_bit_exactly() {
        // The endless (no-wrap) value-noise cave is physics: the flag rides
        // in the v4 header and resim must rebuild the identical world — via
        // a serialize → deserialize round trip like a server-side blob.
        let level = Level::parse(
            "name = E\nscoring = distance\nshafts = off\nobstacles = on\nendless = on\nseed = 20260717",
        );
        assert!(level.endless);
        let (rec, live_kfs) = record_scripted_flight(level, 12 * KEYFRAME_EVERY);
        assert!(live_kfs.len() >= 3, "flight too short to be a meaningful test");
        let blob = rec.serialize(0);
        let (back, _) = Recording::deserialize(&blob).expect("v4 blob decodes");
        let resimmed = resim(&back);
        assert_eq!(resimmed.len(), live_kfs.len());
        for (a, b) in live_kfs.iter().zip(&resimmed) {
            assert_physics_eq(a, b);
        }
    }

    #[test]
    fn the_time_limit_ends_the_run_parked_with_the_distance_frozen() {
        // A time-limited (sprint) level: the run must end the tick the
        // clock reaches the limit — completed fires exactly once, at
        // exactly the limit tick — with the ship parked wherever it is
        // (photo finish: even mid-air), the distance frozen, and the
        // controls dead.
        let level = Level::parse(
            "name = S\nscoring = distance\nshafts = off\nobstacles = off\n\
             endless = on\nseed = 42\ntime_limit = 5",
        );
        assert_eq!(level.time_limit_ticks, 600);
        let mut sim = Sim::new(level.clone());
        // Sit through most of the clock, then hop 0.5 s before the horn so
        // the finish catches the ship MID-AIR — the interesting park case
        // (a mid-flight sprint never ends conveniently on the ground).
        let script = |t: u32| {
            if (540..600).contains(&t) {
                InputState::from_controls(0.5, 0, 0.0, 0.0, false)
            } else {
                InputState::default()
            }
        };
        let mut completed_at = None;
        for t in 0..900 {
            let rep = sim.tick(script(t));
            if rep.completed {
                assert!(completed_at.is_none(), "completed must fire exactly once");
                completed_at = Some(t);
            }
        }
        assert_eq!(completed_at, Some(599), "the 600th tick is the finish");
        assert!(sim.completed && !sim.crashed);
        assert_eq!(sim.run_ticks, 600, "run clock frozen at the limit");
        let dist = sim.max_dist;
        let (_, y0, _) = sim.ship_pose();
        let fuel = sim.fuel;
        // Parked: a full burn after the horn moves nothing and burns nothing.
        for _ in 0..240 {
            sim.tick(InputState::from_controls(1.0, 1, 0.0, 0.0, false));
        }
        let (_, y1, _) = sim.ship_pose();
        assert_eq!(sim.max_dist, dist, "distance must freeze at the horn");
        assert_eq!(sim.fuel, fuel, "a dead engine must not burn fuel");
        assert!((y1 - y0).abs() < 1e-6, "the finish park must hold: y moved {}", y1 - y0);
        assert!(!sim.crashed, "a parked finish must never turn into a crash");
        // A keyframe taken now restores back onto the frozen finish.
        let kf2 = sim.keyframe(840, 0.0);
        assert_eq!(kf2.run_ticks, 600);
        let mut sim2 = Sim::new(level);
        sim2.restore(&kf2);
        assert!(sim2.completed, "a restore at the limit lands completed");
        for _ in 0..120 {
            sim2.tick(InputState::default());
        }
        let (_, y2, _) = sim2.ship_pose();
        assert!((y2 - y1).abs() < 1e-6, "restored finish must stay parked");
    }

    #[test]
    fn resim_reproduces_on_a_time_limited_level_bit_exactly() {
        // The hard run clock is physics (it ends the run and parks the
        // ship), so it rides in the v5 header and resim must reproduce the
        // identical ending — through a serialize → deserialize round trip
        // like a server-side blob, with the recording running PAST the
        // completion (the live game keeps ticking through the game-over
        // grace) and with sustained pad contact in the mix.
        let level = Level::parse(
            "name = S\nscoring = distance\nshafts = off\nobstacles = on\n\
             endless = on\nseed = 7\ntime_limit = 6",
        );
        assert_eq!(level.time_limit_ticks, 720);
        // Park → hop → land → sit through the horn (the fresh-sim pad
        // contact scenario, known to survive).
        let script = |t: u32| match t {
            0..=239 => InputState::default(),
            240..=299 => InputState::from_controls(0.5, 0, 0.0, 0.0, false),
            _ => InputState::default(),
        };
        // Under the BASELINE ruleset: this test pins the level-driven v5
        // format choice (a ruleset-2 recording would be v6 regardless).
        let mut sim = Sim::with_rules(level.clone(), ruleset_v1());
        let mut rec = Recording::new(ruleset_v1(), level.to_params(), u32::MAX);
        rec.push_keyframe(sim.keyframe(0, 0.0));
        for t in 0..(8 * KEYFRAME_EVERY) {
            let input = script(t);
            sim.tick(input);
            if rec.record_tick(input) {
                rec.push_keyframe(sim.keyframe(rec.ticks(), input.throttle_f32()));
            }
        }
        assert!(sim.completed && !sim.crashed, "the horn must have fired");
        let live_kfs = rec.keyframes.clone();
        // Post-completion keyframes carry the frozen clock.
        assert!(live_kfs.last().unwrap().run_ticks == 720);
        let blob = rec.serialize(0);
        assert_eq!(
            u16::from_le_bytes([blob[4], blob[5]]),
            crate::replay::REPLAY_FORMAT_VERSION_V5
        );
        let (back, _) = Recording::deserialize(&blob).expect("v5 blob decodes");
        let resimmed = resim(&back);
        assert_eq!(resimmed.len(), live_kfs.len());
        for (a, b) in live_kfs.iter().zip(&resimmed) {
            assert_physics_eq(a, b);
        }
    }

    #[test]
    fn landing_on_the_finish_pad_completes_a_goal_time_trial() {
        // A goal level (procedural time trial): settling on the FINISH pad
        // at x = ±goal_distance ends the run — completed fires, the mask
        // carries the goal bit, the clock freezes, and a keyframe restore
        // lands back on the completed finish.
        let level = Level::parse(
            "name = D\nscoring = time\nshafts = off\nobstacles = on\n\
             endless = on\nseed = 9\ngoal_distance = 100",
        );
        assert_eq!(level.goal_distance, 100.0);
        let mut sim = Sim::new(level.clone());
        // Stand the ship on the finish deck (stand_y prefers it) and let
        // the settle timer register the landing — no piloting needed.
        sim.restore(&spawn_keyframe(&level, 100.0));
        let mut completed_at = None;
        for t in 0..600 {
            let rep = sim.tick(InputState::default());
            if rep.completed {
                completed_at = Some(t);
                break;
            }
        }
        let at = completed_at.expect("settling on the finish pad must end the run");
        assert!(sim.completed && !sim.crashed);
        assert!(
            at as f32 * PHYSICS_DT >= sim.rules.pad_land_time - 0.1,
            "landing registered before the settle time: tick {at}"
        );
        assert_eq!(sim.visited_mask(), 1, "the +x finish is mask bit 0");
        let final_ticks = sim.run_ticks;
        // Controls are dead and the clock stays frozen.
        for _ in 0..120 {
            let rep = sim.tick(InputState::from_controls(1.0, 0, 0.0, 0.0, false));
            assert!(!rep.completed, "completed must fire exactly once");
        }
        assert_eq!(sim.run_ticks, final_ticks, "run clock must stay frozen");
        // A keyframe taken now restores the completed finish state.
        let kf2 = sim.keyframe(final_ticks + 120, 0.0);
        assert_eq!(kf2.visited, 1);
        let mut sim2 = Sim::new(level);
        sim2.restore(&kf2);
        assert!(sim2.completed, "a restored finish keyframe lands completed");
        assert!(sim2.visited_pads.iter().any(|&(s, _)| s == GOAL_SLOT_POS));
    }

    #[test]
    fn resim_reproduces_on_a_goal_level_bit_exactly() {
        // The finish pad is physics (colliders + a run-ending landing), so
        // the goal rides the v5 header and resim must reproduce the
        // identical run — completion and goal-visit mask included —
        // through a serialize → deserialize round trip. Keyframe 0 is a
        // state standing on the finish deck (resim restores keyframe 0
        // verbatim; only the backend verifier demands a spawn start).
        let level = Level::parse(
            "name = D\nscoring = time\nshafts = off\nobstacles = on\n\
             endless = on\nseed = 9\ngoal_distance = 100",
        );
        // Baseline ruleset: pins the level-driven v5 choice (see above).
        let mut sim = Sim::with_rules(level.clone(), ruleset_v1());
        sim.restore(&spawn_keyframe(&level, 100.0));
        let mut rec = Recording::new(ruleset_v1(), level.to_params(), u32::MAX);
        rec.push_keyframe(sim.keyframe(0, 0.0));
        for _ in 0..(4 * KEYFRAME_EVERY) {
            let input = InputState::default();
            sim.tick(input);
            if rec.record_tick(input) {
                rec.push_keyframe(sim.keyframe(rec.ticks(), 0.0));
            }
        }
        assert!(sim.completed, "the finish landing must have ended the run");
        let live_kfs = rec.keyframes.clone();
        assert_eq!(live_kfs.last().unwrap().visited, 1);
        let blob = rec.serialize(0);
        assert_eq!(
            u16::from_le_bytes([blob[4], blob[5]]),
            crate::replay::REPLAY_FORMAT_VERSION_V5
        );
        let (back, _) = Recording::deserialize(&blob).expect("v5 blob decodes");
        let resimmed = resim(&back);
        assert_eq!(resimmed.len(), live_kfs.len());
        for (a, b) in live_kfs.iter().zip(&resimmed) {
            assert_physics_eq(a, b);
        }
    }

    #[test]
    fn visiting_every_hollows_pad_completes_the_run_and_freezes_it() {
        // Time scoring: the run ends at the moment the LAST pad's landing
        // registers — completed fires once, the run clock freezes, and the
        // controls go dead (the ship is parked; only reset revives it).
        let level = Level::parse(include_str!("../../levels/hollows.level"));
        assert_eq!(level.scoring, Scoring::Time);
        let t = level.terrain.as_ref().unwrap();
        let n_pads = t.pads.len();
        let pad0 = t.pads[0]; // the west-chamber pad
        let mut sim = Sim::new(level.clone());
        // Park the ship on pad 0 with every OTHER pad already visited, via
        // a keyframe whose bitmask seeds them — the same path a replay seek
        // takes, so this also pins the restore-side of the mask.
        let mut kf = spawn_keyframe(&level, 0.0);
        kf.x = pad0.x;
        kf.y = pad0.y + 0.78;
        kf.visited = ((1u64 << n_pads) - 1) & !1; // all but bit 0
        sim.restore(&kf);
        assert_eq!(sim.visited_pads.len(), n_pads - 1, "mask restore seeded the visits");
        assert!(!sim.completed);
        let mut completed_at = None;
        for t in 0..(3.0 / PHYSICS_DT) as u32 {
            let rep = sim.tick(InputState::default());
            if rep.completed {
                completed_at = Some(t);
                break;
            }
        }
        let at = completed_at.expect("the last pad visit must complete the run");
        assert!(sim.completed);
        assert_eq!(sim.visited_pads.len(), n_pads);
        // Clock froze at the completing tick (it counted that tick itself).
        let final_ticks = sim.run_ticks;
        assert_eq!(final_ticks, at + 1);
        // Controls are dead: a full burn neither spends fuel nor lifts off.
        let fuel_before = sim.fuel;
        for _ in 0..120 {
            let rep = sim.tick(InputState::from_controls(1.0, 0, 0.0, 0.0, false));
            assert!(!rep.completed, "completed must fire exactly once");
        }
        assert_eq!(sim.run_ticks, final_ticks, "run clock must stay frozen");
        assert!(sim.fuel >= fuel_before, "a dead engine must not burn fuel");
        let (_, vy) = sim.ship_vel();
        assert!(vy.abs() < 0.2, "completed ship must stay parked: vy={vy}");
        // A keyframe taken now carries the full mask + frozen clock — what a
        // replay seek needs to land on the finished state.
        let kf2 = sim.keyframe(final_ticks + 120, 0.0);
        assert_eq!(kf2.visited, (1u64 << n_pads) - 1);
        assert_eq!(kf2.run_ticks, final_ticks);
    }

    #[test]
    fn hand_drawn_spawn_stands_on_the_neutral_start_platform() {
        // The Hollows spawn parks the ship on the NEUTRAL start platform:
        // it must stand (not fall through), but nothing registers there —
        // no visit, no refuel, no head start on the x/5 count.
        let level = Level::parse(include_str!("../../levels/hollows.level"));
        assert!(level.terrain.as_ref().unwrap().start.is_some());
        let mut sim = Sim::new(level.clone());
        sim.fuel = 50.0;
        for _ in 0..(2.0 / PHYSICS_DT) as u32 {
            let rep = sim.tick(InputState::default());
            assert!(!rep.scored && !rep.landed, "the start platform must be neutral");
        }
        let (_, y, _) = sim.ship_pose();
        assert!((y - level.stand_y(0.0)).abs() < 0.5, "ship sank or bounced: y={y}");
        assert!(!sim.crashed);
        assert!(sim.visited_pads.is_empty(), "no pad visit at the neutral spawn");
        assert_eq!(sim.fuel, 50.0, "the start platform must not refuel");
    }

    #[test]
    fn hollows_geometry_keeps_chambers_tunnels_and_pads_open() {
        // Geometry lint for the hand-drawn map: the spawn, every chamber,
        // every tunnel midpoint and every pad deck must be open space (not
        // inside any rock polygon). Catches an authoring slip — a polygon
        // accidentally covering a passage — at unit-test time.
        let level = Level::parse(include_str!("../../levels/hollows.level"));
        let t = level.terrain.as_ref().expect("hollows must be a terrain level");
        assert_eq!(t.pads.len(), 5, "The Hollows ships with five pads");
        // The neutral start platform's deck must be open space too.
        let sp = t.start.expect("The Hollows spawns on a start platform");
        for dx in [-PAD_HALF_W, 0.0, PAD_HALF_W] {
            assert!(!t.point_in_rock(glam::vec2(sp.x + dx, sp.y + 0.4)),
                "start platform deck is buried in rock");
        }
        let waypoints = [
            (0.0, 5.0, "spawn chamber"),
            (-22.0, 5.5, "west tunnel"),
            (-45.0, 6.0, "west chamber"),
            (22.0, 6.5, "east tunnel"),
            (45.0, 7.0, "east chamber"),
            (0.0, 22.0, "central passage"),
            (0.0, 40.0, "upper chamber"),
            (25.0, 41.5, "upper tunnel"),
            (44.0, 25.0, "east passage"),
            (53.0, 43.0, "attic"),
        ];
        for (x, y, what) in waypoints {
            assert!(!t.point_in_rock(glam::vec2(x, y)), "{what} at ({x},{y}) is inside rock");
        }
        for p in &t.pads {
            // The whole deck span, just above the collider line, must be open.
            for dx in [-PAD_HALF_W, 0.0, PAD_HALF_W] {
                let q = glam::vec2(p.x + dx, p.y + 0.4);
                assert!(!t.point_in_rock(q), "pad at ({},{}) deck is buried in rock", p.x, p.y);
            }
        }
        // The spawn stand position itself.
        assert!(!t.point_in_rock(glam::vec2(0.0, level.stand_y(0.0))));
    }

    #[test]
    fn wells_geometry_keeps_the_cavern_and_every_shaft_open() {
        // Geometry lint for "Well, well, well": the cavern highway, all three
        // well shafts (sampled down their centre lines) and every base deck
        // must be open space. The shafts are drawn as perpendicular offsets
        // of a centre line, so an authoring slip shows up as rock ON that
        // line — exactly what this walks.
        let level = Level::parse(include_str!("../../levels/wells.level"));
        assert_eq!(level.scoring, Scoring::Time);
        let t = level.terrain.as_ref().expect("wells must be a terrain level");
        assert_eq!(t.pads.len(), 3, "Well, well, well ships with three bases");

        let sp = t.start.expect("Well, well, well spawns on a start platform");
        for dx in [-PAD_HALF_W, 0.0, PAD_HALF_W] {
            assert!(!t.point_in_rock(glam::vec2(sp.x + dx, sp.y + 0.4)),
                "start platform deck is buried in rock");
        }
        assert!(!t.point_in_rock(glam::vec2(0.0, level.stand_y(0.0))));

        // The cavern highway: open air from wall to wall, above the floor
        // humps and below the hanging spurs.
        for x in (-22..=136).step_by(4) {
            assert!(!t.point_in_rock(glam::vec2(x as f32, 10.0)),
                "cavern highway blocked at x={x}");
        }
        // Each well: mouth x, then waypoints along its centre line IN PATH
        // ORDER as (x, y). Path order, not depth order, because the siphon's
        // depth is not monotonic — it climbs back up between its two U-turns.
        // (name, mouth x, centre line) — an alias because the tuple trips
        // clippy::type_complexity written out inline.
        type Shaft = (&'static str, f32, &'static [(f32, f32)]);
        let shafts: [Shaft; 3] = [
            ("winding", 30.0,
             &[(32.5, -5.0), (37.8, -13.0), (28.7, -21.0), (22.0, -29.0),
               (30.3, -37.0), (38.0, -45.0), (32.1, -53.0)]),
            ("siphon", 60.0,
             &[(60.0, -11.0), (60.0, -22.0), (60.0, -33.0), (62.6, -40.4),
               (69.7, -43.0), (76.3, -39.3), (78.0, -31.0), (78.1, -20.6),
               (82.3, -14.3), (89.8, -13.4), (95.3, -18.6), (96.0, -28.0),
               (96.0, -39.0), (96.0, -50.0)]),
            ("deep", 118.0,
             &[(118.8, -10.0), (119.6, -20.0), (119.2, -30.0), (117.9, -40.0),
               (116.7, -50.0), (116.5, -60.0), (117.4, -70.0), (118.8, -80.0)]),
        ];
        for (name, mouth_x, line) in shafts {
            // The mouth is a hole in the cavern floor: open from above.
            for h in [2.0f32, 6.0, 12.0] {
                assert!(!t.point_in_rock(glam::vec2(mouth_x, h)),
                    "{name} well mouth blocked {h} m above the floor");
            }
            for &(x, y) in line {
                assert!(!t.point_in_rock(glam::vec2(x, y)),
                    "{name} well is rock at ({x}, {y})");
            }
            // Shape pins. A shaft flattened into a plain vertical hole would
            // still pass every point_in_rock above, so assert the shapes
            // themselves: how often the centre line reverses sideways (the
            // winding well's turns) and how often it reverses VERTICALLY
            // (the siphon climbing between its two U-turns).
            let steps: Vec<(f32, f32)> = line.windows(2)
                .map(|w| (w[1].0 - w[0].0, w[1].1 - w[0].1)).collect();
            let turns = steps.windows(2).filter(|s| s[0].0 * s[1].0 < 0.0).count();
            let flips = steps.windows(2).filter(|s| s[0].1 * s[1].1 < 0.0).count();
            match name {
                "winding" => assert!(turns >= 3,
                    "the winding well must turn at least three times, got {turns}"),
                "siphon" => {
                    // Down, up, down: two reversals, and the climb has to be
                    // a real one rather than a wobble.
                    assert_eq!(flips, 2,
                        "the siphon must U-turn up and then back down, got {flips}");
                    let climb: f32 = steps.iter().filter(|s| s.1 > 0.0).map(|s| s.1).sum();
                    assert!(climb > 15.0,
                        "the siphon's U-turn must climb properly, got {climb:.1} m");
                }
                "deep" => {
                    let wander = line.iter()
                        .map(|&(x, _)| (x - 118.0f32).abs()).fold(0.0, f32::max);
                    assert!(wander < 4.0,
                        "the deep well must stay near-straight, wandered {wander:.1} m");
                }
                _ => {}
            }
        }
        for p in &t.pads {
            for dx in [-PAD_HALF_W, 0.0, PAD_HALF_W] {
                assert!(!t.point_in_rock(glam::vec2(p.x + dx, p.y + 0.4)),
                    "base at ({},{}) deck is buried in rock", p.x, p.y);
            }
            // Room above the deck to shed a long fall's speed before landing.
            for h in [3.0f32, 6.0, 9.0] {
                assert!(!t.point_in_rock(glam::vec2(p.x, p.y + h)),
                    "base at ({},{}) has no braking room {h} m up", p.x, p.y);
            }
        }
    }

    #[test]
    fn every_wells_base_is_landable_and_the_last_one_completes() {
        // Each of the three bases must be a real landing: park on it with the
        // other two already visited and the run completes there. Catches a
        // deck the shaft geometry won't let the ship settle on.
        let level = Level::parse(include_str!("../../levels/wells.level"));
        let pads = level.terrain.as_ref().unwrap().pads.clone();
        let all = (1u64 << pads.len()) - 1;
        for (i, pad) in pads.iter().enumerate() {
            let mut sim = Sim::new(level.clone());
            let mut kf = spawn_keyframe(&level, 0.0);
            kf.x = pad.x;
            kf.y = pad.y + 0.78;
            kf.visited = all & !(1 << i); // every base but this one
            sim.restore(&kf);
            let mut completed = false;
            for _ in 0..(3.0 / PHYSICS_DT) as u32 {
                if sim.tick(InputState::default()).completed {
                    completed = true;
                    break;
                }
            }
            assert!(completed, "base {i} at ({},{}) never registered a landing",
                pad.x, pad.y);
            assert!(!sim.crashed, "base {i} landing destroyed the ship");
        }
    }

    #[test]
    fn crossroads_geometry_keeps_the_tunnel_both_shafts_and_pads_open() {
        // Geometry lint for the level traced from a pencil drawing: the
        // tunnel, both shafts, the routes round every boulder and every
        // deck must be open space; the five boulders must be solid.
        let level = Level::parse(include_str!("../../levels/crossroads.level"));
        let t = level.terrain.as_ref().expect("crossroads must be a terrain level");
        assert_eq!(level.scoring, crate::world::Level::parse("scoring = time").scoring);
        assert_eq!(t.pads.len(), 4, "The Crossroads ships with four pads");
        let sp = t.start.expect("The Crossroads spawns on a start platform");
        assert_eq!(sp.x, 0.0, "the start platform is the origin");
        let open = [
            (0.0, 5.0, "start"),
            (30.0, 19.5, "over boulder 1"),
            (30.0, 2.2, "under boulder 1"),
            (42.0, 6.0, "above the red-mark pad"),
            (60.0, 10.0, "tunnel west of the crossing"),
            (81.0, 10.0, "crossing, west of the bean"),
            (95.5, 10.0, "crossing, east of the bean"),
            (84.5, 26.0, "upper shaft mouth"),
            (78.0, 41.0, "upper shaft, west of its boulder"),
            (91.0, 41.0, "upper shaft, east of its boulder"),
            (84.5, 56.0, "upper shaft top"),
            (88.0, -8.0, "lower shaft mouth"),
            (81.0, -25.0, "lower shaft, west of its boulder"),
            (95.0, -25.0, "lower shaft, east of its boulder"),
            (88.0, -45.0, "lower shaft bottom"),
            (127.0, 16.0, "over boulder 3"),
            (127.0, -1.0, "under boulder 3"),
            (160.0, 3.0, "east tunnel"),
            (173.0, 0.0, "above the east pad"),
        ];
        for (x, y, what) in open {
            assert!(!t.point_in_rock(glam::vec2(x, y)), "{what} at ({x},{y}) is inside rock");
        }
        let solid = [
            (30.0, 14.0, "boulder 1"),
            (90.0, 10.0, "the bean"),
            (127.0, 10.4, "boulder 3"),
            (84.5, 47.4, "the upper shaft's boulder"),
            (88.0, -25.0, "the lower shaft's boulder"),
            (88.0, 70.0, "the upper shaft's cap"),
            (-20.0, 5.0, "the west end wall"),
            (185.0, 0.0, "the east end wall"),
        ];
        for (x, y, what) in solid {
            assert!(t.point_in_rock(glam::vec2(x, y)), "{what} at ({x},{y}) is not rock");
        }
        for p in t.pads.iter().chain(std::iter::once(&sp)) {
            for dx in [-PAD_HALF_W, 0.0, PAD_HALF_W] {
                assert!(!t.point_in_rock(glam::vec2(p.x + dx, p.y + 0.2)),
                    "deck at ({},{}) is buried in rock", p.x, p.y);
                // …and it must rest on rock, not hang in the air.
                assert!(t.point_in_rock(glam::vec2(p.x + dx, p.y - 1.2)),
                    "deck at ({},{}) has no ground under it", p.x, p.y);
            }
            for h in [3.0f32, 6.0] {
                assert!(!t.point_in_rock(glam::vec2(p.x, p.y + h)),
                    "deck at ({},{}) has no braking room {h} m up", p.x, p.y);
            }
        }
        assert!(!t.point_in_rock(glam::vec2(0.0, level.stand_y(0.0))));
    }

    #[test]
    fn every_crossroads_pad_is_landable_and_the_last_one_completes() {
        let level = Level::parse(include_str!("../../levels/crossroads.level"));
        let pads = level.terrain.as_ref().unwrap().pads.clone();
        let all = (1u64 << pads.len()) - 1;
        for (i, pad) in pads.iter().enumerate() {
            let mut sim = Sim::new(level.clone());
            let mut kf = spawn_keyframe(&level, 0.0);
            kf.x = pad.x;
            kf.y = pad.y + 0.78;
            kf.visited = all & !(1 << i);
            sim.restore(&kf);
            let mut completed = false;
            for _ in 0..(3.0 / PHYSICS_DT) as u32 {
                if sim.tick(InputState::default()).completed {
                    completed = true;
                    break;
                }
            }
            assert!(completed, "pad {i} at ({},{}) never registered a landing", pad.x, pad.y);
            assert!(!sim.crashed, "pad {i} landing destroyed the ship");
        }
        // The start platform is neutral: idling on it visits nothing.
        let mut sim = Sim::new(level.clone());
        for _ in 0..(2.0 / PHYSICS_DT) as u32 {
            assert!(!sim.tick(InputState::default()).completed);
        }
        assert!(!sim.crashed, "the spawn destroyed the ship");
        let (x, y, _) = sim.ship_pose();
        assert!(x.abs() < 0.2 && (y - level.stand_y(0.0)).abs() < 0.3, "ship moved off the start: ({x},{y})");
    }

    #[test]
    fn the_crossroads_shaft_climb_fits_the_stock_tank() {
        // The lower shaft is 52 m deep and the level flies on the stock
        // tank: a full-throttle climb from its pad back to the tunnel floor
        // must leave most of a (refilled) tank for the rest of the route.
        let level = Level::parse(include_str!("../../levels/crossroads.level"));
        let pad = level.terrain.as_ref().unwrap().pads[3];
        let mut sim = Sim::new(level.clone());
        let mut kf = spawn_keyframe(&level, 0.0);
        kf.x = 81.5; // clear of the shaft's boulder
        kf.y = pad.y + 0.78;
        sim.restore(&kf);
        let burn = InputState::from_controls(1.0, 0, 0.0, 0.0, false);
        let mut ticks = 0;
        while sim.ship_pose().1 < 0.0 {
            sim.tick(burn);
            ticks += 1;
            assert!(ticks < 20 * 120 && !sim.crashed, "the climb never reached the tunnel");
        }
        eprintln!("climb: {} s, fuel left {}", ticks as f32 * PHYSICS_DT, sim.fuel);
        assert!(sim.fuel > 0.6 * sim.fuel_cap(), "climb burned too much: {} left", sim.fuel);
    }

    #[test]
    fn spawn_has_ground_under_the_ship() {
        // The window syncs inside restore/tick, so even tick 0 collides:
        // an idle ship must still be standing (not fallen through) after 2 s.
        let mut sim = Sim::new(Level::demo());
        for _ in 0..240 {
            sim.tick(InputState::default());
        }
        let (_, y, _) = sim.ship_pose();
        let (_, vy) = sim.ship_vel();
        assert!((y - Level::demo().stand_y(0.0)).abs() < 0.5, "ship sank or bounced: y={y}");
        assert!(vy.abs() < 0.2, "ship still moving vertically: vy={vy}");
        assert!(!sim.crashed);
    }

    #[test]
    fn empty_tank_kills_thrust_and_rcs() {
        // Mid-air with a whisker of fuel (NOT on the spawn pad — parked
        // ships refuel, which is exactly what this test must not trigger).
        let lvl = Level::demo();
        let mut sim = Sim::new(lvl.clone());
        let mut kf = spawn_keyframe(&lvl, 30.0);
        kf.y = lvl.cave_center(30.0);
        kf.fuel = 0.05;
        sim.restore(&kf);
        let burn = InputState::from_controls(1.0, 1, 0.0, 0.0, false);
        for _ in 0..120 {
            sim.tick(burn);
        }
        assert_eq!(sim.fuel, 0.0);
        // With the tank dry the engine is dead: the ship is falling.
        let (_, vy) = sim.ship_vel();
        assert!(vy < 0.0, "ship not falling on an empty tank: vy={vy}");
    }

    #[test]
    fn parked_on_spawn_pad_scores_and_refuels() {
        // stand_y(0) parks the ship on pad 0; sitting still past
        // PAD_LAND_TIME must register the visit and start refueling.
        let mut sim = Sim::new(Level::demo());
        sim.fuel = 50.0;
        let mut scored = false;
        let mut landed = false;
        for _ in 0..(2.0 / PHYSICS_DT) as u32 {
            let rep = sim.tick(InputState::default());
            scored |= rep.scored;
            landed |= rep.landed;
        }
        assert!(scored, "first visit never scored");
        assert!(landed, "never registered as landed");
        assert_eq!(sim.score, PAD_POINTS);
        assert!(sim.fuel > 50.0, "no refuel happened");
    }

    // A ship placed on ONE foot at the given tilt, at rest, low foot exactly
    // on the deck of the pad nearest the spawn.
    #[test]
    fn the_header_ruleset_picks_the_physics_engine() {
        // Rulesets 1–2 build the frozen rapier-0.23 engine, ruleset 3 the
        // modern one — and the choice is real: the same input stream flown
        // under ruleset 2 and ruleset 3 (identical numbers, different
        // solver) does NOT produce the same trajectory. That divergence is
        // the whole reason the engine is part of the ruleset (engine.rs).
        assert_eq!(Sim::with_rules(Level::demo(), ruleset_v1()).engine(), Engine::Legacy);
        assert_eq!(Sim::with_rules(Level::demo(), ruleset_v2()).engine(), Engine::Legacy);
        assert_eq!(Sim::with_rules(Level::demo(), ruleset_v3()).engine(), Engine::Modern);
        assert_eq!(Sim::new(Level::demo()).engine(), Engine::Modern, "live play flies the new engine");
        let (_, on_v2) = record_scripted_flight_with(Level::demo(), 1800, ruleset_v2());
        let (_, on_v3) = record_scripted_flight_with(Level::demo(), 1800, ruleset_v3());
        assert!(
            on_v2.len() != on_v3.len()
                || on_v2.iter().zip(&on_v3).any(|(a, b)| {
                    a.x.to_bits() != b.x.to_bits() || a.y.to_bits() != b.y.to_bits()
                }),
            "the two engines flew bit-identical trajectories — is the engine flag wired?"
        );
        // Each engine resims its own recording bit-exactly through the wire.
        for rules in [ruleset_v2(), ruleset_v3()] {
            let (rec, kfs) = record_scripted_flight_with(Level::demo(), 1800, rules);
            let (back, _) = Recording::deserialize(&rec.serialize(0)).unwrap();
            assert_eq!(Engine::of(&back.params), Engine::of(&rules));
            for (a, b) in kfs.iter().zip(resim(&back).iter()) {
                assert_physics_eq(a, b);
            }
        }
    }

    #[test]
    fn the_legacy_engine_reproduces_recordings_made_before_the_engine_split() {
        // Four blobs recorded NATIVELY by the pre-engine sim-core (rapier
        // 0.23 as the one and only engine, 2026-09-13, main @0446e93):
        // rulesets 1 and 2, procedural with boulders, without, endless, and
        // hand-drawn — every collider path. The Legacy engine is that code
        // moved verbatim, so it must reproduce every recorded keyframe and
        // the recorded crash tick. Bit-exact on the recording platform; the
        // 1 mm tolerance only absorbs a libm ulp on another host — an
        // engine change diverges by decimetres and crashes on other ticks
        // (measured: 0 of 102 such fixtures survived rapier 0.31 as-is).
        let fixtures: [(&str, &[u8]); 4] = [
            ("expanse/ruleset 1", include_bytes!("../fixtures/legacy-expanse-ruleset1.pgrec")),
            ("glide/ruleset 2", include_bytes!("../fixtures/legacy-glide-ruleset2.pgrec")),
            ("flux/ruleset 1", include_bytes!("../fixtures/legacy-flux-ruleset1.pgrec")),
            ("hollows/ruleset 2", include_bytes!("../fixtures/legacy-hollows-ruleset2.pgrec")),
        ];
        for (name, bytes) in fixtures {
            let data = crate::replay::decompress(bytes).expect(name);
            let (rec, _) = Recording::deserialize(&data).expect(name);
            assert_eq!(Engine::of(&rec.params), Engine::Legacy, "{name}");
            assert!(rec.keyframes.len() >= 7, "{name}: fixture too short to mean anything");
            let out = resim(&rec);
            assert_eq!(out.len(), rec.keyframes.len(), "{name}: keyframe count / crash tick");
            for (a, b) in rec.keyframes.iter().zip(out.iter()) {
                assert_eq!(a.tick, b.tick, "{name}");
                let dp = ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt();
                let dv = ((a.vx - b.vx).powi(2) + (a.vy - b.vy).powi(2)).sqrt();
                assert!(dp < 1e-3 && dv < 1e-3, "{name} @{}: drift {dp} m / {dv} m/s", a.tick);
                assert!((a.hull - b.hull).abs() < 1e-3 && (a.fuel - b.fuel).abs() < 1e-3, "{name} @{}", a.tick);
            }
        }
    }

    fn one_foot_pose(sim: &Sim, a: f32) -> Keyframe {
        let cx = sim.pads.values().map(|p| p.cx).min_by(|a, b| a.abs().total_cmp(&b.abs())).unwrap();
        let pad_y = sim.pads.values().find(|p| p.cx == cx).unwrap().y;
        let y = pad_y - (-FOOT_X * a.sin() + FOOT_Y * a.cos());
        Keyframe {
            tick: 0, x: cx, y, rot_re: a.cos(), rot_im: a.sin(), vx: 0.0, vy: 0.0, angvel: 0.0,
            fuel: 100.0, hull: 100.0, glow: 0.0, land_timer: 0.0, visited: 0, run_ticks: 0,
        }
    }

    #[test]
    fn ruleset_2_ship_never_sleeps_so_gravity_finishes_a_crooked_touchdown() {
        // 0.4 rad on one foot, just short of the tipping point: the righting
        // torque is tiny, the rock-back takes > 2 s at < 0.5 rad/s, and
        // under ruleset 1 Rapier's sleep timer FREEZES the ship mid-rock
        // (measured: asleep at 0.188 rad after 2.0 s, one foot 12 cm up —
        // the "stuck on one leg" report). Ruleset 2 builds the body with
        // can_sleep(false): gravity keeps working, the ship comes level,
        // both feet touch and the landing registers.
        let mut legacy = Sim::with_rules(Level::demo(), ruleset_v1());
        let kf = one_foot_pose(&legacy, 0.4);
        legacy.restore(&kf);
        for _ in 0..480 {
            legacy.tick(InputState::default());
        }
        assert!(legacy.ship_sleeping(), "ruleset 1 keeps the legacy sleep");
        assert!(legacy.ship_pose().2 > 0.15, "frozen mid-rock: {}", legacy.ship_pose().2);

        let mut sim = Sim::with_rules(Level::demo(), ruleset_v2());
        sim.restore(&kf);
        let mut landed = false;
        for _ in 0..720 {
            landed |= sim.tick(InputState::default()).landed;
            assert!(!sim.ship_sleeping(), "ruleset 2 never sleeps");
        }
        assert!(sim.ship_pose().2.abs() < 0.02, "levelled by gravity alone: {}", sim.ship_pose().2);
        assert!(landed, "the settled ship's landing registers");
    }
}
