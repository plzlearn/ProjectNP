// SPDX-License-Identifier: AGPL-3.0-or-later
//! A bot that walks as the game client walks: one input record per frame with a rising counter,
//! the frame time, the view, the camera and the keys or the pad's stick. The server moves a
//! client's body by each record's keys and holds it to the record's camera (the sim's
//! `move_from_input`); a bot that sends only points takes the server's test path instead, which
//! numbers no records (bot soak 2026-11-21: the state number fix of the remote players was not
//! exercised). The bot moves its own body by the same movement rules over the level's ground, as
//! the client moves its own, and puts its camera on a boom behind that body.
//!
//! The walk goes around solids by the server's own way search over the level's floors
//! ([`sim::mob_path::find_path_with`]: the floor lines of the mobs, the level collision, the
//! terrain): when the straight way ahead is closed, or the body stops getting nearer, the bot
//! asks for a way and walks its points. The search runs on a thread of its own
//! ([`sim::mob_path::PathPool`], as the sim's mobs search): the bot stands until the answer
//! comes, and its frames go on meanwhile (run 12, 2026-11-30: a way between the houses of
//! Windsward took the search up to 6.9 s, and the gateway drops a client that acks nothing for
//! about 2 s). The way search holds to the mobs' floor lines, and a player's
//! capsule meets solids those lines miss (runs8 2026-11-29: at 7309 3152 and 7274 3746 the way
//! led into a solid at knee height that the floor line did not see, and the bot pressed on it
//! for minutes): when the body stops getting nearer on its way too, the bot tries
//! [`DETOUR_DIRECTIONS`] directions with copies of its own body, each for [`DETOUR_FRAMES`] and
//! then [`DETOUR_FRAMES`] toward the goal, and walks the one that got it nearest, as a player
//! turns and tries another side. A way search
//! runs at most once each [`REPLAN_FRAMES`] (runs8: a closed way ahead asked for a new search
//! every frame after one that found none). A trip of [`crate::road_route::ROAD_TRIP_M`] or
//! more goes by the level's roads ([`crate::road_route`]): the walker walks the route's points
//! one after the other, then the goal. The route's search runs on a thread of its own too, and
//! the bot stands until it comes. It jumps where the floor ahead rises more than a step and less
//! than a jump, as a player does. It takes the server's place of its body when the server moves
//! it ([`RecordWalker::follow_server`]).
//!
//! [`Mover`] is the one frame maker of every bot: each mode says where to go, where to look,
//! which keys to press and which interaction to send, and the mover sends one record a frame,
//! as the client does (Observed: 16,991 inputs, 1589, in the 754 s of the shared retail capture
//! of the Preiddeu Farms event, 22.5 a second, with the client standing still part of the time).

use std::collections::VecDeque;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use clap::ValueEnum;
use nw_messages::{
    Bit8, ClientInputMsg, FrameKey, FrameMove, InputPosition, InputRecord, MoveKeys,
};
use nw_sim_core::camera_check::ZOOM_BOOMS_M;
use nw_sim_core::character::{AUTO_STEP_UP_M, PLAYER_RADIUS_M};
use nw_sim_core::{
    CameraView, CharacterInput, Ground, Intent, NoGround, Position, TrackInput, TrackedBody,
    yaw_toward,
};
use sim::mob_ai::{PATH_GOAL_SLACK_M, WAYPOINT_REACHED_M, floor_line};
use sim::mob_path::{PathPlan, PathPool, SearchOptions};

use crate::road_route::road_route;

/// The device whose input a walking bot sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum InputDevice {
    /// The keyboard: the forward key.
    Keys,
    /// A game pad: the left stick pushed forward.
    Pad,
}

/// The boom of the bot's camera, m: the 4 m zoom length, one of the client's resting booms
/// ([`ZOOM_BOOMS_M`]).
pub const CAMERA_BOOM_M: f32 = ZOOM_BOOMS_M[2];
/// The pitch of the bot's view, radians: a little down, toward the ground ahead (our choice; the
/// camera check holds any pitch).
pub const VIEW_PITCH: f32 = 0.3;
/// The bot is at its goal within this, m, and holds no key.
pub const ARRIVED_M: f32 = 0.3;
/// The server's place of the bot is this far from the bot's own body, m: the server moved it (a
/// teleport, a refused move), and the bot's body goes there, as the client takes the server's
/// correction. Above the distance of a few states of latency at the sprint speed.
pub const SERVER_MOVED_M: f32 = 3.0;
/// The time of one frame, the client's record rate: 30 records a second (the client's frame
/// time on the retail captures, 0.033 s in bit 5).
pub const FRAME: Duration = Duration::from_millis(33);
/// The status of a 3743 that takes the interaction.
const INTERACTION_TAKEN: u8 = 1;
/// The counter of the bot's first record.
const FIRST_COUNTER: u16 = 1;
/// The left stick pushed all the way forward.
const STICK_FORWARD: [f32; 2] = [0.0, 1.0];
/// How far ahead the bot looks for a closed way, m (a few steps at the run's speed).
const PROBE_M: f32 = 3.0;
/// The body gets nearer to its goal by at least this to count as progress, m.
const PROGRESS_M: f32 = 0.2;
/// Frames without progress after which the bot asks for a way around (1 s).
const REPLAN_FRAMES: u32 = 30;
/// Frames without progress while it walks after which the bot is stuck (15 s, after its ways
/// and detours failed: each gets its turn of [`REPLAN_FRAMES`]).
pub const STUCK_FRAMES: u32 = 450;
/// Frames in which the bot got no nearer to its goal after which it is stuck even while it
/// walks ways (ways and detours that lead around and back, none nearer). Our engineering limit
/// (60 s): the longest of the Windsward walks of run 12 (2026-11-30) went some 300 m around the
/// houses for a goal 91 m away and got nearer after about 40 s.
const LOST_FRAMES: u32 = 4 * STUCK_FRAMES;
/// Frames without progress after which a straight walk takes the road route, and a leg of the
/// route gives it up: the searches and detours get all their turns first, short of the walk
/// counting as stuck.
const ROUTE_GIVE_UP_FRAMES: u32 = STUCK_FRAMES - REPLAN_FRAMES;
/// A road route's point this near (ground plane) is passed, m: the road is some 4 to 8 m wide.
const ROUTE_POINT_REACH_M: f32 = 4.0;
/// The directions a detour tries, evenly around the body.
const DETOUR_DIRECTIONS: u8 = 16;
/// The options of the walker's way search: wider bounds than a mob's, as a bot searches once a
/// stall, not hundreds of times a tick (our engineering limits: run 12, 2026-11-30, a Windsward
/// trade walk of 91 m between houses, walls and fences, where a mob's 2,000 cells reached no way
/// out), and a way pulled straight only on its own floors (a player walks the floor a line ends
/// on).
const WAY_SEARCH: SearchOptions = SearchOptions {
    radius_m: 160.0,
    max_expanded: 60_000,
    same_floor_pulls: true,
};
/// The threads of a walker's way search: one, as it asks one way at a time.
const WAY_SEARCH_THREADS: usize = 1;
/// The longest the walker waits for the answer of a way search, and the life of its ask (our
/// engineering limit: about three times the longest search measured on the PC, 6.9 s for a
/// Windsward walk of run 12, 2026-11-30, as the game VM's cores may be slower).
const WAY_SEARCH_WAIT: Duration = Duration::from_secs(20);
/// The asker of a walker's way search: a pool of its own answers only it.
const WAY_ASKER: u64 = 0;
/// The name of the thread of a walker's road route search.
const ROUTE_THREAD_NAME: &str = "road-route";
/// The frames a detour's copy of the body walks in each direction and then toward the goal, and
/// the most frames the bot then walks the best direction (2 s).
const DETOUR_FRAMES: u32 = 60;
/// How far ahead of the feet the bot reads the floor for a jump, m (the traversal's
/// `MaxXYRange` 0.75 m, `StepUp_Automatic`).
const JUMP_LOOK_M: f32 = 0.75;
/// The highest rise the bot jumps onto, m: the retail jump's 1.00 m peak (move physics study
/// 2026-11-21, [`nw_sim_core::character::MOVING_JUMP_WIND_UP`]) less a margin for the feet.
const JUMP_RISE_M: f32 = 0.9;
/// Frames the jump key is held: the moving jump's wind-up
/// ([`nw_sim_core::character::MOVING_JUMP_WIND_UP`]); the body lifts in the 4th record.
const JUMP_HOLD_FRAMES: u8 = nw_sim_core::character::MOVING_JUMP_WIND_UP;
/// Frames in which the bot sends an interaction at most while it waits for the server's answer
/// (Inferred: a second at the record rate, far over the 14 to 52 ms of the answers). Observed
/// (war gate passes, `sim::world::door_frames`): each use got one 3743 14 to 52 ms after the
/// first of the client's four or five repeats: the client sends it until the answer.
pub const INTERACTION_FRAMES: u32 = 30;
/// Frames in which the bot sends a gather at most (Inferred: a minute at the record rate, over
/// the longest gather; the gather goes in every input until it ends, 3746).
pub const GATHER_FRAMES: u32 = 1_800;

/// Until when a frame sends an interaction ([`Mover::interact`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InteractionEnd {
    /// Until the server's answer (3743), at most [`INTERACTION_FRAMES`].
    Answer,
    /// Until the interaction ends (3746) or the server refuses it, at most [`GATHER_FRAMES`]:
    /// a gather.
    End,
}

/// The road route of a trip ([`RecordWalker::leg`]).
#[derive(Debug)]
struct Route {
    /// The trip's goal.
    trip: Position,
    /// The route's points (none: no route yet, or none found).
    points: Vec<Position>,
    /// The next point.
    next: usize,
    /// The route was searched for this trip.
    tried: bool,
    /// The answer of the route's search while it runs on its own thread: a search over land that
    /// does not join the two ends takes all its cells, some 245 ms on the PC (real level data
    /// 2026-11-30), more than [`FRAME`] and on the bot's loop no ack goes out meanwhile.
    pending: Option<mpsc::Receiver<Option<Vec<Position>>>>,
}

/// Where a frame walks: a place and how far short of it the body stops.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Goal {
    /// The place.
    pub at: Position,
    /// The body stops this far short of it, m.
    pub stop_m: f32,
}

/// Undying (T390): the stick (right, forward) that walks `around` radians from the view's yaw
/// (counterclockwise): the body's heading is the yaw less `atan2(right, forward)`
/// ([`Intent::toward_stick`]).
fn stick_around(around: f32) -> [f32; 2] {
    if around == 0.0 {
        return STICK_FORWARD;
    }
    [-around.sin(), around.cos()]
}

/// Undying (T390): the keys nearest to a walk `around` radians from the view's yaw: the eight
/// ways of the keys, each a share of [`KEY_SHARE`] or more of the stick.
fn keys_around(around: f32) -> MoveKeys {
    let [right, forward] = stick_around(around);
    MoveKeys {
        forward: forward >= KEY_SHARE,
        back: forward <= -KEY_SHARE,
        right: right >= KEY_SHARE,
        left: right <= -KEY_SHARE,
        ..MoveKeys::default()
    }
}

/// Undying (T390): the share of the stick from which a key is held: sin 22.5°, so each of the
/// eight key ways covers 45°.
const KEY_SHARE: f32 = 0.382_683_43;

/// What one frame does besides its walk.
#[derive(Debug, Clone, Copy, Default)]
pub struct FrameActs<'a> {
    /// The keys it presses, holds or lets go.
    pub keys: &'a [FrameKey],
    /// The view (yaw, pitch) it looks along while it does not walk; a walk looks ahead.
    pub look: Option<[f32; 2]>,
    /// Undying (T390): a walk keeps the view `look` and steps by the keys (or the stick) around
    /// it, as a player strafes with the camera on a target.
    pub strafe: bool,
    /// The interaction it sends (bit 8).
    pub interaction: Option<&'a Bit8>,
}

/// The way search of a walker ([`RecordWalker::aim`]): a [`PathPool`] over the ground it walks,
/// and the ask it waits for.
struct WaySearch {
    ground: SharedGround,
    pool: PathPool,
    waiting: Option<WayAsk>,
}

impl std::fmt::Debug for WaySearch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WaySearch")
            .field("waiting", &self.waiting)
            .finish_non_exhaustive()
    }
}

/// An ask of a walker's way search.
#[derive(Debug, Clone, Copy)]
struct WayAsk {
    /// Its id ([`PathPool::ask`]).
    id: u64,
    /// When it was asked.
    asked: Instant,
    /// It was asked on a stall: a stall with no way takes a detour.
    stalled: bool,
}

/// A bot's own body, walked by its records.
#[derive(Debug)]
pub struct RecordWalker {
    device: InputDevice,
    body: TrackedBody,
    /// The counter of the next record.
    counter: u16,
    /// The view's yaw of the last record.
    yaw: f32,
    /// The last record: the client sends it again after the new one.
    last: Option<InputRecord>,
    /// The body after each record, in order.
    track: Vec<Position>,
    /// The way around solids to the goal it walks to, from the server's way search.
    way: Option<PathPlan>,
    /// Its way search; `None` before its first search.
    search: Option<WaySearch>,
    /// The shortest length of its way still to walk, m, and the frames since it got shorter: a
    /// way around a solid may lead away from the goal first, so the way's own progress keeps it.
    way_best_m: f32,
    way_still_frames: u32,
    /// The shortest length still to walk of its ways to the goal, m, and the frames since it got
    /// shorter: progress along a way counts as progress of the walk ([`Self::stuck`]). A way
    /// given up because the body made no progress on it (a solid it meets that the search does
    /// not see) clears the shortest length: its way was not one the body walks. A walked way
    /// keeps it, so ways back to the same place nearest a goal that cannot be reached are no
    /// progress.
    ways_best_m: f32,
    ways_still_frames: u32,
    /// The nearest it got to its goal, m, the frames since it got nearer, and the frames since
    /// its last way search was asked or answered.
    best_m: f32,
    still_frames: u32,
    since_search: u32,
    /// The goal of its progress watch.
    watched: Option<Position>,
    /// Its body stood on a floor after its last record.
    on_floor: bool,
    /// The frames the jump key is still held.
    jump_frames: u8,
    /// The end of the detour it walks, and the frames it still walks it.
    detour: Option<(Position, u32)>,
    /// The stalls since it last got nearer: odd ones search a way, even ones take a detour.
    stalls: u32,
    /// The road route of its trip ([`Self::leg`]).
    route: Option<Route>,
    /// Undying (T389): it asks the way search on a closed way or a stall; off, it walks straight
    /// and takes detours only ([`Self::without_way_search`]).
    way_search: bool,
}

impl RecordWalker {
    /// Undying (T389): the walker without the way search: a closed way ahead is walked straight,
    /// and every stall takes a detour. A load test bot (swarm, pile, hunt) needs no way around
    /// solids, and the search of a bot was 93 % of the bot client's CPU (perf lab 2026-12-03).
    #[must_use]
    pub fn without_way_search(mut self) -> Self {
        self.way_search = false;
        self
    }

    /// A bot standing at `at` that walks with `device`.
    pub fn new(at: Position, device: InputDevice) -> Self {
        Self {
            device,
            body: TrackedBody::new(at),
            counter: FIRST_COUNTER,
            yaw: 0.0,
            last: None,
            track: vec![at],
            way: None,
            search: None,
            way_best_m: f32::INFINITY,
            way_still_frames: 0,
            ways_best_m: f32::INFINITY,
            ways_still_frames: 0,
            best_m: f32::INFINITY,
            still_frames: 0,
            since_search: 0,
            watched: None,
            on_floor: true,
            jump_frames: 0,
            detour: None,
            stalls: 0,
            route: None,
            way_search: true,
        }
    }

    /// Where its body is.
    pub const fn position(&self) -> Position {
        self.body.position()
    }

    /// Its body at the start and after each record, in order.
    pub fn track(&self) -> &[Position] {
        &self.track
    }

    /// Whether it walked [`STUCK_FRAMES`] frames toward its goal without progress (it got no
    /// nearer to the goal and walked no way shorter, [`Self::still_frames`]), or [`LOST_FRAMES`]
    /// without getting nearer.
    pub const fn stuck(&self) -> bool {
        self.still_frames() >= STUCK_FRAMES || self.still_frames >= LOST_FRAMES
    }

    /// The frames since its walk last made progress: since it got nearer to its goal, or since
    /// the length still to walk of its way got shorter (run 12, 2026-11-30: the way around the
    /// houses of Windsward from 7333.3 5392.6 to a tree 24 m east goes some 100 m, 60 m of them
    /// south and away from the tree).
    const fn still_frames(&self) -> u32 {
        if self.still_frames < self.ways_still_frames {
            self.still_frames
        } else {
            self.ways_still_frames
        }
    }

    /// Whether it walks a way around solids now.
    pub const fn on_way(&self) -> bool {
        self.way.is_some()
    }

    /// Takes the server's place of the bot, `server`: a place farther than [`SERVER_MOVED_M`]
    /// from its body is a move of the server, and the body stands there.
    pub fn follow_server(&mut self, server: Position) {
        let here = self.body.position();
        if (server.x - here.x).hypot(server.y - here.y) > SERVER_MOVED_M {
            self.stand_at(server);
        }
    }

    /// The server put the body at `at` (a teleport, a door, an unstuck, a respawn): it stands
    /// there and its way and progress start again.
    pub fn stand_at(&mut self, at: Position) {
        self.body.stand_at(at);
        self.track.push(at);
        self.way = None;
        self.stop_waiting();
        self.detour = None;
        self.route = None;
        self.watched = None;
        self.still_frames = 0;
    }

    /// One frame of `frame_s` toward `goal` (east and north, m) over `ground`, with the sea at
    /// `sea_level_m`, on the straight line: the body moves by the frame's keys or stick, and the
    /// input holds the new record and the last one, newest first. `None` when the camera falls
    /// outside what a record holds.
    pub fn frame(
        &mut self,
        goal: [f32; 2],
        frame_s: f32,
        ground: &(impl Ground + ?Sized),
        sea_level_m: f32,
    ) -> Option<ClientInputMsg> {
        let here = self.body.position();
        let moving = (goal[0] - here.x).hypot(goal[1] - here.y) > ARRIVED_M;
        let aim = moving.then_some(Position {
            x: goal[0],
            y: goal[1],
            z: here.z,
        });
        self.record(
            aim,
            false,
            FrameActs::default(),
            frame_s,
            ground,
            sea_level_m,
        )
    }

    /// One frame of `frame_s` toward `goal` (none: it stands) with `acts`, over `ground` with
    /// the sea at `sea_level_m`: the walk goes around solids by the server's way search and
    /// jumps onto a rise it cannot step onto (module text); it stands while its way search runs.
    /// `None` when the camera falls outside what a record holds.
    pub fn step(
        &mut self,
        goal: Option<Goal>,
        acts: FrameActs<'_>,
        frame_s: f32,
        ground: &SharedGround,
        sea_level_m: f32,
    ) -> Option<ClientInputMsg> {
        let here = self.body.position();
        let goal = goal
            .filter(|goal| here.horizontal_distance(goal.at) > goal.stop_m + ARRIVED_M)
            .map(|goal| self.leg(goal, here, ground, sea_level_m));
        let Some(goal) = goal else {
            self.way = None;
            self.stop_waiting();
            self.detour = None;
            self.watched = None;
            self.still_frames = 0;
            return self.record(None, false, acts, frame_s, &**ground, sea_level_m);
        };
        self.watch(goal.at, here);
        let aim = self.aim(goal, here, frame_s, ground, sea_level_m);
        let jump = aim.is_some_and(|aim| self.jump_due(here, aim, &**ground));
        self.record(aim, jump, acts, frame_s, &**ground, sea_level_m)
    }

    /// The goal of the frame's leg of the trip to `goal` from `here`: the next point of the trip's
    /// road route ([`road_route`] over `ground`, the sea at `sea_level_m`), else `goal`. The walk
    /// goes straight first, as it reaches most goals; one that stalls for
    /// [`ROUTE_GIVE_UP_FRAMES`] takes the road route from there, once a trip, and a route leg it
    /// stalls on gives the route up. The route's search runs on its own thread, and the walker
    /// stands until its answer comes ([`Self::waits_for_route`]). A route point within
    /// [`ROUTE_POINT_REACH_M`] is passed.
    fn leg(&mut self, goal: Goal, here: Position, ground: &SharedGround, sea_level_m: f32) -> Goal {
        let stalled = self.still_frames() >= ROUTE_GIVE_UP_FRAMES;
        let route = match &mut self.route {
            Some(route) if route.trip == goal.at => route,
            route => route.insert(Route {
                trip: goal.at,
                points: Vec::new(),
                next: 0,
                tried: false,
                pending: None,
            }),
        };
        if stalled {
            if route.next < route.points.len() {
                // Real level data 2026-11-30: a route's last land cells ended 31 m short of the
                // goal at 8465.4 3501.3, where the straight walk got there.
                route.next = route.points.len();
            } else if !route.tried {
                route.tried = true;
                route.pending = search_route(Arc::clone(ground), here, goal.at, sea_level_m);
            }
        }
        if let Some(pending) = &route.pending {
            match pending.try_recv() {
                Ok(points) => {
                    route.points = points.unwrap_or_default();
                    route.next = 0;
                    route.pending = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => route.pending = None,
            }
        }
        while route
            .points
            .get(route.next)
            .is_some_and(|point| here.horizontal_distance(*point) <= ROUTE_POINT_REACH_M)
        {
            route.next += 1;
        }
        route.points.get(route.next).map_or(goal, |point| Goal {
            at: *point,
            stop_m: 0.0,
        })
    }

    /// Notes how near the body at `here` is to `goal`: a goal more than the sim's
    /// [`PATH_GOAL_SLACK_M`] from the watched one starts the watch again, with no way and no
    /// search; a nearer one (a goal that moves, such as a mob) keeps them, as a mob keeps its way
    /// to a target that moved that little. Else a goal that moved each frame asked a new search
    /// each frame, and the walker stood while it waited for the answers.
    fn watch(&mut self, goal: Position, here: Position) {
        let new_goal = self
            .watched
            .is_none_or(|watched| watched.horizontal_distance(goal) > PATH_GOAL_SLACK_M);
        if new_goal {
            self.watched = Some(goal);
            self.way = None;
            self.stop_waiting();
            self.detour = None;
            self.best_m = f32::INFINITY;
            self.still_frames = 0;
            self.ways_best_m = f32::INFINITY;
            self.ways_still_frames = 0;
            // A new goal may ask for its way at once.
            self.since_search = REPLAN_FRAMES;
        }
        let distance = here.horizontal_distance(goal);
        self.since_search = self.since_search.saturating_add(1);
        if distance < self.best_m - PROGRESS_M {
            self.best_m = distance;
            self.still_frames = 0;
            self.stalls = 0;
        } else if !self.waits_for_search() {
            // The frames it stands for its search are no frames of its walk (runs8 2026-11-29,
            // 7310.1 3151.4: three searches of some 4 s each for a goal 71 m away).
            self.still_frames = self.still_frames.saturating_add(1);
        }
        if !self.waits_for_search() {
            self.ways_still_frames = self.ways_still_frames.saturating_add(1);
        }
    }

    /// Whether it waits for the answer of its way search or of its road route search.
    fn waits_for_search(&self) -> bool {
        self.waits_for_route()
            || self
                .search
                .as_ref()
                .is_some_and(|search| search.waiting.is_some())
    }

    /// Whether it waits for the answer of its road route search ([`Self::leg`]).
    fn waits_for_route(&self) -> bool {
        self.route
            .as_ref()
            .is_some_and(|route| route.pending.is_some())
    }

    /// The place the frame walks to on its way to `goal` from `here`: the end of its detour,
    /// else the next point of its way around solids, else the goal; `None` while it waits for
    /// its way search or its road route search. A way is asked when the straight way ahead is closed or the walk made no
    /// progress for [`REPLAN_FRAMES`], at most once each [`REPLAN_FRAMES`]; every second stall,
    /// or a search on a stall that found no way, takes a detour ([`Self::detour_end`]). A way is
    /// given up when it is walked or when the length of it still to walk got no shorter for
    /// [`REPLAN_FRAMES`]: run 12 (2026-11-30) trade bot, a solid at 7340.6 5394.2 in Windsward,
    /// and the way around it led 20 m back from the goal first; given up on the bot's distance
    /// to the goal, the way was dropped each second.
    fn aim(
        &mut self,
        goal: Goal,
        here: Position,
        frame_s: f32,
        ground: &SharedGround,
        sea_level_m: f32,
    ) -> Option<Position> {
        if self.waits_for_route() {
            return None;
        }
        if let Some((end, frames)) = self.detour.take()
            && frames > 0
            && here.horizontal_distance(end) > WAYPOINT_REACHED_M
        {
            self.detour = Some((end, frames - 1));
            return Some(end);
        }
        match self.answer(here) {
            Some(Answer::Waiting) => return None,
            Some(Answer::NoWayOnStall) => {
                if let Some(end) = self.take_detour(goal.at, frame_s, &**ground, sea_level_m) {
                    return Some(end);
                }
            }
            Some(Answer::Taken) | None => {}
        }
        if let Some(way) = &mut self.way {
            while way.next_point().is_some_and(|point| reached(here, point)) {
                way.advance();
            }
            let left_m = way_left_m(way, here);
            if left_m < self.way_best_m - PROGRESS_M {
                self.way_best_m = left_m;
                self.way_still_frames = 0;
            } else {
                self.way_still_frames = self.way_still_frames.saturating_add(1);
            }
            if left_m < self.ways_best_m - PROGRESS_M {
                self.ways_best_m = left_m;
                self.ways_still_frames = 0;
                self.stalls = 0;
            }
            let blocked =
                self.way_still_frames >= REPLAN_FRAMES && self.since_search >= REPLAN_FRAMES;
            if blocked {
                self.ways_best_m = f32::INFINITY;
            }
            if way.walked() || blocked {
                self.way = None;
            }
        }
        // A way gets its own time to make progress before the next search.
        let stalled = self.still_frames() >= REPLAN_FRAMES && self.since_search >= REPLAN_FRAMES;
        if self.way.is_none()
            && self.since_search >= REPLAN_FRAMES
            && (stalled || closed(&**ground, here, goal.at))
        {
            self.since_search = 0;
            if stalled {
                self.stalls += 1;
            }
            if self.way_search
                && (!stalled || self.stalls % 2 == 1)
                && self.ask_way(here, goal.at, stalled, ground)
            {
                return None;
            }
            if stalled && let Some(end) = self.take_detour(goal.at, frame_s, &**ground, sea_level_m)
            {
                return Some(end);
            }
        }
        Some(
            self.way
                .as_ref()
                .and_then(PathPlan::next_point)
                .unwrap_or(goal.at),
        )
    }

    /// Asks its way search for the way from `here` to `goal` over `ground`, on a stall when
    /// `stalled`; a search over another ground starts a new pool. Whether it asked: `false`
    /// when the system refused the search its thread.
    fn ask_way(
        &mut self,
        here: Position,
        goal: Position,
        stalled: bool,
        ground: &SharedGround,
    ) -> bool {
        let search = match &mut self.search {
            Some(search) if Arc::ptr_eq(&search.ground, ground) => search,
            slot => {
                let Ok(pool) = PathPool::with_options(
                    Arc::clone(ground),
                    WAY_SEARCH_THREADS,
                    WAY_SEARCH_WAIT,
                    WAY_SEARCH,
                ) else {
                    return false;
                };
                slot.insert(WaySearch {
                    ground: Arc::clone(ground),
                    pool,
                    waiting: None,
                })
            }
        };
        // Undying (T380): a full pool refuses the ask: no search this time.
        let Some(id) = search
            .pool
            .ask(WAY_ASKER, here, goal, None, PLAYER_RADIUS_M, false)
        else {
            return false;
        };
        search.waiting = Some(WayAsk {
            id,
            asked: Instant::now(),
            stalled,
        });
        true
    }

    /// The state of its way search's ask: the way is taken when its answer came in (a search
    /// that waited [`WAY_SEARCH_WAIT`] found none), its length still to walk from `here` the
    /// mark of its progress; `None` when it waits for no answer.
    fn answer(&mut self, here: Position) -> Option<Answer> {
        let search = self.search.as_mut()?;
        let ask = search.waiting?;
        let answer = search
            .pool
            .answers()
            .into_iter()
            .find(|answer| answer.id == ask.id);
        if answer.is_none() && ask.asked.elapsed() < WAY_SEARCH_WAIT {
            return Some(Answer::Waiting);
        }
        if answer.is_none() {
            // Undying (T389): the walker gives the ask up: its search stops and frees the thread.
            search.pool.give_up_through(ask.id);
        }
        search.waiting = None;
        // The next search waits [`REPLAN_FRAMES`] of walk from the answer: an ask the straight
        // way's closed probe makes again at once stood the walker for good before a goal that
        // no way reaches (runs8 2026-11-29: 0.66 m from 7360.2 3101.7, searches of 4.5 s).
        self.since_search = 0;
        self.way = answer.and_then(|answer| answer.plan);
        self.way_best_m = self
            .way
            .as_ref()
            .map_or(f32::INFINITY, |way| way_left_m(way, here));
        self.way_still_frames = 0;
        self.ways_best_m = self.ways_best_m.min(self.way_best_m);
        Some(if ask.stalled && self.way.is_none() {
            Answer::NoWayOnStall
        } else {
            Answer::Taken
        })
    }

    /// It waits for no answer of its way search: the ask was for another goal or place.
    fn stop_waiting(&mut self) {
        if let Some(search) = &mut self.search
            && let Some(ask) = search.waiting.take()
        {
            // Undying (T389): its search stops and frees the thread for the next ask.
            search.pool.give_up_through(ask.id);
        }
    }

    /// Takes a detour toward `goal` ([`Self::detour_end`]): the end of its first frame.
    fn take_detour(
        &mut self,
        goal: Position,
        frame_s: f32,
        ground: &dyn Ground,
        sea_level_m: f32,
    ) -> Option<Position> {
        let end = self.detour_end(goal, frame_s, ground, sea_level_m);
        self.detour = end.map(|end| (end, DETOUR_FRAMES));
        end
    }

    /// Where a detour toward `goal` ends: of [`DETOUR_DIRECTIONS`] walks of a copy of the body,
    /// [`DETOUR_FRAMES`] frames of `frame_s` in the direction and as many toward the goal, the
    /// end of the direction of the walk that got nearest to the goal; else (none got nearer)
    /// the end of the direction that went farthest from the stall. `None` when no walk moved the
    /// body.
    fn detour_end(
        &self,
        goal: Position,
        frame_s: f32,
        ground: &dyn Ground,
        sea_level_m: f32,
    ) -> Option<Position> {
        let here = self.body.position();
        let from_goal = here.horizontal_distance(goal);
        // Each direction's end, and the body's distance to the goal after its walk on.
        let walks: Vec<(Position, f32)> = (0..DETOUR_DIRECTIONS)
            .map(|direction| {
                let yaw =
                    std::f32::consts::TAU * f32::from(direction) / f32::from(DETOUR_DIRECTIONS);
                let mut body = self.body.clone();
                for _ in 0..DETOUR_FRAMES {
                    walk_forward(&mut body, yaw, frame_s, ground, sea_level_m);
                }
                let end = body.position();
                for _ in 0..DETOUR_FRAMES {
                    let toward = yaw_toward(body.position(), goal);
                    walk_forward(&mut body, toward, frame_s, ground, sea_level_m);
                }
                (end, body.position().horizontal_distance(goal))
            })
            .filter(|(end, _)| here.horizontal_distance(*end) > PROGRESS_M)
            .collect();
        let nearer = walks
            .iter()
            .filter(|(_, left_m)| *left_m < from_goal - PROGRESS_M)
            .min_by(|(_, a), (_, b)| a.total_cmp(b))
            .map(|(end, _)| *end);
        nearer.or_else(|| {
            walks.into_iter().map(|(end, _)| end).max_by(|a, b| {
                here.horizontal_distance(*a)
                    .total_cmp(&here.horizontal_distance(*b))
            })
        })
    }

    /// Whether the frame holds the jump key: the body stands on a floor and the floor ahead
    /// toward `aim` rises more than the automatic step-up and less than a jump, or a jump is
    /// still winding up.
    fn jump_due(&mut self, here: Position, aim: Position, ground: &dyn Ground) -> bool {
        if self.jump_frames > 0 {
            self.jump_frames -= 1;
            return true;
        }
        if !self.on_floor {
            return false;
        }
        let distance = here.horizontal_distance(aim).max(f32::EPSILON);
        let share = JUMP_LOOK_M / distance;
        let ahead_x = (aim.x - here.x).mul_add(share, here.x);
        let ahead_y = (aim.y - here.y).mul_add(share, here.y);
        let rise = ground
            .floor_at(ahead_x, ahead_y, here.z + JUMP_RISE_M)
            .map(|floor| floor - here.z);
        let jumps = rise.is_some_and(|rise| rise > AUTO_STEP_UP_M && rise <= JUMP_RISE_M);
        if jumps {
            self.jump_frames = JUMP_HOLD_FRAMES - 1;
        }
        jumps
    }

    /// One record toward `aim` (none: no walk), holding the jump key when `jump`, with `acts`.
    fn record(
        &mut self,
        aim: Option<Position>,
        jump: bool,
        acts: FrameActs<'_>,
        frame_s: f32,
        ground: &(impl Ground + ?Sized),
        sea_level_m: f32,
    ) -> Option<ClientInputMsg> {
        let here = self.body.position();
        let mut pitch = VIEW_PITCH;
        // Undying (T390): the walk's heading less the view's yaw, for a strafe.
        let mut around = 0.0;
        match (aim, acts.look) {
            (Some(aim), Some([yaw, look_pitch])) if acts.strafe => {
                around = yaw_toward(here, aim) - yaw;
                self.yaw = yaw;
                pitch = look_pitch;
            }
            (Some(aim), _) => self.yaw = yaw_toward(here, aim),
            (None, Some([yaw, look_pitch])) => {
                self.yaw = yaw;
                pitch = look_pitch;
            }
            (None, None) => {}
        }
        let moves = match (aim.is_some(), self.device) {
            (false, _) => FrameMove::Keys(MoveKeys::default()),
            (true, InputDevice::Keys) => FrameMove::Keys(keys_around(around)),
            (true, InputDevice::Pad) => FrameMove::Stick(stick_around(around)),
        };
        let view = [self.yaw, pitch];
        let mut record = InputRecord::frame(self.counter, frame_s, view, camera_at(here)?, moves);
        if jump {
            record = record.with_key(FrameKey::Jump);
        }
        for key in acts.keys {
            record = record.with_key(*key);
        }
        // The keys as the server reads them back from the record (the stick in its bytes).
        let keys = record.move_keys();
        let (mut intent, yaw) = Intent::of_keys(keys.forward, keys.back, keys.left, keys.right)
            .with_stick(record.left_stick())
            .toward_stick(self.yaw);
        intent.jump = keys.jump;
        let tracked = self.body.record(
            TrackInput {
                character: CharacterInput {
                    intent,
                    yaw,
                    dt_s: frame_s,
                },
                view: None,
                boom_key: false,
                action_started: acts.keys.contains(&FrameKey::AttackPress),
            },
            ground,
            sea_level_m,
        );
        self.on_floor = tracked.on_floor;
        let body = self.body.position();
        self.track.push(body);
        let camera =
            CameraView::of_body(body, self.yaw, pitch, CAMERA_BOOM_M, self.body.velocity()).camera;
        record.bit_7 = Some(camera_at(camera)?);
        self.counter = self.counter.wrapping_add(1);
        let records = std::iter::once(record.clone())
            .chain(self.last.replace(record))
            .collect();
        let input = ClientInputMsg {
            records,
            ..ClientInputMsg::default()
        };
        Some(match acts.interaction {
            Some(body) => input.interacting(body.clone()),
            None => input,
        })
    }
}

/// The state of the ask of a walker's way search ([`RecordWalker::answer`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    /// The answer has not come in.
    Waiting,
    /// The answer's way (or none) is taken.
    Taken,
    /// An ask on a stall found no way.
    NoWayOnStall,
}

/// Starts the search of the road route from `from` to `to` over `ground` (the sea at
/// `sea_level_m`) on a thread of its own ([`road_route`]); the receiver of its answer, `None`
/// when the system refused the thread (the trip then has no route).
fn search_route(
    ground: SharedGround,
    from: Position,
    to: Position,
    sea_level_m: f32,
) -> Option<mpsc::Receiver<Option<Vec<Position>>>> {
    let (answer, answers) = mpsc::channel();
    std::thread::Builder::new()
        .name(ROUTE_THREAD_NAME.to_owned())
        .spawn(move || {
            // The walker may have left the trip; then nobody waits for the answer.
            let _ = answer.send(road_route(&*ground, from, to, sea_level_m));
        })
        .ok()
        .map(|_| answers)
}

/// The length still to walk from `here` by `way`, m: to its next point, along its points, and on
/// from its last point to its goal (a way that ends short of it).
fn way_left_m(way: &PathPlan, here: Position) -> f32 {
    let points = way.points.get(way.next..).unwrap_or_default();
    let mut from = here;
    let along_m = points.iter().fold(0.0, |left_m, point| {
        let leg_m = from.horizontal_distance(*point);
        from = *point;
        left_m + leg_m
    });
    along_m + from.horizontal_distance(way.goal)
}

/// Whether the body at `here` reached the way's point `point`: within the sim's
/// [`WAYPOINT_REACHED_M`] of it (the way was checked from there, and a point left farther away
/// can put a corner of a solid on the line to the next one: run 12, 2026-11-30, a stair's side
/// at 7319.3 5372.0 in Windsward, met from 0.59 m beside the point) and on its floor, within a
/// step of its height (a body in the air over a point lands where the next leg takes it: there,
/// back on the gallery at 7342 5407 z 82.7 over the point at z 80.1 it dropped to).
fn reached(here: Position, point: Position) -> bool {
    here.horizontal_distance(point) <= WAYPOINT_REACHED_M
        && (here.z - point.z).abs() <= AUTO_STEP_UP_M
}

/// One frame of `frame_s` of `body` walking forward along `yaw` over `ground` (the sea at
/// `sea_level_m`), by the movement rules of the bot's own records.
fn walk_forward(
    body: &mut TrackedBody,
    yaw: f32,
    frame_s: f32,
    ground: &dyn Ground,
    sea_level_m: f32,
) {
    let (intent, yaw) = Intent::of_keys(true, false, false, false).toward_stick(yaw);
    body.record(
        TrackInput {
            character: CharacterInput {
                intent,
                yaw,
                dt_s: frame_s,
            },
            view: None,
            boom_key: false,
            action_started: false,
        },
        ground,
        sea_level_m,
    );
}

/// Whether the straight way from `here` toward `goal` closes within [`PROBE_M`]: the server's
/// floor line (slope, step, walls at knee height, edges, solids) does not reach the probe's end.
fn closed(ground: &dyn Ground, here: Position, goal: Position) -> bool {
    let distance = here.horizontal_distance(goal);
    if distance <= f32::EPSILON {
        return false;
    }
    let share = PROBE_M.min(distance) / distance;
    let probe = Position {
        x: (goal.x - here.x).mul_add(share, here.x),
        y: (goal.y - here.y).mul_add(share, here.y),
        z: here.z,
    };
    floor_line(ground, here, probe, None).is_none()
}

/// `at` as a record's point.
pub(crate) fn camera_at(at: Position) -> Option<InputPosition> {
    InputPosition::from_metres(at.x, at.y, at.z)
}

/// The ground of one level, shared between the bots and their way searches.
pub type SharedGround = Arc<dyn Ground + Send + Sync>;
/// The ground of one level and its sea height, m.
pub type WalkGround = (SharedGround, f32);

/// The grounds of the levels the bots of a run come into: each level's player ground (terrain,
/// level collision, water, roads: `nw_sim_core::player_level_ground`, the server's own), loaded
/// once when a bot first comes into the level and shared. A level that a bot comes into while it
/// plays loads on its own thread ([`Self::of`]): the load takes seconds, and the bot's loop must
/// read and ack the server's frames meanwhile, as the client's network does at its loading screen
/// (VM 2026-11-30 07:19:40: the gateway dropped a bot that came into the `QuestGawain` instance,
/// "reliable frame sent 10 times without an ack", its own frames to the bot unacked).
pub struct LevelGrounds {
    layout: Option<nw_content::layout::ContentLayout>,
    loaded: Arc<std::sync::Mutex<std::collections::HashMap<String, GroundLoad>>>,
}

/// A level's ground: loading, or loaded (`None`: it does not load).
#[derive(Clone)]
enum GroundLoad {
    Loading,
    Loaded(Option<WalkGround>),
}

impl LevelGrounds {
    /// The grounds of the levels of `layout`.
    pub fn new(layout: nw_content::layout::ContentLayout) -> Self {
        Self {
            layout: Some(layout),
            loaded: Arc::default(),
        }
    }

    /// Only `ground` of level `level` (a test, a run on one level).
    pub fn of_one(level: &str, ground: WalkGround) -> Self {
        Self {
            layout: None,
            loaded: Arc::new(std::sync::Mutex::new(std::collections::HashMap::from([(
                level.to_owned(),
                GroundLoad::Loaded(Some(ground)),
            )]))),
        }
    }

    /// The ground of `level`, loaded here and now (a bot's first level, before it connects),
    /// else [`NoGround`].
    pub fn or_none(&self, level: &str) -> WalkGround {
        let ground = match self.state(level) {
            Some(GroundLoad::Loaded(ground)) => ground,
            _ => {
                let ground = load_ground(self.layout.as_ref(), level);
                self.set(level, GroundLoad::Loaded(ground.clone()));
                ground
            }
        };
        ground.unwrap_or_else(|| {
            let none: SharedGround = Arc::new(NoGround);
            (none, 0.0)
        })
    }

    /// The ground of `level` once it is loaded; `None` while it loads on its own thread (the
    /// first ask starts the load) or when it does not load (the bot then keeps the last one).
    pub fn of(&self, level: &str) -> Option<WalkGround> {
        match self.state(level) {
            Some(GroundLoad::Loaded(ground)) => return ground,
            Some(GroundLoad::Loading) => return None,
            None => {}
        }
        self.set(level, GroundLoad::Loading);
        let (layout, loaded, level) = (
            self.layout.clone(),
            Arc::clone(&self.loaded),
            level.to_owned(),
        );
        std::thread::spawn(move || {
            let ground = load_ground(layout.as_ref(), &level);
            loaded
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(level, GroundLoad::Loaded(ground));
        });
        None
    }

    fn state(&self, level: &str) -> Option<GroundLoad> {
        self.loaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(level)
            .cloned()
    }

    fn set(&self, level: &str, load: GroundLoad) {
        self.loaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(level.to_owned(), load);
    }
}

/// The player ground of `level` of `layout`; `None` without a layout or when it does not load.
fn load_ground(
    layout: Option<&nw_content::layout::ContentLayout>,
    level: &str,
) -> Option<WalkGround> {
    layout.and_then(|layout| {
        nw_sim_core::player_level_ground(layout, level)
            .map(|(ground, sea_level_m)| {
                let ground: SharedGround = Arc::new(ground);
                (ground, sea_level_m)
            })
            .ok()
    })
}

/// The one frame maker of the bots ([module text](self)): what the bot's mode wants of its next
/// frames, and its body. It sends a record every [`FRAME`] once it knows where it stands.
pub struct Mover {
    device: InputDevice,
    ground: SharedGround,
    sea_level_m: f32,
    walker: Option<RecordWalker>,
    goal: Option<Goal>,
    look: Option<[f32; 2]>,
    /// Undying (T390): its walks keep [`Self::look`] ([`FrameActs::strafe`]).
    strafe: bool,
    /// The keys of the next frames, one entry per frame.
    keys: VecDeque<Vec<FrameKey>>,
    /// The keys every frame holds ([`Self::hold`]).
    held: Vec<FrameKey>,
    /// The interaction it sends, until when, and the frames it still sends it in.
    interaction: Option<(Bit8, InteractionEnd, u32)>,
    last_frame: Option<Duration>,
    /// Undying (T389): its walker asks the way search ([`RecordWalker::without_way_search`]).
    way_search: bool,
}

impl std::fmt::Debug for Mover {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Mover")
            .field("device", &self.device)
            .field("walker", &self.walker)
            .field("goal", &self.goal)
            .finish_non_exhaustive()
    }
}

impl Mover {
    /// A mover with `device` over `ground` (and its sea height).
    pub fn new(device: InputDevice, (ground, sea_level_m): WalkGround) -> Self {
        Self {
            device,
            ground,
            sea_level_m,
            walker: None,
            goal: None,
            look: None,
            strafe: false,
            keys: VecDeque::new(),
            held: Vec::new(),
            interaction: None,
            last_frame: None,
            way_search: true,
        }
    }

    /// Undying (T389): a mover whose walker walks without the way search
    /// ([`RecordWalker::without_way_search`]) when `way_search` is off.
    #[must_use]
    pub fn with_way_search(mut self, way_search: bool) -> Self {
        self.way_search = way_search;
        self
    }

    /// Undying (T389): a new walker of this mover standing at `at`.
    fn new_walker(&self, at: Position) -> RecordWalker {
        let walker = RecordWalker::new(at, self.device);
        if self.way_search {
            walker
        } else {
            walker.without_way_search()
        }
    }

    /// It walks over `ground` from now on: the bot came into another level.
    pub fn set_ground(&mut self, (ground, sea_level_m): WalkGround) {
        self.ground = ground;
        self.sea_level_m = sea_level_m;
    }

    /// The ground it walks over.
    pub fn ground(&self) -> &(dyn Ground + Send + Sync) {
        &*self.ground
    }

    /// The sea height of its ground, m.
    pub const fn sea_level_m(&self) -> f32 {
        self.sea_level_m
    }

    /// The place it walks to; `None` while it stands.
    pub fn goal(&self) -> Option<Position> {
        self.goal.map(|goal| goal.at)
    }

    /// Undying (T390): the counter of its next input record; 0 before the server placed it.
    pub fn counter(&self) -> u16 {
        self.walker.as_ref().map_or(0, |walker| walker.counter)
    }

    /// Where its body stands; `None` before the server told it.
    pub fn place(&self) -> Option<Position> {
        self.walker.as_ref().map(RecordWalker::position)
    }

    /// Its body's track, oldest first.
    pub fn track(&self) -> &[Position] {
        self.walker.as_ref().map_or(&[], RecordWalker::track)
    }

    /// The server's own place of the bot: the first one places its body, a later one far from
    /// its body moves it there ([`RecordWalker::follow_server`]).
    pub fn server_place(&mut self, at: Position) {
        match &mut self.walker {
            Some(walker) => walker.follow_server(at),
            None => self.walker = Some(self.new_walker(at)),
        }
    }

    /// The server moved its body to `at` (a teleport, a door, an unstuck, a respawn).
    pub fn moved_to(&mut self, at: Position) {
        match &mut self.walker {
            Some(walker) => walker.stand_at(at),
            None => self.walker = Some(self.new_walker(at)),
        }
    }

    /// It walks to `at`, stopping `stop_m` short of it.
    pub fn go_to(&mut self, at: Position, stop_m: f32) {
        self.goal = Some(Goal { at, stop_m });
    }

    /// It stops walking.
    pub fn halt(&mut self) {
        self.goal = None;
    }

    /// Whether it stands within its goal's stop (or has no goal).
    pub fn arrived(&self) -> bool {
        match (self.goal, self.place()) {
            (Some(goal), Some(here)) => {
                here.horizontal_distance(goal.at) <= goal.stop_m + ARRIVED_M
            }
            (None, _) => true,
            (Some(_), None) => false,
        }
    }

    /// Whether its walk is stuck ([`RecordWalker::stuck`]).
    pub fn stuck(&self) -> bool {
        self.goal.is_some() && self.walker.as_ref().is_some_and(RecordWalker::stuck)
    }

    /// While it does not walk it looks along `view` (yaw, pitch).
    pub const fn look(&mut self, view: [f32; 2]) {
        self.look = Some(view);
    }

    /// Undying (T390): it looks along `view` while it walks too, and steps around it
    /// ([`FrameActs::strafe`]), until [`Self::end_strafe`].
    pub const fn strafe_look(&mut self, view: [f32; 2]) {
        self.look = Some(view);
        self.strafe = true;
    }

    /// Undying (T390): its walks look ahead again.
    pub const fn end_strafe(&mut self) {
        self.strafe = false;
    }

    /// Its next frames press `frames` keys, one entry per frame, after those queued.
    pub fn press(&mut self, frames: &[&[FrameKey]]) {
        self.keys.extend(frames.iter().map(|keys| keys.to_vec()));
    }

    /// Every frame from now on holds `keys` (a held block), with the keys pressed for it.
    pub fn hold(&mut self, keys: &[FrameKey]) {
        keys.clone_into(&mut self.held);
    }

    /// Whether keys wait for their frames.
    pub fn pressing(&self) -> bool {
        !self.keys.is_empty()
    }

    /// Its next frames send `interaction` until `end` ([`Self::answered`]).
    pub fn interact(&mut self, interaction: Bit8, end: InteractionEnd) {
        let frames = match end {
            InteractionEnd::Answer => INTERACTION_FRAMES,
            InteractionEnd::End => GATHER_FRAMES,
        };
        self.interaction = Some((interaction, end, frames));
    }

    /// The server sent `answer` about its interaction: an interaction sent until the answer
    /// goes no more, one sent until its end goes no more once it ended or was refused.
    pub fn answered(&mut self, answer: &crate::view::InteractionAnswer) {
        use crate::view::InteractionAnswer;
        let stops = match (self.interaction.as_ref().map(|(_, end, _)| *end), answer) {
            (Some(InteractionEnd::Answer), _)
            | (Some(InteractionEnd::End), InteractionAnswer::Ended) => true,
            (Some(InteractionEnd::End), InteractionAnswer::Validated { status, .. }) => {
                *status != INTERACTION_TAKEN
            }
            (None, _) => false,
        };
        if stops {
            self.interaction = None;
        }
    }

    /// The frame due at `since`: `None` before its time, before the server placed the body, or
    /// when the camera falls outside what a record holds.
    pub fn frame(&mut self, since: Duration) -> Option<ClientInputMsg> {
        if self
            .last_frame
            .is_some_and(|last| since.saturating_sub(last) < FRAME)
        {
            return None;
        }
        let walker = self.walker.as_mut()?;
        self.last_frame = Some(since);
        let mut keys = self.keys.pop_front().unwrap_or_default();
        keys.extend(&self.held);
        let interaction = self.interaction.as_ref().map(|(body, _, _)| body.clone());
        if let Some((_, _, left)) = &mut self.interaction {
            *left = left.saturating_sub(1);
            if *left == 0 {
                self.interaction = None;
            }
        }
        let acts = FrameActs {
            keys: &keys,
            look: self.look,
            strafe: self.strafe,
            interaction: interaction.as_ref(),
        };
        walker.step(
            self.goal,
            acts,
            FRAME.as_secs_f32(),
            &self.ground,
            self.sea_level_m,
        )
    }
}

#[cfg(test)]
mod tests {
    use nw_sim_core::test_support::FlatGround;

    use super::*;

    const GROUND_M: f32 = 50.0;
    const SEA_M: f32 = 0.0;
    const FRAME_S: f32 = 0.033;
    /// Frames of a walk: about 3 s.
    const FRAMES: usize = 90;
    const GOAL: [f32; 2] = [100.0, 40.0];
    /// The body under a record's camera is within this of the bot's body, m (one record point's
    /// height step and the float error).
    const CAMERA_CLOSE_M: f32 = 0.05;

    fn start() -> Position {
        Position {
            x: 100.0,
            y: 10.0,
            z: GROUND_M,
        }
    }

    fn walk(device: InputDevice) -> (RecordWalker, Vec<ClientInputMsg>) {
        let mut walker = RecordWalker::new(start(), device);
        let inputs = (0..FRAMES)
            .map(|_| {
                walker
                    .frame(GOAL, FRAME_S, &FlatGround(GROUND_M), SEA_M)
                    .expect("input")
            })
            .collect();
        (walker, inputs)
    }

    /// Undying (T390): a strafing walk keeps the camera on its look (west) and steps east, with
    /// the keys and with a pad. Before, a walk always looked ahead and 0.3
    /// down: the moving hunt bots shot their bows and muskets into the ground (runs 1203-131457
    /// and 131227, moving: 115 of 162 arrows and 29 of 35 musket shots at pitch 0.30, 122 of
    /// them stopped by the level).
    #[test]
    fn a_strafing_walk_keeps_its_look_and_steps_sideways() {
        const LOOK_YAW: f32 = std::f32::consts::FRAC_PI_2;
        const LOOK: [f32; 2] = [LOOK_YAW, 0.0];
        let goal = Position {
            x: start().x + 20.0,
            ..start()
        };
        let ground: SharedGround = Arc::new(FlatGround(GROUND_M));
        for device in [InputDevice::Keys, InputDevice::Pad] {
            let mut walker = RecordWalker::new(start(), device);
            let mut last = None;
            for _ in 0..FRAMES {
                let acts = FrameActs {
                    look: Some(LOOK),
                    strafe: true,
                    ..FrameActs::default()
                };
                let goal = Some(Goal {
                    at: goal,
                    stop_m: 0.0,
                });
                last = walker.step(goal, acts, FRAME_S, &ground, SEA_M).or(last);
            }
            let moved = walker.position().x - start().x;
            assert!(moved > 1.0, "{device:?}: east {moved}");
            assert!((walker.position().y - start().y).abs() < 0.5, "{device:?}");
            let (_, view, _) = last.expect("input").newest_view().expect("view");
            let [yaw, pitch] = view.expect("yaw and pitch");
            assert!((yaw - LOOK_YAW).abs() < 0.01 && pitch.abs() < 0.01, "{device:?}: {yaw} {pitch}");
        }
    }

    #[test]
    fn a_walking_bot_numbers_its_records_and_moves_toward_its_goal_with_keys_and_with_a_pad() {
        for device in [InputDevice::Keys, InputDevice::Pad] {
            let (walker, inputs) = walk(device);
            let moved = walker.position().y - start().y;
            assert!(moved > 1.0, "{device:?}: moved {moved}");
            assert!((walker.position().x - start().x).abs() < CAMERA_CLOSE_M);
            assert_eq!(walker.track().len(), FRAMES + 1);
            for (frame, input) in inputs.iter().enumerate() {
                let counter = FIRST_COUNTER + u16::try_from(frame).expect("frames");
                let newest = &input.records[0];
                assert_eq!(newest.u16_after_mask, counter, "{device:?}");
                assert_eq!(newest.bit_5, Some(FRAME_S));
                if let Some(older) = input.records.get(1) {
                    assert_eq!(older.u16_after_mask, counter - 1, "the last record again");
                }
                let moves = match device {
                    InputDevice::Keys => newest.move_keys().forward,
                    InputDevice::Pad => newest.left_stick().is_some(),
                };
                assert!(moves, "{device:?} frame {frame}");
            }
        }
    }

    #[test]
    fn each_records_camera_puts_the_bots_own_body_back_on_its_boom() {
        let mut walker = RecordWalker::new(start(), InputDevice::Keys);
        for _ in 0..FRAMES {
            let input = walker
                .frame(GOAL, FRAME_S, &FlatGround(GROUND_M), SEA_M)
                .expect("input");
            let record = &input.records[0];
            let camera = record.bit_7.expect("camera");
            let [yaw, pitch] = record.bit_6.expect("view");
            let seen = CameraView::new(
                Position {
                    x: camera.x,
                    y: camera.y,
                    z: camera.z(),
                },
                yaw,
                pitch,
            )
            .body(CAMERA_BOOM_M, walker.body.velocity());
            let body = walker.position();
            let off = (seen.x - body.x).hypot(seen.y - body.y);
            assert!(off < CAMERA_CLOSE_M, "camera body {seen:?}, own {body:?}");
            assert!(
                (seen.z - body.z).abs() < CAMERA_CLOSE_M,
                "{seen:?} {body:?}"
            );
        }
    }

    #[test]
    fn a_bot_at_its_goal_holds_no_key() {
        for device in [InputDevice::Keys, InputDevice::Pad] {
            let mut walker = RecordWalker::new(start(), device);
            let goal = [start().x, start().y];
            let input = walker
                .frame(goal, FRAME_S, &FlatGround(GROUND_M), SEA_M)
                .expect("input");
            let record = &input.records[0];
            assert_eq!(record.move_keys(), MoveKeys::default(), "{device:?}");
            assert_eq!(record.left_stick(), None, "{device:?}");
        }
    }

    #[test]
    fn a_far_server_place_moves_the_body_and_a_near_one_does_not() {
        let mut walker = RecordWalker::new(start(), InputDevice::Keys);
        let near = Position {
            y: start().y + SERVER_MOVED_M / 2.0,
            ..start()
        };
        walker.follow_server(near);
        assert_eq!(walker.position(), start());
        let far = Position {
            y: start().y + SERVER_MOVED_M * 2.0,
            ..start()
        };
        walker.follow_server(far);
        assert_eq!(walker.position(), far);
        assert_eq!(walker.track().last(), Some(&far));
    }

    /// Flat ground at [`GROUND_M`] with a solid box ([`WALL`]: a wall
    /// across the straight way north).
    struct Walled;

    /// The wall's bounds: west, east, south, north.
    const WALL: [f32; 4] = [95.0, 105.0, 19.0, 21.0];

    fn in_wall(x: f32, y: f32) -> bool {
        (WALL[0]..=WALL[1]).contains(&x) && (WALL[2]..=WALL[3]).contains(&y)
    }

    /// Whether the line from `from` to `to` passes through the wall (sampled every 0.1 m).
    fn crosses_wall(from: Position, to: Position) -> bool {
        let steps = (from.horizontal_distance(to) / 0.1).ceil().max(1.0) as u32;
        (0..=steps).any(|step| {
            let share = step as f32 / steps as f32;
            in_wall(
                (to.x - from.x).mul_add(share, from.x),
                (to.y - from.y).mul_add(share, from.y),
            )
        })
    }

    impl Ground for Walled {
        fn height_at(&self, _x: f32, _y: f32) -> Option<f32> {
            Some(GROUND_M)
        }

        fn blocked(&self, from: Position, to: Position) -> bool {
            crosses_wall(from, to)
        }

        fn wall(&self, from: Position, to: Position) -> Option<[f32; 2]> {
            (!in_wall(from.x, from.y) && crosses_wall(from, to)).then_some([0.0, -1.0])
        }

        fn no_stand(&self, feet: Position) -> bool {
            in_wall(feet.x, feet.y)
        }
    }

    /// Flat ground at [`GROUND_M`], and north of `y` 20 a floor [`STEP_M`] higher: a rise a body
    /// does not step onto and a jump clears.
    struct Stepped;

    const STEP_M: f32 = 0.8;
    const STEP_Y: f32 = 20.0;

    impl Ground for Stepped {
        fn height_at(&self, _x: f32, y: f32) -> Option<f32> {
            Some(if y >= STEP_Y {
                GROUND_M + STEP_M
            } else {
                GROUND_M
            })
        }
    }

    /// One frame of `walker` toward `goal` over `ground` (the sea at `sea_level_m`), and the time
    /// the frame took; while its way search runs, a frame's time passes after it, as on a live
    /// bot.
    fn step_to(
        walker: &mut RecordWalker,
        goal: Position,
        ground: &SharedGround,
        sea_level_m: f32,
    ) -> (Option<ClientInputMsg>, Duration) {
        let started = Instant::now();
        let input = walker.step(
            Some(Goal {
                at: goal,
                stop_m: 0.0,
            }),
            FrameActs::default(),
            FRAME_S,
            ground,
            sea_level_m,
        );
        let took = started.elapsed();
        if walker.waits_for_search() {
            std::thread::sleep(FRAME);
        }
        (input, took)
    }

    fn walk_to(
        walker: &mut RecordWalker,
        goal: Position,
        ground: impl Ground + Send + Sync + 'static,
        frames: usize,
    ) -> Vec<ClientInputMsg> {
        let ground: SharedGround = Arc::new(ground);
        (0..frames)
            .filter_map(|_| step_to(walker, goal, &ground, SEA_M).0)
            .collect()
    }

    /// A wall across the straight way: the walker asks the server's way search for a way and
    /// walks around the wall to its goal, never through it.
    #[test]
    fn a_walker_goes_around_a_wall_by_the_servers_way_search() {
        const FRAMES: usize = 900;
        let goal = Position {
            x: 100.0,
            y: 30.0,
            z: GROUND_M,
        };
        let mut walker = RecordWalker::new(start(), InputDevice::Keys);
        walk_to(&mut walker, goal, Walled, FRAMES);
        assert!(
            walker.position().horizontal_distance(goal) <= 1.0,
            "at its goal: {:?}",
            walker.position()
        );
        assert!(
            walker
                .track()
                .iter()
                .all(|place| !in_wall(place.x, place.y)),
            "never inside the wall"
        );
        assert!(!walker.stuck());
    }

    /// A rise of 0.8 m: more than the automatic step-up (0.65 m) and less than a jump. The
    /// walker presses the jump key there, and the body gets onto it.
    #[test]
    fn a_walker_jumps_onto_a_rise_it_cannot_step_onto() {
        // Frames that wait for a way search on its thread count too: under the load of the
        // real-data tests one search waited long enough that 300 frames ended short of the rise.
        const FRAMES: usize = 900;
        let goal = Position {
            x: 100.0,
            y: 25.0,
            z: GROUND_M + STEP_M,
        };
        let mut walker = RecordWalker::new(start(), InputDevice::Keys);
        let inputs = walk_to(&mut walker, goal, Stepped, FRAMES);
        assert!(
            inputs.iter().any(|input| input.records[0].move_keys().jump),
            "a jump"
        );
        assert!(
            walker.position().y > STEP_Y && (walker.position().z - (GROUND_M + STEP_M)).abs() < 0.1,
            "on the rise: {:?}",
            walker.position()
        );
    }

    /// A goal inside the wall: no way gets there, and the walker is stuck after its frames
    /// without progress.
    #[test]
    fn a_walker_that_gets_no_nearer_is_stuck() {
        let goal = Position {
            x: 100.0,
            y: 20.0,
            z: GROUND_M,
        };
        let mut walker = RecordWalker::new(start(), InputDevice::Keys);
        walk_to(&mut walker, goal, Walled, 2 * STUCK_FRAMES as usize);
        assert!(walker.stuck(), "{:?}", walker.position());
    }

    /// The wall of [`Walled`] that only the body meets: the floor lines of the way search do not
    /// see it, as the player capsule meets solids the mobs' lines miss (runs8 2026-11-29).
    struct HiddenWall;

    impl Ground for HiddenWall {
        fn height_at(&self, _x: f32, _y: f32) -> Option<f32> {
            Some(GROUND_M)
        }

        fn wall(&self, from: Position, to: Position) -> Option<[f32; 2]> {
            Walled.wall(from, to)
        }
    }

    /// The way search sends the walker straight into a wall it does not see: the walker's
    /// detours by copies of its body take it around the wall to its goal.
    #[test]
    fn a_walker_takes_a_detour_around_a_wall_the_way_search_does_not_see() {
        const FRAMES: usize = 1_800;
        let goal = Position {
            x: 100.0,
            y: 30.0,
            z: GROUND_M,
        };
        let mut walker = RecordWalker::new(start(), InputDevice::Keys);
        walk_to(&mut walker, goal, HiddenWall, FRAMES);
        assert!(
            walker.position().horizontal_distance(goal) <= 1.0,
            "at its goal: {:?}",
            walker.position()
        );
        assert!(!walker.stuck());
    }

    /// The ground of [`Walled`] on which a way search off the test's thread waits at each place
    /// it asks about until the gate opens: a search that runs as long as the test wants.
    struct GatedWall {
        walker_thread: std::thread::ThreadId,
        gate: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Ground for GatedWall {
        fn height_at(&self, x: f32, y: f32) -> Option<f32> {
            Walled.height_at(x, y)
        }

        fn blocked(&self, from: Position, to: Position) -> bool {
            Walled.blocked(from, to)
        }

        fn wall(&self, from: Position, to: Position) -> Option<[f32; 2]> {
            Walled.wall(from, to)
        }

        fn no_stand(&self, feet: Position) -> bool {
            while std::thread::current().id() != self.walker_thread
                && !self.gate.load(std::sync::atomic::Ordering::Acquire)
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            Walled.no_stand(feet)
        }
    }

    /// The way search runs on its own thread: the walker's frames go on and it stands while the
    /// search runs, and it walks the way once the answer comes.
    #[test]
    fn a_walker_stands_while_its_way_search_runs_and_then_walks_the_way() {
        const FRAMES: usize = 300;
        const WAITING_FRAMES: usize = 30;
        let gate = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ground: SharedGround = Arc::new(GatedWall {
            walker_thread: std::thread::current().id(),
            gate: Arc::clone(&gate),
        });
        let goal = Position {
            x: 100.0,
            y: 30.0,
            z: GROUND_M,
        };
        let mut walker = RecordWalker::new(start(), InputDevice::Keys);
        let walks = |input: ClientInputMsg| input.records[0].move_keys().forward;
        let mut frames = 0;
        while !walker.waits_for_search() {
            assert!(frames < FRAMES, "it asks for a way before the wall");
            step_to(&mut walker, goal, &ground, SEA_M);
            frames += 1;
        }
        for _ in 0..WAITING_FRAMES {
            let (input, _) = step_to(&mut walker, goal, &ground, SEA_M);
            assert!(!walks(input.expect("input")), "it stands while it waits");
            assert!(walker.waits_for_search());
        }
        gate.store(true, std::sync::atomic::Ordering::Release);
        let mut walked = false;
        for _ in 0..FRAMES {
            let (input, _) = step_to(&mut walker, goal, &ground, SEA_M);
            walked = walks(input.expect("input"));
            if walked {
                break;
            }
        }
        assert!(walked && walker.on_way(), "it walks its way");
    }

    /// Undying (T389): a walker without the way search never asks for a way: it walks straight
    /// at the wall and takes detours on its stalls, and it never stands waiting.
    #[test]
    fn a_walker_without_way_search_never_asks_and_walks_by_detours() {
        const FRAMES: usize = 1_800;
        let goal = Position {
            x: 100.0,
            y: 30.0,
            z: GROUND_M,
        };
        let mut walker = RecordWalker::new(start(), InputDevice::Keys).without_way_search();
        let ground: SharedGround = Arc::new(Walled);
        let mut detoured = false;
        for _ in 0..FRAMES {
            let (input, _) = step_to(&mut walker, goal, &ground, SEA_M);
            assert!(input.is_some());
            assert!(!walker.waits_for_search(), "it never waits for a search");
            detoured |= walker.detour.is_some();
        }
        assert!(walker.search.is_none(), "no way search was made");
        assert!(detoured, "its stalls take detours");
        assert!(
            walker.track().iter().all(|place| !in_wall(place.x, place.y)),
            "never inside the wall"
        );
        let mover = Mover::new(InputDevice::Keys, (Arc::new(Walled) as SharedGround, SEA_M)).with_way_search(false);
        assert!(!mover.new_walker(start()).way_search);
        let mover = Mover::new(InputDevice::Keys, (Arc::new(Walled) as SharedGround, SEA_M));
        assert!(mover.new_walker(start()).way_search, "on by default");
    }

    /// Undying (T389): a walker that stops waiting for its way search (here: the server moved
    /// it) gives the ask up: the search stops and sends no answer.
    #[test]
    fn a_walker_gives_up_the_search_it_no_longer_waits_for() {
        const FRAMES: usize = 300;
        let gate = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ground: SharedGround = Arc::new(GatedWall {
            walker_thread: std::thread::current().id(),
            gate: Arc::clone(&gate),
        });
        let goal = Position {
            x: 100.0,
            y: 30.0,
            z: GROUND_M,
        };
        let mut walker = RecordWalker::new(start(), InputDevice::Keys);
        let mut frames = 0;
        while !walker.waits_for_search() {
            assert!(frames < FRAMES, "it asks for a way before the wall");
            step_to(&mut walker, goal, &ground, SEA_M);
            frames += 1;
        }
        walker.stand_at(start());
        assert!(!walker.waits_for_search());
        gate.store(true, std::sync::atomic::Ordering::Release);
        std::thread::sleep(Duration::from_millis(500));
        let search = walker.search.as_ref().expect("its search");
        assert!(search.pool.answers().is_empty(), "the given-up ask has no answer");
    }

    /// The half side of the [`GatedCage`] around [`start`], m, and the thickness of its wall.
    const CAGE_M: f32 = 1.0;
    const CAGE_WALL_M: f32 = 0.2;

    /// Whether `x`, `y` is in the wall of the cage around [`start`].
    fn in_cage(x: f32, y: f32) -> bool {
        let from = start();
        let side = (x - from.x).abs().max((y - from.y).abs());
        (CAGE_M..=CAGE_M + CAGE_WALL_M).contains(&side)
    }

    /// Whether the line from `from` to `to` passes through the cage's wall (every 0.05 m).
    fn crosses_cage(from: Position, to: Position) -> bool {
        let steps = (from.horizontal_distance(to) / 0.05).ceil().max(1.0) as u32;
        (0..=steps).any(|step| {
            let share = step as f32 / steps as f32;
            in_cage(
                (to.x - from.x).mul_add(share, from.x),
                (to.y - from.y).mul_add(share, from.y),
            )
        })
    }

    /// Flat land at [`GROUND_M`] with a cage around [`start`] that no walk leaves, on which a
    /// road route search (its thread) waits until the gate opens: a route search that runs as
    /// long as the test wants.
    struct GatedCage {
        gate: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Ground for GatedCage {
        fn height_at(&self, _x: f32, _y: f32) -> Option<f32> {
            Some(GROUND_M)
        }

        fn blocked(&self, from: Position, to: Position) -> bool {
            crosses_cage(from, to)
        }

        fn wall(&self, from: Position, to: Position) -> Option<[f32; 2]> {
            crosses_cage(from, to).then(|| {
                let (dx, dy) = (to.x - from.x, to.y - from.y);
                let across = dx.hypot(dy).max(f32::EPSILON);
                [-dx / across, -dy / across]
            })
        }

        fn no_stand(&self, feet: Position) -> bool {
            in_cage(feet.x, feet.y)
        }

        fn road_share(&self, _x: f32, _y: f32) -> f32 {
            while std::thread::current().name() == Some(ROUTE_THREAD_NAME)
                && !self.gate.load(std::sync::atomic::Ordering::Acquire)
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            0.0
        }
    }

    /// The road route search runs on its own thread: the walker's frames go on and it stands
    /// while the route is searched (a route over land that does not join the ends takes some
    /// 245 ms on the PC, real level data 2026-11-30), and it walks the route once it comes.
    #[test]
    fn a_walker_stands_while_its_road_route_search_runs_and_then_walks_the_route() {
        // The way searches, detours and stalls before the route: some 450 frames.
        const FRAMES: usize = 900;
        const WAITING_FRAMES: usize = 30;
        let gate = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ground: SharedGround = Arc::new(GatedCage {
            gate: Arc::clone(&gate),
        });
        let goal = Position {
            x: start().x,
            y: start().y + crate::road_route::ROAD_TRIP_M * 2.0,
            z: GROUND_M,
        };
        let mut walker = RecordWalker::new(start(), InputDevice::Keys);
        let walks = |input: ClientInputMsg| input.records[0].move_keys().forward;
        let mut frames = 0;
        while !walker.waits_for_route() {
            assert!(
                frames < FRAMES,
                "a stalled long trip searches its road route"
            );
            step_to(&mut walker, goal, &ground, SEA_M);
            frames += 1;
        }
        for _ in 0..WAITING_FRAMES {
            let (input, took) = step_to(&mut walker, goal, &ground, SEA_M);
            assert!(!walks(input.expect("input")), "it stands while it waits");
            assert!(
                took < FRAME,
                "the frame does not wait for the route: {took:?}"
            );
            assert!(walker.waits_for_route());
        }
        gate.store(true, std::sync::atomic::Ordering::Release);
        let mut walked = false;
        for _ in 0..FRAMES {
            let (input, _) = step_to(&mut walker, goal, &ground, SEA_M);
            walked = walks(input.expect("input"));
            if walked {
                break;
            }
        }
        let route = walker.route.as_ref().expect("the trip's route");
        assert!(walked && !route.points.is_empty(), "it walks its route");
    }

    fn mover() -> Mover {
        let ground: SharedGround = Arc::new(FlatGround(GROUND_M));
        let mut mover = Mover::new(InputDevice::Keys, (ground, SEA_M));
        mover.server_place(start());
        mover
    }

    /// The frames of `mover` from `from` for `count` frame times.
    fn frames(mover: &mut Mover, from: Duration, count: u32) -> Vec<ClientInputMsg> {
        (0..count)
            .filter_map(|frame| mover.frame(from + FRAME * frame))
            .collect()
    }

    /// One record a frame time, none before the server placed the body, with a rising counter.
    #[test]
    fn a_mover_sends_one_record_each_frame_once_the_server_placed_it() {
        let ground: SharedGround = Arc::new(FlatGround(GROUND_M));
        let mut unplaced = Mover::new(InputDevice::Keys, (ground, SEA_M));
        assert!(unplaced.frame(Duration::ZERO).is_none(), "no body yet");
        let mut mover = mover();
        assert!(mover.frame(Duration::ZERO).is_some());
        assert!(
            mover.frame(FRAME / 2).is_none(),
            "not before the frame time"
        );
        let sent = frames(&mut mover, FRAME, 10);
        assert_eq!(sent.len(), 10);
        let counters: Vec<u16> = sent
            .iter()
            .map(|input| input.records[0].u16_after_mask)
            .collect();
        assert!(
            counters.windows(2).all(|pair| pair[1] == pair[0] + 1),
            "{counters:?}"
        );
    }

    /// An attack is its press in one record and its release in the next; a held block is in
    /// every record.
    #[test]
    fn a_mover_presses_its_keys_one_frame_each_and_holds_a_held_key() {
        let mut mover = mover();
        mover.press(&[&[FrameKey::AttackPress], &[FrameKey::AttackRelease]]);
        mover.hold(&[FrameKey::Block]);
        let sent = frames(&mut mover, Duration::ZERO, 3);
        let newest: Vec<&InputRecord> = sent.iter().map(|input| &input.records[0]).collect();
        assert!(newest[0].attack_pressed() && !newest[0].attack_released());
        assert!(newest[1].attack_released() && !newest[1].attack_pressed());
        assert!(!newest[2].attack_pressed() && !newest[2].attack_released());
        assert!(
            newest.iter().all(|record| record.blocking()),
            "the block is held"
        );
        assert!(!mover.pressing());
    }

    /// A level that a bot comes into loads on its own thread: the first ask does not wait for
    /// it, and a level that does not load gives no ground.
    #[test]
    fn a_level_ground_loads_without_holding_the_bot() {
        const WAIT: Duration = Duration::from_millis(10);
        const TRIES: u32 = 500;
        let empty = std::env::temp_dir().join("nw-testclient-no-content");
        let grounds = LevelGrounds::new(nw_content::layout::ContentLayout::new(empty, "0"));
        assert!(grounds.of("no_level").is_none(), "it loads meanwhile");
        let loaded = (0..TRIES).any(|_| {
            std::thread::sleep(WAIT);
            matches!(grounds.state("no_level"), Some(GroundLoad::Loaded(None)))
        });
        assert!(loaded, "the load ended");
        assert!(grounds.of("no_level").is_none(), "no ground");
    }

    /// An interaction goes in every frame until its answer, or until the gather ends.
    #[test]
    fn a_mover_sends_its_interaction_until_the_answer_or_the_end() {
        use crate::view::InteractionAnswer;
        use nw_messages::InteractionRequest;
        let request = InteractionRequest {
            target: [0; nw_messages::wire::RAW_ID_LEN],
            target_entity: 1,
            interaction: 7,
            kind: 1,
            gatherable: None,
        };
        let body = Bit8::of_interaction(request, b"").expect("interaction");
        let carries = |input: &ClientInputMsg| input.records[0].bit_8.is_some();
        let taken = InteractionAnswer::Validated {
            interaction: 7,
            status: INTERACTION_TAKEN,
        };
        let mut mover = mover();
        mover.interact(body.clone(), InteractionEnd::Answer);
        assert!(frames(&mut mover, Duration::ZERO, 3).iter().all(carries));
        mover.answered(&taken);
        assert!(
            !frames(&mut mover, FRAME * 3, 2).iter().any(carries),
            "answered"
        );
        mover.interact(body, InteractionEnd::End);
        mover.answered(&taken);
        assert!(
            frames(&mut mover, FRAME * 5, 2).iter().all(carries),
            "the gather runs"
        );
        mover.answered(&InteractionAnswer::Ended);
        assert!(
            !frames(&mut mover, FRAME * 7, 2).iter().any(carries),
            "it ended"
        );
    }

    /// The open world's level folder.
    #[cfg(feature = "local-data")]
    const OPEN_WORLD: &str = "newworld_vitaeeterna";

    /// The player ground of level `level` (real data).
    #[cfg(feature = "local-data")]
    fn level_ground(level: &str) -> WalkGround {
        let (ground, sea_level_m) =
            nw_sim_core::player_level_ground(&nw_content::layout::repo_layout(), level)
                .expect("the level's ground");
        (Arc::new(ground), sea_level_m)
    }

    /// The open world's player ground (real data).
    #[cfg(feature = "local-data")]
    fn open_world() -> WalkGround {
        level_ground(OPEN_WORLD)
    }

    /// The longest a frame of a walk over the real ground may take (our engineering limit: a
    /// tenth of the gateway's 2 s without an ack, run 12 2026-11-30).
    #[cfg(feature = "local-data")]
    const FRAME_WORK_LIMIT: Duration = Duration::from_millis(200);

    /// Walks each of `walks` (start, goal) for at most `frames` frames over the open world, until
    /// the walker is within `near_m` of its goal or stuck, and checks that it got there and that
    /// no frame took longer than [`FRAME_WORK_LIMIT`].
    #[cfg(feature = "local-data")]
    fn walk_open_world(walks: &[([f32; 3], [f32; 3])], frames: usize, near_m: f32) {
        let (ground, sea_level_m) = open_world();
        for &([x, y, z], [gx, gy, gz]) in walks {
            let goal = Position {
                x: gx,
                y: gy,
                z: gz,
            };
            let mut walker = RecordWalker::new(Position { x, y, z }, InputDevice::Keys);
            let mut longest = Duration::ZERO;
            for _ in 0..frames {
                if walker.position().horizontal_distance(goal) <= near_m || walker.stuck() {
                    break;
                }
                let (_, took) = step_to(&mut walker, goal, &ground, sea_level_m);
                longest = longest.max(took);
            }
            let at = walker.position();
            assert!(
                at.horizontal_distance(goal) <= near_m,
                "from {x} {y}: at {at:?}, stuck {}",
                walker.stuck()
            );
            assert!(
                longest <= FRAME_WORK_LIMIT,
                "from {x} {y}: a frame took {longest:?}"
            );
        }
    }

    /// Places where runs8 (2026-11-29) bots (the trade bot, a side quest bot) pressed forward
    /// with no move, and their goals: the walker of then did not move from the first.
    #[cfg(feature = "local-data")]
    const RUNS8_STUCK: [([f32; 3], [f32; 3]); 4] = [
        ([7309.25, 3152.65, 42.89], [7338.2, 3174.2, 44.5]),
        ([7310.13, 3151.40, 43.04], [7360.2, 3101.7, 52.9]),
        ([7364.35, 3611.76, 102.47], [7369.3, 3635.3, 104.4]),
        ([7032.27, 2082.12, 73.57], [7050.4, 2092.2, 70.0]),
    ];

    #[cfg(feature = "local-data")]
    #[test]
    fn a_walker_leaves_the_runs8_stuck_places_by_its_searches_and_detours() {
        const FRAMES: usize = 1_800;
        walk_open_world(&RUNS8_STUCK, FRAMES, ARRIVED_M + PROGRESS_M);
    }

    /// The long walks of the runs7 to runs9 (2026-11-29 and 30) quest bots that got stuck: from
    /// the stuck place to the goal, 419 to 1,450 m.
    #[cfg(feature = "local-data")]
    const LONG_WALKS: [([f32; 3], [f32; 3]); 5] = [
        ([7293.78, 3736.39, 108.29], [8480.6, 3529.5, 130.4]),
        ([7312.34, 3316.92, 40.13], [7380.0, 3730.5, 112.7]),
        ([7615.54, 3507.36, 91.31], [8397.1, 3609.2, 160.8]),
        // runs9: by the roads, to `99A_MSQ_11_02B_cinematicTrigger`, and 1,267 m north.
        ([7821.28, 3848.04, 100.61], [9269.0, 3922.0, 105.0]),
        ([7066.10, 6526.97, 109.61], [6828.5, 7771.4, 119.4]),
    ];

    /// Places in Windsward where the run 12 (2026-11-30) trade bot got stuck on its walks to the
    /// trees east of the town and to the town's crafting stations, and their goals.
    #[cfg(feature = "local-data")]
    const TOWN_STUCK: [([f32; 3], [f32; 3]); 4] = [
        ([7333.3, 5392.6, 78.9], [7356.7, 5397.7, 75.7]),
        ([7342.2, 5392.6, 78.7], [7360.7, 5397.2, 74.5]),
        ([7328.2, 5392.0, 78.1], [7362.7, 5396.7, 73.9]),
        ([7330.2, 5414.9, 85.4], [7257.7, 5359.7, 97.5]),
    ];

    #[cfg(feature = "local-data")]
    #[test]
    fn a_walker_ends_the_town_walks_that_got_stuck() {
        // 120 s of frames: the longest walk is about 91 m.
        const FRAMES: usize = 3_600;
        const NEAR_M: f32 = 1.0;
        walk_open_world(&TOWN_STUCK, FRAMES, NEAR_M);
    }

    /// Fights where a bot walked toward a foe on another floor, its straight way closed, each on
    /// its level: (level, the bot's place, the foe's place). The duel pairs of run 12
    /// (2026-11-30, the places of the sim's input records): the walker of then searched a way on
    /// the bot's own loop for each new place of its foe, one search a frame (820 ms on the PC from
    /// the first place to its foe), and the bot sent no input and no ack for 2 s (input counters
    /// 942 to 943 from 09:17:46.36 to 09:17:48.43) until the gateway dropped it. The 3v3 arena: the
    /// slowest way search of the places around the arena's middle (687 ms on the PC).
    #[cfg(feature = "local-data")]
    const FOES_ON_OTHER_FLOORS: [(&str, [f32; 3], [f32; 3]); 3] = [
        (
            OPEN_WORLD,
            [7478.423, 3148.641, 74.663],
            [7484.472, 3150.052, 84.860],
        ),
        (
            OPEN_WORLD,
            [7466.821, 3148.486, 69.730],
            [7468.114, 3147.932, 70.249],
        ),
        (
            "nw_arena_3v3_04",
            [1232.0, 1722.0, 115.069],
            [1230.0, 1670.0, 113.175],
        ),
    ];

    /// A walker that goes after a foe that moves each frame, on another floor with its straight
    /// way closed, keeps each frame within [`FRAME_WORK_LIMIT`]: its way searches run on their
    /// own thread, and a goal that moves less than the sim's [`PATH_GOAL_SLACK_M`] keeps its
    /// search.
    #[cfg(feature = "local-data")]
    #[test]
    fn a_walker_after_a_moving_foe_on_another_floor_keeps_each_frame_short() {
        // 10 s of frames; the foe steps this far each frame, back and forth.
        const FRAMES: usize = 300;
        const FOE_STEP_M: f32 = 0.05;
        const FOE_STEPS: usize = 20;
        for (level, [x, y, z], [fx, fy, fz]) in FOES_ON_OTHER_FLOORS {
            let (ground, sea_level_m) = level_ground(level);
            let mut walker = RecordWalker::new(Position { x, y, z }, InputDevice::Keys);
            let mut longest = Duration::ZERO;
            for frame in 0..FRAMES {
                let step = (frame % (2 * FOE_STEPS)).abs_diff(FOE_STEPS) as f32;
                let foe = Position {
                    x: step.mul_add(FOE_STEP_M, fx),
                    y: fy,
                    z: fz,
                };
                let (_, took) = step_to(&mut walker, foe, &ground, sea_level_m);
                longest = longest.max(took);
            }
            assert!(
                longest <= FRAME_WORK_LIMIT,
                "{level} from {x} {y}: a frame took {longest:?}"
            );
        }
    }

    #[cfg(feature = "local-data")]
    #[test]
    fn a_walker_ends_the_long_walks_that_got_stuck() {
        // 600 s of frames: the longest walk takes about 390 s.
        const FRAMES: usize = 18_000;
        const NEAR_M: f32 = 1.0;
        walk_open_world(&LONG_WALKS, FRAMES, NEAR_M);
    }

    /// Retail mode walks of runs 12 and 13 (2026-11-30) to quest trigger volumes on upper floors
    /// and raised places: (the volume's tag, the bot's place before the walk, the plan's goal).
    /// The places are the sim's input records of the bots. The walker of then stopped under the
    /// first volume (z 115.4, the sphere of 8.5 m around z 128.2 starts at 119.7) and got stuck
    /// on the way to the second and fourth; the other walks' bots were at death's door.
    #[cfg(feature = "local-data")]
    const TRIGGER_WALKS: [(&str, [f32; 3], [f32; 3]); 5] = [
        (
            "12A_JaeAndLochnirArgue_Trigger",
            [7315.79, 3707.76, 108.73],
            [7252.6, 3749.9, 128.2],
        ),
        (
            "TriggerVol_MSQ2.0_AliothUpper",
            [8247.9, 3897.2, 147.8],
            [8234.0, 3955.0, 192.0],
        ),
        (
            "ForgeStaff_IGC_Trigger",
            [9324.0, 3648.0, 109.5],
            [9269.0, 3922.0, 105.0],
        ),
        (
            "TriggerVol_16_LegionAttack",
            [7667.8, 6862.0, 202.9],
            [7497.8, 7116.5, 187.6],
        ),
        (
            "Everfall_History_Trigger",
            [9283.9, 3890.4, 104.0],
            [8920.0, 4267.4, 139.1],
        ),
    ];

    /// The walker ends each of [`TRIGGER_WALKS`] with its body in the quest volume, as the
    /// server's own check reads it (`QuestVolume::holds_body` with the player's capsule).
    #[cfg(feature = "local-data")]
    #[test]
    fn a_walker_ends_its_walks_to_raised_trigger_volumes_inside_them() {
        // 200 s of frames: the longest of these walks takes about 130 s.
        const FRAMES: usize = 6_000;
        let volumes = nw_world::quest_volumes::LevelQuestVolumes::load(
            &nw_content::layout::repo_layout(),
            OPEN_WORLD,
        )
        .expect("the open world's quest volumes");
        let (ground, sea_level_m) = open_world();
        for (tag, [x, y, z], [gx, gy, gz]) in TRIGGER_WALKS {
            let goal = Position {
                x: gx,
                y: gy,
                z: gz,
            };
            let mut walker = RecordWalker::new(Position { x, y, z }, InputDevice::Keys);
            for _ in 0..FRAMES {
                if walker.position().horizontal_distance(goal) <= ARRIVED_M || walker.stuck() {
                    break;
                }
                step_to(&mut walker, goal, &ground, sea_level_m);
            }
            let at = walker.position();
            let inside = volumes
                .volumes
                .iter()
                .filter(|volume| volume.tag == tag)
                .any(|volume| {
                    volume.holds_body(
                        [at.x, at.y, at.z],
                        nw_sim_core::character::PLAYER_RADIUS_M,
                        nw_sim_core::character::PLAYER_CAPSULE_LINE_M,
                    )
                });
            assert!(inside, "{tag} from {x} {y} {z}: the walk ended at {at:?}");
        }
    }
}
