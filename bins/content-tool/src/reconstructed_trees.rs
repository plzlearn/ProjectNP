// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying: trees the 1.460 creature slices name that Server.pak (2024-02-13) lacks, rebuilt.
//! **Reconstructed**, not retail: each keeps a held 2024 tree as its frame and takes its choices
//! from the client data and the retail recordings (`reports/recordings/mob-trees.md` lists every
//! number with its source and sample count). Each root is named [`RECONSTRUCTED_PREFIX`] and the
//! tree's file name, so the data shows which trees are ours.
//!
//! - Plague rat (`rat_plaguerat_base_overrides`): the 2024 `rat_plaguerat_base` with
//!   1. its low-health self-kill (`Self_Kill_CAGE_Task`, not in the 1.460 grid) played as
//!      `Attack_PlagueBurst` (the 1.460 action list gives the burst the `Death` activity);
//!   2. its plague pool (`Select_PlagueRat_PhysicalAttack`) without `Attack_BigBite_Test_VFX`
//!      (not in the 1.460 grid) and with `Attack_SlashLeft` and `Attack_TailWhipRight` (in the
//!      1.460 plague action list): the diseased frenzy, else the feeding frenzy (their 2024
//!      cooldowns), else slash, bite or tail whip drawn at one third each (retail 93 / 88 / 83).
//!      A plain selector: no tie of a `Top` selector decides it. The feeding frenzy waits
//!      16.6..33.7 s (retail repeats 19.6 and 36.7 s less its 3.0 s; none in 10 more fights
//!      that ran 10..19.6 s on);
//!   3. without the plague branches of the far, mid and close strategies (frenzy, feeding
//!      frenzy, big bite): retail opens with the diseased frenzy 314 of 321 times at a median
//!      1.62 m and draws the big bite no more than slash or whip, so every plague attack comes
//!      from the pool (behind its run to close range);
//!   4. without the pool's 0.65..0.85 s wait (`PlagueRat_AttackTree_CD`): retail starts the next
//!      attack a median 1.37 / 1.60 / 1.57 s after a slash / bite / whip start, no later than
//!      their 1.33 / 1.67 / 2.17 s fragments end.
//! - Batch 2 (werewolf, flamekeeper, cleric, meatbag, feral ghoul): built as the spiders, with
//!   a weighted draw of the close attacks. The Hercyne rat runs the 2024 frame unchanged (its
//!   `Rat_Hercyne` branches).
//! - Batch 3 ([`BATCH_3`]: upyr, ghastly, werebeast and inquisitor families): built as batch 2
//!   from fewer recorded fights (grade B), some numbers from a family sibling; finite casts
//!   (start, cast, outro) play in sequence. A slice whose grid or table cannot play every task
//!   of its set keeps the stand-in (`stand_in_trees::unbind_unresolved`).
//! - Batch 4 ([`BATCH_4`]: bloodbeast, werebear crusher, wereraven caster, werewolf alpha): as
//!   batch 3.
//! - Spiders (`spider_base`, `spider_melee_base_overrides`, `spider_ranged_base_overrides`): no
//!   2024 spider tree exists. The frame is the 2024 `rat_plaguerat_base` (alert, leashes, stun,
//!   search, patrol, wander, the run to a ticket position); its combat selector is replaced by a
//!   spider one: per attack a distance gate and a cooldown measured in the recordings.

use std::collections::HashMap;

use nw_ai::decode::{DecodeError, TreeDecoder};
use nw_ai::node::{CooldownOverride, CooldownSpec, Gates, Node, NodeId, NodeKind};
use nw_ai::value::{CompareOp, Condition, ConditionGroup, NameId, Param, Value};

/// The root name prefix of a reconstructed tree.
pub const RECONSTRUCTED_PREFIX: &str = "Undying_Reconstructed_";
/// The plague rat tree of the 1.460 slices.
pub const RAT_OVERRIDES: &str =
    "sharedassets/ai/behaviortrees/rat/rat_plaguerat_base_overrides.behaviortree";
/// The spider tree of `spider`, `spider_t2`, the Hercyne spiders and the dark catacomb spider.
pub const SPIDER_BASE: &str = "sharedassets/ai/behaviortrees/spider/spider_base.behaviortree";
/// The tree of `spider_melee`.
pub const SPIDER_MELEE: &str =
    "sharedassets/ai/behaviortrees/spider/spider_melee_base_overrides.behaviortree";
/// The tree of `spider_ranged`.
pub const SPIDER_RANGED: &str =
    "sharedassets/ai/behaviortrees/spider/spider_ranged_base_overrides.behaviortree";
/// The held 2024 frame of every reconstructed tree.
const RAT_BASE: &str = "sharedassets/ai/behaviortrees/rat/rat_plaguerat_base.behaviortree";

const SELF_KILL: &str = "SelfKill";
const PLAGUE_POOL: &str = "Select_PlagueRat_PhysicalAttack";
const PLAGUE_POOL_WAIT: &str = "PlagueRat_AttackTree_CD";
const DISEASED_FRENZY_CD: &str = "PlagueRat_ATKtree_DiseasedFrenzy_CD";
const FEEDING_FRENZY_CD: &str = "PlagueRat_ATKtree_FeedingFrenzy_CD";
const BIG_BITE: &str = "Attack_BigBite";
const SLASH_LEFT: &str = "Attack_SlashLeft";
const TAIL_WHIP: &str = "Attack_TailWhipRight";
/// The Hercyne rat's weighted pool of the 2024 tree: the form of the new plague draw.
const HERCYNE_POOL: &str = "Select_HercyneRat_PhysicalAttack";
const PLAGUE_DRAW: &str = "Select_PlagueRat_MeleeAttack";
const PLAGUE_BURST_TASK: &str = "Attack_PlagueBurst_CAGE_Task";
/// Retail draw after the opener: slash 93, bite 88, tail whip 83 (321 fights): equal shares.
const PLAGUE_DRAW_SHARE: f32 = 1.0 / 3.0;
/// Feeding frenzy wait (s): retail start-to-start repeats 19.6 / 36.7 s (n=2, 74 fights with
/// one) less the 3.0 s fragment.
const FEEDING_FRENZY_WAIT_S: (f32, f32) = (16.6, 33.7);
/// The 2024 strategy selectors and the plague branch each loses.
const PLAGUE_STRATEGY_BRANCHES: [(&str, &str); 3] = [
    ("Select_Far_CombatStrategy", "Far_RunToClose_DiseasedFrenzy_CD"),
    ("Select_Mid_CombatStrategy", "Mid_RunToClose_FeedingFrenzy_CD"),
    ("Select_Close_CombatStrategy", "Close_BigBite_CD"),
];

const RAT_COMBAT: &str = "Select_Rat_CombatBehavior";
const TURN: &str = "LimitTurnFrequency";
const APPROACH: &str = "NavTo_CloseRange";
const UNREACHABLE: &str = "UnreachableTargetApproach";
const COMBAT_IDLE: &str = "HasTarget";
const TARGET_DIST: &str = "Target_Dist";
const TARGET_REACHABLE: &str = "Target_Directly_Reachable";
const TARGET_VISIBLE: &str = "Target_Visible";
const TAG_T2: &str = "T2";
const TAG_HERCYNE: &str = "Hercyne";

/// The player's capsule radius (m): `Target_Dist` is the gap between the capsules (mob
/// behaviour 3), the centre distance less both radii.
pub const PLAYER_RADIUS_M: f32 = 0.41;
/// Every spider slice of these trees: `collider_radius_mm` 1000 (creature animation table).
pub const SPIDER_RADIUS_M: f32 = 1.0;

/// The `Target_Dist` gap of a recorded centre distance, for a mob of collider radius `radius_m`.
pub fn gap_m(centre_m: f32, radius_m: f32) -> f32 {
    (centre_m - radius_m - PLAYER_RADIUS_M).max(0.0)
}

/// One spider attack: its task, distance gate (recorded centre distance, m; the gate takes the
/// gap, [`gap_m`]) and cooldown (seconds), all from the recordings or the client grid (sources
/// in the report).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpiderAttack {
    /// The CAGE task; for a draw, its label.
    pub task: &'static str,
    /// A weighted draw of CAGE tasks and their shares; empty: the one task.
    pub draw: &'static [(&'static str, f32)],
    /// Lowest target distance to start it; 0: none.
    pub min_m: f32,
    /// Highest target distance to start it.
    pub max_m: f32,
    /// Cooldown after it ends.
    pub cooldown_s: (f32, f32),
    /// A ranged attack: the target must be visible, not reachable.
    pub ranged: bool,
    /// CAGE tasks played in order (start, cast, outro); empty: none.
    pub chain: &'static [&'static str],
}

impl SpiderAttack {
    /// Every CAGE task the attack can play.
    pub fn tasks(&self) -> Vec<&'static str> {
        if !self.chain.is_empty() {
            self.chain.to_vec()
        } else if !self.draw.is_empty() {
            self.draw.iter().map(|(task, _)| *task).collect()
        } else {
            vec![self.task]
        }
    }
}

const fn melee(task: &'static str, max_m: f32, cooldown_s: (f32, f32)) -> SpiderAttack {
    SpiderAttack {
        task,
        draw: &[],
        min_m: 0.0,
        max_m,
        cooldown_s,
        ranged: false,
        chain: &[],
    }
}

const fn gated(
    task: &'static str,
    (min_m, max_m): (f32, f32),
    cooldown_s: (f32, f32),
    ranged: bool,
) -> SpiderAttack {
    SpiderAttack {
        task,
        draw: &[],
        min_m,
        max_m,
        cooldown_s,
        ranged,
        chain: &[],
    }
}

/// A close-range draw: one gate and one wait shared by its tasks.
const fn drawn(
    label: &'static str,
    draw: &'static [(&'static str, f32)],
    max_m: f32,
    cooldown_s: (f32, f32),
) -> SpiderAttack {
    SpiderAttack {
        task: label,
        draw,
        min_m: 0.0,
        max_m,
        cooldown_s,
        ranged: false,
        chain: &[],
    }
}

/// Tasks played in order under one gate and one wait (the gate takes the first's start).
const fn chained(
    label: &'static str,
    chain: &'static [&'static str],
    (min_m, max_m): (f32, f32),
    cooldown_s: (f32, f32),
    ranged: bool,
) -> SpiderAttack {
    SpiderAttack {
        task: label,
        draw: &[],
        min_m,
        max_m,
        cooldown_s,
        ranged,
        chain,
    }
}

const BITE: &str = "Attack_Bite_CAGE_Task";
const LEAP: &str = "Attack_LeapingBite_CAGE_Task";
const WEB_SHOT: &str = "Attack_WebShot_CAGE_Task";
const VENOM_SPIT: &str = "Attack_VenomSpit_CAGE_Task";
const STAB: &str = "Attack_Stab_CAGE_Task";

/// `spider_melee` (98 retail fights): bite p75 start 3.21 m, wait 1.00..1.60 s (n=72); leap
/// start p10..p90 1.85..11.2 m (n=126), repeat p25..median 11.28..12.45 s less its 3.5 s.
pub const SPIDER_MELEE_ATTACKS: [SpiderAttack; 2] = [
    gated(LEAP, (1.85, 11.2), (7.78, 8.95), false),
    melee(BITE, 3.21, (1.0, 1.6)),
];
/// `spider_ranged` (33 fights): bite p75 start 3.05 m, wait from `spider_melee` (n=4 own);
/// web shot start p10..p90 2.38..20.84 m (n=137), wait 1.00..1.47 s (n=95).
pub const SPIDER_RANGED_ATTACKS: [SpiderAttack; 2] = [
    melee(BITE, 3.05, (1.0, 1.6)),
    gated(WEB_SHOT, (2.38, 20.84), (1.0, 1.47), true),
];
/// `spider` (T1, 46 fights, bites only): bite p75 start 2.76 m, wait 0.30..0.84 s (n=85).
pub const SPIDER_T1_ATTACKS: [SpiderAttack; 1] = [melee(BITE, 2.76, (0.3, 0.84))];
/// `spider_t2` (13 fights): bite p75 3.05 m, wait 0..0.17 s (n=20); leap 2.19..6.98 m (n=21),
/// repeat 7.03..8.18 s less 3.5 s (n=14); web shot 4.57..11.2 m (n=22), repeat 10.93..13.02 s
/// less 2.67 s (n=14).
pub const SPIDER_T2_ATTACKS: [SpiderAttack; 3] = [
    melee(BITE, 3.05, (0.0, 0.17)),
    gated(LEAP, (2.19, 6.98), (3.53, 4.68), false),
    gated(WEB_SHOT, (4.57, 11.2), (8.27, 10.35), true),
];
/// Hercyne spiders (93 fights with an attack): distances unusable (4 fights whose attacks hit the
/// recording player), so the gates are T2's. Own order and waits (start to same start less the
/// fragment, p25..median): opener web 32 / spit 28 / leap 20 / stab 7 / bite 6; web 6.27..7.56 s
/// (n=24), spit 6.63..8.17 s (n=30), leap 4.20..5.45 s (n=15), bite and stab 0.56..0.95 s (n=47).
pub const SPIDER_HERCYNE_ATTACKS: [SpiderAttack; 5] = [
    gated(WEB_SHOT, (4.57, 11.2), (6.27, 7.56), true),
    gated(VENOM_SPIT, (4.57, 11.2), (6.63, 8.17), true),
    gated(LEAP, (2.19, 6.98), (4.2, 5.45), false),
    melee(BITE, 3.05, (0.56, 0.95)),
    melee(STAB, 3.05, (0.56, 0.95)),
];

/// Batch 2 trees the 1.460 slices name.
pub const WEREWOLF: &str =
    "sharedassets/ai/behaviortrees/werebeast/paramtrees/werewolf_base_overrides.behaviortree";
/// `inquisitor_flamekeeper`.
pub const FLAMEKEEPER: &str = "sharedassets/ai/behaviortrees/inquisitor/paramtrees/inquisitor_flamekeeper_base_overrides.behaviortree";
/// `inquisitor_cleric`.
pub const CLERIC: &str = "sharedassets/ai/behaviortrees/inquisitor/paramtrees/inquisitor_cleric_base_overrides.behaviortree";
/// The upyr meatbags.
pub const MEATBAG: &str =
    "sharedassets/ai/behaviortrees/upyr/upyr_thrall_meatbag_basebehavior.behaviortree";
/// The feral ghouls (`ion_lost_feral_ghoul_encounter`, `ion_lost_feral_ghoul`, `lost_feral_ghoul`).
pub const FERAL_GHOUL: [&str; 3] = [
    "sharedassets/ai/behaviortrees/isle_of_night/ion_lost_feralghoul_encounter_basebehavior.behaviortree",
    "sharedassets/ai/behaviortrees/isle_of_night/ld/feralghoul_raid_base.behaviortree",
    "sharedassets/ai/behaviortrees/feralghoul/feralghoul_base.behaviortree",
];
/// `wildlife_rat_hercynerat`.
pub const HERCYNE_RAT: &str = "sharedassets/ai/behaviortrees/hercyne/rat/hercyne_rat_base.behaviortree";

/// Collider radii (creature animation table): werewolves 800, flamekeeper 600, cleric, meatbags
/// and feral ghouls 500 mm.
pub const WEREWOLF_RADIUS_M: f32 = 0.8;
/// `inquisitor_flamekeeper`.
pub const FLAMEKEEPER_RADIUS_M: f32 = 0.6;
/// Cleric, meatbags, feral ghouls.
pub const HUMAN_RADIUS_M: f32 = 0.5;

/// Werewolves (152 fights, 91 with a hit on the recording player). Opener run combo 72 / heavy
/// swipe 55 / combos 24; run combo start p10..p90 1.37..3.31 m (n=59), wait 3.63..5.81 s (n=10);
/// heavy swipe p90 3.23 m (n=29), wait 16.03..16.27 s (n=2); the rest drawn by their hit counts
/// (n=176) within p90 2.69 m, the next attack 1.21..1.94 s after one ends (n=36).
pub const WEREWOLF_ATTACKS: [SpiderAttack; 3] = [
    gated(
        "Attack_Swipe_Run_Combo_CAGE_Task",
        (1.37, 3.31),
        (3.63, 5.81),
        false,
    ),
    melee("Attack_Swipe_Heavy_CAGE_Task", 3.23, (16.03, 16.27)),
    drawn(
        "Werewolf_Swipes",
        &[
            ("Attack_Swipe_Right_CAGE_Task", 0.347),
            ("Attack_Swipe_Left_CAGE_Task", 0.318),
            ("Attack_Swipe_Combo_CAGE_Task", 0.199),
            ("Attack_Combo_01_CAGE_Task", 0.097),
            ("Attack_Combo_02_CAGE_Task", 0.040),
        ],
        2.69,
        (1.21, 1.94),
    ),
];
/// `inquisitor_flamekeeper` (69 fights, 36 with a hit). Opener flame blast 69 of 69, start
/// 1.22..3.94 m (n=36), wait 4.47..9.03 s (n=7); swipes and flurry drawn (n=46) within 2.63 m,
/// next attack 0.27..1.13 s after (n=14).
pub const FLAMEKEEPER_ATTACKS: [SpiderAttack; 2] = [
    gated(
        "InqFlamekeeper_FlameBlast_CAGE_Task",
        (1.22, 3.94),
        (4.47, 9.03),
        false,
    ),
    drawn(
        "Flamekeeper_Melee",
        &[
            ("Attack_Swipe_L_CAGE_Task", 0.478),
            ("Attack_Flurry_CAGE_Task", 0.304),
            ("Attack_Swipe_R_CAGE_Task", 0.217),
        ],
        2.63,
        (0.27, 1.13),
    ),
];
/// `inquisitor_cleric` (56 fights, 42 with a hit). Opener holy pillar 56 of 56, start
/// 2.17..23.31 m (n=124), wait 0.37..0.77 s (n=88); overhead and swipe drawn (n=18) within
/// 3.26 m, wait 0.63..0.64 s (n=5).
pub const CLERIC_ATTACKS: [SpiderAttack; 2] = [
    gated(
        "InqCleric_Holy_Pillar_CAGE_Task",
        (2.17, 23.31),
        (0.37, 0.77),
        true,
    ),
    drawn(
        "Cleric_Melee",
        &[
            ("InqCleric_Overhead_CAGE_Task", 0.611),
            ("InqCleric_SwipeL_CAGE_Task", 0.389),
        ],
        3.26,
        (0.63, 0.64),
    ),
];
/// Meatbags (128 fights, 57 with a hit). Opener shriek 42 / rampage 25; shriek p90 2.57 m
/// (n=23), wait 12.35..24.71 s (n=8); rampage p90 2.58 m (n=31), wait 18.37..43.73 s (n=4);
/// swipes and lunges drawn (n=78) within 2.35 m, next attack 0.53..1.38 s after (n=95).
pub const MEATBAG_ATTACKS: [SpiderAttack; 3] = [
    melee("Meatbag_Attack_Shriek_CAGE_Task", 2.57, (12.35, 24.71)),
    melee("Meatbag_Attack_Rampage_CAGE_Task", 2.58, (18.37, 43.73)),
    drawn(
        "Meatbag_Melee",
        &[
            ("Meatbag_Attack_Swipe_R_CAGE_Task", 0.359),
            ("Meatbag_Attack_Swipe_L_CAGE_Task", 0.333),
            ("Meatbag_Attack_Lunge_L_CAGE_Task", 0.179),
            ("Meatbag_Attack_Lunge_R_CAGE_Task", 0.128),
        ],
        2.35,
        (0.53, 1.38),
    ),
];
/// Feral ghouls (83 fights; 12 with a hit, too few for distances: the reach is the grid's swipe
/// and rampage homing, MaxMoveDistance 2 m of gap = 2.91 m centre). Opener rampage 35 / swipe 26 /
/// charge 16; rampage wait 11.43..13.88 s (n=27); charge start p10..p90 0.88..8.95 m (n=7),
/// wait 12.38..13.24 s (n=15); swipes drawn by count (281), next attack 0..0.50 s after (n=204).
pub const FERAL_GHOUL_ATTACKS: [SpiderAttack; 3] = [
    melee("Attack_Rampage_CAGE_Task", 2.91, (11.43, 13.88)),
    melee("Attack_Desperate_Charge_CAGE_Task", 8.95, (12.38, 13.24)),
    drawn(
        "FeralGhoul_Swipes",
        &[
            ("Attack_Swipe_R_CAGE_Task", 0.534),
            ("Attack_Swipe_L_CAGE_Task", 0.466),
        ],
        2.91,
        (0.0, 0.5),
    ),
];

/// One attack set of a batch tree: the mannequin tag it needs (`None`: any mob), its attacks in
/// selector order, and the target distance (centre, m) beyond which the mob runs in (`None`: its
/// longest melee gate).
pub type AttackSet = (Option<&'static str>, &'static [SpiderAttack], Option<f32>);

/// A batch tree (grade B: built from the creature's own recorded fights, the rest from a family
/// sibling; the numbers and sources are in `reports/recordings/mob-trees-3.md`).
#[derive(Debug, Clone, Copy)]
pub struct FamilyTree {
    /// The tree path the slices name.
    pub path: &'static str,
    /// The node name stem (`Undying_<family>_Combat`).
    pub family: &'static str,
    /// Collider radius (creature animation table).
    pub radius_m: f32,
    /// The attack sets, the first whose tag the mob has winning.
    pub sets: &'static [AttackSet],
}

impl FamilyTree {
    /// The attacks of the first set whose tag the mob has.
    pub fn attacks_for(&self, has_tag: impl Fn(&str) -> bool) -> Option<&'static [SpiderAttack]> {
        self.sets
            .iter()
            .find(|(tag, _, _)| tag.is_none_or(&has_tag))
            .map(|(_, attacks, _)| *attacks)
    }
}

/// The batch tree under `path`.
pub fn batch_tree(path: &str) -> Option<&'static FamilyTree> {
    batch_trees().find(|tree| tree.path == path)
}

/// Every batch tree (3, then 4).
pub fn batch_trees() -> impl Iterator<Item = &'static FamilyTree> {
    BATCH_3.iter().chain(BATCH_4.iter())
}

/// `wereraven`, `wereraven_nohover`, `wereraven_minion_asena`.
pub const WERERAVEN: &str =
    "sharedassets/ai/behaviortrees/werebeast/paramtrees/wereraven_base_overrides.behaviortree";
/// `upyr_consort`.
pub const CONSORT: &str =
    "sharedassets/ai/behaviortrees/upyr/upyr_consort_variable_base.behaviortree";

/// Upyr grunt (54 fights, 17 with a hit). Opener screech 29 / phlegm 20; screech p90 7.08 m
/// (n=6), phlegm 1.62..6.97 m (n=7), both 13.03..24.71 s (one screech repeat 13.03 s; the
/// meatbag shriek's 24.71 s); slashes drawn by count (83) within 2.88 m, next 0.74..0.87 s (n=11).
const UPYR_GRUNT_ATTACKS: [SpiderAttack; 3] = [
    melee("Attack_BattleScreech_CAGE_Task", 7.08, (13.03, 24.71)),
    gated("Attack_NecroPhlegm_CAGE_Task", (1.62, 6.97), (13.03, 24.71), true),
    drawn(
        "Grunt_Melee",
        &[
            ("Attack_Slash_L_CAGE_Task", 0.458),
            ("Attack_Slash_R_CAGE_Task", 0.265),
            ("Attack_Combo_1_CAGE_Task", 0.157),
            ("Attack_Slash_Overhead_CAGE_Task", 0.120),
        ],
        2.88,
        (0.74, 0.87),
    ),
];
/// Mind thief (35 fights, 21 with a hit). Opener wave idle 15 / after image 6 / close after
/// image 4; wave idle p90 2.48 m, repeat 13.56..24.94 s (n=7, the after images' and wave's too);
/// teleport stab 29.58..33.82 s (n=2) within its 11 m homing; swipes drawn (43) within 3.74 m,
/// next 0.92..2.53 s.
const MINDTHIEF_ATTACKS: [SpiderAttack; 6] = [
    melee("Mindthief_Attack_Projectile_Wave_Idle_CAGE_Task", 2.48, (13.56, 24.94)),
    gated("Mindthief_Attack_After_Image_CAGE_Task", (4.11, 7.01), (13.56, 24.94), false),
    melee("Mindthief_Attack_After_Image_CloseRange_CAGE_Task", 4.25, (13.56, 24.94)),
    gated("Mindthief_Attack_Projectile_Wave_CAGE_Task", (9.2, 11.67), (13.56, 24.94), true),
    melee("Mindthief_Attack_Teleport_Stab_CAGE_Task", 11.0, (29.58, 33.82)),
    drawn(
        "Mindthief_Melee",
        &[
            ("Mindthief_Attack_Swipe_LRS_Combo_CAGE_Task", 0.395),
            ("Mindthief_Attack_Swipe_LR_Combo_CAGE_Task", 0.372),
            ("Mindthief_Attack_Swipe_L_CAGE_Task", 0.116),
            ("Mindthief_Attack_Swipe_R_CAGE_Task", 0.116),
        ],
        3.74,
        (0.92, 2.53),
    ),
];
/// Upyr guardian (15 fights, 8 with a hit). Whirlwind p90 6.07 m, 17.17..21.55 s; the swings
/// drawn (8) within 1.84 m recorded, run to the 1.5 m default gap (2.51 m); next 0.1..1.78 s.
/// The looping charge is left out.
const UPYR_GUARDIAN_ATTACKS: [SpiderAttack; 2] = [
    melee("Attack_Whirlwind_CAGE_Task", 6.07, (17.17, 21.55)),
    drawn(
        "Guardian_Melee",
        &[
            ("Attack_2H_Combo_Flurry_CAGE_Task", 0.625),
            ("Attack_2H_Combo_R_L_CAGE_Task", 0.125),
            ("Attack_2H_Combo_L_R_CAGE_Task", 0.125),
            ("Attack_2H_Swing_L_CAGE_Task", 0.125),
        ],
        2.51,
        (0.1, 1.78),
    ),
];
/// Withered feculent (11 fights, 5 with a hit). Opener burst 6 / swipe 4; burst 1.5..3.94 m, no
/// repeat seen (12..16 s, Inferred); swipe p90 2.39 m, next 0.03..0.04 s (n=9).
const FECULENT_ATTACKS: [SpiderAttack; 2] = [
    gated("Attack_Charge_Burst_CAGE_Task", (1.5, 3.94), (12.0, 16.0), false),
    melee("Attack_Swipe_L_CAGE_Task", 2.39, (0.03, 0.04)),
];
/// Upyr aggressor (37 fights, 14 with a hit). Axes and light combo drawn (78) within 2.9 m,
/// next 0.11..3.25 s. Auras and the far leap are left out.
const AGGRESSOR_ATTACKS: [SpiderAttack; 1] = [drawn(
    "Aggressor_Melee",
    &[
        ("Attack_Close_1H_Axe_02_CAGE_Task", 0.385),
        ("Attack_Close_1H_Axe_01_CAGE_Task", 0.359),
        ("Aggressor_Axe_Combo_Light_CAGE_Task", 0.256),
    ],
    2.9,
    (0.11, 3.25),
)];
/// Rabid werebear (25 fights, 16 with a hit). Bite, swipes and combos drawn (133) within 5.0 m,
/// next 0..0.5 s. The enrage (13, no hit) is left out.
const WEREBEAR_RABID_ATTACKS: [SpiderAttack; 1] = [drawn(
    "WerebearRabid_Melee",
    &[
        ("Attack_Rabid_Bite_CAGE_Task", 0.353),
        ("Attack_Swipe_R_CAGE_Task", 0.218),
        ("Attack_Swipe_L_CAGE_Task", 0.203),
        ("Attack_Combo_SwipeR_SwipeL_CAGE_Task", 0.135),
        ("Attack_Combo_SwipeL_SwipeR_CAGE_Task", 0.090),
    ],
    5.0,
    (0.0, 0.5),
)];
/// Werebear (21 fights, 14 with a hit). Frenzy 4.5..8.41 m, 6.71..19.63 s; uppercut, swipes and
/// combos drawn (117) within 5.0 m, next 0..0.84 s. The enrage is left out.
const WEREBEAR_ATTACKS: [SpiderAttack; 2] = [
    gated("Attack_Frenzy_CAGE_Task", (4.5, 8.41), (6.71, 19.63), false),
    drawn(
        "Werebear_Melee",
        &[
            ("Attack_Uppercut_CAGE_Task", 0.299),
            ("Attack_Swipe_R_CAGE_Task", 0.205),
            ("Attack_Swipe_L_CAGE_Task", 0.197),
            ("Attack_Combo_SwipeL_SwipeR_CAGE_Task", 0.171),
            ("Attack_Combo_SwipeR_SwipeL_CAGE_Task", 0.128),
        ],
        5.0,
        (0.0, 0.84),
    ),
];
/// Rabid werewolf (16 fights, 3 with a hit). Opener bite 9 / howl 7; their gates and waits are
/// the werewolf's run combo and heavy swipe; swipes drawn by count (15) on the werewolf's reach
/// and wait.
const WEREWOLF_RABID_ATTACKS: [SpiderAttack; 3] = [
    melee("Attack_Bite_CAGE_Task", 3.31, (3.63, 5.81)),
    melee("Attack_Howl_CAGE_Task", 3.23, (16.03, 16.27)),
    drawn(
        "WerewolfRabid_Swipes",
        &[
            ("Attack_Swipe_Right_CAGE_Task", 0.467),
            ("Attack_Swipe_Combo_CAGE_Task", 0.333),
            ("Attack_Swipe_Left_CAGE_Task", 0.2),
        ],
        2.69,
        (1.21, 1.94),
    ),
];
/// Markswoman (17 fights, 13 with a hit). Opener crossbow 9 / ember 8; ember 2.71..27.08 m,
/// 10.12..12.74 s; roar 1.11..12.7 m, 4.76..11.43 s; crossbow 5.61..21.14 m, next 1.24..2.89 s;
/// torch swings (9) within 3.55 m. She holds at crossbow range.
const MARKSWOMAN_ATTACKS: [SpiderAttack; 4] = [
    gated("InqMarkswoman_Eager_Ember_CAGE_Task", (2.71, 27.08), (10.12, 12.74), true),
    gated("InqMarkswoman_Rampant_Roar_CAGE_Task", (1.11, 12.7), (4.76, 11.43), true),
    gated("InqMarkswoman_Crossbow_Normal_CAGE_Task", (5.61, 21.14), (1.24, 2.89), true),
    drawn(
        "Markswoman_Torch",
        &[
            ("InqMarkswoman_Torch_Swing_L_CAGE_Task", 0.667),
            ("InqMarkswoman_Torch_Swing_R_CAGE_Task", 0.333),
        ],
        3.55,
        (1.24, 2.89),
    ),
];
/// Wereraven (47 fights, 40 with a hit). Feather rain 5.66..17.86 m, 31.81..42.55 s; shot L
/// 3.89..18.98 m, 2.77..6.9 s; shot R 5.55..20.19 m, 1.64..6.17 s; swipes L / R (189) within
/// 4.3 m, next 0.77..1.5 s.
const WERERAVEN_ATTACKS: [SpiderAttack; 4] = [
    gated("Attack_Feather_Rain_CAGE_Task", (5.66, 17.86), (31.81, 42.55), true),
    gated("Attack_Feather_Shot_L_CAGE_Task", (3.89, 18.98), (2.77, 6.9), true),
    gated("Attack_Feather_Shot_R_CAGE_Task", (5.55, 20.19), (1.64, 6.17), true),
    drawn(
        "Wereraven_Swipes",
        &[
            ("Attack_Swipe_Left_CAGE_Task", 0.513),
            ("Attack_Swipe_Right_CAGE_Task", 0.487),
        ],
        4.3,
        (0.77, 1.5),
    ),
];
/// Soul hunter (28 fights, 7 with a hit). Opener soul shot 16 / soul rip 8; shot within 22.43 m,
/// 16.83..16.93 s (n=4); rip 0.92..27.75 m, 50.37 s (n=1); kick and bayonet (8) within 2.41 m;
/// crossbow on the markswoman's band (Inferred), 1.31..5.15 s (n=15). Holds at crossbow range.
const SOUL_HUNTER_ATTACKS: [SpiderAttack; 4] = [
    gated("Attack_SoulHunter_SoulShot_CAGE_Task", (0.0, 22.43), (16.83, 16.93), true),
    gated("Attack_SoulHunter_SoulRip_CAGE_Task", (0.92, 27.75), (50.37, 50.37), true),
    drawn(
        "SoulHunter_Melee",
        &[
            ("Attack_SoulHunter_KickNStab_CAGE_Task", 0.625),
            ("Attack_SoulHunter_Bayonet_CAGE_Task", 0.375),
        ],
        2.41,
        (1.23, 2.24),
    ),
    gated("Attack_SoulHunter_Crossbow_CAGE_Task", (5.61, 21.14), (1.31, 5.15), true),
];
/// Warden (32 fights, 16 with a hit). Sweeps, stab and thrash drawn (132) within 5.31 m, next
/// 0.6..1.53 s. The looping charge is left out.
const WARDEN_ATTACKS: [SpiderAttack; 1] = [drawn(
    "Warden_Melee",
    &[
        ("InqWarden_Sweep_L_CAGE_Task", 0.394),
        ("InqWarden_Sweep_R_CAGE_Task", 0.311),
        ("InqWarden_Stab_CAGE_Task", 0.235),
        ("InqWarden_Thrash_CAGE_Task", 0.061),
    ],
    5.31,
    (0.6, 1.53),
)];
/// Consort (18 fights, 10 with a hit). Opener projectile 16; projectile start, cast and outro
/// 4.27..23.57 m, 7.41..19.53 s; chains 2.2..29.9 m, 35.23..40.42 s; beam 1.49..23.56 m,
/// 13.41..30.3 s; back-dodge beam and close burst within 3.53 m, 35.36..35.79 s and 17.43 s;
/// swipe and stabs (7) within 2.42 m, next 0.67..1.5 s. Holds at projectile range.
const CONSORT_ATTACKS: [SpiderAttack; 6] = [
    chained(
        "Consort_Projectile",
        &[
            "Consort_Spell_Projectile_Start_CAGE_Task",
            "Consort_Spell_Projectile_Cast_CAGE_Task",
            "Consort_Spell_Projectile_Outro_CAGE_Task",
        ],
        (4.27, 23.57),
        (7.41, 19.53),
        true,
    ),
    gated("Consort_Spell_Chains_Of_Suffering_CAGE_Task", (2.2, 29.9), (35.23, 40.42), true),
    chained(
        "Consort_Beam",
        &[
            "Consort_Spell_Beam_Start_F_CAGE_Task",
            "Consort_Spell_Beam_Cast_CAGE_Task",
            "Consort_Spell_Beam_Outro_F_CAGE_Task",
        ],
        (1.49, 23.56),
        (13.41, 30.3),
        true,
    ),
    chained(
        "Consort_BackDodgeBeam",
        &[
            "Consort_Spell_BackDodgeBeam_Start_CAGE_Task",
            "Consort_Spell_Beam_Close_Cast_CAGE_Task",
            "Consort_Spell_Beam_Outro_CAGE_Task",
        ],
        (0.0, 3.53),
        (35.36, 35.79),
        false,
    ),
    melee("Consort_Attack_Close_AOE_CAGE_Task", 3.53, (17.43, 17.43)),
    drawn(
        "Consort_Melee",
        &[
            ("Consort_Attack_2H_Swipe_Combo_CAGE_Task", 0.571),
            ("Consort_Attack_Stab_02_CAGE_Task", 0.286),
            ("Consort_Attack_Stab_01_CAGE_Task", 0.143),
        ],
        2.42,
        (0.67, 1.5),
    ),
];
/// Baroness (12 fights, 4 with a hit). Opener mage 5 / archer 4; mage and archer within 21.82 m,
/// 11.87..15.22 s (n=5); barrage 20.41 m, 47.57 s; confusion 18.55 m, 18.2..19.17 s; scream
/// 12.43 m, 8.23..12.83 s; soldier 4.61 m on the mage's wait (Inferred); flurry and swipe combo
/// (4) within 2.41 m on the consort's wait (Inferred). Holds at summoning range.
const BARONESS_ATTACKS: [SpiderAttack; 7] = [
    gated("Baroness_Spell_Unleash_Memory_Mage_CAGE_Task", (0.0, 21.82), (11.87, 15.22), true),
    gated(
        "Baroness_Spell_Unleash_Memory_Archer_Right_CAGE_Task",
        (0.0, 21.82),
        (11.87, 15.22),
        true,
    ),
    gated("Baroness_Attack_Projectile_Barrage_CAGE_Task", (0.0, 20.41), (47.57, 47.57), true),
    gated("Baroness_Spell_Confusion_CAGE_Task", (0.0, 18.55), (18.2, 19.17), true),
    gated("Baroness_Attack_Scream_CAGE_Task", (0.0, 12.43), (8.23, 12.83), true),
    melee("Baroness_Spell_Unleash_Memory_Soldier_CAGE_Task", 4.61, (11.87, 15.22)),
    drawn(
        "Baroness_Melee",
        &[
            ("Baroness_Attack_Flurry_CAGE_Task", 0.75),
            ("Baroness_Attack_Swipe_Combo_CAGE_Task", 0.25),
        ],
        2.41,
        (0.67, 1.5),
    ),
];
/// Ghastly hatchet (38 fights, 9 with a hit). Opener far throw 24; spin 2.88..6.63 m,
/// 15.25..33.6 s; far throw 4.83..18.38 m, 3.83..4.68 s; throw 6.22..11.4 m, 4.87..8.97 s; axes
/// drawn (85) within 2.27 m, next 0.06..0.76 s.
const GHASTLY_HATCHET_ATTACKS: [SpiderAttack; 4] = [
    gated("GhastlyHatchet_SpectralSpin_CAGE_Task", (2.88, 6.63), (15.25, 33.6), false),
    gated("GhastlyHatchet_ThrowNSplode_Far_CAGE_Task", (4.83, 18.38), (3.83, 4.68), true),
    gated("GhastlyHatchet_ThrowNSplode_CAGE_Task", (6.22, 11.4), (4.87, 8.97), true),
    drawn(
        "GhastlyHatchet_Axes",
        &[
            ("Attack_Close_1H_Axe_01_CAGE_Task", 0.565),
            ("Attack_Close_1H_Axe_02_CAGE_Task", 0.435),
        ],
        2.27,
        (0.06, 0.76),
    ),
];
/// Ghastly shovel (39 fights, 8 with a hit). Combo 2.96..10.34 m, 6.14..7.09 s; dig within
/// 3.5 m, 6.2..8.57 s; axes drawn (99) within 3.84 m, next 1.06..1.69 s.
const GHASTLY_SHOVEL_ATTACKS: [SpiderAttack; 3] = [
    gated("Attack_Combo_GreatAxeman_1_CAGE_Task", (2.96, 10.34), (6.14, 7.09), false),
    melee("Attack_Dig_CAGE_Task", 3.5, (6.2, 8.57)),
    drawn(
        "GhastlyShovel_Axes",
        &[
            ("Attack_Close_2H_Axe_04_CAGE_Task", 0.505),
            ("Attack_Close_2H_Axe_05_CAGE_Task", 0.495),
        ],
        3.84,
        (1.06, 1.69),
    ),
];
/// Ghastly sniper (14 fights, no hit: the band is the stand-in's 4.91..20.91 m, Inferred).
/// Charged shot 13.36 s (n=1); shot 2.07..2.78 s (n=21); rifle butt within 2.41 m, next
/// 0.17..2.23 s. Holds at rifle range.
const GHASTLY_RIFLE_ATTACKS: [SpiderAttack; 3] = [
    gated("Fire_Rifle_SniperChargedShot_CAGE_Task", (4.91, 20.91), (13.36, 13.36), true),
    gated("Shoot_CAGE_Task", (4.91, 20.91), (2.07, 2.78), true),
    melee("RightHandAttack_CAGE_Task", 2.41, (0.17, 2.23)),
];

/// Batch 3: the most spawned creatures still on a stand-in tree, most spawned first.
pub const BATCH_3: [FamilyTree; 15] = [
    FamilyTree {
        path: "sharedassets/ai/behaviortrees/upyr/upyr_thrall_grunt/upyr_thrall_grunt_base_overrides.behaviortree",
        family: "Grunt",
        radius_m: 1.0,
        sets: &[(None, &UPYR_GRUNT_ATTACKS, Some(2.88))],
    },
    FamilyTree {
        path: "sharedassets/ai/behaviortrees/ghastly/ghastly_basebehavior.behaviortree",
        family: "Ghastly",
        radius_m: HUMAN_RADIUS_M,
        sets: &[
            (Some("Hatchet"), &GHASTLY_HATCHET_ATTACKS, Some(2.27)),
            (Some("Shovel"), &GHASTLY_SHOVEL_ATTACKS, Some(3.84)),
            (Some("Rifle"), &GHASTLY_RIFLE_ATTACKS, Some(20.91)),
        ],
    },
    FamilyTree {
        path: "sharedassets/ai/behaviortrees/upyr/upyr_mindthief_variable_base.behaviortree",
        family: "Mindthief",
        radius_m: HUMAN_RADIUS_M,
        sets: &[(None, &MINDTHIEF_ATTACKS, Some(3.74))],
    },
    FamilyTree {
        path: "sharedassets/ai/behaviortrees/upyr/upyr_guardian_base_overrides.behaviortree",
        family: "Guardian",
        radius_m: 0.6,
        sets: &[(None, &UPYR_GUARDIAN_ATTACKS, Some(2.51))],
    },
    FamilyTree {
        path: "sharedassets/ai/behaviortrees/withered/witheredfeculent_base.behaviortree",
        family: "Feculent",
        radius_m: HUMAN_RADIUS_M,
        sets: &[(None, &FECULENT_ATTACKS, Some(2.39))],
    },
    FamilyTree {
        path: "sharedassets/ai/behaviortrees/upyr/paramtrees/upyr_aggressor_base_overrides.behaviortree",
        family: "Aggressor",
        radius_m: 0.7,
        sets: &[(None, &AGGRESSOR_ATTACKS, Some(2.9))],
    },
    FamilyTree {
        path: "sharedassets/ai/behaviortrees/werebeast/werebear/werebear_rabid_base_overrides.behaviortree",
        family: "WerebearRabid",
        radius_m: 1.0,
        sets: &[(None, &WEREBEAR_RABID_ATTACKS, Some(5.0))],
    },
    FamilyTree {
        path: "sharedassets/ai/behaviortrees/werebeast/paramtrees/werewolf_rabid_base_overrides.behaviortree",
        family: "WerewolfRabid",
        radius_m: WEREWOLF_RADIUS_M,
        sets: &[(None, &WEREWOLF_RABID_ATTACKS, Some(2.69))],
    },
    FamilyTree {
        path: "sharedassets/ai/behaviortrees/werebeast/werebear/werebear_melee_base_overrides.behaviortree",
        family: "Werebear",
        radius_m: 1.0,
        sets: &[(None, &WEREBEAR_ATTACKS, Some(5.0))],
    },
    FamilyTree {
        path: "sharedassets/ai/behaviortrees/inquisitor/paramtrees/inquisitor_markswoman_base_overrides.behaviortree",
        family: "Markswoman",
        radius_m: HUMAN_RADIUS_M,
        sets: &[(None, &MARKSWOMAN_ATTACKS, Some(21.14))],
    },
    FamilyTree {
        path: WERERAVEN,
        family: "Wereraven",
        radius_m: HUMAN_RADIUS_M,
        sets: &[(None, &WERERAVEN_ATTACKS, Some(4.3))],
    },
    FamilyTree {
        path: "sharedassets/ai/behaviortrees/upyr/upyr_thrall_soul_hunter_basebehavior.behaviortree",
        family: "SoulHunter",
        radius_m: HUMAN_RADIUS_M,
        sets: &[(None, &SOUL_HUNTER_ATTACKS, Some(21.14))],
    },
    FamilyTree {
        path: "sharedassets/ai/behaviortrees/inquisitor/paramtrees/inquisitor_warden_base_overrides.behaviortree",
        family: "Warden",
        radius_m: 0.4,
        sets: &[(None, &WARDEN_ATTACKS, Some(5.31))],
    },
    FamilyTree {
        path: CONSORT,
        family: "Consort",
        radius_m: HUMAN_RADIUS_M,
        sets: &[(None, &CONSORT_ATTACKS, Some(23.57))],
    },
    FamilyTree {
        path: "sharedassets/ai/behaviortrees/upyr/upyr_baroness_variable_base.behaviortree",
        family: "Baroness",
        radius_m: HUMAN_RADIUS_M,
        sets: &[(None, &BARONESS_ATTACKS, Some(21.82))],
    },
];

/// Bloodbeast (65 fights, 4 with a hit: distances from the grunt, its grid sibling, Inferred).
/// Opener rampage 30 / slash R 13 / lunge 8; rampage start then run, repeat 17.65..20.52 s
/// (n=20); overhead 15.12..18.08 s (n=20); lunge 10.39..12.47 s (n=38); combo 13.0..17.63 s
/// (n=14); bite and slashes drawn by count (244), next 0.64..1.43 s (pooled p25 / median).
const BLOODBEAST_ATTACKS: [SpiderAttack; 5] = [
    chained(
        "Bloodbeast_Rampage",
        &[
            "Attack_Rampage_Start_CAGE_Task",
            "Attack_Rampage_Nav_CAGE_Task",
        ],
        (2.88, 7.54),
        (17.65, 20.52),
        false,
    ),
    gated("Attack_Slash_Overhead_CAGE_Task", (2.88, 7.2), (15.12, 18.08), false),
    melee("Attack_Lunge_CAGE_Task", 5.35, (10.39, 12.47)),
    melee("Attack_Combo_1_CAGE_Task", 5.35, (13.0, 17.63)),
    drawn(
        "Bloodbeast_Melee",
        &[
            ("Attack_Bite_CAGE_Task", 0.389),
            ("Attack_Slash_R_CAGE_Task", 0.324),
            ("Attack_Slash_L_CAGE_Task", 0.287),
        ],
        2.88,
        (0.64, 1.43),
    ),
];
/// Werebear crusher (23 fights, 18 with a hit). Opener slam 20 of 23; slam 2.29..19.27 m
/// (n=43), next 0.03..0.06 s; crusher frenzy 2.03..4.17 m, 13.5 s (n=1); swipes and combos drawn
/// (32) to the 1.5 m default gap, on the werebear's wait (Inferred). Enrage left out.
const WEREBEAR_CRUSHER_ATTACKS: [SpiderAttack; 3] = [
    gated("Attack_Frenzy_Crusher_CAGE_Task", (2.03, 4.17), (13.5, 13.5), false),
    gated("Attack_Overhead_Slam_Close_CAGE_Task", (2.29, 19.27), (0.03, 0.06), false),
    drawn(
        "WerebearCrusher_Melee",
        &[
            ("Attack_Swipe_L_CAGE_Task", 0.281),
            ("Attack_Combo_SwipeL_SwipeR_CAGE_Task", 0.281),
            ("Attack_Swipe_R_CAGE_Task", 0.219),
            ("Attack_Combo_SwipeR_SwipeL_CAGE_Task", 0.219),
        ],
        2.91,
        (0.0, 0.84),
    ),
];
/// Wereraven caster (34 fights, 17 with a hit). Opener lightning buff 34 of 34, 1.33..7.7 m,
/// 34.93..35.6 s (n=11); lightning 8.68..25.96 m, 4.1..4.83 s (n=32); pushback within 4.59 m,
/// 3.6..5.87 s; dive bomb within 2.09 m on the corvid's 18.27..19.66 s (Inferred); shot R
/// 4.35..20.24 m, 4.54..7.37 s; shot L 5.97..16.82 m, 4.1..7.46 s; swipes (36) within 4.71 m,
/// next 0.68..1.02 s. Holds at shot range.
const WERERAVEN_CASTER_ATTACKS: [SpiderAttack; 7] = [
    gated("Combat_Lightning_Buff_Intro_CAGE_Task", (1.33, 7.7), (34.93, 35.6), true),
    gated("Attack_Lightning_Cast_CAGE_Task", (8.68, 25.96), (4.1, 4.83), true),
    melee("Attack_Wave_Pushback_CAGE_Task", 4.59, (3.6, 5.87)),
    melee("Attack_Dive_Bomb_CAGE_Task", 2.09, (18.27, 19.66)),
    gated("Attack_Feather_Shot_R_CAGE_Task", (4.35, 20.24), (4.54, 7.37), true),
    gated("Attack_Feather_Shot_L_CAGE_Task", (5.97, 16.82), (4.1, 7.46), true),
    drawn(
        "WereravenCaster_Swipes",
        &[
            ("Attack_Swipe_Left_CAGE_Task", 0.5),
            ("Attack_Swipe_Right_CAGE_Task", 0.5),
        ],
        4.71,
        (0.68, 1.02),
    ),
];
/// Werewolf alpha (28 fights, 20 with a hit). Opener run combo 11; run combo 2.15..4.55 m,
/// 5.14..5.17 s (n=3); lunging slash 2.61..10.58 m, 9.57 s (n=1); heavy swipe within 3.68 m and
/// bite within 3.73 m on the werewolf's waits (Inferred); swipes and combos drawn (48) within
/// 3.37 m, next 1.1..2.3 s.
const WEREWOLF_ALPHA_ATTACKS: [SpiderAttack; 5] = [
    gated("Attack_Swipe_Run_Combo_CAGE_Task", (2.15, 4.55), (5.14, 5.17), false),
    gated("Attack_Lunging_Slash_CAGE_Task", (2.61, 10.58), (9.57, 9.57), false),
    melee("Attack_Swipe_Heavy_CAGE_Task", 3.68, (16.03, 16.27)),
    melee("Attack_Bite_CAGE_Task", 3.73, (3.63, 5.81)),
    drawn(
        "WerewolfAlpha_Swipes",
        &[
            ("Attack_Swipe_Combo_CAGE_Task", 0.313),
            ("Attack_Combo_01_CAGE_Task", 0.313),
            ("Attack_Swipe_Left_CAGE_Task", 0.146),
            ("Attack_Combo_03_CAGE_Task", 0.125),
            ("Attack_Combo_02_CAGE_Task", 0.083),
            ("Attack_Swipe_Right_CAGE_Task", 0.021),
        ],
        3.37,
        (1.1, 2.3),
    ),
];

/// Batch 4: the next creatures with recorded fights.
pub const BATCH_4: [FamilyTree; 4] = [
    FamilyTree {
        path: "sharedassets/ai/behaviortrees/grunt/bloodbeast_basebehavior.behaviortree",
        family: "Bloodbeast",
        radius_m: 1.0,
        sets: &[(None, &BLOODBEAST_ATTACKS, Some(2.88))],
    },
    FamilyTree {
        path: "sharedassets/ai/behaviortrees/werebeast/werebear/werebear_crusher_base_overrides.behaviortree",
        family: "WerebearCrusher",
        radius_m: 1.0,
        sets: &[(None, &WEREBEAR_CRUSHER_ATTACKS, Some(2.91))],
    },
    FamilyTree {
        path: "sharedassets/ai/behaviortrees/werebeast/paramtrees/wereraven_caster_base_overrides.behaviortree",
        family: "WereravenCaster",
        radius_m: HUMAN_RADIUS_M,
        sets: &[(None, &WERERAVEN_CASTER_ATTACKS, Some(20.24))],
    },
    FamilyTree {
        path: "sharedassets/ai/behaviortrees/werebeast/paramtrees/werewolf_elite_base_overrides.behaviortree",
        family: "WerewolfAlpha",
        radius_m: WEREWOLF_RADIUS_M,
        sets: &[(None, &WEREWOLF_ALPHA_ATTACKS, Some(3.37))],
    },
];

/// Why a reconstructed tree cannot be built.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ReconstructError {
    /// The 2024 frame is not in Server.pak.
    #[error("reconstructed trees: {0} is not in Server.pak")]
    MissingFrame(&'static str),
    /// A node of the frame is not where the 2024 tree had it.
    #[error("reconstructed tree {tree}: {what} not found")]
    Shape {
        /// The tree to build.
        tree: &'static str,
        /// The node.
        what: &'static str,
    },
    /// The arena is full.
    #[error("reconstructed trees: {0}")]
    Decode(#[from] DecodeError),
}

/// Adds the reconstructed trees to `decoder` (which holds the Server.pak trees) under the paths
/// the slices name; returns those paths.
///
/// # Errors
///
/// Returns [`ReconstructError`] when the 2024 frame is missing or not in its known shape.
pub fn add_reconstructed_trees(
    decoder: &mut TreeDecoder,
) -> Result<Vec<&'static str>, ReconstructError> {
    let root = decoder
        .tree_by_path(RAT_BASE)
        .and_then(|(_, root)| root)
        .ok_or(ReconstructError::MissingFrame(RAT_BASE))?;
    let rat = rat_tree(decoder, root)?;
    add(decoder, RAT_OVERRIDES, rat)?;
    let melee = measured_tree(
        decoder,
        root,
        SPIDER_MELEE,
        "Spider",
        &[(None, &SPIDER_MELEE_ATTACKS, None)],
        SPIDER_RADIUS_M,
    )?;
    add(decoder, SPIDER_MELEE, melee)?;
    let ranged = measured_tree(
        decoder,
        root,
        SPIDER_RANGED,
        "Spider",
        &[(None, &SPIDER_RANGED_ATTACKS, None)],
        SPIDER_RADIUS_M,
    )?;
    add(decoder, SPIDER_RANGED, ranged)?;
    let base = measured_tree(
        decoder,
        root,
        SPIDER_BASE,
        "Spider",
        &[
            (Some(TAG_HERCYNE), &SPIDER_HERCYNE_ATTACKS, None),
            (Some(TAG_T2), &SPIDER_T2_ATTACKS, None),
            (None, &SPIDER_T1_ATTACKS, None),
        ],
        SPIDER_RADIUS_M,
    )?;
    add(decoder, SPIDER_BASE, base)?;
    let mut paths = vec![RAT_OVERRIDES, SPIDER_MELEE, SPIDER_RANGED, SPIDER_BASE];
    let batch: [(&'static str, &'static str, &[SpiderAttack], f32); 4] = [
        (WEREWOLF, "Werewolf", &WEREWOLF_ATTACKS, WEREWOLF_RADIUS_M),
        (FLAMEKEEPER, "Flamekeeper", &FLAMEKEEPER_ATTACKS, FLAMEKEEPER_RADIUS_M),
        (CLERIC, "Cleric", &CLERIC_ATTACKS, HUMAN_RADIUS_M),
        (MEATBAG, "Meatbag", &MEATBAG_ATTACKS, HUMAN_RADIUS_M),
    ];
    for (path, family, attacks, radius_m) in batch {
        let tree = measured_tree(decoder, root, path, family, &[(None, attacks, None)], radius_m)?;
        add(decoder, path, tree)?;
        paths.push(path);
    }
    for path in FERAL_GHOUL {
        let tree = measured_tree(
            decoder,
            root,
            path,
            "FeralGhoul",
            &[(None, &FERAL_GHOUL_ATTACKS, None)],
            HUMAN_RADIUS_M,
        )?;
        add(decoder, path, tree)?;
        paths.push(path);
    }
    // The 2024 frame's `Rat_Hercyne` branches: retail opens with the far tail whip 36 of 64.
    add(decoder, HERCYNE_RAT, root)?;
    paths.push(HERCYNE_RAT);
    for family in batch_trees() {
        let tree = measured_tree(
            decoder,
            root,
            family.path,
            family.family,
            family.sets,
            family.radius_m,
        )?;
        add(decoder, family.path, tree)?;
        paths.push(family.path);
    }
    Ok(paths)
}

fn add(
    decoder: &mut TreeDecoder,
    path: &'static str,
    root: NodeId,
) -> Result<(), ReconstructError> {
    let file = path
        .rsplit('/')
        .next()
        .unwrap_or(path)
        .trim_end_matches(".behaviortree");
    let mut node = decoder.node_at(root).clone();
    node.name = decoder.intern(&format!("{RECONSTRUCTED_PREFIX}{file}"));
    let root = decoder.intern_node(node)?;
    let expanded = decoder.expanded_count(root);
    decoder.add_built_tree(path, root, expanded)?;
    Ok(())
}

fn first(
    decoder: &TreeDecoder,
    root: NodeId,
    tree: &'static str,
    name: &'static str,
) -> Result<NodeId, ReconstructError> {
    decoder
        .nodes_named(root, name)
        .first()
        .copied()
        .ok_or(ReconstructError::Shape { tree, what: name })
}

/// The first CAGE leaf named `name` under `root`.
fn cage_leaf(
    decoder: &TreeDecoder,
    root: NodeId,
    tree: &'static str,
    name: &'static str,
) -> Result<NodeId, ReconstructError> {
    decoder
        .nodes_named(root, name)
        .into_iter()
        .find(|id| matches!(decoder.node_at(*id).kind, NodeKind::Cage(_)))
        .ok_or(ReconstructError::Shape { tree, what: name })
}

/// A copy of CAGE leaf `leaf` that requests `task`, named `name`, of utility `utility`.
fn cage_copy(
    decoder: &mut TreeDecoder,
    leaf: NodeId,
    task: &str,
    name: &str,
    utility: f32,
) -> Result<NodeId, ReconstructError> {
    let mut node = decoder.node_at(leaf).clone();
    let task = decoder.intern(task);
    if let NodeKind::Cage(cage) = &mut node.kind {
        cage.task = Param::literal(Value::Text(task));
    }
    node.name = decoder.intern(name);
    node.utility = utility;
    Ok(decoder.intern_node(node)?)
}

fn rat_tree(decoder: &mut TreeDecoder, root: NodeId) -> Result<NodeId, ReconstructError> {
    const TREE: &str = RAT_OVERRIDES;
    let mut swap = HashMap::new();
    let self_kills = decoder.nodes_named(root, SELF_KILL);
    if self_kills.is_empty() {
        return Err(ReconstructError::Shape {
            tree: TREE,
            what: SELF_KILL,
        });
    }
    for id in self_kills {
        let share = decoder.node_at(id).utility;
        let burst = cage_copy(decoder, id, PLAGUE_BURST_TASK, "PlagueBurst", share)?;
        swap.insert(id, burst);
    }
    let pool = first(decoder, root, TREE, PLAGUE_POOL)?;
    let children = decoder
        .node_at(pool)
        .kind
        .children()
        .map(|children| decoder.child_list(children).to_vec())
        .unwrap_or_default();
    let named = |decoder: &TreeDecoder, wanted: &'static str| {
        children
            .iter()
            .copied()
            .find(|id| decoder.name(decoder.node_at(*id).name) == wanted)
            .ok_or(ReconstructError::Shape {
                tree: TREE,
                what: wanted,
            })
    };
    let diseased = named(decoder, DISEASED_FRENZY_CD)?;
    let feeding = named(decoder, FEEDING_FRENZY_CD)?;
    let mut waited = decoder.node_at(feeding).clone();
    let NodeKind::Cooldown { cooldown, .. } = &mut waited.kind else {
        return Err(ReconstructError::Shape {
            tree: TREE,
            what: FEEDING_FRENZY_CD,
        });
    };
    cooldown.min = Param::literal(Value::Float(FEEDING_FRENZY_WAIT_S.0));
    cooldown.max = Param::literal(Value::Float(FEEDING_FRENZY_WAIT_S.1));
    let feeding = decoder.intern_node(waited)?;
    let bite = named(decoder, BIG_BITE)?;
    let slash = cage_leaf(decoder, root, TREE, SLASH_LEFT)?;
    let whip = cage_leaf(decoder, root, TREE, TAIL_WHIP)?;
    let mut draw = Vec::new();
    for (leaf, task) in [
        (slash, "Attack_SlashLeft_CAGE_Task"),
        (bite, "Attack_BigBite_CAGE_Task"),
        (whip, "Attack_TailWhipRight_CAGE_Task"),
    ] {
        let name = decoder.name(decoder.node_at(leaf).name).to_owned();
        draw.push(cage_copy(decoder, leaf, task, &name, PLAGUE_DRAW_SHARE)?);
    }
    let mut weighted = decoder
        .node_at(first(decoder, root, TREE, HERCYNE_POOL)?)
        .clone();
    let list = decoder.intern_children(draw)?;
    if let Some(slot) = weighted.kind.children_mut() {
        *slot = list;
    }
    weighted.name = decoder.intern(PLAGUE_DRAW);
    let weighted = decoder.intern_node(weighted)?;
    let mut new_pool = decoder.node_at(pool).clone();
    let list = decoder.intern_children(vec![diseased, feeding, weighted])?;
    new_pool.kind = NodeKind::Selector(list);
    let new_pool = decoder.intern_node(new_pool)?;
    swap.insert(pool, new_pool);
    swap.insert(first(decoder, root, TREE, PLAGUE_POOL_WAIT)?, new_pool);
    // Two passes: the strategy selectors hold the pool.
    let root = decoder.swap_nodes(root, &swap)?;
    let mut swap = HashMap::new();
    for (parent, dropped) in PLAGUE_STRATEGY_BRANCHES {
        let parents = decoder.nodes_named(root, parent);
        if parents.is_empty() {
            return Err(ReconstructError::Shape {
                tree: TREE,
                what: parent,
            });
        }
        for id in parents {
            let new = without_branch(decoder, id, dropped)?.ok_or(ReconstructError::Shape {
                tree: TREE,
                what: dropped,
            })?;
            swap.insert(id, new);
        }
    }
    Ok(decoder.swap_nodes(root, &swap)?)
}

/// A copy of composite `parent` without the child named `dropped` or wrapping it (a tag check);
/// `None` when it has no such child.
///
/// # Errors
///
/// Returns [`ReconstructError::Decode`] when the arena is full.
fn without_branch(
    decoder: &mut TreeDecoder,
    parent: NodeId,
    dropped: &str,
) -> Result<Option<NodeId>, ReconstructError> {
    let mut node = decoder.node_at(parent).clone();
    let Some(children) = node.kind.children() else {
        return Ok(None);
    };
    let old = decoder.child_list(children).to_vec();
    let is_dropped = |decoder: &TreeDecoder, id: NodeId| {
        let child = decoder.node_at(id);
        decoder.name(child.name) == dropped
            || child
                .kind
                .child()
                .is_some_and(|inner| decoder.name(decoder.node_at(inner).name) == dropped)
    };
    let kept: Vec<NodeId> = old
        .iter()
        .copied()
        .filter(|id| !is_dropped(decoder, *id))
        .collect();
    if kept.len() == old.len() {
        return Ok(None);
    }
    let list = decoder.intern_children(kept)?;
    if let Some(slot) = node.kind.children_mut() {
        *slot = list;
    }
    Ok(Some(decoder.intern_node(node)?))
}

fn condition(key: nw_ai::value::KeyId, op: CompareOp, right: Value) -> Condition {
    Condition {
        left: Param::of_key(key),
        op,
        right: Param::literal(right),
        auto_plan: false,
        allow_dynamic_scaling: false,
    }
}

fn node(
    decoder: &mut TreeDecoder,
    name: &str,
    interruptable: bool,
    kind: NodeKind,
) -> Result<NodeId, ReconstructError> {
    let name = decoder.intern(name);
    Ok(decoder.intern_node(Node {
        name,
        utility: 0.0,
        interruptable,
        kind,
    })?)
}

fn entry_gate(child: NodeId, conditions: Vec<Condition>) -> NodeKind {
    NodeKind::BlackboardCondition {
        child: Some(child),
        gates: Box::new(Gates {
            entry: ConditionGroup {
                any: false,
                conditions,
            },
            continuation: ConditionGroup::default(),
            interrupt: ConditionGroup::default(),
        }),
    }
}

/// One attack branch: distance gate, then cooldown, then the CAGE leaf.
fn attack_branch(
    decoder: &mut TreeDecoder,
    (leaf_frame, draw_frame): (NodeId, NodeId),
    attack: &SpiderAttack,
    radius_m: f32,
) -> Result<NodeId, ReconstructError> {
    let label = attack.task.trim_end_matches("_CAGE_Task");
    let leaf = if !attack.chain.is_empty() {
        let mut leaves = Vec::new();
        for task in attack.chain {
            let name = task.trim_end_matches("_CAGE_Task");
            leaves.push(cage_copy(decoder, leaf_frame, task, name, 0.0)?);
        }
        let list = decoder.intern_children(leaves)?;
        node(
            decoder,
            &format!("Undying_{label}_Chain"),
            false,
            NodeKind::Sequencer(list),
        )?
    } else if attack.draw.is_empty() {
        cage_copy(decoder, leaf_frame, attack.task, label, 0.0)?
    } else {
        let mut leaves = Vec::new();
        for (task, share) in attack.draw {
            let name = task.trim_end_matches("_CAGE_Task");
            leaves.push(cage_copy(decoder, leaf_frame, task, name, *share)?);
        }
        let mut weighted = decoder.node_at(draw_frame).clone();
        let list = decoder.intern_children(leaves)?;
        if let Some(slot) = weighted.kind.children_mut() {
            *slot = list;
        }
        weighted.name = decoder.intern(&format!("Undying_{label}_Draw"));
        decoder.intern_node(weighted)?
    };
    let cooldown_name: NameId = decoder.intern(&format!("Undying_{label}_CD"));
    let cooled = if attack.cooldown_s.1 <= 0.0 {
        leaf
    } else {
        node(
        decoder,
        &format!("Undying_{label}_CD"),
        false,
        NodeKind::Cooldown {
            child: Some(leaf),
            cooldown: CooldownSpec {
                name: cooldown_name,
                min: Param::literal(Value::Float(attack.cooldown_s.0)),
                max: Param::literal(Value::Float(attack.cooldown_s.1)),
                override_rule: CooldownOverride::Always,
            },
            omit_on_failure: true,
        },
    )?
    };
    let dist = decoder.key(TARGET_DIST);
    let mut conditions = vec![condition(
        dist,
        CompareOp::LessThanOrEqual,
        Value::Float(gap_m(attack.max_m, radius_m)),
    )];
    let min = gap_m(attack.min_m, radius_m);
    if min > 0.0 {
        conditions.push(condition(
            dist,
            CompareOp::GreaterThanOrEqual,
            Value::Float(min),
        ));
    }
    let key = decoder.key(if attack.ranged {
        TARGET_VISIBLE
    } else {
        TARGET_REACHABLE
    });
    conditions.push(condition(key, CompareOp::Equal, Value::Bool(true)));
    node(
        decoder,
        &format!("Undying_{label}_Range"),
        false,
        entry_gate(cooled, conditions),
    )
}

/// The spider tree: the rat frame with its combat selector replaced; `sets` are the attack lists
/// per mannequin tag (the first whose tag the spider has; `None`: any spider), each list in
/// selector order, with the distance beyond which it runs in ([`AttackSet`]).
fn measured_tree(
    decoder: &mut TreeDecoder,
    root: NodeId,
    tree: &'static str,
    family: &str,
    sets: &[(Option<&str>, &[SpiderAttack], Option<f32>)],
    radius_m: f32,
) -> Result<NodeId, ReconstructError> {
    let combat = first(decoder, root, tree, RAT_COMBAT)?;
    let turn = first(decoder, root, tree, TURN)?;
    let approach = first(decoder, root, tree, APPROACH)?;
    let unreachable = first(decoder, root, tree, UNREACHABLE)?;
    let children = decoder
        .node_at(combat)
        .kind
        .children()
        .map(|children| decoder.child_list(children).to_vec())
        .unwrap_or_default();
    let idle = children
        .iter()
        .copied()
        .rev()
        .find(|id| decoder.name(decoder.node_at(*id).name) == COMBAT_IDLE)
        .ok_or(ReconstructError::Shape {
            tree,
            what: COMBAT_IDLE,
        })?;
    let leaf_frame = cage_leaf(decoder, root, tree, BIG_BITE)?;
    let draw_frame = first(decoder, root, tree, HERCYNE_POOL)?;
    let dist = decoder.key(TARGET_DIST);
    let mut variants = Vec::new();
    for (tag, attacks, run_beyond_m) in sets {
        let mut list = vec![turn];
        for attack in *attacks {
            list.push(attack_branch(
                decoder,
                (leaf_frame, draw_frame),
                attack,
                radius_m,
            )?);
        }
        // Run in while the target is beyond the melee reach (no melee: the shortest shot).
        let melee_reach = attacks
            .iter()
            .filter(|attack| !attack.ranged && attack.min_m == 0.0)
            .map(|attack| attack.max_m)
            .fold(0.0_f32, f32::max);
        let reach = if melee_reach > 0.0 {
            melee_reach
        } else {
            attacks
                .iter()
                .map(|attack| attack.max_m)
                .fold(f32::MAX, f32::min)
        };
        let reach = gap_m(run_beyond_m.unwrap_or(reach), radius_m);
        let run = node(
            decoder,
            &format!("Undying_{family}_Approach"),
            true,
            entry_gate(
                approach,
                vec![condition(dist, CompareOp::GreaterThan, Value::Float(reach))],
            ),
        )?;
        list.extend([run, unreachable, idle]);
        let list = decoder.intern_children(list)?;
        let selector = node(
            decoder,
            &format!("Undying_{family}_Combat"),
            true,
            NodeKind::Selector(list),
        )?;
        variants.push(match tag {
            Some(tag) => {
                let tag = decoder.intern(tag);
                node(
                    decoder,
                    &format!("Undying_{family}_Tag"),
                    true,
                    NodeKind::MannequinTag {
                        child: Some(selector),
                        tag,
                        invert: false,
                    },
                )?
            }
            None => selector,
        });
    }
    let new_combat = if variants.len() == 1 {
        variants[0]
    } else {
        let list = decoder.intern_children(variants)?;
        node(
            decoder,
            &format!("Undying_{family}_Variant"),
            true,
            NodeKind::Selector(list),
        )?
    };
    let mut swap = HashMap::new();
    swap.insert(combat, new_combat);
    Ok(decoder.swap_nodes(root, &swap)?)
}

#[cfg(test)]
mod tests {
    use nw_ai::node::{ActionTarget, CageParams, NavRayCast, SelectionMethod, TargetLimits};

    use super::*;

    fn cage(d: &mut TreeDecoder, name: &str, task: &str) -> NodeId {
        let task = d.intern(task);
        let empty = d.intern("");
        let params = CageParams {
            task: Param::literal(Value::Text(task)),
            wait_for_completion: true,
            fail_timeout: Param::literal(Value::Float(0.0)),
            nav_ray_cast: NavRayCast {
                direction: Param::UNSET,
                distance: Param::UNSET,
                distance_from_wall: Param::UNSET,
                check_at_execution: false,
                allow_dynamic_scaling: false,
            },
            align_position: Param::UNSET,
            align_orientation: Param::UNSET,
            can_kill_deaths_door: false,
            target: ActionTarget {
                profile: None,
                tag_filter: empty,
                limits: TargetLimits {
                    min_targets: Param::UNSET,
                    max_targets: Param::UNSET,
                    top_exclude: Param::UNSET,
                    range_behavior: Param::UNSET,
                },
            },
            target_evaluation_ms: Param::UNSET,
        };
        node(d, name, true, NodeKind::Cage(Box::new(params))).expect("cage")
    }

    fn selector(d: &mut TreeDecoder, name: &str, ids: Vec<NodeId>) -> NodeId {
        let list = d.intern_children(ids).expect("list");
        node(d, name, true, NodeKind::Selector(list)).expect("selector")
    }

    fn utility(
        d: &mut TreeDecoder,
        name: &str,
        ids: Vec<NodeId>,
        method: SelectionMethod,
    ) -> NodeId {
        let list = d.intern_children(ids).expect("list");
        let kind = NodeKind::UtilitySelector {
            children: list,
            method,
            top_n: 1,
            preserve_if_no_change: true,
            always_preserve: false,
        };
        node(d, name, true, kind).expect("utility selector")
    }

    fn cooled(d: &mut TreeDecoder, name: &str, child: NodeId) -> NodeId {
        let spec = CooldownSpec {
            name: d.intern(name),
            min: Param::literal(Value::Float(1.0)),
            max: Param::literal(Value::Float(2.0)),
            override_rule: CooldownOverride::Always,
        };
        let kind = NodeKind::Cooldown {
            child: Some(child),
            cooldown: spec,
            omit_on_failure: true,
        };
        node(d, name, false, kind).expect("cooldown")
    }

    /// The 2024 `rat_plaguerat_base` in the shape the reconstruction reads.
    fn frame() -> TreeDecoder {
        let mut d = TreeDecoder::default();
        let turn = cage(&mut d, TURN, "Combat_Turn_CAGE_Task");
        let run = cage(&mut d, APPROACH, "Move_Combat_CAGE_Task");
        let unreachable = cage(&mut d, UNREACHABLE, "Move_Combat_CAGE_Task");
        let idle = cage(&mut d, COMBAT_IDLE, "Combat_Idle_CAGE_Task");
        let test_bite = cage(
            &mut d,
            "Attack_BigBite_Test_VFX",
            "Attack_BigBite_Test_VFX_CAGE_Task",
        );
        let test_bite = cooled(&mut d, "PlagueRat_ATKtree_CDBigBite_CD", test_bite);
        let diseased = cage(
            &mut d,
            "Attack_DiseasedFeedingFrenzy",
            "Attack_DiseasedFeedingFrenzy_CAGE_Task",
        );
        let diseased = cooled(&mut d, DISEASED_FRENZY_CD, diseased);
        let feeding = cage(
            &mut d,
            "Attack_FeedingFrenzy",
            "Attack_FeedingFrenzy_CAGE_Task",
        );
        let feeding = cooled(&mut d, FEEDING_FRENZY_CD, feeding);
        let bite = cage(&mut d, BIG_BITE, "Attack_BigBite_CAGE_Task");
        let pool = utility(
            &mut d,
            PLAGUE_POOL,
            vec![test_bite, diseased, feeding, bite],
            SelectionMethod::Top,
        );
        let pool = cooled(&mut d, PLAGUE_POOL_WAIT, pool);
        let whip = cage(&mut d, TAIL_WHIP, "Attack_TailWhipRight_CAGE_Task");
        let slash = cage(&mut d, SLASH_LEFT, "Attack_SlashLeft_CAGE_Task");
        let hercyne = utility(
            &mut d,
            HERCYNE_POOL,
            vec![whip, slash],
            SelectionMethod::WeightedRandom,
        );
        let mut strategies = Vec::new();
        for (parent, dropped) in PLAGUE_STRATEGY_BRANCHES {
            let branch = cage(&mut d, "Attack_BigBite", "Attack_BigBite_CAGE_Task");
            let branch = cooled(&mut d, dropped, branch);
            strategies.push(selector(&mut d, parent, vec![branch, pool]));
        }
        let mut combat = vec![turn];
        combat.extend(strategies);
        combat.extend([hercyne, run, unreachable, idle]);
        let combat = selector(&mut d, RAT_COMBAT, combat);
        let self_kill = cage(&mut d, SELF_KILL, "Self_Kill_CAGE_Task");
        let low_health = utility(
            &mut d,
            "UtilitySelector_CombatTreeORSelfKill",
            vec![combat, self_kill],
            SelectionMethod::WeightedRandom,
        );
        let root = selector(&mut d, "Root", vec![low_health, combat]);
        d.add_built_tree(RAT_BASE, root, 1).expect("frame");
        add_reconstructed_trees(&mut d).expect("reconstructed trees");
        d
    }

    fn root_of(d: &TreeDecoder, path: &str) -> NodeId {
        d.tree_by_path(path).and_then(|(_, root)| root).expect(path)
    }

    fn tasks(d: &TreeDecoder, root: NodeId) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            let node = d.node_at(id);
            if let NodeKind::Cage(cage) = &node.kind
                && let Some(Value::Text(task)) = cage.task.value
            {
                out.push(d.name(task).to_owned());
            }
            let mut next: Vec<NodeId> = node
                .kind
                .children()
                .map(|children| d.child_list(children).to_vec())
                .unwrap_or_default();
            next.extend(node.kind.child());
            stack.extend(next.into_iter().rev());
        }
        out
    }

    fn float(param: Param) -> f32 {
        match param.value {
            Some(Value::Float(value)) => value,
            other => panic!("not a float: {other:?}"),
        }
    }

    /// The gate (its limits) and cooldown of attack `label` in `root`.
    fn attack(d: &TreeDecoder, root: NodeId, label: &str) -> (Vec<f32>, (f32, f32)) {
        let gate = d.nodes_named(root, &format!("Undying_{label}_Range"))[0];
        let NodeKind::BlackboardCondition { gates, child } = &d.node_at(gate).kind else {
            panic!("a gate");
        };
        let limits = gates
            .entry
            .conditions
            .iter()
            .filter_map(|condition| match condition.right.value {
                Some(Value::Float(value)) => Some(value),
                _ => None,
            })
            .collect();
        let NodeKind::Cooldown { cooldown, .. } = &d.node_at(child.expect("cooldown")).kind else {
            panic!("a cooldown");
        };
        (limits, (float(cooldown.min), float(cooldown.max)))
    }

    /// Retail plague rats (321 fights): the diseased frenzy opens 314 times; slash, bite and
    /// tail whip follow at 93 / 88 / 83; the burst (50) is the 1.460 self-kill; the feeding
    /// frenzy repeats after 19.6 / 36.7 s (n=2).
    #[test]
    fn the_plague_rat_tree_opens_with_the_diseased_frenzy_and_draws_slash_bite_and_whip() {
        let d = frame();
        let root = root_of(&d, RAT_OVERRIDES);
        assert!(d.name(d.node_at(root).name).starts_with(RECONSTRUCTED_PREFIX));
        let all = tasks(&d, root);
        assert!(all.iter().any(|task| task == PLAGUE_BURST_TASK));
        assert!(!all.iter().any(|task| task == "Self_Kill_CAGE_Task"));
        assert!(
            !all.iter()
                .any(|task| task == "Attack_BigBite_Test_VFX_CAGE_Task")
        );
        let pool = d.nodes_named(root, PLAGUE_POOL)[0];
        let NodeKind::Selector(children) = d.node_at(pool).kind else {
            panic!("the pool is a plain selector");
        };
        let order: Vec<&str> = d
            .child_list(children)
            .iter()
            .map(|id| d.name(d.node_at(*id).name))
            .collect();
        assert_eq!(order, [DISEASED_FRENZY_CD, FEEDING_FRENZY_CD, PLAGUE_DRAW]);
        // Every copy of the pool is the new one; the feeding frenzy waits as retail.
        assert!(
            d.nodes_named(root, PLAGUE_POOL)
                .iter()
                .all(|id| matches!(d.node_at(*id).kind, NodeKind::Selector(_)))
        );
        let feeding = d.nodes_named(root, FEEDING_FRENZY_CD)[0];
        let NodeKind::Cooldown { cooldown, .. } = &d.node_at(feeding).kind else {
            panic!("a cooldown");
        };
        assert_eq!((float(cooldown.min), float(cooldown.max)), (16.6, 33.7));
        // No wait in front of the pool; no plague strategy branch: the pool decides.
        assert!(d.nodes_named(root, PLAGUE_POOL_WAIT).is_empty());
        for (parent, dropped) in PLAGUE_STRATEGY_BRANCHES {
            assert!(d.nodes_named(root, dropped).is_empty(), "{dropped}");
            assert_eq!(d.nodes_named(root, parent).len(), 1, "{parent}");
        }
        let draw = d.nodes_named(root, PLAGUE_DRAW)[0];
        assert!(matches!(
            d.node_at(draw).kind,
            NodeKind::UtilitySelector {
                method: SelectionMethod::WeightedRandom,
                ..
            }
        ));
        assert_eq!(
            tasks(&d, draw),
            [
                "Attack_SlashLeft_CAGE_Task",
                "Attack_BigBite_CAGE_Task",
                "Attack_TailWhipRight_CAGE_Task"
            ]
        );
        let children = d.node_at(draw).kind.children().expect("children");
        for id in d.child_list(children) {
            assert!((d.node_at(*id).utility - 1.0 / 3.0).abs() < 1e-6);
        }
        // No distance gate of ours: the rat's gates are the 2024 tree's (retail data, gaps).
        assert!(
            d.nodes_named(root, "Undying_Attack_Bite_Range").is_empty()
                && d.nodes_named(root, "Undying_Spider_Approach").is_empty()
        );
        // The 2024 rat tree itself is unchanged.
        assert!(
            tasks(&d, root_of(&d, RAT_BASE))
                .iter()
                .any(|task| task == "Self_Kill_CAGE_Task")
        );
    }

    /// The gate of a recorded spider centre distance: less the 1.0 m spider and 0.41 m player.
    fn spider_gap(centre_m: f32) -> f32 {
        gap_m(centre_m, SPIDER_RADIUS_M)
    }

    /// Retail `spider_melee` (98 fights): leap p10..p90 start 1.85..11.2 m, repeat 11.28..12.45 s
    /// less the 3.5 s leap; bite p75 start 3.21 m, wait 1.00..1.60 s. Gates take the capsule gap:
    /// leap 0.44..9.79 m, bite 1.80 m.
    #[test]
    fn the_melee_spider_tree_leaps_then_bites_at_the_retail_ranges_and_cooldowns() {
        let d = frame();
        let root = root_of(&d, SPIDER_MELEE);
        assert!(d.name(d.node_at(root).name).starts_with(RECONSTRUCTED_PREFIX));
        assert_eq!(
            attack(&d, root, "Attack_LeapingBite"),
            (vec![spider_gap(11.2), spider_gap(1.85)], (7.78, 8.95))
        );
        assert_eq!(
            attack(&d, root, "Attack_Bite"),
            (vec![spider_gap(3.21)], (1.0, 1.6))
        );
        assert!((spider_gap(3.21) - 1.80).abs() < 1e-5);
        assert!((spider_gap(1.85) - 0.44).abs() < 1e-5);
        // The run-in starts beyond the bite's gap.
        let run = d.nodes_named(root, "Undying_Spider_Approach")[0];
        let NodeKind::BlackboardCondition { gates, .. } = &d.node_at(run).kind else {
            panic!("a gate");
        };
        assert_eq!(
            gates.entry.conditions[0].right.value,
            Some(Value::Float(spider_gap(3.21)))
        );
        let combat = d.nodes_named(root, "Undying_Spider_Combat")[0];
        assert_eq!(
            tasks(&d, combat),
            [
                "Combat_Turn_CAGE_Task",
                "Attack_LeapingBite_CAGE_Task",
                "Attack_Bite_CAGE_Task",
                "Move_Combat_CAGE_Task",
                "Move_Combat_CAGE_Task",
                "Combat_Idle_CAGE_Task"
            ]
        );
        assert!(
            !tasks(&d, root)
                .iter()
                .any(|task| task == "Attack_BigBite_CAGE_Task")
        );
    }

    /// Retail `spider_ranged` (33 fights): bite p75 start 3.05 m; web shot p10..p90 start
    /// 2.38..20.84 m (n=137), wait 1.00..1.47 s (n=95). Gates: bite 1.64 m, web 0.97..19.43 m.
    #[test]
    fn the_ranged_spider_tree_bites_close_and_shoots_webs_at_the_retail_ranges() {
        let d = frame();
        let root = root_of(&d, SPIDER_RANGED);
        assert_eq!(
            attack(&d, root, "Attack_Bite"),
            (vec![spider_gap(3.05)], (1.0, 1.6))
        );
        assert_eq!(
            attack(&d, root, "Attack_WebShot"),
            (vec![spider_gap(20.84), spider_gap(2.38)], (1.0, 1.47))
        );
        assert!((spider_gap(2.38) - 0.97).abs() < 1e-5);
    }

    /// Retail `spider` (T1, 46 fights) only bites (148 of 148 attacks); T2 and Hercyne spiders
    /// of the same tree also leap and shoot.
    #[test]
    fn the_spider_base_tree_bites_only_for_t1_and_adds_leap_and_shots_for_t2_and_hercyne() {
        let d = frame();
        let root = root_of(&d, SPIDER_BASE);
        let variants = d.nodes_named(root, "Undying_Spider_Variant")[0];
        let children = d.node_at(variants).kind.children().expect("variants");
        let list = d.child_list(children).to_vec();
        assert_eq!(list.len(), 3);
        let attacks = |id: NodeId| -> Vec<String> {
            tasks(&d, id)
                .into_iter()
                .filter(|task| task.starts_with("Attack"))
                .collect()
        };
        let tag = |id: NodeId| match d.node_at(id).kind {
            NodeKind::MannequinTag { tag, .. } => Some(d.name(tag).to_owned()),
            _ => None,
        };
        assert_eq!(tag(list[0]).as_deref(), Some(TAG_HERCYNE));
        assert_eq!(attacks(list[0]).len(), 5);
        assert_eq!(tag(list[1]).as_deref(), Some(TAG_T2));
        assert_eq!(
            attacks(list[1]),
            [
                "Attack_Bite_CAGE_Task",
                "Attack_LeapingBite_CAGE_Task",
                "Attack_WebShot_CAGE_Task"
            ]
        );
        assert_eq!(tag(list[2]), None);
        assert_eq!(attacks(list[2]), ["Attack_Bite_CAGE_Task"]);
        assert_eq!(SPIDER_T1_ATTACKS[0].max_m, 2.76);
        assert_eq!(SPIDER_T1_ATTACKS[0].cooldown_s, (0.3, 0.84));
        // T1 bite gate 1.35 m; T2 leap 0.78..5.57 m (gap).
        let t1 = attack(&d, list[2], "Attack_Bite");
        assert_eq!(t1.0, vec![spider_gap(2.76)]);
        assert!((spider_gap(2.76) - 1.35).abs() < 1e-5);
        let t2 = attack(&d, list[1], "Attack_LeapingBite");
        assert_eq!(t2.0, vec![spider_gap(6.98), spider_gap(2.19)]);
    }

    /// The draw `label` of `root`: its tasks and shares.
    fn draw(d: &TreeDecoder, root: NodeId, label: &str) -> Vec<(String, f32)> {
        let node = d.nodes_named(root, &format!("Undying_{label}_Draw"))[0];
        assert!(matches!(
            d.node_at(node).kind,
            NodeKind::UtilitySelector {
                method: SelectionMethod::WeightedRandom,
                ..
            }
        ));
        let children = d.node_at(node).kind.children().expect("draw");
        d.child_list(children)
            .iter()
            .map(|id| {
                let NodeKind::Cage(cage) = &d.node_at(*id).kind else {
                    panic!("a leaf");
                };
                let Some(Value::Text(task)) = cage.task.value else {
                    panic!("a task");
                };
                (d.name(task).to_owned(), d.node_at(*id).utility)
            })
            .collect()
    }

    /// The order of the attack branches of the combat selector of `family` in `root`.
    fn order(d: &TreeDecoder, root: NodeId, family: &str) -> Vec<String> {
        let combat = d.nodes_named(root, &format!("Undying_{family}_Combat"))[0];
        let children = d.node_at(combat).kind.children().expect("combat");
        d.child_list(children)
            .iter()
            .map(|id| d.name(d.node_at(*id).name).to_owned())
            .filter(|name| name.ends_with("_Range"))
            .collect()
    }

    /// Retail werewolves (152 fights): run combo 1.37..3.31 m, wait 3.63..5.81 s; heavy swipe
    /// within 3.23 m, wait 16.03..16.27 s; swipes drawn 0.347 / 0.318 / 0.199 / 0.097 / 0.040.
    #[test]
    fn the_werewolf_tree_runs_in_swinging_then_draws_its_swipes_as_retail() {
        let d = frame();
        let root = root_of(&d, WEREWOLF);
        assert!(d.name(d.node_at(root).name).starts_with(RECONSTRUCTED_PREFIX));
        let gap = |centre: f32| gap_m(centre, WEREWOLF_RADIUS_M);
        assert_eq!(
            order(&d, root, "Werewolf"),
            [
                "Undying_Attack_Swipe_Run_Combo_Range",
                "Undying_Attack_Swipe_Heavy_Range",
                "Undying_Werewolf_Swipes_Range"
            ]
        );
        assert_eq!(
            attack(&d, root, "Attack_Swipe_Run_Combo"),
            (vec![gap(3.31), gap(1.37)], (3.63, 5.81))
        );
        assert_eq!(
            attack(&d, root, "Attack_Swipe_Heavy"),
            (vec![gap(3.23)], (16.03, 16.27))
        );
        assert_eq!(
            attack(&d, root, "Werewolf_Swipes"),
            (vec![gap(2.69)], (1.21, 1.94))
        );
        assert!((gap(2.69) - 1.48).abs() < 1e-5);
        let shares: Vec<f32> = draw(&d, root, "Werewolf_Swipes")
            .into_iter()
            .map(|(_, share)| share)
            .collect();
        assert_eq!(shares, [0.347, 0.318, 0.199, 0.097, 0.040]);
    }

    /// Retail flamekeepers open with the flame blast 69 of 69 (1.22..3.94 m, wait 4.47..9.03 s),
    /// then draw swipe L / flurry / swipe R 0.478 / 0.304 / 0.217 within 2.63 m.
    #[test]
    fn the_flamekeeper_tree_opens_with_the_flame_blast_and_draws_its_melee() {
        let d = frame();
        let root = root_of(&d, FLAMEKEEPER);
        let gap = |centre: f32| gap_m(centre, FLAMEKEEPER_RADIUS_M);
        assert_eq!(
            order(&d, root, "Flamekeeper")[0],
            "Undying_InqFlamekeeper_FlameBlast_Range"
        );
        assert_eq!(
            attack(&d, root, "InqFlamekeeper_FlameBlast"),
            (vec![gap(3.94), gap(1.22)], (4.47, 9.03))
        );
        assert_eq!(
            draw(&d, root, "Flamekeeper_Melee")
                .into_iter()
                .map(|(task, _)| task)
                .collect::<Vec<_>>(),
            [
                "Attack_Swipe_L_CAGE_Task",
                "Attack_Flurry_CAGE_Task",
                "Attack_Swipe_R_CAGE_Task"
            ]
        );
    }

    /// Retail clerics open with the holy pillar 56 of 56 (2.17..23.31 m, a shot: visibility
    /// gate), wait 0.37..0.77 s; overhead / swipe 0.611 / 0.389 within 3.26 m.
    #[test]
    fn the_cleric_tree_casts_pillars_from_range_and_swings_close() {
        let d = frame();
        let root = root_of(&d, CLERIC);
        let gap = |centre: f32| gap_m(centre, HUMAN_RADIUS_M);
        assert_eq!(
            attack(&d, root, "InqCleric_Holy_Pillar"),
            (vec![gap(23.31), gap(2.17)], (0.37, 0.77))
        );
        assert_eq!(
            attack(&d, root, "Cleric_Melee"),
            (vec![gap(3.26)], (0.63, 0.64))
        );
        // Run in only beyond the melee reach.
        let run = d.nodes_named(root, "Undying_Cleric_Approach")[0];
        let NodeKind::BlackboardCondition { gates, .. } = &d.node_at(run).kind else {
            panic!("a gate");
        };
        assert_eq!(
            gates.entry.conditions[0].right.value,
            Some(Value::Float(gap(3.26)))
        );
    }

    /// Retail meatbags open with the shriek 42 / rampage 25 (waits 12.35..24.71 and
    /// 18.37..43.73 s), then draw swipes and lunges 0.359 / 0.333 / 0.179 / 0.128.
    #[test]
    fn the_meatbag_tree_shrieks_and_rampages_first_then_draws_swipes_and_lunges() {
        let d = frame();
        let root = root_of(&d, MEATBAG);
        assert_eq!(
            order(&d, root, "Meatbag"),
            [
                "Undying_Meatbag_Attack_Shriek_Range",
                "Undying_Meatbag_Attack_Rampage_Range",
                "Undying_Meatbag_Melee_Range"
            ]
        );
        assert_eq!(
            attack(&d, root, "Meatbag_Attack_Shriek").1,
            (12.35, 24.71)
        );
        assert_eq!(
            attack(&d, root, "Meatbag_Attack_Rampage").1,
            (18.37, 43.73)
        );
        assert_eq!(draw(&d, root, "Meatbag_Melee").len(), 4);
    }

    /// Retail feral ghouls: rampage wait 11.43..13.88 s (n=27), charge 12.38..13.24 s (n=15),
    /// swipes R / L 0.534 / 0.466 within the grid's 2 m homing; the three ghoul trees alike.
    #[test]
    fn the_feral_ghoul_trees_rampage_charge_and_swipe_as_retail() {
        let d = frame();
        for path in FERAL_GHOUL {
            let root = root_of(&d, path);
            assert_eq!(
                attack(&d, root, "Attack_Rampage"),
                (vec![gap_m(2.91, HUMAN_RADIUS_M)], (11.43, 13.88))
            );
            assert!((gap_m(2.91, HUMAN_RADIUS_M) - 2.0).abs() < 1e-5);
            assert_eq!(
                attack(&d, root, "Attack_Desperate_Charge").1,
                (12.38, 13.24)
            );
            // The swipes have no wait of their own beyond 0.5 s.
            assert_eq!(attack(&d, root, "FeralGhoul_Swipes").1, (0.0, 0.5));
        }
    }

    /// The Hercyne rat runs the 2024 frame (its `Rat_Hercyne` branches); Hercyne spiders open
    /// with web / spit / leap (80 of 93) on their own waits.
    #[test]
    fn the_hercyne_rat_runs_the_2024_frame_and_hercyne_spiders_shoot_first() {
        let d = frame();
        let root = root_of(&d, HERCYNE_RAT);
        assert!(d.name(d.node_at(root).name).starts_with(RECONSTRUCTED_PREFIX));
        assert_eq!(tasks(&d, root), tasks(&d, root_of(&d, RAT_BASE)));
        assert_eq!(SPIDER_HERCYNE_ATTACKS[0].task, WEB_SHOT);
        assert_eq!(SPIDER_HERCYNE_ATTACKS[0].cooldown_s, (6.27, 7.56));
        assert_eq!(SPIDER_HERCYNE_ATTACKS[2].cooldown_s, (4.2, 5.45));
    }

    /// The attack tasks of each batch 3 creature's client grid that have an entry for its tags
    /// and whose damage rows its table holds (1.460 data, harness dump), by family and tag.
    const CLIENT_TASKS: [(&str, Option<&str>, &[&str]); 17] = [
        ("Grunt", None, &[
            "Attack_BattleScreech_CAGE_Task", "Attack_Bite_CAGE_Task", "Attack_CAGE_Task",
            "Attack_Combo_1_CAGE_Task", "Attack_Headbutt_CAGE_Task", "Attack_Lunge_CAGE_Task",
            "Attack_NecroPhlegm_CAGE_Task", "Attack_Slash_L_CAGE_Task",
            "Attack_Slash_Overhead_CAGE_Task", "Attack_Slash_R_CAGE_Task",
        ]),
        ("Ghastly", Some("Hatchet"), &[
            "Attack_Close_1H_Axe_01_CAGE_Task", "Attack_Close_1H_Axe_02_CAGE_Task",
            "GhastlyHatchet_ReflexCheck_CAGE_Task", "GhastlyHatchet_SpectralSpin_CAGE_Task",
            "GhastlyHatchet_ThrowNSplode_CAGE_Task", "GhastlyHatchet_ThrowNSplode_Far_CAGE_Task",
        ]),
        ("Ghastly", Some("Shovel"), &[
            "Attack_Close_2H_Axe_04_CAGE_Task", "Attack_Close_2H_Axe_05_CAGE_Task",
            "Attack_Combo_GreatAxeman_1_CAGE_Task", "Attack_Dig_CAGE_Task",
            "Attack_Primary_Medium_CAGE_Task",
        ]),
        ("Ghastly", Some("Rifle"), &[
            "Fire_Rifle_After_HopLeft_CAGE_Task", "Fire_Rifle_After_HopRight_CAGE_Task",
            "Fire_Rifle_SniperChargedShot_CAGE_Task", "MeleeAttack_CAGE_Task",
            "RightHandAttack_CAGE_Task", "Shoot_CAGE_Task",
        ]),
        ("Mindthief", None, &[
            "Mindthief_Attack_After_Image_CAGE_Task",
            "Mindthief_Attack_After_Image_CloseRange_CAGE_Task",
            "Mindthief_Attack_Projectile_Wave_CAGE_Task",
            "Mindthief_Attack_Projectile_Wave_Idle_CAGE_Task",
            "Mindthief_Attack_Swipe_LRS_Combo_CAGE_Task", "Mindthief_Attack_Swipe_LR_Combo_CAGE_Task",
            "Mindthief_Attack_Swipe_L_CAGE_Task", "Mindthief_Attack_Swipe_R_CAGE_Task",
            "Mindthief_Attack_Teleport_Stab_CAGE_Task",
        ]),
        ("Guardian", None, &[
            "Attack_2H_Combo_Flurry_CAGE_Task", "Attack_2H_Combo_L_R_CAGE_Task",
            "Attack_2H_Combo_R_L_CAGE_Task", "Attack_2H_Swing_L_CAGE_Task",
            "Attack_2H_Swing_R_CAGE_Task", "Attack_Overhead_Slam_CAGE_Task",
            "Attack_Whirlwind_CAGE_Task",
        ]),
        ("Feculent", None, &[
            "Attack_Charge_Burst_CAGE_Task", "Attack_Lunge_L_CAGE_Task", "Attack_Swipe_L_CAGE_Task",
        ]),
        ("Aggressor", None, &[
            "Aggressor_Axe_Combo_Light_CAGE_Task", "Attack_Close_1H_Axe_01_CAGE_Task",
            "Attack_Close_1H_Axe_02_CAGE_Task", "Attack_Close_1H_ShieldBash_CAGE_Task",
            "Attack_FarLeap_Overhead_ShieldStab_CAGE_Task", "Attack_Far_1H_Axe_01_CAGE_Task",
        ]),
        ("WerebearRabid", None, &[
            "Attack_Bite_CAGE_Task", "Attack_Combo_SwipeL_SwipeR_CAGE_Task",
            "Attack_Combo_SwipeR_SwipeL_CAGE_Task", "Attack_Frenzy_CAGE_Task",
            "Attack_Rabid_Bite_CAGE_Task", "Attack_Swipe_L_CAGE_Task", "Attack_Swipe_R_CAGE_Task",
            "Attack_Uppercut_CAGE_Task",
        ]),
        ("WerewolfRabid", None, &[
            "Attack_Bite_CAGE_Task", "Attack_Combo_01_CAGE_Task", "Attack_Combo_02_CAGE_Task",
            "Attack_Howl_CAGE_Task", "Attack_Swipe_Combo_CAGE_Task", "Attack_Swipe_Heavy_CAGE_Task",
            "Attack_Swipe_Left_CAGE_Task", "Attack_Swipe_Right_CAGE_Task",
        ]),
        ("Werebear", None, &[
            "Attack_Bite_CAGE_Task", "Attack_Combo_SwipeL_SwipeR_CAGE_Task",
            "Attack_Combo_SwipeR_SwipeL_CAGE_Task", "Attack_Frenzy_CAGE_Task",
            "Attack_Rabid_Bite_CAGE_Task", "Attack_Swipe_L_CAGE_Task", "Attack_Swipe_R_CAGE_Task",
            "Attack_Uppercut_CAGE_Task",
        ]),
        ("Markswoman", None, &[
            "InqMarkswoman_Crossbow_Normal_CAGE_Task", "InqMarkswoman_Crossbow_Special_CAGE_Task",
            "InqMarkswoman_Eager_Ember_CAGE_Task", "InqMarkswoman_Rampant_Roar_CAGE_Task",
            "InqMarkswoman_Torch_Swing_L_CAGE_Task", "InqMarkswoman_Torch_Swing_R_CAGE_Task",
        ]),
        ("Wereraven", None, &[
            "Attack_Feather_Rain_CAGE_Task", "Attack_Feather_Shot_Combo_CAGE_Task",
            "Attack_Feather_Shot_L_CAGE_Task", "Attack_Feather_Shot_R_CAGE_Task",
            "Attack_Swipe_Left_CAGE_Task", "Attack_Swipe_Right_CAGE_Task",
            "Attack_Wave_Pushback_CAGE_Task",
        ]),
        ("SoulHunter", None, &[
            "Attack_SoulHunter_Bayonet_CAGE_Task", "Attack_SoulHunter_Crossbow_CAGE_Task",
            "Attack_SoulHunter_KickNStab_CAGE_Task", "Attack_SoulHunter_SoulRip_CAGE_Task",
            "Attack_SoulHunter_SoulShot_CAGE_Task", "Fire_Rifle_PowerShot_CAGE_Task",
        ]),
        ("Warden", None, &[
            "InqWarden_Stab_CAGE_Task", "InqWarden_Sweep_L_CAGE_Task", "InqWarden_Sweep_R_CAGE_Task",
            "InqWarden_Thrash_CAGE_Task",
        ]),
        ("Consort", None, &[
            "Consort_Attack_2H_Swipe_Combo_CAGE_Task", "Consort_Attack_2H_Swipe_L_CAGE_Task",
            "Consort_Attack_2H_Swipe_R_CAGE_Task", "Consort_Attack_Close_AOE_CAGE_Task",
            "Consort_Attack_Stab_01_CAGE_Task", "Consort_Attack_Stab_02_CAGE_Task",
            "Consort_Spell_BackDodgeBeam_Start_CAGE_Task", "Consort_Spell_Beam_Cast_CAGE_Task",
            "Consort_Spell_Beam_Close_Cast_CAGE_Task", "Consort_Spell_Beam_Outro_CAGE_Task",
            "Consort_Spell_Beam_Outro_F_CAGE_Task", "Consort_Spell_Beam_Start_F_CAGE_Task",
            "Consort_Spell_Chains_Of_Suffering_CAGE_Task",
            "Consort_Spell_Projectile_Cast_CAGE_Task", "Consort_Spell_Projectile_Outro_CAGE_Task",
            "Consort_Spell_Projectile_Start_CAGE_Task",
        ]),
        ("Baroness", None, &[
            "Baroness_Attack_Flurry_CAGE_Task", "Baroness_Attack_Projectile_Barrage_CAGE_Task",
            "Baroness_Attack_Scream_CAGE_Task", "Baroness_Attack_Swipe_Combo_CAGE_Task",
            "Baroness_Spell_Confusion_CAGE_Task",
            "Baroness_Spell_Unleash_Memory_Archer_Right_CAGE_Task",
            "Baroness_Spell_Unleash_Memory_Mage_CAGE_Task",
            "Baroness_Spell_Unleash_Memory_Soldier_CAGE_Task",
        ]),
    ];

    /// The gate limits and cooldown (none: no wait) of attack `label` in `root`.
    fn gate(d: &TreeDecoder, root: NodeId, label: &str) -> (Vec<f32>, Option<(f32, f32)>) {
        let gate = d.nodes_named(root, &format!("Undying_{label}_Range"))[0];
        let NodeKind::BlackboardCondition { gates, child } = &d.node_at(gate).kind else {
            panic!("a gate");
        };
        let limits = gates
            .entry
            .conditions
            .iter()
            .filter_map(|condition| match condition.right.value {
                Some(Value::Float(value)) => Some(value),
                _ => None,
            })
            .collect();
        let cooldown = match &d.node_at(child.expect("child")).kind {
            NodeKind::Cooldown { cooldown, .. } => Some((float(cooldown.min), float(cooldown.max))),
            _ => None,
        };
        (limits, cooldown)
    }

    /// The batch tree under `path` loads under its own root name and plays, per tag set, its
    /// spec's gates, waits, draws and chains, every task one of the creature's client tasks.
    fn check_batch_tree(path: &str) {
        let d = frame();
        let family = batch_tree(path).expect("a batch tree");
        let root = root_of(&d, path);
        assert!(d.name(d.node_at(root).name).starts_with(RECONSTRUCTED_PREFIX));
        let all = tasks(&d, root);
        for (tag, attacks, _) in family.sets {
            let client = CLIENT_TASKS
                .iter()
                .chain(CLIENT_TASKS_4.iter())
                .find(|(name, set, _)| *name == family.family && set == tag)
                .expect("client tasks")
                .2;
            for attack in *attacks {
                for task in attack.tasks() {
                    assert!(client.contains(&task), "{task}: not a client task");
                    assert!(all.iter().any(|t| t == task), "{task}: not in the tree");
                }
                let label = attack.task.trim_end_matches("_CAGE_Task");
                let mut limits = vec![gap_m(attack.max_m, family.radius_m)];
                if gap_m(attack.min_m, family.radius_m) > 0.0 {
                    limits.push(gap_m(attack.min_m, family.radius_m));
                }
                let wait = (attack.cooldown_s.1 > 0.0).then_some(attack.cooldown_s);
                assert_eq!(gate(&d, root, label), (limits, wait), "{label}");
                if !attack.draw.is_empty() {
                    let want: Vec<(String, f32)> = attack
                        .draw
                        .iter()
                        .map(|(task, share)| ((*task).to_owned(), *share))
                        .collect();
                    assert_eq!(draw(&d, root, label), want, "{label}");
                }
                if !attack.chain.is_empty() {
                    let chain = d.nodes_named(root, &format!("Undying_{label}_Chain"))[0];
                    assert!(matches!(d.node_at(chain).kind, NodeKind::Sequencer(_)));
                    assert_eq!(tasks(&d, chain), attack.chain, "{label}");
                }
            }
        }
    }

    macro_rules! batch_tree_tests {
        ($($name:ident: $index:expr;)*) => {
            $(
                #[test]
                fn $name() {
                    check_batch_tree(BATCH_3[$index].path);
                }
            )*
        };
    }

    batch_tree_tests! {
        the_upyr_grunt_tree_loads_and_plays_only_its_client_attacks: 0;
        the_ghastly_tree_loads_and_plays_only_its_client_attacks: 1;
        the_mind_thief_tree_loads_and_plays_only_its_client_attacks: 2;
        the_upyr_guardian_tree_loads_and_plays_only_its_client_attacks: 3;
        the_feculent_tree_loads_and_plays_only_its_client_attacks: 4;
        the_aggressor_tree_loads_and_plays_only_its_client_attacks: 5;
        the_rabid_werebear_tree_loads_and_plays_only_its_client_attacks: 6;
        the_rabid_werewolf_tree_loads_and_plays_only_its_client_attacks: 7;
        the_werebear_tree_loads_and_plays_only_its_client_attacks: 8;
        the_markswoman_tree_loads_and_plays_only_its_client_attacks: 9;
        the_wereraven_tree_loads_and_plays_only_its_client_attacks: 10;
        the_soul_hunter_tree_loads_and_plays_only_its_client_attacks: 11;
        the_warden_tree_loads_and_plays_only_its_client_attacks: 12;
        the_consort_tree_loads_and_plays_only_its_client_attacks: 13;
        the_baroness_tree_loads_and_plays_only_its_client_attacks: 14;
    }

    /// Every batch tree has a test above, and its family stem is its own.
    #[test]
    fn every_batch_tree_is_tested_and_named_once() {
        assert_eq!(BATCH_3.len(), 15);
        let mut families: Vec<&str> = BATCH_3.iter().map(|tree| tree.family).collect();
        families.sort_unstable();
        families.dedup();
        assert_eq!(families.len(), BATCH_3.len());
    }

    /// Batch 4's client attack tasks, as [`CLIENT_TASKS`].
    const CLIENT_TASKS_4: [(&str, Option<&str>, &[&str]); 4] = [
        ("Bloodbeast", None, &[
            "Attack_Bite_CAGE_Task", "Attack_Combo_1_CAGE_Task", "Attack_Lunge_CAGE_Task",
            "Attack_Rampage_Feast_CAGE_Task", "Attack_Rampage_Nav_CAGE_Task",
            "Attack_Rampage_Start_CAGE_Task", "Attack_Slash_L_CAGE_Task",
            "Attack_Slash_Overhead_CAGE_Task", "Attack_Slash_R_CAGE_Task",
        ]),
        ("WerebearCrusher", None, &[
            "Attack_Bite_CAGE_Task", "Attack_Combo_SwipeL_SwipeR_CAGE_Task",
            "Attack_Combo_SwipeR_SwipeL_CAGE_Task", "Attack_Frenzy_CAGE_Task",
            "Attack_Frenzy_Crusher_CAGE_Task", "Attack_Overhead_Slam_Close_CAGE_Task",
            "Attack_Rabid_Bite_CAGE_Task", "Attack_Swipe_L_CAGE_Task", "Attack_Swipe_R_CAGE_Task",
            "Attack_Uppercut_CAGE_Task",
        ]),
        ("WereravenCaster", None, &[
            "Attack_Dive_Bomb_CAGE_Task", "Attack_Feather_Rain_CAGE_Task",
            "Attack_Feather_Shot_Combo_CAGE_Task", "Attack_Feather_Shot_L_CAGE_Task",
            "Attack_Feather_Shot_R_CAGE_Task", "Attack_Lightning_Cast_CAGE_Task",
            "Attack_Swipe_Left_CAGE_Task", "Attack_Swipe_Right_CAGE_Task",
            "Attack_Wave_Pushback_CAGE_Task", "Combat_Lightning_Buff_Intro_CAGE_Task",
        ]),
        ("WerewolfAlpha", None, &[
            "Attack_Bite_CAGE_Task", "Attack_Combo_01_CAGE_Task", "Attack_Combo_02_CAGE_Task",
            "Attack_Combo_03_CAGE_Task", "Attack_Howl_CAGE_Task", "Attack_Lunging_Slash_CAGE_Task",
            "Attack_Swipe_Combo_CAGE_Task", "Attack_Swipe_Heavy_CAGE_Task",
            "Attack_Swipe_Left_CAGE_Task", "Attack_Swipe_Right_CAGE_Task",
            "Attack_Swipe_Run_Combo_CAGE_Task",
        ]),
    ];

    macro_rules! batch_4_tree_tests {
        ($($name:ident: $index:expr;)*) => {
            $(
                #[test]
                fn $name() {
                    check_batch_tree(BATCH_4[$index].path);
                }
            )*
        };
    }

    batch_4_tree_tests! {
        the_bloodbeast_tree_loads_and_plays_only_its_client_attacks: 0;
        the_werebear_crusher_tree_loads_and_plays_only_its_client_attacks: 1;
        the_wereraven_caster_tree_loads_and_plays_only_its_client_attacks: 2;
        the_werewolf_alpha_tree_loads_and_plays_only_its_client_attacks: 3;
    }

    /// Batch 4 has a test per tree, family stems unique over both batches, no path twice.
    #[test]
    fn every_batch_4_tree_is_tested_and_no_path_is_built_twice() {
        assert_eq!(BATCH_4.len(), 4);
        let mut families: Vec<&str> = batch_trees().map(|tree| tree.family).collect();
        let mut paths: Vec<&str> = batch_trees().map(|tree| tree.path).collect();
        families.sort_unstable();
        families.dedup();
        paths.sort_unstable();
        paths.dedup();
        assert_eq!(families.len(), BATCH_3.len() + BATCH_4.len());
        assert_eq!(paths.len(), BATCH_3.len() + BATCH_4.len());
    }

    /// A ghastly plays the set of its weapon tag; a mob with none of the tags has no set.
    #[test]
    fn a_ghastly_plays_the_attack_set_of_its_weapon_tag() {
        let ghastly = &BATCH_3[1];
        let set = |tags: &'static [&'static str]| {
            ghastly
                .attacks_for(|tag| tags.contains(&tag))
                .map(|attacks| attacks[0].task)
        };
        assert_eq!(
            set(&["Ghastly", "Shovel", "Axe"]),
            Some("Attack_Combo_GreatAxeman_1_CAGE_Task")
        );
        assert_eq!(
            set(&["Ghastly", "Rifle"]),
            Some("Fire_Rifle_SniperChargedShot_CAGE_Task")
        );
        assert_eq!(set(&["Ghastly"]), None);
        assert!(BATCH_3[0].attacks_for(|_| false).is_some());
    }

    /// A ranged family holds at its shot range; a melee one runs to its draw's reach.
    #[test]
    fn ranged_batch_families_hold_at_range_and_melee_ones_run_in() {
        let d = frame();
        let approach = |path: &str, family: &str| {
            let run = d.nodes_named(root_of(&d, path), &format!("Undying_{family}_Approach"))[0];
            let NodeKind::BlackboardCondition { gates, .. } = &d.node_at(run).kind else {
                panic!("a gate");
            };
            float(gates.entry.conditions[0].right)
        };
        assert_eq!(approach(CONSORT, "Consort"), gap_m(23.57, HUMAN_RADIUS_M));
        assert_eq!(approach(WERERAVEN, "Wereraven"), gap_m(4.3, HUMAN_RADIUS_M));
    }
}
